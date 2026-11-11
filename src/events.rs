//! Event gate + detectors (v0.4.0 adaptive recording).
//!
//! The gate is a tiny piece of shared state both capture and audio threads
//! feed and read: "has a motion or sound event happened within post-roll?".
//! Idle/full-rate scheduling hangs entirely off that — the writer never knows.

use crate::log;
use image::RgbImage;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EventKind {
    Motion,
    Sound,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::Motion => "motion",
            EventKind::Sound => "sound",
        }
    }
}

pub struct EventGate {
    last_motion_ms: AtomicU64,
    last_sound_ms: AtomicU64,
    events: AtomicU64,
}

impl EventGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            last_motion_ms: AtomicU64::new(0),
            last_sound_ms: AtomicU64::new(0),
            events: AtomicU64::new(0),
        })
    }

    pub fn trigger(&self, kind: EventKind, now_ms: u64) {
        match kind {
            EventKind::Motion => self.last_motion_ms.store(now_ms, Ordering::Relaxed),
            EventKind::Sound => self.last_sound_ms.store(now_ms, Ordering::Relaxed),
        }
        self.events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn active(&self, now_ms: u64, post_roll_ms: u64) -> bool {
        // 0 = never triggered (avoids a false "active" warm-up window at start)
        let m = self.last_motion_ms.load(Ordering::Relaxed);
        let s = self.last_sound_ms.load(Ordering::Relaxed);
        (m > 0 && now_ms.saturating_sub(m) <= post_roll_ms)
            || (s > 0 && now_ms.saturating_sub(s) <= post_roll_ms)
    }

    pub fn event_count(&self) -> u64 {
        self.events.load(Ordering::Relaxed)
    }
}

// ------------------------------------------------------------- motion ------

const MW: u32 = 160;
const MH: u32 = 90;

/// EMA background subtraction on a downscaled grayscale copy. Deterministic,
/// ~1% CPU at 480p15. Guards against global exposure swings (dusk, auto-gain)
/// by ignoring frames whose overall luma jumps.
pub struct MotionDetector {
    bg: Vec<u8>,
    gray: Vec<u8>,
    init: bool,
    prev_mean: i32,
    pix_thresh: i32,
}

impl MotionDetector {
    pub fn new(sensitivity: f32) -> Self {
        // sensitivity 0.001..0.1 maps to per-pixel diff threshold 12..60
        let s = sensitivity.clamp(0.0005, 0.2);
        let pix_thresh = (48.0 - (s * 360.0)).clamp(10.0, 60.0) as i32;
        Self {
            bg: Vec::new(),
            gray: Vec::new(),
            init: false,
            prev_mean: 0,
            pix_thresh,
        }
    }

    /// Returns the motion score (fraction of changed pixels) for this frame.
    pub fn process(&mut self, img: &RgbImage) -> f32 {
        let small = image::imageops::resize(img, MW, MH, image::imageops::FilterType::Nearest);
        self.gray.clear();
        self.gray.reserve((MW * MH) as usize);
        for p in small.pixels() {
            // BT.601 luma, integer-ish
            let y = (p.0[0] as u32 * 30 + p.0[1] as u32 * 59 + p.0[2] as u32 * 11) / 100;
            self.gray.push(y as u8);
        }
        let mean = self.gray.iter().map(|&v| v as i32).sum::<i32>() / self.gray.len() as i32;

        if !self.init {
            self.bg = self.gray.clone();
            self.prev_mean = mean;
            self.init = true;
            return 0.0;
        }
        // exposure swing: don't trigger, and don't poison the background model
        if (mean - self.prev_mean).abs() > 18 {
            self.prev_mean = mean;
            return 0.0;
        }
        self.prev_mean = mean;

        let mut changed = 0usize;
        let mut bg = std::mem::take(&mut self.bg);
        for (g, b) in self.gray.iter().zip(bg.iter_mut()) {
            if (*g as i32 - *b as i32).abs() > self.pix_thresh {
                changed += 1;
            }
            // slow background adaptation (t ~ 20 s at 15 fps)
            *b = ((*b as u16 * 19 + *g as u16) / 20) as u8;
        }
        self.bg = bg;
        changed as f32 / self.gray.len() as f32
    }
}

// -------------------------------------------------------------- sound ------

/// Chunk RMS level vs an adaptive noise floor; returns headroom in dB.
pub struct SoundDetector {
    floor_db: f32,
    consec_loud: u32,
    last_headroom: f32,
}

impl SoundDetector {
    pub fn new() -> Self {
        Self { floor_db: -55.0, consec_loud: 0, last_headroom: f32::NEG_INFINITY }
    }

    pub fn process(&mut self, samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return f32::NEG_INFINITY;
        }
        let sum: f32 = samples.iter().map(|&s| (s as f32 / 32768.0).powi(2)).sum();
        let rms = (sum / samples.len() as f32).sqrt();
        let db = if rms <= 1e-6 { -96.0 } else { 20.0 * rms.log10() };
        // The floor must track ambient noise in BOTH directions, or a room
        // louder than the -55 dBFS init holds the gate open forever. Adapt
        // fast toward quiet, slowly toward loud: sustained noise becomes the
        // new ambient within minutes, spikes still trigger.
        let alpha = if db < self.floor_db + 3.0 { 0.01 } else { 0.0005 };
        self.floor_db += (db - self.floor_db) * alpha;
        self.last_headroom = db - self.floor_db;
        self.last_headroom
    }

    /// Debounced trigger decision: requires ~3 consecutive over-threshold
    /// chunks (~130 ms of sustained loud) so single noise bursts don't hold
    /// the gate open.
    pub fn loud(&mut self, headroom: f32, sens: f32) -> bool {
        if headroom > sens {
            self.consec_loud = (self.consec_loud + 1).min(10);
        } else {
            self.consec_loud = 0;
        }
        self.consec_loud >= 3
    }

    pub fn headroom(&self) -> f32 {
        self.last_headroom
    }
}

