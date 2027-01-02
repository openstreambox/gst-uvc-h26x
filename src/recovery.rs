// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Recovery target and sysfs recovery.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where the camera sits in sysfs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub dev_path: PathBuf,
    pub port_dir: PathBuf,
    pub vid: u16,
    pub pid: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    NoTarget,
    RefusedOtherDevice,
    ReAuthorized,
    RefusedSharedHub,
    PortCycled,
    Denied,
    Unavailable,
    Failed,
}

impl Outcome {
    /// The sysfs recovery has acted.
    pub fn acted(self) -> bool {
        matches!(self, Outcome::ReAuthorized | Outcome::PortCycled)
    }
    pub fn text(self) -> &'static str {
        match self {
            Outcome::NoTarget => "no target",
            Outcome::RefusedOtherDevice => "refused, other device",
            Outcome::ReAuthorized => "re-authorized",
            Outcome::RefusedSharedHub => "refused, shared hub",
            Outcome::PortCycled => "port cycled",
            Outcome::Denied => "denied",
            Outcome::Unavailable => "unavailable",
            Outcome::Failed => "failed",
        }
    }
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_dec(p: &Path) -> Option<u32> {
    read_trim(p)?.parse().ok()
}

fn read_hex(p: &Path) -> Option<u16> {
    u16::from_str_radix(&read_trim(p)?, 16).ok()
}

fn ids(dir: &Path) -> Option<(u16, u16)> {
    Some((
        read_hex(&dir.join("idVendor"))?,
        read_hex(&dir.join("idProduct"))?,
    ))
}

/// Find the camera in sysfs by bus number and device address. `root` is `/sys/bus/usb/devices` outside tests. Entries are
/// visited in directory order.
pub fn find_target(root: &Path, bus: u8, addr: u8) -> Option<Target> {
    for e in fs::read_dir(root).ok()?.flatten() {
        let name = e.file_name();
        if name.as_encoded_bytes().contains(&b':') {
            continue;
        }
        let p = root.join(&name);
        if read_dec(&p.join("busnum")) != Some(bus as u32)
            || read_dec(&p.join("devnum")) != Some(addr as u32)
        {
            continue;
        }
        let Some((vid, pid)) = ids(&p) else { continue };
        let Ok(port_dir) = fs::canonicalize(p.join("port")) else {
            continue;
        };
        return Some(Target {
            dev_path: p,
            port_dir,
            vid,
            pid,
        });
    }
    None
}

fn write_attr(p: &Path, v: &[u8]) -> Result<(), Outcome> {
    let mut f = match fs::OpenOptions::new().write(true).open(p) {
        Ok(f) => f,
        Err(e) => return Err(classify(&e, true)),
    };
    f.write_all(v).map_err(|e| classify(&e, false))
}

fn classify(e: &std::io::Error, opening: bool) -> Outcome {
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => Outcome::Denied,
        Some(libc::ENOENT) if opening => Outcome::Unavailable,
        _ => Outcome::Failed,
    }
}

/// Re-authorize the device, or when it has left the bus, switch its hub port
/// off and on. Nothing is touched when another device sits on the port or the
/// hub has other devices. `hold` is the time between the two port writes.
pub fn sysfs_recovery(t: Option<&Target>, hold: Duration) -> Outcome {
    let Some(t) = t else { return Outcome::NoTarget };
    let want = Some((t.vid, t.pid));
    let port_dev = t.port_dir.join("device");
    if fs::symlink_metadata(&port_dev).is_ok() && ids(&port_dev) != want {
        return Outcome::RefusedOtherDevice;
    }
    if t.dev_path.is_dir() {
        if ids(&t.dev_path) != want {
            return Outcome::RefusedOtherDevice;
        }
        let a = t.dev_path.join("authorized");
        if let Err(o) = write_attr(&a, b"0") {
            return o;
        }
        if let Err(o) = write_attr(&a, b"1") {
            return o;
        }
        return Outcome::ReAuthorized;
    }
    let Some(parent) = t.port_dir.parent() else {
        return Outcome::RefusedSharedHub;
    };
    let Ok(rd) = fs::read_dir(parent) else {
        return Outcome::RefusedSharedHub;
    };
    let own = t.port_dir.file_name();
    for e in rd.flatten() {
        let n = e.file_name();
        if Some(n.as_os_str()) == own {
            continue;
        }
        if n.to_string_lossy().contains("-port")
            && fs::symlink_metadata(parent.join(&n).join("device")).is_ok()
        {
            return Outcome::RefusedSharedHub;
        }
    }
    let d = t.port_dir.join("disable");
    if let Err(o) = write_attr(&d, b"1") {
        return o;
    }
    std::thread::sleep(hold);
    if let Err(o) = write_attr(&d, b"0") {
        return o;
    }
    Outcome::PortCycled
}

