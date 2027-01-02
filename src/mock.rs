// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! In-process mock UVC device for tests. No kernel module, root or hardware.
//!
//! A `MockBackend` holds a shared `World` with scriptable cameras. Every
//! transport call is recorded in the world's call log, errors can be injected
//! per operation, and tests push frames into the running stream.

use crate::descriptors::build::*;
use crate::descriptors::{GUID_H264, GUID_H265};
use crate::transport::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Behaviour of the probe control.
#[derive(Clone, Debug)]
pub struct ProbeModel {
    /// The dwMaxPayloadTransferSize the device answers (0 = echo proposal).
    pub payload: u32,
    /// dwMaxVideoFrameSize the device answers.
    pub frame_size: u32,
    /// Accept a SET_CUR payload exactly (true) or clamp to `payload`.
    pub accept_payload: bool,
    /// When set, GET_CUR answers these (format, frame) indices.
    pub force_indices: Option<(u8, u8)>,
    /// Bytes a GET moves (None = full length).
    pub short_read: Option<usize>,
    /// The next this many probe SET_CURs are answered with a
    /// dwMaxPayloadTransferSize one above the proposal.
    pub bump_payload: u32,
}

impl Default for ProbeModel {
    fn default() -> Self {
        ProbeModel {
            payload: 3072,
            frame_size: 1 << 20,
            accept_payload: true,
            force_indices: None,
            short_read: None,
            bump_payload: 0,
        }
    }
}

