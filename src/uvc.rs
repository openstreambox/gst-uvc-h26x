// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! UVC device layer: open and close, probe and commit, stream start and stop,
//! payload assembly and frame delivery.

use crate::descriptors::{self, Descriptors, GUID_H264, GUID_H265};
use crate::modes::same_interval;
use crate::transport::*;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const SET_CUR: u8 = 0x01;
pub const GET_CUR: u8 = 0x81;
pub const GET_MIN: u8 = 0x82;
pub const GET_MAX: u8 = 0x83;
pub const GET_RES: u8 = 0x84;
pub const RT_SET: u8 = 0x21;
pub const RT_GET: u8 = 0xA1;
pub const VS_PROBE: u8 = 0x01;
pub const VS_COMMIT: u8 = 0x02;
pub const DEFAULT_TRANSFERS: u32 = 100;
const DEFAULT_ISO_PACKETS: u32 = 32;
const ISO_QUEUE_PACKETS: u32 = DEFAULT_TRANSFERS * DEFAULT_ISO_PACKETS;
const AUTO_BATCH_MS: u32 = 12;
/// The most bytes collected for one frame, even if the camera announces more.
/// The largest picture of level 6.2 in H.264 and H.265 has 35 651 584 luma
/// samples. In 4:2:0 with 10 bits it takes 63.75 MiB without any compression.
const MAX_FRAME: u32 = 64 << 20;

