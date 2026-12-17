//! facelight — face-aware webcam processing published as a virtual camera.
//!
//! ```text
//!                    ┌─ V4L2 controls fd ◄── ROI worker ◄── ROI controller ◄─┐  (≤3 Hz, face-metered AE)
//!  camera node ─pw_stream(in)─► packed RGB ─► [crop + scale] ─► relight ─► I420 ─┬─► YUYV ─► v4l2loopback
//!                                     │                         ▲                └─► PipeWire node (option)
//!                                     └─ thumbnail ─► YuNet thread ─► framer, relight, ROI
//! ```
//!
//! The real camera is opened only while an app reads the virtual camera.
//! Based on autoframe by Andreas Heider (MIT OR Apache-2.0); see docs/UPSTREAM.md.

use clap::Parser;
use facelight::ae_roi::{self, HwAe, RoiController, RoiParams, V4l2RoiDevice};
use facelight::camera::{self, InFormat, Mode};
use facelight::capture_v4l2::V4l2Capture;
use facelight::config::{self, CaptureBackend, Cli, RunMode, Settings, SinkKind, Size};
use facelight::convert::{self, Converter, Plane};
use facelight::detector::Detector;
use facelight::framer::{Framer, Params};
use facelight::pod;
use facelight::relight::{Relight, RelightParams};
use facelight::sink_v4l2::{self, LoopbackSink};
use facelight::telemetry;
use fast_image_resize as fr;
use pipewire as pw;
use pw::spa;
use pw::stream::{StreamFlags, StreamRc, StreamState};
use pw::sys as pw_sys;
use spa::param::ParamType;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::Pod;
use spa::sys as spa_sys;
use spa::utils::Direction;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const SYSFS_V4L: &str = "/sys/class/video4linux";

// ------------------------------------------------------------------------ camera discovery

struct CameraInfo {
    id: u32,
    name: String,
    description: String,
    /// `/dev/videoN` for V4L2-backed nodes.
    v4l2_path: Option<PathBuf>,
    /// libcamera first, then V4L2, then anything else.
    rank: u8,
    priority: i32,
    modes: Vec<Mode>,
}

impl CameraInfo {
    fn matches(&self, s: &str) -> bool {
        self.name == s || self.description == s || self.id.to_string() == s
    }
}

struct Discovery {
    cameras: Vec<CameraInfo>,
    own_node_exists: bool,
}

/// Lists video sources and asks each for its formats (two server round-trips).
/// Skips our own PipeWire node and our own loopback device.
fn discover(
    mainloop: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    own_name: &str,
    own_loopback: Option<&Path>,
) -> Result<Discovery, pw::Error> {
    let cams: Rc<RefCell<Vec<CameraInfo>>> = Rc::default();
    let own = Rc::new(Cell::new(false));
    let proxies: Rc<RefCell<Vec<(pw::node::Node, pw::node::NodeListener)>>> = Rc::default();
    let registry = core.get_registry_rc()?;
    let own_loopback = own_loopback.map(Path::to_owned);

    let _rl = registry
        .add_listener_local()
        .global({
            let (cams, own, proxies, registry, own_name) =
                (cams.clone(), own.clone(), proxies.clone(), registry.clone(), own_name.to_owned());
            move |g| {
                if g.type_ != pw::types::ObjectType::Node {
                    return;
                }
                let Some(props) = g.props else { return };
                if props.get("media.class") != Some("Video/Source") {
                    return;
                }
                let name = props.get("node.name").unwrap_or_default().to_owned();
                if name == own_name {
                    own.set(true);
                    return;
                }
                let path = props.get("object.path").unwrap_or_default();
                let v4l2_path = props
                    .get("api.v4l2.path")
                    .or_else(|| path.strip_prefix("v4l2:"))
                    .filter(|p| p.starts_with("/dev/"))
                    .map(PathBuf::from);
                if v4l2_path.is_some() && v4l2_path.as_deref() == own_loopback.as_deref() {
                    return; // our own output: capturing it would loop
                }
                let rank = if path.starts_with("libcamera") || name.starts_with("libcamera") {
                    0
                } else if path.starts_with("v4l2") || name.starts_with("v4l2") {
                    1
                } else {
                    2
                };
                let idx = {
                    let mut c = cams.borrow_mut();
                    c.push(CameraInfo {
                        id: g.id,
                        description: props.get("node.description").unwrap_or(&name).to_owned(),
                        name,
                        v4l2_path,
                        rank,
                        priority: props.get("priority.session").and_then(|p| p.parse().ok()).unwrap_or(0),
                        modes: Vec::new(),
                    });
                    c.len() - 1
                };
                let Ok(node) = registry.bind::<pw::node::Node, _>(g) else { return };
                let listener = node
                    .add_listener_local()
                    .param({
                        let cams = cams.clone();
                        move |_, _, _, _, param| {
                            if let Some(param) = param {
                                cams.borrow_mut()[idx].modes.extend(camera::parse_enum_format(param));
                            }
                        }
                    })
                    .register();
                node.enum_params(0, Some(ParamType::EnumFormat), 0, u32::MAX);
                proxies.borrow_mut().push((node, listener));
            }
        })
        .register();

    // Round-trip 1 delivers the globals (and sends the param requests); round-trip 2 the params.
    let pending = Rc::new(Cell::new(Some(core.sync(0)?)));
    let rounds = Rc::new(Cell::new(0));
    let _cl = core
        .add_listener_local()
        .done({
            let (pending, rounds, core, ml) = (pending.clone(), rounds.clone(), core.clone(), mainloop.clone());
            move |id, seq| {
                if id != pw_sys::PW_ID_CORE || pending.get() != Some(seq) {
                    return;
                }
                rounds.set(rounds.get() + 1);
                if rounds.get() == 1 {
                    pending.set(core.sync(0).ok());
                } else {
                    ml.quit();
                }
            }
        })
        .register();
    mainloop.run();
    drop(proxies.take());

    let mut cameras = std::mem::take(&mut *cams.borrow_mut());
    cameras.sort_by_key(|c| (c.rank, -c.priority, c.id));
    Ok(Discovery { cameras, own_node_exists: own.get() })
}

// ------------------------------------------------------------------------ state

/// Where processed frames go.
enum Out {
    /// PipeWire node; frames are pulled by the output stream's `process` callback.
    PipeWire,
    /// v4l2loopback; frames are pushed from the camera callback.
    V4l2 { sink: LoopbackSink, yuyv: Vec<u8>, placeholder: Vec<u8>, write_errors: u32 },
}

struct State {
    s: Settings,
    inp: StreamRc,
    t0: Instant,

