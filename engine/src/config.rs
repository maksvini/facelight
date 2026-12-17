//! Settings: built-in defaults < `~/.config/facelight/config.toml` (optional) < command line.

use crate::ae_roi::MapMode;
use clap::Parser;
use fast_image_resize as fr;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub w: u32,
    pub h: u32,
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.w, self.h)
    }
}

pub fn parse_size(s: &str) -> Result<Size, String> {
    let (w, h) = s.split_once('x').ok_or("expected WIDTHxHEIGHT, e.g. 1280x720")?;
    let w: u32 = w.trim().parse().map_err(|_| "bad width")?;
    let h: u32 = h.trim().parse().map_err(|_| "bad height")?;
    if w < 16 || h < 16 || w % 2 == 1 || h % 2 == 1 {
        return Err("width and height must be even and at least 16".into());
    }
    Ok(Size { w, h })
}

#[derive(clap::ValueEnum, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Filter {
    Bilinear,
    CatmullRom,
    Lanczos3,
}

impl Filter {
    pub fn fr(self) -> fr::FilterType {
        match self {
            Filter::Bilinear => fr::FilterType::Bilinear,
            Filter::CatmullRom => fr::FilterType::CatmullRom,
            Filter::Lanczos3 => fr::FilterType::Lanczos3,
        }
    }
}

#[derive(clap::ValueEnum, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SinkKind {
    /// v4l2loopback device (works with every V4L2 app)
    V4l2,
    /// PipeWire camera node (apps that use PipeWire cameras)
    Pipewire,
}

#[derive(clap::ValueEnum, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureBackend {
    /// Read the camera node directly (V4L2 mmap)
    V4l2,
    /// Through a PipeWire camera node
    Pipewire,
}

#[derive(clap::ValueEnum, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RunMode {
    /// Tune the real camera while any app uses it (no virtual camera)
    Control,
    /// Publish a processed virtual camera (v4l2loopback or PipeWire node)
    Virtual,
}

/// Effective settings.
#[derive(Clone, Debug)]
pub struct Settings {
    pub mode: RunMode,
    pub lock_fps: bool,
    pub analysis_fps: f64,
    pub source: Option<String>,
    pub capture_backend: CaptureBackend,
    pub sink: SinkKind,
    pub v4l2_output: Option<PathBuf>,
    pub v4l2_label: String,
    pub capture: Size,
    pub output: Size,
    pub fps: u32,
    pub center_stage: bool,
    pub max_zoom: f32,
    pub face_scale: f32,
    pub hold: f32,
    pub filter: Filter,
    pub face_brightness: f32,
    pub relight: f32,
    pub det_fps: f64,
    pub det_width: u32,
    pub threshold: i32,
    pub idle: f64,
    pub name: String,
    pub description: String,
    pub hw_ae: bool,
    pub v4l2_control_device: Option<PathBuf>,
    pub camera_usb_id: Option<(u16, u16)>,
    pub roi_expand: f32,
    pub roi_max_hz: f32,
    pub roi_hold: f32,
    pub roi_deadzone_pos: f32,
    pub roi_deadzone_size: f32,
    pub roi_map: MapMode,
    pub roi_offset_x: f32,
    pub roi_offset_y: f32,
    pub roi_scale: f32,
    pub debug: bool,
    pub verbose: bool,
}