/// Builders for a fake sysfs tree in tests.
pub mod fake {
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Creates `<root>/devices/<name>` with the attributes, plus the port
    /// directory `<root>/ports/<hub>/<name>-port` and the `port` link.
    /// Returns (devices dir, device dir, port dir).
    pub fn device(
        root: &Path,
        name: &str,
        bus: u8,
        dev: u8,
        vid: u16,
        pid: u16,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let devices = root.join("devices");
        let d = devices.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("busnum"), format!("{}\n", bus)).unwrap();
        fs::write(d.join("devnum"), format!("{}\n", dev)).unwrap();
        fs::write(d.join("idVendor"), format!("{:04x}\n", vid)).unwrap();
        fs::write(d.join("idProduct"), format!("{:04x}\n", pid)).unwrap();
        fs::write(d.join("authorized"), "1\n").unwrap();
        let port = root
            .join("ports")
            .join("hub")
            .join(format!("{}-port", name));
        fs::create_dir_all(&port).unwrap();
        fs::write(port.join("disable"), "0\n").unwrap();
        let _ = fs::remove_file(d.join("port"));
        std::os::unix::fs::symlink(&port, d.join("port")).unwrap();
        (devices, d, port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("uvcsrc-rec-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Match on busnum/devnum, skip interface entries.
    #[test]
    fn target_lookup() {
        let r = tmp("t");
        let (devs, d, port) = fake::device(&r, "1-1", 1, 4, 0x1234, 0x5678);
        fake::device(&r, "1-2", 1, 5, 0x1111, 0x2222);
        fs::create_dir_all(devs.join("1-1:1.0")).unwrap();
        let t = find_target(&devs, 1, 4).unwrap();
        assert_eq!(t.dev_path, d);
        assert_eq!(t.port_dir, fs::canonicalize(port).unwrap());
        assert_eq!((t.vid, t.pid), (0x1234, 0x5678));
        assert!(find_target(&devs, 2, 4).is_none());
        fs::remove_file(d.join("port")).unwrap();
        assert!(
            find_target(&devs, 1, 4).is_none(),
            "an unresolvable port link gives no target"
        );
        let _ = fs::remove_dir_all(&r);
    }

    /// All five outcomes.
    #[test]
    fn sysfs_recovery_branches() {
        let r = tmp("b");
        let (devs, d, port) = fake::device(&r, "1-1", 1, 4, 0x1234, 0x5678);
        let t = find_target(&devs, 1, 4).unwrap();
        assert_eq!(sysfs_recovery(None, Duration::ZERO), Outcome::NoTarget);
        // Branch 3: re-authorize.
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::ReAuthorized
        );
        assert_eq!(
            fs::read_to_string(d.join("authorized")).unwrap().trim(),
            "1"
        );
        // Branch 3 refused: other IDs at the device path.
        fs::write(d.join("idVendor"), "9999\n").unwrap();
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::RefusedOtherDevice
        );
        // Branch 3 unavailable: no authorized attribute.
        fs::write(d.join("idVendor"), "1234\n").unwrap();
        fs::remove_file(d.join("authorized")).unwrap();
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::Unavailable
        );
        // Branch 2: the port's device is another one.
        let pd = port.join("device");
        fs::create_dir_all(&pd).unwrap();
        fs::write(pd.join("idVendor"), "4321\n").unwrap();
        fs::write(pd.join("idProduct"), "5678\n").unwrap();
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::RefusedOtherDevice
        );
        fs::remove_dir_all(&pd).unwrap();
        // Branch 5: device gone, port cycled.
        fs::remove_dir_all(&d).unwrap();
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::PortCycled
        );
        assert_eq!(
            fs::read_to_string(port.join("disable")).unwrap().trim(),
            "0"
        );
        // Branch 4: another occupied port on the same hub.
        let other = port.parent().unwrap().join("1-2-port");
        fs::create_dir_all(other.join("device")).unwrap();
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::RefusedSharedHub
        );
        fs::remove_dir_all(&other).unwrap();
        // Branch 5 unavailable: no disable attribute.
        fs::remove_file(port.join("disable")).unwrap();
        assert_eq!(
            sysfs_recovery(Some(&t), Duration::ZERO),
            Outcome::Unavailable
        );
        let _ = fs::remove_dir_all(&r);
    }
}
