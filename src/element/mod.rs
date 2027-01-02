// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The source element.

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

mod imp;

pub use imp::Hooks;

glib::wrapper! {
    pub struct UvcSrc(ObjectSubclass<imp::UvcSrc>) @extends gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

/// Three factories, one class.
pub const FACTORY_NAMES: [&str; 3] = ["libuvcsrc", "libuvch26xsrc", "libuvch264src"];

pub fn register(plugin: Option<&gst::Plugin>) -> Result<(), glib::BoolError> {
    for name in FACTORY_NAMES {
        gst::Element::register(plugin, name, gst::Rank::NONE, UvcSrc::static_type())?;
    }
    Ok(())
}

impl UvcSrc {
    /// Replace the transport and the environment the element uses. Tests
    /// call this before the first start.
    pub fn set_hooks(&self, hooks: Hooks) {
        *self.imp().hooks.lock().unwrap() = std::sync::Arc::new(hooks);
    }
}
