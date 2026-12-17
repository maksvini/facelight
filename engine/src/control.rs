//! Control mode (default): no virtual camera. Apps keep using the real camera; while any app
//! uses it, facelight meters the camera's own auto exposure on the face (UVC ROI) and holds the
//! frame rate, then puts every control back when the camera is released.
//!
//! ```text
//!  PipeWire registry (links camera → app) ──┐
//!  inotify /dev/videoN + /proc scan ────────┴─► UsageTracker ─► session start / stop
//!  session: camera node ─(second, passive consumer)─► every Nth frame ─► analysis thread (YuNet)
//!                                                                          └─► ROI controller ─► ROI thread ─► camera
//! ```
//! Idle: nothing is open, no timer runs; the process sleeps in the PipeWire loop.

use crate::ae_roi::{self, HwAe, RoiController, RoiParams, V4l2RoiDevice};
use crate::analyze::{self, Analyzer, Job};
use crate::camera::{self, InFormat};
use crate::config::Settings;
use crate::telemetry;
use crate::usage::{self, UsageTracker};
use pipewire as pw;
use pw::spa;
use pw::stream::{StreamFlags, StreamRc, StreamState};
use pw::sys as pw_sys;
use spa::param::ParamType;
use spa::sys as spa_sys;
use spa::utils::Direction;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Camera counted as in use this long before a session starts (apps probing devices open them
/// for a moment) ...
const ON_DELAY_S: f64 = 0.4;
/// ... and as released this long before the session ends (apps restart streams).
const OFF_DELAY_S: f64 = 1.0;
/// Control-loop tick while a session runs or a change is pending.
const TICK: Duration = Duration::from_millis(100);

enum Event {
    /// Other processes holding the device node open (direct V4L2 apps).
    Holders(usize),
}

struct Session {
    roi: Option<HwAe>,
    stream: Option<StreamRc>,
    _listener: Option<pw::stream::StreamListener<()>>,
    analyzer: Analyzer,
    fmt: Option<(InFormat, u32, u32)>,
    last_submit: f64,
    fallback_logged: bool,
    // statistics
    stats_start: f64,
    cpu_start: Duration,
    frames: u32,
    analyses: u32,
    analysis_ms: f64,
    faces_seen: u32,
    face_luma: Vec<f32>,
}

struct Ctl {
    s: Settings,
    dev: PathBuf,
    state_file: Option<PathBuf>,
    t0: Instant,
    analyzer_name: String,
    /// node id → node.name (all nodes; needed to recognise our own analysis stream).
    nodes: HashMap<u32, String>,
    /// The camera's PipeWire node (id, name), if PipeWire exposes it.
    camera: Option<(u32, String)>,
    /// link id → (output node, input node).
    links: HashMap<u32, (u32, u32)>,
    direct: usize,
    tracker: UsageTracker,
    session: Option<Session>,
    warned_no_roi: bool,
}

impl Ctl {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    /// Apps linked to the camera node through PipeWire (not counting ourselves).
    fn pw_users(&self) -> usize {
        let Some((cam, _)) = &self.camera else { return 0 };
        self.links
            .values()
            .filter(|(o, i)| o == cam && self.nodes.get(i).is_none_or(|n| *n != self.analyzer_name))
            .count()
    }

    fn observe(&mut self) {
        let t = self.now();
        let in_use = self.pw_users() > 0 || self.direct > 0;
        self.tracker.observe(in_use, t);
    }
}

/// Builds the camera-node matcher: PipeWire's V4L2 source for `dev`.
fn is_camera_node(props: &spa::utils::dict::DictRef, dev: &Path) -> bool {
    if props.get("media.class") != Some("Video/Source") {
        return false;
    }
    let path = props.get("api.v4l2.path").or_else(|| props.get("object.path").and_then(|p| p.strip_prefix("v4l2:")));
    path.is_some_and(|p| {
        let p = Path::new(p);
        p == dev || std::fs::canonicalize(p).is_ok_and(|c| c == dev)
    })
}

/// Mapped data of a dequeued buffer's first plane (compressed: only the used bytes).
///
/// # Safety
/// `b` must be dequeued from a stream connected with `MAP_BUFFERS` and not yet queued back.
unsafe fn first_plane<'a>(b: *mut pw_sys::pw_buffer, compressed: bool) -> Option<(&'a [u8], usize)> {
    unsafe {
        let buf = (*b).buffer;
        if buf.is_null() || (*buf).n_datas == 0 {
            return None;
        }
        let d = &*(*buf).datas;
        if d.data.is_null() || d.chunk.is_null() {
            return None;
        }
        let c = &*d.chunk;
        if (c.flags & spa_sys::SPA_CHUNK_FLAG_CORRUPTED as i32) != 0 || c.size == 0 {
            return None;
        }
        let offset = (c.offset % d.maxsize.max(1)) as usize;
        let len = if compressed { (c.size as usize).min(d.maxsize as usize - offset) } else { d.maxsize as usize - offset };
        Some((std::slice::from_raw_parts((d.data as *const u8).add(offset), len), c.stride.max(0) as usize))
    }
}

