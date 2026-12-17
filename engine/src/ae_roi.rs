//! Hardware auto-exposure metered on the face.
//!
//! UVC cameras that implement the "Region of Interest" control meter their auto exposure on a
//! rectangle given in **sensor** coordinates. We move that rectangle onto the (smoothed) face, so
//! the face is exposed correctly *before* the camera compresses the frame to MJPEG — the main part
//! of the "looks like a Mac" result. Digital relighting only cleans up the rest.
//!
//! Layers:
//!  * [`SensorMap`] — capture-frame pixels → sensor pixels (with clipping), pure and tested;
//!  * [`RoiController`] — when to write what (deadzone, rate limit, face-loss hold), pure and tested;
//!  * [`RoiControls`] — the write side, a trait so tests can use a mock;
//!  * [`HwAe`] — runs the writes on a small worker thread (UVC control transfers take
//!    milliseconds) and **always** puts the full-sensor default back on stop, drop or panic.

use crate::v4l2sys::{self as sys, v4l2_rect};
use crate::yunet::Face;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

pub type SensorRect = v4l2_rect;

/// Rectangle in capture-frame pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl FrameRect {
    fn centre(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    fn scaled(&self, k: f32) -> FrameRect {
        let (cx, cy) = self.centre();
        let (w, h) = (self.w * k, self.h * k);
        FrameRect { x: cx - w / 2.0, y: cy - h / 2.0, w, h }
    }
}

// ------------------------------------------------------------------------ frame → sensor

/// How the camera derives the capture frame from the sensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum MapMode {
    /// Scale to fit, crop the excess of the other axis symmetrically (typical: 16:9 from a 4:3 sensor).
    CenterCrop,
    /// The frame covers the whole sensor, each axis scaled independently.
    Stretch,
}

#[derive(Clone, Copy, Debug)]
pub struct SensorMap {
    /// Full sensor rectangle (the control's default value on the cameras we know).
    pub bounds: SensorRect,
    /// Smallest rectangle the camera accepts.
    pub min_w: u32,
    pub min_h: u32,
    pub mode: MapMode,
    /// Manual correction, applied after the model: shift in sensor pixels...
    pub offset_x: f32,
    pub offset_y: f32,
    /// ...and scale around the sensor centre (1 = none).
    pub scale: f32,
}

impl SensorMap {
    pub fn new(bounds: SensorRect, mode: MapMode) -> Self {
        Self { bounds, min_w: 16, min_h: 16, mode, offset_x: 0.0, offset_y: 0.0, scale: 1.0 }
    }

    /// Maps a point of a `fw`×`fh` capture frame to sensor coordinates (unclipped).
    pub fn point(&self, fw: f32, fh: f32, x: f32, y: f32) -> (f32, f32) {
        let (sw, sh) = (self.bounds.width as f32, self.bounds.height as f32);
        let (sx, sy, ox, oy) = match self.mode {
            MapMode::CenterCrop => {
                let s = (sw / fw).min(sh / fh);
                (s, s, (sw - fw * s) / 2.0, (sh - fh * s) / 2.0)
            }
            MapMode::Stretch => (sw / fw, sh / fh, 0.0, 0.0),
        };
        let (cx, cy) = (sw / 2.0, sh / 2.0);
        let px = cx + (ox + x * sx - cx) * self.scale + self.offset_x;
        let py = cy + (oy + y * sy - cy) * self.scale + self.offset_y;
        (self.bounds.left as f32 + px, self.bounds.top as f32 + py)
    }

    /// Maps a frame rectangle to a sensor rectangle that the camera will accept: at least the
    /// minimum size, at most the sensor, shifted (not shrunk) to stay inside it.
    pub fn map(&self, fw: f32, fh: f32, r: FrameRect) -> SensorRect {
        let (x0, y0) = self.point(fw, fh, r.x, r.y);
        let (x1, y1) = self.point(fw, fh, r.x + r.w, r.y + r.h);
        self.clip(x0, y0, x1, y1)
    }

