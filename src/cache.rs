// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Parameter-set file: the last SPS, PPS and VPS of a camera, kept between runs.

use crate::bitstream::{iter_units, unit_class, Class, Codec, Held, MAX_PARAM_SET};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Escape the complete selector. A literal underscore is itself escaped.
pub fn escape_selector(sel: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sel.len());
    for &b in sel {
        if b.is_ascii_alphanumeric() || b == b'-' {
            out.push(b);
        } else {
            out.extend_from_slice(format!("_{:02X}", b).as_bytes());
        }
    }
    out
}

pub fn file_name(sel: &[u8], codec: Codec, width: i32, height: i32) -> Vec<u8> {
    const NAME_MAX: usize = 255;
    let suffix = format!("_{}_{width}x{height}", codec.name());
    if sel.len() + suffix.len() <= NAME_MAX {
        let mut name = escape_selector(sel);
        if name.len() + suffix.len() <= NAME_MAX {
            name.extend_from_slice(suffix.as_bytes());
            return name;
        }
    }
    // Keep existing names where they fit. The dot cannot appear in an
    // escaped selector, so this namespace is disjoint from ordinary keys.
    let mut hash = glib::Checksum::new(glib::ChecksumType::Sha256).unwrap();
    hash.update(sel);
    format!("sha256.{}{suffix}", hash.string().unwrap()).into_bytes()
}

/// The folder of the files: named after the package, in the cache folder of the
/// user (XDG Base Directory Specification). None for a user without a home,
/// whose cache folder would be in the root folder.
pub fn default_dir() -> Option<PathBuf> {
    let mut cache = glib::user_cache_dir();
    if cache.is_relative() {
        // GLib returns any XDG_CACHE_HOME. A relative one must be ignored.
        cache = glib::home_dir().join(".cache");
    }
    let root = Path::new("/");
    if cache.is_relative() || cache == root || cache == root.join(".cache") {
        return None;
    }
    Some(cache.join("gstreamer1.0-libuvcsrc"))
}

pub struct Key<'a> {
    pub selector: Option<&'a [u8]>,
    pub codec: Codec,
    pub width: i32,
    pub height: i32,
}

const PATH_MAX_LEN: usize = 4095;
/// Room for the three sets plus other NALs in an existing Annex B file.
const MAX_CACHE_BYTES: usize = 1024 * 1024;

fn file_path(dir: Option<&Path>, key: &Key, log: &mut Vec<String>) -> Option<PathBuf> {
    let sel = key.selector?;
    let Some(dir) = dir else {
        log.push("no cache folder; parameter sets are not kept".into());
        return None;
    };
    let name = file_name(sel, key.codec, key.width, key.height);
    let path = dir.join(OsStr::from_bytes(&name));
    if path.as_os_str().len() > PATH_MAX_LEN {
        log.push("parameter-set file path too long; skipped".into());
        return None;
    }
    Some(path)
}

/// Load the last usable NAL of each parameter-set type, as on live input.
pub fn read(dir: Option<&Path>, key: &Key, held: &mut Held, log: &mut Vec<String>) -> bool {
    let Some(path) = file_path(dir, key, log) else {
        return false;
    };
    let Ok(f) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&path)
    else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if meta.len() > MAX_CACHE_BYTES as u64 {
        log.push(format!(
            "file {path:?} exceeds {MAX_CACHE_BYTES} bytes; skipped"
        ));
        return false;
    }
    // Detect a concurrent resize before updating any held set. A prefix
    // ending inside a NAL must never become the new held value.
    let mut buf = Vec::with_capacity(meta.len() as usize + 1);
    if f.take(meta.len() + 1).read_to_end(&mut buf).is_err() || buf.len() as u64 != meta.len() {
        return false;
    }
    let mut dropped = 0;
    let mut found = false;
    for u in iter_units(&buf) {
        let class = unit_class(key.codec, &buf, &u);
        if matches!(class, Class::Vps | Class::Sps | Class::Pps) {
            if held.update(key.codec, class, &buf, &u).is_some() {
                found = true;
            } else {
                dropped += 1;
            }
        }
    }
    if dropped != 0 {
        log.push(format!(
            "file {path:?}: dropped {dropped} invalid parameter sets"
        ));
    }
    found
}