pub type PanTiltModel = ([i32; 2], [i32; 2], [i32; 2], [i32; 2]);
pub type FormatSpec<'a> = ([u8; 16], &'a [(u16, u16, &'a [u32])]);

#[derive(Clone, Debug, Default)]
pub struct PtzModel {
    pub pan_tilt: Option<PanTiltModel>, // min, max, res, cur
    pub zoom: Option<(u16, u16, u16, u16)>,
    /// Bytes a GET of pan/tilt moves (None = 8).
    pub pt_len: Option<usize>,
}

#[derive(Clone)]
pub struct CameraSpec {
    pub vid: u16,
    pub pid: u16,
    pub bus: u8,
    pub address: u8,
    pub high_speed: bool,
    pub serial: Option<Vec<u8>>,
    pub config: Vec<u8>,
    pub probe: ProbeModel,
    pub ptz: PtzModel,
}

impl CameraSpec {
    /// A UVC 1.1 H.264 camera with bulk streaming: 1920x1080 at 30 and
    /// 1280x720 at 60/30.
    pub fn h264() -> CameraSpec {
        Self::with_formats(
            0x0110,
            &[(
                GUID_H264,
                &[
                    (1920, 1080, &[333_333][..]),
                    (1280, 720, &[166_666, 333_333][..]),
                ][..],
            )],
            false,
        )
    }

    pub fn h265() -> CameraSpec {
        Self::with_formats(
            0x0110,
            &[(GUID_H265, &[(1920, 1080, &[333_333][..])][..])],
            false,
        )
    }

    /// Build a camera from (guid, [(w, h, discrete intervals)]) formats.
    pub fn with_formats(bcd: u16, formats: &[FormatSpec<'_>], iso: bool) -> CameraSpec {
        let mut fmt = Vec::new();
        for (fi, (guid, frames)) in formats.iter().enumerate() {
            fmt.extend(format_guid(
                0x10,
                fi as u8 + 1,
                frames.len() as u8,
                guid,
                16,
            ));
            for (k, (w, h, ivs)) in frames.iter().enumerate() {
                fmt.extend(frame(
                    0x11,
                    k as u8 + 1,
                    *w,
                    *h,
                    8_000_000,
                    0,
                    Iv::Discrete(ivs),
                ));
            }
        }
        Self::from_vs(bcd, formats.len() as u8, &fmt, iso)
    }

    /// Build a camera around a raw VS format/frame descriptor block.
    pub fn from_vs(bcd: u16, n_formats: u8, fmt: &[u8], iso: bool) -> CameraSpec {
        let mut b = Vec::new();
        b.extend(interface(0, 0, 1, 14, 1));
        b.extend(vc_header(bcd, 48_000_000, &[1]));
        b.extend(input_terminal(1, 0x0201));
        b.extend(output_terminal(2, 1));
        b.extend(endpoint(0x83, 3, 16));
        b.extend(interface(1, 0, if iso { 0 } else { 1 }, 14, 2));
        b.extend(vs_input_header(n_formats, 0x81));
        b.extend_from_slice(fmt);
        if iso {
            b.extend(interface(1, 1, 1, 14, 2));
            b.extend(endpoint(0x81, 5, 1024));
            b.extend(interface(1, 2, 1, 14, 2));
            b.extend(endpoint(0x81, 5, 0x1400));
        } else {
            b.extend(endpoint(0x81, 2, 512));
        }
        CameraSpec {
            vid: 0x1234,
            pid: 0x5678,
            bus: 1,
            address: 4,
            high_speed: false,
            serial: Some(b"SN0001".to_vec()),
            config: config(&b, 2),
            probe: ProbeModel::default(),
            ptz: PtzModel::default(),
        }
    }

    pub fn with_ptz(mut self) -> Self {
        self.ptz.pan_tilt = Some(([-36000, -36000], [36000, 36000], [3600, 3600], [0, 0]));
        self.ptz.zoom = Some((100, 400, 1, 100));
        self
    }
}

pub struct MockStream {
    pub spec: TransferSpec,
    sink: Arc<dyn TransferSink>,
    state: Arc<(Mutex<TState>, Condvar)>,
}

struct TState {
    pending: usize,
    stuck: bool,
}

struct MockTransfers {
    state: Arc<(Mutex<TState>, Condvar)>,
}

impl Transfers for MockTransfers {
    fn cancel(&self) {
        let mut s = self.state.0.lock().unwrap();
        if !s.stuck {
            s.pending = 0;
        }
        self.state.1.notify_all();
    }
    fn pending(&self) -> usize {
        self.state.0.lock().unwrap().pending
    }
    fn wait_pending(&self, timeout: Duration) -> usize {
        let s = self.state.0.lock().unwrap();
        let before = s.pending;
        let (s, _) = self
            .state
            .1
            .wait_timeout_while(s, timeout, |s| s.pending == before && s.pending > 0)
            .unwrap();
        s.pending
    }
}

struct DevState {
    spec: CameraSpec,
    present: bool,
    open_handles: usize,
    probe: [u8; 34],
    commit: Option<[u8; 34]>,
    claimed: Vec<u8>,
    alt: HashMap<u8, u8>,
}

/// Shared mock state.
pub struct World {
    devs: Mutex<Vec<DevState>>,
    log: Mutex<Vec<String>>,
    fail: Mutex<HashMap<String, Vec<i32>>>,
    streams: Mutex<Vec<(usize, Arc<MockStream>)>>,
    stream_cv: Condvar,
    stuck_transfers: Mutex<bool>,
    /// Number of reset_device calls that make the device vanish and come back
    /// under a new address.
    pub reenumerate_on_reset: Mutex<bool>,
    /// A control transfer whose key starts with the prefix is delayed by the
    /// duration, or held until `release_controls` when it is None.
    hold: Mutex<Option<(String, Option<Duration>)>>,
    released: Mutex<bool>,
    released_cv: Condvar,
    /// Control transfers in flight now and at most, and the order in
    /// which they began and ended.
    inflight: AtomicUsize,
    max_inflight: AtomicUsize,
    ctl_order: Mutex<Vec<String>>,
}

impl World {
    pub fn new(cams: Vec<CameraSpec>) -> Arc<World> {
        Arc::new(World {
            devs: Mutex::new(
                cams.into_iter()
                    .map(|spec| DevState {
                        spec,
                        present: true,
                        open_handles: 0,
                        probe: [0; 34],
                        commit: None,
                        claimed: vec![],
                        alt: HashMap::new(),
                    })
                    .collect(),
            ),
            log: Mutex::new(vec![]),
            fail: Mutex::new(HashMap::new()),
            streams: Mutex::new(vec![]),
            stream_cv: Condvar::new(),
            stuck_transfers: Mutex::new(false),
            reenumerate_on_reset: Mutex::new(false),
            hold: Mutex::new(None),
            released: Mutex::new(false),
            released_cv: Condvar::new(),
            inflight: AtomicUsize::new(0),
            max_inflight: AtomicUsize::new(0),
            ctl_order: Mutex::new(vec![]),
        })
    }

    /// Delay (Some) or hold (None) the control transfers whose key, such as
    /// `SET_CUR sel=0x0b`, starts with `prefix`.
    pub fn hold_controls(&self, prefix: &str, delay: Option<Duration>) {
        *self.released.lock().unwrap() = false;
        *self.hold.lock().unwrap() = Some((prefix.to_string(), delay));
    }

    /// End a hold and let held control transfers finish.
    pub fn release_controls(&self) {
        *self.hold.lock().unwrap() = None;
        *self.released.lock().unwrap() = true;
        self.released_cv.notify_all();
    }

    /// The most control transfers that were ever in flight at once.
    pub fn max_inflight_controls(&self) -> usize {
        self.max_inflight.load(Ordering::SeqCst)
    }

    /// Control transfers now in flight.
    pub fn inflight_controls(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }

    /// `begin <key>` and `end <key>` in the order control transfers began
    /// and ended.
    pub fn control_order(&self) -> Vec<String> {
        self.ctl_order.lock().unwrap().clone()
    }

    fn record(&self, s: String) {
        self.log.lock().unwrap().push(s);
    }

    pub fn calls(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    pub fn clear_calls(&self) {
        self.log.lock().unwrap().clear();
    }

    /// Make the next calls of `op` fail with `code`, one entry per call.
    pub fn fail(&self, op: &str, codes: &[i32]) {
        self.fail
            .lock()
            .unwrap()
            .entry(op.to_string())
            .or_default()
            .extend_from_slice(codes);
    }

    /// Make every call of `op` fail with `code` until cleared.
    pub fn fail_always(&self, op: &str, code: i32) {
        self.fail(op, &[code; 10_000]);
    }

    pub fn clear_failures(&self) {
        self.fail.lock().unwrap().clear();
    }

    fn take_fail(&self, op: &str) -> Option<i32> {
        let mut f = self.fail.lock().unwrap();
        let v = f.get_mut(op)?;
        if v.is_empty() {
            None
        } else {
            Some(v.remove(0))
        }
    }

    pub fn set_stuck_transfers(&self, stuck: bool) {
        *self.stuck_transfers.lock().unwrap() = stuck;
    }

    pub fn update<F: FnOnce(&mut CameraSpec)>(&self, idx: usize, f: F) {
        f(&mut self.devs.lock().unwrap()[idx].spec)
    }

    pub fn committed(&self, idx: usize) -> Option<[u8; 34]> {
        self.devs.lock().unwrap()[idx].commit
    }

    pub fn open_handles(&self, idx: usize) -> usize {
        self.devs.lock().unwrap()[idx].open_handles
    }

    pub fn claimed(&self, idx: usize) -> Vec<u8> {
        self.devs.lock().unwrap()[idx].claimed.clone()
    }

    /// Remove the device: its transfers end and opens fail.
    pub fn unplug(&self, idx: usize) {
        self.devs.lock().unwrap()[idx].present = false;
        let streams = self.streams.lock().unwrap();
        for (d, s) in streams.iter() {
            if *d == idx {
                let mut st = s.state.0.lock().unwrap();
                st.pending = 0;
                s.state.1.notify_all();
            }
        }
    }

    pub fn replug(&self, idx: usize) {
        self.devs.lock().unwrap()[idx].present = true;
    }

    /// The newest live stream of device `idx`, waiting up to `timeout`.
    pub fn wait_stream(&self, idx: usize, timeout: Duration) -> Option<Arc<MockStream>> {
        let g = self.streams.lock().unwrap();
        let (g, _) = self
            .stream_cv
            .wait_timeout_while(g, timeout, |v| {
                !v.iter().any(|(d, s)| *d == idx && s.live())
            })
            .unwrap();
        g.iter()
            .rev()
            .find(|(d, s)| *d == idx && s.live())
            .map(|(_, s)| s.clone())
    }

    pub fn stream_count(&self, idx: usize) -> usize {
        self.streams
            .lock()
            .unwrap()
            .iter()
            .filter(|(d, s)| *d == idx && s.spec.kind != TransferKind::Interrupt { length: 32 })
            .count()
    }

    /// Push one frame to device `idx` as 2-byte-header payloads.
    pub fn push_frame(&self, idx: usize, data: &[u8]) -> bool {
        match self.wait_stream(idx, Duration::from_secs(5)) {
            Some(s) => {
                s.push_frame(data);
                true
            }
            None => false,
        }
    }
}

impl MockStream {
    fn live(&self) -> bool {
        !matches!(self.spec.kind, TransferKind::Interrupt { .. })
            && self.state.0.lock().unwrap().pending > 0
    }

    /// Hand raw payloads to the sink as one completed transfer each.
    pub fn push_payloads(&self, payloads: &[Vec<u8>]) {
        for p in payloads {
            if !self.live() {
                return;
            }
            self.sink.transfer_completed(&[Ok(p.as_slice())]);
        }
    }

    pub fn push_iso(&self, packets: &[Result<Vec<u8>, ()>]) {
        let v: Vec<Result<&[u8], ()>> = packets
            .iter()
            .map(|p| p.as_ref().map(|d| d.as_slice()).map_err(|_| ()))
            .collect();
        self.sink.transfer_completed(&v);
    }

    /// One frame: FID toggles per frame, EOF on the last payload.
    pub fn push_frame(&self, data: &[u8]) {
        static FID: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
        let fid = FID.fetch_xor(1, std::sync::atomic::Ordering::SeqCst) & 1;
        let chunk = 1000;
        let n = data.len().div_ceil(chunk).max(1);
        let mut out = Vec::new();
        for k in 0..n {
            let part = &data[(k * chunk).min(data.len())..((k + 1) * chunk).min(data.len())];
            let mut p = vec![2u8, fid | if k + 1 == n { 2 } else { 0 }];
            p.extend_from_slice(part);
            out.push(p);
        }
        self.push_payloads(&out);
    }
}

pub struct MockBackend {
    pub world: Arc<World>,
}

impl MockBackend {
    pub fn new(world: Arc<World>) -> Arc<MockBackend> {
        Arc::new(MockBackend { world })
    }
}

impl Backend for MockBackend {
    fn new_context(&self) -> UsbResult<Arc<dyn Context>> {
        self.world.record("new_context".into());
        if let Some(e) = self.world.take_fail("new_context") {
            return Err(e);
        }
        Ok(Arc::new(MockContext {
            world: self.world.clone(),
        }))
    }
}

struct MockContext {
    world: Arc<World>,
}

impl Context for MockContext {
    fn devices(&self) -> UsbResult<Vec<Arc<dyn Device>>> {
        self.world.record("devices".into());
        if let Some(e) = self.world.take_fail("devices") {
            return Err(e);
        }
        let devs = self.world.devs.lock().unwrap();
        Ok(devs
            .iter()
            .enumerate()
            .filter(|(_, d)| d.present)
            .map(|(i, d)| {
                Arc::new(MockDevice {
                    world: self.world.clone(),
                    idx: i,
                    spec: d.spec.clone(),
                }) as Arc<dyn Device>
            })
            .collect())
    }
}

struct MockDevice {
    world: Arc<World>,
    idx: usize,
    spec: CameraSpec,
}

impl Device for MockDevice {
    fn bus_number(&self) -> u8 {
        self.spec.bus
    }
    fn address(&self) -> u8 {
        self.spec.address
    }
    fn vendor_id(&self) -> u16 {
        self.spec.vid
    }
    fn product_id(&self) -> u16 {
        self.spec.pid
    }
    fn high_speed(&self) -> bool {
        self.spec.high_speed
    }
    fn config0(&self) -> UsbResult<Vec<u8>> {
        Ok(self.spec.config.clone())
    }
    fn serial_ascii(&self) -> Option<Vec<u8>> {
        self.world.record(format!("serial {}", self.idx));
        self.spec.serial.clone()
    }
    fn open(&self) -> UsbResult<Arc<dyn Handle>> {
        self.world.record(format!("open {}", self.idx));
        if let Some(e) = self.world.take_fail("open") {
            return Err(e);
        }
        let mut devs = self.world.devs.lock().unwrap();
        if !devs[self.idx].present {
            return Err(ERR_NO_DEVICE);
        }
        devs[self.idx].open_handles += 1;
        Ok(Arc::new(MockHandle {
            world: self.world.clone(),
            idx: self.idx,
            closed: Mutex::new(false),
        }))
    }
}

struct MockHandle {
    world: Arc<World>,
    idx: usize,
    closed: Mutex<bool>,
}

impl MockHandle {
    fn simple(&self, op: &str, iface: u8) -> i32 {
        self.world.record(format!("{op} {iface}"));
        if let Some(e) = self.world.take_fail(op) {
            return e;
        }
        if !self.world.devs.lock().unwrap()[self.idx].present {
            return ERR_NO_DEVICE;
        }
        0
    }
}

fn req_name(r: u8) -> &'static str {
    match r {
        0x01 => "SET_CUR",
        0x81 => "GET_CUR",
        0x82 => "GET_MIN",
        0x83 => "GET_MAX",
        0x84 => "GET_RES",
        _ => "REQ?",
    }
}

impl Handle for MockHandle {
    fn detach_kernel_driver(&self, iface: u8) -> i32 {
        self.simple("detach", iface)
    }
    fn attach_kernel_driver(&self, iface: u8) -> i32 {
        self.simple("attach", iface)
    }
    fn claim_interface(&self, iface: u8) -> i32 {
        let r = self.simple("claim", iface);
        if r == 0 {
            self.world.devs.lock().unwrap()[self.idx]
                .claimed
                .push(iface);
        }
        r
    }
    fn release_interface(&self, iface: u8) -> i32 {
        let r = self.simple("release", iface);
        self.world.devs.lock().unwrap()[self.idx]
            .claimed
            .retain(|i| *i != iface);
        r
    }
    fn set_alt_setting(&self, iface: u8, alt: u8) -> i32 {
        self.world.record(format!("set_alt {iface} {alt}"));
        if let Some(e) = self.world.take_fail("set_alt") {
            return e;
        }
        self.world.devs.lock().unwrap()[self.idx]
            .alt
            .insert(iface, alt);
        0
    }
    fn control(
        &self,
        rt: u8,
        req: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        _timeout: u32,
    ) -> UsbResult<usize> {
        let sel = (value >> 8) as u8;
        let key = format!(
            "{} sel={:#04x} idx={:#06x} len={}",
            req_name(req),
            sel,
            index,
            data.len()
        );
        let mut entry = format!("control {key}");
        if req == 0x01 {
            entry.push_str(&format!(" data={}", hex(data)));
        }
        self.world.record(entry);
        let w = &self.world;
        let short = format!("{} sel={:#04x}", req_name(req), sel);
        let now = w.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        w.max_inflight.fetch_max(now, Ordering::SeqCst);
        w.ctl_order.lock().unwrap().push(format!("begin {short}"));
        struct End<'a>(&'a World, String);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                self.0
                    .ctl_order
                    .lock()
                    .unwrap()
                    .push(format!("end {}", self.1));
                self.0.inflight.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _end = End(w, short.clone());
        let hold = w.hold.lock().unwrap().clone();
        if let Some((prefix, delay)) = hold {
            if short.starts_with(&prefix) {
                match delay {
                    Some(d) => std::thread::sleep(d),
                    None => {
                        let g = w.released.lock().unwrap();
                        drop(w.released_cv.wait_while(g, |r| !*r).unwrap());
                    }
                }
            }
        }
        for k in [
            format!("control {} sel={:#04x}", req_name(req), sel),
            "control".to_string(),
        ] {
            if let Some(e) = self.world.take_fail(&k) {
                return Err(e);
            }
        }
        let mut devs = self.world.devs.lock().unwrap();
        let d = &mut devs[self.idx];
        if !d.present {
            return Err(ERR_NO_DEVICE);
        }
        let vc_request = index & 0xff == 0;
        if !vc_request {
            // VideoStreaming probe / commit.
            let len = data.len();
            match (req, sel) {
                (0x01, 0x01) => {
                    let mut p = d.probe;
                    p[..len].copy_from_slice(data);
                    let m = &d.spec.probe;
                    let asked = u32::from_le_bytes([p[22], p[23], p[24], p[25]]);
                    let mut pay = if m.accept_payload && asked != 0 {
                        asked
                    } else if m.payload != 0 {
                        m.payload
                    } else {
                        asked
                    };
                    if m.bump_payload > 0 {
                        pay = asked.wrapping_add(1);
                        d.spec.probe.bump_payload -= 1;
                    }
                    let m = &d.spec.probe;
                    p[22..26].copy_from_slice(&pay.to_le_bytes());
                    p[18..22].copy_from_slice(&m.frame_size.to_le_bytes());
                    if let Some((f, fr)) = m.force_indices {
                        p[2] = f;
                        p[3] = fr;
                    }
                    d.probe = p;
                    Ok(len)
                }
                (0x01, 0x02) => {
                    let mut c = d.probe;
                    c[..len].copy_from_slice(data);
                    d.commit = Some(c);
                    Ok(len)
                }
                (0x81, 0x01) | (0x83, 0x01) | (0x82, 0x01) => {
                    let mut p = d.probe;
                    if req == 0x83 {
                        p = [0; 34];
                        p[22..26].copy_from_slice(&d.spec.probe.payload.to_le_bytes());
                        p[18..22].copy_from_slice(&d.spec.probe.frame_size.to_le_bytes());
                    }
                    let n = d.spec.probe.short_read.unwrap_or(len).min(len);
                    data[..n].copy_from_slice(&p[..n]);
                    Ok(n)
                }
                _ => Err(ERR_PIPE),
            }
        } else {
            let ptz = &mut d.spec.ptz;
            match sel {
                0x0D => {
                    let Some((min, max, res, cur)) = ptz.pan_tilt.as_mut() else {
                        return Err(ERR_PIPE);
                    };
                    let v = match req {
                        0x82 => *min,
                        0x83 => *max,
                        0x84 => *res,
                        0x81 => *cur,
                        0x01 => {
                            if data.len() >= 8 {
                                cur[0] = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                                cur[1] = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                            }
                            return Ok(data.len());
                        }
                        _ => return Err(ERR_PIPE),
                    };
                    let mut b = [0u8; 8];
                    b[..4].copy_from_slice(&v[0].to_le_bytes());
                    b[4..].copy_from_slice(&v[1].to_le_bytes());
                    let n = ptz.pt_len.unwrap_or(8).min(data.len());
                    data[..n].copy_from_slice(&b[..n]);
                    Ok(n)
                }
                0x0B => {
                    let Some((min, max, res, cur)) = ptz.zoom.as_mut() else {
                        return Err(ERR_PIPE);
                    };
                    let v = match req {
                        0x82 => *min,
                        0x83 => *max,
                        0x84 => *res,
                        0x81 => *cur,
                        0x01 => {
                            if data.len() >= 2 {
                                *cur = u16::from_le_bytes([data[0], data[1]]);
                            }
                            return Ok(data.len());
                        }
                        _ => return Err(ERR_PIPE),
                    };
                    let n = 2.min(data.len());
                    data[..n].copy_from_slice(&v.to_le_bytes()[..n]);
                    Ok(n)
                }
                _ => Err(ERR_PIPE),
            }
        }
        .inspect(|_| {
            let _ = rt;
        })
    }
    fn reset_device(&self) -> i32 {
        self.world.record("reset_device".into());
        if let Some(e) = self.world.take_fail("reset_device") {
            return e;
        }
        0
    }
    fn submit(
        &self,
        spec: &TransferSpec,
        sink: Arc<dyn TransferSink>,
    ) -> UsbResult<Arc<dyn Transfers>> {
        self.world.record(format!("submit {:?}", spec));
        let op = if matches!(spec.kind, TransferKind::Interrupt { .. }) {
            "submit_interrupt"
        } else {
            "submit"
        };
        if let Some(e) = self.world.take_fail(op) {
            return Err(e);
        }
        if !self.world.devs.lock().unwrap()[self.idx].present {
            return Err(ERR_NO_DEVICE);
        }
        let state = Arc::new((
            Mutex::new(TState {
                pending: spec.count as usize,
                stuck: *self.world.stuck_transfers.lock().unwrap(),
            }),
            Condvar::new(),
        ));
        let s = Arc::new(MockStream {
            spec: spec.clone(),
            sink,
            state: state.clone(),
        });
        self.world.streams.lock().unwrap().push((self.idx, s));
        self.world.stream_cv.notify_all();
        Ok(Arc::new(MockTransfers { state }))
    }
    fn close(&self) {
        let mut c = self.closed.lock().unwrap();
        if !*c {
            *c = true;
            self.world.record("close".into());
            self.world.devs.lock().unwrap()[self.idx].open_handles -= 1;
        }
    }
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}
