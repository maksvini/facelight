//! Direct V4L2 capture (mmap streaming), the default capture backend.
//!
//! Why not PipeWire: on the target system (PipeWire 1.6.12, UVC MJPEG camera) every PipeWire
//! video consumer — upstream autoframe, `gst-launch pipewiresrc` — fails buffer negotiation with
//! "mix use buffers failed: -22". Reading the camera directly is also one hop shorter, and we open
//! the node for the ROI controls anyway. The fd is polled from the PipeWire main loop (no thread).

use crate::camera::InFormat;
use crate::v4l2sys::{self as sys};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

const BUFFERS: u32 = 4;

struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

pub struct V4l2Capture {
    fd: OwnedFd,
    maps: Vec<Mapping>,
    pub path: PathBuf,
    pub format: InFormat,
    pub width: u32,
    pub height: u32,
    /// Bytes per row (raw formats).
    pub stride: u32,
}

/// A dequeued buffer; give it back with [`V4l2Capture::requeue`].
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub index: u32,
    pub bytesused: u32,
}

impl V4l2Capture {
    /// Opens `path`, picks MJPEG (else YUYV) at about `w`×`h`, `fps`, and starts streaming.
    pub fn open(path: &Path, w: u32, h: u32, fps: u32) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let fd: OwnedFd = f.into();
        let raw = fd.as_raw_fd();
        let cap = sys::query_cap(&fd)?;
        if cap.caps & sys::V4L2_CAP_VIDEO_CAPTURE == 0 || cap.caps & sys::V4L2_CAP_STREAMING == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} cannot stream video", path.display())));
        }
        if cap.driver == "v4l2 loopback" {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is a loopback device", path.display())));
        }

        let mut chosen = None;
        for (fourcc, format) in [(sys::V4L2_PIX_FMT_MJPEG, InFormat::Mjpg), (sys::V4L2_PIX_FMT_YUYV, InFormat::Yuy2)] {
            let mut fmt: sys::v4l2_format = sys::zeroed();
            fmt.type_ = sys::V4L2_BUF_TYPE_VIDEO_CAPTURE;
            fmt.fmt.pix = sys::v4l2_pix_format {
                width: w,
                height: h,
                pixelformat: fourcc,
                field: sys::V4L2_FIELD_NONE,
                ..Default::default()
            };
            // SAFETY: fmt is a v4l2_format.
            unsafe { sys::ioctl(raw, sys::VIDIOC_S_FMT, &mut fmt)? };
            // SAFETY: the driver filled in `pix`.
            let got = unsafe { fmt.fmt.pix };
            if got.pixelformat == fourcc && got.width % 2 == 0 && got.height % 2 == 0 {
                chosen = Some((format, got));
                break;
            }
        }
        let Some((format, pix)) = chosen else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "camera offers neither MJPEG nor YUYV"));
        };

        let mut parm: sys::v4l2_streamparm = sys::zeroed();
        parm.type_ = sys::V4L2_BUF_TYPE_VIDEO_CAPTURE;
        // The capture and output parm layouts start the same way (capability, mode, timeperframe).
        parm.parm.output = sys::v4l2_outputparm {
            timeperframe: sys::v4l2_fract { numerator: 1, denominator: fps.max(1) },
            ..Default::default()
        };
        // SAFETY: parm is a v4l2_streamparm. Best effort.
        let _ = unsafe { sys::ioctl(raw, sys::VIDIOC_S_PARM, &mut parm) };

        let mut req = sys::v4l2_requestbuffers {
            count: BUFFERS,
            type_: sys::V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: sys::V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        // SAFETY: req is a v4l2_requestbuffers.
        unsafe { sys::ioctl(raw, sys::VIDIOC_REQBUFS, &mut req)? };
        if req.count < 2 {
            return Err(io::Error::other("camera gave fewer than 2 buffers"));
        }
        let mut me = Self {
            fd,
            maps: Vec::new(),
            path: path.to_owned(),
            format,
            width: pix.width,
            height: pix.height,
            stride: pix.bytesperline,
        };
        for i in 0..req.count {
            let mut b = buffer(i);
            // SAFETY: b is a v4l2_buffer.
            unsafe { sys::ioctl(raw, sys::VIDIOC_QUERYBUF, &mut b)? };
            // SAFETY: mapping a driver buffer at the offset it reported.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    b.length as usize,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    raw,
                    (b.m as u32) as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            me.maps.push(Mapping { ptr, len: b.length as usize });
            // SAFETY: b is a v4l2_buffer.
            unsafe { sys::ioctl(raw, sys::VIDIOC_QBUF, &mut b)? };
        }
        let mut t = sys::V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
        // SAFETY: STREAMON takes a pointer to the buffer type.
        unsafe { sys::ioctl(raw, sys::VIDIOC_STREAMON, &mut t)? };
        Ok(me)
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// The newest finished frame, if any (older ones are returned to the driver).
    /// `Err` means the camera is gone or broken (EIO, ENODEV...).
    pub fn dequeue_latest(&mut self) -> io::Result<Option<Frame>> {
        let mut newest: Option<Frame> = None;
        loop {
            let mut b = buffer(0);
            // SAFETY: b is a v4l2_buffer; the fd is non-blocking.
            match unsafe { sys::ioctl(self.fd.as_raw_fd(), sys::VIDIOC_DQBUF, &mut b) } {
                Ok(()) => {
                    if let Some(old) = newest.take() {
                        self.requeue(old)?;
                    }
                    if b.flags & sys::V4L2_BUF_FLAG_ERROR != 0 || b.bytesused == 0 {
                        self.requeue(Frame { index: b.index, bytesused: 0 })?;
                    } else {
                        newest = Some(Frame { index: b.index, bytesused: b.bytesused });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(newest),
                Err(e) => {
                    if let Some(old) = newest {
                        let _ = self.requeue(old);
                    }
                    return Err(e);
                }
            }
        }
    }

    pub fn data(&self, f: Frame) -> &[u8] {
        let m = &self.maps[f.index as usize];
        // SAFETY: the mapping is valid for `len` bytes while self lives; the driver doesn't write
        // into a buffer until it is queued again.
        unsafe { std::slice::from_raw_parts(m.ptr as *const u8, (f.bytesused as usize).min(m.len)) }
    }

    pub fn requeue(&mut self, f: Frame) -> io::Result<()> {
        let mut b = buffer(f.index);
        // SAFETY: b is a v4l2_buffer.
        unsafe { sys::ioctl(self.fd.as_raw_fd(), sys::VIDIOC_QBUF, &mut b) }
    }
}

fn buffer(index: u32) -> sys::v4l2_buffer {
    let mut b: sys::v4l2_buffer = sys::zeroed();
    b.index = index;
    b.type_ = sys::V4L2_BUF_TYPE_VIDEO_CAPTURE;
    b.memory = sys::V4L2_MEMORY_MMAP;
    b
}

impl Drop for V4l2Capture {
    fn drop(&mut self) {
        let mut t = sys::V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
        // SAFETY: STREAMOFF takes a pointer to the buffer type.
        let _ = unsafe { sys::ioctl(self.fd.as_raw_fd(), sys::VIDIOC_STREAMOFF, &mut t) };
        for m in self.maps.drain(..) {
            // SAFETY: unmapping what we mapped.
            unsafe { libc::munmap(m.ptr, m.len) };
        }
        // Closing the fd frees the buffers and releases the camera.
    }
}
