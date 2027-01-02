// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Element tests on the in-process mock device (`mock::World`).

use gst::prelude::*;
use gst_base::prelude::*;
use gstlibuvch264src::descriptors::build as b;
use gstlibuvch264src::descriptors::{GUID_H264, GUID_H265};
use gstlibuvch264src::element::{Hooks, UvcSrc};
use gstlibuvch264src::mock::{CameraSpec, MockBackend, World};
use gstlibuvch264src::transport::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

const UNIT: Duration = Duration::from_millis(100);

fn init() {
    static O: Once = Once::new();
    O.call_once(|| {
        gst::init().unwrap();
        gstlibuvch264src::plugin_register_static().unwrap();
    });
}

/// A folder for one test. The sockets go in here and a socket path holds only
/// 107 bytes, so the folder must not depend on where the checkout is.
fn tmpdir(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "uvcsrc-{}-{}-{}",
        tag,
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn hooks(world: &Arc<World>, tmp: &Path) -> Hooks {
    Hooks {
        backend: MockBackend::new(world.clone()),
        cache_dir: Some(tmp.join("cache")),
        sysfs_root: tmp.join("sys"),
        xdg: Some(Some(tmp.into())),
        wait_unit: UNIT,
        stop_step: Duration::from_millis(20),
        client_wait: Duration::from_millis(200),
        sysfs_hold: Duration::from_millis(10),
    }
}

fn new_src() -> UvcSrc {
    init();
    gst::ElementFactory::make("libuvch264src")
        .build()
        .unwrap()
        .downcast()
        .unwrap()
}

struct Rig {
    pipe: gst::Pipeline,
    src: UvcSrc,
    _filter: gst::Element,
    sink: gst_app::AppSink,
    world: Arc<World>,
    tmp: PathBuf,
}

impl Rig {
    fn new(cams: Vec<CameraSpec>, caps: Option<&str>) -> Rig {
        let world = World::new(cams);
        Self::with_world(world, caps)
    }

    fn with_world(world: Arc<World>, caps: Option<&str>) -> Rig {
        let src = new_src();
        let tmp = tmpdir("rig");
        src.set_hooks(hooks(&world, &tmp));
        let filter = gst::ElementFactory::make("capsfilter").build().unwrap();
        if let Some(c) = caps {
            filter.set_property("caps", c.parse::<gst::Caps>().unwrap());
        }
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(1000)
            .build();
        let pipe = gst::Pipeline::new();
        pipe.add_many([src.upcast_ref::<gst::Element>(), &filter, sink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([src.upcast_ref::<gst::Element>(), &filter, sink.upcast_ref()])
            .unwrap();
        Rig {
            pipe,
            src,
            _filter: filter,
            sink,
            world,
            tmp,
        }
    }

    fn state(&self, s: gst::State) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        let r = self.pipe.set_state(s);
        // PLAYING completes only with the first buffer (the sink prerolls),
        // so only the earlier changes are waited for.
        if r.is_ok() && s != gst::State::Playing {
            let _ = self.pipe.state(gst::ClockTime::from_seconds(5));
        }
        r
    }

    fn messages(&self) -> Vec<gst::Message> {
        let bus = self.pipe.bus().unwrap();
        std::iter::from_fn(|| bus.pop()).collect()
    }

    /// Wait for the next ERROR on the bus.
    fn wait_error(&self, timeout: Duration) -> Option<gst::Message> {
        let bus = self.pipe.bus().unwrap();
        bus.timed_pop_filtered(
            gst::ClockTime::from_nseconds(timeout.as_nanos() as u64),
            &[gst::MessageType::Error],
        )
    }

    fn pull(&self) -> Option<gst::Sample> {
        self.sink.try_pull_sample(gst::ClockTime::from_seconds(3))
    }

    fn src_caps(&self) -> Option<gst::Caps> {
        self.src.static_pad("src").unwrap().current_caps()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.pipe.set_state(gst::State::Null);
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

/// ERRORs in the resource domain: the element's own.
fn resource_errors(msgs: &[gst::Message]) -> Vec<gst::ResourceError> {
    msgs.iter()
        .filter_map(|m| match m.view() {
            gst::MessageView::Error(e) => e.error().kind::<gst::ResourceError>(),
            _ => None,
        })
        .collect()
}

fn errors(msgs: &[gst::Message]) -> Vec<glib::Error> {
    msgs.iter()
        .filter_map(|m| match m.view() {
            gst::MessageView::Error(e) => Some(e.error()),
            _ => None,
        })
        .collect()
}

use gst::glib;

fn nal(t: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x60 | t];
    v.extend_from_slice(body);
    v
}

fn idr_frame() -> Vec<u8> {
    [
        nal(7, &[0x42, 0x00, 0x1f, 0xaa]),
        nal(8, &[0xce, 0x3c, 0x80]),
        nal(5, &[0x88, 0x11, 0x22]),
    ]
    .concat()
}

fn p_frame() -> Vec<u8> {
    nal(1, &[0x88, 0x33, 0x44])
}

/// Push one IDR then `n` P frames, one per `gap`.
fn feed(world: &World, n: usize, gap: Duration) {
    assert!(world.push_frame(0, &idr_frame()));
    for _ in 0..n {
        std::thread::sleep(gap);
        world.push_frame(0, &p_frame());
    }
}

fn controls(world: &World, pat: &str) -> Vec<String> {
    world
        .calls()
        .into_iter()
        .filter(|c| c.contains(pat))
        .collect()
}

fn s0(caps: &gst::Caps) -> &gst::StructureRef {
    caps.structure(0).unwrap()
}

// ---- Element ----

#[test]
fn factories() {
    init();
    let mut types = vec![];
    for name in ["libuvcsrc", "libuvch26xsrc", "libuvch264src"] {
        let f = gst::ElementFactory::find(name).unwrap();
        assert_eq!(f.rank(), gst::Rank::NONE);
        assert_eq!(
            f.metadata(gst::ELEMENT_METADATA_KLASS),
            Some("Source/Video")
        );
        types.push(f.create().build().unwrap().type_());
    }
    assert!(types.iter().all(|t| *t == types[0]));
    let p = gst::Registry::get().find_plugin("libuvch264src").unwrap();
    let feats = gst::Registry::get().features_by_plugin("libuvch264src");
    assert_eq!(feats.len(), 3, "three element factories");
    assert_eq!(p.plugin_name(), "libuvch264src");
}

#[test]
fn pad_template() {
    let src = new_src();
    let tmpls: Vec<gst::PadTemplate> = src.pad_template_list().into_iter().collect();
    assert_eq!(tmpls.len(), 1);
    let t = &tmpls[0];
    assert_eq!(t.name_template(), "src");
    assert_eq!(t.direction(), gst::PadDirection::Src);
    assert_eq!(t.presence(), gst::PadPresence::Always);
    let want: gst::Caps = "video/x-h264, stream-format=(string)byte-stream, alignment=(string)au; \
                           video/x-h265, stream-format=(string)byte-stream, alignment=(string)au"
        .parse()
        .unwrap();
    assert!(t.caps().is_strictly_equal(&want));
    assert_eq!(s0(t.caps()).name(), "video/x-h264");
    assert_eq!(src.pads().len(), 1);
}

#[test]
fn no_interfaces() {
    let src = new_src();
    assert!(src.type_().interfaces().is_empty());
}

#[test]
fn live_defaults() {
    let src = new_src();
    assert!(src.is_live());
    assert!(!src.property::<bool>("do-timestamp"));
    assert_eq!(src.property::<i32>("num-buffers"), -1);
    let mut q = gst::query::Seeking::new(gst::Format::Time);
    assert!(src.static_pad("src").unwrap().query(&mut q));
    assert!(!q.result().0);

    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("num-buffers", 3i32);
    assert_eq!(
        r.pipe.set_state(gst::State::Paused),
        Ok(gst::StateChangeSuccess::NoPreroll)
    );
    r.state(gst::State::Playing).unwrap();
    std::thread::spawn({
        let w = r.world.clone();
        move || feed(&w, 5, Duration::from_millis(10))
    });
    for _ in 0..3 {
        r.pull().unwrap();
    }
    let seg = r
        .sink
        .static_pad("sink")
        .unwrap()
        .sticky_event::<gst::event::Segment>(0)
        .unwrap();
    assert_eq!(seg.segment().format(), gst::Format::Time);
    let bus = r.pipe.bus().unwrap();
    assert!(bus
        .timed_pop_filtered(gst::ClockTime::from_seconds(3), &[gst::MessageType::Eos])
        .is_some());
}

#[test]
fn caps_query() {
    let src = new_src();
    let pad = src.static_pad("src").unwrap();
    assert!(pad
        .query_caps(None)
        .is_strictly_equal(&pad.pad_template_caps()));
    let h265 = pad.query_caps(Some(&"video/x-h265".parse().unwrap()));
    assert_eq!(h265.size(), 1);
    assert_eq!(s0(&h265).name(), "video/x-h265");
    assert!(pad
        .query_caps(Some(&"video/x-raw".parse().unwrap()))
        .is_empty());

    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 2, Duration::from_millis(10)));
    r.pull().unwrap();
    let pad = r.src.static_pad("src").unwrap();
    assert!(pad
        .query_caps(None)
        .is_strictly_equal(&pad.pad_template_caps()));
}

fn latency(src: &UvcSrc) -> (bool, gst::ClockTime, Option<gst::ClockTime>) {
    let mut q = gst::query::Latency::new();
    assert!(src.static_pad("src").unwrap().query(&mut q));
    q.result()
}

#[test]
fn latency_query() {
    let src = new_src();
    assert_eq!(
        latency(&src),
        (true, gst::ClockTime::ZERO, Some(gst::ClockTime::ZERO))
    );
    for (iv, ns) in [
        (333_333u32, 33_333_333u64),
        (400_000, 40_000_000),
        (166_666, 16_666_666),
    ] {
        let cam =
            CameraSpec::with_formats(0x0110, &[(GUID_H264, &[(640, 480, &[iv][..])][..])], false);
        let r = Rig::new(vec![cam], None);
        r.state(gst::State::Paused).unwrap();
        let t = Instant::now();
        while r.src_caps().is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let l = gst::ClockTime::from_nseconds(ns);
        assert_eq!(latency(&r.src), (true, l, Some(l)), "interval {iv}");
    }
}

#[test]
fn no_notify() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let s2 = seen.clone();
    r.src.connect_notify(None, move |_, p| {
        s2.lock().unwrap().push(p.name().to_string())
    });
    r.src.set_property("control-socket", true);
    r.src.set_property("transfer-buffers", 8u32);
    seen.lock().unwrap().clear();
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 2, Duration::from_millis(10)));
    r.pull().unwrap();
    r.state(gst::State::Null).unwrap();
    let seen = seen.lock().unwrap().clone();
    for p in [
        "deliverable-caps",
        "control-socket-path",
        "max-payload",
        "transfer-buffers",
    ] {
        assert!(!seen.iter().any(|s| s == p), "notify for {p}");
    }
    assert!(r
        .src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .is_some());
    assert!(r
        .src
        .property::<Option<String>>("control-socket-path")
        .is_some());
}

// ---- Negotiation ----

#[test]
fn mode_list() {
    let r = Rig::new(
        vec![CameraSpec::with_formats(
            0x0110,
            &[
                (
                    GUID_H264,
                    &[(1920, 1080, &[333_333, 666_666, 333_333][..])][..],
                ),
                (GUID_H265, &[(3840, 2160, &[400_000][..])][..]),
            ],
            false,
        )],
        None,
    );
    assert!(r
        .src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .is_none());
    r.state(gst::State::Paused).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let c = r
        .src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .unwrap();
    let want: gst::Caps = "video/x-h264, stream-format=(string)byte-stream, alignment=(string)au, width=(int)1920, height=(int)1080, framerate=(fraction){30/1, 15/1, 30/1}; \
                           video/x-h265, stream-format=(string)byte-stream, alignment=(string)au, width=(int)3840, height=(int)2160, framerate=(fraction){25/1}"
        .parse()
        .unwrap();
    assert!(c.is_strictly_equal(&want), "{c}");
}

fn choice_cam() -> CameraSpec {
    CameraSpec::with_formats(
        0x0110,
        &[
            (
                GUID_H264,
                &[
                    (1280, 720, &[333_333, 166_666][..]),
                    (1920, 1080, &[333_333, 400_000][..]),
                ][..],
            ),
            (GUID_H265, &[(1920, 1080, &[200_000][..])][..]),
            (GUID_H264, &[(1920, 1080, &[166_666][..])][..]),
        ],
        false,
    )
}

/// The probe SET_CUR proposal: (format, frame, interval).
fn proposal(world: &World) -> (u8, u8, u32) {
    let set = controls(world, "SET_CUR sel=0x01");
    let last = set.last().expect("probe SET_CUR");
    let hex = last.split("data=").nth(1).unwrap();
    let d: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    (d[2], d[3], u32::from_le_bytes([d[4], d[5], d[6], d[7]]))
}

#[test]
fn mode_choice() {
    for (filter, name, w, h, rate, prop) in [
        (None, "video/x-h264", 1920, 1080, 60, (3, 1, 166_666)),
        (
            Some("video/x-h265"),
            "video/x-h265",
            1920,
            1080,
            50,
            (2, 1, 200_000),
        ),
        (
            Some("video/x-h264,width=1280,height=720"),
            "video/x-h264",
            1280,
            720,
            60,
            (1, 1, 166_666),
        ),
        (
            Some("video/x-h264,framerate=30/1"),
            "video/x-h264",
            1920,
            1080,
            30,
            (1, 2, 333_333),
        ),
        (
            Some("video/x-h264,profile=high"),
            "video/x-h264",
            1920,
            1080,
            60,
            (3, 1, 166_666),
        ),
        (
            Some("video/x-h264,profile={high,main}"),
            "video/x-h264",
            1920,
            1080,
            60,
            (3, 1, 166_666),
        ),
    ] {
        let r = Rig::new(vec![choice_cam()], filter);
        r.state(gst::State::Paused).unwrap();
        let t = Instant::now();
        while r.src_caps().is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let caps = r
            .src_caps()
            .unwrap_or_else(|| panic!("no caps for {filter:?}"));
        assert!(caps.is_fixed(), "{caps}");
        let s = s0(&caps);
        assert_eq!(s.name(), name);
        assert_eq!(s.get::<i32>("width").unwrap(), w);
        assert_eq!(s.get::<i32>("height").unwrap(), h);
        assert_eq!(
            s.get::<gst::Fraction>("framerate").unwrap(),
            gst::Fraction::new(rate, 1)
        );
        if filter.is_some_and(|f| f.contains("profile")) {
            assert!(s.get::<&str>("profile").is_ok());
        }
        assert_eq!(proposal(&r.world), prop, "{filter:?}");
    }
}