    mode: Mode,
    /// Direct V4L2 capture (default backend): device, open stream, its main-loop watch.
    cam_dev: Option<PathBuf>,
    cap: Option<V4l2Capture>,
    cap_io: Option<pw::loop_::IoSource<'static, CapFd>>,
    /// The direct capture failed (camera gone); the watchdog reopens it.
    cap_failed: bool,
    last_retry: f64,
    /// A direct-capture frame is waiting in `conv.buf`.
    frame_ready: bool,
    /// PipeWire output stream (--sink pipewire), triggered after each camera frame.
    pw_out: Option<StreamRc>,
    capturing: bool,
    /// Some app is watching the virtual camera (PipeWire output streaming / loopback reader).
    consumers: bool,
    /// Negotiated camera format and size (set once the camera stream is configured).
    in_fmt: Option<(InFormat, Size)>,
    out_fmt: VideoFormat,
    /// Newest camera buffer, waiting for the output side to consume it.
    held: *mut pw_sys::pw_buffer,
    /// Whether the held frame was converted into `conv.buf` (else it's used in place).
    held_converted: bool,
    /// When the held frame was dequeued (frame time = decode + render + output).
    held_since: Instant,

    framer: Framer,
    relight: Relight,
    det: Detector,
    conv: Converter,
    resizer: fr::Resizer,
    /// Scaled packed frame (when cropping/scaling).
    scratch: Vec<u8>,
    /// I420 output frame (v4l2 path).
    i420: Vec<u8>,
    last_det: f64,
    last_result: f64,
    last_step: f64,
    seq: u64,
    convert_errors: u32,

    out: Out,
    /// Time a real (camera) frame was last written to the loopback.
    last_real_out: f64,
    /// Fatal output error: quit the main loop.
    out_failed: bool,

    /// Camera node for the ROI controls (resolved at start-up).
    roi_dev: Option<PathBuf>,
    roi: Option<HwAe>,
    roi_warned: bool,
    /// `$XDG_RUNTIME_DIR/facelight/<name>.roi-device`: which camera has our ROI (for --reset-roi).
    roi_state_file: Option<PathBuf>,
    /// The idle timer is armed (camera closes when it fires unless someone is watching).
    idle_pending: bool,

    stats: telemetry::Window,
}

/// Mapped data planes of a dequeued buffer.
///
/// # Safety
/// `b` must be a buffer dequeued from a stream connected with `MAP_BUFFERS`; the returned slices
/// are valid until it is queued back.
unsafe fn buffer_planes<'a>(b: *mut pw_sys::pw_buffer, compressed: bool) -> Option<Vec<Plane<'a>>> {
    unsafe {
        let buf = (*b).buffer;
        if buf.is_null() || (*buf).n_datas == 0 {
            return None;
        }
        let mut planes = Vec::with_capacity((*buf).n_datas as usize);
        for i in 0..(*buf).n_datas as usize {
            let d = &*(*buf).datas.add(i);
            if d.data.is_null() || d.chunk.is_null() {
                return None;
            }
            let c = &*d.chunk;
            if (c.flags & spa_sys::SPA_CHUNK_FLAG_CORRUPTED as i32) != 0 || (i == 0 && c.size == 0) {
                return None;
            }
            let offset = (c.offset % d.maxsize.max(1)) as usize;
            let len = if compressed {
                (c.size as usize).min(d.maxsize as usize - offset)
            } else {
                d.maxsize as usize - offset
            };
            let data = std::slice::from_raw_parts((d.data as *const u8).add(offset), len);
            planes.push(Plane { data, stride: c.stride.max(0) as usize });
        }
        Some(planes)
    }
}

impl State {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    fn release_held(&mut self) {
        if !self.held.is_null() {
            // SAFETY: `held` was dequeued from `inp` and not yet returned.
            unsafe { self.inp.queue_raw_buffer(self.held) };
            self.held = std::ptr::null_mut();
        }
        self.frame_ready = false;
    }

    fn has_frame(&self) -> bool {
        !self.held.is_null() || self.frame_ready
    }

    /// Direct capture: the camera fd is readable. Returns true if the output should be produced.
    fn on_direct_frame(&mut self) -> bool {
        let t_frame = Instant::now();
        let Some((format, size)) = self.in_fmt else { return false };
        let Some(cap) = self.cap.as_mut() else { return false };
        let f = match cap.dequeue_latest() {
            Ok(Some(f)) => f,
            Ok(None) => return false,
            Err(e) => {
                eprintln!("facelight: camera {} failed: {e}; will reopen", cap.path.display());
                // Closing the fd also takes it out of the main loop's epoll (no busy loop).
                self.cap = None;
                self.cap_failed = true;
                return false;
            }
        };
        let stride = if format == InFormat::Mjpg { 0 } else { cap.stride as usize };
        let res = self.conv.convert(format, &[Plane { data: cap.data(f), stride }], size.w, size.h);
        if let Err(e) = cap.requeue(f) {
            eprintln!("facelight: camera {} failed: {e}; will reopen", cap.path.display());
            self.cap = None;
            self.cap_failed = true;
            return false;
        }
        if let Err(e) = res {
            self.convert_errors += 1;
            if self.convert_errors <= 3 || self.convert_errors.is_multiple_of(100) {
                eprintln!("facelight: dropping camera frame ({e})");
            }
            return false;
        }
        self.release_held();
        self.frame_ready = true;
        self.held_converted = true;
        self.held_since = t_frame;
        self.after_frame(format, size);
        true
    }

    /// The held camera frame as packed 4-byte pixels.
    fn held_frame(&self, size: Size) -> &[u8] {
        let n = size.w as usize * size.h as usize * 4;
        if self.held_converted {
            &self.conv.buf[..n]
        } else {
            // SAFETY: held is a dequeued, mapped buffer; checked to be large enough on arrival.
            let planes = unsafe { buffer_planes(self.held, false) }.expect("held buffer");
            &planes[0].data[..n]
        }
    }

    /// Camera frame arrived. Returns true if the output should be produced.
    fn on_camera_frame(&mut self) -> bool {
        let t_frame = Instant::now();
        // Keep only the newest frame.
        let mut b: *mut pw_sys::pw_buffer = std::ptr::null_mut();
        loop {
            // SAFETY: plain pw_stream API; every dequeued buffer is queued back exactly once.
            let t = unsafe { self.inp.dequeue_raw_buffer() };
            if t.is_null() {
                break;
            }
            if !b.is_null() {
                unsafe { self.inp.queue_raw_buffer(b) };
            }
            b = t;
        }
        if b.is_null() {
            return false;
        }
        let Some((format, size)) = self.in_fmt else {
            unsafe { self.inp.queue_raw_buffer(b) };
            return false;
        };

        // SAFETY: `b` is ours until queued back.
        let Some(planes) = (unsafe { buffer_planes(b, format == InFormat::Mjpg) }) else {
            unsafe { self.inp.queue_raw_buffer(b) };
            return false;
        };
        let packed_len = size.w as usize * size.h as usize * 4;
        let zero_copy = convert::is_zero_copy(format, planes[0].stride, size.w) && planes[0].data.len() >= packed_len;
        if !zero_copy && let Err(e) = self.conv.convert(format, &planes, size.w, size.h) {
            self.convert_errors += 1;
            if self.convert_errors <= 3 || self.convert_errors.is_multiple_of(100) {
                eprintln!("facelight: dropping camera frame ({e})");
            }
            unsafe { self.inp.queue_raw_buffer(b) };
            return false;
        }
        drop(planes);
        self.release_held();
        self.held = b;
        self.held_converted = !zero_copy;
        self.held_since = t_frame;
        self.after_frame(format, size);
        true
    }

