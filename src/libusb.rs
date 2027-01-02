// SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
// SPDX-License-Identifier: LGPL-2.1-or-later

//! libusb 1.0 transport: the `transport` traits over the C library.
//!
//! The declarations follow the public `libusb.h` of libusb 1.0. The
//! `libusb_fill_*` helpers are inline functions in that header, so the
//! transfer fields are set here directly.

use crate::transport::*;
use smallvec::SmallVec;
use std::ffi::{c_int, c_uchar, c_uint};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[allow(non_camel_case_types, non_snake_case, dead_code)]
mod ffi {
    use std::ffi::{c_int, c_uchar, c_uint, c_void};

    pub enum libusb_context {}
    pub enum libusb_device {}
    pub enum libusb_device_handle {}

    #[repr(C)]
    #[derive(Default)]
    pub struct libusb_device_descriptor {
        pub bLength: u8,
        pub bDescriptorType: u8,
        pub bcdUSB: u16,
        pub bDeviceClass: u8,
        pub bDeviceSubClass: u8,
        pub bDeviceProtocol: u8,
        pub bMaxPacketSize0: u8,
        pub idVendor: u16,
        pub idProduct: u16,
        pub bcdDevice: u16,
        pub iManufacturer: u8,
        pub iProduct: u8,
        pub iSerialNumber: u8,
        pub bNumConfigurations: u8,
    }

    #[repr(C)]
    pub struct libusb_endpoint_descriptor {
        pub bLength: u8,
        pub bDescriptorType: u8,
        pub bEndpointAddress: u8,
        pub bmAttributes: u8,
        pub wMaxPacketSize: u16,
        pub bInterval: u8,
        pub bRefresh: u8,
        pub bSynchAddress: u8,
        pub extra: *const c_uchar,
        pub extra_length: c_int,
    }

    #[repr(C)]
    pub struct libusb_interface_descriptor {
        pub bLength: u8,
        pub bDescriptorType: u8,
        pub bInterfaceNumber: u8,
        pub bAlternateSetting: u8,
        pub bNumEndpoints: u8,
        pub bInterfaceClass: u8,
        pub bInterfaceSubClass: u8,
        pub bInterfaceProtocol: u8,
        pub iInterface: u8,
        pub endpoint: *const libusb_endpoint_descriptor,
        pub extra: *const c_uchar,
        pub extra_length: c_int,
    }

    #[repr(C)]
    pub struct libusb_interface {
        pub altsetting: *const libusb_interface_descriptor,
        pub num_altsetting: c_int,
    }

    #[repr(C)]
    pub struct libusb_config_descriptor {
        pub bLength: u8,
        pub bDescriptorType: u8,
        pub wTotalLength: u16,
        pub bNumInterfaces: u8,
        pub bConfigurationValue: u8,
        pub iConfiguration: u8,
        pub bmAttributes: u8,
        pub MaxPower: u8,
        pub interface: *const libusb_interface,
        pub extra: *const c_uchar,
        pub extra_length: c_int,
    }

    #[repr(C)]
    pub struct libusb_iso_packet_descriptor {
        pub length: c_uint,
        pub actual_length: c_uint,
        pub status: c_int,
    }

    pub type libusb_transfer_cb_fn = extern "C" fn(*mut libusb_transfer);

    #[repr(C)]
    pub struct libusb_transfer {
        pub dev_handle: *mut libusb_device_handle,
        pub flags: u8,
        pub endpoint: c_uchar,
        pub type_: c_uchar,
        pub timeout: c_uint,
        pub status: c_int,
        pub length: c_int,
        pub actual_length: c_int,
        pub callback: Option<libusb_transfer_cb_fn>,
        pub user_data: *mut c_void,
        pub buffer: *mut c_uchar,
        pub num_iso_packets: c_int,
        pub iso_packet_desc: [libusb_iso_packet_descriptor; 0],
    }

    pub const TRANSFER_TYPE_ISOCHRONOUS: c_uchar = 1;
    pub const TRANSFER_TYPE_BULK: c_uchar = 2;
    pub const TRANSFER_TYPE_INTERRUPT: c_uchar = 3;
    pub const SPEED_HIGH: c_int = 3;
    pub const SPEED_SUPER: c_int = 4;
    pub const SPEED_SUPER_PLUS: c_int = 5;

