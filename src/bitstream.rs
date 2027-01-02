// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Annex B handling of one delivery: unit scan, classification, access unit
//! grouping, parameter-set handling, the random access gate and timestamps.

use smallvec::SmallVec;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::H265 => "h265",
        }
    }
    pub fn media_type(self) -> &'static str {
        match self {
            Codec::H264 => "video/x-h264",
            Codec::H265 => "video/x-h265",
        }
    }
    fn header_len(self) -> usize {
        match self {
            Codec::H264 => 1,
            Codec::H265 => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A slice of a picture that is no random access point.
    Slice,
    /// A slice of an H.265 RASL picture. It can refer to pictures from before
    /// the random access point in front of it.
    Rasl,
    /// A slice of a random access point: IDR, in H.265 also BLA and CRA.
    RandomAccess,
    Vps,
    Sps,
    Pps,
    Aud,
    /// An H.265 unit that never starts an access unit, so it belongs to the
    /// picture in front of it.
    Suffix,
    Other,
}

/// What a NAL unit is to the access unit grouping.
pub fn classify(codec: Codec, header: u8) -> Class {
    match codec {
        Codec::H264 => match header & 0x1f {
            1 => Class::Slice,
            5 => Class::RandomAccess,
            7 => Class::Sps,
            8 => Class::Pps,
            9 => Class::Aud,
            _ => Class::Other,
        },
        // ITU-T H.265, Table 7-1 and 7.4.2.4.4.
        Codec::H265 => match (header >> 1) & 0x3f {
            // TRAIL, TSA, STSA, RADL
            0..=7 => Class::Slice,
            8 | 9 => Class::Rasl,
            // BLA, IDR, CRA
            16..=21 => Class::RandomAccess,
            32 => Class::Vps,
            33 => Class::Sps,
            34 => Class::Pps,
            35 => Class::Aud,
            // Prefix SEI, and the reserved and unspecified types like it
            39 | 41..=44 | 48..=55 => Class::Other,
            // End of sequence and bitstream, filler data, suffix SEI, and all
            // other reserved and unspecified types. Decoders discard reserved
            // slice types, so 22 and 23 are no random access points.
            _ => Class::Suffix,
        },
    }
}

/// One NAL unit found in a buffer: byte range including its start code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unit {
    pub start: usize,
    pub end: usize,
    pub sc_len: usize,
}

/// Walk Annex B without keeping an index of all the start codes in memory.
pub(crate) fn iter_units(data: &[u8]) -> impl Iterator<Item = Unit> + '_ {
    // Both start codes end in 00 00 01. Include at most one preceding zero.
    let mut codes = memchr::memmem::find_iter(data, &[0, 0, 1])
        .map(|p| {
            if p > 0 && data[p - 1] == 0 {
                (p - 1, 4)
            } else {
                (p, 3)
            }
        })
        .peekable();
    std::iter::from_fn(move || {
        let (start, sc_len) = codes.next()?;
        let end = codes.peek().map_or(data.len(), |&(next, _)| next);
        // A trailing start code delimits the previous unit but has no NAL.
        (start + sc_len < data.len()).then_some(Unit { start, end, sc_len })
    })
}

/// Find the units of an Annex B buffer.
pub fn scan_units(data: &[u8]) -> Vec<Unit> {
    iter_units(data).collect()
}

/// Class of a unit. The type byte is the first byte after the start code.
pub fn unit_class(codec: Codec, data: &[u8], u: &Unit) -> Class {
    match data.get(u.start..u.end).and_then(|b| b.get(u.sc_len)) {
        Some(&b) => classify(codec, b),
        None => Class::Other,
    }
}

/// Most significant bit of the first byte after the NAL unit header.
pub fn new_picture_bit(codec: Codec, data: &[u8], u: &Unit) -> bool {
    let pos = u.start + u.sc_len + codec.header_len();
    pos < u.end && data[pos] & 0x80 != 0
}

/// The held parameter sets of one element instance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

impl Held {
    pub fn slot(&mut self, class: Class) -> Option<&mut Vec<u8>> {
        match class {
            Class::Vps => Some(&mut self.vps),
            Class::Sps => Some(&mut self.sps),
            Class::Pps => Some(&mut self.pps),
            _ => None,
        }
    }

