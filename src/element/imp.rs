// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

use crate::bitstream::{process_frame, Codec, Held, OutAu, ProcState};
use crate::cache::{self, Key};
use crate::descriptors::is_uvc_device;
use crate::modes;
use crate::ptz::{PtzState, Which, WriteError};
use crate::quirks;
use crate::recovery::{self, Target};
use crate::selector::{Selection, Selector};
use crate::socket::{self, SocketServer, SocketTarget};
use crate::transport::*;
use crate::uvc::{CodecId, Deliver, Log, ModeRequest, UvcDevice};

use gst::glib;
use gst::glib::translate::*;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_base::prelude::*;
use gst_base::subclass::base_src::CreateSuccess;
use gst_base::subclass::prelude::*;

use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "libuvch264src",
        gst::DebugColorFlags::empty(),
        Some("UVC H.264/H.265 source"),
    )
});

const PTZ_RANGE: i32 = 648_000;
const STALL_WAITS: u32 = 5;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Transport and environment of one element instance. Tests replace it
/// with a mock backend, temporary directories and shorter waits.
#[derive(Clone)]
pub struct Hooks {
    pub backend: Arc<dyn Backend>,
    /// The folder of the parameter-set files, if there is one.
    pub cache_dir: Option<PathBuf>,
    pub sysfs_root: PathBuf,
    /// `Some(v)` replaces the XDG_RUNTIME_DIR lookup.
    pub xdg: Option<Option<OsString>>,
    /// One "second" of the waits for frames, reconnect tries and settling.
    pub wait_unit: Duration,
    /// Step of the stream stop wait.
    pub stop_step: Duration,
    /// How long the socket thread waits for a client's command.
    pub client_wait: Duration,
    /// The hold between the two port writes of the sysfs recovery.
    pub sysfs_hold: Duration,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks {
            backend: crate::libusb::default_backend(),
            cache_dir: cache::default_dir(),
            sysfs_root: PathBuf::from("/sys/bus/usb/devices"),
            xdg: None,
            wait_unit: Duration::from_secs(1),
            stop_step: Duration::from_secs(1),
            client_wait: Duration::from_secs(1),
            sysfs_hold: Duration::from_millis(1000),
        }
    }
}

#[derive(Clone)]
struct Settings {
    index: Option<Vec<u8>>,
    socket: bool,
    socket_path: Option<Vec<u8>>,
    reconnect: bool,
    max_payload: u32,
    eff_payload: u32,
    transfers: u32,
    eff_transfers: u32,
    iso_batch_ms: u32,
    settle_ms: u32,
    rearm: u32,
    auto_reset: bool,
    deep: bool,
    deliverable: Option<gst::Caps>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            index: Some(b"0".to_vec()),
            socket: false,
            socket_path: None,
            reconnect: false,
            max_payload: 0,
            eff_payload: 0,
            transfers: 0,
            eff_transfers: 0,
            iso_batch_ms: 0,
            settle_ms: 8000,
            rearm: 30,
            auto_reset: true,
            deep: false,
            deliverable: None,
        }
    }
}

#[derive(Default)]
struct Session {
    ctx: Option<Arc<dyn Context>>,
    /// Mode of the last successful negotiation; a reopen uses it again.
    mode: Option<ModeRequest>,
    empty_waits: u32,
    /// One port reset and, if needed, one sysfs attempt per stall.
    /// Both become available again after enough output buffers.
    port_armed: bool,
    rearm_count: u32,
    target: Option<Target>,
    bus_addr: (u8, u8),
    ids: (u32, u32),
}

struct Proc {
    index: Vec<u8>,
    held: Held,
    st: ProcState,
    codec: Codec,
    interval: u64,
    width: i32,
    height: i32,
}

impl Default for Proc {
    fn default() -> Self {
        // No built-in parameter sets: they come from the camera or the file.
        Proc {
            index: Vec::new(),
            held: Held::default(),
            st: ProcState::default(),
            codec: Codec::H264,
            interval: 0,
            width: 0,
            height: 0,
        }
    }
}

impl Proc {
    /// Keep sets between sessions only for the same selector and mode.
    fn select(&mut self, index: &[u8]) -> bool {
        if self.index == index {
            return false;
        }
        self.index = index.to_vec();
        self.held = Held::default();
        true
    }

    fn cache_entry(&mut self) -> (Key<'_>, &mut Held) {
        let key = Key {
            selector: Some(&self.index),
            codec: self.codec,
            width: self.width,
            height: self.height,
        };
        (key, &mut self.held)
    }

    fn load_sets(&mut self, cache_dir: Option<&Path>) {
        let (key, held) = self.cache_entry();
        let mut lines = Vec::new();
        cache::read(cache_dir, &key, held, &mut lines);
        for line in lines {
            log(&line);
        }
    }
}

#[derive(Default)]
struct Out {
    aus: VecDeque<OutAu>,
    flushing: bool,
}

enum Wait {
    Au(OutAu),
    Flushing,
    Timeout,
}

enum Lookup {
    Found(Arc<dyn Device>),
    NoList,
    NoMatch,
}

#[derive(Default)]
pub struct UvcSrc {
    settings: Mutex<Settings>,
    pub(super) hooks: Mutex<Arc<Hooks>>,
    session: Mutex<Session>,
    /// None means the current handle has not been probed for controls yet.
    ptz: Mutex<Option<PtzState>>,
    dev_slot: Mutex<Option<Arc<UvcDevice>>>,
    proc_: Mutex<Proc>,
    out: Mutex<Out>,
    out_cv: Condvar,
    socket: Mutex<Option<SocketServer>>,
    /// The nominal interval once a negotiation has succeeded.
    latency: Mutex<Option<u64>>,
}

