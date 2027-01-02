// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

pub mod bitstream;
pub mod cache;
pub mod descriptors;
pub mod element;
pub mod libusb;
pub mod mock;
pub mod modes;
pub mod ptz;
pub mod quirks;
pub mod recovery;
pub mod selector;
pub mod socket;
pub mod transport;
pub mod uvc;

use gst::glib;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    element::register(Some(plugin))
}

gst::plugin_define!(
    libuvch264src,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    env!("CARGO_PKG_VERSION"),
    "LGPL",
    env!("CARGO_PKG_NAME"),
    "gstreamer1.0-libuvcsrc",
    "https://github.com/openstreambox/gst-uvc-h26x"
);
