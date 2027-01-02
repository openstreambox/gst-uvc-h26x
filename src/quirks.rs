// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Per-device quirk table and mode filter.

/// The one row of the table. Ids are compared as 16-bit values (0x12ca3 and 0x30023 behave as 0x2ca3 and 0x0023).
pub fn ceiling(vendor: u32, product: u32) -> Option<u64> {
    match (vendor as u16, product as u16) {
        (0x2ca3, 0x0023) => Some(3840 * 2160 * 30),
        _ => None,
    }
}

/// Whole frames per second, rounded up; 0 unless both parts
/// are positive.
fn rate_of(f: gst::Fraction) -> u64 {
    let (n, d) = (f.numer(), f.denom());
    if n > 0 && d > 0 {
        (n as u64).div_ceil(d as u64)
    } else {
        0
    }
}

fn plain_int(s: &gst::StructureRef, name: &str) -> Option<i32> {
    s.value(name).ok().and_then(|v| v.get::<i32>().ok())
}

/// Remove the modes above the device's ceiling. Returns the filtered caps and log lines.
pub fn filter_caps(caps: &gst::CapsRef, vendor: u32, product: u32) -> (gst::Caps, Vec<String>) {
    let mut log = Vec::new();
    let Some(r) = ceiling(vendor, product) else {
        return (caps.to_owned(), log);
    };
    if caps.is_any() || caps.is_empty() {
        return (caps.to_owned(), log);
    }
    let mut out = gst::Caps::new_empty();
    {
        let out_mut = out.get_mut().unwrap();
        for (s, feat) in caps.iter_with_features() {
            let (Some(w), Some(h)) = (plain_int(s, "width"), plain_int(s, "height")) else {
                out_mut.append_structure_full(s.to_owned(), Some(feat.to_owned()));
                continue;
            };
            let Ok(fr) = s.value("framerate") else {
                out_mut.append_structure_full(s.to_owned(), Some(feat.to_owned()));
                continue;
            };
            let area = (w as i64 as u64).wrapping_mul(h as i64 as u64);
            let passes = |rate: u64| area.wrapping_mul(rate) <= r;
            if let Ok(f) = fr.get::<gst::Fraction>() {
                if passes(rate_of(f)) {
                    out_mut.append_structure_full(s.to_owned(), Some(feat.to_owned()));
                }
            } else if let Ok(range) = fr.get::<gst::FractionRange>() {
                let c = r.checked_div(area);
                let (lo, hi) = (range.min(), range.max());
                match c {
                    Some(c) if rate_of(hi) > c => {
                        if rate_of(lo) > c {
                            log.push(format!("removing range for {}x{}", w, h));
                        } else {
                            let mut ns = s.to_owned();
                            let cf = gst::Fraction::new(c.min(i32::MAX as u64) as i32, 1);
                            if lo == cf {
                                // A single fraction, because the range would be empty.
                                ns.set("framerate", cf);
                            } else {
                                ns.set("framerate", gst::FractionRange::new(lo, cf));
                            }
                            out_mut.append_structure_full(ns, Some(feat.to_owned()));
                        }
                    }
                    _ => out_mut.append_structure_full(s.to_owned(), Some(feat.to_owned())),
                }
            } else if let Ok(list) = fr.get::<gst::List>() {
                let kept: Vec<glib::SendValue> = list
                    .iter()
                    .filter(|v| passes(v.get::<gst::Fraction>().map(rate_of).unwrap_or(0)))
                    .cloned()
                    .collect();
                let dropped = list.len() - kept.len();
                if dropped > 0 {
                    log.push(format!("dropping {} rates for {}x{}", dropped, w, h));
                }
                if !kept.is_empty() {
                    let mut ns = s.to_owned();
                    ns.set("framerate", gst::List::from_values(kept));
                    out_mut.append_structure_full(ns, Some(feat.to_owned()));
                }
            } else {
                out_mut.append_structure_full(s.to_owned(), Some(feat.to_owned()));
            }
        }
    }
    (out, log)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(extra: &str) -> gst::Caps {
        format!(
            "video/x-h264, stream-format=(string)byte-stream, alignment=(string)au{}",
            extra
        )
        .parse()
        .unwrap()
    }
    fn f(c: &gst::Caps) -> gst::Caps {
        filter_caps(c, 0x2ca3, 0x0023).0
    }
    fn assert_rows(input: &str, expect: Option<&str>) {
        gst::init().unwrap();
        let c = caps(input);
        let before = c.to_string();
        let r = f(&c);
        assert_eq!(c.to_string(), before);
        match expect {
            None => assert!(r.is_empty(), "{input}: got {r}"),
            Some("=") => assert!(r.is_strictly_equal(&c), "{input}: got {r}"),
            Some(e) => {
                let e = caps(e);
                assert!(r.is_strictly_equal(&e), "{input}: got {r}, want {e}")
            }
        }
    }

    #[test]
    fn filter_rows() {
        let wh = |w: &str, h: &str, fr: &str| {
            format!(", width=(int){w}, height=(int){h}, framerate={fr}")
        };
        let r = |w, h, fr, e: Option<&str>| assert_rows(&wh(w, h, fr), e);
        r(
            "3840",
            "2160",
            "(fraction){60/1, 30/1, 25/1}",
            Some(", width=(int)3840, height=(int)2160, framerate=(fraction){30/1, 25/1}"),
        );
        r("3840", "2160", "(fraction){60/1}", None);
        r(
            "3840",
            "2160",
            "(fraction){60/1, 30/1}",
            Some(", width=(int)3840, height=(int)2160, framerate=(fraction){30/1}"),
        );
        r(
            "1920",
            "1080",
            "(fraction){240/1, 120/1, 60/1}",
            Some(", width=(int)1920, height=(int)1080, framerate=(fraction){120/1, 60/1}"),
        );
        r(
            "2560",
            "1440",
            "(fraction)[1/1, 120/1]",
            Some(", width=(int)2560, height=(int)1440, framerate=(fraction)[1/1, 67/1]"),
        );
        r("2560", "1440", "(fraction)[68/1, 120/1]", None);
        r("1920", "1080", "(fraction)[1/1, 120/1]", Some("="));
        r("4096", "2160", "(fraction)30/1", None);
        r("4096", "2160", "(fraction)[30/1, 60/1]", None);
        r("4096", "2160", "(fraction)25/1", Some("="));
        r("3840", "2160", "(fraction){30000/1001}", Some("="));
        r("3840", "2160", "(fraction)0/1", Some("="));
        r("0", "0", "(fraction)[1/1, 1000/1]", Some("="));
        r("2147483647", "2147483647", "(fraction)2147483647/1", None);
        assert_rows(", height=(int)2160, framerate=(fraction){60/1}", Some("="));
        assert_rows(
            ", width=(int)[1, 3840], height=(int)2160, framerate=(fraction){60/1}",
            Some("="),
        );
        r("3840", "2160", "(string)abc", Some("="));
        assert_rows(", width=(int)3840, height=(int)2160", Some("="));
        r(
            "2560",
            "1440",
            "(fraction)[67/1, 120/1]",
            Some(", width=(int)2560, height=(int)1440, framerate=(fraction)67/1"),
        );
    }

    #[test]
    fn filter_further_rows() {
        gst::init().unwrap();
        let c: gst::Caps = "video/x-h264, width=(int)3840, height=(int)2160, framerate=(fraction){60/1}; \
             video/x-h264, width=(int)1920, height=(int)1080, framerate=(fraction){240/1, 120/1, 60/1}; \
             video/x-h264, width=(int)4096, height=(int)2160, framerate=(fraction)25/1"
            .parse()
            .unwrap();
        let r = filter_caps(&c, 0x12ca3, 0x30023).0;
        let e: gst::Caps =
            "video/x-h264, width=(int)1920, height=(int)1080, framerate=(fraction){120/1, 60/1}; \
             video/x-h264, width=(int)4096, height=(int)2160, framerate=(fraction)25/1"
                .parse()
                .unwrap();
        assert!(r.is_strictly_equal(&e));
        assert!(filter_caps(&c, 0x2ca3, 0x0024).0.is_strictly_equal(&c));
        assert!(filter_caps(&gst::Caps::new_any(), 0x2ca3, 0x23).0.is_any());
        assert!(filter_caps(&gst::Caps::new_empty(), 0x2ca3, 0x23)
            .0
            .is_empty());
    }

    #[test]
    fn wrapping_product() {
        // 2^30 x 2^30 cannot be given as i32; check the arithmetic directly.
        let area = (1u64 << 30).wrapping_mul(1u64 << 30);
        assert_eq!(area.wrapping_mul(16), 0);
    }
}
