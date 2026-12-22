//! Pipeline demuxer dan decoder media.
//!
//! Menjalankan tiga thread pekerja untuk setiap file yang dibuka:
//! 1. Thread demuxer: membaca paket container dalam batas anggaran 24 MB,
//!    menangani seek instan tanpa jeda, dan menyalurkan paket subtitle teks tertanam.
//! 2. Thread video decoder: mendekode paket (interop D3D11VA DX12 tanpa salinan CPU
//!    dengan fallback software multi-thread otomatis di tengah stream) ke antrean frame.
//! 3. Thread audio decoder: mendekode dan melakukan resample audio langsung ke `AudioRing`
//!    SPSC bebas kunci memakai satu `AVFrame` yang dipakai ulang (nol alokasi heap per paket).

pub mod d3d11_interop;

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use d3d11_interop::D3d11ZeroCopy;
use player_core::{
    AudioRing, Chapter, ColorInfo, ColorMatrix, MediaInfo, PixelLayout, Plane, SharedMediaInfo,
    StreamInfo, StreamKind, Transfer, VideoFrame, VideoMsg,
};
use player_sub::{decode_packet_text, is_text_codec, Cue, SharedSubs, Track, TrackSource};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVCodecParameters, AVPacket};
use rsmpeg::avformat::AVFormatContextInput;
use rsmpeg::avutil::{AVChannelLayout, AVFrame, AVHWDeviceContext};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swresample::SwrContext;
use rsmpeg::swscale::SwsContext;
use std::collections::VecDeque;
use std::ffi::CString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const VIDEO_PKT_CAP: usize = 128;
const AUDIO_PKT_CAP: usize = 256;
/// Anggaran byte untuk buffer luapan paket demuxer (total 24 MB untuk lonjakan 4K/8K).
const MAX_OVERFLOW_BYTES: usize = 24 * 1024 * 1024;
/// Kapasitas antrean frame video hasil dekode.
pub const VIDEO_FRAME_CAP: usize = 4;

