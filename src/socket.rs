// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Control socket.

use crate::ptz::{PtzState, Which};
use crate::uvc::Log;
use std::ffi::{CString, OsString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Counter for generated paths, shared by every element of the process.
static PATH_COUNTER: AtomicU32 = AtomicU32::new(0);

/// What the socket thread acts on: the element's PTZ state and writes.
pub trait SocketTarget: Send + Sync {
    fn state(&self) -> PtzState;
    /// Write one value; posts an error message when the transfer fails.
    fn write(&self, w: Which, value: i32) -> bool;
}

/// The generated path. `xdg` is the value of XDG_RUNTIME_DIR.
pub fn default_path(xdg: Option<OsString>) -> Result<Vec<u8>, String> {
    let dir = match xdg {
        Some(d) if !d.is_empty() => d,
        _ => return Err("XDG_RUNTIME_DIR is not set".into()),
    };
    let n = PATH_COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut p = dir.into_vec();
    p.extend_from_slice(format!("/libuvch264src-{}-{}.sock", std::process::id(), n).as_bytes());
    Ok(p)
}

/// The most bytes of a command, without its line end.
const MAX_COMMAND: usize = 254;

/// The command in what one read returned, without its line end.
pub fn extract_command(buf: &[u8]) -> Result<&[u8], &'static str> {
    let cmd = match buf.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => buf,
    };
    if cmd.len() > MAX_COMMAND {
        return Err("ERROR: command too long");
    }
    Ok(cmd)
}

/// The `N` numbers of the command `name`: decimal, in the range of `i32`, each
/// behind exactly one space.
fn numbers<const N: usize>(cmd: &[u8], name: &str) -> Option<[i32; N]> {
    let args = std::str::from_utf8(cmd).ok()?.strip_prefix(name)?;
    let values: Vec<i32> = args
        .strip_prefix(' ')?
        .split(' ')
        // `parse` also takes a plus sign.
        .map(|v| v.parse().ok().filter(|_| !v.starts_with('+')))
        .collect::<Option<_>>()?;
    values.try_into().ok()
}