    /// Accept a complete NAL header and at least one payload byte. The
    /// payload remains opaque. Returns whether the stored bytes changed.
    pub(crate) fn update(
        &mut self,
        codec: Codec,
        class: Class,
        data: &[u8],
        u: &Unit,
    ) -> Option<bool> {
        let slot = self.slot(class)?;
        let bytes = &data[u.start..u.end];
        let nal = &bytes[u.sc_len..];
        if bytes.len() > MAX_PARAM_SET
            || nal.len() <= codec.header_len()
            || nal[0] & 0x80 != 0
            || (codec == Codec::H265 && nal[1] & 7 == 0)
        {
            return None;
        }
        if slot == bytes {
            return Some(false);
        }
        slot.clear();
        slot.extend_from_slice(bytes);
        Some(true)
    }

    /// The bytes inserted in front of a random access point or written to the
    /// file.
    pub fn serialized(&self, codec: Codec) -> Vec<u8> {
        let mut v = Vec::new();
        if codec == Codec::H265 {
            v.extend_from_slice(&self.vps);
        }
        v.extend_from_slice(&self.sps);
        v.extend_from_slice(&self.pps);
        v
    }
}

/// Resource limit per parameter set, start code included, in memory and on disk.
pub const MAX_PARAM_SET: usize = 64 * 1024;

/// Per-session processing state.
#[derive(Clone, Debug, Default)]
pub struct ProcState {
    pub gate_open: bool,
    /// The last random access point opened the gate, so the pictures that its
    /// RASL pictures refer to were never output.
    pub skip_rasl: bool,
    pub resend: bool,
    pub offset: u64,
    pub base_time: Option<u64>,
    pub prev_pts: Option<u64>,
}

impl ProcState {
    /// Forget the sampled base time and the previous output PTS.
    pub fn reset_timestamps(&mut self) {
        self.base_time = None;
        self.prev_pts = None;
    }
    /// Start: everything back to its initial value.
    pub fn reset_session(&mut self) {
        *self = ProcState::default();
    }
    /// Reopen during recovery: gate and resend flag cleared, the
    /// timestamp state reset, the offset counter kept.
    pub fn reset_reopen(&mut self) {
        self.gate_open = false;
        self.resend = false;
        self.reset_timestamps();
    }
}

/// One AU ready for the output queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutAu {
    pub data: Vec<u8>,
    /// Not a random access point. Only H.265 sets this.
    pub delta: bool,
    pub pts: Option<u64>,
    pub duration: Option<u64>,
    pub offset: u64,
}

#[derive(Debug, Default)]
pub struct DeliveryResult {
    pub aus: Vec<OutAu>,
    /// A held parameter set changed: write the file.
    pub write_file: bool,
    pub log: Vec<String>,
}

/// Handle one delivery. `arrival` is the arrival time computed by the caller;
/// `interval_ns` the nominal frame interval of the session (0 = none).
pub fn process_delivery(
    data: &[u8],
    codec: Codec,
    held: &mut Held,
    st: &mut ProcState,
    arrival: u64,
    interval_ns: u64,
) -> DeliveryResult {
    process_frame(data.into(), codec, held, st, arrival, interval_ns)
}