    /// Detection, framing, relight and ROI bookkeeping for the frame just taken.
    fn after_frame(&mut self, format: InFormat, size: Size) {
        let t = self.now();
        // Feed the detector (non-blocking; skipped while it's busy).
        if t - self.last_det >= 1.0 / self.s.det_fps
            && let Some(mut thumb) = self.det.take_buffer()
        {
            let tw = self.s.det_width.min(size.w) & !1;
            let th = ((size.h as f32 * tw as f32 / size.w as f32).round() as u32).max(2) & !1;
            thumb.resize((tw * th * 4) as usize, 0);
            let mut resizer = std::mem::take(&mut self.resizer);
            {
                let frame = self.held_frame(size);
                let src = fr::images::ImageRef::new(size.w, size.h, frame, fr::PixelType::U8x4).unwrap();
                let mut dst = fr::images::Image::from_slice_u8(tw, th, &mut thumb, fr::PixelType::U8x4).unwrap();
                let opts = fr::ResizeOptions::new()
                    .resize_alg(fr::ResizeAlg::Interpolation(fr::FilterType::Bilinear))
                    .use_alpha(false);
                resizer.resize(&src, &mut dst, &opts).unwrap();
            }
            self.resizer = resizer;
            let (sx, sy) = (size.w as f32 / tw as f32, size.h as f32 / th as f32);
            self.det.submit(thumb, tw, th, sx, sy, convert::is_rgb_order(format));
            self.last_det = t;
        }
        if let Some((faces, ms)) = self.det.poll() {
            let since = if self.last_result > 0.0 { (t - self.last_result).min(1.0) as f32 } else { 0.1 };
            self.last_result = t;
            self.relight.on_faces(&faces, t, since);
            if let Some(roi) = &mut self.roi {
                roi.on_faces(&faces, t);
            }
            self.stats.detection(ms, faces.len());
            self.framer.on_faces(faces, t);
        }
        let dt = if self.last_step > 0.0 { (t - self.last_step).min(0.2) as f32 } else { 1.0 / 30.0 };
        self.last_step = t;
        self.framer.step(t, dt);
        self.relight.step(t, dt);
        if let Some(roi) = &mut self.roi {
            roi.step(t);
        }
    }

    /// Whether the held frame goes out unscaled (no Center Stage crop, same size): skip resampling.
    fn passthrough(&self, size: Size) -> bool {
        let c = self.framer.crop();
        !self.s.debug
            && size == self.s.output
            && c.x.abs() < 0.5
            && c.y.abs() < 0.5
            && (c.w - size.w as f64).abs() < 0.5
            && (c.h - size.h as f64).abs() < 0.5
    }

    /// Crops + scales the held frame into `self.scratch` (packed, output size); draws debug boxes.
    fn scale_into_scratch(&mut self, size: Size) {
        let (ow, oh) = (self.s.output.w, self.s.output.h);
        let c = self.framer.crop();
        let opts = fr::ResizeOptions::new()
            .resize_alg(fr::ResizeAlg::Convolution(self.s.filter.fr()))
            .crop(c.x, c.y, c.w, c.h)
            .use_alpha(false);
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut resizer = std::mem::take(&mut self.resizer);
        scratch.resize((ow * oh * 4) as usize, 0);
        {
            let frame = self.held_frame(size);
            let src = fr::images::ImageRef::new(size.w, size.h, frame, fr::PixelType::U8x4).unwrap();
            let mut d = fr::images::Image::from_slice_u8(ow, oh, &mut scratch, fr::PixelType::U8x4).unwrap();
            resizer.resize(&src, &mut d, &opts).unwrap();
        }
        self.resizer = resizer;
        if self.s.debug {
            let k = ow as f64 / c.w;
            for f in &self.framer.faces {
                let x0 = ((f.x as f64 - c.x) * k) as i32;
                let y0 = ((f.y as f64 - c.y) * k) as i32;
                let x1 = ((f.x as f64 + f.w as f64 - c.x) * k) as i32;
                let y1 = ((f.y as f64 + f.h as f64 - c.y) * k) as i32;
                draw_rect(&mut scratch, ow as i32, oh as i32, (x0, y0), (x1, y1));
            }
        }
        self.scratch = scratch;
    }

    /// Renders the output picture as limited-range BT.601 I420 into `dst` (ow*oh*3/2), relit.
    fn render_i420(&mut self, size: Size, rgb: bool, dst: &mut [u8]) {
        let (ow, oh) = (self.s.output.w, self.s.output.h);
        let passthrough = self.passthrough(size);
        if !passthrough {
            self.scale_into_scratch(size);
        }
        let (ysz, csz) = ((ow * oh) as usize, (ow * oh / 4) as usize);
        let (y, rest) = dst[..ysz + 2 * csz].split_at_mut(ysz);
        let (u, v) = rest.split_at_mut(csz);
        let mut img = yuv::YuvPlanarImageMut {
            y_plane: yuv::BufferStoreMut::Borrowed(y),
            y_stride: ow,
            u_plane: yuv::BufferStoreMut::Borrowed(u),
            u_stride: ow / 2,
            v_plane: yuv::BufferStoreMut::Borrowed(v),
            v_stride: ow / 2,
            width: ow,
            height: oh,
        };
        let to_i420 = if rgb { yuv::rgba_to_yuv420 } else { yuv::bgra_to_yuv420 };
        let src: &[u8] = if passthrough { self.held_frame(size) } else { &self.scratch };
        to_i420(
            &mut img,
            src,
            ow * 4,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        )
        .unwrap();
        self.relight.apply_y(&mut dst[..ysz]);
    }