    fn clip(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> SensorRect {
        let b = self.bounds;
        let fit = |a0: f32, a1: f32, lo: i32, size: u32, min: u32| -> (i32, u32) {
            let len = ((a1 - a0).round().max(0.0) as u32).clamp(min.min(size), size);
            let centre = (a0 + a1) / 2.0;
            let start = (centre - len as f32 / 2.0).round() as i64;
            let start = start.clamp(lo as i64, lo as i64 + (size - len) as i64);
            (start as i32, len)
        };
        let (left, width) = fit(x0, x1, b.left, b.width, self.min_w);
        let (top, height) = fit(y0, y1, b.top, b.height, self.min_h);
        SensorRect { left, top, width, height }
    }
}

// ------------------------------------------------------------------------ controller

#[derive(Clone, Copy, Debug)]
pub struct RoiParams {
    /// The metering window is the face box scaled by this (includes some hair/neck).
    pub expand: f32,
    /// Highest write rate, Hz.
    pub max_hz: f32,
    /// Rewrite only if the centre moved more than this fraction of the sensor width...
    pub deadzone_pos: f32,
    /// ...or the size changed by more than this fraction.
    pub deadzone_size: f32,
    /// After losing the face, keep metering on it this long (s) before the idle window.
    pub hold_s: f32,
    /// Idle window (no face): centred, this fraction of the frame width and height.
    pub idle_w: f32,
    pub idle_h: f32,
    /// Smoothing time constant of the face box (s).
    pub smooth_tau: f32,
}

impl Default for RoiParams {
    fn default() -> Self {
        Self {
            expand: 1.35,
            max_hz: 3.0,
            deadzone_pos: 0.05,
            deadzone_size: 0.15,
            hold_s: 1.5,
            idle_w: 0.5,
            idle_h: 0.6,
            smooth_tau: 0.3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aim {
    Face,
    Idle,
}

pub struct RoiController {
    p: RoiParams,
    map: SensorMap,
    fw: f32,
    fh: f32,
    face: Option<FrameRect>,
    last_face_t: f64,
    last_write_t: f64,
    written: Option<(SensorRect, Aim)>,
}

impl RoiController {
    pub fn new(p: RoiParams, map: SensorMap, frame_w: u32, frame_h: u32) -> Self {
        Self {
            p,
            map,
            fw: frame_w as f32,
            fh: frame_h as f32,
            face: None,
            last_face_t: f64::NEG_INFINITY,
            last_write_t: f64::NEG_INFINITY,
            written: None,
        }
    }

    pub fn full(&self) -> SensorRect {
        self.map.bounds
    }

    /// The camera mode changed (control mode follows whatever the app picked).
    pub fn set_frame(&mut self, frame_w: u32, frame_h: u32) {
        let (w, h) = (frame_w as f32, frame_h as f32);
        if (w, h) != (self.fw, self.fh) {
            self.fw = w;
            self.fh = h;
            self.face = None;
            self.written = None; // rewrite on the next poll
        }
    }
    pub fn written(&self) -> Option<(SensorRect, Aim)> {
        self.written
    }

    /// A detection result (empty = no face this time). Faces are in capture-frame pixels.
    pub fn on_faces(&mut self, faces: &[Face], t: f64) {
        // Union of the main faces (ignore much smaller ones: posters, people far behind).
        let big = faces.iter().map(|f| f.h).fold(0.0, f32::max);
        if big <= 0.0 {
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for f in faces.iter().filter(|f| f.h >= big * 0.5) {
            x0 = x0.min(f.x);
            y0 = y0.min(f.y);
            x1 = x1.max(f.x + f.w);
            y1 = y1.max(f.y + f.h);
        }
        let m = FrameRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
        let gap = t - self.last_face_t;
        self.face = Some(match self.face {
            Some(s) if gap <= self.p.hold_s as f64 => {
                let a = 1.0 - (-(gap.max(0.0) as f32) / self.p.smooth_tau.max(1e-3)).exp();
                FrameRect {
                    x: s.x + a * (m.x - s.x),
                    y: s.y + a * (m.y - s.y),
                    w: s.w + a * (m.w - s.w),
                    h: s.h + a * (m.h - s.h),
                }
            }
            _ => m,
        });
        self.last_face_t = t;
    }

    /// What the camera should meter on now.
    pub fn desired(&self, t: f64) -> (SensorRect, Aim) {
        match self.face {
            Some(f) if t - self.last_face_t <= self.p.hold_s as f64 => {
                (self.map.map(self.fw, self.fh, f.scaled(self.p.expand)), Aim::Face)
            }
            _ => {
                let (w, h) = (self.fw * self.p.idle_w, self.fh * self.p.idle_h);
                let r = FrameRect { x: (self.fw - w) / 2.0, y: (self.fh - h) / 2.0, w, h };
                (self.map.map(self.fw, self.fh, r), Aim::Idle)
            }
        }
    }

    /// Returns a rectangle to write now, if any (and records it as written).
    pub fn poll(&mut self, t: f64) -> Option<SensorRect> {
        if t - self.last_write_t < 1.0 / self.p.max_hz.max(0.01) as f64 {
            return None;
        }
        let (want, aim) = self.desired(t);
        let changed = match self.written {
            None => true,
            Some((_, a)) if a != aim => true,
            Some((cur, _)) => self.outside_deadzone(cur, want),
        };
        if !changed {
            return None;
        }
        self.written = Some((want, aim));
        self.last_write_t = t;
        Some(want)
    }

    fn outside_deadzone(&self, a: SensorRect, b: SensorRect) -> bool {
        let c = |r: SensorRect| (r.left as f32 + r.width as f32 / 2.0, r.top as f32 + r.height as f32 / 2.0);
        let ((ax, ay), (bx, by)) = (c(a), c(b));
        let lim = self.p.deadzone_pos * self.map.bounds.width as f32;
        let size = |p: u32, q: u32| (p.max(1) as f32 / q.max(1) as f32).ln().abs() > (1.0 + self.p.deadzone_size).ln();
        (ax - bx).abs() > lim || (ay - by).abs() > lim || size(a.width, b.width) || size(a.height, b.height)
    }
}

// ------------------------------------------------------------------------ write side

/// Writes the ROI controls. Implemented by the real V4L2 device and by test mocks.
pub trait RoiControls: Send {
    /// Make auto exposure meter on the ROI.
    fn enable(&mut self) -> io::Result<()>;
    fn set_roi(&mut self, r: SensorRect) -> io::Result<()>;
    /// Put back the full-sensor default rectangle and the default auto-controls bitmask.
    fn restore(&mut self) -> io::Result<()>;
}

/// What the camera reports about its ROI control.
#[derive(Clone, Debug)]
pub struct RoiCaps {
    /// Driver default. NB: UVC reports it for the last committed mode, e.g. (0,243)/2592x1458 —
    /// the 16:9 area — while streaming 720p; exactly the area the capture frame covers.
    pub default: SensorRect,
    /// What we put back when done: the value found before we touched the camera if it covers
    /// the default (e.g. the factory full sensor (0,0)/2596x1948), else the default.
    pub restore: SensorRect,
    pub min: Option<SensorRect>,
    pub max: Option<SensorRect>,
    /// `region_of_interest_auto_ctrls` to put back: the mask found before we touched it.
    pub auto_restore: i32,
    /// Other controls set for the session (e.g. the frame-rate lock) and their values to put back.
    pub ctrls: Vec<CtrlLock>,
}

/// An integer control set for the session (`value`) and put back afterwards (`restore`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CtrlLock {
    pub id: u32,
    pub value: i32,
    pub restore: i32,
}

/// What an earlier run recorded (see [`record_active_device`]): the ROI rectangle and the other
/// controls' values found before that run touched them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    pub rect: Option<SensorRect>,
    pub auto: Option<i32>,
    pub ctrls: Vec<(u32, i32)>,
}

/// Which controls to set and what to put back. `wanted`: (id, value) to set for the session;
/// `recorded`: values left in the record of a crashed run (they win over the current value, which
/// may still be ours); `current`: reads a control (None = the camera has no such control).
/// Controls only in `recorded` are restored without being set.
pub fn plan_locks(wanted: &[(u32, i32)], recorded: &[(u32, i32)], current: impl Fn(u32) -> Option<i32>) -> Vec<CtrlLock> {
    let mut out: Vec<CtrlLock> = Vec::new();
    let ids = wanted.iter().map(|w| w.0).chain(recorded.iter().map(|r| r.0));
    for id in ids {
        if out.iter().any(|l| l.id == id) {
            continue;
        }
        let rec = recorded.iter().find(|r| r.0 == id).map(|r| r.1);
        // A recorded value is restored even if the control cannot be read right now (EIO...):
        // dropping it would leave the camera as we set it.
        let Some(restore) = rec.or_else(|| current(id)) else { continue };
        let value = wanted.iter().find(|w| w.0 == id).map(|w| w.1).unwrap_or(restore);
        out.push(CtrlLock { id, value, restore });
    }
    out
}

impl RoiCaps {
    /// The sensor as the ROI sees it: the default rectangle (full sensor on UVC cameras).
    pub fn sensor_map(&self, mode: MapMode) -> SensorMap {
        let mut m = SensorMap::new(self.default, mode);
        if let Some(min) = self.min {
            m.min_w = min.width.max(1);
            m.min_h = min.height.max(1);
        }
        m
    }
}

/// UVC camera node opened for controls only (never for streaming).
pub struct V4l2RoiDevice {
    fd: OwnedFd,
    pub path: PathBuf,
    pub caps: RoiCaps,
}

/// True if `outer` covers `inner`.
pub fn covers(outer: SensorRect, inner: SensorRect) -> bool {
    let end = |p: i32, l: u32| p as i64 + l as i64;
    outer.left <= inner.left
        && outer.top <= inner.top
        && end(outer.left, outer.width) >= end(inner.left, inner.width)
        && end(outer.top, outer.height) >= end(inner.top, inner.height)
}

/// Rectangle to restore: the one recorded before an earlier run touched the camera, else the
/// current one (we have not written anything yet: a record is always made before the first write).
pub fn restore_target(found: Option<SensorRect>, current: SensorRect) -> SensorRect {
    found.unwrap_or(current)
}

impl V4l2RoiDevice {
    /// `found`: what to put back if known from an earlier, crashed run. `locks`: other controls
    /// (id, value) to hold for the session, e.g. the frame-rate lock; missing ones are skipped.
    pub fn open(path: &Path, found: &Recorded, locks: &[(u32, i32)]) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let fd: OwnedFd = f.into();
        let cap = sys::query_cap(&fd)?;
        if cap.caps & sys::V4L2_CAP_VIDEO_CAPTURE == 0 || cap.driver == "v4l2 loopback" {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a camera", path.display())));
        }
        let raw = fd.as_raw_fd();
        let id = sys::V4L2_CID_UVC_REGION_OF_INTEREST_RECT;
        // Fails with EINVAL/ENOENT if the camera has no ROI control.
        let current = sys::get_rect(raw, id, sys::V4L2_CTRL_WHICH_CUR_VAL)
            .map_err(|e| io::Error::new(e.kind(), format!("no region_of_interest_rectangle control ({e})")))?;
        let default = sys::get_rect(raw, id, sys::V4L2_CTRL_WHICH_DEF_VAL)?;
        if default.width == 0 || default.height == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "ROI default rectangle is empty"));
        }
        // MIN/MAX need kernel ≥ 6.10 and driver support; optional.
        let min = sys::get_rect(raw, id, sys::V4L2_CTRL_WHICH_MIN_VAL).ok();
        let max = sys::get_rect(raw, id, sys::V4L2_CTRL_WHICH_MAX_VAL).ok();
        let auto_id = sys::V4L2_CID_UVC_REGION_OF_INTEREST_AUTO;
        let auto_current = sys::get_int(raw, auto_id, sys::V4L2_CTRL_WHICH_CUR_VAL)
            .map_err(|e| io::Error::new(e.kind(), format!("no region_of_interest_auto_ctrls control ({e})")))?;
        if let Ok(mask) = sys::get_int(raw, auto_id, sys::V4L2_CTRL_WHICH_MAX_VAL)
            && mask & sys::V4L2_UVC_REGION_OF_INTEREST_AUTO_EXPOSURE == 0
        {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "camera cannot meter exposure on the ROI"));
        }
        // Exactly what was there before us: the record of an earlier run if any (the current
        // value may be ours), else the current value. Never the driver default.
        let restore = restore_target(found.rect, current);
        let auto_restore = found.auto.unwrap_or(auto_current);
        let ctrls = plan_locks(locks, &found.ctrls, |id| sys::get_int(raw, id, sys::V4L2_CTRL_WHICH_CUR_VAL).ok());
        let caps = RoiCaps { default, restore, min, max, auto_restore, ctrls };
        let dev = Self { fd, path: path.to_owned(), caps };
        set_emergency(Some(Emergency {
            path: dev.path.clone(),
            rect: restore,
            fallback: default,
            auto: auto_restore,
            ctrls: dev.caps.ctrls.clone(),
        }));
        Ok(dev)
    }
}