pub const DEFAULT_LABEL: &str = "Facelight Camera";

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: RunMode::Control,
            lock_fps: true,
            analysis_fps: 4.0,
            source: None,
            capture_backend: CaptureBackend::V4l2,
            sink: SinkKind::Pipewire,
            v4l2_output: None,
            v4l2_label: DEFAULT_LABEL.into(),
            capture: Size { w: 1280, h: 720 },
            output: Size { w: 1280, h: 720 },
            fps: 30,
            center_stage: false,
            max_zoom: 1.8,
            face_scale: 2.4,
            hold: 2.5,
            filter: Filter::Lanczos3,
            face_brightness: 0.48,
            // Gentle: the hardware ROI does the main work, this only lifts what is left.
            relight: 0.35,
            det_fps: 10.0,
            det_width: 224,
            threshold: 60,
            idle: 3.0,
            name: "facelight".into(),
            description: DEFAULT_LABEL.into(),
            hw_ae: true,
            v4l2_control_device: None,
            camera_usb_id: None,
            roi_expand: 1.35,
            roi_max_hz: 3.0,
            roi_hold: 1.5,
            roi_deadzone_pos: 0.05,
            roi_deadzone_size: 0.15,
            roi_map: MapMode::CenterCrop,
            roi_offset_x: 0.0,
            roi_offset_y: 0.0,
            roi_scale: 1.0,
            debug: false,
            verbose: false,
        }
    }
}

/// `config.toml`: every key optional, unknown keys are an error (catches typos).
#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub mode: Option<RunMode>,
    pub lock_fps: Option<bool>,
    pub analysis_fps: Option<f64>,
    pub source: Option<String>,
    pub capture_backend: Option<CaptureBackend>,
    pub sink: Option<SinkKind>,
    pub v4l2_output: Option<PathBuf>,
    pub v4l2_label: Option<String>,
    pub capture: Option<String>,
    pub output: Option<String>,
    pub fps: Option<u32>,
    pub center_stage: Option<bool>,
    pub max_zoom: Option<f32>,
    pub face_scale: Option<f32>,
    pub hold: Option<f32>,
    pub filter: Option<Filter>,
    pub face_brightness: Option<f32>,
    pub relight: Option<f32>,
    pub det_fps: Option<f64>,
    pub det_width: Option<u32>,
    pub threshold: Option<i32>,
    pub idle: Option<f64>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub hw_ae: Option<bool>,
    pub v4l2_control_device: Option<PathBuf>,
    pub camera_usb_id: Option<String>,
    pub roi_expand: Option<f32>,
    pub roi_max_hz: Option<f32>,
    pub roi_hold: Option<f32>,
    pub roi_deadzone_pos: Option<f32>,
    pub roi_deadzone_size: Option<f32>,
    pub roi_map: Option<MapMode>,
    pub roi_offset_x: Option<f32>,
    pub roi_offset_y: Option<f32>,
    pub roi_scale: Option<f32>,
    pub debug: Option<bool>,
    pub verbose: Option<bool>,
}

/// Command line. Every tunable is optional so the config file can provide it.
#[derive(Parser, Debug, Default)]
#[command(
    name = "facelight",
    version,
    about = "Face-metered exposure for webcams: while any app uses the camera, facelight meters \
             the camera's auto exposure on your face (default), or publishes a processed virtual camera",
    max_term_width = 100
)]
pub struct Cli {
    /// List cameras and the mode facelight would use, then exit
    #[arg(short, long)]
    pub list_cameras: bool,
    /// Put the camera's exposure window (ROI) back to the full sensor and exit
    #[arg(long)]
    pub reset_roi: bool,
    /// Print the effective settings and exit
    #[arg(long)]
    pub print_config: bool,
    /// Config file [default: $XDG_CONFIG_HOME/facelight/config.toml, if it exists]
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// control: tune the real camera while apps use it; virtual: publish a virtual camera [default: control]
    #[arg(long, value_enum)]
    pub mode: Option<RunMode>,
    /// Keep the camera at its full frame rate in dim light (exposure_dynamic_framerate=0) [default: true]
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub lock_fps: Option<bool>,
    /// Face detections per second in control mode [default: 4]
    #[arg(long)]
    pub analysis_fps: Option<f64>,