    /// PipeWire output: crop, scale, relight and convert into `dst`. Returns (bytes written, stride).
    fn render_pw(&mut self, size: Size, rgb: bool, dst: &mut [u8]) -> (u32, i32) {
        let (ow, oh) = (self.s.output.w, self.s.output.h);
        if self.out_fmt == VideoFormat::I420 {
            let need = (ow * oh * 3 / 2) as usize;
            if dst.len() < need {
                return (0, 0);
            }
            self.render_i420(size, rgb, dst);
            return (need as u32, ow as i32);
        }
        let need = (ow * oh * 4) as usize;
        if dst.len() < need {
            return (0, 0);
        }
        if self.passthrough(size) {
            dst[..need].copy_from_slice(self.held_frame(size));
        } else {
            self.scale_into_scratch(size);
            dst[..need].copy_from_slice(&self.scratch[..need]);
        }
        if rgb {
            // R,G,B,x camera -> B,G,R,x output.
            for px in dst[..need].chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        self.relight.apply_4ch(&mut dst[..need]);
        (need as u32, (ow * 4) as i32)
    }

    /// The PipeWire virtual camera wants a frame.
    fn on_pw_output(&mut self, out: &pw::stream::Stream) {
        if !self.has_frame() {
            return;
        }
        let Some((format, size)) = self.in_fmt else { return };
        // SAFETY: plain pw_stream API; `ob` is queued back below.
        let ob = unsafe { out.dequeue_raw_buffer() };
        if ob.is_null() {
            self.release_held(); // the app is slow: drop this frame
            return;
        }
        let t_start = self.held_since;
        // SAFETY: output buffers are mapped (MAP_BUFFERS) and ours until queued.
        unsafe {
            let od = &mut *(*(*ob).buffer).datas;
            if !od.data.is_null() {
                let dst = std::slice::from_raw_parts_mut(od.data as *mut u8, od.maxsize as usize);
                let (len, stride) = self.render_pw(size, convert::is_rgb_order(format), dst);
                let chunk = &mut *od.chunk;
                chunk.offset = 0;
                chunk.size = len;
                chunk.stride = stride;
                chunk.flags = 0;
            }
            if let Some(h) = find_header((*ob).buffer) {
                h.pts = monotonic_ns();
                h.flags = 0;
                h.seq = self.seq;
                h.dts_offset = 0;
            }
            out.queue_raw_buffer(ob);
        }
        self.seq += 1;
        self.release_held();
        self.stats.frame(t_start.elapsed().as_secs_f32() * 1e3);
        self.print_stats();
    }

    /// v4l2loopback output: render the held frame and write it.
    fn on_v4l2_output(&mut self) {
        let Some((format, size)) = self.in_fmt else { return };
        if !self.has_frame() {
            return;
        }
        let t_start = self.held_since;
        let (ow, oh) = (self.s.output.w as usize, self.s.output.h as usize);
        let mut i420 = std::mem::take(&mut self.i420);
        i420.resize(ow * oh * 3 / 2, 0);
        self.render_i420(size, convert::is_rgb_order(format), &mut i420);
        self.release_held();
        let (y, rest) = i420.split_at(ow * oh);
        let (u, v) = rest.split_at(ow * oh / 4);
        if let Out::V4l2 { yuyv, .. } = &mut self.out {
            sink_v4l2::i420_to_yuyv(y, u, v, ow, oh, yuyv);
        }
        self.i420 = i420;
        self.write_loopback(false);
        self.last_real_out = self.now();
        self.stats.frame(t_start.elapsed().as_secs_f32() * 1e3);
        self.print_stats();
    }

    /// Writes the rendered frame (or the placeholder) to the loopback device.
    fn write_loopback(&mut self, placeholder: bool) {
        let Out::V4l2 { sink, yuyv, placeholder: ph, write_errors } = &mut self.out else { return };
        let frame = if placeholder { &ph[..] } else { &yuyv[..] };
        if let Err(e) = sink.write_frame(frame) {
            *write_errors += 1;
            if *write_errors <= 3 || write_errors.is_multiple_of(100) {
                eprintln!("facelight: writing to {} failed: {e}", sink.path.display());
            }
            if matches!(e.raw_os_error(), Some(libc::ENODEV | libc::EBADF | libc::ENXIO)) {
                self.out_failed = true;
            }
        }
    }

    fn print_stats(&mut self) {
        let t = self.now();
        if !self.stats.due(t) {
            return;
        }
        let roi = match &self.roi {
            Some(r) => r.describe(),
            None if self.s.hw_ae => "unavailable".into(),
            None => "off".into(),
        };
        let line = self.stats.report(t, &roi, !self.framer.faces.is_empty());
        if self.s.verbose {
            eprintln!("{line}");
            if self.s.center_stage {
                let c = self.framer.crop();
                eprintln!(
                    "facelight: crop {:.0}x{:.0}+{:.0}+{:.0} (zoom {:.2}x)",
                    c.w,
                    c.h,
                    c.x,
                    c.y,
                    self.framer.zoom()
                );
            }
            eprintln!(
                "facelight: relight gamma {:.2}, face brightness {}",
                self.relight.gamma(),
                self.relight.face_luma().map(|l| format!("{l:.2}")).unwrap_or("-".into())
            );
        }
    }

    /// Opens the ROI controls for a capture session of `w`×`h` (logs once and carries on if not possible).
    fn start_roi(&mut self, w: u32, h: u32) {
        self.stop_roi();
        if !self.s.hw_ae {
            return;
        }
        let Some(path) = self.roi_dev.clone() else {
            if !std::mem::replace(&mut self.roi_warned, true) {
                eprintln!("facelight: no UVC camera node found for face-metered exposure; running without it");
            }
            return;
        };
        // A record left by a crashed run knows what to put back better than the camera's current value.
        let found = self
            .roi_state_file
            .as_deref()
            .and_then(ae_roi::read_active_device)
            .filter(|(p, _)| *p == path)
            .map(|(_, r)| r)
            .unwrap_or_default();
        match V4l2RoiDevice::open(&path, &found, &self.s.control_locks()) {
            Ok(dev) => {
                let mut map = dev.caps.sensor_map(self.s.roi_map);
                map.offset_x = self.s.roi_offset_x;
                map.offset_y = self.s.roi_offset_y;
                map.scale = self.s.roi_scale;
                let p = RoiParams {
                    expand: self.s.roi_expand,
                    max_hz: self.s.roi_max_hz,
                    deadzone_pos: self.s.roi_deadzone_pos,
                    deadzone_size: self.s.roi_deadzone_size,
                    hold_s: self.s.roi_hold,
                    ..Default::default()
                };
                if self.s.verbose {
                    let d = dev.caps.default;
                    eprintln!(
                        "facelight: face-metered exposure on {} (sensor {}x{}+{}+{}, min {:?}, max {:?})",
                        path.display(),
                        d.width,
                        d.height,
                        d.left,
                        d.top,
                        dev.caps.min.map(|r| (r.width, r.height)),
                        dev.caps.max.map(|r| (r.width, r.height)),
                    );
                }
                // Record the node before the first write, so even a SIGKILL can be undone exactly;
                // without a record nothing is changed.
                if let Err(e) = ae_roi::record_before_writing(self.roi_state_file.as_deref(), &dev) {
                    if !std::mem::replace(&mut self.roi_warned, true) {
                        eprintln!("facelight: {e}; leaving the camera's controls alone");
                    }
                    return;
                }
                self.roi = Some(HwAe::start(Box::new(dev), RoiController::new(p, map, w, h)));
            }
            Err(e) => {
                if !std::mem::replace(&mut self.roi_warned, true) {
                    eprintln!(
                        "facelight: face-metered exposure unavailable on {} ({e}); running without it",
                        path.display()
                    );
                }
            }
        }
    }

    /// Restores the camera's full-sensor metering and closes the control fd.
    fn stop_roi(&mut self) {
        if let Some(mut r) = self.roi.take() {
            r.shutdown();
            if r.restored()
                && let Some(f) = &self.roi_state_file
            {
                ae_roi::clear_active_device(f);
            }
        }
    }
}

/// # Safety
/// `buf` must be a valid, mapped `spa_buffer`.
unsafe fn find_header<'a>(buf: *mut spa_sys::spa_buffer) -> Option<&'a mut spa_sys::spa_meta_header> {
    unsafe {
        for i in 0..(*buf).n_metas as usize {
            let m = &*(*buf).metas.add(i);
            if m.type_ == spa_sys::SPA_META_Header
                && m.size as usize >= std::mem::size_of::<spa_sys::spa_meta_header>()
                && !m.data.is_null()
            {
                return Some(&mut *(m.data as *mut spa_sys::spa_meta_header));
            }
        }
        None
    }
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid pointer to a timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

fn draw_rect(img: &mut [u8], w: i32, h: i32, (x0, y0): (i32, i32), (x1, y1): (i32, i32)) {
    let (x0, x1) = (x0.clamp(0, w - 1), x1.clamp(0, w - 1));
    let (y0, y1) = (y0.clamp(0, h - 1), y1.clamp(0, h - 1));
    let mut put = |x: i32, y: i32| {
        let o = ((y * w + x) * 4) as usize;
        img[o..o + 4].copy_from_slice(&[0, 255, 0, 255]);
    };
    for t in 0..3 {
        for x in x0..=x1 {
            put(x, (y0 + t).min(h - 1));
            put(x, (y1 - t).max(0));
        }
        for y in y0..=y1 {
            put((x0 + t).min(w - 1), y);
            put((x1 - t).max(0), y);
        }
    }
}

// ------------------------------------------------------------------------ capture control

/// Main-loop watch handle for the camera fd (the fd itself is owned by `V4l2Capture`).
struct CapFd(std::os::fd::RawFd);
impl std::os::fd::AsRawFd for CapFd {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0
    }
}

/// Produces the output for the frame just taken (both capture backends).
fn emit_frame(state: &Rc<RefCell<State>>) {
    let mut st = state.borrow_mut();
    match st.pw_out.clone() {
        Some(out) => {
            let streaming = st.consumers;
            drop(st);
            if !streaming || out.trigger_process().is_err() {
                state.borrow_mut().release_held();
            }
        }
        None => {
            if st.consumers {
                st.on_v4l2_output();
            } else {
                st.release_held();
            }
        }
    }
}

fn start_direct_capture(state: &Rc<RefCell<State>>, mainloop: &'static pw::main_loop::MainLoopRc) {
    let mut st = state.borrow_mut();
    if st.capturing {
        return;
    }
    let Some(dev) = st.cam_dev.clone() else { return };
    st.last_retry = st.now();
    // Close before re-opening (after a failure), restoring the ROI first.
    st.cap_io = None;
    st.cap = None;
    st.stop_roi();
    eprintln!("facelight: virtual camera in use, opening camera {}", dev.display());
    let cap = match V4l2Capture::open(&dev, st.s.capture.w, st.s.capture.h, st.s.fps) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("facelight: cannot open camera {}: {e}; retrying", dev.display());
            st.cap_failed = true;
            return;
        }
    };
    let (format, size) = (cap.format, Size { w: cap.width, h: cap.height });
    eprintln!("facelight: camera streaming {} {size} (direct V4L2)", format.name());
    let fd = CapFd(cap.raw_fd());
    st.cap = Some(cap);
    st.cap_failed = false;
    st.in_fmt = Some((format, size));
    let aspect = st.s.output.w as f32 / st.s.output.h as f32;
    st.framer.reset(size.w, size.h, aspect);
    st.relight.reset();
    st.last_result = 0.0;
    st.last_step = 0.0;
    // After STREAMON: the ROI default now describes exactly the area this mode covers.
    st.start_roi(size.w, size.h);
    let s = state.clone();
    st.cap_io = Some(mainloop.loop_().add_io(fd, pw::spa::support::system::IoFlags::IN, move |_| {
        let ready = s.borrow_mut().on_direct_frame();
        if ready {
            emit_frame(&s);
        }
        if s.borrow().out_failed {
            mainloop.quit();
        }
    }));
    st.capturing = true;
    let now = st.now();
    st.stats = telemetry::Window::new(now);
}

