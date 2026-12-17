//! Minimal V4L2 FFI: only the structs and ioctls facelight needs (UVC ROI controls,
//! v4l2loopback output and its client-usage event). Layouts are checked against the kernel
//! headers (x86_64/aarch64, see the size tests at the bottom).

#![allow(non_camel_case_types)]

use std::io;
use std::os::fd::{AsRawFd, RawFd};

// ---------------------------------------------------------------- ioctl numbers (_IOC encoding)

const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((b'V' as u64) << 8) | nr
}

pub const VIDIOC_REQBUFS: u64 = ioc(IOC_READ | IOC_WRITE, 8, size_of::<v4l2_requestbuffers>());
pub const VIDIOC_QUERYBUF: u64 = ioc(IOC_READ | IOC_WRITE, 9, size_of::<v4l2_buffer>());
pub const VIDIOC_QBUF: u64 = ioc(IOC_READ | IOC_WRITE, 15, size_of::<v4l2_buffer>());
pub const VIDIOC_DQBUF: u64 = ioc(IOC_READ | IOC_WRITE, 17, size_of::<v4l2_buffer>());
pub const VIDIOC_STREAMON: u64 = ioc(IOC_WRITE, 18, size_of::<i32>());
pub const VIDIOC_STREAMOFF: u64 = ioc(IOC_WRITE, 19, size_of::<i32>());
pub const VIDIOC_QUERYCAP: u64 = ioc(IOC_READ, 0, size_of::<v4l2_capability>());
pub const VIDIOC_G_FMT: u64 = ioc(IOC_READ | IOC_WRITE, 4, size_of::<v4l2_format>());
pub const VIDIOC_S_FMT: u64 = ioc(IOC_READ | IOC_WRITE, 5, size_of::<v4l2_format>());
pub const VIDIOC_S_PARM: u64 = ioc(IOC_READ | IOC_WRITE, 22, size_of::<v4l2_streamparm>());
pub const VIDIOC_G_EXT_CTRLS: u64 = ioc(IOC_READ | IOC_WRITE, 71, size_of::<v4l2_ext_controls>());
pub const VIDIOC_S_EXT_CTRLS: u64 = ioc(IOC_READ | IOC_WRITE, 72, size_of::<v4l2_ext_controls>());
pub const VIDIOC_DQEVENT: u64 = ioc(IOC_READ, 89, size_of::<v4l2_event>());
pub const VIDIOC_SUBSCRIBE_EVENT: u64 = ioc(IOC_WRITE, 90, size_of::<v4l2_event_subscription>());
pub const VIDIOC_UNSUBSCRIBE_EVENT: u64 = ioc(IOC_WRITE, 91, size_of::<v4l2_event_subscription>());

// ---------------------------------------------------------------- constants

pub const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
pub const V4L2_FIELD_NONE: u32 = 1;
pub const V4L2_PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");
pub const V4L2_PIX_FMT_MJPEG: u32 = u32::from_le_bytes(*b"MJPG");
pub const V4L2_MEMORY_MMAP: u32 = 1;
pub const V4L2_BUF_FLAG_ERROR: u32 = 0x40;
pub const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
pub const V4L2_COLORSPACE_SMPTE170M: u32 = 1;
pub const V4L2_YCBCR_ENC_601: u32 = 1;
pub const V4L2_QUANTIZATION_LIM_RANGE: u32 = 2;
pub const V4L2_XFER_FUNC_709: u32 = 1;

pub const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x1;
pub const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x2;
pub const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

pub const V4L2_CTRL_WHICH_CUR_VAL: u32 = 0;
pub const V4L2_CTRL_WHICH_DEF_VAL: u32 = 0x0f00_0000;
pub const V4L2_CTRL_WHICH_MIN_VAL: u32 = 0x0f02_0000;
pub const V4L2_CTRL_WHICH_MAX_VAL: u32 = 0x0f03_0000;

const V4L2_CID_USER_UVC_BASE: u32 = 0x0098_0900 + 0x11e0;
pub const V4L2_CID_UVC_REGION_OF_INTEREST_RECT: u32 = V4L2_CID_USER_UVC_BASE + 1;
pub const V4L2_CID_UVC_REGION_OF_INTEREST_AUTO: u32 = V4L2_CID_USER_UVC_BASE + 2;
/// `exposure_dynamic_framerate`: 1 lets auto exposure lower the frame rate in dim light.
pub const V4L2_CID_EXPOSURE_AUTO_PRIORITY: u32 = 0x009a_0903;
/// Bit of `region_of_interest_auto_ctrls`: auto exposure meters on the ROI.
pub const V4L2_UVC_REGION_OF_INTEREST_AUTO_EXPOSURE: i32 = 1 << 0;

