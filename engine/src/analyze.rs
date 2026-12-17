//! Control mode: face detection on frames borrowed from the camera stream another app is using.
//!
//! The PipeWire callback copies a frame only when it is time for an analysis and the worker is
//! idle (a few times per second); every other frame is handed straight back. The worker turns the
//! frame into a small B,G,R image (MJPEG: decoded at 1/2..1/8 scale by libjpeg-turbo; YUY2:
//! sampled), runs YuNet and reports faces in camera-frame pixels with their brightness.

use crate::camera::InFormat;
use crate::detector::face_luma;
use crate::turbo;
use crate::yunet::{Face, YuNet};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Instant;

/// Thumbnail width the detector works on (at least; MJPEG scaling is in powers of two).
pub const THUMB_W: u32 = 300;

pub struct Job {
    pub data: Vec<u8>,
    pub format: InFormat,
    pub w: u32,
    pub h: u32,
    /// Bytes per row (raw formats).
    pub stride: usize,
}

pub struct Done {
    /// The job's buffer, to be reused.
    pub data: Vec<u8>,
    pub faces: Result<Vec<Face>, String>,
    pub ms: f64,
}

/// Whether frames in `format` can be analysed.
pub fn supported(format: InFormat) -> bool {
    matches!(format, InFormat::Mjpg | InFormat::Yuy2)
}

/// Samples a YUY2 frame (BT.601 limited range) into a B,G,R image `step` times smaller.
pub fn yuy2_to_bgr(data: &[u8], w: u32, h: u32, stride: usize, step: u32, out: &mut Vec<u8>) -> Option<(u32, u32)> {
    let step = step.max(1);
    let (tw, th) = (w / step, h / step);
    if tw == 0 || th == 0 || data.len() < stride * (h as usize - 1) + w as usize * 2 {
        return None;
    }
    out.clear();
    out.reserve((tw * th * 3) as usize);
    for ty in 0..th {
        let row = &data[(ty * step) as usize * stride..];
        for tx in 0..tw {
            let x = (tx * step) as usize;
            let y = row[x * 2] as f32 - 16.0;
            let pair = (x & !1) * 2;
            let (u, v) = (row[pair + 1] as f32 - 128.0, row[pair + 3] as f32 - 128.0);
            let c = 1.164 * y;
            let px = |v: f32| v.round().clamp(0.0, 255.0) as u8;
            out.extend_from_slice(&[px(c + 2.018 * u), px(c - 0.391 * u - 0.813 * v), px(c + 1.596 * v)]);
        }
    }
    Some((tw, th))
}

pub struct Analyzer {
    tx: Sender<Job>,
    rx: Receiver<Done>,
    spare: Option<Vec<u8>>,
}

impl Analyzer {
    pub fn new(threshold: i32) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Done>();
        std::thread::Builder::new()
            .name("facelight-analyze".into())
            .spawn(move || {
                let mut net = YuNet::new();
                let mut dec = turbo::Decoder::new();
                let mut bgr = Vec::new();
                let mut raw = Vec::new();
                for job in job_rx {
                    let t0 = Instant::now();
                    let thumb = match job.format {
                        InFormat::Mjpg => match dec.as_mut() {
                            Some(d) => d.decode_bgr(&job.data, THUMB_W, &mut bgr).map(|(w, h, _)| (w, h)),
                            None => Err("libjpeg-turbo unavailable".into()),
                        },
                        InFormat::Yuy2 => {
                            let step = (job.w / THUMB_W).max(1);
                            yuy2_to_bgr(&job.data, job.w, job.h, job.stride, step, &mut bgr).ok_or("short YUY2 frame".into())
                        }
                        f => Err(format!("{f:?} frames are not analysed")),
                    };
                    let faces = thumb.map(|(tw, th)| {
                        net.detect(&mut bgr, tw, th, &mut raw);
                        let (sx, sy) = (job.w as f32 / tw as f32, job.h as f32 / th as f32);
                        raw.iter()
                            .filter(|f| f.score >= threshold)
                            .map(|f| Face {
                                x: f.x * sx,
                                y: f.y * sy,
                                w: f.w * sx,
                                h: f.h * sy,
                                score: f.score,
                                luma: face_luma(&bgr, tw, th, f),
                            })
                            .collect()
                    });
                    let ms = t0.elapsed().as_secs_f64() * 1e3;
                    if done_tx.send(Done { data: job.data, faces, ms }).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn analysis thread");
        Self { tx: job_tx, rx: done_rx, spare: Some(Vec::new()) }
    }

    /// A buffer to fill, if the worker is idle.
    pub fn take_buffer(&mut self) -> Option<Vec<u8>> {
        self.spare.take()
    }

    /// Returns a buffer taken with [`Analyzer::take_buffer`] but not submitted.
    pub fn give_back(&mut self, data: Vec<u8>) {
        self.spare = Some(data);
    }

    pub fn submit(&mut self, job: Job) {
        let _ = self.tx.send(job);
    }

    /// Latest finished analysis, if any.
    pub fn poll(&mut self) -> Option<(Result<Vec<Face>, String>, f64)> {
        match self.rx.try_recv() {
            Ok(d) => {
                self.spare = Some(d.data);
                Some((d.faces, d.ms))
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grey_yuy2_samples_to_grey_bgr() {
        let (w, h) = (8u32, 4u32);
        let data = [126u8, 128].repeat((w * h) as usize);
        let mut out = Vec::new();
        let (tw, th) = yuy2_to_bgr(&data, w, h, (w * 2) as usize, 2, &mut out).unwrap();
        assert_eq!((tw, th), (4, 2));
        assert_eq!(out.len(), 4 * 2 * 3);
        assert!(out.iter().all(|&v| (125..=130).contains(&v)), "{out:?}");
    }

    #[test]
    fn short_yuy2_frame_is_rejected() {
        let mut out = Vec::new();
        assert!(yuy2_to_bgr(&[0; 10], 8, 4, 16, 1, &mut out).is_none());
    }
}