    pub const TRANSFER_COMPLETED: c_int = 0;
    pub const TRANSFER_TIMED_OUT: c_int = 2;
    pub const TRANSFER_STALL: c_int = 4;
    pub const TRANSFER_OVERFLOW: c_int = 6;

    #[link(name = "usb-1.0")]
    unsafe extern "C" {
        pub fn libusb_init(ctx: *mut *mut libusb_context) -> c_int;
        pub fn libusb_exit(ctx: *mut libusb_context);
        pub fn libusb_get_device_list(
            ctx: *mut libusb_context,
            list: *mut *mut *mut libusb_device,
        ) -> isize;
        pub fn libusb_free_device_list(list: *mut *mut libusb_device, unref_devices: c_int);
        pub fn libusb_ref_device(dev: *mut libusb_device) -> *mut libusb_device;
        pub fn libusb_unref_device(dev: *mut libusb_device);
        pub fn libusb_get_bus_number(dev: *mut libusb_device) -> u8;
        pub fn libusb_get_device_address(dev: *mut libusb_device) -> u8;
        pub fn libusb_get_device_speed(dev: *mut libusb_device) -> c_int;
        pub fn libusb_get_device_descriptor(
            dev: *mut libusb_device,
            desc: *mut libusb_device_descriptor,
        ) -> c_int;
        pub fn libusb_get_config_descriptor(
            dev: *mut libusb_device,
            index: u8,
            config: *mut *const libusb_config_descriptor,
        ) -> c_int;
        pub fn libusb_free_config_descriptor(config: *const libusb_config_descriptor);
        pub fn libusb_open(
            dev: *mut libusb_device,
            handle: *mut *mut libusb_device_handle,
        ) -> c_int;
        pub fn libusb_close(handle: *mut libusb_device_handle);
        pub fn libusb_get_string_descriptor_ascii(
            handle: *mut libusb_device_handle,
            index: u8,
            data: *mut c_uchar,
            length: c_int,
        ) -> c_int;
        pub fn libusb_detach_kernel_driver(
            handle: *mut libusb_device_handle,
            iface: c_int,
        ) -> c_int;
        pub fn libusb_attach_kernel_driver(
            handle: *mut libusb_device_handle,
            iface: c_int,
        ) -> c_int;
        pub fn libusb_claim_interface(handle: *mut libusb_device_handle, iface: c_int) -> c_int;
        pub fn libusb_release_interface(handle: *mut libusb_device_handle, iface: c_int) -> c_int;
        pub fn libusb_set_interface_alt_setting(
            handle: *mut libusb_device_handle,
            iface: c_int,
            alt: c_int,
        ) -> c_int;
        pub fn libusb_control_transfer(
            handle: *mut libusb_device_handle,
            request_type: u8,
            request: u8,
            value: u16,
            index: u16,
            data: *mut c_uchar,
            length: u16,
            timeout: c_uint,
        ) -> c_int;
        pub fn libusb_reset_device(handle: *mut libusb_device_handle) -> c_int;
        #[cfg(target_os = "linux")]
        pub fn libusb_dev_mem_alloc(handle: *mut libusb_device_handle, len: usize) -> *mut u8;
        #[cfg(target_os = "linux")]
        pub fn libusb_dev_mem_free(
            handle: *mut libusb_device_handle,
            buffer: *mut u8,
            len: usize,
        ) -> c_int;
        pub fn libusb_alloc_transfer(iso_packets: c_int) -> *mut libusb_transfer;
        pub fn libusb_free_transfer(transfer: *mut libusb_transfer);
        pub fn libusb_submit_transfer(transfer: *mut libusb_transfer) -> c_int;
        pub fn libusb_cancel_transfer(transfer: *mut libusb_transfer) -> c_int;
        #[cfg(target_os = "linux")]
        pub fn libusb_interrupt_event_handler(ctx: *mut libusb_context);
        pub fn libusb_handle_events_timeout_completed(
            ctx: *mut libusb_context,
            tv: *const libc::timeval,
            completed: *mut c_int,
        ) -> c_int;
    }
}

/// A libusb error code as the transport reports it.
fn code(r: c_int) -> i32 {
    match r {
        -12..=-1 => r,
        _ => ERR_OTHER,
    }
}