fn start_capture(state: &Rc<RefCell<State>>, mainloop: &'static pw::main_loop::MainLoopRc) {
    if state.borrow().cam_dev.is_some() {
        return start_direct_capture(state, mainloop);
    }
    let (inp, mode) = {
        let st = state.borrow();
        if st.capturing {
            return;
        }
        (st.inp.clone(), st.mode)
    };
    let bytes = pod::mode_pod(&mode);
    let mut params = [Pod::from_bytes(&bytes).unwrap()];
    match inp.connect(Direction::Input, None, StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS, &mut params) {
        Ok(()) => {
            let mut st = state.borrow_mut();
            st.capturing = true;
            st.last_step = 0.0;
            let now = st.now();
            st.stats = telemetry::Window::new(now);
            eprintln!("facelight: virtual camera in use, opening camera");
        }
        Err(e) => eprintln!("facelight: could not connect to the camera: {e}"),
    }
}

fn stop_capture(state: &Rc<RefCell<State>>) {
    let inp = {
        let mut st = state.borrow_mut();
        if !st.capturing {
            return;
        }
        st.release_held();
        st.capturing = false;
        st.in_fmt = None;
        if st.cam_dev.is_some() {
            // Stop watching, STREAMOFF + close, and only then restore the ROI: the full sensor may
            // be refused while a narrower mode streams.
            st.cap_io = None;
            st.cap = None;
            st.cap_failed = false;
            st.stop_roi();
            None
        } else {
            Some(st.inp.clone())
        }
    };
    if let Some(inp) = inp {
        let _ = inp.disconnect();
        state.borrow_mut().stop_roi();
    }
    eprintln!("facelight: virtual camera idle, camera released");
}

// ------------------------------------------------------------------------ main

#[cfg(all(target_arch = "x86_64", feature = "avx2"))]
fn check_cpu() {
    if !(std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma")) {
        eprintln!(
            "facelight: this CPU lacks AVX2/FMA, which this build's face detector needs.\n\
             Rebuild with: cargo build --release --no-default-features"
        );
        std::process::exit(1);
    }
}
#[cfg(not(all(target_arch = "x86_64", feature = "avx2")))]
fn check_cpu() {}

/// Camera node for the ROI controls: explicit device > USB id > the chosen PipeWire node > first UVC camera.
fn resolve_roi_device(s: &Settings, hint: Option<&Path>) -> Option<PathBuf> {
    if let Some(d) = &s.v4l2_control_device {
        return Some(std::fs::canonicalize(d).unwrap_or_else(|_| d.clone()));
    }
    ae_roi::find_control_device(Path::new(SYSFS_V4L), s.camera_usb_id, hint)
}

enum Event {
    /// Number of loopback readers changed (or the device failed).
    Usage(std::io::Result<u32>),
}

fn main() {
    if let Err(e) = run() {
        eprintln!("facelight: {e}");
        std::process::exit(1);
    }
}