impl V4l2RoiDevice {
    /// Size of the mode the camera is set to (by whichever app streams it).
    pub fn capture_size(&self) -> io::Result<(u32, u32)> {
        let mut fmt: sys::v4l2_format = sys::zeroed();
        fmt.type_ = sys::V4L2_BUF_TYPE_VIDEO_CAPTURE;
        // SAFETY: fmt is a v4l2_format.
        unsafe { sys::ioctl(self.fd.as_raw_fd(), sys::VIDIOC_G_FMT, &mut fmt)? };
        // SAFETY: the driver filled in `pix` for a capture buffer type.
        let pix = unsafe { fmt.fmt.pix };
        Ok((pix.width, pix.height))
    }
}

impl RoiControls for V4l2RoiDevice {
    fn enable(&mut self) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        let id = sys::V4L2_CID_UVC_REGION_OF_INTEREST_AUTO;
        let cur = sys::get_int(fd, id, sys::V4L2_CTRL_WHICH_CUR_VAL)?;
        let want = cur | sys::V4L2_UVC_REGION_OF_INTEREST_AUTO_EXPOSURE;
        if want != cur {
            sys::set_int(fd, id, want)?;
        }
        for l in &self.caps.ctrls {
            if l.value != l.restore {
                sys::set_int(fd, l.id, l.value)?;
            }
        }
        Ok(())
    }
    fn set_roi(&mut self, r: SensorRect) -> io::Result<()> {
        sys::set_rect(self.fd.as_raw_fd(), sys::V4L2_CID_UVC_REGION_OF_INTEREST_RECT, r)
    }
    fn restore(&mut self) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        let id = sys::V4L2_CID_UVC_REGION_OF_INTEREST_RECT;
        // The full sensor may be refused while a narrower mode streams: fall back to the default.
        let a = sys::set_rect(fd, id, self.caps.restore).or_else(|_| sys::set_rect(fd, id, self.caps.default));
        let b = sys::set_int(fd, sys::V4L2_CID_UVC_REGION_OF_INTEREST_AUTO, self.caps.auto_restore);
        let mut c = Ok(());
        for l in &self.caps.ctrls {
            if let Err(e) = sys::set_int(fd, l.id, l.restore) {
                c = Err(e);
            }
        }
        a.and(b).and(c)
    }
}

