// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Device selector parsing.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    Ordinal(u32),
    Vendor(u16, u16),
    Bus(u8, u8),
    Serial(Vec<u8>),
}

/// Snapshot the property once so device lookup and cache identity agree
/// even if the application changes `index` during a retry.
pub(crate) struct Selection {
    pub index: Vec<u8>,
    pub selector: Selector,
}

impl Selection {
    pub fn new(index: Option<Vec<u8>>) -> Option<Self> {
        let index = index?;
        let selector = parse(Some(&index))?;
        Some(Self { index, selector })
    }
}

/// C `isspace` in the C locale.
fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Convert a whole field as `strtol(field, &end, base)` does on a 64-bit
/// `long`, and require that nothing is left over. Returns None for an empty
/// field, leftover characters or overflow.
pub fn strtol_full(field: &[u8], base: u32) -> Option<i64> {
    let (v, used) = strtol(field, base)?;
    if used != field.len() {
        return None;
    }
    v
}

/// Returns `(value or None on overflow, bytes consumed)`; None when no
/// conversion was made.
pub fn strtol(s: &[u8], base: u32) -> Option<(Option<i64>, usize)> {
    let mut i = 0;
    while i < s.len() && is_c_space(s[i]) {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    if base == 16
        && i + 2 < s.len() + 1
        && i + 1 < s.len()
        && s[i] == b'0'
        && (s[i + 1] == b'x' || s[i + 1] == b'X')
        && s.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
    {
        i += 2;
    }
    let start = i;
    let mut acc: i128 = 0;
    let mut overflow = false;
    while i < s.len() {
        let Some(d) = (s[i] as char).to_digit(base) else {
            break;
        };
        if !overflow {
            acc = acc * base as i128 + d as i128;
            if acc > i64::MAX as i128 + 1 {
                overflow = true;
            }
        }
        i += 1;
    }
    if i == start {
        return None;
    }
    let v = if neg { -acc } else { acc };
    if overflow || v > i64::MAX as i128 || v < i64::MIN as i128 {
        return Some((None, i));
    }
    Some((Some(v as i64), i))
}

fn field(s: &[u8], base: u32, max: i64) -> Option<i64> {
    let v = strtol_full(s, base)?;
    if (0..=max).contains(&v) {
        Some(v)
    } else {
        None
    }
}

pub fn parse(sel: Option<&[u8]>) -> Option<Selector> {
    let s = sel?;
    if let Some(rest) = s.strip_prefix(b"serial:") {
        if rest.is_empty() {
            return None;
        }
        return Some(Selector::Serial(rest.to_vec()));
    }
    if let Some(rest) = s.strip_prefix(b"bus:") {
        let c = rest.iter().position(|&b| b == b':')?;
        let bus = field(&rest[..c], 10, 255)?;
        let addr = field(&rest[c + 1..], 10, 255)?;
        return Some(Selector::Bus(bus as u8, addr as u8));
    }
    if let Some(c) = s.iter().position(|&b| b == b':') {
        let vid = field(&s[..c], 16, 0xffff)?;
        let pid = field(&s[c + 1..], 16, 0xffff)?;
        return Some(Selector::Vendor(vid as u16, pid as u16));
    }
    Some(Selector::Ordinal(field(s, 10, i32::MAX as i64)? as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        let p = |s: &str| parse(Some(s.as_bytes()));
        assert_eq!(parse(None), None);
        for s in ["0", " 0", "+0"] {
            assert_eq!(p(s), Some(Selector::Ordinal(0)), "{s}");
        }
        assert_eq!(p("2ca3:0023"), Some(Selector::Vendor(0x2ca3, 0x23)));
        assert_eq!(p("0x2CA3:0x23"), Some(Selector::Vendor(0x2ca3, 0x23)));
        assert_eq!(p("bus:3:7"), Some(Selector::Bus(3, 7)));
        assert_eq!(p("serial:AB 12"), Some(Selector::Serial(b"AB 12".to_vec())));
        for s in [
            "-1",
            "1 ",
            "1.0",
            "2147483648",
            "Serial:AB12",
            "BUS:3:7",
            "2ca3:",
            "bus:3",
            "bus:3:7:1",
            "1:2:3",
            "serial:",
            "",
            "0x:1",
            "99999999999999999999",
            "bus:256:1",
            "10000:1",
        ] {
            assert_eq!(p(s), None, "{s:?}");
        }
        assert_eq!(p("2147483647"), Some(Selector::Ordinal(2147483647)));
        assert_eq!(p("-0"), Some(Selector::Ordinal(0)));
        assert_eq!(p("\t7"), Some(Selector::Ordinal(7)));
        assert_eq!(p("bus: 3:+7"), Some(Selector::Bus(3, 7)));
    }

    #[test]
    fn strtol_like() {
        assert_eq!(strtol(b"  -12abc", 10), Some((Some(-12), 5)));
        assert_eq!(strtol(b"0x", 16), Some((Some(0), 1)));
        assert_eq!(strtol(b"x", 16), None);
        assert_eq!(strtol(b"9223372036854775808", 10).unwrap().0, None);
        assert_eq!(
            strtol(b"-9223372036854775808", 10).unwrap().0,
            Some(i64::MIN)
        );
    }
}