pub const V4L2_EVENT_SUB_FL_SEND_INITIAL: u32 = 1;
const V4L2_EVENT_PRIVATE_START: u32 = 0x0800_0000;
/// v4l2loopback (≥ 0.13; facelight requires 0.15): number of capture streams (0 or 1) changed.
pub const V4L2_EVENT_PRI_CLIENT_USAGE: u32 = V4L2_EVENT_PRIVATE_START + 0x08E0_0000 + 1;

// ---------------------------------------------------------------- structs

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct v4l2_rect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct v4l2_requestbuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
pub struct v4l2_buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: libc::timeval,
    pub timecode: [u32; 4],
    pub sequence: u32,
    pub memory: u32,
    /// Union; for MMAP the low 32 bits are `m.offset` (little-endian).
    pub m: u64,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: u32,
}

#[repr(C)]
pub struct v4l2_capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct v4l2_pix_format {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

#[repr(C)]
pub union v4l2_format_fmt {
    pub pix: v4l2_pix_format,
    pub raw_data: [u8; 200],
    /// Forces the 8-byte alignment the kernel union gets from pointer members.
    _align: [u64; 25],
}

#[repr(C)]
pub struct v4l2_format {
    pub type_: u32,
    pub fmt: v4l2_format_fmt,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_fract {
    pub numerator: u32,
    pub denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_outputparm {
    pub capability: u32,
    pub outputmode: u32,
    pub timeperframe: v4l2_fract,
    pub extendedmode: u32,
    pub writebuffers: u32,
    pub reserved: [u32; 4],
}

#[repr(C)]
pub union v4l2_streamparm_parm {
    pub output: v4l2_outputparm,
    pub raw_data: [u8; 200],
}

#[repr(C)]
pub struct v4l2_streamparm {
    pub type_: u32,
    pub parm: v4l2_streamparm_parm,
}

/// `struct v4l2_ext_control` is packed in the kernel headers (20 bytes).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct v4l2_ext_control {
    pub id: u32,
    pub size: u32,
    pub reserved2: [u32; 1],
    /// Union of `value` (s32), `value64` and pointers; we use it as raw 8 bytes.
    pub value_or_ptr: u64,
}

#[repr(C)]
pub struct v4l2_ext_controls {
    pub which: u32,
    pub count: u32,
    pub error_idx: u32,
    pub request_fd: i32,
    pub reserved: [u32; 1],
    pub controls: *mut v4l2_ext_control,
}

#[repr(C)]
#[derive(Default)]
pub struct v4l2_event_subscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

#[repr(C)]
pub struct v4l2_event {
    pub type_: u32,
    pub u: [u64; 8],
    pub pending: u32,
    pub sequence: u32,
    pub timestamp: libc::timespec,
    pub id: u32,
    pub reserved: [u32; 8],
}

// ---------------------------------------------------------------- helpers

pub fn zeroed<T>() -> T {
    // SAFETY: only used for the plain-old-data kernel structs above, for which all-zero is valid.
    unsafe { std::mem::zeroed() }
}

/// `ioctl` with EINTR retry.
///
/// # Safety
/// `arg` must point to the struct the request expects.
pub unsafe fn ioctl<T>(fd: RawFd, req: u64, arg: *mut T) -> io::Result<()> {
    loop {
        // SAFETY: forwarded from the caller.
        let r = unsafe { libc::ioctl(fd, req as _, arg) };
        if r >= 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub fn c_str(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

pub struct Capability {
    pub driver: String,
    pub card: String,
    /// Device caps (falls back to `capabilities` for old drivers).
    pub caps: u32,
}

pub fn query_cap(fd: &impl AsRawFd) -> io::Result<Capability> {
    let mut c: v4l2_capability = zeroed();
    // SAFETY: c is a v4l2_capability.
    unsafe { ioctl(fd.as_raw_fd(), VIDIOC_QUERYCAP, &mut c)? };
    let caps = if c.capabilities & V4L2_CAP_DEVICE_CAPS != 0 { c.device_caps } else { c.capabilities };
    Ok(Capability { driver: c_str(&c.driver), card: c_str(&c.card), caps })
}

/// Reads one control (`which` = CUR/DEF/MIN/MAX) of type rect.
pub fn get_rect(fd: RawFd, id: u32, which: u32) -> io::Result<v4l2_rect> {
    let mut r = v4l2_rect::default();
    let mut c = v4l2_ext_control {
        id,
        size: size_of::<v4l2_rect>() as u32,
        reserved2: [0],
        value_or_ptr: &mut r as *mut v4l2_rect as u64,
    };
    ext_ctrls(fd, VIDIOC_G_EXT_CTRLS, which, &mut c)?;
    Ok(r)
}

pub fn set_rect(fd: RawFd, id: u32, r: v4l2_rect) -> io::Result<()> {
    let mut r = r;
    let mut c = v4l2_ext_control {
        id,
        size: size_of::<v4l2_rect>() as u32,
        reserved2: [0],
        value_or_ptr: &mut r as *mut v4l2_rect as u64,
    };
    ext_ctrls(fd, VIDIOC_S_EXT_CTRLS, V4L2_CTRL_WHICH_CUR_VAL, &mut c)
}

pub fn get_int(fd: RawFd, id: u32, which: u32) -> io::Result<i32> {
    let mut c = v4l2_ext_control { id, size: 0, reserved2: [0], value_or_ptr: 0 };
    ext_ctrls(fd, VIDIOC_G_EXT_CTRLS, which, &mut c)?;
    // The s32 `value` member occupies the low 4 bytes of the union (little-endian targets).
    Ok({ c.value_or_ptr } as u32 as i32)
}

pub fn set_int(fd: RawFd, id: u32, v: i32) -> io::Result<()> {
    let mut c = v4l2_ext_control { id, size: 0, reserved2: [0], value_or_ptr: v as u32 as u64 };
    ext_ctrls(fd, VIDIOC_S_EXT_CTRLS, V4L2_CTRL_WHICH_CUR_VAL, &mut c)
}

fn ext_ctrls(fd: RawFd, req: u64, which: u32, c: &mut v4l2_ext_control) -> io::Result<()> {
    let mut cs = v4l2_ext_controls {
        which,
        count: 1,
        error_idx: 0,
        request_fd: 0,
        reserved: [0],
        controls: c as *mut v4l2_ext_control,
    };
    // SAFETY: cs points at one valid control whose payload pointer (if any) outlives the call.
    unsafe { ioctl(fd, req, &mut cs) }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values printed by a C program against linux/videodev2.h and linux/uvcvideo.h (x86_64).
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn layouts_match_kernel_headers() {
        assert_eq!(size_of::<v4l2_format>(), 208);
        assert_eq!(size_of::<v4l2_pix_format>(), 48);
        assert_eq!(std::mem::offset_of!(v4l2_format, fmt), 8);
        assert_eq!(size_of::<v4l2_streamparm>(), 204);
        assert_eq!(size_of::<v4l2_capability>(), 104);
        assert_eq!(size_of::<v4l2_event_subscription>(), 32);
        assert_eq!(size_of::<v4l2_event>(), 136);
        assert_eq!(std::mem::offset_of!(v4l2_event, pending), 72);
        assert_eq!(std::mem::offset_of!(v4l2_event, timestamp), 80);
        assert_eq!(size_of::<v4l2_ext_control>(), 20);
        assert_eq!(size_of::<v4l2_ext_controls>(), 32);
        assert_eq!(std::mem::offset_of!(v4l2_ext_controls, controls), 24);
        assert_eq!(size_of::<v4l2_rect>(), 16);
        assert_eq!(size_of::<v4l2_requestbuffers>(), 20);
        assert_eq!(size_of::<v4l2_buffer>(), 88);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, bytesused), 8);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, timestamp), 24);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, sequence), 56);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, memory), 60);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, m), 64);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, length), 72);
        assert_eq!(std::mem::offset_of!(v4l2_buffer, request_fd), 80);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn ioctl_numbers_match_kernel_headers() {
        assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
        assert_eq!(VIDIOC_S_FMT, 0xc0d0_5605);
        assert_eq!(VIDIOC_G_FMT, 0xc0d0_5604);
        assert_eq!(VIDIOC_S_PARM, 0xc0cc_5616);
        assert_eq!(VIDIOC_G_EXT_CTRLS, 0xc020_5647);
        assert_eq!(VIDIOC_S_EXT_CTRLS, 0xc020_5648);
        assert_eq!(VIDIOC_SUBSCRIBE_EVENT, 0x4020_565a);
        assert_eq!(VIDIOC_DQEVENT, 0x8088_5659);
        assert_eq!(VIDIOC_UNSUBSCRIBE_EVENT, 0x4020_565b);
        assert_eq!(VIDIOC_REQBUFS, 0xc014_5608);
        assert_eq!(VIDIOC_QUERYBUF, 0xc058_5609);
        assert_eq!(VIDIOC_QBUF, 0xc058_560f);
        assert_eq!(VIDIOC_DQBUF, 0xc058_5611);
        assert_eq!(VIDIOC_STREAMON, 0x4004_5612);
        assert_eq!(VIDIOC_STREAMOFF, 0x4004_5613);
        assert_eq!(V4L2_PIX_FMT_MJPEG, 0x4750_4a4d);
        assert_eq!(V4L2_CID_UVC_REGION_OF_INTEREST_RECT, 0x0098_1ae1);
        assert_eq!(V4L2_CID_UVC_REGION_OF_INTEREST_AUTO, 0x0098_1ae2);
        assert_eq!(V4L2_PIX_FMT_YUYV, 0x5659_5559);
        assert_eq!(V4L2_EVENT_PRI_CLIENT_USAGE, 0x10e0_0001);
    }
}