// ------------------------------------------------------------------------ emergency restore (panic)

struct Emergency {
    path: PathBuf,
    rect: SensorRect,
    fallback: SensorRect,
    auto: i32,
    ctrls: Vec<CtrlLock>,
}

static EMERGENCY: Mutex<Option<Emergency>> = Mutex::new(None);

fn set_emergency(e: Option<Emergency>) {
    if let Ok(mut g) = EMERGENCY.lock() {
        *g = e;
    }
}

/// Puts the camera's ROI back to its default (used from the panic hook; never blocks on the lock).
pub fn emergency_restore() {
    let Ok(mut g) = EMERGENCY.try_lock() else { return };
    if let Some(e) = g.take() {
        if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&e.path) {
            let fd = f.as_raw_fd();
            let id = sys::V4L2_CID_UVC_REGION_OF_INTEREST_RECT;
            if sys::set_rect(fd, id, e.rect).is_err() {
                let _ = sys::set_rect(fd, id, e.fallback);
            }
            let _ = sys::set_int(fd, sys::V4L2_CID_UVC_REGION_OF_INTEREST_AUTO, e.auto);
            for l in &e.ctrls {
                let _ = sys::set_int(fd, l.id, l.restore);
            }
        }
    }
}

/// Serialises ROI writes against an emergency stop: every write runs under `lock` and only if
/// not `halted`. [`WriteGate::halt`] sets the flag and then waits for a write in flight, so once it
/// returns no further write can happen (restoring is not gated).
pub struct WriteGate {
    halted: AtomicBool,
    lock: Mutex<()>,
}

impl WriteGate {
    pub const fn new() -> Self {
        Self { halted: AtomicBool::new(false), lock: Mutex::new(()) }
    }

    /// Runs `f` unless halted. Returns `None` if halted.
    pub fn run<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.halted.load(Ordering::SeqCst) { None } else { Some(f()) }
    }

    /// Stops all future writes and waits (≤ 1 s) for one in flight. Never deadlocks, even if the
    /// panicking thread is the writer itself.
    pub fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
        for _ in 0..200 {
            match self.lock.try_lock() {
                Ok(_) | Err(std::sync::TryLockError::Poisoned(_)) => return,
                Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
    }

    pub fn halted(&self) -> bool {
        self.halted.load(Ordering::SeqCst)
    }
}

impl Default for WriteGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Gate used by the real ROI worker and the panic hook.
pub static WRITE_GATE: WriteGate = WriteGate::new();

/// The release build aborts on panic (no unwinding, no Drop), so restore the camera in the hook:
/// first stop the ROI worker (no write may land after the reset), then reset.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        WRITE_GATE.halt();
        emergency_restore();
        prev(info);
    }));
}

// ------------------------------------------------------------------------ which camera has our ROI

/// File naming the camera node whose ROI this instance changed:
/// `$XDG_RUNTIME_DIR/facelight/<instance>.roi-device`. `--reset-roi` (and the service's
/// `ExecStopPost`) resets exactly that node, even after SIGKILL.
pub fn active_device_file(runtime_dir: Option<&Path>, instance: &str) -> Option<PathBuf> {
    let dir = runtime_dir?;
    let safe: String = instance.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    Some(dir.join("facelight").join(format!("{safe}.roi-device")))
}

/// Records the node, the rectangle and the other controls to restore
/// ("path\nleft top width height\nctrl ID VALUE\n...").
pub fn record_active_device(file: &Path, dev: &Path, caps: &RoiCaps) -> io::Result<()> {
    let (restore, ctrls) = (caps.restore, &caps.ctrls);
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = file.with_extension("tmp");
    let mut text = format!("{}\n{} {} {} {}\n", dev.display(), restore.left, restore.top, restore.width, restore.height);
    text.push_str(&format!("auto {}\n", caps.auto_restore));
    for l in ctrls {
        text.push_str(&format!("ctrl {} {}\n", l.id, l.restore));
    }
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}

