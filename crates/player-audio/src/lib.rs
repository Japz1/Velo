//! Keluaran audio latensi rendah (WASAPI melalui `cpal`), penggerak jam utama,
//! kontrol volume dan kecepatan yang menjaga nada (WSOLA), didukung `AudioRing`
//! SPSC bebas-kunci tanpa alokasi heap pada thread audio real-time.

pub mod wsola;

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use player_core::{AudioRing, MasterClock};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use wsola::Wsola;

/// Status bersama antara callback audio dan bagian pemutar lainnya.
pub struct AudioShared {
    pub clock: Arc<MasterClock>,
    volume: AtomicU32,
    pub muted: AtomicBool,
    /// Nomor seri segmen pemutaran saat ini (dinaikkan setiap kali seek).
    pub serial: AtomicU64,
    /// Nomor seri saat aliran audio telah habis sepenuhnya setelah EOF.
    pub eof_serial: AtomicU64,
    /// Bernilai `true` selama file dengan aliran audio sedang dimuat.
    pub active: AtomicBool,
    /// Jumlah underrun beruntun sejak penulisan terakhir yang berhasil.
    pub underruns: AtomicU64,
}

impl AudioShared {
    /// Membuat `AudioShared` baru dengan volume awal 1.0 dan status tidak dibisukan.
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
    /// Mengembalikan pengali volume audio saat ini.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }
    /// Mengatur pengali volume audio dalam rentang 0.0 hingga 2.0.
    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }
}

/// Menyimpan stream cpal; menjatuhkannya akan menghentikan audio.
pub struct AudioOutput {
    _stream: cpal::Stream,
    pub rate: u32,
    pub channels: u16,
    pub device_name: String,
    ring: Arc<AudioRing>,
}

impl AudioOutput {
    /// Membuka perangkat keluaran default dengan cincin PCM SPSC bebas-kunci (kapasitas ~0,75 detik).
    pub fn open(shared: Arc<AudioShared>) -> Result<Self> {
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
        // ~0,75 detik PCM f32 berselang dibulatkan ke atas ke pangkat dua (~512 KB pada 48kHz stereo).
        let ring = Arc::new(AudioRing::new((rate as usize * channels as usize * 3) / 4));

        let mut engine = Engine::new(ring.clone(), shared, rate, channels as usize);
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
                let mut buf = Vec::with_capacity(4096);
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
                let mut buf = Vec::with_capacity(4096);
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
        Ok(Self { _stream: stream, rate, channels, device_name, ring })
    }

    /// Mengembalikan buffer cincin yang diserahkan ke thread dekoder audio.
    pub fn ring(&self) -> Arc<AudioRing> {
        self.ring.clone()
    }

    /// Membuang PCM yang mengantre secara atomik dan memajukan ke `new_serial`.
    pub fn reset(&self, new_serial: u64) {
        self.ring.reset(new_serial);
    }
}

/// Menghitung estimasi latensi keluaran audio dari cap waktu callback `cpal`.
fn latency_of(info: &cpal::OutputCallbackInfo) -> f64 {
    let ts = info.timestamp();
    ts.playback
        .duration_since(&ts.callback)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

struct Engine {
    ring: Arc<AudioRing>,
    shared: Arc<AudioShared>,
    rate: u32,
    ch: usize,
    fifo: VecDeque<f32>,
    /// PTS dari frame pertama di dalam `fifo`.
    fifo_pts: f64,
    serial: u64,
    wsola: Wsola,
    stretching: bool,
}

impl Engine {
    /// Membuat mesin pemrosesan audio baru untuk callback real-time.
    fn new(ring: Arc<AudioRing>, shared: Arc<AudioShared>, rate: u32, ch: usize) -> Self {
        Self {
            ring,
            shared,
            rate,
            ch,
            fifo: VecDeque::with_capacity(rate as usize * ch),
            fifo_pts: 0.0,
            serial: u64::MAX,
            wsola: Wsola::new(rate, ch),
            stretching: false,
        }
    }

    /// Menyetel ulang segmen pemutaran aktif dan mengosongkan buffer `fifo` serta WSOLA.
    fn reset_segment(&mut self, serial: u64, pts: f64) {
        self.serial = serial;
        self.fifo.clear();
        self.fifo_pts = pts;
        self.wsola.reset();
    }

    /// Menarik sampel PCM yang sudah didekode dari cincin SPSC hingga `fifo` menampung `want` frame.
    fn pull(&mut self, want: usize) {
        let expected = self.shared.serial.load(Ordering::Acquire);
        if self.serial != expected {
            self.fifo.clear();
            self.wsola.reset();
            self.serial = expected;
        }
        let cur_samples = self.fifo.len();
        let want_samples = want * self.ch;
        if cur_samples >= want_samples {
            return;
        }
        let need = want_samples - cur_samples;
        let was_empty = self.fifo.is_empty() && self.wsola.out.is_empty();
        // Tunggu cadangan minimal ~50 ms sebelum mulai menarik agar chunk audio besar (.AVI) tidak langsung underrun.
        let prebuf = (self.rate as usize * self.ch) / 20;
        if was_empty && !self.ring.eof_for(expected) && self.ring.available() < prebuf {
            return;
        }
        let (_n, anchor) = self.ring.pop_into(need, |s| self.fifo.push_back(s));
        if let Some((ser, pts)) = anchor {
            if ser != self.serial {
                self.reset_segment(ser, pts);
            } else if was_empty {
                self.fifo_pts = pts;
            }
        }
    }

    /// Mengisi buffer keluaran perangkat audio dengan sampel PCM, menerapkan WSOLA dan volume.
    fn fill(&mut self, out: &mut [f32], latency: f64) {
        // Pinjam `self.shared` hanya untuk pembacaan singkat agar pemanggilan mutabel
        // `self.pull` dan `self.wsola` di bawah tidak bentrok (tanpa klon Arc di thread RT).
        if self.shared.clock.paused() || !self.shared.active.load(Ordering::Relaxed) {
            out.iter_mut().for_each(|s| *s = 0.0);
            return;
        }
        let speed = self.shared.clock.speed();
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

        for s in &mut out[written * self.ch..] {
            *s = 0.0;
        }

        let vol = if self.shared.muted.load(Ordering::Relaxed) { 0.0 } else { self.shared.volume() };
        if (vol - 1.0).abs() > 1e-4 {
            for s in &mut out[..written * self.ch] {
                *s *= vol;
            }
        }

        if written > 0 {
            self.shared.underruns.store(0, Ordering::Relaxed);
            let cursor = if stretch {
                self.fifo_pts + self.wsola.input_cursor() / self.rate as f64
                    - self.wsola.out_frames() as f64 * speed / self.rate as f64
            } else {
                self.fifo_pts
            };
            let pts = cursor - latency * speed;
            self.shared.clock.update(pts.max(0.0));
        } else {
            let expected = self.shared.serial.load(Ordering::Acquire);
            if self.ring.eof_for(expected) && self.ring.available() == 0 {
                self.shared.clock.set_audio_driven(false);
                self.shared.eof_serial.store(expected, Ordering::Release);
            } else if frames_out > 0 {
                let u = self.shared.underruns.fetch_add(1, Ordering::Relaxed) + 1;
                if u > 12 {
                    self.shared.clock.set_audio_driven(false);
                }
            }
        }
    }
}