// ----------------------------------------------------- event dispatch ------

/// What to do when an event starts. Kept dumb: format the frame, persist it,
/// hand it to the notifier and the chain. Called from whichever thread saw
/// the event (capture for motion, audio for sound).
pub struct EventSink {
    pub out_dir: std::path::PathBuf,
    pub notifier: Option<crate::notify::Notifier>,
}

impl EventSink {
    pub fn fire(&self, kind: EventKind, wall_ms: u64, frame: Option<&RgbImage>) {
        let ts = chrono::Local::now();
        let name = format!("evt_{}_{}", ts.format("%Y%m%d_%H%M%S"), kind.as_str());
        let mut jpeg: Option<Vec<u8>> = None;
        if let Some(img) = frame {
            let mut buf = std::io::Cursor::new(Vec::new());
            if let Err(e) = image::DynamicImage::ImageRgb8(img.clone())
                .write_to(&mut buf, image::ImageFormat::Jpeg)
            {
                log!("event: encoding frame failed: {e}");
            } else {
                jpeg = Some(buf.into_inner());
            }
        }
        let path = self.out_dir.join("events");
        let _ = std::fs::create_dir_all(&path);
        let mut saved: Option<std::path::PathBuf> = None;
        if let Some(j) = &jpeg {
            let p = path.join(format!("{name}.jpg"));
            if std::fs::write(&p, j).is_ok() {
                saved = Some(p);
            }
        }
        // bind the event (and its frame) into the tamper-evident chain
        crate::chain::record_event(kind.as_str(), &ts.to_rfc3339(), saved.as_deref());
        if let Some(n) = &self.notifier {
            n.notify(kind, &ts.to_rfc3339(), jpeg);
        }
        log!("event: {kind:?} at {}", ts.format("%H:%M:%S%.3f"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_has_no_warmup_window_and_respects_post_roll() {
        let g = EventGate::new();
        // zero-init must NOT count as an event (regression: 3s false burst)
        assert!(!g.active(1000, 3000));
        assert!(!g.active(3000, 3000));
        g.trigger(EventKind::Motion, 10_000);
        assert!(g.active(11_000, 3000));
        assert!(!g.active(14_000, 3000));
        g.trigger(EventKind::Sound, 20_000);
        assert!(g.active(22_000, 3000)); // sound keeps it active too
        assert_eq!(g.event_count(), 2);
    }

    #[test]
    fn motion_detector_triggers_on_object_and_ignores_global_brightening() {
        let mut det = MotionDetector::new(0.005);
        let mk = |bright: u8, bx: Option<u32>| {
            let mut img = image::RgbImage::new(1280, 720);
            for y in 0..720 {
                for x in 0..1280 {
                    img.put_pixel(x, y, image::Rgb([bright, bright, bright]));
                }
            }
            if let Some(bx) = bx {
                for y in 300..420 {
                    for x in bx..bx + 160 {
                        if x < 1280 {
                            img.put_pixel(x, y, image::Rgb([255, 180, 0]));
                        }
                    }
                }
            }
            img
        };
        det.process(&mk(50, None)); // seed background
        let idle = det.process(&mk(50, None));
        assert!(idle < 0.005, "static frame must not trigger: {idle}");
        let moved = det.process(&mk(50, Some(400)));
        assert!(moved > 0.005, "box appearing must trigger: {moved}");
        // global brightening (exposure swing) must NOT trigger
        let swung = det.process(&mk(120, None));
        assert!(swung < 0.005, "global luma jump must not trigger: {swung}");
    }

    #[test]
    fn sound_detector_headroom_over_floor() {
        let mut d = SoundDetector::new();
        let quiet: Vec<i16> = vec![100; 2048]; // ~-50 dBFS
        for _ in 0..50 {
            d.process(&quiet);
        }
        let loud: Vec<i16> = vec![20000; 2048]; // ~-4 dBFS
        assert!(d.process(&loud) > 12.0);
        assert!(d.process(&quiet) < 6.0);
    }

    #[test]
    fn sound_detector_floor_converges_to_sustained_noise() {
        // regression: a room louder than the -55 dBFS init used to hold the
        // gate active forever (the floor only adapted downward)
        let mut d = SoundDetector::new();
        let ambient: Vec<i16> = vec![600; 2048]; // ~-35 dBFS sustained
        let mut headroom = 0.0;
        for _ in 0..20_000 {
            // ~15 min of 43 ms chunks
            headroom = d.process(&ambient);
        }
        assert!(
            headroom < 12.0,
            "floor must converge to sustained ambient, got headroom {headroom}"
        );
        // a genuinely loud burst still triggers
        let burst: Vec<i16> = vec![20000; 2048];
        assert!(d.process(&burst) > 12.0);
    }
}
