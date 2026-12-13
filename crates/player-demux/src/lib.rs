//! Media demuxer and decoder pipeline.
//!
//! Spawns three worker threads for each opened file:
//! 1. Demuxer thread: reads container packets into bounded packet queues,
//!    handles seeks, and feeds embedded text subtitle packets into `SharedSubs`.
//! 2. Video decoder thread: decodes packets (D3D11VA hardware acceleration with
//!    automatic multi-threaded software fallback) into the bounded frame queue.
//! 3. Audio decoder thread: decodes and resamples audio into `f32` chunks for
//!    the audio thread.

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use player_core::{
    AudioChunk, AudioMsg, Chapter, ColorInfo, ColorMatrix, MediaInfo, PixelLayout, Plane,
    SharedMediaInfo, StreamInfo, StreamKind, Transfer, VideoFrame, VideoMsg,
};
use player_sub::{decode_packet_text, is_text_codec, Cue, SharedSubs, Track, TrackSource};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avformat::AVFormatContextInput;
use rsmpeg::avutil::{AVChannelLayout, AVFrame, AVHWDeviceContext};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swresample::SwrContext;
use rsmpeg::swscale::SwsContext;
use std::ffi::CString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Bounded packet queue sizes: keeps memory bounded while avoiding stream starvation.
const VIDEO_PKT_CAP: usize = 256;
const AUDIO_PKT_CAP: usize = 512;
/// Decoded video frame queue capacity (each 1080p frame ~3 MB; 8 frames ~24 MB).
pub const VIDEO_FRAME_CAP: usize = 8;

#[derive(Debug)]
pub enum DemuxCmd {
    Seek { target: f64, serial: u64 },
    /// Decode `n` frames while paused and stop.
    StepForward { serial: u64 },
    /// Seek back and silently decode up to the frame right before `target_pts`.
    StepBackward { target_pts: f64, serial: u64 },
    Quit,
}

#[derive(Debug)]
enum DecPacket {
    Packet { pkt: AVPacket, serial: u64 },
    Flush { serial: u64, silent_until: Option<f64> },
    Eof { serial: u64 },
}

pub struct MediaSession {
    cmd_tx: Sender<DemuxCmd>,
    pub video_rx: Receiver<VideoMsg>,
    pub serial: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl MediaSession {
    pub fn open(
        path: &Path,
        hwdec: bool,
        audio_out: Option<(u32, u16, Sender<AudioMsg>)>,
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
                ffi::AVMEDIA_TYPE_VIDEO => StreamKind::Video,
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

        // Chapters.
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

        // Open video & audio decoders before spawning threads so errors surface immediately.
        let (v_dec_ctx, v_tb, v_sar) = if let Some(vi) = v_idx {
            let st = &fmt.streams()[vi];
            let par = st.codecpar();
            let sar = if par.sample_aspect_ratio.num > 0 && par.sample_aspect_ratio.den > 0 {
                par.sample_aspect_ratio.num as f32 / par.sample_aspect_ratio.den as f32
            } else {
                1.0
            };
            (Some(open_video_decoder(&par, hwdec)?), rational_to_f64(st.time_base), sar)
        } else {
            (None, 0.0, 1.0)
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
        let quit = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        if let Some((mut ctx, is_hw)) = v_dec_ctx {
            let q = quit.clone();
            let ser = serial.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("video-dec".into())
                    .spawn(move || {
                        video_decode_loop(v_pkt_rx, video_tx, &mut ctx, is_hw, v_tb, v_sar, ser, q);
                    })?,
            );
        } else {
            drop(v_pkt_rx);
            drop(video_tx);
        }

        if let (Some(mut ctx), Some((rate, channels, audio_tx))) = (a_dec_ctx, audio_out) {
            let q = quit.clone();
            let ser = serial.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("audio-dec".into())
                    .spawn(move || {
                        audio_decode_loop(a_pkt_rx, audio_tx, &mut ctx, a_tb, rate, channels, ser, q);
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
                        fmt,
                        v_idx,
                        a_idx,
                        sub_codecs,
                        subs,
                        cmd_rx,
                        v_pkt_tx,
                        a_pkt_tx,
                        ser,
                        q,
                    );
                })?,
        );

        Ok(Self { cmd_tx, video_rx, serial, quit, threads })
    }