/// Transfer sets whose last transfer ended in a callback. A callback runs
/// inside libusb's event handling with its internal locks held (on Linux
/// `open_devs_lock`), and `libusb_close` takes that lock again, so a set that
/// may own the last handle reference is never dropped there. The event thread
/// drops the queued sets after event handling has returned.
type Reaper = Arc<Mutex<Vec<Arc<Set>>>>;

struct Ptr<T>(*mut T);
unsafe impl<T> Send for Ptr<T> {}
unsafe impl<T> Sync for Ptr<T> {}

/// The library context and its event thread. The thread holds only the
/// raw pointer and the stop flag; devices, handles and pending transfer
/// sets hold the `Arc`, so the last of them to go ends the thread and exits
/// the library.
struct Ctx {
    ctx: Ptr<ffi::libusb_context>,
    stop: Arc<AtomicBool>,
    events: Mutex<Option<std::thread::JoinHandle<()>>>,
    events_id: std::thread::ThreadId,
    reaper: Reaper,
}

impl Drop for Ctx {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let events = self.events.lock().unwrap().take();
        let raw = Ptr(self.ctx.0);
        if std::thread::current().id() == self.events_id {
            // The last reference went on the event thread itself, when it
            // dropped a finished transfer set: it cannot join itself, so a helper waits for it
            // to leave the event loop and then exits the library. Without a
            // helper the context is left allocated rather than freed early.
            let _ = std::thread::Builder::new()
                .name("libuvcsrc-usb-exit".into())
                .spawn(move || {
                    let raw = raw;
                    if let Some(t) = events {
                        let _ = t.join();
                    }
                    unsafe { ffi::libusb_exit(raw.0) };
                });
            return;
        }
        if let Some(t) = events {
            // SAFETY: the context stays alive until the event thread exits.
            #[cfg(target_os = "linux")]
            unsafe {
                ffi::libusb_interrupt_event_handler(raw.0);
            }
            let _ = t.join();
        }
        unsafe { ffi::libusb_exit(raw.0) };
    }
}

impl Ctx {
    fn devices(self: &Arc<Self>) -> UsbResult<Vec<Arc<dyn Device>>> {
        // SAFETY: the context outlives this call; each kept device takes its
        // own reference, and freeing the list drops the list's references.
        unsafe {
            let mut list: *mut *mut ffi::libusb_device = ptr::null_mut();
            let n = ffi::libusb_get_device_list(self.ctx.0, &mut list);
            if n < 0 {
                return Err(code(n as c_int));
            }
            let mut out: Vec<Arc<dyn Device>> = Vec::with_capacity(n as usize);
            for i in 0..n as usize {
                let d = ffi::libusb_ref_device(*list.add(i));
                let mut desc = ffi::libusb_device_descriptor::default();
                let ok = ffi::libusb_get_device_descriptor(d, &mut desc) == 0;
                out.push(Arc::new(Dev {
                    dev: Ptr(d),
                    bus: ffi::libusb_get_bus_number(d),
                    address: ffi::libusb_get_device_address(d),
                    vid: if ok { desc.idVendor } else { 0 },
                    pid: if ok { desc.idProduct } else { 0 },
                    serial_index: if ok { desc.iSerialNumber } else { 0 },
                    ctx: self.clone(),
                }));
            }
            ffi::libusb_free_device_list(list, 1);
            Ok(out)
        }
    }
}

struct Dev {
    dev: Ptr<ffi::libusb_device>,
    bus: u8,
    address: u8,
    vid: u16,
    pid: u16,
    serial_index: u8,
    ctx: Arc<Ctx>,
}

impl Drop for Dev {
    fn drop(&mut self) {
        unsafe { ffi::libusb_unref_device(self.dev.0) };
    }
}

fn push_extra(out: &mut Vec<u8>, p: *const c_uchar, n: c_int) {
    if !p.is_null() && n > 0 {
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(p, n as usize) });
    }
}

impl Device for Dev {
    fn bus_number(&self) -> u8 {
        self.bus
    }
    fn address(&self) -> u8 {
        self.address
    }
    fn vendor_id(&self) -> u16 {
        self.vid
    }
    fn product_id(&self) -> u16 {
        self.pid
    }
    fn high_speed(&self) -> bool {
        let speed = unsafe { ffi::libusb_get_device_speed(self.dev.0) };
        matches!(
            speed,
            ffi::SPEED_HIGH | ffi::SPEED_SUPER | ffi::SPEED_SUPER_PLUS
        )
    }

