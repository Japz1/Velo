use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// A/V master clock.
///
/// The audio thread calls [`MasterClock::update`] with the PTS of the sample
/// currently leaving the speakers. Readers interpolate between updates using
/// the monotonic clock and the playback speed. Files without audio never call
/// `update`, so the clock runs on wall time alone.
pub struct MasterClock {
    origin: Instant,
    base_pts: AtomicU64,
    base_ns: AtomicU64,
    speed: AtomicU64,
    paused: AtomicBool,
    audio_driven: AtomicBool,
}

impl Default for MasterClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MasterClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            base_pts: AtomicU64::new(0f64.to_bits()),
            base_ns: AtomicU64::new(0),
            speed: AtomicU64::new(1f64.to_bits()),
            paused: AtomicBool::new(true),
            audio_driven: AtomicBool::new(false),
        }
    }

    fn now_ns(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    /// Current media time in seconds.
    pub fn get(&self) -> f64 {
        let base = f64::from_bits(self.base_pts.load(Ordering::Acquire));
        if self.paused.load(Ordering::Acquire) {
            return base;
        }
        let ns = self.base_ns.load(Ordering::Acquire);
        let dt = self.now_ns().saturating_sub(ns) as f64 / 1e9;
        // Audio updates arrive every ~10 ms. Cap extrapolation so a stalled
        // audio device freezes the picture instead of running ahead.
        let dt = if self.audio_driven.load(Ordering::Relaxed) {
            dt.min(0.25)
        } else {
            dt
        };
        base + dt * self.speed()
    }

    /// Hard-set the clock (seek, frame step, start of playback).
    pub fn set(&self, pts: f64) {
        self.base_pts.store(pts.to_bits(), Ordering::Release);
        self.base_ns.store(self.now_ns(), Ordering::Release);
    }

    /// Called from the audio callback.
    pub fn update(&self, pts: f64) {
        self.audio_driven.store(true, Ordering::Relaxed);
        self.set(pts);
    }

    pub fn set_audio_driven(&self, v: bool) {
        self.audio_driven.store(v, Ordering::Relaxed);
    }

    pub fn is_audio_driven(&self) -> bool {
        self.audio_driven.load(Ordering::Relaxed)
    }

    pub fn speed(&self) -> f64 {
        f64::from_bits(self.speed.load(Ordering::Relaxed))
    }

    pub fn set_speed(&self, s: f64) {
        let now = self.get();
        self.speed.store(s.clamp(0.25, 4.0).to_bits(), Ordering::Relaxed);
        self.set(now);
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, p: bool) {
        let now = self.get();
        self.paused.store(p, Ordering::Release);
        self.set(now);
    }
}