#[test]
fn probe_commit_traffic() {
    for (bcd, len) in [(0x0110u16, 34), (0x0100, 26), (0x0150, 34)] {
        let cam = CameraSpec::with_formats(
            bcd,
            &[(GUID_H264, &[(1920, 1080, &[333_333, 666_666][..])][..])],
            false,
        );
        let r = Rig::new(vec![cam], Some("video/x-h264,framerate=15/1"));
        r.world.clear_calls();
        r.state(gst::State::Paused).unwrap();
        let t = Instant::now();
        while r.src_caps().is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let vs: Vec<String> = controls(&r.world, "idx=0x0001");
        let kinds: Vec<&str> = vs.iter().map(|c| c.split(' ').nth(1).unwrap()).collect();
        assert_eq!(kinds, ["GET_MAX", "SET_CUR", "GET_CUR"], "{vs:?}");
        assert!(vs
            .iter()
            .all(|c| c.contains("sel=0x01") && c.contains(&format!("len={len}"))));
        assert!(vs[1].contains("data=0100"), "bmHint 0x0001: {}", vs[1]);
        assert_eq!(proposal(&r.world), (1, 1, 666_666));
        assert!(r.world.committed(0).is_none());
        r.state(gst::State::Playing).unwrap();
        assert!(r.world.wait_stream(0, Duration::from_secs(3)).is_some());
        assert_eq!(controls(&r.world, "SET_CUR sel=0x02").len(), 1);
        assert!(controls(&r.world, "SET_CUR sel=0x02")[0].contains(&format!("len={len}")));
    }
}

#[test]
fn probe_failures() {
    // Case 1: GET_CUR answers another frame index.
    let mut cam = CameraSpec::h264();
    cam.probe.force_indices = Some((1, 2));
    let r = Rig::new(vec![cam], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    let e = r
        .wait_error(Duration::from_secs(3))
        .expect("base class error");
    assert!(e.src().is_some());
    let msgs = [vec![e], r.messages()].concat();
    assert!(resource_errors(&msgs).is_empty());
    assert_eq!(controls(&r.world, "SET_CUR sel=0x01").len(), 2);
    assert_eq!(controls(&r.world, "GET_CUR sel=0x01").len(), 2);
    drop(r);

    // Case 3: the probe SET_CUR stalls.
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.world.fail("control SET_CUR sel=0x01", &[ERR_PIPE]);
    r.state(gst::State::Playing).unwrap();
    let e = r
        .wait_error(Duration::from_secs(3))
        .expect("base class error");
    let msgs = [vec![e], r.messages()].concat();
    assert!(resource_errors(&msgs).is_empty());
    assert_eq!(controls(&r.world, "SET_CUR sel=0x01").len(), 1);
    drop(r);

    // Case 5: only MJPEG (order of the two errors in mjpeg_order).
    let mut fmt = b::format_mjpeg(1, 1);
    fmt.extend(b::frame(
        0x07,
        1,
        1280,
        720,
        8_000_000,
        0,
        b::Iv::Discrete(&[333_333]),
    ));
    let r = Rig::new(vec![CameraSpec::from_vs(0x0110, 1, &fmt, false)], None);
    r.state(gst::State::Playing).unwrap();
    assert!(r.wait_error(Duration::from_secs(3)).is_some());
    let caps = r
        .src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .unwrap();
    assert!(caps.is_empty());
}

#[test]
fn mjpeg_order() {
    let mut fmt = b::format_mjpeg(1, 1);
    fmt.extend(b::frame(
        0x07,
        1,
        1280,
        720,
        8_000_000,
        0,
        b::Iv::Discrete(&[333_333]),
    ));
    let r = Rig::new(vec![CameraSpec::from_vs(0x0110, 1, &fmt, false)], None);
    r.state(gst::State::Playing).unwrap();
    let first = r.wait_error(Duration::from_secs(3)).unwrap();
    let second = r.wait_error(Duration::from_secs(3)).unwrap();
    let k = |m: &gst::Message| match m.view() {
        gst::MessageView::Error(e) => e.error(),
        _ => unreachable!(),
    };
    assert_eq!(
        k(&first).kind::<gst::ResourceError>(),
        Some(gst::ResourceError::Settings),
        "the element's own error comes first"
    );
    assert!(k(&second).kind::<gst::ResourceError>().is_none());
}

// ---- Properties ----

#[test]
fn property_set() {
    let src = new_src();
    let own: Vec<glib::ParamSpec> = src
        .list_properties()
        .iter()
        .filter(|p| p.owner_type() == src.type_())
        .cloned()
        .collect();
    let names: Vec<&str> = own.iter().map(|p| p.name()).collect();
    assert_eq!(
        names,
        [
            "index",
            "pan",
            "tilt",
            "zoom",
            "control-socket",
            "control-socket-path",
            "reconnect",
            "max-payload",
            "transfer-buffers",
            "iso-batch-ms",
            "reset-settle-max-ms",
            "reset-rearm-frames",
            "auto-port-reset",
            "deep-port-recovery",
            "deliverable-caps"
        ]
    );
    let int = |n: &str| {
        own.iter()
            .find(|p| p.name() == n)
            .unwrap()
            .downcast_ref::<glib::ParamSpecInt>()
            .map(|p| (p.minimum(), p.maximum(), p.default_value()))
            .unwrap()
    };
    let uint = |n: &str| {
        own.iter()
            .find(|p| p.name() == n)
            .unwrap()
            .downcast_ref::<glib::ParamSpecUInt>()
            .map(|p| (p.minimum(), p.maximum(), p.default_value()))
            .unwrap()
    };
    assert_eq!(int("pan"), (-648000, 648000, 0));
    assert_eq!(int("tilt"), (-648000, 648000, 0));
    assert_eq!(int("zoom"), (0, 65535, 0));
    assert_eq!(uint("max-payload"), (0, 4194304, 0));
    assert_eq!(uint("transfer-buffers"), (0, 255, 0));
    assert_eq!(uint("iso-batch-ms"), (0, 16, 0));
    assert_eq!(src.property::<u32>("iso-batch-ms"), 0);
    assert_eq!(uint("reset-settle-max-ms"), (0, 120000, 8000));
    assert_eq!(uint("reset-rearm-frames"), (1, 100000, 30));
    assert_eq!(
        src.property::<Option<String>>("index").as_deref(),
        Some("0")
    );
    assert_eq!(src.property::<Option<String>>("control-socket-path"), None);
    assert!(!src.property::<bool>("control-socket"));
    assert!(!src.property::<bool>("reconnect"));
    assert!(src.property::<bool>("auto-port-reset"));
    assert!(!src.property::<bool>("deep-port-recovery"));
    let dc = own.iter().find(|p| p.name() == "deliverable-caps").unwrap();
    assert_eq!(dc.value_type(), gst::Caps::static_type());
    assert!(!dc.flags().contains(glib::ParamFlags::WRITABLE));
}

#[test]
fn index_values() {
    let src = new_src();
    src.set_property("index", None::<&str>);
    assert_eq!(src.property::<Option<String>>("index"), None);
    src.set_property("index", "serial:AB 12");
    assert_eq!(
        src.property::<Option<String>>("index").as_deref(),
        Some("serial:AB 12")
    );
}

#[test]
fn ptz_without_device() {
    let src = new_src();
    src.set_property("pan", 1000i32);
    src.set_property("tilt", -1000i32);
    src.set_property("zoom", 50i32);
    for p in ["pan", "tilt", "zoom"] {
        assert_eq!(src.property::<i32>(p), 0);
    }
    assert!(!src.emit_by_name::<bool>("set-ptz", &[&1000i32, &1000i32, &50i32]));
}

#[test]
fn socket_path() {
    let src = new_src();
    src.set_property("control-socket-path", "");
    assert_eq!(src.property::<Option<String>>("control-socket-path"), None);

    let world = World::new(vec![CameraSpec::h264(), {
        let mut c = CameraSpec::h264();
        c.address = 5;
        c.serial = Some(b"SN0002".to_vec());
        c
    }]);
    let a = Rig::with_world(world.clone(), None);
    let bb = Rig::with_world(world.clone(), None);
    let xdg = a.tmp.clone();
    let mut hb = hooks(&world, &bb.tmp);
    hb.xdg = Some(Some(xdg.clone().into()));
    bb.src.set_hooks(hb);
    a.src.set_property("control-socket", true);
    bb.src.set_property("control-socket", true);
    bb.src.set_property("index", "1");
    a.state(gst::State::Paused).unwrap();
    bb.state(gst::State::Paused).unwrap();
    let pa = a
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    let pb = bb
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    let n = |p: &str| -> u64 {
        let f = Path::new(p).file_name().unwrap().to_str().unwrap();
        let pre = format!("libuvch264src-{}-", std::process::id());
        assert!(f.starts_with(&pre) && f.ends_with(".sock"), "{f}");
        f[pre.len()..f.len() - 5].parse().unwrap()
    };
    assert_eq!(Path::new(&pa).parent().unwrap(), xdg);
    assert_eq!(n(&pb), n(&pa) + 1);
    a.state(gst::State::Null).unwrap();
    assert_eq!(
        a.src
            .property::<Option<String>>("control-socket-path")
            .as_deref(),
        Some(pa.as_str())
    );
    assert!(!Path::new(&pa).exists(), "socket file removed");
    a.state(gst::State::Paused).unwrap();
    assert_eq!(
        a.src
            .property::<Option<String>>("control-socket-path")
            .as_deref(),
        Some(pa.as_str())
    );
    assert!(Path::new(&pa).exists());
}

#[test]
fn payload_and_transfers() {
    let src = new_src();
    src.set_property("max-payload", 100u32);
    assert_eq!(src.property::<u32>("max-payload"), 100);
    src.set_property("transfer-buffers", 255u32);
    assert_eq!(src.property::<u32>("transfer-buffers"), 255);

    let neg = |r: &Rig| {
        r.state(gst::State::Paused).unwrap();
        let t = Instant::now();
        while r.src_caps().is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    // Device accepts any size.
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("max-payload", 100u32);
    neg(&r);
    assert_eq!(r.src.property::<u32>("max-payload"), 512);
    drop(r);
    // Device answers 3072 everywhere.
    let mut cam = CameraSpec::h264();
    cam.probe.accept_payload = false;
    let r = Rig::new(vec![cam], None);
    r.src.set_property("max-payload", 100u32);
    neg(&r);
    assert_eq!(r.src.property::<u32>("max-payload"), 3072);
    assert!(controls(&r.world, "SET_CUR sel=0x01").len() >= 3);
    drop(r);
    // max-payload 0: the device proposal, kept after stop.
    let r = Rig::new(vec![CameraSpec::h264()], None);
    neg(&r);
    assert_eq!(r.src.property::<u32>("max-payload"), 3072);
    r.state(gst::State::Null).unwrap();
    r.src.set_property("max-payload", 0u32);
    assert_eq!(r.src.property::<u32>("max-payload"), 3072);
    drop(r);
    // Transfer counts.
    for (set, read) in [(255u32, 100u32), (1, 2), (0, 0)] {
        let r = Rig::new(vec![CameraSpec::h264()], None);
        r.src.set_property("transfer-buffers", set);
        r.state(gst::State::Playing).unwrap();
        assert!(r.world.wait_stream(0, Duration::from_secs(3)).is_some());
        assert_eq!(r.src.property::<u32>("transfer-buffers"), read);
    }
}

#[test]
fn deliverable_caps() {
    let src = new_src();
    assert!(src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .is_none());
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.state(gst::State::Paused).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    r.state(gst::State::Null).unwrap();
    let c = r
        .src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .unwrap();
    assert_eq!(c.size(), 2, "kept after stop");
}

// ---- Signals ----

#[test]
fn signal_set() {
    let src = new_src();
    let own: Vec<glib::subclass::SignalId> =
        glib::subclass::SignalId::lookup("filter-deliverable-caps", src.type_())
            .into_iter()
            .collect();
    assert_eq!(own.len(), 1);
    let q = own[0].query();
    assert_eq!(
        q.param_types()
            .iter()
            .map(|t| t.type_())
            .collect::<Vec<_>>(),
        [
            gst::Caps::static_type(),
            u32::static_type(),
            u32::static_type()
        ]
    );
    assert_eq!(q.return_type().type_(), gst::Caps::static_type());
    assert!(q
        .flags()
        .contains(glib::SignalFlags::RUN_LAST | glib::SignalFlags::ACTION));
    let q = glib::subclass::SignalId::lookup("set-ptz", src.type_())
        .unwrap()
        .query();
    assert_eq!(
        q.param_types()
            .iter()
            .map(|t| t.type_())
            .collect::<Vec<_>>(),
        [i32::static_type(); 3]
    );
    assert_eq!(q.return_type().type_(), bool::static_type());
    assert!(q
        .flags()
        .contains(glib::SignalFlags::RUN_LAST | glib::SignalFlags::ACTION));
}

#[test]
fn filter_rows() {
    let src = new_src();
    let head = "video/x-h264, stream-format=(string)byte-stream, alignment=(string)au";
    let filt = |caps: &str, vid: u32, pid: u32| -> gst::Caps {
        let c: gst::Caps = caps.parse().unwrap();
        let before = c.to_string();
        let out = src
            .emit_by_name::<Option<gst::Caps>>("filter-deliverable-caps", &[&c, &vid, &pid])
            .unwrap();
        assert_eq!(c.to_string(), before, "input unchanged");
        out
    };
    let row = |fields: &str| format!("{head}, {fields}");
    let check = |fields: &str, want: Option<&str>| {
        let input = row(fields);
        let out = filt(&input, 0x2ca3, 0x0023);
        match want {
            None => assert!(out.is_empty(), "{fields}: {out}"),
            Some("unchanged") => assert!(
                out.is_strictly_equal(&input.parse::<gst::Caps>().unwrap()),
                "{fields}: {out}"
            ),
            Some(w) => assert!(
                out.is_strictly_equal(&row(w).parse::<gst::Caps>().unwrap()),
                "{fields}: {out}"
            ),
        }
    };
    check(
        "width=(int)3840, height=(int)2160, framerate=(fraction){60/1, 30/1, 25/1}",
        Some("width=(int)3840, height=(int)2160, framerate=(fraction){30/1, 25/1}"),
    );
    check(
        "width=(int)3840, height=(int)2160, framerate=(fraction){60/1}",
        None,
    );
    check(
        "width=(int)3840, height=(int)2160, framerate=(fraction){60/1, 30/1}",
        Some("width=(int)3840, height=(int)2160, framerate=(fraction){30/1}"),
    );
    check(
        "width=(int)1920, height=(int)1080, framerate=(fraction){240/1, 120/1, 60/1}",
        Some("width=(int)1920, height=(int)1080, framerate=(fraction){120/1, 60/1}"),
    );
    check(
        "width=(int)2560, height=(int)1440, framerate=(fraction)[1/1, 120/1]",
        Some("width=(int)2560, height=(int)1440, framerate=(fraction)[1/1, 67/1]"),
    );
    check(
        "width=(int)2560, height=(int)1440, framerate=(fraction)[68/1, 120/1]",
        None,
    );
    check(
        "width=(int)1920, height=(int)1080, framerate=(fraction)[1/1, 120/1]",
        Some("unchanged"),
    );
    check(
        "width=(int)4096, height=(int)2160, framerate=(fraction)30/1",
        None,
    );
    check(
        "width=(int)4096, height=(int)2160, framerate=(fraction)25/1",
        Some("unchanged"),
    );
    check(
        "width=(int)3840, height=(int)2160, framerate=(fraction)0/1",
        Some("unchanged"),
    );
    check(
        "height=(int)2160, framerate=(fraction){60/1}",
        Some("unchanged"),
    );
    check("width=(int)3840, height=(int)2160", Some("unchanged"));
    check(
        "width=(int)2560, height=(int)1440, framerate=(fraction)[67/1, 120/1]",
        Some("width=(int)2560, height=(int)1440, framerate=(fraction)67/1"),
    );
    // Other ids: unchanged; high bits ignored.
    let input = row("width=(int)3840, height=(int)2160, framerate=(fraction){60/1}");
    assert!(filt(&input, 0x2ca3, 0x0024).is_strictly_equal(&input.parse::<gst::Caps>().unwrap()));
    assert!(filt(&input, 0x12ca3, 0x30023).is_empty());
    assert!(filt("ANY", 0x2ca3, 0x0023).is_any());
    assert!(filt("EMPTY", 0x2ca3, 0x0023).is_empty());
}

#[test]
fn filter_at_negotiation() {
    let mk = |pid: u16| {
        let mut c = CameraSpec::with_formats(
            0x0110,
            &[
                (
                    GUID_H264,
                    &[
                        (3840, 2160, &[166_666, 333_333][..]),
                        (1920, 1080, &[83_333, 166_666][..]),
                    ][..],
                ),
                (GUID_H265, &[(3840, 2160, &[166_666][..])][..]),
            ],
            false,
        );
        c.vid = 0x2ca3;
        c.pid = pid;
        c
    };
    for (pid, n, rate) in [(0x0023u16, 2usize, 30), (0x0024, 3, 60)] {
        let r = Rig::new(vec![mk(pid)], None);
        r.state(gst::State::Paused).unwrap();
        let t = Instant::now();
        while r.src_caps().is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            r.src
                .property::<Option<gst::Caps>>("deliverable-caps")
                .unwrap()
                .size(),
            n
        );
        let caps = r.src_caps().unwrap();
        let s = s0(&caps);
        assert_eq!(s.name(), "video/x-h264");
        assert_eq!(s.get::<i32>("width").unwrap(), 3840);
        assert_eq!(
            s.get::<gst::Fraction>("framerate").unwrap(),
            gst::Fraction::new(rate, 1)
        );
    }
}

fn ptz_cam() -> CameraSpec {
    let mut c = CameraSpec::h264().with_ptz();
    c.ptz.pan_tilt = Some(([-36000, -18000], [36000, 18000], [1, 1], [0, 0]));
    c.ptz.zoom = Some((100, 400, 1, 100));
    c
}

#[test]
fn set_ptz() {
    let r = Rig::new(vec![ptz_cam()], None);
    r.state(gst::State::Paused).unwrap();
    r.world.clear_calls();
    assert!(r
        .src
        .emit_by_name::<bool>("set-ptz", &[&1000i32, &-2000i32, &200i32]));
    let sets = controls(&r.world, "SET_CUR sel=0x0d");
    assert_eq!(sets.len(), 2);
    assert_eq!(controls(&r.world, "SET_CUR sel=0x0b").len(), 1);
    assert_eq!(
        (
            r.src.property::<i32>("pan"),
            r.src.property::<i32>("tilt"),
            r.src.property::<i32>("zoom")
        ),
        (1000, -2000, 200)
    );
    r.src
        .emit_by_name::<bool>("set-ptz", &[&100000i32, &0i32, &1000i32]);
    assert_eq!(
        (r.src.property::<i32>("pan"), r.src.property::<i32>("zoom")),
        (36000, 400)
    );
    // Case 5: stalled zoom write.
    r.world.fail("control SET_CUR sel=0x0b", &[ERR_PIPE]);
    r.messages();
    assert!(!r
        .src
        .emit_by_name::<bool>("set-ptz", &[&0i32, &0i32, &150i32]));
    assert_eq!(r.src.property::<i32>("zoom"), 400);
    assert_eq!(resource_errors(&r.messages()), [gst::ResourceError::Failed]);
    drop(r);
    // Case 4: no axis.
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.state(gst::State::Paused).unwrap();
    r.world.clear_calls();
    assert!(!r
        .src
        .emit_by_name::<bool>("set-ptz", &[&1i32, &1i32, &150i32]));
    assert!(controls(&r.world, "SET_CUR").is_empty());
}

// ---- Messages and start failures ----

#[test]
fn selector_parsing() {
    let bad: [Option<&str>; 12] = [
        None,
        Some("-1"),
        Some("1 "),
        Some("1.0"),
        Some("2147483648"),
        Some("Serial:AB12"),
        Some("BUS:3:7"),
        Some("2ca3:"),
        Some("bus:3"),
        Some("bus:3:7:1"),
        Some("1:2:3"),
        Some("serial:"),
    ];
    let good = [
        "0",
        " 0",
        "+0",
        "2ca3:0023",
        "0x2CA3:0x23",
        "bus:3:7",
        "serial:AB 12",
    ];
    let run = |sel: Option<&str>| -> Vec<glib::Error> {
        let r = Rig::new(vec![], None);
        r.src.set_property("index", sel);
        assert!(r.pipe.set_state(gst::State::Paused).is_err(), "{sel:?}");
        errors(&r.messages())
    };
    for sel in bad {
        let e = run(sel);
        assert_eq!(
            e[0].kind::<gst::ResourceError>(),
            Some(gst::ResourceError::Settings),
            "{sel:?}"
        );
        assert_eq!(
            e[1].kind::<gst::CoreError>(),
            Some(gst::CoreError::StateChange),
            "{sel:?}"
        );
    }
    for sel in good {
        let e = run(Some(sel));
        assert_eq!(
            e[0].kind::<gst::ResourceError>(),
            Some(gst::ResourceError::NotFound),
            "{sel:?}"
        );
        assert_eq!(
            e[1].kind::<gst::CoreError>(),
            Some(gst::CoreError::StateChange),
            "{sel:?}"
        );
    }
}

#[test]
fn open_refused() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.world.fail("open", &[ERR_ACCESS]);
    assert!(r.pipe.set_state(gst::State::Paused).is_err());
    let e = errors(&r.messages());
    assert_eq!(
        e[0].kind::<gst::ResourceError>(),
        Some(gst::ResourceError::OpenReadWrite)
    );
    assert!(e[1].kind::<gst::CoreError>().is_some());
}