/// Write the held units to the file for the key. Failures are only
/// logged.
pub fn write(dir: Option<&Path>, key: &Key, held: &Held, log: &mut Vec<String>) -> bool {
    let (Some(dir), Some(path)) = (dir, file_path(dir, key, log)) else {
        return false;
    };
    if [&held.vps, &held.sps, &held.pps]
        .iter()
        .any(|set| set.len() > MAX_PARAM_SET)
    {
        log.push("skipping oversized parameter sets".into());
        return false;
    }
    // The XDG specification asks for this mode on folders that are missing.
    let mut builder = fs::DirBuilder::new();
    if let Err(e) = builder.recursive(true).mode(0o700).create(dir) {
        log.push(format!("cannot create {dir:?}: {e}"));
        return false;
    }
    // Publish only complete files, including when two sources share a key.
    // Use a separate short name so a full-length basename still works.
    let tmp = dir.join(format!(".tmp-{}", glib::uuid_string_random()));
    let f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&tmp);
    let mut f = match f {
        Ok(f) => f,
        Err(e) => {
            log.push(format!("cannot open {:?}: {}", path, e));
            return false;
        }
    };
    if let Err(e) = f
        .write_all(&held.serialized(key.codec))
        .and_then(|_| fs::rename(&tmp, &path))
    {
        let _ = fs::remove_file(&tmp);
        log.push(format!("cannot write {:?}: {}", path, e));
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(
            file_name(b"0", Codec::H264, 1920, 1080),
            b"0_h264_1920x1080"
        );
        assert_eq!(
            file_name(b"2ca3:0023", Codec::H265, 3840, 2160),
            b"2ca3_3A0023_h265_3840x2160"
        );
        assert_eq!(
            file_name(b"serial:AB 12", Codec::H264, 1280, 720),
            b"serial_3AAB_2012_h264_1280x720"
        );
        assert_eq!(
            file_name(b"bus:3:7", Codec::H264, 640, 480),
            b"bus_3A3_3A7_h264_640x480"
        );
        assert_eq!(escape_selector(&[0xff, b'-', b'.']), b"_FF-_2E");
    }

    /// GLib reads the environment once, so each case needs its own process.
    #[test]
    fn folder_from_environment() {
        const CHILD: &str = "UVCSRC_TEST_PRINT_FOLDER";
        if std::env::var_os(CHILD).is_some() {
            println!("folder {:?}", default_dir());
            return;
        }
        let folder = |home: Option<&str>, xdg: Option<&str>| {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args(["cache::tests::folder_from_environment", "--nocapture"])
                .env(CHILD, "1")
                .env_remove("HOME")
                .env_remove("XDG_CACHE_HOME");
            c.envs(home.map(|v| ("HOME", v)));
            c.envs(xdg.map(|v| ("XDG_CACHE_HOME", v)));
            let out = String::from_utf8(c.output().unwrap().stdout).unwrap();
            let line = out.lines().find_map(|l| l.split_once("folder "));
            line.expect(&out).1.to_string()
        };
        let some = |p: &str| format!("Some({:?})", format!("{p}/gstreamer1.0-libuvcsrc"));
        assert_eq!(folder(Some("/h"), None), some("/h/.cache"));
        assert_eq!(folder(Some("/h"), Some("")), some("/h/.cache"));
        assert_eq!(folder(Some("/h"), Some("/c")), some("/c"));
        // The XDG specification says to ignore a relative path.
        assert_eq!(folder(Some("/h"), Some("c")), some("/h/.cache"));
        // Never the root folder.
        assert_eq!(folder(Some("/"), None), "None");
        assert_eq!(folder(Some("/h"), Some("/")), "None");
        assert_eq!(folder(Some(""), None), "None");
        // Without HOME the user database counts.
        assert!(!folder(None, None).starts_with("Some(\"/."));
    }

    #[test]
    fn roundtrip() {
        let tmp = std::env::temp_dir().join(format!("uvcsrc-cache-{}", std::process::id()));
        // Neither folder exists yet.
        let dir = tmp.join("uvc");
        let key = Key {
            selector: Some(b"serial:AB 12"),
            codec: Codec::H264,
            width: 1280,
            height: 720,
        };
        let held = Held {
            vps: vec![],
            sps: vec![0, 0, 0, 1, 0x67, 1],
            pps: vec![0, 0, 0, 1, 0x68, 2],
        };
        let mut log = vec![];
        assert!(write(Some(&dir), &key, &held, &mut log));
        use std::os::unix::fs::PermissionsExt;
        for d in [&tmp, &dir] {
            assert_eq!(
                std::fs::metadata(d).unwrap().permissions().mode() & 0o777,
                0o700 & !umask()
            );
        }
        let f = dir.join("serial_3AAB_2012_h264_1280x720");
        assert_eq!(std::fs::read(&f).unwrap(), held.serialized(Codec::H264));
        let mut h2 = Held::default();
        assert!(read(Some(&dir), &key, &mut h2, &mut log));
        assert_eq!(h2, held);
        // No folder: nothing read or written, with a log line each.
        assert!(!write(None, &key, &held, &mut log));
        assert!(!read(None, &key, &mut h2, &mut log));
        assert_eq!(log.len(), 2);
        // NULL selector: nothing read or written.
        let k0 = Key {
            selector: None,
            ..key
        };
        assert!(!write(Some(&dir), &k0, &held, &mut log));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    fn umask() -> u32 {
        unsafe {
            let m = libc::umask(0o022);
            libc::umask(m);
            m as u32
        }
    }
}
