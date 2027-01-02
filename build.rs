// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Links libusb 1.0. Uses pkg-config when present; otherwise looks for the
//! library in the usual directories and, when only the runtime soname is
//! installed (no development package), links through a symlink in OUT_DIR.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if let Ok(o) = Command::new("pkg-config")
        .args(["--libs-only-L", "libusb-1.0"])
        .output()
    {
        if o.status.success() {
            for f in String::from_utf8_lossy(&o.stdout).split_whitespace() {
                if let Some(d) = f.strip_prefix("-L") {
                    println!("cargo:rustc-link-search=native={d}");
                }
            }
            return;
        }
    }
    let triple = std::env::var("TARGET").unwrap_or_default();
    let multiarch = match triple.split('-').next() {
        Some("aarch64") => "aarch64-linux-gnu",
        Some("x86_64") => "x86_64-linux-gnu",
        _ => "",
    };
    let dirs: Vec<PathBuf> = [
        format!("/usr/lib/{multiarch}"),
        format!("/lib/{multiarch}"),
        "/usr/lib".into(),
        "/usr/local/lib".into(),
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    if dirs.iter().any(|d| d.join("libusb-1.0.so").exists()) {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    if let Some(so) = dirs
        .iter()
        .map(|d| d.join("libusb-1.0.so.0"))
        .find(|p| p.exists())
    {
        let link = out.join("libusb-1.0.so");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(Path::new(&so), &link).unwrap();
        println!("cargo:rustc-link-search=native={}", out.display());
    }
}