#[test]
fn no_usb_library() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.world.fail("new_context", &[ERR_OTHER]);
    assert!(r.pipe.set_state(gst::State::Paused).is_err());
    let e = errors(&r.messages());
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(
        e[0].kind::<gst::CoreError>(),
        Some(gst::CoreError::StateChange)
    );
}

#[test]
fn logged_conditions() {
    // Unusable socket path, clamped payload and transfers, no clock in the
    // first session; nothing but buffers may come of it.
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("control-socket", true);
    r.src
        .set_property("control-socket-path", "/nonexistent-dir/x.sock");
    r.src.set_property("max-payload", 100u32);
    r.src.set_property("transfer-buffers", 255u32);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 3, Duration::from_millis(10)));
    r.pull().unwrap();
    for m in r.messages() {
        assert!(
            !matches!(
                m.view(),
                gst::MessageView::Error(_)
                    | gst::MessageView::Warning(_)
                    | gst::MessageView::Info(_)
                    | gst::MessageView::Element(_)
            ),
            "{m:?}"
        );
    }
}

// ---- Camera controls ----

#[test]
fn ptz_probe_at_start() {
    let mut cam = ptz_cam();
    cam.ptz.pan_tilt = Some(([-36000, -18000], [36000, 18000], [1, 1], [100, -200]));
    cam.ptz.zoom = Some((100, 400, 1, 150));
    let r = Rig::new(vec![cam], None);
    r.state(gst::State::Paused).unwrap();
    let ct: Vec<String> = controls(&r.world, "idx=0x0100");
    let seq: Vec<String> = ct
        .iter()
        .map(|c| c.split(' ').take(4).collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        &seq[..8],
        [
            "control GET_MIN sel=0x0d idx=0x0100",
            "control GET_MAX sel=0x0d idx=0x0100",
            "control GET_RES sel=0x0d idx=0x0100",
            "control GET_CUR sel=0x0d idx=0x0100",
            "control GET_MIN sel=0x0b idx=0x0100",
            "control GET_MAX sel=0x0b idx=0x0100",
            "control GET_RES sel=0x0b idx=0x0100",
            "control GET_CUR sel=0x0b idx=0x0100",
        ]
    );
    assert!(ct[..4].iter().all(|c| c.ends_with("len=8")));
    assert!(ct[4..8].iter().all(|c| c.ends_with("len=2")));
    assert_eq!(
        (
            r.src.property::<i32>("pan"),
            r.src.property::<i32>("tilt"),
            r.src.property::<i32>("zoom")
        ),
        (100, -200, 150)
    );
}

#[test]
fn ptz_writes() {
    let r = Rig::new(vec![ptz_cam()], None);
    r.state(gst::State::Paused).unwrap();
    r.world.clear_calls();
    r.src.set_property("pan", 50000i32);
    let s = controls(&r.world, "SET_CUR sel=0x0d");
    assert_eq!(s.len(), 1);
    // pan 36000 = a0 8c 00 00, tilt 0.
    assert!(s[0].ends_with("data=a08c000000000000"), "{}", s[0]);
    assert_eq!(r.src.property::<i32>("pan"), 36000);
    r.messages();
    r.world.fail("control SET_CUR sel=0x0d", &[ERR_PIPE]);
    r.src.set_property("pan", 10i32);
    assert_eq!(r.src.property::<i32>("pan"), 36000);
    assert_eq!(resource_errors(&r.messages()), [gst::ResourceError::Failed]);
}

#[test]
fn ptz_without_camera_terminal() {
    let mut cam = CameraSpec::h264();
    // Turn the input terminal into a non-camera type (0x0200 = generic input).
    let it = b::input_terminal(1, 0x0201);
    let pos = cam
        .config
        .windows(it.len())
        .position(|w| w == it.as_slice())
        .unwrap();
    cam.config[pos + 4] = 0x00;
    cam.config[pos + 5] = 0x04;
    let r = Rig::new(vec![cam], None);
    r.state(gst::State::Paused).unwrap();
    assert!(controls(&r.world, "idx=0x0100").is_empty());
    r.src.set_property("pan", 10i32);
    assert_eq!(r.src.property::<i32>("pan"), 0);
    assert!(!r
        .src
        .emit_by_name::<bool>("set-ptz", &[&1i32, &1i32, &150i32]));
}

// ---- Control socket ----

