//! Low-latency audio output (WASAPI through `cpal`), master clock driver,
//! volume and pitch-preserving speed control (WSOLA).

pub mod wsola;

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, Sender};
use player_core::{AudioMsg, MasterClock};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use wsola::Wsola;

/// State shared between the audio callback and the rest of the player.
pub struct AudioShared {
    pub clock: Arc<MasterClock>,
    volume: AtomicU32,
    pub muted: AtomicBool,
    /// Serial of the current playback segment (bumped on every seek).
    pub serial: AtomicU64,
    /// Serial for which the audio stream has fully drained after EOF.
    pub eof_serial: AtomicU64,
    /// True while a file with an audio stream is loaded.
    pub active: AtomicBool,
    /// Frames played since the last seek (for diagnostics / underrun detection).
    pub underruns: AtomicU64,
}

impl AudioShared {
    pub fn new(clock: Arc<MasterClock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            volume: AtomicU32::new(1f32.to_bits()),
            muted: AtomicBool::new(false),
            serial: AtomicU64::new(0),
            eof_serial: AtomicU64::new(u64::MAX),
            active: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
        })
    }
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }
    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }
}

/// Holds the cpal stream; dropping it stops audio.
pub struct AudioOutput {
    _stream: cpal::Stream,
    pub rate: u32,
    pub channels: u16,
    pub device_name: String,
    tx: Sender<AudioMsg>,
    rx: Receiver<AudioMsg>,
}

impl AudioOutput {
    /// Opens the default output device. `chunk_capacity` bounds the queue of
    /// decoded chunks between the audio decoder and the callback.
    pub fn open(shared: Arc<AudioShared>, chunk_capacity: usize) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("no audio output device"))?;
        let device_name = device.name().unwrap_or_else(|_| "unknown".into());
        let supported = device.default_output_config()?;
        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let rate = config.sample_rate.0;
        let channels = config.channels;
        let (tx, rx) = crossbeam_channel::bounded::<AudioMsg>(chunk_capacity);

        let mut engine = Engine::new(rx.clone(), shared, rate, channels as usize);
        let err_fn = |e| log::error!("audio stream error: {e}");
        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    engine.fill(data, latency_of(info));
                },
                err_fn,
                None,
            )?,
            cpal::SampleFormat::I16 => {
                let mut buf = Vec::new();
                device.build_output_stream(
                    &config,
                    move |data: &mut [i16], info: &cpal::OutputCallbackInfo| {
                        buf.resize(data.len(), 0.0);
                        engine.fill(&mut buf, latency_of(info));
                        for (d, s) in data.iter_mut().zip(&buf) {
                            *d = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                        }
                    },
                    err_fn,
                    None,
                )?
            }
            cpal::SampleFormat::U16 => {
                let mut buf = Vec::new();
                device.build_output_stream(
                    &config,
                    move |data: &mut [u16], info: &cpal::OutputCallbackInfo| {
                        buf.resize(data.len(), 0.0);
                        engine.fill(&mut buf, latency_of(info));
                        for (d, s) in data.iter_mut().zip(&buf) {
                            *d = ((s.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32) as u16;
                        }
                    },
                    err_fn,
                    None,
                )?
            }
            other => return Err(anyhow!("unsupported sample format {other:?}")),
        };
        stream.play()?;
        log::info!("audio: {device_name} {rate} Hz, {channels} ch, {sample_format:?}");
        Ok(Self { _stream: stream, rate, channels, device_name, tx, rx })
    }

    /// Sender handed to the audio decoder thread.
    pub fn sender(&self) -> Sender<AudioMsg> {
        self.tx.clone()
    }

    /// Drop every queued chunk (used when switching files).
    pub fn drain(&self) {
        while self.rx.try_recv().is_ok() {}
    }

    pub fn queued(&self) -> usize {
        self.rx.len()
    }
}