fn start_session(ctl: &Rc<RefCell<Ctl>>) {
    let mut c = ctl.borrow_mut();
    if c.session.is_some() {
        return;
    }
    let found = c
        .state_file
        .as_deref()
        .and_then(ae_roi::read_active_device)
        .filter(|(p, _)| *p == c.dev)
        .map(|(_, r)| r)
        .unwrap_or_default();
    let mut roi = None;
    match V4l2RoiDevice::open(&c.dev, &found, &c.s.control_locks()) {
        Ok(dev) => {
            let (w, h) = dev.capture_size().unwrap_or((1280, 720));
            let mut map = dev.caps.sensor_map(c.s.roi_map);
            map.offset_x = c.s.roi_offset_x;
            map.offset_y = c.s.roi_offset_y;
            map.scale = c.s.roi_scale;
            let p = RoiParams {
                expand: c.s.roi_expand,
                max_hz: c.s.roi_max_hz,
                deadzone_pos: c.s.roi_deadzone_pos,
                deadzone_size: c.s.roi_deadzone_size,
                hold_s: c.s.roi_hold,
                ..Default::default()
            };
            match ae_roi::record_before_writing(c.state_file.as_deref(), &dev) {
                Ok(()) => {}
                Err(e) => {
                    if !std::mem::replace(&mut c.warned_no_roi, true) {
                        eprintln!("facelight: {e}; leaving the camera's controls alone");
                    }
                    drop(dev);
                    return finish_start(&mut c, None);
                }
            }
            if c.s.verbose {
                let locks: Vec<String> =
                    dev.caps.ctrls.iter().map(|l| format!("0x{:08x}: {} -> {}", l.id, l.restore, l.value)).collect();
                eprintln!("facelight: camera mode {w}x{h}; controls held: [{}]", locks.join(", "));
            }
            roi = Some(HwAe::start(Box::new(dev), RoiController::new(p, map, w, h)));
        }
        Err(e) => {
            if !std::mem::replace(&mut c.warned_no_roi, true) {
                eprintln!("facelight: cannot meter exposure on {} ({e}); watching only", c.dev.display());
            }
        }
    }
    finish_start(&mut c, roi);
}

fn finish_start(c: &mut Ctl, roi: Option<HwAe>) {
    let now = c.now();
    let threshold = c.s.threshold;
    c.session = Some(Session {
        roi,
        stream: None,
        _listener: None,
        analyzer: Analyzer::new(threshold),
        fmt: None,
        last_submit: f64::NEG_INFINITY,
        fallback_logged: false,
        stats_start: now,
        cpu_start: telemetry::process_cpu_time(),
        frames: 0,
        analyses: 0,
        analysis_ms: 0.0,
        faces_seen: 0,
        face_luma: Vec::new(),
    });
    eprintln!("facelight: camera in use, face-metered exposure on {}", c.dev.display());
}