fn sock_cmd(path: &str, cmd: &[u8]) -> String {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(path).unwrap();
    s.write_all(cmd).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn socket_commands() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let r = Rig::new(vec![ptz_cam()], None);
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    let p = r
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    let md = std::fs::metadata(&p).unwrap();
    assert!(md.file_type().is_socket());
    assert_eq!(md.permissions().mode() & 0o777, 0o600);
    for (sent, reply) in [
        (&b"GET_POSITION"[..], "OK pan=0 tilt=0 zoom=100"),
        (
            b"GET_CAPABILITIES",
            "CAPABILITIES: pan=[-36000,36000] tilt=[-18000,18000] zoom=[100,400]",
        ),
        (b"PAN_TILT 1000 -2000", "OK pan=1000 tilt=-2000"),
        (b"PAN_TILT 99999 0", "OK pan=36000 tilt=0"),
        (b"PAN_TILT 5 -5\n", "OK pan=5 tilt=-5"),
        (b"PAN_TILT1000 2000", "ERROR: Unknown command"),
        (b"PAN_TILT 1000 2000 xyz", "ERROR: Unknown command"),
        (b"ZOOM 250", "OK zoom=250"),
        (b"ZOOM 9999\r\n", "OK zoom=400"),
        (b"ZOOM 300\nGET_POSITION", "ERROR: Unknown command"),
        (b"GET_POSITION\n", "OK pan=5 tilt=-5 zoom=400"),
        (b" GET_POSITION", "ERROR: Unknown command"),
        (b"GET_POSITION ", "ERROR: Unknown command"),
        (b"pan_tilt 1 2", "ERROR: Unknown command"),
        (b"PAN_TILT 1", "ERROR: Unknown command"),
        (b"\n", "ERROR: Unknown command"),
        (&[b'A'; 254], "ERROR: Unknown command"),
        (&[b'A'; 255], "ERROR: command too long"),
        (b"", ""),
    ] {
        assert_eq!(
            sock_cmd(&p, sent),
            reply,
            "{:?}",
            String::from_utf8_lossy(sent)
        );
    }
    assert_eq!(r.src.property::<i32>("zoom"), 400);
    r.state(gst::State::Null).unwrap();
    assert!(!Path::new(&p).exists());
}

#[test]
fn socket_bad_paths() {
    let long = |n: usize, r: &Rig| {
        let base = r.tmp.to_str().unwrap().to_string() + "/";
        base.clone() + &"s".repeat(n - base.len())
    };
    for (n, works) in [(107usize, true), (108, false)] {
        let r = Rig::new(vec![CameraSpec::h264()], None);
        r.src.set_property("control-socket", true);
        let p = long(n, &r);
        r.src.set_property("control-socket-path", &p);
        r.state(gst::State::Paused).unwrap();
        assert_eq!(Path::new(&p).exists(), works, "{n}");
        assert!(errors(&r.messages()).is_empty());
    }
    // XDG_RUNTIME_DIR unset: no socket, start succeeds.
    let world = World::new(vec![CameraSpec::h264()]);
    let r = Rig::with_world(world.clone(), None);
    let mut h = hooks(&world, &r.tmp);
    h.xdg = Some(None);
    r.src.set_hooks(h);
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    assert_eq!(
        r.src.property::<Option<String>>("control-socket-path"),
        None
    );
}

#[test]
fn socket_stop_with_idle_client() {
    let r = Rig::new(vec![ptz_cam()], None);
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    let p = r
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    let _idle = std::os::unix::net::UnixStream::connect(&p).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    r.state(gst::State::Null).unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "bounded stop, took {:?}",
        t.elapsed()
    );
    assert!(!Path::new(&p).exists());
}

// ---- Lifecycle ----

#[test]
fn start_and_first_buffer() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.state(gst::State::Paused).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.world.open_handles(0), 1);
    assert!(r.src_caps().is_some());
    assert!(r.world.committed(0).is_none(), "no commit before PLAYING");
    assert_eq!(r.world.stream_count(0), 0);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 2, Duration::from_millis(10)));
    let s = r.pull().unwrap();
    assert_eq!(s.buffer().unwrap().offset(), 0);
    assert_eq!(
        s.buffer().unwrap().map_readable().unwrap().as_slice(),
        idr_frame().as_slice(),
        "camera bytes pass unchanged"
    );
    r.state(gst::State::Null).unwrap();
    assert_eq!(r.world.open_handles(0), 0);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 2, Duration::from_millis(10)));
    let s = r.pull().unwrap();
    assert_eq!(
        s.buffer().unwrap().offset(),
        0,
        "the offset starts again in a new session"
    );
}

#[test]
fn device_lookup() {
    let mut other = CameraSpec::h264();
    other.config = b::config(&b::interface(0, 0, 0, 3, 1), 1);
    other.address = 2;
    let mut c2 = CameraSpec::h264();
    c2.vid = 0x2ca3;
    c2.pid = 0x0023;
    c2.address = 9;
    c2.serial = Some(b"CAM-TWO".to_vec());
    let open_with = |sel: &str| -> Result<Vec<usize>, Option<gst::ResourceError>> {
        let world = World::new(vec![other.clone(), CameraSpec::h264(), c2.clone()]);
        let r = Rig::with_world(world.clone(), None);
        r.src.set_property("index", sel);
        match r.pipe.set_state(gst::State::Paused) {
            Ok(_) => Ok((0..3).map(|i| world.open_handles(i)).collect()),
            Err(_) => Err(resource_errors(&r.messages()).first().copied()),
        }
    };
    assert_eq!(open_with("0"), Ok(vec![0, 1, 0]));
    assert_eq!(open_with("1"), Ok(vec![0, 0, 1]));
    assert_eq!(open_with("2"), Err(Some(gst::ResourceError::NotFound)));
    assert_eq!(open_with("2ca3:0023"), Ok(vec![0, 0, 1]));
    assert_eq!(open_with("bus:1:9"), Ok(vec![0, 0, 1]));
    assert_eq!(open_with("serial:CAM-TWO"), Ok(vec![0, 0, 1]));
    assert_eq!(
        open_with("serial:NOPE"),
        Err(Some(gst::ResourceError::NotFound))
    );
}

#[test]
fn stall_without_recovery() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("auto-port-reset", false);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 1, Duration::from_millis(10)));
    r.pull().unwrap();
    let t = Instant::now();
    let e = r.wait_error(Duration::from_secs(5)).expect("READ error");
    let el = t.elapsed();
    assert!(el >= UNIT * 4 && el < UNIT * 15, "{el:?}");
    match e.view() {
        gst::MessageView::Error(e) => assert_eq!(
            e.error().kind::<gst::ResourceError>(),
            Some(gst::ResourceError::Read)
        ),
        _ => unreachable!(),
    }
    let e2 = r
        .wait_error(Duration::from_secs(2))
        .expect("base class streaming error");
    match e2.view() {
        gst::MessageView::Error(e) => assert!(e.error().kind::<gst::ResourceError>().is_none()),
        _ => unreachable!(),
    }
    assert!(controls(&r.world, "reset_device").is_empty());
}

#[test]
fn flushing_ends_waits() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_hooks({
        let mut h = hooks(&r.world, &r.tmp);
        h.wait_unit = Duration::from_secs(5);
        h
    });
    r.src.set_property("reconnect", true);
    r.state(gst::State::Playing).unwrap();
    assert!(r.world.wait_stream(0, Duration::from_secs(3)).is_some());
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    r.state(gst::State::Null).unwrap();
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(errors(&r.messages()).is_empty());
}

// ---- Timestamps ----

#[test]
fn timestamps() {
    let r = Rig::new(vec![CameraSpec::h264()], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 5, Duration::from_millis(33)));
    let mut last = None;
    for k in 0..6u64 {
        let s = r.pull().unwrap();
        let buf = s.buffer().unwrap();
        let pts = buf.pts().unwrap();
        assert_eq!(buf.dts(), Some(pts));
        assert_eq!(
            buf.duration(),
            Some(gst::ClockTime::from_nseconds(33_333_333))
        );
        assert_eq!(buf.offset(), k, "offsets count up by one");
        assert_eq!(buf.offset_end(), k + 1);
        let allowed = if k == 0 {
            gst::BufferFlags::DISCONT
        } else {
            gst::BufferFlags::empty()
        };
        assert!((buf.flags() - allowed).is_empty(), "{:?}", buf.flags());
        let rt = r.pipe.current_running_time().unwrap();
        assert!(pts <= rt, "arrival before receipt");
        if let Some(l) = last {
            assert!(pts > l);
        }
        last = Some(pts);
    }
}

// ---- H.265 ----

/// A camera with open GOPs: its random access points are CRA pictures (21),
/// with RASL (8, 9) and RADL (6, 7) pictures behind them.
#[test]
fn h265_open_gop() {
    let unit = |t: u8| vec![0, 0, 0, 1, t << 1, 1, 0x80, t];
    let first = [32, 33, 34, 21].map(unit).concat();
    let r = Rig::new(vec![CameraSpec::h265()], None);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    let sent = [&unit(1), &first, &unit(8), &unit(6), &unit(0)].map(Vec::clone);
    std::thread::spawn(move || {
        for frame in sent.into_iter().chain([21, 9, 1].map(unit)) {
            w.push_frame(0, &frame);
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let want = [
        (first.clone(), true),
        (unit(6), false),
        (unit(0), false),
        (unit(21), true),
        (unit(9), false),
        (unit(1), false),
    ];
    for (k, (data, key_frame)) in want.into_iter().enumerate() {
        let s = r.pull().unwrap_or_else(|| panic!("buffer {k}"));
        let buf = s.buffer().unwrap();
        assert_eq!(buf.map_readable().unwrap().as_slice(), data);
        assert!(buf.pts().is_some() && buf.duration().is_some());
        assert_eq!(buf.offset(), k as u64);
        let delta = buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
        assert_eq!(delta, !key_frame, "buffer {k}");
    }
}

// ---- Parameter-set cache ----

#[test]
fn cache_file_written() {
    let r = Rig::new(vec![CameraSpec::h264()], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 1, Duration::from_millis(10)));
    r.pull().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let dir = r.tmp.join("cache");
    let files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = String::from_utf8(gstlibuvch264src::cache::file_name(
        b"0",
        gstlibuvch264src::bitstream::Codec::H264,
        1920,
        1080,
    ))
    .unwrap();
    assert_eq!(files[0], name);
}

// ---- Recovery ----

#[test]
fn reconnect() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("reconnect", true);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    feed(&w, 0, Duration::ZERO);
    r.pull().unwrap();
    let opens_before = controls(&r.world, "open 0").len();
    r.world.unplug(0);
    std::thread::sleep(UNIT * 7);
    r.world.replug(0);
    let w = r.world.clone();
    std::thread::spawn(move || {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(10) {
            if let Some(s) = w.wait_stream(0, Duration::from_millis(100)) {
                s.push_frame(&idr_frame());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    let s = r.pull().expect("buffers after reconnect");
    assert!(
        s.buffer().unwrap().offset() >= 1,
        "offsets continue over a reconnect"
    );
    assert!(controls(&r.world, "open 0").len() > opens_before);
    assert!(resource_errors(&r.messages()).is_empty());
}

#[test]
fn port_reset() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("reset-settle-max-ms", 3000u32);
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
    // Stall: the device stays but sends nothing. After the reset frames flow.
    let w = r.world.clone();
    std::thread::spawn(move || {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(8) {
            if w.calls().iter().any(|c| c == "reset_device") {
                if let Some(s) = w.wait_stream(0, Duration::from_millis(100)) {
                    s.push_frame(&idr_frame());
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let s = r.pull().expect("buffers after port reset");
    assert!(s.buffer().is_some());
    assert_eq!(controls(&r.world, "reset_device").len(), 1);
    assert!(resource_errors(&r.messages()).is_empty());
}

#[test]
fn recovery_ends_on_flushing() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("reset-settle-max-ms", 60000u32);
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
    // Wait until the settle loop runs, then stop.
    let t = Instant::now();
    while !r.world.calls().iter().any(|c| c == "reset_device")
        && t.elapsed() < Duration::from_secs(5)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(r.world.calls().iter().any(|c| c == "reset_device"));
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    r.state(gst::State::Null).unwrap();
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(errors(&r.messages()).is_empty());
}

// ---- Caps, property writes, start failures and leftover sockets ----

/// SPS body for 1280x720 (baseline, level 3.1, POC type 2).
fn idr_720p() -> Vec<u8> {
    [
        nal(7, &[0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe4]),
        nal(8, &[0xce, 0x3c, 0x80]),
        nal(5, &[0x88, 0x11, 0x22]),
    ]
    .concat()
}

#[test]
fn stable_caps() {
    let r = Rig::new(
        vec![CameraSpec::h264()],
        Some("video/x-h264,width=1920,framerate=30/1"),
    );
    let n_caps = Arc::new(AtomicUsize::new(0));
    let c = n_caps.clone();
    r.src.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            if let Some(gst::PadProbeData::Event(ev)) = &info.data {
                if ev.type_() == gst::EventType::Caps {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        },
    );
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || {
        feed(&w, 30, Duration::from_millis(16));
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(16));
            w.push_frame(0, &idr_720p());
        }
    });
    for k in 0..41u64 {
        let s = r.pull().unwrap_or_else(|| panic!("buffer {k}"));
        let buf = s.buffer().unwrap();
        assert_eq!(buf.offset(), k, "no drop, no duplicate");
        assert_eq!(
            buf.duration(),
            Some(gst::ClockTime::from_nseconds(33_333_333))
        );
    }
    assert!(r
        .sink
        .try_pull_sample(gst::ClockTime::from_mseconds(200))
        .is_none());
    assert_eq!(n_caps.load(Ordering::SeqCst), 1);
    assert_eq!(
        controls(&r.world, "SET_CUR sel=0x01").len(),
        1,
        "no new negotiation"
    );
    assert_eq!(
        s0(&r.src_caps().unwrap()).get::<i32>("width").unwrap(),
        1920
    );
}

#[test]
fn renegotiation_recorded() {
    // The outcome is not defined: record it; the element must not crash and
    // must not put caps for an uncommitted mode on the pad.
    let r = Rig::new(vec![choice_cam()], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 0, Duration::ZERO));
    r.pull().unwrap();
    r._filter.set_property(
        "caps",
        "video/x-h264,width=1280".parse::<gst::Caps>().unwrap(),
    );
    let w = r.world.clone();
    let feeder = std::thread::spawn(move || {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(20));
            if !w.push_frame(0, &p_frame()) {
                break;
            }
        }
    });
    let _ = r.sink.try_pull_sample(gst::ClockTime::from_mseconds(500));
    feeder.join().unwrap();
    let caps = r.src_caps();
    let commits = controls(&r.world, "SET_CUR sel=0x02");
    eprintln!(
        "renegotiation outcome: caps={caps:?} probes={} commits={} errors={:?}",
        controls(&r.world, "SET_CUR sel=0x01").len(),
        commits.len(),
        errors(&r.messages())
    );
    if let Some(c) = caps {
        let w = s0(&c).get::<i32>("width").unwrap();
        if w == 1280 {
            let last = commits.last().expect("a commit for the new mode");
            assert!(last.contains("data=0000"), "{last}");
        }
    }
}

#[test]
fn property_writes_in_every_state() {
    let r = Rig::new(vec![ptz_cam()], None);
    let sock = r.tmp.join("prop2.sock");
    let write_all = |r: &Rig| {
        r.src.set_property("index", "0");
        r.src.set_property("pan", 100i32);
        r.src.set_property("tilt", -100i32);
        r.src.set_property("zoom", 200i32);
        r.src
            .set_property("control-socket-path", sock.to_str().unwrap());
        r.src.set_property("reconnect", true);
        r.src.set_property("max-payload", 0u32);
        r.src.set_property("transfer-buffers", 0u32);
        r.src.set_property("iso-batch-ms", 6u32);
        r.src.set_property("reset-settle-max-ms", 500u32);
        r.src.set_property("reset-rearm-frames", 5u32);
        r.src.set_property("auto-port-reset", false);
        r.src.set_property("deep-port-recovery", false);
        assert_eq!(
            r.src.property::<Option<String>>("index").as_deref(),
            Some("0")
        );
        assert_eq!(
            r.src
                .property::<Option<String>>("control-socket-path")
                .as_deref(),
            sock.to_str()
        );
        assert!(r.src.property::<bool>("reconnect"));
        assert_eq!(r.src.property::<u32>("iso-batch-ms"), 6);
        assert_eq!(r.src.property::<u32>("reset-settle-max-ms"), 500);
        assert_eq!(r.src.property::<u32>("reset-rearm-frames"), 5);
    };
    let quiet = |msgs: &[gst::Message]| {
        msgs.iter().all(|m| {
            !matches!(
                m.view(),
                gst::MessageView::Error(_)
                    | gst::MessageView::Warning(_)
                    | gst::MessageView::Info(_)
                    | gst::MessageView::Element(_)
            )
        })
    };
    write_all(&r);
    r.state(gst::State::Ready).unwrap();
    write_all(&r);
    r.state(gst::State::Paused).unwrap();
    let _ = r.messages();
    write_all(&r);
    r.src.set_property("control-socket", true);
    assert!(r.src.property::<bool>("control-socket"));
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 0, Duration::ZERO));
    r.pull().unwrap();
    write_all(&r);
    assert!(quiet(&r.messages()));
    assert!(
        !sock.exists(),
        "no socket in the session where it was switched on"
    );
    r.state(gst::State::Null).unwrap();
    r.state(gst::State::Paused).unwrap();
    assert!(sock.exists(), "the next start creates it");
    assert!(sock_cmd(sock.to_str().unwrap(), b"GET_POSITION").starts_with("OK "));
}