fn latency_of(info: &cpal::OutputCallbackInfo) -> f64 {
    let ts = info.timestamp();
    ts.playback
        .duration_since(&ts.callback)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

struct Engine {
    rx: Receiver<AudioMsg>,
    shared: Arc<AudioShared>,
    rate: u32,
    ch: usize,
    fifo: VecDeque<f32>,
    /// PTS of the first frame in `fifo`.
    fifo_pts: f64,
    serial: u64,
    eof_pending: Option<u64>,
    wsola: Wsola,
    stretching: bool,
}

impl Engine {
    fn new(rx: Receiver<AudioMsg>, shared: Arc<AudioShared>, rate: u32, ch: usize) -> Self {
        Self {
            rx,
            shared,
            rate,
            ch,
            fifo: VecDeque::with_capacity(rate as usize * ch),
            fifo_pts: 0.0,
            serial: u64::MAX,
            eof_pending: None,
            wsola: Wsola::new(rate, ch),
            stretching: false,
        }
    }

    fn reset_segment(&mut self, serial: u64, pts: f64) {
        self.serial = serial;
        self.fifo.clear();
        self.fifo_pts = pts;
        self.wsola.reset();
        self.eof_pending = None;
    }

    /// Pull decoded chunks until the fifo holds `want` frames.
    fn pull(&mut self, want: usize) {
        let expected = self.shared.serial.load(Ordering::Acquire);
        if self.serial != expected {
            // Stale data in the fifo belongs to a previous segment.
            self.fifo.clear();
            self.wsola.reset();
        }
        while self.fifo.len() / self.ch < want {
            match self.rx.try_recv() {
                Ok(AudioMsg::Chunk(c)) => {
                    if c.serial < expected {
                        continue;
                    }
                    if c.serial != self.serial || self.fifo.is_empty() && self.wsola.out.is_empty() {
                        self.reset_segment(c.serial, c.pts);
                    }
                    self.fifo.extend(c.samples.iter().copied());
                }
                Ok(AudioMsg::Eof(s)) => {
                    if s >= expected {
                        self.eof_pending = Some(s);
                    }
                    break;
                }
                Err(_) => break,
            }
        }
    }

    fn fill(&mut self, out: &mut [f32], latency: f64) {
        let shared = self.shared.clone();
        let clock = &shared.clock;
        if clock.paused() || !shared.active.load(Ordering::Relaxed) {
            out.iter_mut().for_each(|s| *s = 0.0);
            return;
        }
        let speed = clock.speed();
        let frames_out = out.len() / self.ch;
        let stretch = (speed - 1.0).abs() > 1e-3;
        if stretch != self.stretching {
            self.stretching = stretch;
            self.wsola.reset();
        }

        let mut written = 0usize;
        if !stretch {
            self.pull(frames_out);
            let avail = (self.fifo.len() / self.ch).min(frames_out);
            for (o, s) in out.iter_mut().zip(self.fifo.drain(..avail * self.ch)) {
                *o = s;
            }
            self.fifo_pts += avail as f64 / self.rate as f64;
            written = avail;
        } else {
            while self.wsola.out_frames() < frames_out {
                let need = (frames_out as f64 * speed) as usize + self.rate as usize / 10;
                self.pull(need);
                match self.wsola.step(&self.fifo, speed) {
                    Some(drop) => {
                        self.fifo.drain(..drop * self.ch);
                        self.fifo_pts += drop as f64 / self.rate as f64;
                    }
                    None => break,
                }
            }
            let avail = self.wsola.out_frames().min(frames_out);
            for (o, s) in out.iter_mut().zip(self.wsola.out.drain(..avail * self.ch)) {
                *o = s;
            }
            written = written.max(avail);
        }

        // Silence for underruns.
        for s in &mut out[written * self.ch..] {
            *s = 0.0;
        }

        let vol = if shared.muted.load(Ordering::Relaxed) { 0.0 } else { shared.volume() };
        if (vol - 1.0).abs() > 1e-4 {
            for s in &mut out[..written * self.ch] {
                *s *= vol;
            }
        }

        if written > 0 {
            // PTS of the sample now reaching the speaker.
            let cursor = if stretch {
                self.fifo_pts + self.wsola.input_cursor() / self.rate as f64
                    - self.wsola.out_frames() as f64 * speed / self.rate as f64
            } else {
                self.fifo_pts
            };
            let pts = cursor - latency * speed;
            clock.update(pts.max(0.0));
        } else if let Some(s) = self.eof_pending {
            // Audio ended: let the clock free-run so video can finish.
            clock.set_audio_driven(false);
            shared.eof_serial.store(s, Ordering::Release);
        } else if frames_out > 0 {
            let u = shared.underruns.fetch_add(1, Ordering::Relaxed) + 1;
            if u > 12 {
                // Temporarily free-run clock during a long audio stall so video doesn't freeze.
                clock.set_audio_driven(false);
            }
        }
    }
}