    /// libusb gives only the parsed configuration, so the wire bytes are
    /// rebuilt from it: configuration header and its extra bytes, then per
    /// interface and alternate setting the interface descriptor, its extra
    /// bytes (the class-specific descriptors) and each endpoint with its
    /// extra bytes. libusb keeps unknown descriptors in the extra bytes of
    /// the descriptor they follow, so the order matches the device's.
    fn config0(&self) -> UsbResult<Vec<u8>> {
        // SAFETY: the parsed descriptor is read only before it is freed.
        unsafe {
            let mut c: *const ffi::libusb_config_descriptor = ptr::null();
            let r = ffi::libusb_get_config_descriptor(self.dev.0, 0, &mut c);
            if r != 0 {
                return Err(code(r));
            }
            let cd = &*c;
            let mut out = vec![
                9,
                2,
                0,
                0,
                cd.bNumInterfaces,
                cd.bConfigurationValue,
                cd.iConfiguration,
                cd.bmAttributes,
                cd.MaxPower,
            ];
            push_extra(&mut out, cd.extra, cd.extra_length);
            for i in 0..cd.bNumInterfaces as usize {
                let itf = &*cd.interface.add(i);
                for a in 0..itf.num_altsetting.max(0) as usize {
                    let id = &*itf.altsetting.add(a);
                    out.extend_from_slice(&[
                        9,
                        4,
                        id.bInterfaceNumber,
                        id.bAlternateSetting,
                        id.bNumEndpoints,
                        id.bInterfaceClass,
                        id.bInterfaceSubClass,
                        id.bInterfaceProtocol,
                        id.iInterface,
                    ]);
                    push_extra(&mut out, id.extra, id.extra_length);
                    for e in 0..id.bNumEndpoints as usize {
                        let ep = &*id.endpoint.add(e);
                        let mp = ep.wMaxPacketSize.to_le_bytes();
                        if ep.bLength >= 9 {
                            out.extend_from_slice(&[
                                9,
                                5,
                                ep.bEndpointAddress,
                                ep.bmAttributes,
                                mp[0],
                                mp[1],
                                ep.bInterval,
                                ep.bRefresh,
                                ep.bSynchAddress,
                            ]);
                        } else {
                            out.extend_from_slice(&[
                                7,
                                5,
                                ep.bEndpointAddress,
                                ep.bmAttributes,
                                mp[0],
                                mp[1],
                                ep.bInterval,
                            ]);
                        }
                        push_extra(&mut out, ep.extra, ep.extra_length);
                    }
                }
            }
            ffi::libusb_free_config_descriptor(c);
            let total = (out.len() as u16).to_le_bytes();
            out[2] = total[0];
            out[3] = total[1];
            Ok(out)
        }
    }

    fn serial_ascii(&self) -> Option<Vec<u8>> {
        if self.serial_index == 0 {
            return None;
        }
        unsafe {
            let mut h = ptr::null_mut();
            if ffi::libusb_open(self.dev.0, &mut h) != 0 {
                return None;
            }
            // A USB string descriptor's byte length fits in a u8. Leave
            // room for the entire ASCII conversion and its terminator.
            let mut buf = [0u8; 256];
            let n = ffi::libusb_get_string_descriptor_ascii(
                h,
                self.serial_index,
                buf.as_mut_ptr(),
                buf.len() as c_int,
            );
            ffi::libusb_close(h);
            (n >= 0).then(|| buf[..n as usize].to_vec())
        }
    }

    fn open(&self) -> UsbResult<Arc<dyn Handle>> {
        let mut h = ptr::null_mut();
        let r = unsafe { ffi::libusb_open(self.dev.0, &mut h) };
        if r != 0 {
            return Err(code(r));
        }
        let inner = Arc::new(HdlInner {
            h: Ptr(h),
            ctx: self.ctx.clone(),
        });
        Ok(Arc::new(Hdl {
            ptr: AtomicPtr::new(h),
            inner: Mutex::new(Some(inner)),
        }))
    }
}

