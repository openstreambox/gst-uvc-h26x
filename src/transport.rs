// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! USB transport abstraction.
//!
//! The element talks to cameras only through these traits. The production
//! implementation (`libusb`) maps them onto libusb 1.0; tests use the
//! in-process mock in `mock`. Errors are libusb error codes (negative i32).

use std::sync::Arc;
use std::time::Duration;

pub type UsbResult<T> = Result<T, i32>;

pub const ERR_IO: i32 = -1;
pub const ERR_INVALID_PARAM: i32 = -2;
pub const ERR_ACCESS: i32 = -3;
pub const ERR_NO_DEVICE: i32 = -4;
pub const ERR_NOT_FOUND: i32 = -5;
pub const ERR_BUSY: i32 = -6;
pub const ERR_TIMEOUT: i32 = -7;
pub const ERR_PIPE: i32 = -9;
pub const ERR_NOT_SUPPORTED: i32 = -12;
pub const ERR_OTHER: i32 = -99;
/// UVC-level failure "no matching mode" (not a libusb code; maps like OTHER).
pub const ERR_INVALID_MODE: i32 = -51;

pub fn error_name(code: i32) -> &'static str {
    match code {
        0 => "SUCCESS",
        ERR_IO => "LIBUSB_ERROR_IO",
        ERR_INVALID_PARAM => "LIBUSB_ERROR_INVALID_PARAM",
        ERR_ACCESS => "LIBUSB_ERROR_ACCESS",
        ERR_NO_DEVICE => "LIBUSB_ERROR_NO_DEVICE",
        ERR_NOT_FOUND => "LIBUSB_ERROR_NOT_FOUND",
        ERR_BUSY => "LIBUSB_ERROR_BUSY",
        ERR_TIMEOUT => "LIBUSB_ERROR_TIMEOUT",
        -8 => "LIBUSB_ERROR_OVERFLOW",
        ERR_PIPE => "LIBUSB_ERROR_PIPE",
        -10 => "LIBUSB_ERROR_INTERRUPTED",
        -11 => "LIBUSB_ERROR_NO_MEM",
        ERR_NOT_SUPPORTED => "LIBUSB_ERROR_NOT_SUPPORTED",
        ERR_INVALID_MODE => "UVC_ERROR_INVALID_MODE",
        _ => "LIBUSB_ERROR_OTHER",
    }
}

/// Creates USB library contexts.
pub trait Backend: Send + Sync {
    fn new_context(&self) -> UsbResult<Arc<dyn Context>>;
}

/// One USB library context.
pub trait Context: Send + Sync {
    /// A fresh enumeration of all USB devices, in library order.
    fn devices(&self) -> UsbResult<Vec<Arc<dyn Device>>>;
}

/// One enumerated USB device (not opened).
pub trait Device: Send + Sync {
    fn bus_number(&self) -> u8;
    fn address(&self) -> u8;
    fn vendor_id(&self) -> u16;
    fn product_id(&self) -> u16;
    /// True only when the link is known to run at USB High Speed or SuperSpeed.
    fn high_speed(&self) -> bool {
        false
    }
    /// The raw bytes of configuration descriptor index 0, including every
    /// interface, endpoint and class-specific descriptor in wire order.
    fn config0(&self) -> UsbResult<Vec<u8>>;
    /// Full serial number as returned by `libusb_get_string_descriptor_ascii`,
    /// or None when absent or unreadable.
    fn serial_ascii(&self) -> Option<Vec<u8>>;
    fn open(&self) -> UsbResult<Arc<dyn Handle>>;
}

pub(crate) const MAX_ISO_BATCH_MS: u32 = 16;
pub(crate) const MAX_ISO_PACKETS: u32 = MAX_ISO_BATCH_MS * 8;

/// How a transfer set reads its endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferKind {
    Iso { packets: u32, packet_size: u32 },
    Bulk { length: u32 },
    Interrupt { length: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferSpec {
    pub endpoint: u8,
    pub kind: TransferKind,
    pub count: u32,
    pub timeout_ms: u32,
}

/// Receives completed transfers. Called from the transport's event thread.
/// Each entry is one payload: `Ok(data)` for a bulk/interrupt transfer or a
/// good iso packet, `Err(())` for an iso packet whose status reports an error.
pub trait TransferSink: Send + Sync {
    fn transfer_completed(&self, payloads: &[Result<&[u8], ()>]);
}

/// A set of submitted transfers that resubmit themselves:
/// completed transfers are handed to the sink and submitted again; timed out,
/// stalled or overflowed ones are submitted again without processing;
/// cancelled, failed or "no device" ones and failed resubmissions end.
pub trait Transfers: Send + Sync {
    /// Stop resubmitting and cancel every pending transfer.
    fn cancel(&self);
    /// Number of transfers that have not ended yet.
    fn pending(&self) -> usize;
    /// Wait up to `timeout` for the pending count to change; returns it.
    fn wait_pending(&self, timeout: Duration) -> usize;
}

/// An open device handle.
pub trait Handle: Send + Sync {
    fn detach_kernel_driver(&self, iface: u8) -> i32;
    fn attach_kernel_driver(&self, iface: u8) -> i32;
    fn claim_interface(&self, iface: u8) -> i32;
    fn release_interface(&self, iface: u8) -> i32;
    fn set_alt_setting(&self, iface: u8, alt: u8) -> i32;
    /// A control transfer; returns the bytes moved. `timeout_ms` 0 means none.
    fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> UsbResult<usize>;
    fn reset_device(&self) -> i32;
    /// Allocate and submit `spec.count` transfers. Fails when the first
    /// submission fails; a later failed submission keeps those already made.
    fn submit(
        &self,
        spec: &TransferSpec,
        sink: Arc<dyn TransferSink>,
    ) -> UsbResult<Arc<dyn Transfers>>;
    /// Close the handle. Called at most once.
    fn close(&self);
}