    pub fn seek(&self, target: f64) -> u64 {
        let s = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.cmd_tx.send(DemuxCmd::Seek { target: target.max(0.0), serial: s });
        s
    }

    pub fn step_forward(&self) {
        let s = self.serial.load(Ordering::Acquire);
        let _ = self.cmd_tx.send(DemuxCmd::StepForward { serial: s });
    }

    pub fn step_backward(&self, target_pts: f64) -> u64 {
        let s = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.cmd_tx.send(DemuxCmd::StepBackward { target_pts: target_pts.max(0.0), serial: s });
        s
    }

    pub fn close(mut self) {
        self.quit.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(DemuxCmd::Quit);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(DemuxCmd::Quit);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn find_best(fmt: &mut AVFormatContextInput, kind: ffi::AVMediaType) -> Option<usize> {
    fmt.find_best_stream(kind)
        .ok()
        .flatten()
        .map(|(idx, _)| idx)
}

fn rational_to_f64(r: ffi::AVRational) -> f64 {
    if r.den == 0 { 0.0 } else { r.num as f64 / r.den as f64 }
}

fn dict_get(dict: &rsmpeg::avutil::AVDictionaryRef<'_>, key: &str) -> Option<String> {
    let ck = CString::new(key).ok()?;
    dict.get(&ck, None, 0).map(|e| e.value().to_string_lossy().into_owned())
}

unsafe fn c_dict_get(dict: *mut ffi::AVDictionary, key: &str) -> Option<String> {
    let ck = CString::new(key).ok()?;
    let entry = ffi::av_dict_get(dict, ck.as_ptr(), std::ptr::null(), 0);
    if entry.is_null() || (*entry).value.is_null() {
        return None;
    }
    Some(std::ffi::CStr::from_ptr((*entry).value).to_string_lossy().into_owned())
}

fn open_video_decoder(
    par: &rsmpeg::avcodec::AVCodecParametersRef<'_>,
    want_hw: bool,
) -> Result<(AVCodecContext, bool)> {
    let codec = AVCodec::find_decoder(par.codec_id)
        .ok_or_else(|| anyhow!("unsupported video codec id {}", par.codec_id))?;

    if want_hw {
        if let Ok(hw) = AVHWDeviceContext::create(ffi::AV_HWDEVICE_TYPE_D3D11VA, None, None, 0) {
            let mut ctx = AVCodecContext::new(&codec);
            ctx.apply_codecpar(par)?;
            unsafe {
                let raw = ctx.as_mut_ptr();
                (*raw).hw_device_ctx = ffi::av_buffer_ref(hw.into_inner().as_ptr());
                (*raw).thread_count = 1;
            }
            if ctx.open(None).is_ok() {
                log::info!("video decoder: {} (D3D11VA)", codec.name().to_string_lossy());
                return Ok((ctx, true));
            }
            log::warn!("D3D11VA open failed for {}, falling back to software", codec.name().to_string_lossy());
        }
    }

    let mut ctx = AVCodecContext::new(&codec);
    ctx.apply_codecpar(par)?;
    unsafe {
        (*ctx.as_mut_ptr()).thread_count = 0; // auto multi-thread
    }
    ctx.open(None).context("open software video decoder")?;
    log::info!("video decoder: {} (software)", codec.name().to_string_lossy());
    Ok((ctx, false))
}

fn open_audio_decoder(par: &rsmpeg::avcodec::AVCodecParametersRef<'_>) -> Result<AVCodecContext> {
    let codec = AVCodec::find_decoder(par.codec_id)
        .ok_or_else(|| anyhow!("unsupported audio codec id {}", par.codec_id))?;
    let mut ctx = AVCodecContext::new(&codec);
    ctx.apply_codecpar(par)?;
    ctx.open(None).context("open audio decoder")?;
    log::info!("audio decoder: {}", codec.name().to_string_lossy());
    Ok(ctx)
}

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
    let mut v_overflow: std::collections::VecDeque<DecPacket> = Default::default();
    let mut a_overflow: std::collections::VecDeque<DecPacket> = Default::default();

    while !quit.load(Ordering::Acquire) {
        // Flush overflow packets into bounded channels without blocking the other stream.
        while let Some(pkt) = v_overflow.pop_front() {
            if let Err(crossbeam_channel::TrySendError::Full(p)) = v_pkt_tx.try_send(pkt) {
                v_overflow.push_front(p);
                break;
            }
        }
        while let Some(pkt) = a_overflow.pop_front() {
            if let Err(crossbeam_channel::TrySendError::Full(p)) = a_pkt_tx.try_send(pkt) {
                a_overflow.push_front(p);
                break;
            }
        }

        // Process pending commands without blocking unless we are at EOF.
        let cmd = if eof_sent_for.is_some() && v_overflow.is_empty() && a_overflow.is_empty() {
            cmd_rx.recv().ok()
        } else {
            cmd_rx.try_recv().ok()
        };

        if let Some(cmd) = cmd {
            match cmd {
                DemuxCmd::Quit => break,
                DemuxCmd::Seek { target, serial: s } => {
                    v_overflow.clear();
                    a_overflow.clear();
                    let ts = (target * ffi::AV_TIME_BASE as f64) as i64;
                    if let Err(e) = fmt.seek(-1, ts, ffi::AVSEEK_FLAG_BACKWARD as i32) {
                        log::warn!("seek failed: {e}");
                    }
                    if v_idx.is_some() {
                        let _ = v_pkt_tx.send(DecPacket::Flush { serial: s, silent_until: None });
                    }
                    if a_idx.is_some() {
                        let _ = a_pkt_tx.send(DecPacket::Flush { serial: s, silent_until: None });
                    }
                    eof_sent_for = None;
                    continue;
                }
                DemuxCmd::StepForward { serial: s } => {
                    let _ = s;
                }
                DemuxCmd::StepBackward { target_pts, serial: s } => {
                    v_overflow.clear();
                    a_overflow.clear();
                    let ts = (target_pts * ffi::AV_TIME_BASE as f64) as i64;
                    let _ = fmt.seek(-1, ts, ffi::AVSEEK_FLAG_BACKWARD as i32);
                    if v_idx.is_some() {
                        let _ = v_pkt_tx.send(DecPacket::Flush {
                            serial: s,
                            silent_until: Some(target_pts),
                        });
                    }
                    if a_idx.is_some() {
                        let _ = a_pkt_tx.send(DecPacket::Flush { serial: s, silent_until: None });
                    }
                    eof_sent_for = None;
                    continue;
                }
            }
        }

        let cur_serial = serial.load(Ordering::Acquire);
        if eof_sent_for == Some(cur_serial) {
            continue;
        }

        // Backpressure: pause reading only when both active queues are healthy or one overflow is large.
        let v_full = v_idx.is_some() && !v_overflow.is_empty();
        let a_full = a_idx.is_some() && !a_overflow.is_empty();
        let any_starving = (v_idx.is_some() && v_pkt_tx.is_empty() && v_overflow.is_empty())
            || (a_idx.is_some() && a_pkt_tx.is_empty() && a_overflow.is_empty());
        if (v_full && a_full) || v_overflow.len() >= 1024 || a_overflow.len() >= 1024 || ((v_full || a_full) && !any_starving) {
            std::thread::sleep(std::time::Duration::from_millis(4));
            continue;
        }

        match fmt.read_packet() {
            Ok(Some(pkt)) => {
                let si = pkt.stream_index as usize;
                if Some(si) == v_idx {
                    let msg = DecPacket::Packet { pkt, serial: cur_serial };
                    if let Err(crossbeam_channel::TrySendError::Full(m)) = v_pkt_tx.try_send(msg) {
                        v_overflow.push_back(m);
                    }
                } else if Some(si) == a_idx {
                    let msg = DecPacket::Packet { pkt, serial: cur_serial };
                    if let Err(crossbeam_channel::TrySendError::Full(m)) = a_pkt_tx.try_send(msg) {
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

#[allow(clippy::too_many_arguments)]
fn video_decode_loop(
    rx: Receiver<DecPacket>,
    tx: Sender<VideoMsg>,
    ctx: &mut AVCodecContext,
    is_hw: bool,
    tb: f64,
    sar: f32,
    serial: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
) {
    let mut _cur_serial = serial.load(Ordering::Acquire);
    let mut silent_until: Option<f64> = None;
    let mut sws: Option<SwsContext> = None;
    let mut hw_tmp = AVFrame::new();
    let mut sw_tmp = AVFrame::new();

    while !quit.load(Ordering::Acquire) {
        let item = match rx.recv_timeout(std::time::Duration::from_millis(30)) {
            Ok(i) => i,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        match item {
            DecPacket::Flush { serial: s, silent_until: su } => {
                unsafe { ffi::avcodec_flush_buffers(ctx.as_mut_ptr()) };
                _cur_serial = s;
                silent_until = su;
            }
            DecPacket::Eof { serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                let _ = ctx.send_packet(None);
                drain_video_frames(
                    ctx,
                    &tx,
                    is_hw,
                    tb,
                    sar,
                    s,
                    &mut silent_until,
                    &mut sws,
                    &mut hw_tmp,
                    &mut sw_tmp,
                    &serial,
                    &quit,
                );
                let _ = tx.send(VideoMsg::Eof(s));
            }
            DecPacket::Packet { pkt, serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                _cur_serial = s;
                if let Err(e) = ctx.send_packet(Some(&pkt)) {
                    if !matches!(e, RsmpegError::DecoderFullError) {
                        log::debug!("video send_packet: {e}");
                    }
                }
                drain_video_frames(
                    ctx,
                    &tx,
                    is_hw,
                    tb,
                    sar,
                    s,
                    &mut silent_until,
                    &mut sws,
                    &mut hw_tmp,
                    &mut sw_tmp,
                    &serial,
                    &quit,
                );
            }
        }
    }
}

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
    serial: &AtomicU64,
    quit: &AtomicBool,
) {
    loop {
        if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
            return;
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
            if pts + duration < target - 0.002 {
                continue;
            }
            *silent_until = None;
        }

        // Transfer D3D11VA surface to CPU staging frame if needed.
        let src: &AVFrame = if frame.format == ffi::AV_PIX_FMT_D3D11 {
            if hw_tmp.hwframe_transfer_data(&frame).is_err() {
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
            hw_tmp
        } else {
            &frame
        };

        let vf = match extract_video_frame(src, pts, duration, cur_serial, is_hw, sar, sws, sw_tmp) {
            Some(v) => v,
            None => continue,
        };
        let mut msg = VideoMsg::Frame(vf);
        loop {
            if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
                return;
            }
            match tx.send_timeout(msg, std::time::Duration::from_millis(15)) {
                Ok(()) => break,
                Err(crossbeam_channel::SendTimeoutError::Timeout(m)) => msg = m,
                Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_video_frame(
    src: &AVFrame,
    pts: f64,
    duration: f64,
    serial: u64,
    hw_decoded: bool,
    sar: f32,
    sws: &mut Option<SwsContext>,
    sw_tmp: &mut AVFrame,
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
        let mut data = Vec::with_capacity(total);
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

    let color = ColorInfo {
        matrix: match src.colorspace {
            ffi::AVCOL_SPC_BT470BG | ffi::AVCOL_SPC_SMPTE170M | ffi::AVCOL_SPC_SMPTE240M => ColorMatrix::Bt601,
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
    };

    Some(VideoFrame {
        serial,
        pts,
        duration,
        width: w,
        height: h,
        layout,
        color,
        planes,
        hw_decoded,
        sample_aspect: sar,
    })
}

#[allow(clippy::too_many_arguments)]
fn audio_decode_loop(
    rx: Receiver<DecPacket>,
    tx: Sender<AudioMsg>,
    ctx: &mut AVCodecContext,
    tb: f64,
    out_rate: u32,
    out_channels: u16,
    serial: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
) {
    let mut _cur_serial = serial.load(Ordering::Acquire);
    let out_layout = AVChannelLayout::from_nb_channels(out_channels as i32);
    let mut swr: Option<SwrContext> = None;

    while !quit.load(Ordering::Acquire) {
        let item = match rx.recv_timeout(std::time::Duration::from_millis(30)) {
            Ok(i) => i,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };
        match item {
            DecPacket::Flush { serial: s, .. } => {
                unsafe { ffi::avcodec_flush_buffers(ctx.as_mut_ptr()) };
                swr = None;
                _cur_serial = s;
            }
            DecPacket::Eof { serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                let _ = ctx.send_packet(None);
                drain_audio_frames(ctx, &tx, &mut swr, &out_layout, out_rate, out_channels, tb, s, &serial, &quit);
                let _ = tx.send(AudioMsg::Eof(s));
            }
            DecPacket::Packet { pkt, serial: s } => {
                if s < serial.load(Ordering::Acquire) {
                    continue;
                }
                _cur_serial = s;
                let _ = ctx.send_packet(Some(&pkt));
                drain_audio_frames(ctx, &tx, &mut swr, &out_layout, out_rate, out_channels, tb, s, &serial, &quit);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_audio_frames(
    ctx: &mut AVCodecContext,
    tx: &Sender<AudioMsg>,
    swr: &mut Option<SwrContext>,
    out_layout: &AVChannelLayout,
    out_rate: u32,
    out_channels: u16,
    tb: f64,
    cur_serial: u64,
    serial: &AtomicU64,
    quit: &AtomicBool,
) {
    loop {
        if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
            return;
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

        if swr.is_none() {
            let in_layout = frame.ch_layout();
            if let Ok(mut s) = SwrContext::new(
                out_layout,
                ffi::AV_SAMPLE_FMT_FLT,
                out_rate as i32,
                &in_layout,
                frame.format,
                frame.sample_rate.max(8000),
            ) {
                if s.init().is_ok() {
                    *swr = Some(s);
                }
            }
        }
        let Some(swr_ctx) = swr.as_mut() else { continue };

        let mut out_frame = AVFrame::new();
        out_frame.set_ch_layout(**out_layout);
        out_frame.set_format(ffi::AV_SAMPLE_FMT_FLT);
        out_frame.set_sample_rate(out_rate as i32);
        if swr_ctx.convert_frame(Some(&frame), &mut out_frame).is_err() {
            continue;
        }
        let nb = out_frame.nb_samples.max(0) as usize;
        if nb == 0 || out_frame.data[0].is_null() {
            continue;
        }
        let total = nb * out_channels as usize;
        let samples = unsafe {
            std::slice::from_raw_parts(out_frame.data[0] as *const f32, total).to_vec()
        };
        let mut msg = AudioMsg::Chunk(AudioChunk { serial: cur_serial, pts, samples });
        loop {
            if quit.load(Ordering::Acquire) || cur_serial < serial.load(Ordering::Acquire) {
                return;
            }
            match tx.send_timeout(msg, std::time::Duration::from_millis(15)) {
                Ok(()) => break,
                Err(crossbeam_channel::SendTimeoutError::Timeout(m)) => msg = m,
                Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return,
            }
        }
    }
}