/// Joins the camera node as a second, passive consumer (frames for the face detector).
fn connect_analysis(ctl: &Rc<RefCell<Ctl>>, core: &pw::core::CoreRc) {
    let (target, name) = {
        let c = ctl.borrow();
        let Some(sess) = &c.session else { return };
        if sess.stream.is_some() {
            return;
        }
        let Some((_, target)) = c.camera.clone() else { return };
        (target, c.analyzer_name.clone())
    };
    let stream = match StreamRc::new(
        core.clone(),
        &name,
        pw::properties::properties! {
            // Without media.type the session manager cannot match the camera ("target not found").
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Camera",
            *pw::keys::NODE_NAME => name.as_str(),
            *pw::keys::TARGET_OBJECT => target.as_str(),
            "node.dont-fallback" => "true",
            "node.dont-move" => "true",
            // Not "node.passive": a passive link stays paused on this PipeWire (1.6). Our own link
            // is not counted as a user (see `Ctl::pw_users`), so we still leave when the app does.
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("facelight: cannot create the analysis stream: {e}");
            return;
        }
    };
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let ctl = ctl.clone();
            move |_, _, old, new| {
                let verbose = ctl.try_borrow().map(|c| c.s.verbose).unwrap_or(false);
                if verbose || matches!(new, StreamState::Error(_)) {
                    eprintln!("facelight: analysis stream {old:?} -> {new:?}");
                }
            }
        })
        .param_changed({
            let ctl = ctl.clone();
            move |_, _, pid, param| {
                let Some(param) = param else { return };
                if pid != ParamType::Format.as_raw() {
                    return;
                }
                let Some(m) = camera::parse_enum_format(param).into_iter().next() else { return };
                let mut c = ctl.borrow_mut();
                let verbose = c.s.verbose;
                if let Some(sess) = c.session.as_mut() {
                    if verbose || !analyze::supported(m.format) {
                        eprintln!(
                            "facelight: camera streams {m}{}",
                            if analyze::supported(m.format) { "" } else { "; not analysed, metering the centre" }
                        );
                    }
                    sess.fmt = Some((m.format, m.width, m.height));
                    if let Some(r) = sess.roi.as_mut() {
                        r.set_frame(m.width, m.height);
                    }
                }
            }
        })
        .process({
            let ctl = ctl.clone();
            move |stream, _| on_frame(&ctl, stream)
        })
        .register();
    let listener = match listener {
        Ok(l) => l,
        Err(e) => {
            eprintln!("facelight: analysis stream listener failed: {e}");
            return;
        }
    };
    // No format offered: accept whatever the app already negotiated with the camera.
    if let Err(e) = stream.connect(Direction::Input, None, StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS, &mut []) {
        eprintln!("facelight: cannot join the camera stream: {e}");
        return;
    }
    let mut c = ctl.borrow_mut();
    if let Some(sess) = c.session.as_mut() {
        sess.stream = Some(stream);
        sess._listener = Some(listener);
    }
}

/// A camera frame: hand it back at once unless an analysis is due and the worker is free.
fn on_frame(ctl: &Rc<RefCell<Ctl>>, stream: &pw::stream::Stream) {
    let mut c = ctl.borrow_mut();
    let t = c.now();
    let interval = 1.0 / c.s.analysis_fps;
    let mut newest: *mut pw_sys::pw_buffer = std::ptr::null_mut();
    loop {
        // SAFETY: plain pw_stream API; every dequeued buffer is queued back exactly once.
        let b = unsafe { stream.dequeue_raw_buffer() };
        if b.is_null() {
            break;
        }
        if !newest.is_null() {
            unsafe { stream.queue_raw_buffer(newest) };
        }
        newest = b;
    }
    if newest.is_null() {
        return;
    }
    if let Some(sess) = c.session.as_mut() {
        sess.frames += 1;
        if let Some((format, w, h)) = sess.fmt
            && analyze::supported(format)
            && t - sess.last_submit >= interval
            && let Some(mut data) = sess.analyzer.take_buffer()
        {
            // SAFETY: `newest` is ours until queued back below.
            match unsafe { first_plane(newest, format == InFormat::Mjpg) } {
                Some((bytes, stride)) => {
                    data.clear();
                    data.extend_from_slice(bytes);
                    let stride = if stride == 0 { w as usize * 2 } else { stride };
                    sess.analyzer.submit(Job { data, format, w, h, stride });
                    sess.last_submit = t;
                }
                None => sess.analyzer.give_back(data),
            }
        }
    }
    unsafe { stream.queue_raw_buffer(newest) };
}

