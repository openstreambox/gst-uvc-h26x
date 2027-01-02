// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Mode discovery and selection.

use crate::bitstream::Codec;
use crate::descriptors::{Descriptors, Intervals};
use crate::quirks;
use gst::prelude::*;

/// The codec of a usable format GUID.
pub fn codec_of_guid(g: &[u8; 16]) -> Option<Codec> {
    match &g[..4] {
        b"H264" => Some(Codec::H264),
        b"H265" => Some(Codec::H265),
        _ => None,
    }
}

pub fn codec_of_name(name: &str) -> Option<Codec> {
    match name {
        "video/x-h264" => Some(Codec::H264),
        "video/x-h265" => Some(Codec::H265),
        _ => None,
    }
}

const TICKS_PER_SECOND: u32 = 10_000_000;

/// UVC encodes frame periods in 100 ns ticks. Cameras may round or truncate
/// a common frame period. Only snap within one tick of the nominal period.
fn frame_rate(iv: u32) -> gst::Fraction {
    if iv == 0 || iv > TICKS_PER_SECOND {
        // Rates below one frame per second cannot be negotiated.
        return gst::Fraction::new(0, 1);
    }
    let ntsc_ticks = TICKS_PER_SECOND / 1000 * 1001;
    for (ticks, scale, divisor) in [
        (TICKS_PER_SECOND, 1, 1),
        (ntsc_ticks, 1000, 1001),
        (2 * TICKS_PER_SECOND, 1, 2),
    ] {
        let n = (ticks + iv / 2) / iv;
        if ticks.abs_diff(n * iv) <= n {
            return gst::Fraction::new((n * scale) as i32, divisor);
        }
    }
    gst::Fraction::new(TICKS_PER_SECOND as i32, iv as i32)
}

/// A device may quantize the same nominal rate to an adjacent tick.
pub(crate) fn same_interval(requested: u32, actual: u32) -> bool {
    requested.abs_diff(actual) <= 1 && frame_rate(requested) == frame_rate(actual) && actual > 0
}

/// Each surviving caps structure has a matching descriptor. A caps range
/// alone cannot express the step between allowed UVC frame intervals.
pub struct Modes<'a> {
    pub caps: gst::Caps,
    intervals: Vec<&'a Intervals>,
}

fn rate_field(intervals: &Intervals) -> Option<glib::SendValue> {
    match *intervals {
        Intervals::Discrete(ref list) if list.is_empty() => None,
        Intervals::Discrete(ref list) => {
            Some(gst::List::new(list.iter().copied().map(frame_rate)).to_send_value())
        }
        Intervals::Continuous { min, max, step } => {
            let (first, last) = (min.min(max), min.max(max));
            if first == 0 {
                return None;
            }
            let steps = (last - first).checked_div(step).unwrap_or(0);
            let lo = frame_rate(first + steps * step);
            let hi = frame_rate(first);
            if lo == hi {
                Some(hi.to_send_value())
            } else {
                Some(gst::FractionRange::new(lo, hi).to_send_value())
            }
        }
    }
}

/// Modes on the first streaming interface, filtered for this camera.
pub fn build_modes(d: &Descriptors, vid: u32, pid: u32) -> Option<(Modes<'_>, Vec<String>)> {
    let vs = d.streaming.first()?;
    let mut caps = gst::Caps::new_empty();
    let mut intervals = Vec::new();
    let mut removed = Vec::new();
    let mut usable = false;
    for f in &vs.formats {
        let Some(codec) = f.guid.as_ref().and_then(codec_of_guid) else {
            continue;
        };
        usable = true;
        for fr in &f.frames {
            let Some(rate) = rate_field(&fr.intervals) else {
                continue;
            };
            let mut s = gst::Structure::builder(codec.media_type())
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .field("width", fr.width as i32)
                .field("height", fr.height as i32)
                .build();
            s.set_value("framerate", rate);
            let raw = gst::Caps::builder_full().structure(s).build();
            let (filtered, logs) = quirks::filter_caps(&raw, vid, pid);
            removed.extend(logs);
            if !filtered.is_empty() {
                caps.get_mut().unwrap().append(filtered);
                intervals.push(&fr.intervals);
            }
        }
    }
    usable.then_some((Modes { caps, intervals }, removed))
}