/// Blocks SIGINT/SIGTERM in the calling thread. Called first thing, so every thread started
/// later (YuNet, ROI, usage watcher, PipeWire's own) inherits the mask and the signals can only be
/// picked up by the main loop's signalfd → orderly shutdown that restores the camera.
fn block_shutdown_signals() {
    // SAFETY: plain sigset manipulation on a local set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let file = config::load_file(cli.config.as_deref())?;
    let s = config::resolve(&cli, file)?;
    if cli.print_config {
        println!("{s:#?}");
        return Ok(());
    }
    let roi_state_file = ae_roi::active_device_file(runtime_dir().as_deref(), &s.name);

    if cli.reset_roi {
        // Exactly the camera this instance changed (recorded at capture); else the configured one;
        // else, if a PipeWire source was chosen by name, we cannot tell which node it is: do nothing
        // rather than touch the wrong camera; else the only/first UVC camera.
        let recorded = roi_state_file.as_deref().and_then(ae_roi::read_active_device);
        let found = recorded.as_ref().map(|r| r.1.clone()).unwrap_or_default();
        let explicit = s.v4l2_control_device.is_some() || s.camera_usb_id.is_some();
        let dev = match recorded {
            Some((d, _)) => d,
            None if explicit => resolve_roi_device(&s, None).ok_or("configured ROI camera not found")?,
            None if s.source.is_some() => {
                println!("facelight: no ROI change recorded for this instance; nothing to reset");
                return Ok(());
            }
            None => resolve_roi_device(&s, None).ok_or("no UVC camera found")?,
        };
        let caps = ae_roi::finish_reset(roi_state_file.as_deref(), ae_roi::reset_device(&dev, &found))
            .map_err(|e| format!("{}: {e} (record kept; run --reset-roi again)", dev.display()))?;
        let d = caps.restore;
        println!("{}: ROI reset to {}x{}+{}+{}", dev.display(), d.width, d.height, d.left, d.top);
        for l in &caps.ctrls {
            println!("{}: control 0x{:08x} reset to {}", dev.display(), l.id, l.restore);
        }
        return Ok(());
    }
    // Before any thread exists (PipeWire, YuNet, ROI, usage watcher).
    block_shutdown_signals();
    ae_roi::install_panic_hook();
    check_cpu();

    if s.mode == RunMode::Control && !cli.list_cameras {
        let dev = match &s.source {
            Some(src) if src.starts_with("/dev/") => PathBuf::from(src),
            Some(src) => return Err(format!("--source \"{src}\": control mode needs a /dev/videoN camera node").into()),
            None => resolve_roi_device(&s, None).ok_or("no UVC camera found (set camera_usb_id or v4l2_control_device)")?,
        };
        return facelight::control::run(s, dev, roi_state_file);
    }

    // Resolve the loopback device first so discovery can skip it (sysfs only, opens nothing).
    let loopback_path = match s.sink {
        SinkKind::V4l2 => Some(match &s.v4l2_output {
            Some(p) => std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()),
            None => sink_v4l2::find_loopback(Path::new(SYSFS_V4L), &s.v4l2_label).ok_or_else(|| {
                format!(
                    "no v4l2loopback device labelled \"{}\"; is the v4l2loopback module loaded \
                     (see packaging/modprobe-facelight.conf), or pass --v4l2-output",
                    s.v4l2_label
                )
            })?,
        }),
        SinkKind::Pipewire => None,
    };

    pw::init();
    // The loop lives for the whole process; leaking it gives timers a 'static borrow.
    let mainloop: &'static pw::main_loop::MainLoopRc = Box::leak(Box::new(pw::main_loop::MainLoopRc::new(None)?));
    let context = pw::context::ContextRc::new(mainloop, None)?;
    let core = context.connect_rc(None).map_err(|e| format!("cannot connect to PipeWire ({e}); is it running?"))?;
    // Lost the PipeWire connection (e.g. PipeWire restarted): exit non-zero so a service manager restarts us.
    let fatal = Rc::new(Cell::new(false));
    let _core_listener = core
        .add_listener_local()
        .error({
            let fatal = fatal.clone();
            move |id, _seq, res, msg| {
                eprintln!("facelight: PipeWire error on object {id}: {msg} ({res})");
                if id == pw_sys::PW_ID_CORE && res == -libc::EPIPE {
                    fatal.set(true);
                    mainloop.quit();
                }
            }
        })
        .register();

    let direct = s.capture_backend == CaptureBackend::V4l2 && !cli.list_cameras;
    let want = (s.capture.w, s.capture.h);
    let (mode, target, roi_dev, cam_dev) = if direct {
        // Direct V4L2: no PipeWire discovery. --source may name the device node.
        let dev = match &s.source {
            Some(src) if src.starts_with("/dev/") => std::fs::canonicalize(src).unwrap_or_else(|_| PathBuf::from(src)),
            Some(src) => {
                return Err(format!(
                    "--source \"{src}\" is a PipeWire camera; use --capture-backend pipewire, or give a /dev/videoN \
                     (--v4l2-control-device / camera_usb_id also select the camera)"
                )
                .into());
            }
            None => resolve_roi_device(&s, None).ok_or("no UVC camera found (set camera_usb_id or v4l2_control_device)")?,
        };
        if loopback_path.as_deref() == Some(dev.as_path()) {
            return Err("the camera and the virtual camera are the same device".into());
        }
        eprintln!("facelight: using camera {} (direct V4L2)", dev.display());
        let mode = Mode { format: InFormat::Mjpg, width: want.0, height: want.1, rate: Some((s.fps, 1)) };
        (mode, String::new(), s.hw_ae.then(|| dev.clone()), Some(dev))
    } else {
        let found = discover(mainloop, &core, &s.name, loopback_path.as_deref())?;
        if cli.list_cameras {
            if found.cameras.is_empty() {
                println!("No cameras found.");
            }
            for (i, c) in found.cameras.iter().enumerate() {
                println!("{}{} (id {}, name {})", if i == 0 { "* " } else { "  " }, c.description, c.id, c.name);
                if let Some(p) = &c.v4l2_path {
                    println!("    device: {}", p.display());
                }
                match camera::choose(&c.modes, want) {
                    Some(m) => println!("    would use: {m}  ({} supported modes)", c.modes.len()),
                    None => println!("    no supported formats"),
                }
            }
            return Ok(());
        }
        if s.sink == SinkKind::Pipewire && found.own_node_exists {
            return Err(format!(
                "a PipeWire node named \"{}\" already exists; is facelight already running? \
                 (use --name for a second instance)",
                s.name
            )
            .into());
        }
        // Camera: explicit --source; else the PipeWire node of the configured control device; else the first.
        let configured_dev = (s.v4l2_control_device.is_some() || s.camera_usb_id.is_some())
            .then(|| resolve_roi_device(&s, None))
            .flatten();
        let usable = |c: &&CameraInfo| !c.modes.is_empty();
        let cam = match &s.source {
            Some(src) => found
                .cameras
                .iter()
                .find(|c| c.matches(src))
                .ok_or_else(|| format!("camera \"{src}\" not found; see --list-cameras"))?,
            None => configured_dev
                .as_ref()
                .and_then(|d| found.cameras.iter().filter(usable).find(|c| c.v4l2_path.as_ref() == Some(d)))
                .or_else(|| found.cameras.iter().find(usable))
                .ok_or("no usable camera found; see --list-cameras")?,
        };
        let mode = camera::choose(&cam.modes, want)
            .ok_or_else(|| format!("camera \"{}\" offers no supported formats", cam.description))?;
        eprintln!("facelight: using \"{}\" ({}), {mode}", cam.description, cam.name);
        let roi_dev = if s.hw_ae { resolve_roi_device(&s, cam.v4l2_path.as_deref()) } else { None };
        (mode, cam.name.clone(), roi_dev, None)
    };
    if s.verbose {
        eprintln!(
            "facelight: ROI control device: {}",
            roi_dev.as_ref().map(|p| p.display().to_string()).unwrap_or("none".into())
        );
    }

    let out_kind = match &loopback_path {
        Some(p) => {
            match sink_v4l2::check_module_version(Path::new("/sys/module/v4l2loopback/version"))? {
                Some(v) if s.verbose => eprintln!("facelight: v4l2loopback {v}"),
                Some(_) => {}
                None => eprintln!("facelight: v4l2loopback version unknown; on-demand camera needs 0.15 or newer"),
            }
            let sink = LoopbackSink::open(p, s.output.w, s.output.h, s.fps).map_err(|e| format!("{}: {e}", p.display()))?;
            let (w, h) = (s.output.w as usize, s.output.h as usize);
            let placeholder = sink_v4l2::placeholder_frame(w, h);
            // The first write makes us the producer: with exclusive_caps=1 apps now see a camera.
            sink.write_frame(&placeholder).map_err(|e| format!("{}: {e}", p.display()))?;
            eprintln!("facelight: virtual camera \"{}\" ready on {} (YUYV {}, {} fps)", sink.card, p.display(), s.output, s.fps);
            Out::V4l2 { yuyv: vec![0; sink.frame_len()], sink, placeholder, write_errors: 0 }
        }
        None => Out::PipeWire,
    };

    let inp = StreamRc::new(
        core.clone(),
        "facelight-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Camera",
            *pw::keys::NODE_NAME => format!("{}.capture", s.name),
            *pw::keys::TARGET_OBJECT => target.as_str(),
            // Never fall back to the default video source if the camera can't be linked: the
            // default could be our own virtual camera, which would loop frames into itself.
            "node.dont-fallback" => "true",
            // ...and ignore "move stream" overrides in the default metadata.
            "node.dont-move" => "true",
        },
    )?;
    let out = match out_kind {
        Out::PipeWire => Some(StreamRc::new(
            core.clone(),
            &s.name,
            pw::properties::properties! {
                *pw::keys::MEDIA_CLASS => "Video/Source",
                *pw::keys::MEDIA_ROLE => "Camera",
                *pw::keys::NODE_NAME => s.name.as_str(),
                *pw::keys::NODE_NICK => s.name.as_str(),
                *pw::keys::NODE_DESCRIPTION => s.description.as_str(),
            },
        )?),
        Out::V4l2 { .. } => None,
    };

    let params = Params { max_zoom: s.max_zoom.max(1.0), face_scale: s.face_scale.max(1.0), hold_s: s.hold };
    let relight = RelightParams {
        target: s.face_brightness.clamp(0.1, 0.9),
        strength: s.relight.clamp(0.0, 1.0),
        ..Default::default()
    };
    let (out_size, idle, fps) = (s.output, Duration::from_secs_f64(s.idle.max(0.001)), s.fps);
    let state = Rc::new(RefCell::new(State {
        det: Detector::new(s.threshold),
        framer: Framer::new(params),
        relight: Relight::new(relight),
        s,
        inp: inp.clone(),
        t0: Instant::now(),
        mode,
        cam_dev,
        cap: None,
        cap_io: None,
        cap_failed: false,
        last_retry: f64::NEG_INFINITY,
        frame_ready: false,
        pw_out: out.clone(),
        capturing: false,
        consumers: false,
        in_fmt: None,
        out_fmt: VideoFormat::Unknown,
        held: std::ptr::null_mut(),
        held_converted: false,
        held_since: Instant::now(),
        conv: Converter::default(),
        resizer: fr::Resizer::new(),
        scratch: Vec::new(),
        i420: Vec::new(),
        last_det: 0.0,
        last_result: 0.0,
        last_step: 0.0,
        seq: 0,
        convert_errors: 0,
        out: out_kind,
        last_real_out: f64::NEG_INFINITY,
        out_failed: false,
        roi_dev,
        roi: None,
        roi_warned: false,
        roi_state_file,
        idle_pending: false,
        stats: telemetry::Window::new(0.0),
    }));

    // Release the camera a little after the last app leaves (apps often reopen right away).
    let idle_timer = mainloop.loop_().add_timer({
        let s = state.clone();
        move |_| {
            let consumers = {
                let mut st = s.borrow_mut();
                st.idle_pending = false;
                st.consumers
            };
            if !consumers {
                stop_capture(&s);
            }
        }
    });
    let idle_timer: &'static _ = Box::leak(Box::new(idle_timer));

    // Camera went away while in use (unplugged, suspend/resume): retry every 2 s.
    let retry_timer = mainloop.loop_().add_timer({
        let s = state.clone();
        move |_| {
            if s.borrow().consumers {
                eprintln!("facelight: reconnecting camera");
                stop_capture(&s);
                start_capture(&s, mainloop);
            }
        }
    });
    let retry_timer: &'static _ = Box::leak(Box::new(retry_timer));

    // Loopback only: while a reader waits for the camera to start (or to come back), keep it fed
    // with the placeholder so apps don't time out. Runs only while someone is watching.
    let pump_timer = mainloop.loop_().add_timer({
        let s = state.clone();
        move |_| {
            let mut st = s.borrow_mut();
            let now = st.now();
            if st.consumers && now - st.last_real_out > 0.25 {
                st.write_loopback(true);
            }
            if st.out_failed {
                mainloop.quit();
            }
        }
    });
    let pump_timer: &'static _ = Box::leak(Box::new(pump_timer));

    // Direct capture: reopen the camera if it failed (unplugged, resume) while someone watches.
    let watchdog = mainloop.loop_().add_timer({
        let s = state.clone();
        move |_| {
            let retry = {
                let st = s.borrow();
                st.cam_dev.is_some() && st.consumers && (st.cap_failed || st.cap.is_none()) && st.now() - st.last_retry >= 2.0
            };
            if retry {
                stop_capture(&s);
                start_capture(&s, mainloop);
            }
        }
    });
    let _ = watchdog.update_timer(Some(Duration::from_secs(1)), Some(Duration::from_secs(1)));
    let frame_interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);

    // Reader count changes from the loopback watcher thread.
    let (tx, rx) = pw::channel::channel::<Event>();
    let _rx = rx.attach(mainloop.loop_(), {
        let (s, fatal) = (state.clone(), fatal.clone());
        move |ev| match ev {
            Event::Usage(Ok(n)) => {
                // Events and periodic re-checks repeat values: act on changes only, so the idle
                // timer is not re-armed forever.
                let (change, verbose, capturing, idle_pending) = {
                    let mut st = s.borrow_mut();
                    let change = sink_v4l2::usage_change(st.consumers, n);
                    if let Some(w) = change {
                        st.consumers = w;
                    }
                    (change, st.s.verbose, st.capturing, st.idle_pending)
                };
                if verbose && change.is_some() {
                    eprintln!("facelight: loopback readers: {n}");
                }
                match change {
                    Some(true) => {
                        let _ = idle_timer.update_timer(None, None);
                        s.borrow_mut().idle_pending = false;
                        let _ = pump_timer.update_timer(Some(frame_interval), Some(frame_interval));
                        start_capture(&s, mainloop);
                    }
                    Some(false) => {
                        let _ = pump_timer.update_timer(None, None);
                        if capturing {
                            let _ = idle_timer.update_timer(Some(idle), None);
                            s.borrow_mut().idle_pending = true;
                        }
                    }
                    // Nobody watching but the camera is still open and no timer pending: close it.
                    None if n == 0 && capturing && !idle_pending => {
                        let _ = idle_timer.update_timer(Some(idle), None);
                        s.borrow_mut().idle_pending = true;
                    }
                    None => {}
                }
            }
            Event::Usage(Err(e)) => {
                eprintln!("facelight: virtual camera device failed: {e}");
                fatal.set(true);
                mainloop.quit();
            }
        }
    });
    let _usage_watcher = match &state.borrow().out {
        Out::V4l2 { sink, .. } => Some(
            sink.watch_usage(move |r| {
                let _ = tx.send(Event::Usage(r));
            })
            .map_err(|e| {
                format!(
                    "cannot watch for apps on {} ({e}); facelight needs v4l2loopback 0.13 or newer \
                     to open the camera on demand",
                    sink.path.display()
                )
            })?,
        ),
        Out::PipeWire => None,
    };

    // ---- camera stream
    let _in_listener = inp
        .add_local_listener_with_user_data(())
        .state_changed({
            let s = state.clone();
            move |_, _, old, new| {
                let verbose = s.try_borrow().map(|st| st.s.verbose).unwrap_or(false);
                if verbose || matches!(new, StreamState::Error(_)) {
                    eprintln!("facelight: camera stream {old:?} -> {new:?}");
                }
                // `capturing` is cleared before deliberate disconnects, so Unconnected while still
                // capturing means the camera went away. Reconnecting from inside the stream's own
                // callback isn't allowed, so defer to the timer.
                let unexpected = match new {
                    StreamState::Error(_) => true,
                    StreamState::Unconnected => s.try_borrow().map(|st| st.capturing).unwrap_or(false),
                    _ => false,
                };
                if unexpected {
                    let _ = retry_timer.update_timer(Some(Duration::from_secs(2)), None);
                } else if matches!(new, StreamState::Streaming) {
                    let _ = retry_timer.update_timer(None, None);
                }
            }
        })
        .param_changed({
            let s = state.clone();
            move |_, _, pid, param| {
                let Some(param) = param else { return };
                if pid != ParamType::Format.as_raw() {
                    return;
                }
                let Some(m) = camera::parse_enum_format(param).into_iter().next() else {
                    eprintln!("facelight: camera negotiated an unsupported format");
                    return;
                };
                eprintln!("facelight: camera streaming {m}");
                let mut st = s.borrow_mut();
                st.in_fmt = Some((m.format, Size { w: m.width, h: m.height }));
                let aspect = st.s.output.w as f32 / st.s.output.h as f32;
                st.framer.reset(m.width, m.height, aspect);
                st.relight.reset();
                st.last_result = 0.0;
                st.start_roi(m.width, m.height);
            }
        })
        .process({
            let s = state.clone();
            move |_, _| {
                let trigger = s.borrow_mut().on_camera_frame();
                if trigger {
                    emit_frame(&s);
                }
                if s.borrow().out_failed {
                    mainloop.quit();
                }
            }
        })
        .register()?;

    // ---- PipeWire virtual camera stream (--sink pipewire)
    let _out_listener = match &out {
        Some(out) => {
            let listener = out
                .add_local_listener_with_user_data(())
                .state_changed({
                    let s = state.clone();
                    move |_, _, old, new| {
                        let streaming = matches!(new, StreamState::Streaming);
                        let verbose = {
                            let mut st = s.borrow_mut();
                            st.consumers = streaming;
                            st.s.verbose
                        };
                        if verbose || matches!(new, StreamState::Error(_)) {
                            eprintln!("facelight: virtual camera {old:?} -> {new:?}");
                        }
                        if streaming {
                            let _ = idle_timer.update_timer(None, None);
                            start_capture(&s, mainloop);
                        } else if s.borrow().capturing {
                            let _ = idle_timer.update_timer(Some(idle), None);
                        }
                    }
                })
                .param_changed({
                    let s = state.clone();
                    move |stream, _, pid, param| {
                        let Some(param) = param else { return };
                        if pid != ParamType::Format.as_raw() {
                            return;
                        }
                        let mut info = VideoInfoRaw::new();
                        if info.parse(param).is_err() {
                            return;
                        }
                        let i420 = info.format() == VideoFormat::I420;
                        let (w, h) = (out_size.w as i32, out_size.h as i32);
                        let (stride, size) = if i420 { (w, w * h * 3 / 2) } else { (w * 4, w * h * 4) };
                        s.borrow_mut().out_fmt = info.format();
                        if s.borrow().s.verbose {
                            eprintln!("facelight: app negotiated {:?} {w}x{h}", info.format());
                        }
                        let (buffers, meta) = (pod::buffers_pod(size, stride), pod::header_meta_pod());
                        let mut params = [Pod::from_bytes(&buffers).unwrap(), Pod::from_bytes(&meta).unwrap()];
                        if let Err(e) = stream.update_params(&mut params) {
                            eprintln!("facelight: update_params failed: {e}");
                        }
                    }
                })
                .process({
                    let s = state.clone();
                    move |stream, _| s.borrow_mut().on_pw_output(stream)
                })
                .register()?;
            let size = (out_size.w, out_size.h);
            let fmt_i420 = pod::raw_pod(&[VideoFormat::I420], size, Some((fps, 1)));
            let fmt_bgrx = pod::raw_pod(&[VideoFormat::BGRx], size, Some((fps, 1)));
            let mut params = [Pod::from_bytes(&fmt_i420).unwrap(), Pod::from_bytes(&fmt_bgrx).unwrap()];
            out.connect(Direction::Output, None, StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS, &mut params)?;
            eprintln!("facelight: virtual camera \"{}\" ready on PipeWire ({out_size})", state.borrow().s.description);
            Some(listener)
        }
        None => None,
    };

    let _sigint = mainloop.loop_().add_signal_local(pw::loop_::Signal::INT, || mainloop.quit());
    let _sigterm = mainloop.loop_().add_signal_local(pw::loop_::Signal::TERM, || mainloop.quit());
    mainloop.run();

    // Orderly shutdown: release the camera (restores its exposure window), stop watching.
    stop_capture(&state);
    state.borrow_mut().stop_roi();
    drop(_usage_watcher);
    if let Some(out) = &out {
        let _ = out.disconnect();
    }
    if fatal.get() || state.borrow().out_failed {
        return Err("lost PipeWire or the virtual camera device; exiting so the service restarts".into());
    }
    Ok(())
}