/// Records what to restore before the first write. Without a record a crash could not be undone,
/// so on failure nothing may be changed: the error says why, and the device is disarmed.
pub fn record_before_writing(file: Option<&Path>, dev: &V4l2RoiDevice) -> Result<(), String> {
    let res = match file {
        None => Err("no $XDG_RUNTIME_DIR to record the camera's settings in".to_owned()),
        Some(f) => record_active_device(f, &dev.path, &dev.caps).map_err(|e| format!("cannot write {} ({e})", f.display())),
    };
    if res.is_err() {
        set_emergency(None);
    }
    res
}

pub fn read_active_device(file: &Path) -> Option<(PathBuf, Recorded)> {
    let s = std::fs::read_to_string(file).ok()?;
    let mut lines = s.lines();
    let path = lines.next()?.trim();
    if !path.starts_with("/dev/") {
        return None;
    }
    let rect = lines.next().and_then(|l| {
        let v: Vec<i64> = l.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        match v[..] {
            [l, t, w, h] if w > 0 && h > 0 => Some(SensorRect { left: l as i32, top: t as i32, width: w as u32, height: h as u32 }),
            _ => None,
        }
    });
    let (mut auto, mut ctrls) = (None, Vec::new());
    for l in lines {
        let w: Vec<&str> = l.split_whitespace().collect();
        match w[..] {
            ["auto", v] => auto = v.parse().ok(),
            ["ctrl", id, v] => {
                if let (Ok(id), Ok(v)) = (id.parse(), v.parse()) {
                    ctrls.push((id, v));
                }
            }
            _ => {}
        }
    }
    Some((PathBuf::from(path), Recorded { rect, auto, ctrls }))
}

/// Ends a `--reset-roi`: the record is removed only if every control was put back, so a failed
/// reset (camera busy, EIO) can simply be run again.
pub fn finish_reset<T>(file: Option<&Path>, res: io::Result<T>) -> io::Result<T> {
    if res.is_ok()
        && let Some(f) = file
    {
        clear_active_device(f);
    }
    res
}

pub fn clear_active_device(file: &Path) {
    let _ = std::fs::remove_file(file);
}

/// `facelight --reset-roi`: put the ROI controls of `path` back to their defaults.
pub fn reset_device(path: &Path, found: &Recorded) -> io::Result<RoiCaps> {
    let mut d = V4l2RoiDevice::open(path, found, &[])?;
    d.restore()?;
    set_emergency(None);
    Ok(d.caps)
}

// ------------------------------------------------------------------------ worker

enum Cmd {
    Set(SensorRect),
    Quit,
}

#[derive(Default)]
struct Shared {
    failed: AtomicBool,
    writes: AtomicU32,
    restored: AtomicBool,
}

/// Face-metered hardware AE for one capture session.
pub struct HwAe {
    ctl: RoiController,
    tx: Option<mpsc::Sender<Cmd>>,
    worker: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl HwAe {
    pub fn start(controls: Box<dyn RoiControls>, ctl: RoiController) -> Self {
        Self::start_with_gate(controls, ctl, &WRITE_GATE)
    }

    pub fn start_with_gate(mut controls: Box<dyn RoiControls>, ctl: RoiController, gate: &'static WriteGate) -> Self {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel::<Cmd>();
        let sh = shared.clone();
        let worker = std::thread::Builder::new()
            .name("facelight-roi".into())
            .spawn(move || {
                let fail = |what: &str, e: io::Error| {
                    if !sh.failed.swap(true, Ordering::Relaxed) {
                        eprintln!("facelight: face-metered exposure disabled ({what}: {e})");
                    }
                };
                if let Some(Err(e)) = gate.run(|| controls.enable()) {
                    fail("enable", e);
                }
                while let Ok(mut cmd) = rx.recv() {
                    // Coalesce: only the newest rectangle matters (Quit is always sent last).
                    while !matches!(cmd, Cmd::Quit) {
                        match rx.try_recv() {
                            Ok(next) => cmd = next,
                            Err(_) => break,
                        }
                    }
                    match cmd {
                        Cmd::Set(r) if !sh.failed.load(Ordering::Relaxed) => match gate.run(|| controls.set_roi(r)) {
                            Some(Ok(())) => {
                                sh.writes.fetch_add(1, Ordering::Relaxed);
                            }
                            Some(Err(e)) => fail("set ROI", e),
                            None => {} // emergency stop: the panic hook owns the camera now
                        },
                        Cmd::Set(_) => {}
                        Cmd::Quit => break,
                    }
                }
                // Always leave the camera as we found it (even after a failure or a lost sender).
                match controls.restore() {
                    Ok(()) => {
                        set_emergency(None);
                        sh.restored.store(true, Ordering::SeqCst);
                    }
                    Err(e) => eprintln!("facelight: could not restore the camera's exposure window: {e}"),
                }
            })
            .ok();
        if worker.is_none() {
            eprintln!("facelight: could not start the ROI thread; face-metered exposure disabled");
        }
        Self { ctl, tx: worker.as_ref().map(|_| tx), worker, shared }
    }

    pub fn on_faces(&mut self, faces: &[Face], t: f64) {
        self.ctl.on_faces(faces, t);
    }

    pub fn set_frame(&mut self, frame_w: u32, frame_h: u32) {
        self.ctl.set_frame(frame_w, frame_h);
    }

    pub fn step(&mut self, t: f64) {
        if self.failed() {
            return;
        }
        if let (Some(r), Some(tx)) = (self.ctl.poll(t), &self.tx) {
            let _ = tx.send(Cmd::Set(r));
        }
    }

    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }
    pub fn writes(&self) -> u32 {
        self.shared.writes.load(Ordering::Relaxed)
    }
    /// The worker put the default ROI back (valid after [`HwAe::shutdown`]).
    pub fn restored(&self) -> bool {
        self.shared.restored.load(Ordering::SeqCst)
    }

