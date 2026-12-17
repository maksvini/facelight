//! Statistics for `--verbose`: printed every 5 s, costs nothing measurable otherwise.

use std::time::Duration;

/// CPU time used by the whole process (all threads).
pub fn process_cpu_time() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid pointer to a timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Nearest-rank percentile (`p` in 0..=100) of `v`; sorts `v`. 0 for an empty slice.
pub fn percentile(v: &mut [f32], p: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f32::total_cmp);
    let rank = ((p / 100.0) * v.len() as f32).ceil() as usize;
    v[rank.clamp(1, v.len()) - 1]
}

pub struct Window {
    pub start: f64,
    cpu_start: Duration,
    pub frames: u32,
    pub frame_ms: Vec<f32>,
    pub dets: u32,
    pub det_ms: f64,
    pub face_frames: u32,
}

impl Window {
    pub const PERIOD_S: f64 = 5.0;

    pub fn new(now: f64) -> Self {
        Self {
            start: now,
            cpu_start: process_cpu_time(),
            frames: 0,
            frame_ms: Vec::with_capacity(256),
            dets: 0,
            det_ms: 0.0,
            face_frames: 0,
        }
    }

    pub fn frame(&mut self, ms: f32) {
        self.frames += 1;
        if self.frame_ms.len() < 4096 {
            self.frame_ms.push(ms);
        }
    }

    pub fn detection(&mut self, ms: f64, faces: usize) {
        self.dets += 1;
        self.det_ms += ms;
        if faces > 0 {
            self.face_frames += 1;
        }
    }

    pub fn due(&self, now: f64) -> bool {
        now - self.start >= Self::PERIOD_S
    }

    /// Formats the window and starts a new one.
    pub fn report(&mut self, now: f64, roi: &str, face: bool) -> String {
        let dt = (now - self.start).max(1e-3);
        let cpu = (process_cpu_time().saturating_sub(self.cpu_start)).as_secs_f64();
        let line = format!(
            "facelight: {:.1} fps, frame {:.2}/{:.2} ms (p50/p95), detect {:.2} ms x{}, face {} ({}/{} detections), \
             ROI {}, CPU {:.1}% of one core",
            self.frames as f64 / dt,
            percentile(&mut self.frame_ms, 50.0),
            percentile(&mut self.frame_ms, 95.0),
            self.det_ms / self.dets.max(1) as f64,
            self.dets,
            if face { "yes" } else { "no" },
            self.face_frames,
            self.dets,
            roi,
            100.0 * cpu / dt,
        );
        *self = Self::new(now);
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let mut v: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        v.reverse();
        assert_eq!(percentile(&mut v, 50.0), 50.0);
        assert_eq!(percentile(&mut v, 95.0), 95.0);
        assert_eq!(percentile(&mut [7.0], 95.0), 7.0);
        assert_eq!(percentile(&mut [], 50.0), 0.0);
    }

    #[test]
    fn report_resets_window() {
        let mut w = Window::new(0.0);
        w.frame(2.0);
        w.detection(3.0, 1);
        assert!(w.due(5.0));
        let line = w.report(5.0, "face", true);
        assert!(line.contains("0.2 fps"), "{line}");
        assert_eq!(w.frames, 0);
        assert_eq!(w.start, 5.0);
    }
}