/// Take ownership of the assembled frame when possible so that an unchanged
/// access unit can pass straight through to the output buffer.
pub(crate) fn process_frame(
    mut data: Cow<'_, [u8]>,
    codec: Codec,
    held: &mut Held,
    st: &mut ProcState,
    arrival: u64,
    interval_ns: u64,
) -> DeliveryResult {
    let mut res = DeliveryResult::default();
    if data.is_empty() {
        res.log.push("ignoring empty delivery".into());
        return res;
    }
    let units: SmallVec<[Unit; 8]> = iter_units(&data).collect();
    if units.is_empty() {
        return res;
    }

    // Group the units into access units.
    let mut aus = SmallVec::<[_; 2]>::new();
    let mut start = 0;
    let mut picture_end = None;
    for (i, u) in units.iter().enumerate() {
        match unit_class(codec, &data, u) {
            Class::Aud => {
                if i > start {
                    aus.push(start..i);
                    start = i;
                }
                picture_end = None;
            }
            Class::Slice | Class::Rasl | Class::RandomAccess => {
                if let Some(end) = picture_end {
                    // Units after the end of the last picture belong to the new one.
                    if new_picture_bit(codec, &data, u) {
                        aus.push(start..end);
                        start = end;
                    }
                }
                picture_end = Some(i + 1);
            }
            Class::Suffix if picture_end == Some(i) => picture_end = Some(i + 1),
            _ => {}
        }
    }
    aus.push(start..units.len());

    let mut dropped_sets = 0;
    for au in aus {
        // Remove the parameter sets from the access unit and hold them.
        let mut rest = SmallVec::<[_; 8]>::with_capacity(au.len());
        for i in au {
            let u = &units[i];
            let class = unit_class(codec, &data, u);
            match class {
                Class::Vps | Class::Sps | Class::Pps => {
                    if let Some(changed) = held.update(codec, class, &data, u) {
                        res.write_file |= changed;
                        st.resend = true;
                    } else {
                        dropped_sets += 1;
                    }
                }
                _ => rest.push((i, class)),
            }
        }
        // Nothing left after removing the parameter sets: no output.
        if rest.is_empty() {
            continue;
        }
        let random_access = rest.iter().any(|&(_, c)| c == Class::RandomAccess);
        let rasl = rest.iter().any(|&(_, c)| c == Class::Rasl);
        let has_slice = random_access || rasl || rest.iter().any(|&(_, c)| c == Class::Slice);
        // A closed gate drops everything before the first random access point.
        if !st.gate_open && !random_access {
            res.log
                .push("discarding AU before the first random access point".into());
            continue;
        }
        if random_access {
            st.skip_rasl = !st.gate_open;
        } else if rasl && st.skip_rasl {
            res.log.push("discarding RASL picture".into());
            continue;
        }
        // The held parameter sets go in front of the first random access point
        // after the gate opens, or after newly received ones asked for a resend.
        let insert = random_access && (!st.gate_open || st.resend);
        let out = if !insert
            && rest.len() == units.len()
            && units[0].start == 0
            && units[units.len() - 1].end == data.len()
        {
            std::mem::take(&mut data).into_owned()
        } else {
            let ps = if insert {
                held.serialized(codec)
            } else {
                Vec::new()
            };
            // Only what this access unit needs: one frame can hold very many.
            let size: usize = rest
                .iter()
                .map(|&(i, _)| units[i].end - units[i].start)
                .sum();
            let mut out = Vec::with_capacity(ps.len() + size);
            let mut inserted = false;
            for &(i, c) in &rest {
                if insert && !inserted && c == Class::RandomAccess {
                    if !ps.is_empty() {
                        out.extend_from_slice(&ps);
                        st.resend = false;
                    }
                    inserted = true;
                }
                let u = &units[i];
                out.extend_from_slice(&data[u.start..u.end]);
            }
            out
        };
        if random_access {
            st.gate_open = true;
        }
        // Timestamps: the PTS always increases; units without a picture get
        // neither a PTS nor a duration.
        let (pts, duration) = if has_slice {
            let mut pts = arrival;
            if let Some(prev) = st.prev_pts {
                if pts <= prev {
                    res.log
                        .push(format!("raising PTS {} to {}", pts, prev.wrapping_add(1)));
                    pts = prev.wrapping_add(1);
                }
            }
            st.prev_pts = Some(pts);
            (
                Some(pts),
                if interval_ns > 0 {
                    Some(interval_ns)
                } else {
                    None
                },
            )
        } else {
            (None, None)
        };
        // The offset counts the access units that were output.
        let offset = st.offset;
        st.offset += 1;
        res.aus.push(OutAu {
            data: out,
            delta: codec == Codec::H265 && !random_access,
            pts,
            duration,
            offset,
        });
    }
    if dropped_sets > 0 {
        res.log
            .push(format!("dropped {dropped_sets} invalid parameter sets"));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(sc4: bool, header: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = if sc4 { vec![0, 0, 0, 1] } else { vec![0, 0, 1] };
        v.extend_from_slice(header);
        v.extend_from_slice(body);
        v
    }
    fn h264(t: u8, npb: bool) -> Vec<u8> {
        nal(
            true,
            &[0x60 | t],
            &[if npb { 0x88 } else { 0x08 }, 0x11, 0x22],
        )
    }
    fn cat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn scan_edges() {
        assert!(scan_units(&[0, 0, 1]).is_empty());
        // Mixed three-byte and four-byte start codes.
        let d = [0, 0, 1, 0x65, 0x88, 0, 0, 0, 1, 0x41, 0x88];
        let u = scan_units(&d);
        assert_eq!(
            u[1],
            Unit {
                start: 5,
                end: 11,
                sc_len: 4
            }
        );
        let d = [0, 0, 1, 0x65, 0x88, 0, 0, 0, 0, 1, 0x41, 0x88];
        let u = scan_units(&d);
        assert_eq!(u[0].end, 6);
        assert_eq!(
            u[1],
            Unit {
                start: 6,
                end: 12,
                sc_len: 4
            }
        );
        // Bytes in front of the first start code are discarded.
        let d = [9, 9, 0, 0, 1, 0x41, 0x88];
        assert_eq!(scan_units(&d)[0].start, 2);
    }

    #[test]
    fn classes() {
        assert_eq!(classify(Codec::H264, 0x65), Class::RandomAccess);
        assert_eq!(classify(Codec::H264, 0x02), Class::Other);
        assert_eq!(classify(Codec::H265, 19 << 1), Class::RandomAccess);
        assert_eq!(classify(Codec::H265, 20 << 1), Class::RandomAccess);
        assert_eq!(classify(Codec::H265, 21 << 1), Class::RandomAccess);
        assert_eq!(classify(Codec::H265, 0), Class::Slice);
        assert_eq!(classify(Codec::H265, 32 << 1), Class::Vps);
        assert_eq!(classify(Codec::H265, 35 << 1), Class::Aud);
    }

    fn run(d: &[u8], held: &mut Held, st: &mut ProcState, t: u64) -> DeliveryResult {
        process_delivery(d, Codec::H264, held, st, t, 33_333_333)
    }

    #[test]
    fn bytes_pass_unchanged() {
        let aud = nal(true, &[0x09], &[0xf0]);
        let sps = nal(true, &[0x67], &[1, 2, 3]);
        let pps = nal(true, &[0x68], &[4]);
        let sei = nal(false, &[0x06], &[5, 0x80]);
        let idr = nal(true, &[0x65], &[0x88, 0xaa]); // cut short
        let d = cat(&[&aud, &sps, &pps, &sei, &idr]);
        let mut held = Held::default();
        let mut st = ProcState::default();
        let r = run(&d, &mut held, &mut st, 100);
        assert_eq!(r.aus.len(), 1);
        assert_eq!(r.aus[0].data, cat(&[&aud, &sei, &sps, &pps, &idr]));
        assert!(r.write_file);
    }

    #[test]
    fn reuse_only_a_whole_unchanged_frame() {
        let mut st = ProcState {
            gate_open: true,
            ..Default::default()
        };
        let mut held = Held::default();
        let mut process =
            |data: Vec<u8>| process_frame(data.into(), Codec::H264, &mut held, &mut st, 1, 0).aus;
        // More slices than the inline storage, but still one picture.
        let mut frame = h264(1, true);
        frame.extend(h264(1, false).repeat(10));
        let ptr = frame.as_ptr();
        let aus = process(frame);
        assert_eq!(aus.len(), 1);
        assert_eq!(aus[0].data.as_ptr(), ptr);

        let pic = h264(1, true);
        for data in [cat(&[&[9], &pic]), cat(&[&pic, &[0, 0, 1]])] {
            let aus = process(data);
            assert_eq!(aus.len(), 1);
            assert_eq!(aus[0].data, pic);
        }
        let aus = process(pic.repeat(4));
        assert_eq!(aus.len(), 4);
        assert!(aus.iter().all(|au| au.data == pic));
    }

    /// One frame can hold very many access units. Each of them reserves only
    /// what it needs, not the size of the frame.
    #[test]
    fn access_units_reserve_their_own_size() {
        let (sps, pps) = (nal(true, &[0x67], &[1; 200]), nal(true, &[0x68], &[2; 9]));
        let pictures = [h264(5, true), h264(1, true).repeat(999)].concat();
        let frame = cat(&[&sps, &pps, &pictures]);
        let r = run(&frame, &mut Held::default(), &mut ProcState::default(), 1);
        assert_eq!(r.aus.len(), 1000);
        let reserved: usize = r.aus.iter().map(|au| au.data.capacity()).sum();
        assert!(reserved < 2 * frame.len(), "{reserved} of {}", frame.len());
    }

    #[test]
    fn au_boundaries() {
        let mut held = Held::default();
        let mut st = ProcState {
            gate_open: true,
            ..Default::default()
        };
        let (i, p) = (h264(5, true), h264(1, true));
        let sei = nal(true, &[0x06], &[1, 0x80]);
        let r = run(&cat(&[&i, &p]), &mut held, &mut st, 10);
        assert_eq!(r.aus.len(), 2);
        let r = run(&cat(&[&i, &sei, &p]), &mut held, &mut st, 20);
        assert_eq!(r.aus.len(), 2);
        assert_eq!(r.aus[1].data, cat(&[&sei, &p]));
        let r = run(&cat(&[&i, &h264(5, false)]), &mut held, &mut st, 30);
        assert_eq!(r.aus.len(), 1);
        let aud = nal(true, &[0x09], &[0xf0]);
        let r = run(&cat(&[&aud, &p, &aud, &p]), &mut held, &mut st, 40);
        assert_eq!(r.aus.len(), 2);
        assert_eq!(r.aus[1].data, cat(&[&aud, &p]));
        // Two pictures in one delivery: PTS differ by 1 ns.
        assert_eq!(r.aus[1].pts.unwrap(), r.aus[0].pts.unwrap() + 1);
    }

    #[test]
    fn au_boundaries_h265() {
        let n = |t: u8, npb: bool| nal(true, &[t << 1, 1], &[if npb { 0x80 } else { 0 }, 7]);
        let mut held = Held::default();
        let mut st = ProcState::default();
        let d = cat(&[
            &n(32, false),
            &n(33, false),
            &n(34, false),
            &n(19, true),
            &n(1, true),
        ]);
        let r = process_delivery(&d, Codec::H265, &mut held, &mut st, 5, 0);
        assert_eq!(r.aus.len(), 2);
        assert_eq!(
            r.aus[0].data,
            cat(&[&n(32, false), &n(33, false), &n(34, false), &n(19, true)])
        );
        assert_eq!(r.aus[0].duration, None);
        let r = process_delivery(
            &cat(&[&n(20, true), &n(20, false)]),
            Codec::H265,
            &mut held,
            &mut st,
            6,
            0,
        );
        assert_eq!(r.aus.len(), 1);
    }

    fn h265(t: u8, first_slice: bool) -> Vec<u8> {
        nal(true, &[t << 1, 1], &[if first_slice { 0x80 } else { 0 }, t])
    }
    fn run265(d: &[u8], held: &mut Held, st: &mut ProcState, t: u64) -> Vec<OutAu> {
        process_delivery(d, Codec::H265, held, st, t, 33_333_333).aus
    }

    /// ITU-T H.265, Table 7-1: the types 0 to 9 and 16 to 21 are pictures, 16
    /// to 21 are random access points. The reserved types are neither.
    #[test]
    fn h265_every_type_alone() {
        let sets = cat(&[&h265(32, true), &h265(33, true), &h265(34, true)]);
        for t in 0..64 {
            let random_access = (16..=21).contains(&t);
            let picture = t <= 9 || random_access;
            let unit = h265(t, true);
            let whole = cat(&[&sets, &unit]);

            // The first unit of a stream.
            let (mut held, mut st) = (Held::default(), ProcState::default());
            let aus = run265(&whole, &mut held, &mut st, 10);
            assert_eq!(st.gate_open, random_access, "type {t}");
            assert_eq!(aus.len(), usize::from(random_access), "type {t}");
            assert!(aus.iter().all(|au| au.data == whole), "type {t}");

            // The same unit behind the second random access point.
            run265(&h265(21, true).repeat(2), &mut held, &mut st, 20);
            let aus = run265(&whole, &mut held, &mut st, 30);
            if (32..=34).contains(&t) {
                assert!(aus.is_empty(), "type {t}");
                continue;
            }
            assert_eq!(aus.len(), 1, "type {t}");
            let want = if random_access { &whole } else { &unit };
            assert_eq!(&aus[0].data, want, "type {t}");
            assert_eq!(aus[0].delta, !random_access, "type {t}");
            assert_eq!(aus[0].pts, picture.then_some(30), "type {t}");
            assert_eq!(aus[0].duration, picture.then_some(33_333_333), "type {t}");
        }
    }

    /// ITU-T H.265, 7.4.2.4.4: which access unit a unit between two pictures
    /// belongs to.
    #[test]
    fn h265_every_type_between_pictures() {
        let (a, b) = (h265(1, true), h265(0, true));
        let mut held = Held::default();
        let mut st = ProcState {
            gate_open: true,
            ..Default::default()
        };
        for t in 0..64 {
            for first_slice in [false, true] {
                let u = h265(t, first_slice);
                let want = match t {
                    0..=9 | 16..=21 if first_slice => vec![a.clone(), u.clone(), b.clone()],
                    32..=34 => vec![a.clone(), b.clone()],
                    35 | 39 | 41..=44 | 48..=55 => vec![a.clone(), cat(&[&u, &b])],
                    _ => vec![cat(&[&a, &u]), b.clone()],
                };
                let aus = run265(&cat(&[&a, &u, &b]), &mut held, &mut st, 1);
                let got: Vec<_> = aus.into_iter().map(|au| au.data).collect();
                assert_eq!(got, want, "type {t}, first slice {first_slice}");
            }
        }
    }

    /// RASL pictures (8, 9) need pictures from before their random access
    /// point, RADL pictures (6, 7) do not.
    #[test]
    fn h265_leading_pictures() {
        for start in 16..=21 {
            let (mut held, mut st) = (Held::default(), ProcState::default());
            let mut send = |types: &[u8]| -> Vec<u8> {
                let aus = types
                    .iter()
                    .flat_map(|&t| run265(&h265(t, true), &mut held, &mut st, 1));
                aus.map(|au| au.data[4] >> 1).collect()
            };
            assert_eq!(send(&[1, start, 8, 9, 6, 7, 0]), [start, 6, 7, 0]);
            // In the running stream the references are there.
            assert_eq!(send(&[21, 8, 9, 6, 7, 0]), [21, 8, 9, 6, 7, 0]);
            st.reset_reopen();
            let d = [21, 40, 8, 40, 6, 40, 1].map(|t| h265(t, true)).concat();
            let aus = run265(&d, &mut held, &mut st, 2);
            let got: Vec<_> = aus.into_iter().map(|au| au.data).collect();
            let au = |t| cat(&[&h265(t, true), &h265(40, true)]);
            assert_eq!(got, [au(21), au(6), h265(1, true)]);
        }
    }

    #[test]
    fn param_sets_and_gate() {
        let mut held = Held::default();
        let mut st = ProcState::default();
        let sps = nal(true, &[0x67], &[1, 2, 3]);
        let pps = nal(true, &[0x68], &[4]);
        let (i, p) = (h264(5, true), h264(1, true));
        assert!(run(&p, &mut held, &mut st, 1).aus.is_empty());
        let r = run(&cat(&[&sps, &pps]), &mut held, &mut st, 2);
        assert!(r.aus.is_empty());
        assert!(r.write_file);
        let r = run(&i, &mut held, &mut st, 3);
        assert_eq!(r.aus[0].data, cat(&[&sps, &pps, &i]));
        assert_eq!(r.aus[0].offset, 0);
        let r = run(&i, &mut held, &mut st, 4);
        assert_eq!(r.aus[0].data, i);
        let r = run(&cat(&[&sps, &pps, &p]), &mut held, &mut st, 5);
        assert_eq!(r.aus[0].data, p);
        assert!(!r.write_file);
        let r = run(&i, &mut held, &mut st, 6);
        assert_eq!(r.aus[0].data, cat(&[&sps, &pps, &i]));
        assert_eq!(r.aus[0].offset, 3);
    }

    #[test]
    fn h265_insert_order() {
        let n = |t: u8, b: u8| nal(true, &[t << 1, 1], &[0x80, b]);
        let mut held = Held::default();
        let mut st = ProcState::default();
        process_delivery(
            &cat(&[&n(34, 3), &n(33, 2), &n(32, 1)]),
            Codec::H265,
            &mut held,
            &mut st,
            1,
            0,
        );
        let r = process_delivery(&n(19, 9), Codec::H265, &mut held, &mut st, 2, 0);
        assert_eq!(
            r.aus[0].data,
            cat(&[&n(32, 1), &n(33, 2), &n(34, 3), &n(19, 9)])
        );
    }

    #[test]
    fn non_slice_aus_unstamped() {
        let mut held = Held::default();
        let mut st = ProcState::default();
        run(&h264(5, true), &mut held, &mut st, 10);
        let aud = nal(true, &[0x09], &[0xf0]);
        let sei = nal(true, &[0x06], &[1, 0x80]);
        let r = run(&cat(&[&aud, &sei]), &mut held, &mut st, 20);
        assert_eq!(r.aus[0].pts, None);
        assert_eq!(r.aus[0].duration, None);
        let dp = h264(2, true);
        let r = run(&dp, &mut held, &mut st, 30);
        assert_eq!(r.aus[0].pts, None);
        // PTS correction: arrival not greater than previous.
        let r = run(&h264(1, true), &mut held, &mut st, 5);
        assert_eq!(r.aus[0].pts, Some(11));
    }

    #[test]
    fn empty_delivery_ignored() {
        let mut held = Held::default();
        let mut st = ProcState::default();
        let r = run(&[], &mut held, &mut st, 1);
        assert!(r.aus.is_empty());
        assert_eq!(r.log.len(), 1);
    }
}