/// The open device handle. It is closed when the element has closed its
/// `Hdl` and every transfer set submitted on it has ended, so a transfer
/// still in flight never refers to a closed handle or an exited context.
struct HdlInner {
    h: Ptr<ffi::libusb_device_handle>,
    ctx: Arc<Ctx>,
}

impl Drop for HdlInner {
    fn drop(&mut self) {
        // Never runs inside a transfer callback: see `Reaper`.
        unsafe { ffi::libusb_close(self.h.0) };
    }
}

struct Hdl {
    ptr: AtomicPtr<ffi::libusb_device_handle>,
    inner: Mutex<Option<Arc<HdlInner>>>,
}

impl Hdl {
    fn get(&self) -> *mut ffi::libusb_device_handle {
        self.ptr.load(Ordering::SeqCst)
    }
}

impl Handle for Hdl {
    fn detach_kernel_driver(&self, iface: u8) -> i32 {
        unsafe { ffi::libusb_detach_kernel_driver(self.get(), iface as c_int) }
    }
    fn attach_kernel_driver(&self, iface: u8) -> i32 {
        unsafe { ffi::libusb_attach_kernel_driver(self.get(), iface as c_int) }
    }
    fn claim_interface(&self, iface: u8) -> i32 {
        unsafe { ffi::libusb_claim_interface(self.get(), iface as c_int) }
    }
    fn release_interface(&self, iface: u8) -> i32 {
        unsafe { ffi::libusb_release_interface(self.get(), iface as c_int) }
    }
    fn set_alt_setting(&self, iface: u8, alt: u8) -> i32 {
        unsafe { ffi::libusb_set_interface_alt_setting(self.get(), iface as c_int, alt as c_int) }
    }
    fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> UsbResult<usize> {
        let r = unsafe {
            ffi::libusb_control_transfer(
                self.get(),
                request_type,
                request,
                value,
                index,
                data.as_mut_ptr(),
                data.len().min(u16::MAX as usize) as u16,
                timeout_ms,
            )
        };
        if r < 0 {
            Err(code(r))
        } else {
            Ok(r as usize)
        }
    }
    fn reset_device(&self) -> i32 {
        unsafe { ffi::libusb_reset_device(self.get()) }
    }
    fn submit(
        &self,
        spec: &TransferSpec,
        sink: Arc<dyn TransferSink>,
    ) -> UsbResult<Arc<dyn Transfers>> {
        let Some(owner) = self.inner.lock().unwrap().clone() else {
            return Err(ERR_OTHER);
        };
        let reaper = owner.ctx.reaper.clone();
        let set = Arc::new(Set {
            owner,
            reaper,
            sink,
            live: Mutex::new(Vec::new()),
            cancelled: AtomicBool::new(false),
            changed: Condvar::new(),
        });
        let (ttype, iso, packet_size, len) = match spec.kind {
            TransferKind::Iso {
                packets,
                packet_size,
            } => (
                ffi::TRANSFER_TYPE_ISOCHRONOUS,
                packets,
                packet_size,
                packets.checked_mul(packet_size).ok_or(ERR_INVALID_PARAM)?,
            ),
            TransferKind::Bulk { length } => (ffi::TRANSFER_TYPE_BULK, 0, 0, length),
            TransferKind::Interrupt { length } => (ffi::TRANSFER_TYPE_INTERRUPT, 0, 0, length),
        };
        // Avoid copying whole isochronous buffers through usbfs even when
        // most packets are empty. Stop trying after the first rejection.
        let mut try_dma = iso > 0;
        for i in 0..spec.count {
            // SAFETY: the transfer and its buffer stay allocated until the
            // final callback or a failed submission drops the user data.
            unsafe {
                let t = ffi::libusb_alloc_transfer(iso as c_int);
                if t.is_null() {
                    if i == 0 {
                        return Err(-11);
                    }
                    break;
                }
                let tr = &mut *t;
                tr.dev_handle = set.owner.h.0;
                tr.flags = 0;
                tr.endpoint = spec.endpoint;
                tr.type_ = ttype;
                tr.timeout = spec.timeout_ms;
                tr.length = len as c_int;
                tr.callback = Some(callback);
                tr.num_iso_packets = iso as c_int;
                let descs = tr.iso_packet_desc.as_mut_ptr();
                for p in 0..iso as usize {
                    (*descs.add(p)).length = packet_size as c_uint;
                }
                let r = loop {
                    let slot = Slot::new(&set, len as usize, packet_size, try_dma);
                    try_dma = slot.dma;
                    tr.buffer = slot.buf.cast();
                    tr.user_data = Box::into_raw(slot).cast();
                    let mut live = set.live.lock().unwrap();
                    let r = ffi::libusb_submit_transfer(t);
                    if r == 0 {
                        live.push(Ptr(t));
                        break 0;
                    }
                    drop(live);
                    drop(Box::from_raw(tr.user_data as *mut Slot));
                    if !try_dma {
                        break r;
                    }
                    try_dma = false;
                };
                if r != 0 {
                    ffi::libusb_free_transfer(t);
                    if i == 0 {
                        return Err(code(r));
                    }
                    break;
                }
            }
        }
        Ok(set)
    }
    fn close(&self) {
        self.ptr.store(ptr::null_mut(), Ordering::SeqCst);
        let inner = self.inner.lock().unwrap().take();
        drop(inner);
    }
}