fn logger() -> Log {
    Arc::new(|s: &str| {
        if let Some(rest) = s.strip_prefix("warning: ") {
            gst::warning!(CAT, "{}", rest);
        } else {
            gst::info!(CAT, "{}", s);
        }
    })
}

fn log(s: &str) {
    (logger())(s)
}

/// The GStreamer resource error for a libusb error code.
pub(crate) fn mapped_code(code: i32) -> gst::ResourceError {
    match code {
        ERR_NO_DEVICE => gst::ResourceError::NotFound,
        ERR_BUSY => gst::ResourceError::Busy,
        ERR_NOT_SUPPORTED => gst::ResourceError::Settings,
        ERR_ACCESS => gst::ResourceError::OpenReadWrite,
        _ => gst::ResourceError::Failed,
    }
}

fn codec_id(c: Codec) -> CodecId {
    match c {
        Codec::H264 => CodecId::H264,
        Codec::H265 => CodecId::H265,
    }
}

/// Read a string GValue as raw bytes, so non-UTF-8 text survives.
fn value_bytes(v: &glib::Value) -> Option<Vec<u8>> {
    unsafe {
        let p = glib::gobject_ffi::g_value_get_string(v.to_glib_none().0);
        if p.is_null() {
            None
        } else {
            Some(CStr::from_ptr(p).to_bytes().to_vec())
        }
    }
}

fn bytes_value(b: Option<&[u8]>) -> glib::Value {
    let mut v = glib::Value::from_type(glib::Type::STRING);
    if let Some(b) = b {
        // Interior NUL bytes cannot reach the store through GObject.
        let c = CString::new(b.to_vec()).unwrap_or_default();
        unsafe { glib::gobject_ffi::g_value_set_string(v.to_glib_none_mut().0, c.as_ptr()) };
    }
    v
}

struct SockTarget(glib::WeakRef<super::UvcSrc>);

impl SocketTarget for SockTarget {
    fn state(&self) -> PtzState {
        match self.0.upgrade() {
            Some(o) => o.imp().ptz_state(),
            None => PtzState::default(),
        }
    }
    fn write(&self, w: Which, value: i32) -> bool {
        match self.0.upgrade() {
            Some(o) => o.imp().ptz_write(w, value).is_ok(),
            None => false,
        }
    }
}

impl UvcSrc {
    fn hooks(&self) -> Arc<Hooks> {
        lock(&self.hooks).clone()
    }

    fn post(&self, code: gst::ResourceError, text: &str, debug: &str) {
        let msg = gst::error_msg!(code, ("{}", text), ["{}", debug]);
        self.post_error_message(msg);
    }

    fn post_mapped(&self, what: &str, code: i32) {
        self.post(
            mapped_code(code),
            &format!("{what} failed"),
            &format!("{} ({code})", error_name(code)),
        );
    }

    fn flushing(&self) -> bool {
        lock(&self.out).flushing
    }

    /// Sleep `d`; false when the element is or becomes flushing.
    fn sleep_unless_flushing(&self, d: Duration) -> bool {
        let g = lock(&self.out);
        let (g, _) = self
            .out_cv
            .wait_timeout_while(g, d, |o| !o.flushing)
            .unwrap_or_else(|e| e.into_inner());
        !g.flushing
    }