impl Session {
    fn take_stream(&mut self) -> Option<(StreamRc, Option<pw::stream::StreamListener<()>>)> {
        let s = self.stream.take()?;
        self.fmt = None;
        Some((s, self._listener.take()))
    }
}

/// Arms the control tick only on idle ↔ busy changes.
#[derive(Default, Debug)]
pub struct TickGate {
    armed: bool,
}

impl TickGate {
    /// Returns the new state when the timer must be (re)armed or disarmed.
    pub fn update(&mut self, busy: bool) -> Option<bool> {
        (busy != self.armed).then(|| {
            self.armed = busy;
            busy
        })
    }
}

fn stop_session(ctl: &Rc<RefCell<Ctl>>) {
    let sess = ctl.borrow_mut().session.take();
    let Some(mut sess) = sess else { return };
    if let Some(s) = sess.stream.take() {
        let _ = s.disconnect();
    }
    drop(sess._listener.take());
    if let Some(mut r) = sess.roi.take() {
        r.shutdown();
        if r.restored()
            && let Some(f) = &ctl.borrow().state_file
        {
            ae_roi::clear_active_device(f);
        }
    }
    eprintln!("facelight: camera released, controls restored");
}

/// The 100 ms control tick (armed only while a session runs or a change is pending).
fn tick(ctl: &Rc<RefCell<Ctl>>, core: &pw::core::CoreRc) -> bool {
    let t = ctl.borrow().now();
    let flip = ctl.borrow_mut().tracker.poll(t);
    match flip {
        Some(true) => start_session(ctl),
        Some(false) => stop_session(ctl),
        None => {}
    }
    let want_stream = {
        let c = ctl.borrow();
        c.session.as_ref().is_some_and(|s| s.stream.is_none()) && c.pw_users() > 0 && c.camera.is_some()
    };
    if want_stream {
        connect_analysis(ctl, core);
    }
    let mut c = ctl.borrow_mut();
    let verbose = c.s.verbose;
    let direct = c.direct;
    let pw_users = c.pw_users();
    if let Some(sess) = c.session.as_mut() {
        if let Some((faces, ms)) = sess.analyzer.poll() {
            match faces {
                Ok(faces) => {
                    sess.analyses += 1;
                    sess.analysis_ms += ms;
                    if let Some(f) = faces.iter().max_by(|a, b| a.h.total_cmp(&b.h)) {
                        sess.faces_seen += 1;
                        sess.face_luma.push(f.luma);
                    }
                    if let Some(r) = sess.roi.as_mut() {
                        r.on_faces(&faces, t);
                    }
                }
                Err(e) => {
                    if !std::mem::replace(&mut sess.fallback_logged, true) {
                        eprintln!("facelight: frame analysis failed ({e}); metering the centre");
                    }
                }
            }
        }
        if sess.stream.is_none() && direct > 0 && pw_users == 0 && !std::mem::replace(&mut sess.fallback_logged, true) {
            eprintln!("facelight: an app opened the camera directly; no frames to analyse, metering the centre");
        }
        if let Some(r) = sess.roi.as_mut() {
            r.step(t);
        }
        if t - sess.stats_start >= telemetry::Window::PERIOD_S {
            let roi = sess.roi.as_ref().map(|r| r.describe()).unwrap_or("off".into());
            let face = telemetry::percentile(&mut sess.face_luma, 50.0);
            let dt = t - sess.stats_start;
            let cpu_now = telemetry::process_cpu_time();
            let cpu = 100.0 * cpu_now.saturating_sub(sess.cpu_start).as_secs_f64() / dt;
            let line = format!(
                "facelight: camera {:.1} fps, analysis {:.1}/s ({:.1} ms), face in {}/{} (brightness {:.2}), \
                 ROI {roi}, CPU {cpu:.1}% of one core",
                sess.frames as f64 / dt,
                sess.analyses as f64 / dt,
                sess.analysis_ms / sess.analyses.max(1) as f64,
                sess.faces_seen,
                sess.analyses,
                face,
            );
            if verbose {
                eprintln!("{line}");
            }
            sess.stats_start = t;
            sess.cpu_start = cpu_now;
            sess.frames = 0;
            sess.analyses = 0;
            sess.analysis_ms = 0.0;
            sess.faces_seen = 0;
            sess.face_luma.clear();
        }
    }
    c.session.is_some() || c.tracker.pending(t).is_some()
}