/// The shared state of one submitted transfer set.
struct Set {
    /// Keeps the handle, and through it the context, open while any
    /// transfer of the set is pending.
    owner: Arc<HdlInner>,
    reaper: Reaper,
    sink: Arc<dyn TransferSink>,
    live: Mutex<Vec<Ptr<ffi::libusb_transfer>>>,
    cancelled: AtomicBool,
    changed: Condvar,
}

/// One transfer's user data. The buffer is a raw allocation so that the
/// writes libusb makes into it do not go through a shared reference.
struct Slot {
    set: Arc<Set>,
    buf: *mut [u8],
    dma: bool,
    packet_size: u32,
}

impl Slot {
    fn new(set: &Arc<Set>, len: usize, packet_size: u32, _try_dma: bool) -> Box<Self> {
        #[cfg(target_os = "linux")]
        if _try_dma {
            // SAFETY: each transfer gets its own mapping and keeps the
            // handle alive until the mapping is released in Drop.
            let p = unsafe { ffi::libusb_dev_mem_alloc(set.owner.h.0, len) };
            if !p.is_null() {
                return Box::new(Self {
                    set: set.clone(),
                    buf: ptr::slice_from_raw_parts_mut(p, len),
                    dma: true,
                    packet_size,
                });
            }
        }
        Box::new(Self {
            set: set.clone(),
            buf: Box::into_raw(vec![0u8; len].into_boxed_slice()),
            dma: false,
            packet_size,
        })
    }

    /// # Safety
    /// Only read the bytes libusb reported for a completed packet, and
    /// release the slice before resubmitting its transfer.
    unsafe fn payload(&self, offset: usize, len: usize) -> &[u8] {
        let offset = offset.min(self.buf.len());
        let len = len.min(self.buf.len() - offset);
        unsafe { std::slice::from_raw_parts(self.buf.cast::<u8>().add(offset), len) }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: never submitted or no longer in flight. Use the same
        // handle, address and length as in Slot::new.
        #[cfg(target_os = "linux")]
        if self.dma {
            unsafe {
                ffi::libusb_dev_mem_free(self.set.owner.h.0, self.buf.cast(), self.buf.len())
            };
            return;
        }
        unsafe { drop(Box::from_raw(self.buf)) };
    }
}

