// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Parsing of the UVC class-specific descriptors.
//!
//! Input is the raw configuration descriptor (index 0) in wire order. As in
//! libusb, class-specific interface descriptors belong to an interface only
//! when they come after its interface descriptor and before its first
//! endpoint descriptor.

pub const CS_INTERFACE: u8 = 0x24;
pub const DT_INTERFACE: u8 = 0x04;
pub const DT_ENDPOINT: u8 = 0x05;
pub const DT_SS_EP_COMPANION: u8 = 0x30;

pub const GUID_H264: [u8; 16] = [
    b'H', b'2', b'6', b'4', 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];
pub const GUID_H265: [u8; 16] = [
    b'H', b'2', b'6', b'5', 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

fn u16_at(d: &[u8], o: usize) -> u16 {
    let b = |i: usize| d.get(o + i).copied().unwrap_or(0) as u16;
    b(0) | (b(1) << 8)
}
fn u32_at(d: &[u8], o: usize) -> u32 {
    let b = |i: usize| d.get(o + i).copied().unwrap_or(0) as u32;
    b(0) | (b(1) << 8) | (b(2) << 16) | (b(3) << 24)
}
fn u8_at(d: &[u8], o: usize) -> u8 {
    d.get(o).copied().unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intervals {
    Discrete(Vec<u32>),
    Continuous { min: u32, max: u32, step: u32 },
}

impl Intervals {
    pub fn contains(&self, interval: u32) -> bool {
        match *self {
            Self::Discrete(ref list) => list.contains(&interval),
            Self::Continuous { min, max, step } => {
                let (first, last) = (min.min(max), min.max(max));
                first > 0
                    && (first..=last).contains(&interval)
                    && (interval == first || (step > 0 && (interval - first).is_multiple_of(step)))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct FrameDesc {
    pub subtype: u8,
    pub index: u8,
    pub width: u16,
    pub height: u16,
    pub max_bit_rate: u32,
    /// dwMaxVideoFrameBufferSize, or the size derived at open.
    pub buffer_size: u32,
    pub intervals: Intervals,
}

#[derive(Clone, Debug)]
pub struct FormatDesc {
    pub subtype: u8,
    pub index: u8,
    /// Present for uncompressed (0x04) and frame-based (0x10) formats.
    pub guid: Option<[u8; 16]>,
    pub bits_per_pixel: u8,
    pub frames: Vec<FrameDesc>,
}

#[derive(Clone, Debug, Default)]
pub struct EndpointDesc {
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
    pub ss_bytes_per_interval: Option<u16>,
}

#[derive(Clone, Debug, Default)]
pub struct AltSetting {
    pub alt: u8,
    pub endpoints: Vec<EndpointDesc>,
}

#[derive(Clone, Debug)]
pub struct StreamingInterface {
    pub number: u8,
    pub endpoint_address: u8,
    pub formats: Vec<FormatDesc>,
    /// All alternate settings of the interface, in descriptor order.
    pub alts: Vec<AltSetting>,
}

#[derive(Clone, Debug)]
pub struct Descriptors {
    pub vc_interface: u8,
    pub bcd_uvc: u16,
    pub clock_frequency: u32,
    /// (terminal id) of the first camera input terminal.
    pub camera_terminal: Option<u8>,
    /// First endpoint address of the VC interface (alt 0), 0 when none.
    pub vc_interrupt_endpoint: u8,
    pub vc_interrupt_max_packet: u16,
    pub streaming: Vec<StreamingInterface>,
}

#[derive(Default, Clone)]
struct RawIface {
    number: u8,
    alt: u8,
    class: u8,
    subclass: u8,
    cs: Vec<Vec<u8>>,
    endpoints: Vec<EndpointDesc>,
}

fn split(config: &[u8]) -> Vec<RawIface> {
    let mut out: Vec<RawIface> = Vec::new();
    let mut pos = 0usize;
    let mut seen_ep = false;
    while pos + 2 <= config.len() {
        let len = config[pos] as usize;
        if len < 2 {
            break;
        }
        let end = (pos + len).min(config.len());
        let d = &config[pos..end];
        match d[1] {
            DT_INTERFACE => {
                out.push(RawIface {
                    number: u8_at(d, 2),
                    alt: u8_at(d, 3),
                    class: u8_at(d, 5),
                    subclass: u8_at(d, 6),
                    ..Default::default()
                });
                seen_ep = false;
            }
            DT_ENDPOINT => {
                if let Some(i) = out.last_mut() {
                    i.endpoints.push(EndpointDesc {
                        address: u8_at(d, 2),
                        attributes: u8_at(d, 3),
                        max_packet_size: u16_at(d, 4),
                        interval: u8_at(d, 6),
                        ss_bytes_per_interval: None,
                    });
                    seen_ep = true;
                }
            }
            DT_SS_EP_COMPANION => {
                if let Some(e) = out.last_mut().and_then(|i| i.endpoints.last_mut()) {
                    if seen_ep && e.ss_bytes_per_interval.is_none() {
                        e.ss_bytes_per_interval = Some(u16_at(d, 4));
                    }
                }
            }
            CS_INTERFACE => {
                if let Some(i) = out.last_mut() {
                    if !seen_ep {
                        i.cs.push(d.to_vec());
                    }
                }
            }
            _ => {}
        }
        pos += len;
    }
    out
}

/// True when the configuration has an alternate setting of class 14,
/// subclass 2 (VideoStreaming).
pub fn is_uvc_device(config: &[u8]) -> bool {
    split(config)
        .iter()
        .any(|i| i.class == 14 && i.subclass == 2)
}

fn parse_frame(d: &[u8]) -> FrameDesc {
    let subtype = u8_at(d, 2);
    let based = subtype == 0x11;
    let (itype, ibase) = if based {
        (u8_at(d, 21), 26)
    } else {
        (u8_at(d, 25), 26)
    };
    let intervals = if itype == 0 {
        Intervals::Continuous {
            min: u32_at(d, ibase),
            max: u32_at(d, ibase + 4),
            step: u32_at(d, ibase + 8),
        }
    } else {
        Intervals::Discrete(
            (0..itype as usize)
                .map(|k| u32_at(d, ibase + 4 * k))
                .filter(|&iv| iv != 0)
                .collect(),
        )
    };
    FrameDesc {
        subtype,
        index: u8_at(d, 3),
        width: u16_at(d, 5),
        height: u16_at(d, 7),
        max_bit_rate: u32_at(d, 13),
        buffer_size: if based { 0 } else { u32_at(d, 17) },
        intervals,
    }
}

/// Parse the descriptors at open. Err when there is no VideoControl interface,
/// or it has an unknown UVC version or descriptor subtype.
pub fn parse(config: &[u8]) -> Result<Descriptors, &'static str> {
    let ifaces = split(config);
    // The first VideoControl interface (first alternate setting seen).
    let vc = ifaces
        .iter()
        .find(|i| i.class == 14 && i.subclass == 1)
        .ok_or("no VideoControl interface")?;
    let mut bcd = None;
    let mut clock = 0u32;
    let mut vs_numbers: Vec<u8> = Vec::new();
    let mut camera_terminal = None;
    for d in &vc.cs {
        match u8_at(d, 2) {
            0x01 => {
                let b = u16_at(d, 3);
                if !matches!(b, 0x0100 | 0x010A | 0x0110 | 0x0150) {
                    return Err("unsupported bcdUVC");
                }
                bcd = Some(b);
                clock = u32_at(d, 7);
                let n = u8_at(d, 11) as usize;
                vs_numbers = (0..n).map(|k| u8_at(d, 12 + k)).collect();
            }
            0x02 => {
                if camera_terminal.is_none() && u16_at(d, 4) == 0x0201 {
                    camera_terminal = Some(u8_at(d, 3));
                }
            }
            0x03..=0x06 => {}
            _ => return Err("unsupported VideoControl descriptor subtype"),
        }
    }
    let bcd_uvc = bcd.ok_or("no VideoControl header")?;
    let mut streaming = Vec::new();
    for num in vs_numbers {
        let alts: Vec<&RawIface> = ifaces.iter().filter(|i| i.number == num).collect();
        let Some(first) = alts.first() else { continue };
        if first.class != 14 || first.subclass != 2 {
            continue;
        }
        let mut endpoint_address = 0u8;
        let mut formats: Vec<FormatDesc> = Vec::new();
        for d in &first.cs {
            match u8_at(d, 2) {
                0x01 => endpoint_address = u8_at(d, 6),
                0x04 | 0x10 => {
                    let mut g = [0u8; 16];
                    for (k, b) in g.iter_mut().enumerate() {
                        *b = u8_at(d, 5 + k);
                    }
                    formats.push(FormatDesc {
                        subtype: u8_at(d, 2),
                        index: u8_at(d, 3),
                        guid: Some(g),
                        bits_per_pixel: u8_at(d, 21),
                        frames: Vec::new(),
                    });
                }
                0x06 => formats.push(FormatDesc {
                    subtype: 0x06,
                    index: u8_at(d, 3),
                    guid: None,
                    bits_per_pixel: 0,
                    frames: Vec::new(),
                }),
                0x05 | 0x07 | 0x11 => {
                    if let Some(f) = formats.last_mut() {
                        let fr_sub = u8_at(d, 2);
                        let ok = matches!(
                            (f.subtype, fr_sub),
                            (0x04, 0x05) | (0x06, 0x07) | (0x10, 0x11)
                        );
                        if ok {
                            let mut fr = parse_frame(d);
                            if fr.buffer_size == 0 && fr.width != 0 && fr.height != 0 {
                                let wh = (fr.width as u32).wrapping_mul(fr.height as u32);
                                fr.buffer_size = if f.bits_per_pixel == 0 {
                                    wh.wrapping_mul(2)
                                } else {
                                    wh.wrapping_mul(f.bits_per_pixel as u32) / 8
                                };
                            }
                            f.frames.push(fr);
                        }
                    }
                }
                _ => {}
            }
        }
        streaming.push(StreamingInterface {
            number: num,
            endpoint_address,
            formats,
            alts: alts
                .iter()
                .map(|i| AltSetting {
                    alt: i.alt,
                    endpoints: i.endpoints.clone(),
                })
                .collect(),
        });
    }
    let (ep, mps) = vc
        .endpoints
        .first()
        .map(|e| (e.address, e.max_packet_size))
        .unwrap_or((0, 0));
    Ok(Descriptors {
        vc_interface: vc.number,
        bcd_uvc,
        clock_frequency: clock,
        camera_terminal,
        vc_interrupt_endpoint: ep,
        vc_interrupt_max_packet: mps,
        streaming,
    })
}

impl Descriptors {
    /// Length of the probe and commit controls, by UVC version.
    pub fn probe_len(&self) -> usize {
        if self.bcd_uvc >= 0x0110 {
            34
        } else {
            26
        }
    }

    /// Lookup by (format index, frame index) across all streaming
    /// interfaces, first match, MJPEG included.
    pub fn frame_by_index(&self, format: u8, frame: u8) -> Option<&FrameDesc> {
        for s in &self.streaming {
            for f in &s.formats {
                if f.index != format {
                    continue;
                }
                if let Some(fr) = f.frames.iter().find(|fr| fr.index == frame) {
                    return Some(fr);
                }
            }
        }
        None
    }
}

/// Builders for synthetic descriptors, used by the mock device and tests.
pub mod build {
    pub fn interface(number: u8, alt: u8, n_ep: u8, class: u8, subclass: u8) -> Vec<u8> {
        vec![9, 4, number, alt, n_ep, class, subclass, 0, 0]
    }
    pub fn endpoint(address: u8, attributes: u8, mps: u16) -> Vec<u8> {
        vec![7, 5, address, attributes, mps as u8, (mps >> 8) as u8, 1]
    }
    pub fn ss_companion(bytes_per_interval: u16) -> Vec<u8> {
        vec![
            6,
            0x30,
            0,
            0,
            bytes_per_interval as u8,
            (bytes_per_interval >> 8) as u8,
        ]
    }
    pub fn vc_header(bcd: u16, clock: u32, vs: &[u8]) -> Vec<u8> {
        let mut d = vec![0, 0x24, 0x01, bcd as u8, (bcd >> 8) as u8, 0, 0];
        d.extend_from_slice(&clock.to_le_bytes());
        d.push(vs.len() as u8);
        d.extend_from_slice(vs);
        d[0] = d.len() as u8;
        d
    }
    pub fn input_terminal(id: u8, ttype: u16) -> Vec<u8> {
        let mut d = vec![18, 0x24, 0x02, id, ttype as u8, (ttype >> 8) as u8, 0, 0];
        d.resize(18, 0);
        d
    }
    pub fn output_terminal(id: u8, source: u8) -> Vec<u8> {
        vec![9, 0x24, 0x03, id, 0x01, 0x01, 0, source, 0]
    }
    pub fn vc_subtype(subtype: u8) -> Vec<u8> {
        vec![8, 0x24, subtype, 9, 0, 0, 0, 0]
    }
    pub fn vs_input_header(n_formats: u8, endpoint: u8) -> Vec<u8> {
        vec![
            14, 0x24, 0x01, n_formats, 0, 0, endpoint, 0, 0, 0, 0, 0, 1, 0,
        ]
    }
    /// Frame-based (0x10) or uncompressed (0x04) format with a GUID.
    pub fn format_guid(subtype: u8, index: u8, n_frames: u8, guid: &[u8; 16], bpp: u8) -> Vec<u8> {
        let mut d = vec![0, 0x24, subtype, index, n_frames];
        d.extend_from_slice(guid);
        d.push(bpp);
        d.extend_from_slice(&[1, 0, 0, 0, 0]);
        if subtype == 0x10 {
            d.push(0); // bVariableSize
        }
        d[0] = d.len() as u8;
        d
    }
    pub fn format_mjpeg(index: u8, n_frames: u8) -> Vec<u8> {
        vec![11, 0x24, 0x06, index, n_frames, 0, 1, 0, 0, 0, 0]
    }
    pub enum Iv<'a> {
        Discrete(&'a [u32]),
        Continuous(u32, u32, u32),
    }
    /// Frame descriptor: subtype 0x11 (frame-based) or 0x05/0x07.
    pub fn frame(
        subtype: u8,
        index: u8,
        w: u16,
        h: u16,
        max_bit_rate: u32,
        buffer_size: u32,
        iv: Iv,
    ) -> Vec<u8> {
        let mut d = vec![0, 0x24, subtype, index, 0];
        d.extend_from_slice(&w.to_le_bytes());
        d.extend_from_slice(&h.to_le_bytes());
        d.extend_from_slice(&1000u32.to_le_bytes()); // min bit rate
        d.extend_from_slice(&max_bit_rate.to_le_bytes());
        let (itype, list): (u8, Vec<u32>) = match iv {
            Iv::Discrete(l) => (l.len() as u8, l.to_vec()),
            Iv::Continuous(a, b, c) => (0, vec![a, b, c]),
        };
        let default = list.first().copied().unwrap_or(0);
        if subtype == 0x11 {
            d.extend_from_slice(&default.to_le_bytes());
            d.push(itype);
            d.extend_from_slice(&0u32.to_le_bytes()); // dwBytesPerLine
        } else {
            d.extend_from_slice(&buffer_size.to_le_bytes());
            d.extend_from_slice(&default.to_le_bytes());
            d.push(itype);
        }
        for v in list {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d[0] = d.len() as u8;
        d
    }
    pub fn config(body: &[u8], n_ifaces: u8) -> Vec<u8> {
        let total = (9 + body.len()) as u16;
        let mut d = vec![
            9,
            2,
            total as u8,
            (total >> 8) as u8,
            n_ifaces,
            1,
            0,
            0x80,
            250,
        ];
        d.extend_from_slice(body);
        d
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;

    fn cam(bcd: u16, extra_vc: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(interface(0, 0, 1, 14, 1));
        b.extend(vc_header(bcd, 48_000_000, &[1]));
        b.extend(input_terminal(1, 0x0201));
        b.extend(output_terminal(2, 1));
        for e in extra_vc {
            b.extend(e.clone());
        }
        b.extend(endpoint(0x83, 3, 16));
        b.extend(interface(1, 0, 0, 14, 2));
        b.extend(vs_input_header(2, 0x81));
        b.extend(format_guid(0x10, 1, 2, &GUID_H264, 16));
        b.extend(frame(
            0x11,
            1,
            1920,
            1080,
            8_000_000,
            0,
            Iv::Discrete(&[333_333]),
        ));
        b.extend(frame(
            0x11,
            2,
            1280,
            720,
            4_000_000,
            0,
            Iv::Continuous(333_333, 666_666, 333_333),
        ));
        b.extend(format_mjpeg(2, 1));
        b.extend(frame(0x07, 1, 640, 480, 1, 0, Iv::Discrete(&[333_333])));
        b.extend(interface(1, 1, 1, 14, 2));
        b.extend(endpoint(0x81, 5, 0x1400));
        config(&b, 2)
    }

    #[test]
    fn parses_camera() {
        let d = parse(&cam(0x0110, &[])).unwrap();
        assert_eq!(d.bcd_uvc, 0x0110);
        assert_eq!(d.probe_len(), 34);
        assert_eq!(d.clock_frequency, 48_000_000);
        assert_eq!(d.camera_terminal, Some(1));
        assert_eq!(d.vc_interrupt_endpoint, 0x83);
        assert_eq!(d.streaming.len(), 1);
        let s = &d.streaming[0];
        assert_eq!(s.endpoint_address, 0x81);
        assert_eq!(s.alts.len(), 2);
        assert_eq!(s.formats.len(), 2);
        let f = &s.formats[0];
        assert_eq!(f.guid, Some(GUID_H264));
        assert_eq!(f.frames[0].intervals, Intervals::Discrete(vec![333_333]));
        // Derived size: 1920*1080*16/8.
        assert_eq!(f.frames[0].buffer_size, 1920 * 1080 * 2);
        assert_eq!(
            f.frames[1].intervals,
            Intervals::Continuous {
                min: 333_333,
                max: 666_666,
                step: 333_333
            }
        );
        // MJPEG frame without bpp: w*h*2.
        assert_eq!(s.formats[1].frames[0].buffer_size, 640 * 480 * 2);
        assert_eq!(d.frame_by_index(2, 1).unwrap().width, 640);
        assert!(is_uvc_device(&cam(0x0100, &[])));
    }

    #[test]
    fn open_rules() {
        assert_eq!(parse(&cam(0x0100, &[])).unwrap().probe_len(), 26);
        assert_eq!(parse(&cam(0x0150, &[])).unwrap().probe_len(), 34);
        assert!(parse(&cam(0x0200, &[])).is_err());
        assert!(parse(&cam(0x0110, &[vc_subtype(0x07)])).is_err());
        assert!(parse(&cam(
            0x0110,
            &[vc_subtype(0x04), vc_subtype(0x05), vc_subtype(0x06)]
        ))
        .is_ok());
    }
}