    /// One-line state for telemetry.
    pub fn describe(&self) -> String {
        if self.failed() {
            return "off (error)".into();
        }
        match self.ctl.written() {
            None => "pending".into(),
            Some((r, aim)) => format!(
                "{} {}x{}+{}+{} ({} writes)",
                if aim == Aim::Face { "face" } else { "centre" },
                r.width,
                r.height,
                r.left,
                r.top,
                self.writes()
            ),
        }
    }

    /// Restores the full-sensor default and stops the worker. Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Cmd::Quit);
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for HwAe {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ------------------------------------------------------------------------ device discovery

/// Parses "30c9:00f8".
pub fn parse_usb_id(s: &str) -> Result<(u16, u16), String> {
    let (v, p) = s.split_once(':').ok_or("expected VID:PID, e.g. 30c9:00f8")?;
    let hex = |x: &str| u16::from_str_radix(x.trim(), 16).map_err(|_| format!("bad hex number \"{x}\""));
    Ok((hex(v)?, hex(p)?))
}

/// Finds the capture node of a UVC camera: by USB id if given, else `hint` if it is a UVC
/// capture node, else the first UVC capture node. Reads sysfs only; opens nothing.
pub fn find_control_device(sysfs: &Path, usb_id: Option<(u16, u16)>, hint: Option<&Path>) -> Option<PathBuf> {
    // (N of /dev/videoN, path, USB vendor:product)
    type Node = (u32, PathBuf, Option<(u16, u16)>);
    let mut nodes: Vec<Node> = Vec::new();
    for e in std::fs::read_dir(sysfs).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(n) = name.strip_prefix("video").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let dir = e.path();
        // index 0 is the capture node; UVC exposes metadata on index 1.
        if std::fs::read_to_string(dir.join("index")).map(|s| s.trim() != "0").unwrap_or(false) {
            continue;
        }
        let driver = std::fs::read_link(dir.join("device/driver")).ok();
        if !driver.is_some_and(|d| d.ends_with("uvcvideo")) {
            continue;
        }
        let read_hex = |f: &str| {
            std::fs::read_to_string(dir.join("device/..").join(f)).ok().and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
        };
        let id = read_hex("idVendor").zip(read_hex("idProduct"));
        nodes.push((n, PathBuf::from(format!("/dev/{name}")), id));
    }
    nodes.sort_by_key(|n| n.0);
    if let Some(want) = usb_id {
        return nodes.into_iter().find(|n| n.2 == Some(want)).map(|n| n.1);
    }
    if let Some(h) = hint {
        let h = std::fs::canonicalize(h).unwrap_or_else(|_| h.to_owned());
        if let Some(n) = nodes.iter().find(|n| n.1 == h) {
            return Some(n.1.clone());
        }
    }
    nodes.into_iter().next().map(|n| n.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The Luxvisions 30c9:00f8 reports (0,0)/2596x1948 as the default rectangle.
    fn sensor() -> SensorRect {
        SensorRect { left: 0, top: 0, width: 2592, height: 1944 }
    }
    fn map() -> SensorMap {
        SensorMap::new(sensor(), MapMode::CenterCrop)
    }
    fn face_at(cx: f32, cy: f32, size: f32) -> Face {
        Face { x: cx - size / 2.0, y: cy - size / 2.0, w: size, h: size, score: 90, luma: 0.3 }
    }

    #[test]
    fn full_frame_maps_to_centre_crop_of_sensor() {
        // 16:9 from 4:3: full width, height 1458 centred (243 cropped top and bottom).
        let r = map().map(1280.0, 720.0, FrameRect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 });
        assert_eq!(r, SensorRect { left: 0, top: 243, width: 2592, height: 1458 });
    }

    #[test]
    fn centre_face_maps_around_sensor_centre() {
        // Same geometry as the stage-0 test: a face in the middle of a 1280x720 frame.
        let r = map().map(1280.0, 720.0, FrameRect { x: 440.0, y: 160.0, w: 400.0, h: 400.0 });
        assert_eq!(r, SensorRect { left: 891, top: 567, width: 810, height: 810 });
    }

    #[test]
    fn mapping_is_resolution_independent() {
        let a = map().map(1280.0, 720.0, FrameRect { x: 100.0, y: 50.0, w: 200.0, h: 300.0 });
        let b = map().map(1920.0, 1080.0, FrameRect { x: 150.0, y: 75.0, w: 300.0, h: 450.0 });
        assert_eq!(a, b);
    }

    #[test]
    fn stretch_mode_covers_whole_sensor() {
        let m = SensorMap::new(sensor(), MapMode::Stretch);
        let r = m.map(1280.0, 720.0, FrameRect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 });
        assert_eq!(r, sensor());
    }

    #[test]
    fn rect_past_the_edge_is_shifted_inside_not_shrunk() {
        let r = map().map(1280.0, 720.0, FrameRect { x: -100.0, y: -100.0, w: 300.0, h: 300.0 });
        // x is clipped at the sensor edge; y still has the 243 cropped rows above the frame.
        assert_eq!((r.left, r.top), (0, 40));
        assert_eq!((r.width, r.height), (608, 608));
        let r = map().map(1280.0, 720.0, FrameRect { x: 1200.0, y: 650.0, w: 300.0, h: 300.0 });
        assert_eq!(r.left as u32 + r.width, 2592);
        assert_eq!(r.top as u32 + r.height, 1944);
    }