    /// Camera to use: node name, description or id from --list-cameras [default: first camera]
    #[arg(short, long)]
    pub source: Option<String>,
    /// How to read the camera: directly (v4l2) or through PipeWire (--source) [default: v4l2]
    #[arg(long, value_enum)]
    pub capture_backend: Option<CaptureBackend>,
    /// Where to publish the processed video [default: pipewire]
    #[arg(long, value_enum)]
    pub sink: Option<SinkKind>,
    /// v4l2loopback device to write to [default: the one labelled --v4l2-label]
    #[arg(long, value_name = "DEVICE")]
    pub v4l2_output: Option<PathBuf>,
    /// Card label of the v4l2loopback device [default: "Facelight Camera"]
    #[arg(long, value_name = "LABEL")]
    pub v4l2_label: Option<String>,
    /// Preferred camera resolution [default: 1280x720, or 1920x1080 with --center-stage]
    #[arg(short, long, value_parser = parse_size)]
    pub capture: Option<Size>,
    /// Virtual camera resolution [default: 1280x720]
    #[arg(short, long, value_parser = parse_size)]
    pub output: Option<Size>,
    /// Virtual camera frame rate advertised to apps [default: 30]
    #[arg(long)]
    pub fps: Option<u32>,

    /// Auto-framing ("Center Stage"): crop and follow the face [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub center_stage: Option<bool>,
    /// Maximum digital zoom with --center-stage [default: 1.8]
    #[arg(short = 'z', long)]
    pub max_zoom: Option<f32>,
    /// Shot height as a multiple of face height with --center-stage [default: 2.4]
    #[arg(short, long)]
    pub face_scale: Option<f32>,
    /// Seconds to hold the shot after losing the face [default: 2.5]
    #[arg(long)]
    pub hold: Option<f32>,
    /// Resampling filter when scaling [default: lanczos3]
    #[arg(long, value_enum)]
    pub filter: Option<Filter>,

    /// Target face brightness (0-1) for digital relighting [default: 0.48]
    #[arg(long)]
    pub face_brightness: Option<f32>,
    /// Digital relight strength (0 = off, 1 = full) [default: 0.35]
    #[arg(long)]
    pub relight: Option<f32>,
    /// Face detections per second [default: 10]
    #[arg(long)]
    pub det_fps: Option<f64>,
    /// Detector input width in pixels [default: 224]
    #[arg(long)]
    pub det_width: Option<u32>,
    /// Detector confidence threshold (0-100) [default: 60]
    #[arg(long)]
    pub threshold: Option<i32>,
    /// Seconds to keep the camera open after the last app stops watching [default: 3]
    #[arg(long)]
    pub idle: Option<f64>,
    /// PipeWire node name (with --sink pipewire) [default: facelight]
    #[arg(long)]
    pub name: Option<String>,
    /// Camera name shown in apps (with --sink pipewire) [default: "Facelight Camera"]
    #[arg(long)]
    pub description: Option<String>,

    /// Face-metered hardware exposure via the UVC ROI control [default: true]
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub hw_ae: Option<bool>,
    /// Camera node for the ROI controls (e.g. /dev/v4l/by-id/...) [default: auto]
    #[arg(long, value_name = "DEVICE")]
    pub v4l2_control_device: Option<PathBuf>,
    /// USB id of the camera for the ROI controls, e.g. 30c9:00f8 [default: auto]
    #[arg(long, value_name = "VID:PID")]
    pub camera_usb_id: Option<String>,
    /// Metering window = face box × this [default: 1.35]
    #[arg(long)]
    pub roi_expand: Option<f32>,
    /// Highest ROI update rate, Hz [default: 3]
    #[arg(long)]
    pub roi_max_hz: Option<f32>,
    /// Seconds without a face before metering the centre again [default: 1.5]
    #[arg(long)]
    pub roi_hold: Option<f32>,
    /// ROI deadzone: centre shift as a fraction of sensor width [default: 0.05]
    #[arg(long)]
    pub roi_deadzone_pos: Option<f32>,
    /// ROI deadzone: relative size change [default: 0.15]
    #[arg(long)]
    pub roi_deadzone_size: Option<f32>,
    /// How the capture frame sits on the sensor [default: center-crop]
    #[arg(long, value_enum)]
    pub roi_map: Option<MapMode>,
    /// Correction: shift the ROI by this many sensor pixels horizontally [default: 0]
    #[arg(long, allow_negative_numbers = true)]
    pub roi_offset_x: Option<f32>,
    /// Correction: shift the ROI by this many sensor pixels vertically [default: 0]
    #[arg(long, allow_negative_numbers = true)]
    pub roi_offset_y: Option<f32>,
    /// Correction: scale the mapping around the sensor centre [default: 1]
    #[arg(long)]
    pub roi_scale: Option<f32>,

