use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// A/V master clock backed by a lock-free seqlock so readers never observe
/// a torn `(base_pts, base_ns)` pair when the audio thread updates concurrently.
pub struct MasterClock {
    origin: Instant,
    seq: AtomicU64,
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
            seq: AtomicU64::new(0),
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

    fn read_anchor(&self) -> (f64, u64, f64, bool) {
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let base = f64::from_bits(self.base_pts.load(Ordering::Relaxed));
            let ns = self.base_ns.load(Ordering::Relaxed);
            let speed = f64::from_bits(self.speed.load(Ordering::Relaxed));
            let paused = self.paused.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s1 {
                return (base, ns, speed, paused);
            }
            std::hint::spin_loop();
        }
    }

    fn write_anchor(&self, pts: f64, ns: u64) {
        let s = self.seq.fetch_add(1, Ordering::AcqRel);
        // Should only have a single writer at a time, guard against rare overlap
        // between UI seek and audio callback via spin wait on even seq if needed.
        if s & 1 != 0 {
            // Another writer was mid-flight; wait briefly then store atomically.
            while self.seq.load(Ordering::Acquire) & 1 != 0 {
                std::hint::spin_loop();
            }
            let _ = self.seq.fetch_add(1, Ordering::AcqRel);
        }
        self.base_pts.store(pts.to_bits(), Ordering::Relaxed);
        self.base_ns.store(ns, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// Current media time in seconds.
    pub fn get(&self) -> f64 {
        let (base, ns, speed, paused) = self.read_anchor();
        if paused {
            return base;
        }
        let dt = self.now_ns().saturating_sub(ns) as f64 / 1e9;
        let dt = if self.audio_driven.load(Ordering::Relaxed) {
            dt.min(0.25)
        } else {
            dt
        };
        base + dt * speed
    }

    /// Hard-set the clock (seek, frame step, start of playback).
    pub fn set(&self, pts: f64) {
        self.write_anchor(pts, self.now_ns());
    }

    /// Called from the audio callback.
    pub fn update(&self, pts: f64) {
        self.audio_driven.store(true, Ordering::Relaxed);
        self.write_anchor(pts, self.now_ns());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seqlock_roundtrip() {
        let c = MasterClock::new();
        c.set(12.5);
        assert!((c.get() - 12.5).abs() < 1e-6);
        c.set_paused(false);
        c.update(20.0);
        let t = c.get();
        assert!((20.0..20.1).contains(&t));
    }
}
