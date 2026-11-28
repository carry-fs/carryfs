//! The usbfs descriptor that Android's `UsbDeviceConnection` opens, driven
//! with the same ioctls libusb uses on Android.

use std::io;
use std::os::fd::RawFd;
use std::ptr;
use std::time::{Duration, Instant};

use crate::scsi::{Endpoint, Transport};

/// linux/usbdevice_fs.h `struct usbdevfs_urb`, without isochronous packets.
#[repr(C)]
pub(crate) struct Urb {
    kind: u8,
    endpoint: u8,
    status: libc::c_int,
    flags: libc::c_uint,
    buffer: *mut libc::c_void,
    buffer_length: libc::c_int,
    actual_length: libc::c_int,
    start_frame: libc::c_int,
    stream_id: libc::c_uint,
    error_count: libc::c_int,
    signr: libc::c_uint,
    usercontext: *mut libc::c_void,
}

#[repr(C)]
struct ControlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout_ms: u32,
    data: *mut libc::c_void,
}

// linux/usbdevice_fs.h
const fn ioc(direction: u32, number: u32, size: usize) -> u32 {
    (direction << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | number
}
const USBDEVFS_CONTROL: u32 = ioc(3, 0, size_of::<ControlTransfer>());
const USBDEVFS_SUBMITURB: u32 = ioc(2, 10, size_of::<Urb>());
const USBDEVFS_DISCARDURB: u32 = ioc(0, 11, 0);
const USBDEVFS_REAPURB: u32 = ioc(1, 12, size_of::<*mut Urb>());
const USBDEVFS_REAPURBNDELAY: u32 = ioc(1, 13, size_of::<*mut Urb>());
const URB_TYPE_BULK: u8 = 3;
const USBDEVFS_SETINTERFACE: u32 = ioc(2, 4, 2 * size_of::<libc::c_uint>());
const USBDEVFS_ALLOC_STREAMS: u32 = ioc(2, 28, 2 * size_of::<libc::c_uint>());

impl Urb {
    /// A bulk URB on `stream`, 0 for an endpoint without streams.
    pub(crate) fn bulk(
        endpoint: u8,
        buffer: *mut libc::c_void,
        len: usize,
        stream: u32,
    ) -> io::Result<Self> {
        Ok(Self {
            kind: URB_TYPE_BULK,
            endpoint,
            status: 0,
            flags: 0,
            buffer,
            buffer_length: libc::c_int::try_from(len).map_err(io::Error::other)?,
            actual_length: 0,
            start_frame: 0,
            stream_id: stream,
            error_count: 0,
            signr: 0,
            usercontext: ptr::null_mut(),
        })
    }

    /// Bytes moved by a reaped URB, or its error.
    pub(crate) fn result(&self) -> io::Result<usize> {
        if self.status < 0 {
            return Err(io::Error::from_raw_os_error(-self.status));
        }
        Ok(self.actual_length as usize)
    }
}

/// Submit `urb`.
///
/// # Safety
/// `urb` and its buffer must stay alive and unmoved until it is reaped.
pub(crate) unsafe fn submit(fd: RawFd, urb: *mut Urb) -> io::Result<()> {
    // SAFETY: the caller keeps `urb` and its buffer alive until it is reaped.
    if unsafe { libc::ioctl(fd, USBDEVFS_SUBMITURB as _, urb) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The next completed URB, waiting until `deadline`.
pub(crate) fn reap(fd: RawFd, deadline: Instant) -> io::Result<*mut Urb> {
    loop {
        let mut reaped: *mut Urb = ptr::null_mut();
        // SAFETY: REAPURBNDELAY writes a submitted URB's address into `reaped`.
        if unsafe { libc::ioctl(fd, USBDEVFS_REAPURBNDELAY as _, &mut reaped) } == 0 {
            return Ok(reaped);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EAGAIN) {
            return Err(error);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
        }
        let mut ready = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid pollfd. usbfs reports POLLOUT once a URB completes.
        unsafe { libc::poll(&mut ready, 1, left.as_millis().max(1) as libc::c_int) };
    }
}

/// Ask the kernel to cancel `urb`; it still has to be reaped.
///
/// # Safety
/// `urb` must have been submitted on `fd`.
pub(crate) unsafe fn discard(fd: RawFd, urb: *mut Urb) {
    // SAFETY: the caller submitted `urb` on `fd`. A URB that already completed
    // fails with EINVAL and is reaped like any other.
    unsafe { libc::ioctl(fd, USBDEVFS_DISCARDURB as _, urb) };
}

/// Cancel URBs not yet reaped, and reap them, so their buffers can be freed.
pub(crate) fn cancel(fd: RawFd, pending: &[*mut Urb]) {
    for &urb in pending {
        // SAFETY: every pending URB was submitted on `fd`.
        unsafe { discard(fd, urb) };
    }
    for _ in pending {
        let mut reaped: *mut Urb = ptr::null_mut();
        // SAFETY: REAPURB writes a submitted URB's address into `reaped`.
        while unsafe { libc::ioctl(fd, USBDEVFS_REAPURB as _, &mut reaped) } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
}

/// Select an alternate setting of a claimed interface.
pub(crate) fn set_interface(fd: RawFd, interface: u8, alt: u8) -> io::Result<()> {
    let mut setting = [libc::c_uint::from(interface), libc::c_uint::from(alt)];
    // SAFETY: usbdevfs_setinterface is two unsigned ints.
    if unsafe { libc::ioctl(fd, USBDEVFS_SETINTERFACE as _, setting.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Allocate up to `streams` bulk streams on `endpoints`; returns how many the host granted.
pub(crate) fn alloc_streams(fd: RawFd, streams: u32, endpoints: [u8; 3]) -> io::Result<u32> {
    #[repr(C)]
    struct Streams {
        num_streams: libc::c_uint,
        num_eps: libc::c_uint,
        eps: [u8; 3],
    }
    let mut request = Streams {
        num_streams: streams,
        num_eps: 3,
        eps: endpoints,
    };
    // SAFETY: usbdevfs_streams with its endpoint array inline.
    let granted = unsafe { libc::ioctl(fd, USBDEVFS_ALLOC_STREAMS as _, &mut request) };
    if granted < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(granted as u32)
}
const USBDEVFS_CLEAR_HALT: u32 = ioc(2, 21, size_of::<libc::c_uint>());
const USBDEVFS_RESET: u32 = ioc(0, 20, 0);

/// Reset the whole device. The kernel then re-probes it as if it were replugged.
pub fn reset_device(fd: RawFd) -> io::Result<()> {
    // SAFETY: USBDEVFS_RESET takes no argument.
    if unsafe { libc::ioctl(fd, USBDEVFS_RESET as _) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ponytail: one timeout for every transfer; a slow SYNCHRONIZE CACHE needs the headroom.
pub(crate) const TIMEOUT_MS: u32 = 20_000;
const FALLBACK_READ_BYTES: usize = 16 << 10;

/// A claimed mass-storage interface. The descriptor stays owned by the
/// Kotlin `UsbDeviceConnection`, which must outlive this value.
pub struct Usbfs {
    fd: RawFd,
    interface: u16,
    endpoint_in: u8,
    endpoint_out: u8,
    bulk_in_limit: usize,
}

impl Usbfs {
    pub fn new(fd: RawFd, interface: u16, endpoint_in: u8, endpoint_out: u8) -> Self {
        Self {
            fd,
            interface,
            endpoint_in,
            endpoint_out,
            bulk_in_limit: usize::MAX,
        }
    }

    /// One bulk transfer, submitted as an asynchronous URB and awaited. Unlike
    /// USBDEVFS_BULK, which copies through one contiguous kernel buffer, the
    /// kernel splits a large URB into 16 KiB pieces when the host controller
    /// takes scatter-gather lists, so large transfers survive fragmented memory.
    fn bulk(&self, endpoint: u8, data: *mut libc::c_void, len: usize) -> io::Result<usize> {
        let mut urb = Urb::bulk(endpoint, data, len, 0)?;
        let urb_ptr: *mut Urb = &mut urb;
        // SAFETY: `urb` and the `len` bytes at `data` stay alive and unmoved
        // until the URB is reaped below. For an OUT endpoint the kernel only reads them.
        unsafe { submit(self.fd, urb_ptr)? };
        let deadline = Instant::now() + Duration::from_millis(TIMEOUT_MS.into());
        if let Err(error) = reap(self.fd, deadline) {
            cancel(self.fd, &[urb_ptr]);
            return Err(error);
        }
        urb.result()
    }

    fn ioctl<T>(&self, request: u32, argument: &mut T) -> io::Result<()> {
        // SAFETY: callers pass the argument type the request declares.
        if unsafe { libc::ioctl(self.fd, request as _, argument as *mut T) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Transport for Usbfs {
    fn bulk_out(&mut self, data: &[u8]) -> io::Result<usize> {
        self.bulk(
            self.endpoint_out,
            data.as_ptr().cast_mut().cast(),
            data.len(),
        )
    }

    fn bulk_in(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let mut limit = self.bulk_in_limit;
        let result = read_bulk(data, &mut limit, |chunk| {
            self.bulk(self.endpoint_in, chunk.as_mut_ptr().cast(), chunk.len())
        });
        self.bulk_in_limit = limit;
        result
    }

    fn clear_halt(&mut self, endpoint: Endpoint) -> io::Result<()> {
        let mut address: libc::c_uint = match endpoint {
            Endpoint::In => self.endpoint_in,
            Endpoint::Out => self.endpoint_out,
        }
        .into();
        self.ioctl(USBDEVFS_CLEAR_HALT, &mut address)
    }

    fn reset(&mut self) -> io::Result<()> {
        let mut request = ControlTransfer {
            request_type: 0x21,
            request: 0xff,
            value: 0,
            index: self.interface,
            length: 0,
            timeout_ms: TIMEOUT_MS,
            data: ptr::null_mut(),
        };
        self.ioctl(USBDEVFS_CONTROL, &mut request)
    }
}

fn read_bulk(
    data: &mut [u8],
    limit: &mut usize,
    mut transfer: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<usize> {
    let mut moved = 0;
    loop {
        let len = (data.len() - moved).min(*limit);
        match transfer(&mut data[moved..moved + len]) {
            Ok(read) => {
                moved += read;
                if read < len || moved == data.len() {
                    return Ok(moved);
                }
            }
            // usbfs reports ENOMEM before submission, so no packet was consumed.
            Err(error)
                if error.raw_os_error() == Some(libc::ENOMEM) && len > FALLBACK_READ_BYTES =>
            {
                crate::bridge::log("USB read could not get kernel memory; reading 16 KiB pieces");
                *limit = FALLBACK_READ_BYTES;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_failure_retries_the_same_bytes_in_smaller_transfers() {
        let mut data = [0; 4 * FALLBACK_READ_BYTES];
        let mut limit = usize::MAX;
        let mut calls = Vec::new();
        let mut next = 1;
        let read = read_bulk(&mut data, &mut limit, |chunk| {
            calls.push(chunk.len());
            if chunk.len() > FALLBACK_READ_BYTES {
                return Err(io::Error::from_raw_os_error(libc::ENOMEM));
            }
            chunk.fill(next);
            next += 1;
            Ok(chunk.len())
        })
        .unwrap();
        assert_eq!(limit, FALLBACK_READ_BYTES);
        assert_eq!(read, data.len());
        assert_eq!(calls, [data.len(), limit, limit, limit, limit]);
        for (index, chunk) in data.chunks_exact(limit).enumerate() {
            assert!(chunk.iter().all(|&byte| byte == index as u8 + 1));
        }
    }

    #[test]
    fn short_transfer_ends_the_data_phase() {
        let mut data = [0; 3 * FALLBACK_READ_BYTES];
        let mut limit = FALLBACK_READ_BYTES;
        let mut calls = 0;
        let read = read_bulk(&mut data, &mut limit, |chunk| {
            calls += 1;
            assert_eq!(chunk.len(), FALLBACK_READ_BYTES);
            assert!(calls <= 2);
            Ok(if calls == 1 { chunk.len() } else { 7 })
        })
        .unwrap();
        assert_eq!(read, FALLBACK_READ_BYTES + 7);
    }
}