/// Find the fastest interval that survives both the caps intersection and
/// the descriptor's step constraint.
fn fastest(intervals: &Intervals, value: &glib::Value) -> Option<(gst::Fraction, u32)> {
    if let Ok(list) = value.get::<gst::List>() {
        return list
            .iter()
            .filter_map(|v| fastest(intervals, v))
            .min_by_key(|v| v.1);
    }
    let (lo, hi) = if let Ok(rate) = value.get::<gst::Fraction>() {
        (rate, rate)
    } else {
        let range = value.get::<gst::FractionRange>().ok()?;
        (range.min(), range.max())
    };
    let allowed = |iv| {
        let rate = frame_rate(iv);
        (rate.numer() >= rate.denom() && lo <= rate && rate <= hi).then_some((rate, iv))
    };
    match *intervals {
        Intervals::Discrete(ref list) => {
            list.iter().copied().filter_map(allowed).min_by_key(|v| v.1)
        }
        Intervals::Continuous { min, max, step } => {
            let (first, last) = (min.min(max), min.max(max));
            // Rates decrease with interval. Search the step indices, even
            // when the descriptor has millions of possible intervals.
            let mut start = 0;
            let mut end = (last - first).checked_div(step).unwrap_or(0);
            while start < end {
                let mid = start + (end - start) / 2;
                if frame_rate(first + mid * step) > hi {
                    start = mid + 1;
                } else {
                    end = mid;
                }
            }
            let (rate, iv) = allowed(first + start * step)?;
            // A whole-tick nominal period may also match a neighbouring
            // tick. Prefer the nominal period itself when the step permits.
            let nominal =
                (u64::from(TICKS_PER_SECOND) * rate.denom() as u64 / rate.numer() as u64) as u32;
            if intervals.contains(nominal) && frame_rate(nominal) == rate {
                Some((rate, nominal))
            } else {
                Some((rate, iv))
            }
        }
    }
}

/// The negotiated caps and corresponding camera mode.
#[derive(Debug, Clone)]
pub struct Choice {
    pub caps: gst::Caps,
    pub width: i32,
    pub height: i32,
    pub rate: gst::Fraction,
    pub interval: u32,
    pub codec: Codec,
}

/// Rank by area, then the fastest permitted rate. Keep descriptor order
/// for ties and retain downstream fields from the winning alternative.
pub fn choose(modes: &Modes<'_>, acceptable: &gst::CapsRef) -> Option<Choice> {
    let mut best = None;
    for (s, intervals) in modes.caps.iter().zip(&modes.intervals) {
        let (Some(codec), Ok(width), Ok(height)) = (
            codec_of_name(s.name()),
            s.get::<i32>("width"),
            s.get::<i32>("height"),
        ) else {
            continue;
        };
        if width <= 0 || height <= 0 {
            continue;
        }
        let mode = gst::Caps::builder_full().structure(s.to_owned()).build();
        let candidates = acceptable.intersect(&mode);
        for candidate in candidates.iter() {
            let Some((rate, interval)) = candidate
                .value("framerate")
                .ok()
                .and_then(|v| fastest(intervals, v))
            else {
                continue;
            };
            let rank = (i64::from(width) * i64::from(height), rate);
            if best.as_ref().is_some_and(|(score, _)| *score >= rank) {
                continue;
            }
            let mut fixed = candidate.to_owned();
            fixed.set("framerate", rate);
            let choice = Choice {
                caps: gst::Caps::builder_full().structure(fixed).build(),
                width,
                height,
                rate,
                interval,
                codec,
            };
            best = Some((rank, choice));
        }
    }
    best.map(|(_, choice)| choice)
}