    fn wait_au_until(&self, until: Instant) -> Wait {
        let mut g = lock(&self.out);
        loop {
            if g.flushing {
                return Wait::Flushing;
            }
            if let Some(au) = g.aus.pop_front() {
                return Wait::Au(au);
            }
            let now = Instant::now();
            if now >= until {
                return Wait::Timeout;
            }
            g = self
                .out_cv
                .wait_timeout(g, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn current_selector(&self) -> Option<Selection> {
        let idx = lock(&self.settings).index.clone();
        Selection::new(idx)
    }

    // ---- device lookup ----

    fn lookup_once(ctx: &Arc<dyn Context>, sel: &Selector) -> Lookup {
        let list = match ctx.devices() {
            Ok(l) => l,
            Err(e) => {
                log(&format!("device enumeration failed: {}", error_name(e)));
                return Lookup::NoList;
            }
        };
        let uvc: Vec<Arc<dyn Device>> = list
            .into_iter()
            .filter(|d| d.config0().map(|c| is_uvc_device(&c)).unwrap_or(false))
            .collect();
        if uvc.is_empty() {
            return Lookup::NoList;
        }
        let found = match sel {
            Selector::Ordinal(n) => uvc.get(*n as usize).cloned(),
            Selector::Vendor(v, p) => uvc
                .iter()
                .find(|d| d.vendor_id() == *v && d.product_id() == *p)
                .cloned(),
            Selector::Bus(b, a) => uvc
                .iter()
                .find(|d| d.bus_number() == *b && d.address() == *a)
                .cloned(),
            // Serial numbers are read only for a serial selector.
            Selector::Serial(s) => uvc
                .iter()
                .find(|d| d.serial_ascii().as_deref() == Some(&s[..]))
                .cloned(),
        };
        found.map_or(Lookup::NoMatch, Lookup::Found)
    }

    fn lookup(&self, ctx: &Arc<dyn Context>, sel: &Selector, deadline: Option<Instant>) -> Lookup {
        let mut wait = Duration::from_millis(25);
        loop {
            let r = Self::lookup_once(ctx, sel);
            let Some(d) = deadline else { return r };
            if matches!(r, Lookup::Found(_)) || Instant::now() >= d {
                return r;
            }
            if !self.sleep_unless_flushing(wait) {
                return r;
            }
            wait = (wait * 2).min(Duration::from_millis(200));
        }
    }

    // ---- start and stop ----

    fn do_start(&self) -> Result<(), Option<gst::ErrorMessage>> {
        let hooks = self.hooks();
        let forced = lock(&self.session).ctx.is_some() || lock(&self.dev_slot).is_some();
        if forced {
            gst::warning!(
                CAT,
                imp = self,
                "device still held from earlier use, cleaning up"
            );
            self.do_stop();
        }
        let mut sess = lock(&self.session);
        // Every start begins with fresh session state.
        sess.empty_waits = 0;
        sess.port_armed = true;
        sess.rearm_count = 0;
        sess.target = None;
        lock(&self.proc_).st.reset_session();
        {
            // Start leaves the flushing state alone. Flushing lasts from
            // `unlock` to the next `unlock_stop`, so only `unlock_stop`
            // clears it.
            let mut o = lock(&self.out);
            o.aus.clear();
        }
        let s = lock(&self.settings).clone();
        let Some(sel) = Selection::new(s.index) else {
            return Err(Some(gst::error_msg!(
                gst::ResourceError::Settings,
                ("invalid device selector in index")
            )));
        };
        let ctx = match hooks.backend.new_context() {
            Ok(c) => c,
            Err(e) => {
                // No message of our own: the failed state change reports it.
                gst::error!(CAT, imp = self, "USB context: {} ({e})", error_name(e));
                return Err(None);
            }
        };
        let deadline = forced.then(|| Instant::now() + Duration::from_millis(s.settle_ms as u64));
        let dev = match self.lookup(&ctx, &sel.selector, deadline) {
            Lookup::Found(d) => d,
            Lookup::NoList => {
                return Err(Some(gst::error_msg!(
                    gst::ResourceError::NotFound,
                    ("no UVC device found")
                )))
            }
            Lookup::NoMatch => {
                return Err(Some(gst::error_msg!(
                    gst::ResourceError::NotFound,
                    ("no UVC device matches the selector")
                )))
            }
        };
        let uvc = match UvcDevice::open_with(&dev, logger(), hooks.stop_step) {
            Ok(u) => u,
            Err(e) => {
                return Err(Some(gst::error_msg!(
                    gst::ResourceError::OpenReadWrite,
                    ("could not open the UVC device"),
                    ["{} ({e})", error_name(e)]
                )))
            }
        };
        sess.ctx = Some(ctx);
        lock(&self.proc_).select(&sel.index);
        sess.bus_addr = (dev.bus_number(), dev.address());
        sess.ids = (dev.vendor_id() as u32, dev.product_id() as u32);
        {
            let mut p = lock(&self.ptz);
            *p = Some(Self::probe_ptz(&uvc));
            *lock(&self.dev_slot) = Some(uvc);
        }
        drop(sess);
        if s.socket {
            self.start_socket(&hooks, s.socket_path);
        }
        Ok(())
    }

    fn start_socket(&self, hooks: &Hooks, path: Option<Vec<u8>>) {
        let (path, _generated) = match path {
            Some(p) => (p, false),
            None => {
                let xdg = match &hooks.xdg {
                    Some(v) => v.clone(),
                    None => std::env::var_os("XDG_RUNTIME_DIR"),
                };
                match socket::default_path(xdg) {
                    // A generated path is stored whether or not the set-up
                    // then succeeds.
                    Ok(p) => {
                        lock(&self.settings).socket_path = Some(p.clone());
                        (p, true)
                    }
                    Err(e) => {
                        log(&format!("warning: control socket not started: {e}"));
                        return;
                    }
                }
            }
        };
        let target: Arc<dyn SocketTarget> = Arc::new(SockTarget(self.obj().downgrade()));
        match SocketServer::start(&path, target, logger(), hooks.client_wait) {
            Ok(srv) => *lock(&self.socket) = Some(srv),
            Err(e) => log(&format!("warning: control socket not started: {e}")),
        }
    }

    fn take_device(&self) -> Option<Arc<UvcDevice>> {
        let _p = lock(&self.ptz);
        lock(&self.dev_slot).take()
    }

    fn do_stop(&self) {
        let srv = lock(&self.socket).take();
        if let Some(mut srv) = srv {
            srv.shutdown();
        }
        let mut sess = lock(&self.session);
        sess.target = None;
        let dev = self.take_device();
        if let Some(d) = &dev {
            d.stop_stream();
        }
        lock(&self.out).aus.clear();
        if let Some(d) = dev {
            d.close();
        }
        sess.ctx = None;
    }

    // ---- payload and transfer rules ----

    fn payload_rule(&self, dev: &UvcDevice, mode: ModeRequest) -> bool {
        let want = lock(&self.settings).max_payload;
        if want == 0 {
            lock(&self.settings).eff_payload = dev.control_state().max_payload();
            return true;
        }
        let v = want.clamp(512, 4_194_304);
        if v != want {
            log(&format!("max-payload {want} raised to {v}"));
        }
        if dev.try_payload(v) {
            lock(&self.settings).eff_payload = v;
            return true;
        }
        log(&format!("device refused max payload {v}, probing again"));
        self.payload_fallback(dev, mode)
    }

    fn payload_fallback(&self, dev: &UvcDevice, mode: ModeRequest) -> bool {
        match dev.probe_exchange(mode) {
            Ok(()) => {
                let v = dev.control_state().max_payload();
                lock(&self.settings).eff_payload = v;
                log(&format!("payload fallback: device proposes {v}"));
                true
            }
            Err(e) => {
                log(&format!("payload fallback probe failed: {}", error_name(e)));
                false
            }
        }
    }

    fn transfer_rule(&self, dev: &UvcDevice) {
        let want = lock(&self.settings).transfers;
        if want == 0 {
            // A fresh device uses automatic sizing. A retry on the same
            // device retains any transfer count already applied to it.
            lock(&self.settings).eff_transfers = dev.requested_transfer_count();
            return;
        }
        let v = want.clamp(2, 100);
        if v != want {
            log(&format!("transfer-buffers {want} changed to {v}"));
        }
        if dev.set_transfer_count(v) {
            lock(&self.settings).eff_transfers = v;
        } else {
            log(&format!("could not set transfer count {v}"));
        }
    }

    // ---- deliveries ----

    fn start_stream(&self, dev: &UvcDevice) -> UsbResult<()> {
        let batch_ms = lock(&self.settings).iso_batch_ms;
        let weak = self.obj().downgrade();
        let deliver: Deliver = Box::new(move |data: Vec<u8>| {
            if let Some(obj) = weak.upgrade() {
                obj.imp().on_delivery(&obj, data);
            }
        });
        dev.start_batched(deliver, batch_ms)
    }

    fn on_delivery(&self, obj: &super::UvcSrc, data: Vec<u8>) {
        // No clock, no processing, no log.
        let Some(clock) = obj.clock() else { return };
        // An empty delivery is logged and changes no state, not even the base
        // time.
        if data.is_empty() {
            log("ignoring empty delivery");
            return;
        }
        let now = unsafe { gst::ffi::gst_clock_get_time(clock.to_glib_none().0) };
        let mut p = lock(&self.proc_);
        if p.st.base_time.is_none() {
            let bt = unsafe {
                gst::ffi::gst_element_get_base_time(
                    obj.upcast_ref::<gst::Element>().to_glib_none().0,
                )
            };
            p.st.base_time = Some(bt);
        }
        // The subtraction wraps if the clock went back behind the base time.
        let arrival = now.wrapping_sub(p.st.base_time.unwrap_or(0));
        let (codec, interval) = (p.codec, p.interval);
        let Proc { held, st, .. } = &mut *p;
        let res = process_frame(data.into(), codec, held, st, arrival, interval);
        for l in &res.log {
            log(l);
        }
        if !res.aus.is_empty() {
            let mut o = lock(&self.out);
            o.aus.extend(res.aus);
            self.out_cv.notify_all();
        }
        if res.write_file {
            let (key, held) = p.cache_entry();
            let mut lines = Vec::new();
            cache::write(self.hooks().cache_dir.as_deref(), &key, held, &mut lines);
            for line in lines {
                log(&line);
            }
        }
    }

    // ---- camera controls ----

    fn probe_ptz(dev: &UvcDevice) -> PtzState {
        let mut p = PtzState::default();
        p.probe(dev);
        p
    }

    fn ptz_state(&self) -> PtzState {
        let mut p = lock(&self.ptz);
        if let Some(state) = *p {
            return state;
        }
        let Some(dev) = lock(&self.dev_slot).clone() else {
            return PtzState::default();
        };
        *p.get_or_insert_with(|| Self::probe_ptz(&dev))
    }

    pub(super) fn ptz_write(&self, w: Which, value: i32) -> Result<(), WriteError> {
        let r = {
            let mut p = lock(&self.ptz);
            let Some(dev) = lock(&self.dev_slot).clone() else {
                return Err(None);
            };
            p.get_or_insert_with(|| Self::probe_ptz(&dev))
                .write(Some(&*dev), w, value)
        };
        if let Err(Some(code)) = r {
            self.post_mapped("camera control", code);
        }
        r
    }

    fn set_ptz(&self, pan: i32, tilt: i32, zoom: i32) -> bool {
        if lock(&self.dev_slot).is_none() {
            return false;
        }
        let st = self.ptz_state();
        let mut any = false;
        let mut ok = true;
        for (w, v) in [(Which::Pan, pan), (Which::Tilt, tilt), (Which::Zoom, zoom)] {
            if st.axis(w).supported {
                any = true;
                if self.ptz_write(w, v).is_err() {
                    ok = false;
                }
            }
        }
        any && ok
    }

    // ---- recovery ----

    fn teardown(&self) {
        if let Some(d) = self.take_device() {
            d.stop_stream();
            d.close();
        }
        lock(&self.out).aus.clear();
    }

    /// Find and open the camera again and start the stream with the mode of the
    /// last negotiation.
    fn reopen(&self, sess: &mut Session, sel: &Selection, deadline: Option<Instant>) -> bool {
        let hooks = self.hooks();
        let (Some(ctx), Some(mode)) = (sess.ctx.clone(), sess.mode) else {
            log("reopen: no context or no negotiated mode");
            return false;
        };
        let passed = || deadline.is_some_and(|d| Instant::now() >= d);
        let dev = match self.lookup(&ctx, &sel.selector, deadline) {
            Lookup::Found(d) => d,
            Lookup::NoList => {
                log("reopen: no UVC device found");
                return false;
            }
            Lookup::NoMatch => {
                log("reopen: no device matches the selector");
                return false;
            }
        };
        if passed() {
            return false;
        }
        let uvc = match UvcDevice::open_with(&dev, logger(), hooks.stop_step) {
            Ok(u) => u,
            Err(e) => {
                log(&format!("reopen: open failed: {}", error_name(e)));
                return false;
            }
        };
        if passed() {
            uvc.close();
            return false;
        }
        if let Err(e) = uvc.probe_exchange(mode) {
            log(&format!("reopen: probe failed: {}", error_name(e)));
            uvc.close();
            return false;
        }
        if !self.payload_rule(&uvc, mode) {
            uvc.close();
            return false;
        }
        {
            let mut p = lock(&self.proc_);
            p.st.reset_reopen();
            if p.select(&sel.index) {
                p.load_sets(hooks.cache_dir.as_deref());
            }
        }
        self.transfer_rule(&uvc);
        if passed() {
            uvc.close();
            return false;
        }
        if let Err(e) = self.start_stream(&uvc) {
            log(&format!("reopen: stream start failed: {}", error_name(e)));
            uvc.close();
            return false;
        }
        sess.bus_addr = (dev.bus_number(), dev.address());
        sess.ids = (dev.vendor_id() as u32, dev.product_id() as u32);
        let mut ptz = lock(&self.ptz);
        // A reset can move the camera and a new selector can pick a different
        // one. Probe on first control use, keeping silent retries free of PTZ I/O.
        *ptz = None;
        *lock(&self.dev_slot) = Some(uvc);
        true
    }

    /// Up to five reopen tries, with waits of 1, 2, 4, 8 and 16 seconds.
    fn reconnect(&self, sess: &mut Session) -> bool {
        let hooks = self.hooks();
        let Some(sel) = self.current_selector() else {
            log("reconnect: invalid selector");
            return false;
        };
        self.teardown();
        for k in 1..=5u32 {
            log(&format!("reconnect try {k} of 5"));
            if !self.sleep_unless_flushing(hooks.wait_unit * (1 << (k - 1))) {
                return false;
            }
            if self.reopen(sess, &sel, None) {
                log("reconnect succeeded");
                return true;
            }
        }
        log("reconnect failed after five tries");
        false
    }

    /// After a port reset: reopen until a frame arrives or the deadline `d`
    /// passes. `reopens` counts the successful ones.
    fn settle(&self, sess: &mut Session, sel: &Selection, d: Instant, reopens: &mut u32) -> bool {
        let hooks = self.hooks();
        let mut wait = Duration::from_millis(25);
        while !self.flushing() && Instant::now() < d {
            if !self.reopen(sess, sel, Some(d)) {
                if !self.sleep_unless_flushing(wait) {
                    return false;
                }
                wait = (wait * 2).min(Duration::from_millis(200));
                continue;
            }
            *reopens += 1;
            let until = d.min(Instant::now() + hooks.wait_unit);
            match self.wait_au_until(until) {
                Wait::Au(au) => {
                    lock(&self.out).aus.push_front(au);
                    return true;
                }
                Wait::Flushing => {
                    // A recovery that fails after its teardown leaves no
                    // open device behind.
                    self.teardown();
                    return false;
                }
                Wait::Timeout => {
                    log("settle: no frame after reopen");
                    self.teardown();
                }
            }
        }
        false
    }

    fn renew_context(&self, sess: &mut Session) -> bool {
        sess.ctx = None;
        match self.hooks().backend.new_context() {
            Ok(c) => {
                sess.ctx = Some(c);
                true
            }
            Err(e) => {
                log(&format!(
                    "port recovery: new USB context failed: {}",
                    error_name(e)
                ));
                false
            }
        }
    }

    /// Reset the camera's port and settle. When that brings no frame and
    /// `deep-port-recovery` is set, re-authorize the camera in sysfs and settle
    /// once more.
    fn port_recovery(&self, sess: &mut Session) -> bool {
        let hooks = self.hooks();
        let Some(sel) = self.current_selector() else {
            log("port recovery: invalid selector");
            return false;
        };
        sess.target = None;
        let dev = lock(&self.dev_slot).clone();
        let Some(dev) = dev else {
            log("port recovery: no open device");
            return false;
        };
        sess.target = recovery::find_target(&hooks.sysfs_root, sess.bus_addr.0, sess.bus_addr.1);
        if sess.target.is_none() {
            log("port recovery: no sysfs target for the device");
        }
        let r = dev.handle().reset_device();
        drop(dev);
        if r != 0 && r != ERR_NOT_FOUND {
            log(&format!("port reset refused: {} ({r})", error_name(r)));
            return false;
        }
        log("port reset issued");
        let settle_ms = lock(&self.settings).settle_ms as u64;
        let started = Instant::now();
        let deadline = started + Duration::from_millis(settle_ms);
        self.teardown();
        if !self.renew_context(sess) {
            return false;
        }
        let mut reopens = 0;
        if self.settle(sess, &sel, deadline, &mut reopens) {
            log("port recovery succeeded");
            return true;
        }
        let deep = lock(&self.settings).deep;
        if !self.flushing() && deep {
            let out = recovery::sysfs_recovery(sess.target.as_ref(), hooks.sysfs_hold);
            log(&format!("sysfs recovery: {}", out.text()));
            if out.acted() {
                if !self.renew_context(sess) {
                    return false;
                }
                let d2 = Instant::now() + Duration::from_millis(settle_ms);
                let ok = self.settle(sess, &sel, d2, &mut reopens);
                log(if ok {
                    "port recovery succeeded after sysfs recovery"
                } else {
                    "port recovery failed after sysfs recovery"
                });
                return ok;
            }
        }
        log(&format!(
            "port recovery failed after {} ms, {} reopens succeeded",
            started.elapsed().as_millis(),
            reopens
        ));
        false
    }

    fn fail_read(&self) -> Result<CreateSuccess, gst::FlowError> {
        if self.flushing() {
            return Err(gst::FlowError::Flushing);
        }
        self.post(
            gst::ResourceError::Read,
            "no frames from the camera",
            "stall not recovered",
        );
        Err(gst::FlowError::Error)
    }

    fn make_buffer(au: OutAu) -> gst::Buffer {
        let mut buf = gst::Buffer::from_mut_slice(au.data);
        {
            let b = buf.get_mut().unwrap();
            if au.delta {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            unsafe {
                let raw = b.as_mut_ptr();
                let none = gst::ffi::GST_CLOCK_TIME_NONE;
                (*raw).pts = au.pts.unwrap_or(none);
                (*raw).dts = au.pts.unwrap_or(none);
                (*raw).duration = au.duration.unwrap_or(none);
                (*raw).offset = au.offset;
                (*raw).offset_end = au.offset + 1;
            }
        }
        buf
    }

    fn do_negotiate(&self) -> Result<(), gst::LoggableError> {
        let Some(dev) = lock(&self.dev_slot).clone() else {
            return Err(gst::loggable_error!(CAT, "no open device"));
        };
        let (vid, pid) = lock(&self.session).ids;
        let Some((list, removed)) = modes::build_modes(&dev.desc, vid, pid) else {
            lock(&self.settings).deliverable = Some(gst::Caps::new_empty());
            self.post(
                gst::ResourceError::Settings,
                "the camera offers no H.264 or H.265 format",
                "no usable format",
            );
            return Err(gst::loggable_error!(CAT, "no usable format"));
        };
        for r in removed {
            log(&r);
        }
        lock(&self.settings).deliverable = Some(list.caps.clone());
        let pad = self.obj().static_pad("src").unwrap();
        if dev.streaming() && pad.current_caps().is_some() {
            // Renegotiation while streaming: keep the running mode and caps.
            return Ok(());
        }
        let tmpl = pad.pad_template_caps();
        let mut q = gst::query::Caps::new(None);
        let a = if pad.peer_query(&mut q) {
            q.result()
                .map(|c| c.intersect(&tmpl))
                .unwrap_or_else(|| tmpl.clone())
        } else {
            tmpl.clone()
        };
        let Some(choice) = modes::choose(&list, &a) else {
            return Err(gst::loggable_error!(CAT, "no acceptable mode"));
        };
        let mode = ModeRequest {
            codec: codec_id(choice.codec),
            width: choice.width as u32,
            height: choice.height as u32,
            interval: choice.interval,
        };
        // During negotiation an invalid-mode result runs the exchange
        // once more; other failures and a second failure end it.
        let r = match dev.probe_exchange(mode) {
            Err(ERR_INVALID_MODE) => dev.probe_exchange(mode),
            r => r,
        };
        if let Err(e) = r {
            return Err(gst::loggable_error!(CAT, "probe failed: {}", error_name(e)));
        }
        if !self.payload_rule(&dev, mode) {
            return Err(gst::loggable_error!(CAT, "payload fallback probe failed"));
        }
        let interval = 1_000_000_000u64 * choice.rate.denom() as u64 / choice.rate.numer() as u64;
        let caps = modes::finish(choice.caps);
        self.obj()
            .set_caps(&caps)
            .map_err(|_| gst::loggable_error!(CAT, "could not set caps {}", caps))?;
        {
            let mut p = lock(&self.proc_);
            if (p.codec, p.width, p.height) != (choice.codec, choice.width, choice.height) {
                p.held = Held::default();
            }
            p.codec = choice.codec;
            p.interval = interval;
            p.width = choice.width;
            p.height = choice.height;
            p.load_sets(self.hooks().cache_dir.as_deref());
        }
        lock(&self.session).mode = Some(mode);
        *lock(&self.latency) = Some(interval);
        Ok(())
    }
}

/// Start without the gst-rs trampoline, so a failure can leave the bus
/// alone.
unsafe extern "C" fn start_trampoline(ptr: *mut gst_base::ffi::GstBaseSrc) -> glib::ffi::gboolean {
    let obj: Borrowed<super::UvcSrc> =
        from_glib_borrow(ptr as *mut <super::UvcSrc as glib::object::ObjectType>::GlibType);
    let imp = obj.imp();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| imp.do_start())) {
        Ok(Ok(())) => glib::ffi::GTRUE,
        Ok(Err(Some(msg))) => {
            imp.post_error_message(msg);
            glib::ffi::GFALSE
        }
        Ok(Err(None)) => glib::ffi::GFALSE,
        Err(_) => {
            gst::error!(CAT, "panic in start");
            glib::ffi::GFALSE
        }
    }
}

#[glib::object_subclass]
impl ObjectSubclass for UvcSrc {
    const NAME: &'static str = "GstLibuvcH264Src";
    type Type = super::UvcSrc;
    type ParentType = gst_base::PushSrc;

    fn class_init(klass: &mut Self::Class) {
        unsafe {
            let k = &mut *(klass as *mut Self::Class as *mut gst_base::ffi::GstBaseSrcClass);
            k.start = Some(start_trampoline);
        }
    }
}

impl ObjectImpl for UvcSrc {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            let rw = glib::ParamFlags::READWRITE;
            vec![
                glib::ParamSpecString::builder("index")
                    .blurb("Device selector")
                    .default_value(Some("0"))
                    .flags(rw)
                    .build(),
                glib::ParamSpecInt::builder("pan")
                    .blurb("Absolute pan")
                    .minimum(-PTZ_RANGE)
                    .maximum(PTZ_RANGE)
                    .default_value(0)
                    .flags(rw)
                    .build(),
                glib::ParamSpecInt::builder("tilt")
                    .blurb("Absolute tilt")
                    .minimum(-PTZ_RANGE)
                    .maximum(PTZ_RANGE)
                    .default_value(0)
                    .flags(rw)
                    .build(),
                glib::ParamSpecInt::builder("zoom")
                    .blurb("Absolute zoom")
                    .minimum(0)
                    .maximum(65535)
                    .default_value(0)
                    .flags(rw)
                    .build(),
                glib::ParamSpecBoolean::builder("control-socket")
                    .blurb("Serve the control socket")
                    .default_value(false)
                    .flags(rw)
                    .build(),
                glib::ParamSpecString::builder("control-socket-path")
                    .blurb("Control socket path")
                    .flags(rw)
                    .build(),
                glib::ParamSpecBoolean::builder("reconnect")
                    .blurb("Reopen the device on a stall")
                    .default_value(false)
                    .flags(rw)
                    .build(),
                glib::ParamSpecUInt::builder("max-payload")
                    .blurb("Requested max payload transfer size")
                    .minimum(0)
                    .maximum(4_194_304)
                    .default_value(0)
                    .flags(rw)
                    .build(),
                glib::ParamSpecUInt::builder("transfer-buffers")
                    .blurb(
                        "USB transfers in flight (0 = automatic). Explicit counts take priority \
                         over batch size.",
                    )
                    .minimum(0)
                    .maximum(255)
                    .default_value(0)
                    .flags(rw)
                    .build(),
                glib::ParamSpecUInt::builder("iso-batch-ms")
                    .blurb(
                        "Target duration per Linux High Speed or SuperSpeed isochronous transfer on next stream \
                         start. Shorter reduces buffering, longer can reduce CPU use. 0 = automatic.",
                    )
                    .maximum(MAX_ISO_BATCH_MS)
                    .flags(rw)
                    .build(),
                glib::ParamSpecUInt::builder("reset-settle-max-ms")
                    .blurb("Reopen budget after a port reset")
                    .minimum(0)
                    .maximum(120_000)
                    .default_value(8000)
                    .flags(rw)
                    .build(),
                glib::ParamSpecUInt::builder("reset-rearm-frames")
                    .blurb("Output buffers before another port reset and optional sysfs recovery")
                    .minimum(1)
                    .maximum(100_000)
                    .default_value(30)
                    .flags(rw)
                    .build(),
                glib::ParamSpecBoolean::builder("auto-port-reset")
                    .blurb("Port reset on a stall")
                    .default_value(true)
                    .flags(rw)
                    .build(),
                glib::ParamSpecBoolean::builder("deep-port-recovery")
                    .blurb("sysfs recovery after a failed port reset")
                    .default_value(false)
                    .flags(rw)
                    .build(),
                glib::ParamSpecBoxed::builder::<gst::Caps>("deliverable-caps")
                    .blurb("Modes the camera can deliver")
                    .flags(glib::ParamFlags::READABLE)
                    .build(),
            ]
        });
        PROPS.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "pan" | "tilt" | "zoom" => {
                let w = match pspec.name() {
                    "pan" => Which::Pan,
                    "tilt" => Which::Tilt,
                    _ => Which::Zoom,
                };
                // Never stored; ignored without a device.
                let _ = self.ptz_write(w, value.get::<i32>().unwrap());
            }
            name => {
                let mut s = lock(&self.settings);
                match name {
                    "index" => s.index = value_bytes(value),
                    "control-socket" => s.socket = value.get().unwrap(),
                    "control-socket-path" => {
                        s.socket_path = value_bytes(value).filter(|b| !b.is_empty())
                    }
                    "reconnect" => s.reconnect = value.get().unwrap(),
                    "max-payload" => s.max_payload = value.get().unwrap(),
                    "transfer-buffers" => s.transfers = value.get().unwrap(),
                    "iso-batch-ms" => s.iso_batch_ms = value.get().unwrap(),
                    "reset-settle-max-ms" => s.settle_ms = value.get().unwrap(),
                    "reset-rearm-frames" => s.rearm = value.get().unwrap(),
                    "auto-port-reset" => s.auto_reset = value.get().unwrap(),
                    "deep-port-recovery" => s.deep = value.get().unwrap(),
                    _ => unreachable!(),
                }
            }
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "pan" => self.ptz_state().pan.cur.to_value(),
            "tilt" => self.ptz_state().tilt.cur.to_value(),
            "zoom" => self.ptz_state().zoom.cur.to_value(),
            name => {
                let s = lock(&self.settings);
                match name {
                    "index" => bytes_value(s.index.as_deref()),
                    "control-socket" => s.socket.to_value(),
                    "control-socket-path" => bytes_value(s.socket_path.as_deref()),
                    "reconnect" => s.reconnect.to_value(),
                    "max-payload" => (if s.eff_payload > 0 {
                        s.eff_payload
                    } else {
                        s.max_payload
                    })
                    .to_value(),
                    "transfer-buffers" => (if s.eff_transfers > 0 {
                        s.eff_transfers
                    } else {
                        s.transfers
                    })
                    .to_value(),
                    "iso-batch-ms" => s.iso_batch_ms.to_value(),
                    "reset-settle-max-ms" => s.settle_ms.to_value(),
                    "reset-rearm-frames" => s.rearm.to_value(),
                    "auto-port-reset" => s.auto_reset.to_value(),
                    "deep-port-recovery" => s.deep.to_value(),
                    "deliverable-caps" => s.deliverable.to_value(),
                    _ => unreachable!(),
                }
            }
        }
    }

    fn signals() -> &'static [glib::subclass::Signal] {
        static SIGNALS: LazyLock<Vec<glib::subclass::Signal>> = LazyLock::new(|| {
            vec![
                glib::subclass::Signal::builder("filter-deliverable-caps")
                    .param_types([
                        gst::Caps::static_type(),
                        u32::static_type(),
                        u32::static_type(),
                    ])
                    .return_type::<gst::Caps>()
                    .run_last()
                    .action()
                    .class_handler(|args| {
                        let caps = args[1].get::<Option<gst::Caps>>().ok().flatten();
                        let vid = args[2].get::<u32>().unwrap_or(0) & 0xFFFF;
                        let pid = args[3].get::<u32>().unwrap_or(0) & 0xFFFF;
                        let Some(caps) = caps else {
                            glib::g_critical!(
                                "libuvch264src",
                                "filter-deliverable-caps: caps must not be NULL"
                            );
                            return Some(None::<gst::Caps>.to_value());
                        };
                        let (out, removed) = quirks::filter_caps(&caps, vid, pid);
                        for r in removed {
                            log(&r);
                        }
                        Some(out.to_value())
                    })
                    .build(),
                glib::subclass::Signal::builder("set-ptz")
                    .param_types([i32::static_type(), i32::static_type(), i32::static_type()])
                    .return_type::<bool>()
                    .run_last()
                    .action()
                    .class_handler(|args| {
                        let obj = args[0].get::<super::UvcSrc>().unwrap();
                        let v = |i: usize| args[i].get::<i32>().unwrap_or(0);
                        Some(obj.imp().set_ptz(v(1), v(2), v(3)).to_value())
                    })
                    .build(),
            ]
        });
        SIGNALS.as_ref()
    }

    fn constructed(&self) {
        self.parent_constructed();
        let obj = self.obj();
        obj.set_live(true);
        obj.set_format(gst::Format::Time);
    }

    fn dispose(&self) {
        // An element dropped without going to NULL still closes the camera.
        self.do_stop();
    }
}