    /// Draw detected faces into the output
    #[arg(short, long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub debug: Option<bool>,
    /// Print statistics every 5 seconds
    #[arg(short, long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub verbose: Option<bool>,
}

/// `$XDG_CONFIG_HOME/facelight/config.toml` (or `~/.config/...`).
pub fn default_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("facelight").join("config.toml"))
}

/// Reads the config file. A missing default file is fine; a missing explicit one, or any parse
/// error, is reported (silently ignoring a typo would be worse).
pub fn load_file(explicit: Option<&Path>) -> Result<FileConfig, String> {
    let (path, required) = match explicit {
        Some(p) => (p.to_owned(), true),
        None => match default_config_path() {
            Some(p) => (p, false),
            None => return Ok(FileConfig::default()),
        },
    };
    match std::fs::read_to_string(&path) {
        Ok(s) => parse_file(&s).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Ok(FileConfig::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn parse_file(s: &str) -> Result<FileConfig, String> {
    toml::from_str(s).map_err(|e| e.to_string())
}

/// Merges defaults < file < command line and validates.
pub fn resolve(cli: &Cli, file: FileConfig) -> Result<Settings, String> {
    let mut s = Settings::default();
    macro_rules! merge {
        ($($f:ident),* $(,)?) => { $( if let Some(v) = cli.$f.clone().or(file.$f) { s.$f = v; } )* };
    }
    merge!(
        mode, lock_fps, analysis_fps, capture_backend, sink, v4l2_label, fps, center_stage, max_zoom, face_scale, hold, filter, face_brightness, relight,
        det_fps, det_width, threshold, idle, name, description, hw_ae, roi_expand, roi_max_hz, roi_hold,
        roi_deadzone_pos, roi_deadzone_size, roi_map, roi_offset_x, roi_offset_y, roi_scale, debug, verbose,
    );
    s.source = cli.source.clone().or(file.source);
    s.v4l2_output = cli.v4l2_output.clone().or(file.v4l2_output);
    s.v4l2_control_device = cli.v4l2_control_device.clone().or(file.v4l2_control_device);
    if let Some(id) = cli.camera_usb_id.clone().or(file.camera_usb_id) {
        s.camera_usb_id = Some(crate::ae_roi::parse_usb_id(&id).map_err(|e| format!("camera_usb_id: {e}"))?);
    }
    let size = |key: &str, v: Option<String>| -> Result<Option<Size>, String> {
        v.map(|v| parse_size(&v).map_err(|e| format!("{key}: {e}"))).transpose()
    };
    s.output = cli.output.or(size("output", file.output)?).unwrap_or(s.output);
    let capture = cli.capture.or(size("capture", file.capture)?);
    // Without Center Stage there is nothing to crop: capture at the output size, no scaling.
    s.capture = capture.unwrap_or(if s.center_stage { Size { w: 1920, h: 1080 } } else { s.output });

    let check = |ok: bool, msg: &str| if ok { Ok(()) } else { Err(msg.to_owned()) };
    check((1..=120).contains(&s.fps), "fps must be 1..120")?;
    check(s.max_zoom.is_finite() && s.max_zoom >= 1.0, "max_zoom must be >= 1")?;
    check((0.0..=1.0).contains(&s.relight), "relight must be 0..1")?;
    check((0.1..=0.9).contains(&s.face_brightness), "face_brightness must be 0.1..0.9")?;
    check(s.det_fps > 0.0 && s.det_fps <= 60.0, "det_fps must be 0..60")?;
    check(s.idle >= 0.0, "idle must be >= 0")?;
    check(s.analysis_fps > 0.0 && s.analysis_fps <= 30.0, "analysis_fps must be 0..30")?;
    check(s.roi_expand >= 1.0 && s.roi_expand <= 4.0, "roi_expand must be 1..4")?;
    check(s.roi_max_hz > 0.0 && s.roi_max_hz <= 10.0, "roi_max_hz must be 0..10")?;
    check(s.roi_scale > 0.25 && s.roi_scale < 4.0, "roi_scale must be 0.25..4")?;
    check(s.roi_hold >= 0.0, "roi_hold must be >= 0")?;
    if !s.center_stage {
        s.max_zoom = 1.0;
    }
    Ok(s)
}

impl Settings {
    /// Controls held for a capture session: (V4L2 control id, value).
    pub fn control_locks(&self) -> Vec<(u32, i32)> {
        if self.lock_fps { vec![(crate::v4l2sys::V4L2_CID_EXPOSURE_AUTO_PRIORITY, 0)] } else { vec![] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("facelight").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn defaults_are_mvp_defaults() {
        let s = resolve(&cli(&[]), FileConfig::default()).unwrap();
        assert_eq!(s.mode, RunMode::Control);
        assert!(s.lock_fps);
        assert_eq!(s.control_locks().len(), 1);
        assert!(!s.center_stage);
        assert_eq!(s.max_zoom, 1.0);
        assert!(s.hw_ae);
        assert_eq!(s.sink, SinkKind::Pipewire);
        assert_eq!(s.capture, Size { w: 1280, h: 720 });
        assert_eq!(s.output, Size { w: 1280, h: 720 });
        assert!(s.relight < 0.5);
    }

    #[test]
    fn file_overrides_defaults_and_cli_overrides_file() {
        let f = parse_file("relight = 0.8\ncenter_stage = true\nroi_map = \"stretch\"\ncamera_usb_id = \"30c9:00f8\"").unwrap();
        let s = resolve(&cli(&["--relight", "0.1"]), f).unwrap();
        assert_eq!(s.relight, 0.1);
        assert!(s.center_stage);
        assert_eq!(s.capture, Size { w: 1920, h: 1080 });
        assert_eq!(s.max_zoom, 1.8);
        assert_eq!(s.roi_map, MapMode::Stretch);
        assert_eq!(s.camera_usb_id, Some((0x30c9, 0x00f8)));
    }

    #[test]
    fn bool_flags_can_be_switched_off_on_the_command_line() {
        let f = parse_file("hw_ae = true\ncenter_stage = true").unwrap();
        let s = resolve(&cli(&["--hw-ae=false", "--center-stage=false"]), f).unwrap();
        assert!(!s.hw_ae && !s.center_stage);
        let s = resolve(&cli(&["--center-stage"]), FileConfig::default()).unwrap();
        assert!(s.center_stage);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_errors() {
        assert!(parse_file("relihgt = 0.5").is_err());
        assert!(resolve(&cli(&[]), parse_file("capture = \"12x\"").unwrap()).is_err());
        assert!(resolve(&cli(&["--relight", "2"]), FileConfig::default()).is_err());
        assert!(resolve(&cli(&[]), parse_file("camera_usb_id = \"nope\"").unwrap()).is_err());
    }

    #[test]
    fn negative_offsets_parse() {
        let s = resolve(&cli(&["--roi-offset-y", "-40"]), FileConfig::default()).unwrap();
        assert_eq!(s.roi_offset_y, -40.0);
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../packaging/config.example.toml");
        let f = parse_file(text).unwrap();
        resolve(&cli(&[]), f).unwrap();
    }
}