// High Speed and SuperSpeed bInterval=1 deliver eight packets per millisecond.
// Round down to whole milliseconds unless the frame itself allows less than one.
fn batch_packets(frame: u32, interval: u32, ms: u32, requested_count: u32) -> u32 {
    let base = frame.min(DEFAULT_ISO_PACKETS);
    if ms == 0 {
        if requested_count != 0 {
            return base;
        }
        let mut batch = (frame / 8).min(interval / 30_000).min(AUTO_BATCH_MS);
        // Avoid alternating delivery gaps when 10 ms tiles a frame exactly
        // and the full automatic batch does not (e.g. 40 ms frames).
        if batch == AUTO_BATCH_MS
            && interval.is_multiple_of(100_000)
            && !interval.is_multiple_of(AUTO_BATCH_MS * 10_000)
        {
            batch = 10;
        }
        return base.max(batch * 8);
    }
    // Frame intervals use 100 ns units. Limit explicit durations to half a
    // frame and keep the requested number of transfers within the queue.
    let packets = (ms * 8)
        .min(frame)
        .min((interval / 2500).max(1))
        .min(ISO_QUEUE_PACKETS / requested_count.max(1));
    if packets < 8 {
        packets
    } else {
        packets / 8 * 8
    }
}

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The probe and commit control state (34 bytes; the first 26 or 34 travel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlState(pub [u8; 34]);

impl Default for ControlState {
    fn default() -> Self {
        ControlState([0; 34])
    }
}

impl ControlState {
    pub fn hint(&self) -> u16 {
        u16::from_le_bytes([self.0[0], self.0[1]])
    }
    pub fn format_index(&self) -> u8 {
        self.0[2]
    }
    pub fn frame_index(&self) -> u8 {
        self.0[3]
    }
    pub fn frame_interval(&self) -> u32 {
        self.u32(4)
    }
    fn same_mode(&self, proposal: &Self) -> bool {
        self.format_index() == proposal.format_index()
            && self.frame_index() == proposal.frame_index()
            && same_interval(proposal.frame_interval(), self.frame_interval())
    }
    pub fn max_frame_size(&self) -> u32 {
        self.u32(18)
    }
    pub fn max_payload(&self) -> u32 {
        self.u32(22)
    }
    pub fn clock(&self) -> u32 {
        self.u32(26)
    }
    fn u32(&self, o: usize) -> u32 {
        u32::from_le_bytes([self.0[o], self.0[o + 1], self.0[o + 2], self.0[o + 3]])
    }
    fn set_u32(&mut self, o: usize, v: u32) {
        self.0[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    pub fn set_hint(&mut self, v: u16) {
        self.0[0..2].copy_from_slice(&v.to_le_bytes());
    }
    pub fn set_format_frame(&mut self, f: u8, fr: u8) {
        self.0[2] = f;
        self.0[3] = fr;
    }
    pub fn set_frame_interval(&mut self, v: u32) {
        self.set_u32(4, v)
    }
    pub fn set_max_frame_size(&mut self, v: u32) {
        self.set_u32(18, v)
    }
    pub fn set_max_payload(&mut self, v: u32) {
        self.set_u32(22, v)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecId {
    H264,
    H265,
}

impl CodecId {
    pub fn guid(self) -> &'static [u8; 16] {
        match self {
            CodecId::H264 => &GUID_H264,
            CodecId::H265 => &GUID_H265,
        }
    }
}

/// Requested mode for the probe exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeRequest {
    pub codec: CodecId,
    pub width: u32,
    pub height: u32,
    /// Exact descriptor interval, in 100 ns units.
    pub interval: u32,
}

/// Frame delivery callback; called on the delivery thread.
pub type Deliver = Box<dyn FnMut(Vec<u8>) + Send>;

struct DeliveryQueue {
    frames: VecDeque<Vec<u8>>,
    stop: bool,
}

struct Shared {
    q: Mutex<DeliveryQueue>,
    cv: Condvar,
}

/// Builds frames from payloads.
struct Assembler {
    max_frame: u32,
    buf: Vec<u8>,
    bad: bool,
    fid: u8,
    shared: Arc<Shared>,
}

impl Assembler {
    fn complete(&mut self) {
        let frame = std::mem::take(&mut self.buf);
        let bad = std::mem::replace(&mut self.bad, false);
        // Deliver every good frame, in order; drop bad frames.
        if !bad {
            let mut q = self.shared.q.lock().unwrap();
            if !q.stop {
                q.frames.push_back(frame);
                self.shared.cv.notify_all();
            }
        }
    }

    fn payload(&mut self, p: &[u8]) {
        if p.is_empty() {
            return;
        }
        let hlen = p[0] as usize;
        if p.len() < hlen {
            return;
        }
        let mut eof = false;
        if hlen >= 2 {
            let bits = p[1];
            // The error bit marks the frame being built bad
            // and the frame identifier of that payload is neither compared
            // nor remembered.
            if bits & 0x40 != 0 {
                self.bad = true;
                return;
            }
            let fid = bits & 1;
            if fid != self.fid && !self.buf.is_empty() {
                self.complete();
            }
            self.fid = fid;
            eof = bits & 0x02 != 0;
        }
        if p.len() > hlen {
            let data = &p[hlen..];
            let room = (self.max_frame as usize).saturating_sub(self.buf.len());
            let take = data.len().min(room);
            self.buf.extend_from_slice(&data[..take]);
            if eof || self.buf.len() >= self.max_frame as usize {
                self.complete();
            }
        }
    }
}

struct StreamSink {
    asm: Mutex<Assembler>,
}

impl TransferSink for StreamSink {
    fn transfer_completed(&self, payloads: &[Result<&[u8], ()>]) {
        let mut a = self.asm.lock().unwrap();
        for p in payloads {
            match p {
                Ok(d) => a.payload(d),
                Err(()) => a.bad = true,
            }
        }
    }
}

struct NullSink;
impl TransferSink for NullSink {
    fn transfer_completed(&self, _: &[Result<&[u8], ()>]) {}
}

struct RunningStream {
    transfers: Arc<dyn Transfers>,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    interface: u8,
}

/// Wait for a stopped stream's transfers: one-second steps, give up after the fifth
/// step in which no transfer ended. Returns true when all transfers ended.
pub fn wait_transfers_stream(t: &dyn Transfers, step: Duration) -> bool {
    let mut misses = 0;
    let mut before = t.pending();
    while before > 0 {
        let after = t.wait_pending(step);
        if after == 0 {
            return true;
        }
        if after >= before {
            misses += 1;
            if misses >= 5 {
                return false;
            }
        }
        before = after;
    }
    true
}

fn wait_transfers_deadline(t: &dyn Transfers, total: Duration) -> bool {
    let end = std::time::Instant::now() + total;
    loop {
        if t.pending() == 0 {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= end {
            return false;
        }
        t.wait_pending(end - now);
    }
}

/// One opened UVC device.
pub struct UvcDevice {
    handle: Arc<dyn Handle>,
    high_speed: bool,
    pub desc: Descriptors,
    claimed: Mutex<BTreeSet<u8>>,
    intr: Mutex<Option<Arc<dyn Transfers>>>,
    pub ctrl: Mutex<ControlState>,
    /// Held for the length of every control transfer, so probe,
    /// commit and camera-control requests never overlap.
    xfer: Mutex<()>,
    /// VideoStreaming interface of the last probe match.
    stream_iface: Mutex<Option<usize>>,
    stream: Mutex<Option<RunningStream>>,
    transfer_count: AtomicU32,
    /// Set when a stop or cancel gave up with transfers pending.
    keep: AtomicBool,
    closed: AtomicBool,
    pub stop_step: Duration,
    log: Log,
}

impl UvcDevice {
    /// Open the device, parse its descriptors, claim the VideoControl interface
    /// and listen on its interrupt endpoint. The interrupt data is ignored.
    pub fn open(dev: &Arc<dyn Device>, log: Log) -> UsbResult<Arc<UvcDevice>> {
        Self::open_with(dev, log, Duration::from_secs(1))
    }

    pub fn open_with(
        dev: &Arc<dyn Device>,
        log: Log,
        stop_step: Duration,
    ) -> UsbResult<Arc<UvcDevice>> {
        let handle = dev.open()?;
        let cfg = match dev.config0() {
            Ok(c) => c,
            Err(e) => {
                handle.close();
                return Err(e);
            }
        };
        let desc = match descriptors::parse(&cfg) {
            Ok(d) => d,
            Err(why) => {
                log(&format!("descriptor parse failed: {why}"));
                handle.close();
                return Err(ERR_OTHER);
            }
        };
        let d = Arc::new(UvcDevice {
            handle,
            high_speed: cfg!(target_os = "linux") && dev.high_speed(),
            desc,
            claimed: Mutex::new(BTreeSet::new()),
            intr: Mutex::new(None),
            ctrl: Mutex::new(ControlState::default()),
            xfer: Mutex::new(()),
            stream_iface: Mutex::new(None),
            stream: Mutex::new(None),
            transfer_count: AtomicU32::new(0),
            keep: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            stop_step,
            log,
        });
        let vc = d.desc.vc_interface;
        let r = d.claim(vc);
        if r != 0 {
            d.handle.close();
            d.closed.store(true, Ordering::SeqCst);
            return Err(r);
        }
        if d.desc.vc_interrupt_endpoint != 0 {
            let spec = TransferSpec {
                endpoint: d.desc.vc_interrupt_endpoint,
                kind: TransferKind::Interrupt { length: 32 },
                count: 1,
                timeout_ms: 0,
            };
            match d.handle.submit(&spec, Arc::new(NullSink)) {
                Ok(t) => *d.intr.lock().unwrap() = Some(t),
                Err(e) => {
                    d.release_iface(vc);
                    d.handle.close();
                    d.closed.store(true, Ordering::SeqCst);
                    return Err(e);
                }
            }
        }
        Ok(d)
    }

    /// Detach the kernel driver and claim an interface, once.
    fn claim(&self, iface: u8) -> i32 {
        let mut c = self.claimed.lock().unwrap();
        if c.contains(&iface) {
            return 0;
        }
        let r = self.handle.detach_kernel_driver(iface);
        if r != 0 && r != ERR_NOT_FOUND && r != ERR_NOT_SUPPORTED {
            return r;
        }
        let r = self.handle.claim_interface(iface);
        if r == 0 {
            c.insert(iface);
        }
        r
    }

    fn release_iface(&self, iface: u8) {
        let mut c = self.claimed.lock().unwrap();
        if !c.remove(&iface) {
            return;
        }
        let _ = self.handle.set_alt_setting(iface, 0);
        if self.handle.release_interface(iface) == 0 {
            let _ = self.handle.attach_kernel_driver(iface);
        }
    }

    pub fn handle(&self) -> &Arc<dyn Handle> {
        &self.handle
    }

    pub fn is_kept(&self) -> bool {
        self.keep.load(Ordering::SeqCst)
    }

    /// Stop the stream, give the interfaces back to the kernel driver and close.
    /// With transfers still pending the device stays open and claimed, because
    /// closing it would free memory libusb still uses.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_stream();
        if let Some(t) = self.intr.lock().unwrap().take() {
            t.cancel();
            if !wait_transfers_deadline(&*t, Duration::from_millis(500)) {
                self.keep.store(true, Ordering::SeqCst);
            }
        }
        if self.keep.load(Ordering::SeqCst) {
            (self.log)("transfers still pending: keeping the device claimed");
            return;
        }
        let vc = self.desc.vc_interface;
        let ifaces: Vec<u8> = self.claimed.lock().unwrap().iter().copied().collect();
        for i in ifaces.iter().filter(|i| **i != vc) {
            self.release_iface(*i);
        }
        if ifaces.contains(&vc) {
            self.release_iface(vc);
        }
        self.handle.close();
    }

    fn ctrl_get(&self, iface: u8, sel: u8, req: u8) -> UsbResult<()> {
        let len = self.desc.probe_len();
        let mut buf = [0u8; 34];
        let n = self.control(
            RT_GET,
            req,
            (sel as u16) << 8,
            iface as u16,
            &mut buf[..len],
        )?;
        // The indices and complete dwFrameInterval must come from the reply.
        if req == GET_CUR && n < 8 {
            return Err(ERR_INVALID_MODE);
        }
        if n == 0 {
            return Ok(());
        }
        let mut st = self.ctrl.lock().unwrap();
        let mut ans = st.0;
        ans[..len].copy_from_slice(&buf[..len]);
        for b in ans.iter_mut().take(len).skip(n.min(len)) {
            *b = 0;
        }
        let mut a = ControlState(ans);
        // The clock frequency always comes from the descriptors; a frame size
        // or payload size of 0 is filled in from them.
        a.0[26..30].copy_from_slice(&self.desc.clock_frequency.to_le_bytes());
        if a.max_frame_size() == 0 {
            if let Some(fr) = self.desc.frame_by_index(a.format_index(), a.frame_index()) {
                a.set_max_frame_size(fr.buffer_size);
            }
        }
        if a.max_payload() == 0 {
            if let Some(fr) = self.desc.frame_by_index(a.format_index(), a.frame_index()) {
                a.set_max_payload(fr.max_bit_rate);
            }
        }
        *st = a;
        Ok(())
    }

    fn ctrl_set(&self, iface: u8, sel: u8) -> UsbResult<()> {
        let len = self.desc.probe_len();
        let mut buf = self.ctrl.lock().unwrap().0;
        self.control(
            RT_SET,
            SET_CUR,
            (sel as u16) << 8,
            iface as u16,
            &mut buf[..len],
        )?;
        Ok(())
    }

    /// One run of the probe exchange: find the mode in the descriptors, then set
    /// and read back the probe control.
    pub fn probe_exchange(&self, m: ModeRequest) -> UsbResult<()> {
        let guid = m.codec.guid();
        let mut found = None;
        'outer: for (si, s) in self.desc.streaming.iter().enumerate() {
            for f in &s.formats {
                if f.guid.as_ref() != Some(guid) {
                    continue;
                }
                for fr in &f.frames {
                    if fr.width as u32 != m.width || fr.height as u32 != m.height {
                        continue;
                    }
                    let _ = self.claim(s.number);
                    let _ = self.ctrl_get(s.number, VS_PROBE, GET_MAX);
                    // A reopened camera can advertise a different rounding of
                    // the same rate. Prefer the originally negotiated period.
                    let candidates = [
                        m.interval,
                        m.interval.saturating_sub(1),
                        m.interval.saturating_add(1),
                    ];
                    if let Some(iv) = candidates
                        .into_iter()
                        .find(|&iv| fr.intervals.contains(iv) && same_interval(m.interval, iv))
                    {
                        found = Some((si, f.index, fr.index, iv));
                        break 'outer;
                    }
                }
            }
        }
        let Some((si, fi, fri, iv)) = found else {
            return Err(ERR_INVALID_MODE);
        };
        *self.stream_iface.lock().unwrap() = Some(si);
        let iface = self.desc.streaming[si].number;
        let proposal = {
            let mut st = self.ctrl.lock().unwrap();
            st.set_hint(1);
            st.set_format_frame(fi, fri);
            st.set_frame_interval(iv);
            *st
        };
        self.ctrl_set(iface, VS_PROBE)?;
        self.ctrl_get(iface, VS_PROBE, GET_CUR)?;
        let ans = *self.ctrl.lock().unwrap();
        if !ans.same_mode(&proposal) || ans.max_payload() > proposal.max_payload() {
            return Err(ERR_INVALID_MODE);
        }
        Ok(())
    }

    /// The SET_CUR/GET_CUR step of the payload rule. Returns true
    /// when the device kept the negotiated mode and the exact payload.
    pub fn try_payload(&self, value: u32) -> bool {
        let Some(si) = *self.stream_iface.lock().unwrap() else {
            return false;
        };
        let iface = self.desc.streaming[si].number;
        let req = {
            let mut st = self.ctrl.lock().unwrap();
            st.set_max_payload(value);
            *st
        };
        if self.ctrl_set(iface, VS_PROBE).is_err()
            || self.ctrl_get(iface, VS_PROBE, GET_CUR).is_err()
        {
            return false;
        }
        let a = *self.ctrl.lock().unwrap();
        a.same_mode(&req) && a.max_payload() == value
    }

    pub fn control_state(&self) -> ControlState {
        *self.ctrl.lock().unwrap()
    }

    /// Zero selects automatic sizing. Refused while a stream runs.
    pub fn set_transfer_count(&self, n: u32) -> bool {
        let stream = self.stream.lock().unwrap();
        if stream.is_some() {
            return false;
        }
        self.transfer_count.store(n, Ordering::SeqCst);
        true
    }

    pub(crate) fn requested_transfer_count(&self) -> u32 {
        self.transfer_count.load(Ordering::SeqCst)
    }

    pub fn transfer_count(&self) -> u32 {
        match self.requested_transfer_count() {
            0 => DEFAULT_TRANSFERS,
            n => n,
        }
    }

    pub fn streaming(&self) -> bool {
        self.stream.lock().unwrap().is_some()
    }

    /// Commit the probed mode, select the alternate setting and submit the
    /// transfers.
    pub fn start_stream(&self, deliver: Deliver) -> UsbResult<()> {
        self.start_batched(deliver, 0)
    }

    pub(crate) fn start_batched(&self, mut deliver: Deliver, batch_ms: u32) -> UsbResult<()> {
        let mut slot = self.stream.lock().unwrap();
        if slot.is_some() {
            return Err(ERR_BUSY);
        }
        let si = self.stream_iface.lock().unwrap().unwrap_or(0);
        let Some(s) = self.desc.streaming.get(si) else {
            return Err(ERR_INVALID_MODE);
        };
        let iface = s.number;
        let r = self.claim(iface);
        if r != 0 {
            return Err(r);
        }
        let fail = |e: i32| {
            self.release_iface(iface);
            Err(e)
        };
        if let Err(e) = self.ctrl_set(iface, VS_COMMIT) {
            return fail(e);
        }
        let st = self.control_state();
        let mut count = self.transfer_count();
        let mut fallback_packets = None;
        let kind = if s.alts.len() > 1 {
            let mut chosen = None;
            for a in &s.alts {
                let mut size = 0u32;
                let mut microframe = false;
                for ep in &a.endpoints {
                    if ep.address == s.endpoint_address {
                        size = ep.ss_bytes_per_interval.map(u32::from).unwrap_or_else(|| {
                            let m = ep.max_packet_size as u32;
                            (m & 0x07ff) * (1 + ((m >> 11) & 3))
                        });
                        microframe = self.high_speed && ep.interval == 1 && ep.attributes & 3 == 1;
                        break;
                    }
                }
                if size >= st.max_payload() {
                    chosen = Some((a.alt, size, microframe));
                    break;
                }
            }
            let Some((alt, size, microframe)) = chosen else {
                return fail(ERR_INVALID_MODE);
            };
            let mut r = -1;
            for _ in 0..3 {
                r = self.handle.set_alt_setting(iface, alt);
                if r == 0 {
                    break;
                }
            }
            if r != 0 {
                return fail(r);
            }
            let packets = if size == 0 {
                0
            } else {
                let frame = st.max_frame_size().div_ceil(size);
                let base = frame.min(DEFAULT_ISO_PACKETS);
                if microframe {
                    fallback_packets = Some(base);
                    let requested = self.requested_transfer_count();
                    let packets = batch_packets(frame, st.frame_interval(), batch_ms, requested);
                    if requested == 0 && packets > DEFAULT_ISO_PACKETS {
                        count = ISO_QUEUE_PACKETS / packets;
                    }
                    packets
                } else {
                    base
                }
            };
            TransferKind::Iso {
                packets,
                packet_size: size,
            }
        } else {
            // Every transfer gets a buffer of this size.
            TransferKind::Bulk {
                length: st.max_payload().min(MAX_FRAME),
            }
        };
        let mut spec = TransferSpec {
            endpoint: s.endpoint_address,
            kind,
            count,
            timeout_ms: 5000,
        };
        let shared = Arc::new(Shared {
            q: Mutex::new(DeliveryQueue {
                frames: VecDeque::new(),
                stop: false,
            }),
            cv: Condvar::new(),
        });
        let sink = Arc::new(StreamSink {
            asm: Mutex::new(Assembler {
                max_frame: st.max_frame_size().min(MAX_FRAME),
                buf: Vec::new(),
                bad: false,
                fid: 0,
                shared: shared.clone(),
            }),
        });
        // The delivery thread exists before any transfer is
        // submitted, so a failed spawn leaves nothing in flight.
        let sh = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("uvc-delivery".into())
            .spawn(move || loop {
                let frame = {
                    let mut q = sh.q.lock().unwrap();
                    loop {
                        if q.stop {
                            return;
                        }
                        if let Some(f) = q.frames.pop_front() {
                            break f;
                        }
                        q = sh.cv.wait(q).unwrap();
                    }
                };
                deliver(frame);
            });
        let Ok(thread) = spawned else {
            return fail(ERR_IO);
        };
        let mut submitted = self.handle.submit(&spec, sink.clone());
        // A failed submission means no transfer was queued. Retry the
        // original size and transfer count once if the batch was rejected.
        if let (Some(base), TransferKind::Iso { packets, .. }) = (fallback_packets, &mut spec.kind)
        {
            if submitted.is_err() && *packets != base {
                (self.log)(&format!(
                    "ISO transfer of {packets} packets failed, retrying with {base}"
                ));
                *packets = base;
                spec.count = self.transfer_count();
                submitted = self.handle.submit(&spec, sink);
            }
        }
        let transfers = match submitted {
            Ok(t) => t,
            Err(_) => {
                shared.q.lock().unwrap().stop = true;
                shared.cv.notify_all();
                let _ = thread.join();
                return fail(ERR_IO);
            }
        };
        if let (Some(_), TransferKind::Iso { packets, .. }) = (fallback_packets, spec.kind) {
            (self.log)(&format!(
                "ISO transfers pending {}/{}, {packets} packets ({} us) per transfer",
                transfers.pending(),
                spec.count,
                packets * 125
            ));
        }
        *slot = Some(RunningStream {
            transfers,
            shared,
            thread: Some(thread),
            interface: iface,
        });
        Ok(())
    }

    /// Stop the stream and release its interface. Returns false when it gave up with transfers pending.
    pub fn stop_stream(&self) -> bool {
        let Some(mut rs) = self.stream.lock().unwrap().take() else {
            return true;
        };
        rs.transfers.cancel();
        let ended = wait_transfers_stream(&*rs.transfers, self.stop_step);
        {
            let mut q = rs.shared.q.lock().unwrap();
            q.stop = true;
            q.frames.clear();
            rs.shared.cv.notify_all();
        }
        if let Some(t) = rs.thread.take() {
            let _ = t.join();
        }
        if !ended {
            self.keep.store(true, Ordering::SeqCst);
            (self.log)("stream stop gave up with transfers pending");
        } else {
            self.release_iface(rs.interface);
        }
        ended
    }

    /// A class request on the VideoControl interface to the camera
    /// terminal. Returns the bytes moved.
    pub fn terminal_control(&self, req: u8, sel: u8, data: &mut [u8]) -> UsbResult<usize> {
        let Some(t) = self.desc.camera_terminal else {
            return Err(ERR_NOT_SUPPORTED);
        };
        let rt = if req == SET_CUR { RT_SET } else { RT_GET };
        let index = ((t as u16) << 8) | self.desc.vc_interface as u16;
        self.control(rt, req, (sel as u16) << 8, index, data)
    }

    /// Every control transfer of the device goes through here.
    /// There is no time limit: a camera that never answers blocks the caller.
    fn control(
        &self,
        rt: u8,
        req: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> UsbResult<usize> {
        let _g = self.xfer.lock().unwrap_or_else(|e| e.into_inner());
        self.handle.control(rt, req, value, index, data, 0)
    }
}

impl Drop for UvcDevice {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{CameraSpec, MockBackend, World};

    /// A faulty camera announces 4 GiB for a frame and for a payload, and it
    /// never ends a frame.
    #[test]
    fn endless_frame_is_cut() {
        let mut cam = CameraSpec::h264();
        cam.probe.frame_size = u32::MAX;
        cam.probe.payload = u32::MAX;
        let world = World::new(vec![cam]);
        let usb = MockBackend::new(world.clone()).new_context().unwrap();
        let dev = UvcDevice::open(&usb.devices().unwrap()[0], Arc::new(|_| ())).unwrap();
        dev.probe_exchange(ModeRequest {
            codec: CodecId::H264,
            width: 1920,
            height: 1080,
            interval: 333_333,
        })
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        dev.start_stream(Box::new(move |frame| tx.send(frame.len()).unwrap()))
            .unwrap();
        let stream = world.wait_stream(0, Duration::from_secs(1)).unwrap();
        assert_eq!(stream.spec.kind, TransferKind::Bulk { length: 64 << 20 });
        let send = |flags: u8| stream.push_payloads(&[[&[2, flags][..], &[0; 1 << 20]].concat()]);
        // A large frame with an end passes whole.
        (0..62).for_each(|_| send(0));
        send(2);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(63 << 20));
        (0..64).for_each(|_| send(1));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(64 << 20));
    }
}