/// Pool buffer plane yang dipakai ulang untuk frame hasil dekode software.
#[derive(Clone, Default)]
pub struct FramePool {
    bufs: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl FramePool {
    /// Mengambil buffer dari pool yang kapasitasnya mencukupi `len`, atau mengalokasikan yang baru.
    pub fn take(&self, len: usize) -> Vec<u8> {
        if let Ok(mut g) = self.bufs.lock() {
            if let Some(pos) = g
                .iter()
                .position(|b| b.capacity() >= len && b.capacity() <= len + len / 4 + 4096)
            {
                let mut v = g.swap_remove(pos);
                v.clear();
                return v;
            }
        }
        Vec::with_capacity(len)
    }

    /// Mengembalikan buffer plane dari `frame` ke pool agar dapat dipakai ulang.
    pub fn recycle(&self, frame: VideoFrame) {
        if frame.planes.is_empty() {
            return;
        }
        if let Ok(mut g) = self.bufs.lock() {
            for p in frame.planes {
                if g.len() < 24 && p.data.capacity() > 0 {
                    g.push(p.data);
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum DemuxCmd {
    Seek { target: f64, serial: u64 },
    StepForward { serial: u64 },
    StepBackward { target_pts: f64, serial: u64 },
    Quit,
}

#[derive(Debug)]
enum DecPacket {
    Packet { pkt: AVPacket, serial: u64 },
    Flush { serial: u64, silent_until: Option<f64> },
    Eof { serial: u64 },
}

impl DecPacket {
    /// Mengembalikan ukuran payload paket dalam byte, atau 0 untuk pesan kontrol.
    fn byte_len(&self) -> usize {
        match self {
            DecPacket::Packet { pkt, .. } => pkt.size.max(0) as usize,
            _ => 0,
        }
    }
}

pub struct MediaSession {
    cmd_tx: Sender<DemuxCmd>,
    pub video_rx: Receiver<VideoMsg>,
    pub pool: FramePool,
    pub serial: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl MediaSession {
    /// Membuka file media, mengisi metadata, dan memulai thread demuxer serta decoder.
    pub fn open(
        path: &Path,
        hwdec: bool,
        dxgi_adapter: Option<u32>,
        audio_out: Option<(u32, u16, Arc<AudioRing>)>,
        subs: SharedSubs,
        info_out: SharedMediaInfo,
        serial: Arc<AtomicU64>,
    ) -> Result<Self> {
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| anyhow!("path contains NUL byte"))?;
        let mut fmt = AVFormatContextInput::open(&c_path)
            .with_context(|| format!("open {}", path.display()))?;

        let duration = if fmt.duration > 0 {
            fmt.duration as f64 / ffi::AV_TIME_BASE as f64
        } else {
            0.0
        };

        let v_idx = find_best(&mut fmt, ffi::AVMEDIA_TYPE_VIDEO);
        let a_idx = find_best(&mut fmt, ffi::AVMEDIA_TYPE_AUDIO);

        let mut streams_info = Vec::new();
        let mut sub_codecs: std::collections::HashMap<usize, (String, f64)> = Default::default();
        let mut v_codec_name = String::new();
        let mut a_codec_name = String::new();
        let mut width = 0u32;
        let mut height = 0u32;
        let mut fps = 0.0f64;

        for (idx, st) in fmt.streams().iter().enumerate() {
            let par = st.codecpar();
            let kind = match par.codec_type {
                ffi::AVMEDIA_TYPE_VIDEO
                    if (st.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32) == 0 =>
                {
                    StreamKind::Video
                }
                ffi::AVMEDIA_TYPE_AUDIO => StreamKind::Audio,
                ffi::AVMEDIA_TYPE_SUBTITLE => StreamKind::Subtitle,
                _ => continue,
            };
            let codec = AVCodec::find_decoder(par.codec_id)
                .map(|c| c.name().to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("id:{}", par.codec_id));
            let meta = st.metadata();
            let lang = meta.as_ref().and_then(|m| dict_get(m, "language"));
            let title = meta.as_ref().and_then(|m| dict_get(m, "title"));

            if Some(idx) == v_idx {
                v_codec_name = codec.clone();
                width = par.width.max(0) as u32;
                height = par.height.max(0) as u32;
                let fr = st.avg_frame_rate;
                if fr.num > 0 && fr.den > 0 {
                    fps = fr.num as f64 / fr.den as f64;
                }
            } else if Some(idx) == a_idx {
                a_codec_name = codec.clone();
            } else if kind == StreamKind::Subtitle && is_text_codec(&codec) {
                let tb = rational_to_f64(st.time_base);
                sub_codecs.insert(idx, (codec.clone(), tb));
                let mut sg = subs.write().unwrap();
                let name = match (lang.as_deref(), title.as_deref()) {
                    (Some(l), Some(t)) => format!("{l} ({t})"),
                    (Some(l), None) => l.to_string(),
                    (None, Some(t)) => t.to_string(),
                    (None, None) => format!("Track {}", sg.tracks.len() + 1),
                };
                sg.add_track(
                    Track { name, source: TrackSource::Embedded(idx), cues: Vec::new() },
                    false,
                );
            }
            streams_info.push(StreamInfo { index: idx, kind, codec, language: lang, title });
        }

        let mut chapters = Vec::new();
        unsafe {
            let raw = fmt.as_ptr();
            let n = (*raw).nb_chapters as usize;
            if n > 0 && !(*raw).chapters.is_null() {
                let slice = std::slice::from_raw_parts((*raw).chapters, n);
                for (i, ch_ptr) in slice.iter().enumerate() {
                    let ch = &**ch_ptr;
                    let tb = rational_to_f64(ch.time_base);
                    let start = ch.start as f64 * tb;
                    let end = ch.end as f64 * tb;
                    let title = if !ch.metadata.is_null() {
                        c_dict_get(ch.metadata, "title").unwrap_or_else(|| format!("Chapter {}", i + 1))
                    } else {
                        format!("Chapter {}", i + 1)
                    };
                    chapters.push(Chapter { title, start, end });
                }
            }
        }

        let container = fmt.iformat().name().to_string_lossy().into_owned();
        {
            let mut info = info_out.write().unwrap();
            *info = MediaInfo {
                path: path.display().to_string(),
                duration,
                width,
                height,
                fps,
                video_codec: v_codec_name,
                audio_codec: a_codec_name,
                container,
                chapters,
                streams: streams_info,
                has_video: v_idx.is_some(),
                has_audio: a_idx.is_some(),
                rotation_hint: 0,
            };
        }

        let (v_dec_ctx, v_codecpar, v_tb, v_sar) = if let Some(vi) = v_idx {
            let st = &fmt.streams()[vi];
            let par = st.codecpar();
            let sar = if par.sample_aspect_ratio.num > 0 && par.sample_aspect_ratio.den > 0 {
                par.sample_aspect_ratio.num as f32 / par.sample_aspect_ratio.den as f32
            } else {
                1.0
            };
            let (ctx, is_hw) = open_video_decoder(&par, hwdec, dxgi_adapter)?;
            let saved_par = ctx.extract_codecpar();
            (Some((ctx, is_hw)), Some(saved_par), rational_to_f64(st.time_base), sar)
        } else {
            (None, None, 0.0, 1.0)
        };

        let (a_dec_ctx, a_tb) = if let (Some(ai), Some(_)) = (a_idx, &audio_out) {
            let st = &fmt.streams()[ai];
            let par = st.codecpar();
            match open_audio_decoder(&par) {
                Ok(ctx) => (Some(ctx), rational_to_f64(st.time_base)),
                Err(e) => {
                    log::warn!("audio decoder failed: {e}");
                    (None, 0.0)
                }
            }
        } else {
            (None, 0.0)
        };

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<DemuxCmd>();
        let (v_pkt_tx, v_pkt_rx) = crossbeam_channel::bounded::<DecPacket>(VIDEO_PKT_CAP);
        let (a_pkt_tx, a_pkt_rx) = crossbeam_channel::bounded::<DecPacket>(AUDIO_PKT_CAP);
        let (video_tx, video_rx) = crossbeam_channel::bounded::<VideoMsg>(VIDEO_FRAME_CAP);
        let pool = FramePool::default();
        let quit = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        if let (Some((ctx, is_hw)), Some(saved_par)) = (v_dec_ctx, v_codecpar) {
            let q = quit.clone();
            let ser = serial.clone();
            let p = pool.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("video-dec".into())
                    .spawn(move || {
                        video_decode_loop(
                            v_pkt_rx, video_tx, ctx, saved_par, is_hw, v_tb, v_sar, ser, p, q,
                        );
                    })?,
            );
        } else {
            drop(v_pkt_rx);
            drop(video_tx);
        }

        if let (Some(mut ctx), Some((rate, channels, ring))) = (a_dec_ctx, audio_out) {
            let q = quit.clone();
            let ser = serial.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("audio-dec".into())
                    .spawn(move || {
                        audio_decode_loop(a_pkt_rx, ring, &mut ctx, a_tb, rate, channels, ser, q);
                    })?,
            );
        } else {
            drop(a_pkt_rx);
        }

        let q = quit.clone();
        let ser = serial.clone();
        threads.push(
            std::thread::Builder::new()
                .name("demux".into())
                .spawn(move || {
                    demux_loop(
                        fmt, v_idx, a_idx, sub_codecs, subs, cmd_rx, v_pkt_tx, a_pkt_tx, ser, q,
                    );
                })?,
        );

        Ok(Self { cmd_tx, video_rx, pool, serial, quit, threads })
    }

    /// Meminta seek ke posisi `target` detik dan mengembalikan serial generasi baru.
    pub fn seek(&self, target: f64) -> u64 {
        let s = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.cmd_tx.send(DemuxCmd::Seek { target: target.max(0.0), serial: s });
        s
    }

    /// Meminta langkah maju satu frame ke thread demuxer.
    pub fn step_forward(&self) {
        let s = self.serial.load(Ordering::Acquire);
        let _ = self.cmd_tx.send(DemuxCmd::StepForward { serial: s });
    }

    /// Meminta langkah mundur ke `target_pts` detik dan mengembalikan serial generasi baru.
    pub fn step_backward(&self, target_pts: f64) -> u64 {
        let s = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self
            .cmd_tx
            .send(DemuxCmd::StepBackward { target_pts: target_pts.max(0.0), serial: s });
        s
    }

    /// Menghentikan seluruh thread pekerja dan menutup sesi media.
    pub fn close(mut self) {
        self.quit.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(DemuxCmd::Quit);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for MediaSession {
    /// Menghentikan thread pekerja saat `MediaSession` dilepas.
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(DemuxCmd::Quit);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

/// Mencari indeks stream terbaik untuk tipe media `kind` di dalam container (mengabaikan cover art).
fn find_best(fmt: &mut AVFormatContextInput, kind: ffi::AVMediaType) -> Option<usize> {
    if let Some((idx, _)) = fmt.find_best_stream(kind).ok().flatten() {
        let attached = kind == ffi::AVMEDIA_TYPE_VIDEO
            && (fmt.streams()[idx].disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32) != 0;
        if !attached {
            return Some(idx);
        }
    }
    if kind == ffi::AVMEDIA_TYPE_VIDEO {
        return fmt.streams().iter().enumerate().find_map(|(i, st)| {
            (st.codecpar().codec_type == ffi::AVMEDIA_TYPE_VIDEO
                && (st.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32) == 0)
                .then_some(i)
        });
    }
    None
}

/// Mengonversi `AVRational` menjadi `f64`, mengembalikan `0.0` jika penyebut nol.
fn rational_to_f64(r: ffi::AVRational) -> f64 {
    if r.den == 0 { 0.0 } else { r.num as f64 / r.den as f64 }
}

/// Membaca nilai string untuk `key` dari `AVDictionaryRef`.
fn dict_get(dict: &rsmpeg::avutil::AVDictionaryRef<'_>, key: &str) -> Option<String> {
    let ck = CString::new(key).ok()?;
    dict.get(&ck, None, 0).map(|e| e.value().to_string_lossy().into_owned())
}

/// Membaca nilai string untuk `key` dari pointer mentah `AVDictionary`.
unsafe fn c_dict_get(dict: *mut ffi::AVDictionary, key: &str) -> Option<String> {
    let ck = CString::new(key).ok()?;
    let entry = ffi::av_dict_get(dict, ck.as_ptr(), std::ptr::null(), 0);
    if entry.is_null() || (*entry).value.is_null() {
        return None;
    }
    Some(std::ffi::CStr::from_ptr((*entry).value).to_string_lossy().into_owned())
}

/// Membuka decoder video dengan D3D11VA jika `want_hw` aktif, lalu fallback ke software.
fn open_video_decoder(
    par: &rsmpeg::avcodec::AVCodecParametersRef<'_>,
    want_hw: bool,
    dxgi_adapter: Option<u32>,
) -> Result<(AVCodecContext, bool)> {
    let codec = AVCodec::find_decoder(par.codec_id)
        .ok_or_else(|| anyhow!("unsupported video codec id {}", par.codec_id))?;

    if want_hw {
        let dev_str = dxgi_adapter.and_then(|i| CString::new(i.to_string()).ok());
        if let Ok(hw) = AVHWDeviceContext::create(
            ffi::AV_HWDEVICE_TYPE_D3D11VA,
            dev_str.as_deref(),
            None,
            0,
        ) {
            let mut ctx = AVCodecContext::new(&codec);
            ctx.apply_codecpar(par)?;
            unsafe {
                let raw = ctx.as_mut_ptr();
                (*raw).hw_device_ctx = ffi::av_buffer_ref(hw.into_inner().as_ptr());
                (*raw).thread_count = 1;
            }
            if ctx.open(None).is_ok() {
                log::info!(
                    "video decoder: {} (D3D11VA adapter {:?})",
                    codec.name().to_string_lossy(),
                    dxgi_adapter
                );
                return Ok((ctx, true));
            }
            log::warn!(
                "D3D11VA open failed for {}, falling back to software",
                codec.name().to_string_lossy()
            );
        }
    }

    open_sw_video_decoder(par).map(|c| (c, false))
}

/// Membuka decoder video software multi-thread dari parameter codec yang diberikan.
fn open_sw_video_decoder(par: &rsmpeg::avcodec::AVCodecParameters) -> Result<AVCodecContext> {
    let codec = AVCodec::find_decoder(par.codec_id)
        .ok_or_else(|| anyhow!("unsupported video codec id {}", par.codec_id))?;
    let mut ctx = AVCodecContext::new(&codec);
    ctx.apply_codecpar(par)?;
    unsafe {
        (*ctx.as_mut_ptr()).thread_count = 0; // multi-thread otomatis
    }
    ctx.open(None).context("open software video decoder")?;
    log::info!("video decoder: {} (software multi-thread)", codec.name().to_string_lossy());
    Ok(ctx)
}

/// Membuka decoder audio dari parameter codec yang diberikan.
fn open_audio_decoder(par: &rsmpeg::avcodec::AVCodecParametersRef<'_>) -> Result<AVCodecContext> {
    let codec = AVCodec::find_decoder(par.codec_id)
        .ok_or_else(|| anyhow!("unsupported audio codec id {}", par.codec_id))?;
    let mut ctx = AVCodecContext::new(&codec);
    ctx.apply_codecpar(par)?;
    ctx.open(None).context("open audio decoder")?;
    log::info!("audio decoder: {}", codec.name().to_string_lossy());
    Ok(ctx)
}

/// Loop utama thread demuxer yang membaca paket, menangani seek, dan menyalurkan subtitle.
#[allow(clippy::too_many_arguments)]
fn demux_loop(
    mut fmt: AVFormatContextInput,
    v_idx: Option<usize>,
    a_idx: Option<usize>,
    sub_codecs: std::collections::HashMap<usize, (String, f64)>,
    subs: SharedSubs,
    cmd_rx: Receiver<DemuxCmd>,
    v_pkt_tx: Sender<DecPacket>,
    a_pkt_tx: Sender<DecPacket>,
    serial: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
) {
    let mut eof_sent_for: Option<u64> = None;
    let mut v_overflow: VecDeque<DecPacket> = VecDeque::new();
    let mut a_overflow: VecDeque<DecPacket> = VecDeque::new();
    let mut overflow_bytes: usize = 0;

    while !quit.load(Ordering::Acquire) {
        while let Some(pkt) = v_overflow.pop_front() {
            let b = pkt.byte_len();
            match v_pkt_tx.try_send(pkt) {
                Ok(()) => overflow_bytes = overflow_bytes.saturating_sub(b),
                Err(crossbeam_channel::TrySendError::Full(p)) => {
                    v_overflow.push_front(p);
                    break;
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    overflow_bytes = overflow_bytes.saturating_sub(b);
                    break;
                }
            }
        }
        while let Some(pkt) = a_overflow.pop_front() {
            let b = pkt.byte_len();
            match a_pkt_tx.try_send(pkt) {
                Ok(()) => overflow_bytes = overflow_bytes.saturating_sub(b),
                Err(crossbeam_channel::TrySendError::Full(p)) => {
                    a_overflow.push_front(p);
                    break;
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    overflow_bytes = overflow_bytes.saturating_sub(b);
                    break;
                }
            }
        }

        let v_full = v_idx.is_some() && !v_overflow.is_empty();
        let a_full = a_idx.is_some() && !a_overflow.is_empty();
        let any_starving = (v_idx.is_some() && v_pkt_tx.is_empty() && v_overflow.is_empty())
            || (a_idx.is_some() && a_pkt_tx.is_empty() && a_overflow.is_empty());
        let hard_cap = overflow_bytes >= MAX_OVERFLOW_BYTES * 2;
        let throttled = hard_cap
            || (v_full && a_full)
            || (!any_starving && (overflow_bytes >= MAX_OVERFLOW_BYTES || v_full || a_full));

        // Tunggu langsung di cmd_rx saat EOF atau tertahan agar Seek bangun dengan latensi 0 ms.
        let cmd = if eof_sent_for.is_some() && v_overflow.is_empty() && a_overflow.is_empty() {
            cmd_rx.recv().ok()
        } else if throttled || eof_sent_for.is_some() {
            cmd_rx.recv_timeout(Duration::from_millis(2)).ok()
        } else {
            cmd_rx.try_recv().ok()
        };

        if let Some(cmd) = cmd {
            match cmd {
                DemuxCmd::Quit => break,
                DemuxCmd::Seek { target, serial: s } => {
                    v_overflow.clear();
                    a_overflow.clear();
                    overflow_bytes = 0;
                    let ts = (target * ffi::AV_TIME_BASE as f64) as i64;
                    if let Err(e) = fmt.seek(-1, ts, ffi::AVSEEK_FLAG_BACKWARD as i32) {
                        log::warn!("seek failed: {e}");
                    }
                    let silent = if target > 0.25 { Some(target) } else { None };
                    if v_idx.is_some() {
                        let msg = DecPacket::Flush { serial: s, silent_until: silent };
                        if let Err(crossbeam_channel::TrySendError::Full(m)) = v_pkt_tx.try_send(msg) {
                            v_overflow.push_front(m);
                        }
                    }
                    if a_idx.is_some() {
                        let msg = DecPacket::Flush { serial: s, silent_until: silent };
                        if let Err(crossbeam_channel::TrySendError::Full(m)) = a_pkt_tx.try_send(msg) {
                            a_overflow.push_front(m);
                        }
                    }
                    eof_sent_for = None;
                    continue;
                }
                DemuxCmd::StepForward { .. } => {}
                DemuxCmd::StepBackward { target_pts, serial: s } => {
                    v_overflow.clear();
                    a_overflow.clear();
                    overflow_bytes = 0;
                    let ts = (target_pts * ffi::AV_TIME_BASE as f64) as i64;
                    let _ = fmt.seek(-1, ts, ffi::AVSEEK_FLAG_BACKWARD as i32);
                    if v_idx.is_some() {
                        let msg = DecPacket::Flush {
                            serial: s,
                            silent_until: Some(target_pts),
                        };
                        if let Err(crossbeam_channel::TrySendError::Full(m)) = v_pkt_tx.try_send(msg) {
                            v_overflow.push_front(m);
                        }
                    }
                    if a_idx.is_some() {
                        let msg = DecPacket::Flush { serial: s, silent_until: None };
                        if let Err(crossbeam_channel::TrySendError::Full(m)) = a_pkt_tx.try_send(msg) {
                            a_overflow.push_front(m);
                        }
                    }
                    eof_sent_for = None;
                    continue;
                }
            }
        }

        let cur_serial = serial.load(Ordering::Acquire);
        if eof_sent_for == Some(cur_serial) || throttled {
            continue;
        }

        match fmt.read_packet() {
            Ok(Some(pkt)) => {
                let si = pkt.stream_index as usize;
                if Some(si) == v_idx {
                    let msg = DecPacket::Packet { pkt, serial: cur_serial };
                    let b = msg.byte_len();
                    if let Err(crossbeam_channel::TrySendError::Full(m)) = v_pkt_tx.try_send(msg) {
                        overflow_bytes += b;
                        v_overflow.push_back(m);
                    }
                } else if Some(si) == a_idx {
                    let msg = DecPacket::Packet { pkt, serial: cur_serial };
                    let b = msg.byte_len();
                    if let Err(crossbeam_channel::TrySendError::Full(m)) = a_pkt_tx.try_send(msg) {
                        overflow_bytes += b;
                        a_overflow.push_back(m);
                    }
                } else if let Some((codec, tb)) = sub_codecs.get(&si) {
                    if let Some(data) = unsafe {
                        if !pkt.data.is_null() && pkt.size > 0 {
                            Some(std::slice::from_raw_parts(pkt.data, pkt.size as usize))
                        } else {
                            None
                        }
                    } {
                        if let Some(text) = decode_packet_text(codec, data) {
                            let start = (pkt.pts.max(0) as f64) * *tb;
                            let dur = if pkt.duration > 0 { pkt.duration as f64 * *tb } else { 3.0 };
                            if let Ok(mut sg) = subs.write() {
                                if let Some(track) = sg.embedded_track_mut(si) {
                                    track.insert(Cue { start, end: start + dur, text });
                                }
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                if v_idx.is_some() {
                    v_overflow.push_back(DecPacket::Eof { serial: cur_serial });
                }
                if a_idx.is_some() {
                    a_overflow.push_back(DecPacket::Eof { serial: cur_serial });
                }
                eof_sent_for = Some(cur_serial);
            }
            Err(e) => {
                log::warn!("demux read error: {e}");
                break;
            }
        }
    }
}

/// Loop utama thread decoder video yang memproses paket, flush, dan fallback hardware ke software.
#[allow(clippy::too_many_arguments)]
fn video_decode_loop(
    rx: Receiver<DecPacket>,
    tx: Sender<VideoMsg>,
    mut ctx: AVCodecContext,
    saved_par: AVCodecParameters,
    mut is_hw: bool,
    tb: f64,
    sar: f32,
    serial: Arc<AtomicU64>,
    pool: FramePool,
    quit: Arc<AtomicBool>,
) {
    let mut silent_until: Option<f64> = None;
    let mut sws: Option<SwsContext> = None;
    let mut hw_tmp = AVFrame::new();
    let mut sw_tmp = AVFrame::new();
    let mut zc_state: Option<D3d11ZeroCopy> = None;
    let mut hw_failures: u32 = 0;

    while !quit.load(Ordering::Acquire) {
        let item = match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(i) => i,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        match item {
            DecPacket::Flush { serial: s, silent_until: su } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                unsafe { ffi::avcodec_flush_buffers(ctx.as_mut_ptr()) };
                silent_until = su;
            }
            DecPacket::Eof { serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                let _ = ctx.send_packet(None);
                let _ = drain_video_frames(
                    &mut ctx,
                    &tx,
                    is_hw,
                    tb,
                    sar,
                    s,
                    &mut silent_until,
                    &mut sws,
                    &mut hw_tmp,
                    &mut sw_tmp,
                    &mut zc_state,
                    &serial,
                    &pool,
                    &quit,
                );
                let _ = tx.send(VideoMsg::Eof(s));
            }
            DecPacket::Packet { pkt, serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                let send_err = match ctx.send_packet(Some(&pkt)) {
                    Ok(()) => false,
                    Err(RsmpegError::DecoderFullError) => false,
                    Err(e) => {
                        log::debug!("video send_packet: {e}");
                        true
                    }
                };
                let xfer_failed = drain_video_frames(
                    &mut ctx,
                    &tx,
                    is_hw,
                    tb,
                    sar,
                    s,
                    &mut silent_until,
                    &mut sws,
                    &mut hw_tmp,
                    &mut sw_tmp,
                    &mut zc_state,
                    &serial,
                    &pool,
                    &quit,
                );

                // Fallback D3D11VA ke software multi-thread di tengah stream saat profil HW tidak didukung.
                if is_hw && (send_err || xfer_failed) {
                    hw_failures += 1;
                    if hw_failures > 3 {
                        log::warn!("D3D11VA failed mid-stream ({hw_failures} errors), switching to software decode");
                        if let Ok(sw_ctx) = open_sw_video_decoder(&saved_par) {
                            ctx = sw_ctx;
                            is_hw = false;
                            zc_state = None;
                            hw_failures = 0;
                            let _ = ctx.send_packet(Some(&pkt));
                            let _ = drain_video_frames(
                                &mut ctx,
                                &tx,
                                is_hw,
                                tb,
                                sar,
                                s,
                                &mut silent_until,
                                &mut sws,
                                &mut hw_tmp,
                                &mut sw_tmp,
                                &mut zc_state,
                                &serial,
                                &pool,
                                &quit,
                            );
                        }
                    }
                } else if !send_err && !xfer_failed {
                    hw_failures = 0;
                }
            }
        }
    }
}

/// Mengambil semua frame yang siap dari decoder video; mengembalikan `true` jika frame HW gagal interop dan transfer CPU.
#[allow(clippy::too_many_arguments)]
fn drain_video_frames(
    ctx: &mut AVCodecContext,
    tx: &Sender<VideoMsg>,
    is_hw: bool,
    tb: f64,
    sar: f32,
    cur_serial: u64,
    silent_until: &mut Option<f64>,
    sws: &mut Option<SwsContext>,
    hw_tmp: &mut AVFrame,
    sw_tmp: &mut AVFrame,
    zc_state: &mut Option<D3d11ZeroCopy>,
    serial: &AtomicU64,
    pool: &FramePool,
    quit: &AtomicBool,
) -> bool {
    let mut had_hw_error = false;
    loop {
        if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
            return had_hw_error;
        }
        let frame = match ctx.receive_frame() {
            Ok(f) => f,
            Err(_) => break,
        };
        let pts_raw = if frame.pts != ffi::AV_NOPTS_VALUE {
            frame.pts
        } else {
            frame.best_effort_timestamp
        };
        let pts = if pts_raw != ffi::AV_NOPTS_VALUE { pts_raw as f64 * tb } else { 0.0 };
        let duration = if frame.duration > 0 { frame.duration as f64 * tb } else { 0.0 };

        if let Some(target) = *silent_until {
            if pts + duration < target - 0.04 {
                continue;
            }
            *silent_until = None;
        }

        let color = frame_color_info(&frame);

        // Jalur cepat: tekstur plane bersama D3D11VA ke DX12 tanpa salinan PCIe/CPU.
        if frame.format == ffi::AV_PIX_FMT_D3D11 {
            let w = frame.width.max(0) as u32;
            let h = frame.height.max(0) as u32;
            let sub_idx = frame.data[1] as usize as u32;
            if let Some((layout, gpu_planes)) =
                unsafe { D3d11ZeroCopy::process(zc_state, frame.data[0], sub_idx, w, h) }
            {
                let vf = VideoFrame {
                    serial: cur_serial,
                    pts,
                    duration,
                    width: w,
                    height: h,
                    layout,
                    color,
                    planes: Vec::new(),
                    gpu_planes: Some(gpu_planes),
                    hw_decoded: true,
                    sample_aspect: sar,
                };
                if !send_video_frame(tx, vf, cur_serial, serial, quit) {
                    return had_hw_error;
                }
                continue;
            }
            // Fallback: transfer staging ke RAM CPU jika interop shared-handle tidak tersedia.
            if hw_tmp.hwframe_transfer_data(&frame).is_err() {
                had_hw_error = true;
                continue;
            }
            hw_tmp.set_pts(frame.pts);
            unsafe {
                let p = hw_tmp.as_mut_ptr();
                (*p).color_range = frame.color_range;
                (*p).colorspace = frame.colorspace;
                (*p).color_trc = frame.color_trc;
                (*p).color_primaries = frame.color_primaries;
            }
            if let Some(vf) = extract_video_frame(
                hw_tmp, pts, duration, cur_serial, is_hw, sar, color, sws, sw_tmp, pool,
            ) {
                if !send_video_frame(tx, vf, cur_serial, serial, quit) {
                    return had_hw_error;
                }
            }
            continue;
        }

        if let Some(vf) = extract_video_frame(
            &frame, pts, duration, cur_serial, is_hw, sar, color, sws, sw_tmp, pool,
        ) {
            if !send_video_frame(tx, vf, cur_serial, serial, quit) {
                return had_hw_error;
            }
        }
    }
    had_hw_error
}

/// Mengirim `VideoFrame` ke UI dan mendaur ulang buffer jika kanal penuh atau usang.
fn send_video_frame(
    tx: &Sender<VideoMsg>,
    vf: VideoFrame,
    cur_serial: u64,
    serial: &AtomicU64,
    quit: &AtomicBool,
) -> bool {
    let mut msg = VideoMsg::Frame(vf);
    loop {
        if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
            return false;
        }
        match tx.send_timeout(msg, Duration::from_millis(15)) {
            Ok(()) => return true,
            Err(crossbeam_channel::SendTimeoutError::Timeout(m)) => msg = m,
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

/// Mengekstrak informasi ruang warna dan fungsi transfer dari `AVFrame`.
fn frame_color_info(src: &AVFrame) -> ColorInfo {
    ColorInfo {
        matrix: match src.colorspace {
            ffi::AVCOL_SPC_BT470BG | ffi::AVCOL_SPC_SMPTE170M | ffi::AVCOL_SPC_SMPTE240M => {
                ColorMatrix::Bt601
            }
            ffi::AVCOL_SPC_BT2020_NCL | ffi::AVCOL_SPC_BT2020_CL => ColorMatrix::Bt2020,
            _ => ColorMatrix::Bt709,
        },
        full_range: src.color_range == ffi::AVCOL_RANGE_JPEG
            || src.format == ffi::AV_PIX_FMT_YUVJ420P,
        transfer: match src.color_trc {
            ffi::AVCOL_TRC_SMPTE2084 => Transfer::Pq,
            ffi::AVCOL_TRC_ARIB_STD_B67 => Transfer::Hlg,
            _ => Transfer::Sdr,
        },
        bt2020_primaries: src.color_primaries == ffi::AVCOL_PRI_BT2020,
    }
}

#[allow(clippy::too_many_arguments)]
/// Mengonversi `AVFrame` software menjadi `VideoFrame` dengan layout `Nv12` atau `P010`.
fn extract_video_frame(
    src: &AVFrame,
    pts: f64,
    duration: f64,
    serial: u64,
    hw_decoded: bool,
    sar: f32,
    color: ColorInfo,
    sws: &mut Option<SwsContext>,
    sw_tmp: &mut AVFrame,
    pool: &FramePool,
) -> Option<VideoFrame> {
    let w = src.width.max(0) as u32;
    let h = src.height.max(0) as u32;
    if w == 0 || h == 0 {
        return None;
    }

    let (layout, frame_ref): (PixelLayout, &AVFrame) = match src.format {
        ffi::AV_PIX_FMT_NV12 => (PixelLayout::Nv12, src),
        ffi::AV_PIX_FMT_P010LE | ffi::AV_PIX_FMT_P016LE => (PixelLayout::P010, src),
        ffi::AV_PIX_FMT_YUV420P | ffi::AV_PIX_FMT_YUVJ420P => (PixelLayout::Yuv420p, src),
        ffi::AV_PIX_FMT_YUV420P10LE => (PixelLayout::Yuv420p10, src),
        other => {
            *sws = match sws.take() {
                Some(prev) => prev.get_cached_context(
                    src.width,
                    src.height,
                    other,
                    src.width,
                    src.height,
                    ffi::AV_PIX_FMT_NV12,
                    ffi::SWS_BILINEAR,
                    None,
                    None,
                    None,
                ),
                None => SwsContext::get_context(
                    src.width,
                    src.height,
                    other,
                    src.width,
                    src.height,
                    ffi::AV_PIX_FMT_NV12,
                    ffi::SWS_BILINEAR,
                    None,
                    None,
                    None,
                ),
            };
            let ctx = sws.as_mut()?;
            sw_tmp.set_format(ffi::AV_PIX_FMT_NV12);
            sw_tmp.set_width(src.width);
            sw_tmp.set_height(src.height);
            if !sw_tmp.is_allocated() {
                sw_tmp.alloc_buffer().ok()?;
            }
            ctx.scale_frame(src, 0, src.height, sw_tmp).ok()?;
            (PixelLayout::Nv12, &*sw_tmp)
        }
    };

    let bpp = if layout.is_16bit() { 2 } else { 1 };
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let mut planes = Vec::with_capacity(layout.plane_count());
    for i in 0..layout.plane_count() {
        let (pw, ph) = if i == 0 { (w, h) } else { (cw, ch) };
        let comps = if i == 1 && layout.plane_count() == 2 { 2 } else { 1 };
        let row_bytes = pw as usize * comps * bpp;
        let stride = frame_ref.linesize[i].max(0) as usize;
        let ptr = frame_ref.data[i];
        if ptr.is_null() || stride < row_bytes {
            return None;
        }
        let total = row_bytes * ph as usize;
        let mut data = pool.take(total);
        unsafe {
            if stride == row_bytes {
                std::ptr::copy_nonoverlapping(ptr, data.as_mut_ptr(), total);
            } else {
                for y in 0..ph as usize {
                    std::ptr::copy_nonoverlapping(
                        ptr.add(y * stride),
                        data.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
            }
            data.set_len(total);
        }
        planes.push(Plane { data, stride: row_bytes, width: pw, height: ph });
    }

    Some(VideoFrame {
        serial,
        pts,
        duration,
        width: w,
        height: h,
        layout,
        color,
        planes,
        gpu_planes: None,
        hw_decoded,
        sample_aspect: sar,
    })
}

/// Loop utama thread decoder audio yang mendekode paket dan mengisi `AudioRing`.
#[allow(clippy::too_many_arguments)]
fn audio_decode_loop(
    rx: Receiver<DecPacket>,
    ring: Arc<AudioRing>,
    ctx: &mut AVCodecContext,
    tb: f64,
    out_rate: u32,
    out_channels: u16,
    serial: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
) {
    let out_layout = AVChannelLayout::from_nb_channels(out_channels as i32);
    let mut swr: Option<(SwrContext, i32, i32, i32)> = None;
    let mut out_frame = AVFrame::new();
    let mut silent_until: Option<f64> = None;

    while !quit.load(Ordering::Acquire) {
        let item = match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(i) => i,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };
        match item {
            DecPacket::Flush { serial: s, silent_until: su } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                unsafe { ffi::avcodec_flush_buffers(ctx.as_mut_ptr()) };
                swr = None;
                silent_until = su;
            }
            DecPacket::Eof { serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                let _ = ctx.send_packet(None);
                drain_audio_frames(
                    ctx,
                    &ring,
                    &mut swr,
                    &mut out_frame,
                    &out_layout,
                    out_rate,
                    out_channels,
                    tb,
                    s,
                    &mut silent_until,
                    &serial,
                    &quit,
                );
                ring.mark_eof(s);
            }
            DecPacket::Packet { pkt, serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                let _ = ctx.send_packet(Some(&pkt));
                drain_audio_frames(
                    ctx,
                    &ring,
                    &mut swr,
                    &mut out_frame,
                    &out_layout,
                    out_rate,
                    out_channels,
                    tb,
                    s,
                    &mut silent_until,
                    &serial,
                    &quit,
                );
            }
        }
    }
}

/// Mengambil semua frame audio yang siap, melakukan resample, dan menulis ke `AudioRing`.
#[allow(clippy::too_many_arguments)]
fn drain_audio_frames(
    ctx: &mut AVCodecContext,
    ring: &AudioRing,
    swr: &mut Option<(SwrContext, i32, i32, i32)>,
    out_frame: &mut AVFrame,
    out_layout: &AVChannelLayout,
    out_rate: u32,
    out_channels: u16,
    tb: f64,
    cur_serial: u64,
    silent_until: &mut Option<f64>,
    serial: &AtomicU64,
    quit: &AtomicBool,
) {
    loop {
        if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
            return;
        }
        let mut frame = match ctx.receive_frame() {
            Ok(f) => f,
            Err(_) => break,
        };
        let pts_raw = if frame.pts != ffi::AV_NOPTS_VALUE {
            frame.pts
        } else {
            frame.best_effort_timestamp
        };
        let pts = if pts_raw != ffi::AV_NOPTS_VALUE { pts_raw as f64 * tb } else { 0.0 };
        if let Some(target) = *silent_until {
            let dur = if frame.nb_samples > 0 && frame.sample_rate > 0 {
                frame.nb_samples as f64 / frame.sample_rate as f64
            } else {
                0.02
            };
            if pts + dur < target - 0.02 {
                continue;
            }
            *silent_until = None;
        }

        // Normalisasi layout channel UNSPEC pada frame; jika tidak, SwrContext
        // yang diinisialisasi dengan layout bawaan menolak setiap frame dengan INPUT_CHANGED.
        if frame.ch_layout().order == ffi::AV_CHANNEL_ORDER_UNSPEC || frame.ch_layout().nb_channels <= 0 {
            let nb = frame.ch_layout().nb_channels;
            let ch = if nb > 0 { nb } else { out_channels as i32 };
            unsafe {
                let raw = frame.as_mut_ptr();
                ffi::av_channel_layout_uninit(&mut (*raw).ch_layout);
                ffi::av_channel_layout_default(&mut (*raw).ch_layout, ch);
            }
        }

        let in_rate = frame.sample_rate.max(8000);
        let in_ch = frame.ch_layout().nb_channels;
        let need_rebuild = match swr {
            Some((_, fmt, rate, ch)) => *fmt != frame.format || *rate != in_rate || *ch != in_ch,
            None => true,
        };
        if need_rebuild {
            *swr = None;
            let in_layout = frame.ch_layout();
            match SwrContext::new(
                out_layout,
                ffi::AV_SAMPLE_FMT_FLT,
                out_rate as i32,
                &in_layout,
                frame.format,
                in_rate,
            ) {
                Ok(mut s) => match s.init() {
                    Ok(()) => *swr = Some((s, frame.format, in_rate, in_ch)),
                    Err(e) => log::warn!("SwrContext::init failed (fmt={}, rate={}, ch={}): {e}", frame.format, in_rate, in_ch),
                },
                Err(e) => log::warn!("SwrContext::new failed (fmt={}, rate={}, ch={}): {e}", frame.format, in_rate, in_ch),
            }
        }
        let Some((swr_ctx, _, _, _)) = swr.as_mut() else { continue };

        unsafe { ffi::av_frame_unref(out_frame.as_mut_ptr()) };
        out_frame.set_ch_layout(**out_layout);
        out_frame.set_format(ffi::AV_SAMPLE_FMT_FLT);
        out_frame.set_sample_rate(out_rate as i32);
        if let Err(e) = swr_ctx.convert_frame(Some(&frame), out_frame) {
            log::warn!("swr convert_frame failed: {e}");
            *swr = None;
            continue;
        }
        let nb = out_frame.nb_samples.max(0) as usize;
        if nb == 0 || out_frame.data[0].is_null() {
            continue;
        }
        let ch = out_channels as usize;
        let total = nb * ch;
        let samples = unsafe { std::slice::from_raw_parts(out_frame.data[0] as *const f32, total) };

        let mut offset = 0usize;
        while offset < total {
            if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
                return;
            }
            let sub_pts = pts + (offset / ch) as f64 / out_rate as f64;
            match ring.push(cur_serial, sub_pts, &samples[offset..]) {
                Some(0) => std::thread::sleep(Duration::from_millis(4)),
                Some(n) => offset += n,
                None => return,
            }
        }
    }
}