/// Runs control mode until SIGINT/SIGTERM. `dev`: the camera's V4L2 node.
pub fn run(s: Settings, dev: PathBuf, state_file: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let dev = std::fs::canonicalize(&dev).unwrap_or(dev);
    eprintln!("facelight: control mode for camera {} (no virtual camera)", dev.display());
    pw::init();
    let mainloop: &'static pw::main_loop::MainLoopRc = Box::leak(Box::new(pw::main_loop::MainLoopRc::new(None)?));
    let context = pw::context::ContextRc::new(mainloop, None)?;
    let core = context.connect_rc(None).map_err(|e| format!("cannot connect to PipeWire ({e}); is it running?"))?;
    let fatal = Rc::new(std::cell::Cell::new(false));
    let _core_listener = core
        .add_listener_local()
        .error({
            let fatal = fatal.clone();
            move |id, _seq, res, msg| {
                if id == pw_sys::PW_ID_CORE && res == -libc::EPIPE {
                    eprintln!("facelight: lost PipeWire: {msg}");
                    fatal.set(true);
                    mainloop.quit();
                }
            }
        })
        .register();

    let analyzer_name = format!("{}.analyzer", s.name);
    let ctl = Rc::new(RefCell::new(Ctl {
        s,
        dev: dev.clone(),
        state_file,
        t0: Instant::now(),
        analyzer_name,
        nodes: HashMap::new(),
        camera: None,
        links: HashMap::new(),
        direct: 0,
        tracker: UsageTracker::new(ON_DELAY_S, OFF_DELAY_S),
        session: None,
        warned_no_roi: false,
    }));

    // The control tick runs only while a session is open or a change is pending: idle = no timer.
    type Slot = Rc<std::cell::OnceCell<&'static pw::loop_::TimerSource<'static>>>;
    let slot: Slot = Rc::default();
    let gate: Rc<RefCell<TickGate>> = Rc::default();
    let arm = {
        let slot = slot.clone();
        move |busy: bool| {
            // Only an idle → busy change arms the timer: PipeWire events must not push the next
            // tick back (it runs on its own 100 ms period while busy).
            if gate.borrow_mut().update(busy).is_some()
                && let Some(t) = slot.get()
            {
                let _ = if busy { t.update_timer(Some(TICK), Some(TICK)) } else { t.update_timer(None, None) };
            }
        }
    };
    let arm = Rc::new(arm);
    let timer = mainloop.loop_().add_timer({
        let (ctl, core, arm) = (ctl.clone(), core.clone(), arm.clone());
        move |_| {
            let busy = tick(&ctl, &core);
            if !busy {
                arm(false);
            }
        }
    });
    let _ = slot.set(Box::leak(Box::new(timer)));
    let rearm = {
        let (ctl, arm) = (ctl.clone(), arm.clone());
        Rc::new(move || {
            let busy = {
                let c = ctl.borrow();
                c.session.is_some() || c.tracker.pending(c.now()).is_some()
            };
            if busy {
                arm(true);
            }
        })
    };

    let registry = core.get_registry_rc()?;
    let _rl = registry
        .add_listener_local()
        .global({
            let (ctl, rearm) = (ctl.clone(), rearm.clone());
            move |g| {
                let Some(props) = g.props else { return };
                let mut c = ctl.borrow_mut();
                match g.type_ {
                    pw::types::ObjectType::Node => {
                        let name = props.get("node.name").unwrap_or_default().to_owned();
                        if is_camera_node(props, &c.dev) {
                            if c.s.verbose {
                                eprintln!("facelight: camera PipeWire node {} ({name})", g.id);
                            }
                            c.camera = Some((g.id, name.clone()));
                        }
                        c.nodes.insert(g.id, name);
                    }
                    pw::types::ObjectType::Link => {
                        let id = |k: &str| props.get(k).and_then(|v| v.parse::<u32>().ok());
                        if let (Some(o), Some(i)) = (id("link.output.node"), id("link.input.node")) {
                            c.links.insert(g.id, (o, i));
                        }
                    }
                    _ => return,
                }
                c.observe();
                drop(c);
                rearm();
            }
        })
        .global_remove({
            let (ctl, rearm) = (ctl.clone(), rearm.clone());
            move |id| {
                let mut c = ctl.borrow_mut();
                c.links.remove(&id);
                c.nodes.remove(&id);
                if c.camera.as_ref().is_some_and(|(cid, _)| *cid == id) {
                    c.camera = None;
                }
                c.observe();
                // The last app left: let go of the stream now (an app switching to direct V4L2
                // must not find the camera busy); the controls are restored after the debounce.
                let pw_users = c.pw_users();
                let taken = c.session.as_mut().filter(|_| pw_users == 0).and_then(Session::take_stream);
                drop(c);
                if let Some((stream, listener)) = taken {
                    let _ = stream.disconnect();
                    drop(listener);
                }
                rearm();
            }
        })
        .register();

    let (tx, rx) = pw::channel::channel::<Event>();
    let _rx = rx.attach(mainloop.loop_(), {
        let (ctl, rearm) = (ctl.clone(), rearm.clone());
        move |ev| match ev {
            Event::Holders(n) => {
                {
                    let mut c = ctl.borrow_mut();
                    if c.s.verbose && n != c.direct {
                        eprintln!("facelight: processes holding {} directly: {n}", c.dev.display());
                    }
                    c.direct = n;
                    c.observe();
                }
                rearm();
            }
        }
    });
    usage::watch_device(dev.clone(), 3, move |n| {
        let _ = tx.send(Event::Holders(n));
    })
    .map_err(|e| format!("cannot watch {} ({e})", dev.display()))?;

    let _sigint = mainloop.loop_().add_signal_local(pw::loop_::Signal::INT, || mainloop.quit());
    let _sigterm = mainloop.loop_().add_signal_local(pw::loop_::Signal::TERM, || mainloop.quit());
    mainloop.run();

    stop_session(&ctl);
    if fatal.get() {
        return Err("lost PipeWire; exiting so the service restarts".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_events_do_not_push_the_tick_back() {
        let mut g = TickGate::default();
        assert_eq!(g.update(true), Some(true)); // armed once
        for _ in 0..100 {
            assert_eq!(g.update(true), None); // a storm of registry events: no re-arm
        }
        assert_eq!(g.update(false), Some(false));
        assert_eq!(g.update(false), None);
    }

    #[test]
    fn release_is_polled_on_time_despite_events() {
        // The tick polls every 100 ms while armed; events only feed observations.
        let mut u = UsageTracker::new(ON_DELAY_S, OFF_DELAY_S);
        u.observe(true, 0.0);
        assert_eq!(u.poll(0.5), Some(true));
        u.observe(false, 1.0);
        let mut t = 1.0;
        let mut released = None;
        while t < 3.0 {
            u.observe(false, t + 0.01); // unrelated PipeWire churn
            if u.poll(t) == Some(false) {
                released = Some(t);
                break;
            }
            t += TICK.as_secs_f64();
        }
        let r = released.expect("released");
        assert!(r >= 2.0 - 1e-9 && r < 2.0 + TICK.as_secs_f64() + 1e-9, "released at {r}");
    }
}