impl GstObjectImpl for UvcSrc {}

impl ElementImpl for UvcSrc {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "UVC H.264/H.265 camera source",
                "Source/Video",
                "Reads H.264 or H.265 from a UVC camera over libusb",
                "Paul Golmann and contributors",
            )
        });
        Some(&*META)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static T: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps: gst::Caps = "video/x-h264, stream-format=(string)byte-stream, alignment=(string)au; \
                                   video/x-h265, stream-format=(string)byte-stream, alignment=(string)au"
                .parse()
                .unwrap();
            vec![gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &caps,
            )
            .unwrap()]
        });
        T.as_ref()
    }

    fn change_state(
        &self,
        t: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        if t == gst::StateChange::PausedToPlaying {
            lock(&self.proc_).st.reset_timestamps();
        }
        self.parent_change_state(t)
    }

    fn set_clock(&self, clock: Option<&gst::Clock>) -> bool {
        if clock.is_some() {
            lock(&self.proc_).st.reset_timestamps();
        }
        self.parent_set_clock(clock)
    }
}

impl BaseSrcImpl for UvcSrc {
    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        self.do_stop();
        Ok(())
    }

    fn is_seekable(&self) -> bool {
        false
    }

    fn negotiate(&self) -> Result<(), gst::LoggableError> {
        self.do_negotiate()
    }

    fn query(&self, query: &mut gst::QueryRef) -> bool {
        if let gst::QueryViewMut::Latency(q) = query.view_mut() {
            // Before the first negotiation, live with 0 and 0.
            let l = gst::ClockTime::from_nseconds(lock(&self.latency).unwrap_or(0));
            q.set(true, l, Some(l));
            return true;
        }
        BaseSrcImplExt::parent_query(self, query)
    }

    fn unlock(&self) -> Result<(), gst::ErrorMessage> {
        lock(&self.out).flushing = true;
        self.out_cv.notify_all();
        Ok(())
    }

    fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
        let mut o = lock(&self.out);
        o.flushing = false;
        o.aus.clear();
        Ok(())
    }
}