/// H.264 camera with isochronous alternate settings of the given wMaxPacketSize.
fn iso_cam(alts: &[u16]) -> CameraSpec {
    let mut fmt = b::format_guid(0x10, 1, 1, &GUID_H264, 16);
    fmt.extend(b::frame(
        0x11,
        1,
        1920,
        1080,
        8_000_000,
        0,
        b::Iv::Discrete(&[333_333]),
    ));
    let mut body = Vec::new();
    body.extend(b::interface(0, 0, 1, 14, 1));
    body.extend(b::vc_header(0x0110, 48_000_000, &[1]));
    body.extend(b::input_terminal(1, 0x0201));
    body.extend(b::output_terminal(2, 1));
    body.extend(b::endpoint(0x83, 3, 16));
    body.extend(b::interface(1, 0, 0, 14, 2));
    body.extend(b::vs_input_header(1, 0x81));
    body.extend_from_slice(&fmt);
    for (k, mps) in alts.iter().enumerate() {
        body.extend(b::interface(1, k as u8 + 1, 1, 14, 2));
        body.extend(b::endpoint(0x81, 5, *mps));
    }
    let mut cam = CameraSpec::from_vs(0x0110, 1, &fmt, true);
    cam.config = b::config(&body, 2);
    cam
}

fn commit_payload(c: &str) -> u32 {
    let hex = c.split("data=").nth(1).unwrap();
    let d: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    u32::from_le_bytes([d[22], d[23], d[24], d[25]])
}

#[test]
fn stream_start_failure() {
    // Case 1: the payload exceeds every alternate setting.
    let mut cam = iso_cam(&[1024, 0x1400]);
    cam.probe.payload = 10_000;
    cam.probe.accept_payload = false;
    let r = Rig::new(vec![cam], None);
    r.state(gst::State::Playing).unwrap();
    let first = r.wait_error(Duration::from_secs(3)).expect("element error");
    let second = r
        .wait_error(Duration::from_secs(3))
        .expect("streaming error");
    let dom = |m: &gst::Message| match m.view() {
        gst::MessageView::Error(e) => e.error(),
        _ => unreachable!(),
    };
    assert!(
        dom(&first).kind::<gst::ResourceError>().is_some(),
        "{:?}",
        dom(&first)
    );
    assert!(
        dom(&second).kind::<gst::StreamError>().is_some(),
        "{:?}",
        dom(&second)
    );
    assert_eq!(controls(&r.world, "SET_CUR sel=0x02").len(), 1);
    assert!(
        controls(&r.world, "set_alt")
            .iter()
            .all(|c| c.ends_with(" 0")),
        "{:?}",
        controls(&r.world, "set_alt")
    );
    drop(r);

    // Case 2: 1024 accepted in negotiation, GET_MAX proposes 512.
    let mut cam = iso_cam(&[512]);
    cam.probe.payload = 512;
    cam.probe.accept_payload = true;
    let r = Rig::new(vec![cam], None);
    r.src.set_property("max-payload", 1024u32);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || feed(&w, 2, Duration::from_millis(20)));
    assert!(r.pull().is_some(), "buffers flow");
    let commits = controls(&r.world, "SET_CUR sel=0x02");
    assert_eq!(
        commits
            .iter()
            .map(|c| commit_payload(c))
            .collect::<Vec<_>>(),
        [1024, 512]
    );
    let calls = r.world.calls();
    let pos = |pat: &str, from: usize| {
        calls[from..]
            .iter()
            .position(|c| c.contains(pat))
            .map(|p| p + from)
    };
    let c1 = pos("SET_CUR sel=0x02", 0).unwrap();
    let probe = pos("SET_CUR sel=0x01", c1).expect("probe exchange between the commits");
    assert!(pos("SET_CUR sel=0x02", probe).is_some());
    assert!(errors(&r.messages()).is_empty());
}

#[test]
fn no_other_controls() {
    let r = Rig::new(vec![ptz_cam()], None);
    r.src.set_property("reconnect", true);
    r.src.set_property("control-socket", true);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    feed(&w, 0, Duration::ZERO);
    r.pull().unwrap();
    r.src.set_property("pan", 1000i32);
    r.src.set_property("zoom", 300i32);
    let p = r
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    sock_cmd(&p, b"PAN_TILT 10 20");
    sock_cmd(&p, b"ZOOM 200");
    sock_cmd(&p, b"GET_POSITION");
    r.world.unplug(0);
    std::thread::sleep(UNIT * 7);
    r.world.replug(0);
    let w = r.world.clone();
    let stop = Arc::new(AtomicUsize::new(0));
    let st = stop.clone();
    let feeder = std::thread::spawn(move || {
        while st.load(Ordering::SeqCst) == 0 {
            if let Some(s) = w.wait_stream(0, Duration::from_millis(100)) {
                s.push_frame(&idr_frame());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    r.pull().expect("buffers after reconnect");
    vc_only_camera_terminal(&r.world);
    r.world.clear_calls();
    let fku = gst::event::CustomUpstream::new(
        gst::Structure::builder("GstForceKeyUnit")
            .field("all-headers", true)
            .field("count", 0u32)
            .build(),
    );
    let _ = r.src.static_pad("src").unwrap().send_event(fku);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        controls(&r.world, "control").is_empty(),
        "force-key-unit: {:?}",
        controls(&r.world, "control")
    );
    stop.store(1, Ordering::SeqCst);
    feeder.join().unwrap();
    r.state(gst::State::Null).unwrap();
    vc_only_camera_terminal(&r.world);
}

/// Every VideoControl request goes to the camera terminal, selectors 0x0D/0x0B.
fn vc_only_camera_terminal(world: &World) {
    for c in controls(world, "control ") {
        let idx = c.split("idx=0x").nth(1).unwrap();
        let idx = u16::from_str_radix(&idx[..4], 16).unwrap();
        if idx & 0xff == 0 {
            assert_eq!(idx, 0x0100, "{c}");
            assert!(c.contains("sel=0x0d") || c.contains("sel=0x0b"), "{c}");
        }
    }
}

#[test]
fn socket_leftover_file() {
    use std::os::unix::fs::FileTypeExt;
    // A socket left by a killed process is replaced by a working one.
    let r = Rig::new(vec![ptz_cam()], None);
    let path = r.tmp.join("left.sock");
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    assert!(std::fs::metadata(&path).unwrap().file_type().is_socket());
    r.src
        .set_property("control-socket-path", path.to_str().unwrap());
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    assert!(sock_cmd(path.to_str().unwrap(), b"GET_POSITION").starts_with("OK "));
    drop(r);

    // A regular file: only sockets are removed and set-up fails.
    let r = Rig::new(vec![ptz_cam()], None);
    let path = r.tmp.join("regular");
    std::fs::write(&path, b"keep me").unwrap();
    r.src
        .set_property("control-socket-path", path.to_str().unwrap());
    r.src.set_property("control-socket", true);
    let res = r.state(gst::State::Paused);
    eprintln!(
        "regular file at the socket path: state change {res:?}, messages {:?}",
        errors(&r.messages())
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"keep me",
        "the regular file stays"
    );
    assert!(std::fs::metadata(&path).unwrap().file_type().is_file());
}

// ---- Restart, pause, missing clock and parameter sets ----

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn buf_bytes(s: &gst::Sample) -> Vec<u8> {
    s.buffer().unwrap().map_readable().unwrap().to_vec()
}

fn cache_dir_files(tmp: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(tmp.join("cache"))
        .map(|d| d.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default()
}

fn cache_path(tmp: &Path, w: i32, h: i32) -> PathBuf {
    let name = String::from_utf8(gstlibuvch264src::cache::file_name(
        b"0",
        gstlibuvch264src::bitstream::Codec::H264,
        w,
        h,
    ))
    .unwrap();
    tmp.join("cache").join(name)
}

#[test]
fn start_after_failed_start() {
    let world = World::new(vec![CameraSpec::h264()]);
    world.unplug(0);
    let r = Rig::with_world(world, None);
    r.src.set_property("reset-settle-max-ms", 4000u32);
    assert!(
        r.state(gst::State::Paused).is_err(),
        "NOT_FOUND start fails"
    );
    let t = Instant::now();
    let second = r.pipe.set_state(gst::State::Paused);
    let el = t.elapsed();
    assert!(second.is_err());
    let w = r.world.clone();
    let plug = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        w.replug(0);
    });
    let t = Instant::now();
    let third = r.pipe.set_state(gst::State::Paused);
    let el3 = t.elapsed();
    plug.join().unwrap();
    // Record the outcome (no resources are held after a
    // failed start here, so both starts behave as a first start).
    eprintln!("second start {second:?} after {el:?}; third start (camera attached at 300 ms) {third:?} after {el3:?}");
    assert!(
        el < Duration::from_secs(2),
        "first-start behaviour: no 4 s search"
    );
    let _ = r.pipe.set_state(gst::State::Null);
    assert!(
        r.state(gst::State::Paused).is_ok(),
        "start with the camera present succeeds"
    );
}

#[test]
fn pause_and_resume() {
    let r = Rig::new(vec![CameraSpec::h264()], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 2, Duration::from_millis(10));
    for k in 0..3u64 {
        assert_eq!(r.pull().unwrap().buffer().unwrap().offset(), k);
    }
    let before = r.world.calls().len();
    r.state(gst::State::Paused).unwrap();
    let new_sps = [0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe4];
    r.world.push_frame(0, &idr_720p());
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(20));
        r.world.push_frame(0, &p_frame());
    }
    std::thread::sleep(Duration::from_millis(300));
    let during: Vec<String> = r.world.calls()[before..].to_vec();
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    std::thread::spawn(move || {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(30));
            w.push_frame(0, &p_frame());
        }
    });
    let s = r.pull().expect("buffers after the resume");
    let off = s.buffer().unwrap().offset();
    eprintln!("first offset after resume {off}");
    assert_eq!(
        off, 7,
        "AUs 3..6 were processed during the pause and skipped"
    );
    let calls = r.world.calls()[before..].to_vec();
    assert!(
        calls.iter().all(|c| !c.contains("sel=0x02")
            && !c.starts_with("set_alt")
            && !c.starts_with("release")),
        "{calls:?} / {during:?}"
    );
    let files = cache_dir_files(&r.tmp);
    assert_eq!(files.len(), 1);
    assert!(
        find(&std::fs::read(&files[0]).unwrap(), &new_sps).is_some(),
        "parameter sets from the pause are in the file"
    );
}

