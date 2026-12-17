//! facelight: face-aware webcam processing published as a virtual camera.
//!
//! The binary (`src/main.rs`) wires these modules to PipeWire and v4l2loopback; they are a library
//! so the framing simulator, tests and benchmarks can use them too.
//! Based on autoframe (MIT OR Apache-2.0); see docs/UPSTREAM.md in the repository.

pub mod ae_roi;
pub mod analyze;
pub mod camera;
pub mod capture_v4l2;
pub mod config;
pub mod control;
pub mod convert;
pub mod detector;
pub mod framer;
pub mod pod;
pub mod relight;
pub mod sim;
pub mod sink_v4l2;
pub mod telemetry;
pub mod turbo;
pub mod usage;
pub mod v4l2sys;
pub mod yunet;