/// Fixate any remaining downstream fields on the chosen structure.
pub fn finish(mut c: gst::Caps) -> gst::Caps {
    if !c.is_fixed() {
        c.fixate();
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptors::{build as b, parse, GUID_H264, GUID_H265};

    fn init() {
        let _ = gst::init();
    }

    enum I {
        D(Vec<u32>),
        C(u32, u32, u32),
    }

    type TestFmt = ([u8; 16], Vec<(u16, u16, I)>);

    fn cam(fmts: &[TestFmt], mjpeg: bool) -> Descriptors {
        let mut vs = Vec::new();
        let mut fi = 1u8;
        for (g, frames) in fmts {
            vs.extend(b::format_guid(0x10, fi, frames.len() as u8, g, 16));
            for (k, (w, h, iv)) in frames.iter().enumerate() {
                let iv = match iv {
                    I::D(l) => b::Iv::Discrete(l.as_slice()),
                    I::C(a, c, d) => b::Iv::Continuous(*a, *c, *d),
                };
                vs.extend(b::frame(0x11, k as u8 + 1, *w, *h, 8_000_000, 0, iv));
            }
            fi += 1;
        }
        if mjpeg {
            vs.extend(b::format_mjpeg(fi, 1));
            vs.extend(b::frame(
                0x07,
                1,
                3840,
                2160,
                1,
                0,
                b::Iv::Discrete(&[333333]),
            ));
            fi += 1;
        }
        let spec = crate::mock::CameraSpec::from_vs(0x0110, fi - 1, &vs, false);
        parse(&spec.config).unwrap()
    }

    /// Structures, lists, ranges, edges.
    #[test]
    fn mode_list() {
        init();
        let d = cam(
            &[
                (
                    GUID_H264,
                    vec![(1920, 1080, I::D(vec![333333, 333333, 666666]))],
                ),
                (
                    GUID_H265,
                    vec![
                        (1280, 720, I::C(166666, 333333, 1)),
                        (320, 240, I::C(0, 10, 1)),
                        (160, 120, I::C(500000, 500000, 1)),
                    ],
                ),
            ],
            true,
        );
        let m = build_modes(&d, 0, 0).unwrap().0.caps;
        assert_eq!(
            m.size(),
            3,
            "MJPEG and zero-interval range give no mode: {}",
            m
        );
        let s0 = m.structure(0).unwrap();
        assert_eq!(s0.name(), "video/x-h264");
        let l = s0.get::<gst::List>("framerate").unwrap();
        assert_eq!(l.len(), 3);
        assert_eq!(
            l[0].get::<gst::Fraction>().unwrap(),
            gst::Fraction::new(30, 1)
        );
        let s1 = m.structure(1).unwrap();
        assert_eq!(s1.name(), "video/x-h265");
        let r = s1.get::<gst::FractionRange>("framerate").unwrap();
        assert_eq!(
            (r.min(), r.max()),
            (gst::Fraction::new(30, 1), gst::Fraction::new(60, 1))
        );
        assert_eq!(
            m.structure(2)
                .unwrap()
                .get::<gst::Fraction>("framerate")
                .unwrap(),
            gst::Fraction::new(20, 1)
        );
        // An interval above 10 000 000 gives 0/1.
        let d = cam(
            &[(GUID_H264, vec![(640, 480, I::D(vec![20_000_000]))])],
            false,
        );
        let m = build_modes(&d, 0, 0).unwrap().0.caps;
        assert_eq!(m.to_string(), "video/x-h264, stream-format=(string)byte-stream, alignment=(string)au, width=(int)640, height=(int)480, framerate=(fraction){ 0/1 }");
        // No usable format.
        let d = cam(&[], true);
        assert!(build_modes(&d, 0, 0).is_none());
    }

    /// A continuous descriptor whose
    /// minimum interval lies above its maximum gives an ordered range and
    /// no panic.
    #[test]
    fn inverted_continuous_range() {
        init();
        let d = cam(
            &[(GUID_H264, vec![(1280, 720, I::C(333333, 166666, 1))])],
            false,
        );
        let m = build_modes(&d, 0, 0).unwrap().0.caps;
        let r = m
            .structure(0)
            .unwrap()
            .get::<gst::FractionRange>("framerate")
            .unwrap();
        assert_eq!(
            (r.min(), r.max()),
            (gst::Fraction::new(30, 1), gst::Fraction::new(60, 1))
        );
    }
}