#[test]
fn request_after_failed_recovery() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("reconnect", true);
    r.src.set_property("auto-port-reset", false);
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
    r.world.unplug(0);
    let e = r
        .wait_error(Duration::from_secs(10))
        .expect("an error message");
    match e.view() {
        gst::MessageView::Error(e) => assert!(
            e.error().kind::<gst::ResourceError>().is_some(),
            "{:?}",
            e.error()
        ),
        _ => unreachable!(),
    }
    std::thread::sleep(Duration::from_millis(200));
    let _ = r.messages();
    r.world.clear_calls();
    // The base class marked the pad EOS with the first ERROR, and with that
    // EOS it asks for no further buffer after PAUSED/PLAYING. A flush clears
    // the EOS; the PAUSED/PLAYING after it restarts the streaming task, whose
    // buffer request then reaches the element.
    r.state(gst::State::Paused).unwrap();
    let pad = r.src.static_pad("src").unwrap();
    assert!(pad.send_event(gst::event::FlushStart::new()));
    assert!(pad.send_event(gst::event::FlushStop::new(true)));
    r.state(gst::State::Playing).unwrap();
    std::thread::sleep(UNIT * 10);
    let msgs = r.messages();
    eprintln!(
        "after PAUSED/PLAYING {} errors {:?}; calls {:?}",
        errors(&msgs).len(),
        errors(&msgs),
        r.world.calls()
    );
    assert!(
        r.world
            .calls()
            .iter()
            .all(|c| c == "devices" || c == "new_context"),
        "no USB traffic: {:?}",
        r.world.calls()
    );
    for e in errors(&msgs) {
        assert!(
            e.kind::<gst::ResourceError>().is_some() || e.kind::<gst::StreamError>().is_some(),
            "{e:?}"
        );
    }
    assert!(
        msgs.iter().any(is_read_error),
        "the buffer request after PAUSED/PLAYING posts the READ error again: {:?}",
        errors(&msgs)
    );
}

