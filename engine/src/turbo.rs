//! Minimal libjpeg-turbo (TurboJPEG 3 API) binding: decode an MJPEG frame straight to a small
//! B,G,R image using the decoder's DCT scaling (1/2, 1/4, 1/8), which skips most of the work.
//! A 5 MP camera frame decoded at 1/8 costs about as much as a thumbnail.

use std::ffi::{CStr, c_char, c_int, c_void};

#[repr(C)]
#[derive(Clone, Copy)]
struct TjScalingFactor {
    num: c_int,
    denom: c_int,
}

const TJINIT_DECOMPRESS: c_int = 1;
const TJPARAM_JPEGWIDTH: c_int = 5;
const TJPARAM_JPEGHEIGHT: c_int = 6;
const TJPARAM_FASTUPSAMPLE: c_int = 9;
const TJPARAM_FASTDCT: c_int = 10;
const TJPF_BGR: c_int = 1;

#[link(name = "turbojpeg")]
unsafe extern "C" {
    fn tj3Init(init_type: c_int) -> *mut c_void;
    fn tj3Destroy(handle: *mut c_void);
    fn tj3GetErrorStr(handle: *mut c_void) -> *mut c_char;
    fn tj3Set(handle: *mut c_void, param: c_int, value: c_int) -> c_int;
    fn tj3Get(handle: *mut c_void, param: c_int) -> c_int;
    fn tj3DecompressHeader(handle: *mut c_void, buf: *const u8, size: usize) -> c_int;
    fn tj3SetScalingFactor(handle: *mut c_void, f: TjScalingFactor) -> c_int;
    fn tj3Decompress8(handle: *mut c_void, buf: *const u8, size: usize, dst: *mut u8, pitch: c_int, pf: c_int) -> c_int;
}

/// Largest power-of-two reduction (≤ 8) that keeps the width at least `min_w`.
pub fn scale_denom(width: u32, min_w: u32) -> u32 {
    let mut d = 1;
    while d < 8 && width / (d * 2) >= min_w {
        d *= 2;
    }
    d
}

pub struct Decoder {
    h: *mut c_void,
}

// SAFETY: a TurboJPEG handle may be used from any one thread at a time; Decoder is not Sync.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Option<Self> {
        // SAFETY: plain constructor; NULL on failure.
        let h = unsafe { tj3Init(TJINIT_DECOMPRESS) };
        if h.is_null() {
            return None;
        }
        // SAFETY: valid handle. Speed over accuracy: the result only feeds a face detector.
        unsafe {
            tj3Set(h, TJPARAM_FASTUPSAMPLE, 1);
            tj3Set(h, TJPARAM_FASTDCT, 1);
        }
        Some(Self { h })
    }

    fn err(&self) -> String {
        // SAFETY: returns a static or per-handle C string.
        unsafe { CStr::from_ptr(tj3GetErrorStr(self.h)).to_string_lossy().into_owned() }
    }

    /// Decodes `jpeg` reduced so the width stays ≥ `min_w`, into `bgr` (resized). Returns
    /// (width, height, reduction factor).
    pub fn decode_bgr(&mut self, jpeg: &[u8], min_w: u32, bgr: &mut Vec<u8>) -> Result<(u32, u32, u32), String> {
        // SAFETY: the buffer is valid for its length; the handle is ours.
        unsafe {
            if tj3DecompressHeader(self.h, jpeg.as_ptr(), jpeg.len()) != 0 {
                return Err(format!("JPEG header: {}", self.err()));
            }
            let (w, h) = (tj3Get(self.h, TJPARAM_JPEGWIDTH), tj3Get(self.h, TJPARAM_JPEGHEIGHT));
            if w <= 0 || h <= 0 {
                return Err("JPEG without a size".into());
            }
            let d = scale_denom(w as u32, min_w);
            if tj3SetScalingFactor(self.h, TjScalingFactor { num: 1, denom: d as c_int }) != 0 {
                return Err(format!("JPEG scaling: {}", self.err()));
            }
            // TJSCALED: ceil(dim / d).
            let (sw, sh) = ((w as u32).div_ceil(d), (h as u32).div_ceil(d));
            bgr.resize((sw * sh * 3) as usize, 0);
            if tj3Decompress8(self.h, jpeg.as_ptr(), jpeg.len(), bgr.as_mut_ptr(), (sw * 3) as c_int, TJPF_BGR) != 0 {
                return Err(format!("JPEG decode: {}", self.err()));
            }
            Ok((sw, sh, d))
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: handle created by tj3Init, destroyed once.
        unsafe { tj3Destroy(self.h) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduction_keeps_enough_width() {
        assert_eq!(scale_denom(2592, 300), 8);
        assert_eq!(scale_denom(1280, 300), 4);
        assert_eq!(scale_denom(640, 300), 2);
        assert_eq!(scale_denom(320, 300), 1);
        assert_eq!(scale_denom(8000, 10), 8);
    }

    #[test]
    fn garbage_is_an_error_not_a_crash() {
        let mut d = Decoder::new().unwrap();
        let mut out = Vec::new();
        assert!(d.decode_bgr(&[0xff, 0xd8, 0, 1, 2], 100, &mut out).is_err());
    }
}