    #[test]
    fn rect_is_clamped_to_min_and_sensor_size() {
        let mut m = map();
        m.min_w = 64;
        m.min_h = 48;
        let r = m.map(1280.0, 720.0, FrameRect { x: 640.0, y: 360.0, w: 2.0, h: 2.0 });
        assert_eq!((r.width, r.height), (64, 48));
        let r = m.map(1280.0, 720.0, FrameRect { x: -5000.0, y: -5000.0, w: 20000.0, h: 20000.0 });
        assert_eq!(r, sensor());
    }

    #[test]
    fn manual_correction_shifts_and_scales() {
        let mut m = map();
        m.offset_x = 20.0;
        m.offset_y = -10.0;
        let (x, y) = m.point(1280.0, 720.0, 640.0, 360.0);
        assert_eq!((x, y), (1316.0, 962.0));
        m.scale = 0.5;
        let (x, _) = m.point(1280.0, 720.0, 0.0, 360.0);
        assert_eq!(x, 648.0 + 20.0);
    }

    #[test]
    fn nonzero_sensor_origin_is_respected() {
        let mut m = map();
        m.bounds.left = 2;
        m.bounds.top = 2;
        let r = m.map(1280.0, 720.0, FrameRect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 });
        assert_eq!((r.left, r.top), (2, 245));
    }

    fn ctl() -> RoiController {
        RoiController::new(RoiParams::default(), map(), 1280, 720)
    }

    #[test]
    fn first_face_is_written_immediately() {
        let mut c = ctl();
        c.on_faces(&[face_at(640.0, 360.0, 300.0)], 0.0);
        let r = c.poll(0.0).expect("write");
        assert_eq!(c.written().unwrap().1, Aim::Face);
        assert!(r.width > 600 && r.width < 900, "{r:?}");
    }

    #[test]
    fn small_moves_stay_in_the_deadzone() {
        let mut c = ctl();
        c.on_faces(&[face_at(640.0, 360.0, 300.0)], 0.0);
        assert!(c.poll(0.0).is_some());
        // 2 % of the frame width, 5 % size change: no rewrite, ever.
        for i in 1..50 {
            let t = i as f64 * 0.1;
            c.on_faces(&[face_at(640.0 + 25.0, 360.0, 315.0)], t);
            assert!(c.poll(t).is_none(), "rewrote at {t}");
        }
    }

    #[test]
    fn big_moves_are_rate_limited() {
        let mut c = ctl();
        let mut writes = Vec::new();
        for i in 0..30 {
            let t = i as f64 * 0.1; // detector at 10 Hz
            let x = if i % 2 == 0 { 300.0 } else { 1000.0 }; // face jumping around
            c.on_faces(&[face_at(x, 360.0, 250.0)], t);
            if c.poll(t).is_some() {
                writes.push(t);
            }
        }
        assert!(writes.len() >= 2);
        for w in writes.windows(2) {
            assert!(w[1] - w[0] >= 1.0 / 3.0 - 1e-9, "writes {writes:?}");
        }
    }

    #[test]
    fn real_move_is_followed() {
        let mut c = ctl();
        c.on_faces(&[face_at(300.0, 360.0, 250.0)], 0.0);
        let a = c.poll(0.0).unwrap();
        let mut last = a;
        for i in 1..20 {
            let t = i as f64 * 0.1;
            c.on_faces(&[face_at(1000.0, 360.0, 250.0)], t);
            if let Some(r) = c.poll(t) {
                last = r;
            }
        }
        assert!(last.left > a.left + 1000, "{a:?} -> {last:?}");
    }

    #[test]
    fn face_loss_returns_to_centre_after_hold() {
        let mut c = ctl();
        c.on_faces(&[face_at(200.0, 200.0, 200.0)], 0.0);
        assert!(c.poll(0.0).is_some());
        // Within hold: nothing changes.
        assert!(c.poll(1.0).is_none());
        // After hold: centred 50 % x 60 % of the frame.
        let r = c.poll(1.6).expect("idle write");
        assert_eq!(c.written().unwrap().1, Aim::Idle);
        let idle = map().map(1280.0, 720.0, FrameRect { x: 320.0, y: 144.0, w: 640.0, h: 432.0 });
        assert_eq!(r, idle);
        // ...and stays there.
        assert!(c.poll(5.0).is_none());
    }

    #[test]
    fn no_face_at_start_meters_the_centre() {
        let mut c = ctl();
        c.poll(0.0).expect("initial write");
        assert_eq!(c.written().unwrap().1, Aim::Idle);
    }

    #[derive(Clone, Default)]
    struct Mock {
        log: Arc<Mutex<Vec<String>>>,
        fail_set: bool,
    }
    impl RoiControls for Mock {
        fn enable(&mut self) -> io::Result<()> {
            self.log.lock().unwrap().push("enable".into());
            Ok(())
        }
        fn set_roi(&mut self, r: SensorRect) -> io::Result<()> {
            self.log.lock().unwrap().push(format!("set {}x{}", r.width, r.height));
            if self.fail_set { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        }
        fn restore(&mut self) -> io::Result<()> {
            self.log.lock().unwrap().push("restore".into());
            Ok(())
        }
    }

    #[test]
    fn drop_always_restores_full_sensor() {
        let mock = Mock::default();
        let log = mock.log.clone();
        {
            let mut ae = HwAe::start(Box::new(mock), ctl());
            ae.on_faces(&[face_at(640.0, 360.0, 300.0)], 0.0);
            ae.step(0.0);
            for _ in 0..200 {
                if ae.writes() > 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let log = log.lock().unwrap();
        assert_eq!(log.first().map(String::as_str), Some("enable"));
        assert_eq!(log.last().map(String::as_str), Some("restore"));
        assert!(log.iter().any(|l| l.starts_with("set ")));
    }

    #[test]
    fn write_error_disables_roi_but_still_restores() {
        let mock = Mock { fail_set: true, ..Default::default() };
        let log = mock.log.clone();
        let mut ae = HwAe::start(Box::new(mock), ctl());
        ae.on_faces(&[face_at(640.0, 360.0, 300.0)], 0.0);
        ae.step(0.0);
        // Wait for the worker to try the write.
        for _ in 0..200 {
            if ae.failed() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ae.failed());
        // No more writes after a failure.
        ae.on_faces(&[face_at(100.0, 100.0, 100.0)], 2.0);
        ae.step(2.0);
        ae.shutdown();
        ae.shutdown(); // idempotent
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|l| l.starts_with("set ")).count(), 1);
        assert_eq!(log.last().map(String::as_str), Some("restore"));
    }

    #[test]
    fn halted_gate_blocks_all_further_writes_but_not_restore() {
        let gate: &'static WriteGate = Box::leak(Box::new(WriteGate::new()));
        let mock = Mock::default();
        let log = mock.log.clone();
        gate.halt(); // as the panic hook does
        let mut ae = HwAe::start_with_gate(Box::new(mock), ctl(), gate);
        ae.on_faces(&[face_at(640.0, 360.0, 300.0)], 0.0);
        ae.step(0.0);
        ae.shutdown();
        let log = log.lock().unwrap();
        assert_eq!(*log, vec!["restore".to_string()], "no enable/set after halt");
        assert!(ae.restored());
    }

    #[test]
    fn halt_waits_for_a_write_in_flight() {
        let gate: &'static WriteGate = Box::leak(Box::new(WriteGate::new()));
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let t = std::thread::spawn(move || {
            gate.run(|| {
                started_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(50));
                d.store(true, Ordering::SeqCst);
            })
        });
        started_rx.recv().unwrap();
        gate.halt();
        assert!(done.load(Ordering::SeqCst), "halt returned before the write finished");
        assert!(t.join().unwrap().is_some());
        assert!(gate.run(|| ()).is_none());
    }

    #[test]
    fn active_device_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("facelight-run-{}", std::process::id()));
        assert_eq!(active_device_file(None, "facelight"), None);
        let f = active_device_file(Some(&dir), "face/light").unwrap();
        assert_eq!(f, dir.join("facelight").join("face_light.roi-device"));
        assert_eq!(read_active_device(&f), None);
        let full = SensorRect { left: 0, top: 0, width: 2596, height: 1948 };
        let lock = CtrlLock { id: 0x009a0903, value: 0, restore: 1 };
        let caps = RoiCaps { default: full, restore: full, min: None, max: None, auto_restore: 0, ctrls: vec![lock] };
        record_active_device(&f, Path::new("/dev/video2"), &caps).unwrap();
        let want = Recorded { rect: Some(full), auto: Some(0), ctrls: vec![(0x009a0903, 1)] };
        assert_eq!(read_active_device(&f), Some((PathBuf::from("/dev/video2"), want)));
        clear_active_device(&f);
        assert_eq!(read_active_device(&f), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_is_exactly_what_was_found_never_the_default() {
        let mode = SensorRect { left: 0, top: 243, width: 2592, height: 1458 };
        let factory = SensorRect { left: 0, top: 0, width: 2596, height: 1948 };
        let user = SensorRect { left: 900, top: 600, width: 800, height: 800 };
        // Current value, whatever it is (a user's own narrow window included).
        assert_eq!(restore_target(None, user), user);
        assert_eq!(restore_target(None, factory), factory);
        // After a crash the current value is ours: the record wins.
        assert_eq!(restore_target(Some(factory), user), factory);
        assert!(covers(factory, mode) && !covers(mode, factory));
    }

    #[test]
    fn failed_reset_keeps_the_record() {
        let dir = std::env::temp_dir().join(format!("facelight-reset-{}", std::process::id()));
        let f = active_device_file(Some(&dir), "x").unwrap();
        let full = SensorRect { left: 0, top: 0, width: 2596, height: 1948 };
        let caps = RoiCaps { default: full, restore: full, min: None, max: None, auto_restore: 1, ctrls: vec![] };
        record_active_device(&f, Path::new("/dev/video0"), &caps).unwrap();
        assert!(finish_reset(Some(&f), Err::<(), _>(io::Error::other("EIO"))).is_err());
        assert!(read_active_device(&f).is_some(), "kept for a retry");
        assert!(finish_reset(Some(&f), Ok(())).is_ok());
        assert!(read_active_device(&f).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locks_remember_the_value_found_and_skip_missing_controls() {
        let cur = |id: u32| match id {
            1 => Some(1),
            2 => Some(7),
            _ => None,
        };
        // Fresh start: restore what the camera has now.
        assert_eq!(plan_locks(&[(1, 0), (9, 0)], &[], cur), vec![CtrlLock { id: 1, value: 0, restore: 1 }]);
        // After a crash the current value may be ours: the record wins.
        assert_eq!(plan_locks(&[(1, 0)], &[(1, 1)], |_| Some(0)), vec![CtrlLock { id: 1, value: 0, restore: 1 }]);
        // --reset-roi: nothing wanted, recorded controls are still put back...
        assert_eq!(plan_locks(&[], &[(2, 3)], cur), vec![CtrlLock { id: 2, value: 3, restore: 3 }]);
        // ...even if reading the control fails at the moment.
        assert_eq!(plan_locks(&[], &[(1, 1)], |_| None), vec![CtrlLock { id: 1, value: 1, restore: 1 }]);
    }

    #[test]
    fn usb_id_parsing() {
        assert_eq!(parse_usb_id("30c9:00f8"), Ok((0x30c9, 0x00f8)));
        assert!(parse_usb_id("30c9").is_err());
        assert!(parse_usb_id("zz:00").is_err());
    }
}