impl PushSrcImpl for UvcSrc {
    fn create(
        &self,
        _buffer: Option<&mut gst::BufferRef>,
    ) -> Result<CreateSuccess, gst::FlowError> {
        let hooks = self.hooks();
        let mut sess = lock(&self.session);
        let Some(dev) = lock(&self.dev_slot).clone() else {
            // No stream start on a closed session.
            drop(sess);
            return self.fail_read();
        };
        if !dev.streaming() {
            lock(&self.proc_).st.reset_timestamps();
            self.transfer_rule(&dev);
            let mut r = self.start_stream(&dev);
            if r.is_err() && lock(&self.settings).max_payload > 0 {
                if let Some(mode) = sess.mode {
                    if self.payload_fallback(&dev, mode) {
                        // The transfer rule applies at every stream start.
                        self.transfer_rule(&dev);
                        r = self.start_stream(&dev);
                    }
                }
            }
            if let Err(e) = r {
                drop(sess);
                self.post_mapped("starting the video stream", e);
                return Err(gst::FlowError::Error);
            }
        }
        drop(dev);
        loop {
            match self.wait_au_until(Instant::now() + hooks.wait_unit) {
                Wait::Au(au) => {
                    sess.empty_waits = 0;
                    if !sess.port_armed {
                        sess.rearm_count += 1;
                        if sess.rearm_count >= lock(&self.settings).rearm {
                            sess.port_armed = true;
                        }
                    }
                    return Ok(CreateSuccess::NewBuffer(Self::make_buffer(au)));
                }
                Wait::Flushing => return Err(gst::FlowError::Flushing),
                Wait::Timeout => {
                    sess.empty_waits += 1;
                    if sess.empty_waits < STALL_WAITS {
                        continue;
                    }
                    let s = lock(&self.settings).clone();
                    log(&format!("stall: no frame for {} waits", sess.empty_waits));
                    let ok = if s.reconnect {
                        self.reconnect(&mut sess)
                    } else if s.auto_reset && sess.port_armed {
                        sess.port_armed = false;
                        sess.rearm_count = 0;
                        self.port_recovery(&mut sess)
                    } else {
                        if !s.auto_reset {
                            log("port reset disabled");
                        }
                        false
                    };
                    if ok {
                        sess.empty_waits = 0;
                        continue;
                    }
                    drop(sess);
                    return self.fail_read();
                }
            }
        }
    }
}