#[test]
fn no_clock() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.pipe.use_clock(None::<&gst::Clock>);
    r.src.set_property("reconnect", false);
    r.src.set_property("auto-port-reset", false);
    r.state(gst::State::Playing).unwrap();
    let w = r.world.clone();
    let stop = Arc::new(AtomicUsize::new(0));
    let st = stop.clone();
    let feeder = std::thread::spawn(move || {
        if let Some(s) = w.wait_stream(0, Duration::from_secs(3)) {
            while st.load(Ordering::SeqCst) == 0 {
                s.push_frame(&idr_frame());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    let t = Instant::now();
    let e = r
        .wait_error(Duration::from_secs(5))
        .expect("an error message");
    let el = t.elapsed();
    stop.store(1, Ordering::SeqCst);
    feeder.join().unwrap();
    assert!(el >= UNIT * 4, "{el:?}");
    match e.view() {
        gst::MessageView::Error(e) => assert_eq!(
            e.error().kind::<gst::ResourceError>(),
            Some(gst::ResourceError::Read)
        ),
        _ => unreachable!(),
    }
    assert!(
        r.sink
            .try_pull_sample(gst::ClockTime::from_mseconds(50))
            .is_none(),
        "no buffer"
    );
    assert!(cache_dir_files(&r.tmp).is_empty(), "no parameter-set file");
}

fn buffer_size_cam(bpp: u8, w: u16, h: u16) -> CameraSpec {
    let mut fmt = b::format_guid(0x10, 1, 1, &GUID_H264, bpp);
    fmt.extend(b::frame(
        0x11,
        1,
        w,
        h,
        8_000_000,
        0,
        b::Iv::Discrete(&[333_333]),
    ));
    let mut cam = CameraSpec::from_vs(0x0110, 1, &fmt, false);
    cam.probe.frame_size = 0;
    cam
}

fn commit_frame_size(c: &str) -> u32 {
    let hex = c.split("data=").nth(1).unwrap();
    let d: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    u32::from_le_bytes([d[18], d[19], d[20], d[21]])
}

#[test]
fn frame_size_zero() {
    for (bpp, want) in [(12u8, 1_382_400u32), (0, 1_843_200)] {
        let r = Rig::new(vec![buffer_size_cam(bpp, 1280, 720)], None);
        r.state(gst::State::Playing).unwrap();
        let w = r.world.clone();
        std::thread::spawn(move || feed(&w, 2, Duration::from_millis(10)));
        assert!(r.pull().is_some(), "bpp {bpp}: buffers arrive");
        let commits = controls(&r.world, "SET_CUR sel=0x02");
        assert_eq!(commits.len(), 1);
        assert_eq!(commit_frame_size(&commits[0]), want, "bpp {bpp}");
    }
    // Third run: 1x1 at 1 bit per pixel derives 0.
    let r = Rig::new(
        vec![buffer_size_cam(1, 1, 1)],
        Some("video/x-h264,width=1,height=1"),
    );
    r.src.set_property("auto-port-reset", false);
    let res = r.state(gst::State::Playing);
    let w = r.world.clone();
    std::thread::spawn(move || {
        if let Some(s) = w.wait_stream(0, Duration::from_secs(2)) {
            for _ in 0..5 {
                s.push_frame(&idr_frame());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    let e = r.wait_error(Duration::from_secs(5));
    let commits = controls(&r.world, "SET_CUR sel=0x02");
    eprintln!(
        "descriptor buffer size 0: state {res:?}, commits {:?}, error {:?}",
        commits
            .iter()
            .map(|c| commit_frame_size(c))
            .collect::<Vec<_>>(),
        e.as_ref().map(|m| m.type_())
    );
    assert!(e.is_some(), "stall or failed start");
    if let Some(c) = commits.first() {
        assert_eq!(commit_frame_size(c), 0);
    }
    assert!(r
        .sink
        .try_pull_sample(gst::ClockTime::from_mseconds(50))
        .is_none());
}

fn idr_only() -> Vec<u8> {
    nal(5, &[0x88, 0x11, 0x22])
}

#[test]
fn cache_file_read_at_negotiation() {
    let sps_x = nal(7, &[0x64, 0x00, 0x28, 0xac, 0x01]);
    let pps_x = nal(8, &[0xee, 0x01]);
    let run = |file: Option<Vec<u8>>,
               unreadable: bool|
     -> (Vec<u8>, Option<Vec<u8>>, Vec<gst::Message>) {
        let r = Rig::new(vec![CameraSpec::h264()], Some("video/x-h264,width=1920"));
        let p = cache_path(&r.tmp, 1920, 1080);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        if let Some(f) = &file {
            std::fs::write(&p, f).unwrap();
            if unreadable {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
        }
        r.state(gst::State::Playing).unwrap();
        assert!(r.world.push_frame(0, &idr_only()));
        let s = r.pull().expect("first buffer");
        let out = buf_bytes(&s);
        let after = if unreadable {
            None
        } else {
            std::fs::read(&p).ok()
        };
        (out, after, r.messages())
    };
    // Plain file.
    let file = [sps_x.clone(), pps_x.clone()].concat();
    let (out, after, _) = run(Some(file.clone()), false);
    assert_eq!(out, [sps_x, pps_x, idr_only()].concat());
    assert_eq!(
        after.as_deref(),
        Some(&file[..]),
        "not rewritten by the read"
    );
    // Unreadable file: no effect and nothing posted.
    if !nix_root() {
        let (out, _, msgs) = run(Some(file), true);
        assert_eq!(out, idr_only());
        assert!(errors(&msgs).is_empty());
    }
}

fn nix_root() -> bool {
    std::fs::metadata("/proc/self")
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid() == 0
        })
        .unwrap_or(false)
}

#[test]
fn parameter_sets_in_memory() {
    // Part 1: same element, file deleted between sessions.
    let r = Rig::new(vec![CameraSpec::h264()], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    r.state(gst::State::Null).unwrap();
    for f in cache_dir_files(&r.tmp) {
        std::fs::remove_file(f).unwrap();
    }
    r.state(gst::State::Playing).unwrap();
    assert!(r.world.push_frame(0, &idr_only()));
    let out = buf_bytes(&r.pull().expect("session 2 buffer"));
    let idr = idr_frame();
    let ps = &idr[..idr.len() - idr_only().len()];
    assert_eq!(out, [ps, &idr_only()[..]].concat(), "SPS1, PPS1, IDR");
    drop(r);
    // Part 2: new element, no file: the IDR alone (there are no built-in sets).
    let r = Rig::new(vec![CameraSpec::h264()], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    assert!(r.world.push_frame(0, &idr_only()));
    assert_eq!(buf_bytes(&r.pull().unwrap()), idr_only());
}

// ---- Transfers, payloads and unanswered requests ----

/// H.264 1920x1080 camera with the given VideoControl extras and streaming
/// alternate settings (wMaxPacketSize, SuperSpeed wBytesPerInterval); no
/// alternates means one bulk setting.
fn custom_cam(bcd: u16, extra_vc: &[u8], alts: &[(u16, Option<u16>)]) -> CameraSpec {
    let mut fmt = b::format_guid(0x10, 1, 1, &GUID_H264, 16);
    fmt.extend(b::frame(
        0x11,
        1,
        1920,
        1080,
        8_000_000,
        0,
        b::Iv::Discrete(&[333_333]),
    ));
    let mut body = Vec::new();
    body.extend(b::interface(0, 0, 1, 14, 1));
    body.extend(b::vc_header(bcd, 48_000_000, &[1]));
    body.extend(b::input_terminal(1, 0x0201));
    body.extend_from_slice(extra_vc);
    body.extend(b::output_terminal(2, 1));
    body.extend(b::endpoint(0x83, 3, 16));
    body.extend(b::interface(
        1,
        0,
        if alts.is_empty() { 1 } else { 0 },
        14,
        2,
    ));
    body.extend(b::vs_input_header(1, 0x81));
    body.extend_from_slice(&fmt);
    if alts.is_empty() {
        body.extend(b::endpoint(0x81, 2, 512));
    }
    for (k, (mps, ss)) in alts.iter().enumerate() {
        body.extend(b::interface(1, k as u8 + 1, 1, 14, 2));
        body.extend(b::endpoint(0x81, 5, *mps));
        if let Some(bpi) = ss {
            body.extend(b::ss_companion(*bpi));
        }
    }
    let mut cam = CameraSpec::from_vs(bcd, 1, &fmt, !alts.is_empty());
    cam.config = b::config(&body, 2);
    cam
}

fn stream_spec(cam: CameraSpec) -> (TransferSpec, Vec<String>) {
    stream_spec_with_batch(cam, 0, 0)
}

fn stream_spec_with_batch(cam: CameraSpec, ms: u32, count: u32) -> (TransferSpec, Vec<String>) {
    let r = Rig::new(vec![cam], None);
    r.src.set_property("iso-batch-ms", ms);
    r.src.set_property("transfer-buffers", count);
    r.state(gst::State::Playing).unwrap();
    let s = r
        .world
        .wait_stream(0, Duration::from_secs(3))
        .expect("stream");
    assert_eq!(r.src.property::<u32>("iso-batch-ms"), ms);
    (s.spec.clone(), controls(&r.world, "set_alt"))
}

#[test]
fn transfer_type_and_sizes() {
    // The isochronous cases check only the transfer specification handed to
    // the transport; the packets on a real controller need hardware.
    let hs = [(128u16, None), (512, None), (1024, None), (0x1400, None)];
    for (frame, packets) in [(20_000u32, 20u32), (100_000, 32)] {
        let mut cam = custom_cam(0x0110, &[], &hs);
        cam.probe.payload = 1000;
        cam.probe.accept_payload = false;
        cam.probe.frame_size = frame;
        let (spec, alts) = stream_spec(cam);
        assert_eq!(
            spec.kind,
            TransferKind::Iso {
                packets,
                packet_size: 1024
            },
            "frame {frame}"
        );
        assert_eq!(
            alts.last().map(String::as_str),
            Some("set_alt 1 3"),
            "{alts:?}"
        );
    }
    // Bulk: one alternate setting, reads of dwMaxPayloadTransferSize.
    let mut cam = custom_cam(0x0110, &[], &[]);
    cam.probe.payload = 1000;
    cam.probe.accept_payload = false;
    let (spec, alts) = stream_spec(cam);
    assert_eq!(spec.kind, TransferKind::Bulk { length: 1000 });
    assert!(alts.is_empty(), "{alts:?}");
    // SuperSpeed companions.
    let ss = [
        (1024u16, Some(1024u16)),
        (1024, Some(8192)),
        (1024, Some(24576)),
    ];
    let mut cam = custom_cam(0x0110, &[], &ss);
    cam.probe.payload = 4096;
    cam.probe.accept_payload = false;
    cam.probe.frame_size = 20_000;
    let (spec, alts) = stream_spec(cam);
    assert_eq!(
        spec.kind,
        TransferKind::Iso {
            packets: 3,
            packet_size: 8192
        }
    );
    assert_eq!(alts.last().map(String::as_str), Some("set_alt 1 2"));
}

#[cfg(target_os = "linux")]
fn high_speed_camera(interval: u32) -> CameraSpec {
    let mut cam =
        CameraSpec::with_formats(0x0110, &[(GUID_H264, &[(1920, 1080, &[interval])])], true);
    cam.high_speed = true;
    cam
}

#[cfg(target_os = "linux")]
#[test]
fn automatic_iso_transfer_sizes() {
    for (iv, expected) in [
        (600_000, 96), // Both 12 ms and 10 ms divide the frame interval.
        (400_001, 96), // Neither does.
        (400_000, 80), // Only 10 ms divides 40 ms.
        (360_000, 96),
        (333_333, 88),
        (166_666, 40),
        (83_333, 32),
    ] {
        let (spec, _) = stream_spec(high_speed_camera(iv));
        assert_eq!(
            spec.kind,
            TransferKind::Iso {
                packets: expected,
                packet_size: 3072,
            },
            "frame interval {iv}"
        );
        assert_eq!(spec.count, 3200 / expected);
    }

    let mut small = high_speed_camera(400_000);
    small.probe.frame_size = 3072 * 11;
    let mut slower = high_speed_camera(400_000);
    // The last descriptor is the selected endpoint. Change its bInterval.
    *slower.config.last_mut().unwrap() = 2;
    for (cam, packets) in [(small, 11), (slower, 32)] {
        let (spec, _) = stream_spec(cam);
        assert_eq!(spec.count, 100);
        assert_eq!(
            spec.kind,
            TransferKind::Iso {
                packets,
                packet_size: 3072,
            }
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn iso_batch_duration_and_limits() {
    // Frame interval, target ms, requested count, packets, actual count.
    for (iv, ms, count, packets, actual) in [
        (400_000, 12, 0, 96, 33),
        (400_000, 0, 12, 32, 12),
        (400_000, 10, 12, 80, 12),
        (333_333, 1, 0, 8, 100),
        (333_333, 3, 0, 24, 100),
        (333_333, 4, 0, 32, 100),
        (333_333, 8, 0, 64, 50),
        (333_333, 16, 0, 128, 25),
        (166_666, 16, 0, 64, 50),
        (83_333, 16, 0, 32, 100),
        (41_667, 16, 0, 16, 100),
        (10_000, 16, 0, 4, 100),
        (333_333, 16, 1, 128, 2),
        (333_333, 16, 8, 128, 8),
        (333_333, 16, 26, 120, 26),
        (333_333, 16, 50, 64, 50),
        (333_333, 16, 255, 32, 100),
        (333_333, 1, 8, 8, 8),
    ] {
        let (spec, _) = stream_spec_with_batch(high_speed_camera(iv), ms, count);
        assert_eq!(
            spec.kind,
            TransferKind::Iso {
                packets,
                packet_size: 3072
            },
            "interval {iv}, target {ms} ms, count {count}"
        );
        assert_eq!(spec.count, actual);
        assert!(packets * actual <= 3200);
        assert!(packets * 2500 <= iv);
    }
    for (frame, packets) in [(3072 * 5, 5), (3072 * 55 + 1, 56)] {
        let mut cam = high_speed_camera(333_333);
        cam.probe.frame_size = frame;
        let (spec, _) = stream_spec_with_batch(cam, 16, 0);
        assert_eq!(
            spec.kind,
            TransferKind::Iso {
                packets,
                packet_size: 3072
            }
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn iso_batch_ignores_other_endpoints() {
    let mut full = high_speed_camera(333_333);
    full.high_speed = false;
    let mut slow = high_speed_camera(333_333);
    *slow.config.last_mut().unwrap() = 2;
    let mut bulk = CameraSpec::h264();
    bulk.high_speed = true;
    for cam in [full, slow, bulk] {
        assert_eq!(stream_spec_with_batch(cam.clone(), 1, 0), stream_spec(cam));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn iso_batch_applies_to_superspeed_companion() {
    let mut companion = custom_cam(0x0110, &[], &[(1024, Some(4096))]);
    companion.high_speed = true;
    let (auto_spec, _) = stream_spec(companion.clone());
    assert_eq!(auto_spec.count, 36);
    assert_eq!(
        auto_spec.kind,
        TransferKind::Iso {
            packets: 88,
            packet_size: 4096,
        }
    );
    let (explicit_spec, _) = stream_spec_with_batch(companion, 8, 0);
    assert_eq!(explicit_spec.count, 50);
    assert_eq!(
        explicit_spec.kind,
        TransferKind::Iso {
            packets: 64,
            packet_size: 4096,
        }
    );
}

#[cfg(target_os = "linux")]
#[test]
fn explicit_and_fallback_iso_transfer_sizes() {
    for (count, ms, rejected) in [
        (0u32, 0u32, Some(88)),
        (8, 0, None),
        (100, 0, None),
        (8, 16, Some(128)),
        (0, 1, Some(8)),
    ] {
        let r = Rig::new(vec![high_speed_camera(333_333)], None);
        r.src.set_property("transfer-buffers", count);
        r.src.set_property("iso-batch-ms", ms);
        if rejected.is_some() {
            r.world.fail("submit", &[ERR_INVALID_PARAM]);
        }
        r.state(gst::State::Playing).unwrap();
        let stream = r.world.wait_stream(0, Duration::from_secs(3)).unwrap();
        assert_eq!(r.src.property::<u32>("iso-batch-ms"), ms);
        assert_eq!(stream.spec.count, if count == 0 { 100 } else { count });
        assert_eq!(
            stream.spec.kind,
            TransferKind::Iso {
                packets: 32,
                packet_size: 3072,
            }
        );
        let submits = controls(&r.world, "kind: Iso");
        if let Some(first) = rejected {
            assert_eq!(submits.len(), 2);
            assert!(submits[0].contains(&format!("packets: {first},")));
        } else {
            assert_eq!(submits.len(), 1);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn iso_batch_retries_only_a_different_size_once() {
    for (ms, frame, attempts) in [(1u32, 19, 2), (4, 32, 1), (16, 5, 1), (16, 19, 2)] {
        let mut cam = high_speed_camera(333_333);
        cam.probe.frame_size = 3072 * frame;
        let r = Rig::new(vec![cam], None);
        r.src.set_property("iso-batch-ms", ms);
        r.world.fail("submit", &[ERR_INVALID_PARAM; 2]);
        r.state(gst::State::Playing).unwrap();
        r.wait_error(Duration::from_secs(3))
            .expect("failed to start");
        let submits = controls(&r.world, "kind: Iso");
        assert_eq!(submits.len(), attempts);
        assert!(submits
            .last()
            .unwrap()
            .contains(&format!("packets: {frame},")));
        assert_eq!(r.world.stream_count(0), 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn iso_batch_applies_on_reconnect() {
    let r = Rig::new(vec![high_speed_camera(333_333)], None);
    r.src.set_property("reconnect", true);
    r.src.set_property("transfer-buffers", 8u32);
    r.src.set_property("iso-batch-ms", 1u32);
    r.state(gst::State::Playing).unwrap();
    let stream = || r.world.wait_stream(0, Duration::from_secs(3)).unwrap();
    let first = stream();
    assert!(matches!(
        first.spec.kind,
        TransferKind::Iso { packets: 8, .. }
    ));
    r.src.set_property("iso-batch-ms", 16u32);
    assert_eq!(r.src.property::<u32>("iso-batch-ms"), 16);
    assert!(Arc::ptr_eq(&first, &stream()));
    first.push_frame(&idr_frame());
    r.pull().unwrap();
    r.world.unplug(0);
    r.world.replug(0);
    let next = stream();
    assert!(matches!(
        next.spec.kind,
        TransferKind::Iso { packets: 128, .. }
    ));
    assert_eq!(next.spec.count, 8);
    assert_eq!(r.src.property::<u32>("iso-batch-ms"), 16);
    next.push_frame(&idr_frame());
    r.pull().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn automatic_transfer_count_after_restart() {
    let r = Rig::new(vec![high_speed_camera(333_333)], None);
    let start = || {
        r.state(gst::State::Playing).unwrap();
        r.world.wait_stream(0, Duration::from_secs(3)).unwrap()
    };
    r.src.set_property("transfer-buffers", 8u32);
    assert_eq!(start().spec.count, 8);
    r.src.set_property("transfer-buffers", 0u32);
    assert_eq!(r.src.property::<u32>("transfer-buffers"), 8);
    r.state(gst::State::Null).unwrap();
    assert_eq!(r.src.property::<u32>("transfer-buffers"), 8);
    assert_eq!(start().spec.count, 36);
    assert_eq!(r.src.property::<u32>("transfer-buffers"), 0);
}

fn idr_v(x: u8) -> Vec<u8> {
    [
        nal(7, &[0x42, 0x00, 0x1f, 0xaa]),
        nal(8, &[0xce, 0x3c, 0x80]),
        nal(5, &[0x88, x]),
    ]
    .concat()
}

fn pay(hdr: &[u8], data: &[u8]) -> Vec<u8> {
    [hdr, data].concat()
}

fn payload_rig(frame_size: Option<u32>) -> (Rig, Arc<gstlibuvch264src::mock::MockStream>) {
    let mut cam = CameraSpec::h264();
    if let Some(f) = frame_size {
        cam.probe.frame_size = f;
    }
    let r = Rig::new(vec![cam], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    let s = r
        .world
        .wait_stream(0, Duration::from_secs(3))
        .expect("stream");
    (r, s)
}

fn none_within(r: &Rig, ms: u64) -> bool {
    r.sink
        .try_pull_sample(gst::ClockTime::from_mseconds(ms))
        .is_none()
}

#[test]
fn payload_handling() {
    // 1: a payload with the error bit inside a frame: no buffer from that
    // frame; the next good frame is output. the error payload
    // marks the frame bad, its frame identifier is neither compared nor
    // remembered, and the frame completes (and is dropped) at its EOF.
    let (r, s) = payload_rig(None);
    let f = idr_v(1);
    let (a, b) = f.split_at(10);
    s.push_payloads(&[
        pay(&[2, 0x00], a),
        pay(&[2, 0x40 | 0x01], &[0xee; 4]),
        pay(&[2, 0x02], b),
    ]);
    s.push_payloads(&[pay(&[2, 0x01 | 0x02], &idr_v(2))]);
    assert_eq!(buf_bytes(&r.pull().unwrap()), idr_v(2));
    assert!(none_within(&r, 200));
    drop((r, s));

    // 1b: the same with the output gate already open and a complete IDR
    // access unit in the frame, and an error payload whose frame identifier
    // differs. Handling the identifier before the error bit would release
    // that frame; the error bit marks it bad, and the frame ends at its own EOF.
    let (r, s) = payload_rig(None);
    s.push_payloads(&[pay(&[2, 0x02], &idr_v(0))]);
    assert_eq!(buf_bytes(&r.pull().unwrap()), idr_v(0));
    s.push_payloads(&[
        pay(&[2, 0x01], &idr_v(1)),
        pay(&[2, 0x40], &[0xee; 4]),
        pay(&[2, 0x01 | 0x02], &nal(1, &[0x9a, 0x01])),
    ]);
    s.push_payloads(&[pay(&[2, 0x02], &idr_v(2))]);
    assert_eq!(
        buf_bytes(&r.pull().unwrap()),
        idr_v(2),
        "the frame with the error payload is dropped"
    );
    assert!(none_within(&r, 200));
    drop((r, s));

    // 2: frame ended by an FID change without EOF.
    let (r, s) = payload_rig(None);
    s.push_payloads(&[pay(&[2, 0x00], &idr_v(1))]);
    assert!(
        none_within(&r, 200),
        "not output before the next frame begins"
    );
    s.push_payloads(&[pay(&[2, 0x01 | 0x02], &idr_v(2))]);
    assert_eq!(buf_bytes(&r.pull().unwrap()), idr_v(1));
    assert_eq!(buf_bytes(&r.pull().unwrap()), idr_v(2));
    drop((r, s));

    // 3: a header-only payload with EOF does not complete the frame.
    let (r, s) = payload_rig(None);
    s.push_payloads(&[pay(&[2, 0x00], &idr_v(1)), vec![2, 0x02]]);
    assert!(none_within(&r, 200), "header-only EOF completes nothing");
    s.push_payloads(&[pay(&[2, 0x01 | 0x02], &idr_v(2))]);
    assert_eq!(buf_bytes(&r.pull().unwrap()), idr_v(1));
    drop((r, s));

    // 4: frame data beyond dwMaxVideoFrameSize is cut there.
    let (r, s) = payload_rig(Some(60));
    let long = [
        nal(7, &[0x42, 0x00, 0x1f, 0xaa]),
        nal(8, &[0xce, 0x3c, 0x80]),
        nal(5, &[0x88; 100]),
    ]
    .concat();
    s.push_payloads(&[pay(&[2, 0x00], &long[..50]), pay(&[2, 0x02], &long[50..])]);
    assert_eq!(buf_bytes(&r.pull().unwrap()), long[..60].to_vec());
    drop((r, s));

    // 5: header length 1: data appended, FID and EOF ignored.
    let (r, s) = payload_rig(None);
    let f = idr_v(9);
    let (a, rest) = f.split_at(10);
    s.push_payloads(&[
        pay(&[2, 0x00], a),
        pay(&[1], &[0x03, 0x77]),
        pay(&[2, 0x02], rest),
    ]);
    assert_eq!(
        buf_bytes(&r.pull().unwrap()),
        [a, &[0x03, 0x77][..], rest].concat()
    );
}

#[test]
fn stop_cancels_transfers() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.state(gst::State::Playing).unwrap();
    let s = r.world.wait_stream(0, Duration::from_secs(3)).unwrap();
    let stop = Arc::new(AtomicUsize::new(0));
    let st = stop.clone();
    let feeder = std::thread::spawn(move || {
        while st.load(Ordering::SeqCst) == 0 {
            s.push_frame(&idr_frame());
        }
    });
    r.pull().unwrap();
    let t = Instant::now();
    r.state(gst::State::Null).unwrap();
    let el = t.elapsed();
    stop.store(1, Ordering::SeqCst);
    feeder.join().unwrap();
    assert!(el < Duration::from_secs(1), "{el:?}");
    assert_eq!(r.world.open_handles(0), 0);
    assert!(
        r.world.wait_stream(0, Duration::from_millis(50)).is_none(),
        "no transfer left pending"
    );
}

#[test]
fn cameras_refused_at_open() {
    for (bcd, eu) in [(0x0200u16, false), (0x0150, true)] {
        let extra = if eu { b::vc_subtype(0x07) } else { Vec::new() };
        let r = Rig::new(vec![custom_cam(bcd, &extra, &[])], None);
        assert!(r.state(gst::State::Paused).is_err(), "bcd {bcd:#x}");
        assert!(
            resource_errors(&r.messages()).contains(&gst::ResourceError::OpenReadWrite),
            "bcd {bcd:#x}"
        );
        let claims = controls(&r.world, "claim").len();
        let releases = controls(&r.world, "release").len();
        assert_eq!(
            claims,
            releases,
            "camera left unclaimed: {:?}",
            r.world.calls()
        );
    }
    let r = Rig::new(vec![custom_cam(0x010A, &[], &[])], None);
    assert!(r.state(gst::State::Paused).is_ok());
}

#[test]
fn control_without_answer() {
    // A bounded request that expires, modelled as LIBUSB_ERROR_TIMEOUT. The
    // unbounded case is hung_request_blocks.
    let r = Rig::new(vec![ptz_cam()], None);
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    let _ = r.messages();
    r.world.fail(
        "control SET_CUR sel=0x0b",
        &[ERR_TIMEOUT, ERR_TIMEOUT, ERR_TIMEOUT],
    );
    r.src.set_property("zoom", 300i32);
    assert_eq!(r.src.property::<i32>("zoom"), 100, "the value stays");
    assert!(
        !resource_errors(&r.messages()).is_empty(),
        "an ERROR is posted"
    );
    assert!(!r
        .src
        .emit_by_name::<bool>("set-ptz", &[&0i32, &0i32, &250i32]));
    let p = r
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    let reply = sock_cmd(&p, b"ZOOM 250");
    assert!(reply.starts_with("ERROR"), "{reply}");
}

// ---- Further negotiation, control and recovery cases ----

fn wait_for<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let t = Instant::now();
    while !f() {
        if t.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

fn resets(world: &World) -> usize {
    world
        .calls()
        .iter()
        .filter(|c| *c == "reset_device")
        .count()
}

fn is_read_error(m: &gst::Message) -> bool {
    match m.view() {
        gst::MessageView::Error(e) => {
            e.error().kind::<gst::ResourceError>() == Some(gst::ResourceError::Read)
        }
        _ => false,
    }
}

/// Once the `nth` port reset has been issued and a stream newer than the
/// `streams_before` ones is live, push an IDR and `frames - 1` P frames.
fn send_after_reset(
    world: &Arc<World>,
    nth: usize,
    streams_before: usize,
    frames: usize,
) -> std::thread::JoinHandle<bool> {
    let w = world.clone();
    std::thread::spawn(move || {
        if !wait_for(Duration::from_secs(10), || {
            resets(&w) >= nth && w.stream_count(0) > streams_before
        }) {
            return false;
        }
        let Some(s) = w.wait_stream(0, Duration::from_secs(2)) else {
            return false;
        };
        s.push_frame(&idr_frame());
        for _ in 1..frames {
            std::thread::sleep(Duration::from_millis(5));
            s.push_frame(&p_frame());
        }
        true
    })
}

#[test]
fn payload_one_above() {
    let mut cam = CameraSpec::h264();
    cam.probe.bump_payload = 1;
    let r = Rig::new(vec![cam], Some("video/x-h264,width=1920"));
    r.state(gst::State::Playing).unwrap();
    assert!(
        r.world.wait_stream(0, Duration::from_secs(3)).is_some(),
        "negotiation succeeds and the stream starts"
    );
    assert_eq!(controls(&r.world, "SET_CUR sel=0x01").len(), 2);
    assert_eq!(controls(&r.world, "GET_CUR sel=0x01").len(), 2);
    feed(&r.world, 0, Duration::ZERO);
    assert!(r.pull().is_some());
    assert!(errors(&r.messages()).is_empty());
}

#[test]
fn guid_tail_differs() {
    let mut guid = GUID_H264;
    assert_eq!(&guid[..4], b"H264");
    guid[8] ^= 0x01;
    guid[15] ^= 0xff;
    let cam = CameraSpec::with_formats(
        0x0110,
        &[(guid, &[(1920, 1080, &[333_333][..])][..])],
        false,
    );
    let r = Rig::new(vec![cam], None);
    r.state(gst::State::Playing).unwrap();
    let e = r
        .wait_error(Duration::from_secs(3))
        .expect("negotiation fails");
    let msgs = [vec![e], r.messages()].concat();
    assert!(
        resource_errors(&msgs).is_empty(),
        "no ERROR of the element's own: {:?}",
        errors(&msgs)
    );
    let caps = r
        .src
        .property::<Option<gst::Caps>>("deliverable-caps")
        .unwrap();
    assert!(!caps.is_empty(), "the modes appear in deliverable-caps");
    assert_eq!(s0(&caps).name(), "video/x-h264");
    assert_eq!(s0(&caps).get::<i32>("width").unwrap(), 1920);
    assert!(
        controls(&r.world, "sel=0x01 idx=0x0001").is_empty(),
        "no probe request"
    );
}

#[test]
fn ptz_requests_serialised() {
    let r = Rig::new(vec![ptz_cam()], None);
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    let p = r
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    r.world
        .hold_controls("SET_CUR sel=0x0b", Some(Duration::from_millis(500)));
    let src = r.src.clone();
    let writer = std::thread::spawn(move || src.set_property("zoom", 200i32));
    assert!(wait_for(Duration::from_secs(2), || r
        .world
        .inflight_controls()
        == 1));
    let reply = sock_cmd(&p, b"PAN_TILT 1 1");
    writer.join().unwrap();
    r.world.release_controls();
    assert_eq!(reply, "OK pan=1 tilt=1");
    assert_eq!(r.src.property::<i32>("zoom"), 200);
    assert_eq!(r.world.max_inflight_controls(), 1);
    let order = r.world.control_order();
    let pos = |s: &str| {
        order
            .iter()
            .rposition(|e| e == s)
            .unwrap_or_else(|| panic!("{s}: {order:?}"))
    };
    let (b0b, e0b, b0d) = (
        pos("begin SET_CUR sel=0x0b"),
        pos("end SET_CUR sel=0x0b"),
        pos("begin SET_CUR sel=0x0d"),
    );
    assert!(b0b < e0b && e0b < b0d, "{order:?}");
}

#[test]
fn socket_writes_during_probe_and_commit() {
    let r = Rig::new(vec![ptz_cam()], Some("video/x-h264,width=1920"));
    r.src.set_property("control-socket", true);
    r.state(gst::State::Paused).unwrap();
    let p = r
        .src
        .property::<Option<String>>("control-socket-path")
        .unwrap();
    // Slow the probe and commit down so that socket writes meet them.
    r.world
        .hold_controls("SET_CUR sel=0x0", Some(Duration::from_millis(20)));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hammer = {
        let (p, stop) = (p.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::SeqCst) {
                let v = if n % 2 == 0 {
                    "PAN_TILT 100 100"
                } else {
                    "ZOOM 150"
                };
                assert!(sock_cmd(&p, v.as_bytes()).starts_with("OK"));
                n += 1;
            }
            n
        })
    };
    std::thread::sleep(Duration::from_millis(100));
    r.state(gst::State::Playing).unwrap();
    assert!(r.world.wait_stream(0, Duration::from_secs(5)).is_some());
    feed(&r.world, 0, Duration::ZERO);
    assert!(r.pull().is_some());
    std::thread::sleep(Duration::from_millis(100));
    stop.store(true, Ordering::SeqCst);
    let n = hammer.join().unwrap();
    r.world.release_controls();
    assert!(n > 2, "socket writes {n}");
    let order = r.world.control_order();
    assert!(
        order.iter().any(|e| e == "begin SET_CUR sel=0x01")
            && order.iter().any(|e| e == "begin SET_CUR sel=0x02"),
        "{order:?}"
    );
    assert_eq!(r.world.max_inflight_controls(), 1, "{order:?}");
}

#[test]
fn selector_changed_to_second_camera() {
    let mut second = CameraSpec::h264();
    second.address = 5;
    second.serial = Some(b"SN0002".to_vec());
    let r = Rig::with_world(
        World::new(vec![CameraSpec::h264(), second]),
        Some("video/x-h264,width=1920"),
    );
    r.src.set_property("index", "0");
    r.src.set_property("reconnect", true);
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
    assert_eq!(r.world.stream_count(1), 0);
    // Both cameras stay present, so `index=0` would still pick the first:
    // only the new selector leads to the second. The first camera stalls
    // (no more frames).
    r.src.set_property("index", "serial:SN0002");
    let w = r.world.clone();
    std::thread::spawn(move || {
        if let Some(s) = w.wait_stream(1, Duration::from_secs(10)) {
            s.push_frame(&idr_frame());
        }
    });
    let s = r.pull().expect("buffers from the second camera");
    assert!(s.buffer().unwrap().offset() >= 1);
    assert!(!controls(&r.world, "open 1").is_empty());
    assert_eq!(r.world.stream_count(1), 1);
    assert_eq!(
        r.world.stream_count(0),
        1,
        "the first camera is not reopened"
    );
    assert!(resource_errors(&r.messages()).is_empty());
    assert!(controls(&r.world, "reset_device").is_empty());
}

#[test]
fn selector_changed_to_invalid() {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("reconnect", true);
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
    r.src.set_property("index", "serial:");
    r.world.clear_calls();
    r.world.unplug(0);
    let e = r
        .wait_error(Duration::from_secs(5))
        .expect("ERROR at the stall");
    assert!(is_read_error(&e), "{e:?}");
    let calls = r.world.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c == "close" || c.starts_with("release") || c.starts_with("open")),
        "no teardown before the ERROR: {calls:?}"
    );
}

fn reset_rig() -> Rig {
    let r = Rig::new(vec![CameraSpec::h264()], None);
    r.src.set_property("reconnect", false);
    r.src.set_property("auto-port-reset", true);
    r.src.set_property("reset-rearm-frames", 30u32);
    r
}

fn reset_start(r: &Rig) {
    r.state(gst::State::Playing).unwrap();
    feed(&r.world, 0, Duration::ZERO);
    r.pull().unwrap();
}

fn drain(r: &Rig) -> usize {
    std::iter::from_fn(|| r.sink.try_pull_sample(gst::ClockTime::from_mseconds(50))).count()
}

#[test]
fn no_second_reset_before_rearm() {
    let r = reset_rig();
    r.src.set_property("reset-settle-max-ms", 1000u32);
    reset_start(&r);
    let sender = send_after_reset(&r.world, 1, r.world.stream_count(0), 10);
    let e = r.wait_error(Duration::from_secs(10)).expect("READ error");
    assert!(sender.join().unwrap());
    assert!(is_read_error(&e), "{e:?}");
    assert_eq!(drain(&r), 10, "the frames after the reset were output");
    assert_eq!(resets(&r.world), 1, "no second reset");
}

#[test]
fn second_reset_after_rearm() {
    let r = reset_rig();
    r.src.set_property("reset-settle-max-ms", 1000u32);
    reset_start(&r);
    let sender = send_after_reset(&r.world, 1, r.world.stream_count(0), 40);
    assert!(sender.join().unwrap());
    let e = r
        .wait_error(Duration::from_secs(10))
        .expect("READ error after the second recovery fails");
    assert!(is_read_error(&e), "{e:?}");
    assert_eq!(drain(&r), 40);
    assert_eq!(resets(&r.world), 2, "a second reset");
}

#[test]
fn no_settle_budget() {
    let r = reset_rig();
    r.src.set_property("reset-settle-max-ms", 0u32);
    r.src.set_property("deep-port-recovery", false);
    reset_start(&r);
    let e = r.wait_error(Duration::from_secs(5)).expect("READ error");
    assert!(is_read_error(&e), "{e:?}");
    let calls = r.world.calls();
    let at = calls
        .iter()
        .position(|c| c == "reset_device")
        .expect("a bus reset");
    assert!(
        !calls[at..].iter().any(|c| c.starts_with("open")),
        "no reopen: {:?}",
        &calls[at..]
    );
    assert_eq!(resets(&r.world), 1);
}

#[test]
fn silent_reopens() {
    let r = reset_rig();
    r.src.set_property("reset-settle-max-ms", 3000u32);
    reset_start(&r);
    assert!(wait_for(Duration::from_secs(3), || resets(&r.world) == 1));
    let t = Instant::now();
    let e = r.wait_error(Duration::from_secs(8)).expect("READ error");
    let el = t.elapsed();
    assert!(is_read_error(&e), "{e:?}");
    assert!(
        el >= Duration::from_millis(2500) && el < Duration::from_millis(4500),
        "{el:?}"
    );
    let calls = r.world.calls();
    let at = calls.iter().position(|c| c == "reset_device").unwrap();
    let reopens = calls[at..].iter().filter(|c| *c == "open 0").count();
    let closes = calls[at..].iter().filter(|c| *c == "close").count();
    eprintln!("silent reopens: {reopens} reopens, {closes} closes in {el:?}");
    assert!(reopens >= 10, "repeated reopens: {reopens}");
    assert!(
        closes + 1 >= reopens,
        "each reopen torn down: {reopens} opens, {closes} closes"
    );
    assert_eq!(resets(&r.world), 1);
    assert_eq!(r.world.open_handles(0), 0);
}

#[test]
fn hung_request_blocks() {
    let r = Rig::new(vec![ptz_cam()], None);
    r.state(gst::State::Paused).unwrap();
    let _ = r.messages();
    r.world.hold_controls("SET_CUR sel=0x0b", None);
    let src = r.src.clone();
    let writer = std::thread::spawn(move || src.set_property("zoom", 300i32));
    assert!(wait_for(Duration::from_secs(2), || r
        .world
        .inflight_controls()
        == 1));
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !writer.is_finished(),
        "the write blocks while the device does not answer"
    );
    r.world.release_controls();
    writer.join().unwrap();
    assert_eq!(
        r.src.property::<i32>("zoom"),
        300,
        "the answered write takes effect"
    );
    assert!(resource_errors(&r.messages()).is_empty());
}

#[test]
fn pause_during_settle() {
    let r = reset_rig();
    r.src.set_property("reset-settle-max-ms", 60_000u32);
    reset_start(&r);
    assert!(wait_for(Duration::from_secs(3), || resets(&r.world) == 1));
    // Let the settle loop reopen at least once, then pause in the middle of it.
    assert!(wait_for(Duration::from_secs(3), || {
        let c = r.world.calls();
        let at = c.iter().position(|x| x == "reset_device").unwrap();
        c[at..].iter().any(|x| x == "open 0")
    }));
    std::thread::sleep(Duration::from_millis(30));
    r.state(gst::State::Paused).unwrap();
    assert!(
        wait_for(Duration::from_secs(2), || r.world.open_handles(0) == 0),
        "open handles {}",
        r.world.open_handles(0)
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.world.open_handles(0), 0);
    assert!(
        r.world.wait_stream(0, Duration::from_millis(10)).is_none(),
        "no stream left running after the interrupted recovery"
    );
}