extern "C" fn callback(t: *mut ffi::libusb_transfer) {
    // SAFETY: libusb passes back the transfer this module filled; its user
    // data is the `Slot` boxed in `submit`.
    unsafe {
        let tr = &mut *t;
        let slot = &*(tr.user_data as *const Slot);
        let set = slot.set.clone();
        let resubmit = match tr.status {
            ffi::TRANSFER_COMPLETED => {
                if tr.num_iso_packets > 0 {
                    let descs = std::slice::from_raw_parts(
                        tr.iso_packet_desc.as_ptr(),
                        tr.num_iso_packets as usize,
                    );
                    let payloads: SmallVec<[_; MAX_ISO_PACKETS as usize]> = descs
                        .iter()
                        .enumerate()
                        .map(|(i, d)| {
                            if d.status != 0 {
                                return Err(());
                            }
                            let off = i * slot.packet_size as usize;
                            let n = (d.actual_length as usize).min(slot.packet_size as usize);
                            Ok(slot.payload(off, n))
                        })
                        .collect();
                    set.sink.transfer_completed(&payloads);
                } else {
                    let n = tr.actual_length.max(0) as usize;
                    set.sink.transfer_completed(&[Ok(slot.payload(0, n))]);
                }
                true
            }
            ffi::TRANSFER_TIMED_OUT | ffi::TRANSFER_STALL | ffi::TRANSFER_OVERFLOW => true,
            _ => false,
        };
        let mut live = set.live.lock().unwrap();
        if resubmit && !set.cancelled.load(Ordering::SeqCst) && ffi::libusb_submit_transfer(t) == 0
        {
            return;
        }
        live.retain(|p| p.0 != t);
        let slot = Box::from_raw(tr.user_data as *mut Slot);
        ffi::libusb_free_transfer(t);
        drop(slot);
        set.changed.notify_all();
        drop(live);
        // This reference may be the set's last, and the set may hold the
        // last handle reference: hand it to the event thread (`Reaper`).
        let reaper = set.reaper.clone();
        reaper.lock().unwrap().push(set);
    }
}

// The final callback may run between pending() and taking the lock in
// wait_pending(). An empty set cannot make further progress.
fn should_wait(initial: usize, current: usize) -> bool {
    current > 0 && current == initial
}

impl Transfers for Set {
    fn cancel(&self) {
        let live = self.live.lock().unwrap();
        self.cancelled.store(true, Ordering::SeqCst);
        for p in live.iter() {
            unsafe { ffi::libusb_cancel_transfer(p.0) };
        }
    }
    fn pending(&self) -> usize {
        self.live.lock().unwrap().len()
    }
    fn wait_pending(&self, timeout: Duration) -> usize {
        let live = self.live.lock().unwrap();
        let n = live.len();
        let (live, _) = self
            .changed
            .wait_timeout_while(live, timeout, |l| should_wait(n, l.len()))
            .unwrap();
        live.len()
    }
}

struct Libusb;

/// Holds the context alive for as long as any device or handle refers to it.
struct CtxOwner(Arc<Ctx>);

impl Context for CtxOwner {
    fn devices(&self) -> UsbResult<Vec<Arc<dyn Device>>> {
        self.0.devices()
    }
}

impl Backend for Libusb {
    fn new_context(&self) -> UsbResult<Arc<dyn Context>> {
        let mut ctx = ptr::null_mut();
        let r = unsafe { ffi::libusb_init(&mut ctx) };
        if r != 0 {
            return Err(code(r));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let raw = Ptr(ctx);
        let flag = stop.clone();
        let reaper: Reaper = Arc::new(Mutex::new(Vec::new()));
        let finished = reaper.clone();
        let spawned = std::thread::Builder::new()
            .name("libuvcsrc-usb".into())
            .spawn(move || {
                let raw = raw;
                let tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 100_000,
                };
                while !flag.load(Ordering::SeqCst) {
                    unsafe {
                        ffi::libusb_handle_events_timeout_completed(raw.0, &tv, ptr::null_mut())
                    };
                    // Outside event handling now: dropping a set may close
                    // its handle, and the last handle may drop the context.
                    let done = std::mem::take(&mut *finished.lock().unwrap());
                    drop(done);
                }
            });
        let events = match spawned {
            Ok(t) => t,
            Err(_) => {
                unsafe { ffi::libusb_exit(ctx) };
                return Err(ERR_OTHER);
            }
        };
        let events_id = events.thread().id();
        let c = Arc::new(Ctx {
            ctx: Ptr(ctx),
            stop,
            events: Mutex::new(Some(events)),
            events_id,
            reaper,
        });
        Ok(Arc::new(CtxOwner(c)))
    }
}

/// The transport the element uses unless a test replaces it.
pub fn default_backend() -> Arc<dyn Backend> {
    Arc::new(Libusb)
}

#[cfg(test)]
mod tests {
    use super::should_wait;

    #[test]
    fn no_wait_if_last_transfer_finished_before_lock() {
        assert!(!should_wait(0, 0));
        assert!(should_wait(2, 2));
        assert!(!should_wait(2, 1));
        assert!(!should_wait(1, 0));
    }
}