/// The reply to one command. Only the forms the README shows are commands.
pub fn reply(cmd: &[u8], t: &dyn SocketTarget) -> String {
    if let Some([pan, tilt]) = numbers(cmd, "PAN_TILT") {
        let s = t.state();
        if !s.pan.supported && !s.tilt.supported {
            return "ERROR: pan/tilt not supported".into();
        }
        let mut ok = true;
        if s.pan.supported {
            ok &= t.write(Which::Pan, pan);
        }
        if s.tilt.supported {
            ok &= t.write(Which::Tilt, tilt);
        }
        if !ok {
            return "ERROR: pan/tilt transfer failed".into();
        }
        let s = t.state();
        return format!("OK pan={} tilt={}", s.pan.cur, s.tilt.cur);
    }
    if let Some([zoom]) = numbers(cmd, "ZOOM") {
        if !t.state().zoom.supported {
            return "ERROR: zoom not supported".into();
        }
        if !t.write(Which::Zoom, zoom) {
            return "ERROR: zoom transfer failed".into();
        }
        return format!("OK zoom={}", t.state().zoom.cur);
    }
    if cmd == b"GET_POSITION" {
        let s = t.state();
        return format!(
            "OK pan={} tilt={} zoom={}",
            s.pan.cur, s.tilt.cur, s.zoom.cur
        );
    }
    if cmd == b"GET_CAPABILITIES" {
        let s = t.state();
        let mut r = String::from("CAPABILITIES:");
        for (name, a) in [("pan", s.pan), ("tilt", s.tilt), ("zoom", s.zoom)] {
            if a.supported {
                r.push_str(&format!(" {}=[{},{}]", name, a.min, a.max));
            }
        }
        return r;
    }
    "ERROR: Unknown command".into()
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn os_err() -> String {
    std::io::Error::last_os_error().to_string()
}

/// A running control socket.
pub struct SocketServer {
    path: Vec<u8>,
    /// Device and inode of the file bind created, so
    /// shutdown removes only that file and never one put there later.
    bound: Option<(u64, u64)>,
    stop: Arc<AtomicBool>,
    wake_w: Option<OwnedFd>,
    listen: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl SocketServer {
    /// Bind the socket and start the serving thread. `client_wait` bounds the
    /// wait for a connected client's command, so an idle client cannot hold
    /// up a stop.
    pub fn start(
        path: &[u8],
        target: Arc<dyn SocketTarget>,
        log: Log,
        client_wait: Duration,
    ) -> Result<SocketServer, String> {
        if path.len() >= 108 {
            return Err(format!(
                "socket path is {} bytes, the limit is 107",
                path.len()
            ));
        }
        if path.is_empty() || path.contains(&0) {
            return Err("invalid socket path".into());
        }
        let p = PathBuf::from(OsString::from_vec(path.to_vec()));
        // Only a leftover socket is removed, never another kind of file.
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_socket() => {
                if let Err(e) = std::fs::remove_file(&p) {
                    return Err(format!("cannot remove stale socket: {}", e));
                }
            }
            Ok(_) => return Err("a file that is not a socket exists at the socket path".into()),
            Err(_) => {}
        }
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(format!("socket: {}", os_err()));
        }
        let lfd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, s) in addr.sun_path.iter_mut().zip(path.iter()) {
            *d = *s as libc::c_char;
        }
        let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if unsafe { libc::bind(fd, &addr as *const _ as *const libc::sockaddr, len) } != 0 {
            return Err(format!("bind: {}", os_err()));
        }
        let bound = std::fs::symlink_metadata(&p)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        let cpath = CString::new(path).unwrap();
        if unsafe { libc::chmod(cpath.as_ptr(), 0o600) } != 0 {
            let e = os_err();
            let _ = std::fs::remove_file(&p);
            return Err(format!("chmod: {}", e));
        }
        if unsafe { libc::listen(fd, 5) } != 0 {
            let e = os_err();
            let _ = std::fs::remove_file(&p);
            return Err(format!("listen: {}", e));
        }
        let mut pipe = [0 as RawFd; 2];
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            let e = os_err();
            let _ = std::fs::remove_file(&p);
            return Err(format!("pipe: {}", e));
        }
        let wake_r = unsafe { OwnedFd::from_raw_fd(pipe[0]) };
        let wake_w = unsafe { OwnedFd::from_raw_fd(pipe[1]) };
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let raw_l = lfd.as_raw_fd();
        let thread = std::thread::Builder::new()
            .name("uvc-control".into())
            .spawn(move || serve(raw_l, wake_r, stop2, target, log, client_wait))
            .map_err(|e| {
                let _ = std::fs::remove_file(&p);
                format!("thread: {}", e)
            })?;
        Ok(SocketServer {
            path: path.to_vec(),
            bound,
            stop,
            wake_w: Some(wake_w),
            listen: Some(lfd),
            thread: Some(thread),
        })
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// Wake and join the thread, close, remove the file this server bound.
    pub fn shutdown(&mut self) {
        let Some(t) = self.thread.take() else { return };
        self.stop.store(true, Ordering::SeqCst);
        if let Some(w) = &self.wake_w {
            let b = [1u8];
            unsafe { libc::write(w.as_raw_fd(), b.as_ptr() as *const _, 1) };
        }
        let _ = t.join();
        self.listen.take();
        self.wake_w.take();
        let p = PathBuf::from(std::ffi::OsStr::from_bytes(&self.path));
        if let (Ok(m), Some(b)) = (std::fs::symlink_metadata(&p), self.bound) {
            if m.file_type().is_socket() && (m.dev(), m.ino()) == b {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn poll2(a: RawFd, b: RawFd, timeout_ms: i32) -> (bool, bool) {
    let mut fds = [
        libc::pollfd {
            fd: a,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: b,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
    if r <= 0 {
        return (false, false);
    }
    (fds[0].revents != 0, fds[1].revents != 0)
}

fn serve(
    lfd: RawFd,
    wake_r: OwnedFd,
    stop: Arc<AtomicBool>,
    target: Arc<dyn SocketTarget>,
    log: Log,
    client_wait: Duration,
) {
    let wr = wake_r.as_raw_fd();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // At least one shutdown check a second.
        let (incoming, woken) = poll2(lfd, wr, 1000);
        if woken || stop.load(Ordering::SeqCst) {
            break;
        }
        if !incoming {
            continue;
        }
        let c = unsafe {
            libc::accept4(
                lfd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if c < 0 {
            if errno() != libc::EINTR {
                log(&format!("control socket accept: {}", os_err()));
            }
            continue;
        }
        let c = unsafe { OwnedFd::from_raw_fd(c) };
        // Wait for the command, bounded, and ended by shutdown.
        let deadline = Instant::now() + client_wait;
        let mut ready = false;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let ms = left.as_millis().clamp(1, 1000) as i32;
            let (r, w) = poll2(c.as_raw_fd(), wr, ms);
            if w || stop.load(Ordering::SeqCst) {
                return;
            }
            if r {
                ready = true;
                break;
            }
        }
        if !ready {
            log("control socket client sent nothing in time; closed");
            continue;
        }
        // One byte more than the longest command with CR LF, so a longer text
        // is never taken for a whole command.
        let mut buf = [0u8; MAX_COMMAND + 3];
        let n = unsafe { libc::recv(c.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            continue;
        }
        let got = &buf[..n as usize];
        let answer = match extract_command(got) {
            Ok(cmd) => reply(cmd, &*target),
            Err(e) => e.to_string(),
        };
        // One write, no terminator, no SIGPIPE.
        unsafe {
            libc::send(
                c.as_raw_fd(),
                answer.as_ptr() as *const _,
                answer.len(),
                libc::MSG_NOSIGNAL,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptz::Axis;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    struct T {
        s: Mutex<PtzState>,
        fail: bool,
        writes: Mutex<Vec<(Which, i32)>>,
    }
    impl SocketTarget for T {
        fn state(&self) -> PtzState {
            *self.s.lock().unwrap()
        }
        fn write(&self, w: Which, v: i32) -> bool {
            self.writes.lock().unwrap().push((w, v));
            if self.fail {
                return false;
            }
            let mut s = self.s.lock().unwrap();
            let a = match w {
                Which::Pan => &mut s.pan,
                Which::Tilt => &mut s.tilt,
                Which::Zoom => &mut s.zoom,
            };
            a.cur = v.clamp(a.min, a.max);
            true
        }
    }
    fn target(pan: bool, tilt: bool, zoom: bool, fail: bool) -> T {
        let ax = |sup, min, max| Axis {
            supported: sup,
            min,
            max,
            cur: 0,
        };
        T {
            s: Mutex::new(PtzState {
                pan: ax(pan, -36000, 36000),
                tilt: ax(tilt, -36000, 36000),
                zoom: ax(zoom, 100, 400),
            }),
            fail,
            writes: Mutex::new(vec![]),
        }
    }

    /// One line end, length limit.
    #[test]
    fn extract() {
        for sent in [&b"ZOOM 1"[..], b"ZOOM 1\n", b"ZOOM 1\r\n"] {
            assert_eq!(extract_command(sent), Ok(&b"ZOOM 1"[..]));
        }
        // Anything else stays in the command and makes it unknown.
        assert_eq!(extract_command(b"A\nB"), Ok(&b"A\nB"[..]));
        assert_eq!(extract_command(b"A\n\n"), Ok(&b"A\n"[..]));
        assert_eq!(extract_command(b"A\r"), Ok(&b"A\r"[..]));
        assert_eq!(extract_command(b"A\0"), Ok(&b"A\0"[..]));
        // The line end does not count for the limit.
        for end in ["", "\n", "\r\n"] {
            let sent = |n| ["x".repeat(n), end.into()].concat().into_bytes();
            assert_eq!(extract_command(&sent(254)), Ok(&[b'x'; 254][..]));
            let too_long = Err("ERROR: command too long");
            assert_eq!(extract_command(&sent(255)), too_long, "{end:?}");
        }
    }

    /// Command forms and replies.
    #[test]
    fn replies() {
        let t = target(true, true, true, false);
        assert_eq!(reply(b"PAN_TILT 100 -200", &t), "OK pan=100 tilt=-200");
        assert_eq!(reply(b"ZOOM 1000", &t), "OK zoom=400");
        assert_eq!(reply(b"ZOOM 0150", &t), "OK zoom=150");
        assert_eq!(reply(b"GET_POSITION", &t), "OK pan=100 tilt=-200 zoom=150");
        assert_eq!(
            reply(b"PAN_TILT 2147483647 -2147483648", &t),
            "OK pan=36000 tilt=-36000"
        );
        assert_eq!(
            reply(b"GET_CAPABILITIES", &t),
            "CAPABILITIES: pan=[-36000,36000] tilt=[-36000,36000] zoom=[100,400]"
        );
        let t = target(true, false, true, false);
        assert_eq!(
            reply(b"GET_CAPABILITIES", &t),
            "CAPABILITIES: pan=[-36000,36000] zoom=[100,400]"
        );
        let t = target(false, false, false, false);
        assert_eq!(reply(b"GET_CAPABILITIES", &t), "CAPABILITIES:");
        assert_eq!(reply(b"PAN_TILT 1 2", &t), "ERROR: pan/tilt not supported");
        assert_eq!(reply(b"ZOOM 1", &t), "ERROR: zoom not supported");
        assert_eq!(reply(b"GET_POSITION", &t), "OK pan=0 tilt=0 zoom=0");
        // Both writes are attempted even when the first fails.
        let t = target(true, true, true, true);
        assert_eq!(
            reply(b"PAN_TILT 1 2", &t),
            "ERROR: pan/tilt transfer failed"
        );
        assert_eq!(t.writes.lock().unwrap().len(), 2);
        assert_eq!(reply(b"ZOOM 1", &t), "ERROR: zoom transfer failed");
    }

    /// Only the documented forms are commands. Nothing else moves the camera.
    #[test]
    fn unknown_commands() {
        let t = target(true, true, true, false);
        for cmd in [
            "",
            "PAN_TILT",
            "PAN_TILT ",
            "PAN_TILT 1",
            "PAN_TILT 1 ",
            "PAN_TILT 1 2 ",
            "PAN_TILT 1 2 3",
            "PAN_TILT 1 2 text",
            "PAN_TILT 1 2\nZOOM 3",
            "PAN_TILT  1 2",
            "PAN_TILT 1  2",
            "PAN_TILT\t1 2",
            "PAN_TILT 1\t2",
            "PAN_TILT1 2",
            "PAN_TILT+5-6",
            "PAN_TILT +5 -6",
            "PAN_TILT - 6",
            "PAN_TILT 1.5 2",
            "PAN_TILT 0x1 2",
            "PAN_TILT 2147483648 0",
            "PAN_TILT 0 -2147483649",
            "PAN_TILT 0 99999999999999999999",
            " PAN_TILT 1 2",
            "pan_tilt 1 2",
            "ZOOM",
            "ZOOM150",
            "ZOOM\t150",
            "ZOOM 150x",
            "ZOOM 1 2",
            "GET_POSITION ",
            "GET_POSITION 1",
            "GET_POSITION\0",
            "GET_CAPABILITIES\r",
        ] {
            let r = reply(cmd.as_bytes(), &t);
            assert_eq!(r, "ERROR: Unknown command", "{cmd:?}");
        }
        assert_eq!(reply(b"ZOOM \xff", &t), "ERROR: Unknown command");
        assert!(t.writes.lock().unwrap().is_empty());
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("uvcsrc-sock-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn ask(path: &PathBuf, msg: &[u8]) -> String {
        let mut s = UnixStream::connect(path).unwrap();
        s.write_all(msg).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    /// Limits, stale sockets, mode, serving, stop.
    #[test]
    fn server_lifecycle() {
        let d = tmpdir("life");
        let log: Log = Arc::new(|_| {});
        let t: Arc<dyn SocketTarget> = Arc::new(target(true, true, true, false));
        let long = vec![b'a'; 108];
        assert!(
            SocketServer::start(&long, t.clone(), log.clone(), Duration::from_secs(1)).is_err()
        );
        let regular = d.join("plain");
        std::fs::write(&regular, b"x").unwrap();
        assert!(SocketServer::start(
            regular.as_os_str().as_bytes(),
            t.clone(),
            log.clone(),
            Duration::from_secs(1)
        )
        .is_err());
        assert!(regular.exists(), "a regular file is not removed");
        let p = d.join("s.sock");
        {
            let _stale = std::os::unix::net::UnixListener::bind(&p).unwrap();
        }
        let mut srv = SocketServer::start(
            p.as_os_str().as_bytes(),
            t.clone(),
            log.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.mode() & 0o777, 0o600);
        assert_eq!(ask(&p, b"GET_POSITION\n"), "OK pan=0 tilt=0 zoom=0");
        assert_eq!(ask(&p, b"PAN_TILT 7 8"), "OK pan=7 tilt=8");
        // An idle client is dropped after the bound wait; the next is served.
        let idle = UnixStream::connect(&p).unwrap();
        assert_eq!(ask(&p, b"ZOOM 200"), "OK zoom=200");
        drop(idle);
        // A client that closes without sending gets no reply.
        drop(UnixStream::connect(&p).unwrap());
        // A client that leaves before the reply does not kill the process.
        {
            let mut s = UnixStream::connect(&p).unwrap();
            s.write_all(b"GET_POSITION").unwrap();
        }
        assert_eq!(
            ask(&p, b"GET_CAPABILITIES"),
            "CAPABILITIES: pan=[-36000,36000] tilt=[-36000,36000] zoom=[100,400]"
        );
        // More than the server reads: the reply still arrives. A line end at
        // the limit does not hide what is behind it.
        let two_lines = format!("ZOOM {:0249}\nZOOM 400", 300).into_bytes();
        for sent in [vec![b'x'; 10_000], two_lines] {
            let mut s = UnixStream::connect(&p).unwrap();
            s.write_all(&sent).unwrap();
            let mut out = [0; 64];
            let n = s.read(&mut out).unwrap();
            assert_eq!(out[..n], b"ERROR: command too long"[..]);
        }
        let longest = format!("ZOOM {:0249}\r\n", 300);
        assert_eq!(ask(&p, longest.as_bytes()), "OK zoom=300");
        // Stop is prompt even with an idle client connected.
        let _idle = UnixStream::connect(&p).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        srv.shutdown();
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A server that stops after
    /// another instance replaced the socket at its path leaves the
    /// replacement in place.
    #[test]
    fn replacement_kept() {
        let d = tmpdir("repl");
        let log: Log = Arc::new(|_| {});
        let t: Arc<dyn SocketTarget> = Arc::new(target(true, true, true, false));
        let p = d.join("s.sock");
        let mut old = SocketServer::start(
            p.as_os_str().as_bytes(),
            t.clone(),
            log.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        std::fs::remove_file(&p).unwrap();
        let mut new = SocketServer::start(
            p.as_os_str().as_bytes(),
            t.clone(),
            log.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        old.shutdown();
        assert!(p.exists(), "the replacement socket is not removed");
        assert_eq!(ask(&p, b"GET_POSITION"), "OK pan=0 tilt=0 zoom=0");
        new.shutdown();
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Generated path and counter.
    #[test]
    fn generated_path() {
        assert!(default_path(None).is_err());
        assert!(default_path(Some(OsString::new())).is_err());
        let a = default_path(Some("/run/x".into())).unwrap();
        let b = default_path(Some("/run/x".into())).unwrap();
        let pre = format!("/run/x/libuvch264src-{}-", std::process::id());
        let sa = String::from_utf8(a).unwrap();
        let sb = String::from_utf8(b).unwrap();
        assert!(sa.starts_with(&pre) && sa.ends_with(".sock"));
        let na: u32 = sa[pre.len()..sa.len() - 5].parse().unwrap();
        let nb: u32 = sb[pre.len()..sb.len() - 5].parse().unwrap();
        assert!(nb > na);
    }
}
