// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Camera terminal pan, tilt and zoom.

use crate::transport::{UsbResult, ERR_IO};
use crate::uvc::{UvcDevice, GET_CUR, GET_MAX, GET_MIN, GET_RES, SET_CUR};

pub const SEL_PAN_TILT: u8 = 0x0D;
pub const SEL_ZOOM: u8 = 0x0B;

/// Access to the camera terminal controls; the device implements it, tests
/// may supply their own.
pub trait ControlXfer {
    fn xfer(&self, req: u8, sel: u8, data: &mut [u8]) -> UsbResult<usize>;
}

impl ControlXfer for UvcDevice {
    fn xfer(&self, req: u8, sel: u8, data: &mut [u8]) -> UsbResult<usize> {
        self.terminal_control(req, sel, data)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Axis {
    pub supported: bool,
    pub min: i32,
    pub max: i32,
    pub cur: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Pan,
    Tilt,
    Zoom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PtzState {
    pub pan: Axis,
    pub tilt: Axis,
    pub zoom: Axis,
}

/// Write failure: `None` when nothing was sent (no device, axis not
/// supported), `Some(code)` for a failed transfer.
pub type WriteError = Option<i32>;

fn xfer_exact(x: &dyn ControlXfer, req: u8, sel: u8, data: &mut [u8]) -> UsbResult<()> {
    if x.xfer(req, sel, data)? != data.len() {
        return Err(ERR_IO);
    }
    Ok(())
}

fn get(x: &dyn ControlXfer, req: u8, sel: u8, len: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len];
    xfer_exact(x, req, sel, &mut buf).ok()?;
    Some(buf)
}

fn i32_at(b: &[u8], o: usize) -> i32 {
    i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u16_at(b: &[u8], o: usize) -> i32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as i32
}

impl PtzState {
    pub fn axis(&self, w: Which) -> &Axis {
        match w {
            Which::Pan => &self.pan,
            Which::Tilt => &self.tilt,
            Which::Zoom => &self.zoom,
        }
    }

    fn axis_mut(&mut self, w: Which) -> &mut Axis {
        match w {
            Which::Pan => &mut self.pan,
            Which::Tilt => &mut self.tilt,
            Which::Zoom => &mut self.zoom,
        }
    }

    /// Read the ranges and current values. Without a camera terminal every
    /// request fails, so all axes stay unsupported.
    pub fn probe(&mut self, x: &dyn ControlXfer) {
        *self = PtzState::default();
        let three = |sel, len| {
            let mn = get(x, GET_MIN, sel, len);
            let mx = get(x, GET_MAX, sel, len);
            let res = get(x, GET_RES, sel, len);
            res?;
            Some((mn?, mx?))
        };
        if let Some((mn, mx)) = three(SEL_PAN_TILT, 8) {
            self.pan.min = i32_at(&mn, 0);
            self.tilt.min = i32_at(&mn, 4);
            self.pan.max = i32_at(&mx, 0);
            self.tilt.max = i32_at(&mx, 4);
            // SET_CUR always writes both axes. Without a complete position
            // we cannot preserve the axis the caller wants to leave alone.
            if let Some(cur) = get(x, GET_CUR, SEL_PAN_TILT, 8) {
                self.pan.supported = self.pan.min < self.pan.max;
                self.tilt.supported = self.tilt.min < self.tilt.max;
                self.pan.cur = i32_at(&cur, 0);
                self.tilt.cur = i32_at(&cur, 4);
            }
        }
        if let Some((mn, mx)) = three(SEL_ZOOM, 2) {
            let (mn, mx) = (u16_at(&mn, 0), u16_at(&mx, 0));
            if mn < mx {
                self.zoom.min = mn;
                self.zoom.max = mx;
                self.zoom.supported = true;
                if let Some(cur) = get(x, GET_CUR, SEL_ZOOM, 2) {
                    self.zoom.cur = u16_at(&cur, 0);
                }
            }
        }
    }

    /// Clamp and write one value. `x` is `None` when no device is open.
    pub fn write(
        &mut self,
        x: Option<&dyn ControlXfer>,
        w: Which,
        value: i32,
    ) -> Result<(), WriteError> {
        let Some(x) = x else { return Err(None) };
        let a = *self.axis(w);
        if !a.supported {
            return Err(None);
        }
        let v = value.clamp(a.min, a.max);
        let r = match w {
            Which::Pan | Which::Tilt => {
                let (p, t) = if w == Which::Pan {
                    (v, self.tilt.cur)
                } else {
                    (self.pan.cur, v)
                };
                let mut d = [0u8; 8];
                d[..4].copy_from_slice(&p.to_le_bytes());
                d[4..].copy_from_slice(&t.to_le_bytes());
                xfer_exact(x, SET_CUR, SEL_PAN_TILT, &mut d)
            }
            Which::Zoom => {
                let mut d = (v as u16).to_le_bytes();
                xfer_exact(x, SET_CUR, SEL_ZOOM, &mut d)
            }
        };
        match r {
            Ok(()) => {
                self.axis_mut(w).cur = v;
                Ok(())
            }
            Err(e) => Err(Some(e)),
        }
    }

    pub fn any_supported(&self) -> bool {
        self.pan.supported || self.tilt.supported || self.zoom.supported
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    type AnswerFn = Box<dyn Fn(u8, u8, &mut [u8]) -> UsbResult<usize>>;

    struct Fake {
        log: RefCell<Vec<(u8, u8, Vec<u8>)>>,
        answer: AnswerFn,
    }
    impl ControlXfer for Fake {
        fn xfer(&self, req: u8, sel: u8, data: &mut [u8]) -> UsbResult<usize> {
            let r = (self.answer)(req, sel, data);
            self.log.borrow_mut().push((req, sel, data.to_vec()));
            r
        }
    }

    fn le8(a: i32, b: i32) -> Vec<u8> {
        let mut v = a.to_le_bytes().to_vec();
        v.extend_from_slice(&b.to_le_bytes());
        v
    }

    fn fake() -> Fake {
        Fake {
            log: RefCell::new(vec![]),
            answer: Box::new(|req, sel, d| {
                let v = match (req, sel) {
                    (GET_MIN, SEL_PAN_TILT) => le8(-100, 5),
                    (GET_MAX, SEL_PAN_TILT) => le8(100, 5),
                    (GET_RES, SEL_PAN_TILT) => le8(1, 1),
                    (GET_CUR, SEL_PAN_TILT) => le8(10, 5),
                    (GET_MIN, SEL_ZOOM) => 100u16.to_le_bytes().to_vec(),
                    (GET_MAX, SEL_ZOOM) => 400u16.to_le_bytes().to_vec(),
                    (GET_RES, SEL_ZOOM) => 1u16.to_le_bytes().to_vec(),
                    (GET_CUR, SEL_ZOOM) => 150u16.to_le_bytes().to_vec(),
                    (SET_CUR, _) => return Ok(d.len()),
                    _ => return Err(-9),
                };
                d.copy_from_slice(&v);
                Ok(d.len())
            }),
        }
    }

    /// Each axis judged on its own; current values taken even
    /// for an unsupported axis.
    #[test]
    fn probe_per_axis() {
        let f = fake();
        let mut s = PtzState::default();
        s.probe(&f);
        assert!(s.pan.supported && !s.tilt.supported && s.zoom.supported);
        assert_eq!((s.pan.cur, s.tilt.cur, s.zoom.cur), (10, 5, 150));
        assert_eq!((s.zoom.min, s.zoom.max), (100, 400));
    }

    /// Clamp the requested axis and preserve the other axis.
    #[test]
    fn write_clamps_and_keeps() {
        let f = fake();
        let mut s = PtzState::default();
        s.probe(&f);
        f.log.borrow_mut().clear();
        assert_eq!(s.write(Some(&f), Which::Pan, 5000), Ok(()));
        assert_eq!(s.pan.cur, 100);
        assert_eq!(f.log.borrow()[0], (SET_CUR, SEL_PAN_TILT, le8(100, 5)));
        assert_eq!(s.write(Some(&f), Which::Tilt, 1), Err(None));
        assert_eq!(s.write(None, Which::Pan, 1), Err(None));
        assert_eq!(s.write(Some(&f), Which::Zoom, 0), Ok(()));
        assert_eq!(s.zoom.cur, 100);
    }
}
