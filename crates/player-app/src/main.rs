#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod win11;

use anyhow::Result;
use player_audio::{AudioOutput, AudioShared};
use player_core::config::parse_hex_color;
use player_core::{
    skip_intro_target, skip_outro_target, AbRepeat, Config, MasterClock, MediaInfo, Playlist,
    RecentFiles, SharedMediaInfo, VideoFrame, VideoMsg,
};
use player_demux::MediaSession;
use player_render::{Renderer, Scaler, ToneMap};
use player_sub::{autoload, load_file, SharedSubs, SubtitleState};
use player_ui::{
    action_from_name, ConfigWatcher, KeyMap, UiAction, UiSnapshot, UiState, LUCIDE_FONT,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowAttributes, WindowId};

/// Menginisialisasi konfigurasi, daftar putar awal, dan menjalankan event loop aplikasi.
fn main() -> Result<()> {
    let boot_time = Instant::now();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cfg_path = Config::default_path();
    let cfg = Config::load_or_create(&cfg_path);
    let recent = RecentFiles::load(&cfg_path);
    let watcher = ConfigWatcher::new(cfg_path);

    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let mut playlist = Playlist::default();
    if !args.is_empty() {
        playlist.add(args);
    }

    let event_loop = EventLoop::new()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = PlayerApp::new(cfg, watcher, playlist, recent, boot_time);
    event_loop.run_app(&mut app)?;
    Ok(())
}

struct PlayerApp {
    cfg: Config,
    keymap: KeyMap,
    watcher: ConfigWatcher,
    playlist: Playlist,
    recent: RecentFiles,
    clock: Arc<MasterClock>,
    audio_shared: Arc<AudioShared>,
    audio: Option<AudioOutput>,
    audio_tried: bool,
    boot_time: Instant,
    subs: SharedSubs,
    info: SharedMediaInfo,
    cached_info: MediaInfo,
    session: Option<MediaSession>,
    pending_frames: VecDeque<VideoFrame>,
    current_frame_pts: f64,
    current_frame_dur: f64,
    last_hw_decoded: bool,
    video_eof: bool,
    pending_step: bool,
    ab: AbRepeat,
    hdr_mode: String,
    modifiers: ModifiersState,
    ui: UiState,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    egui_ctx: egui::Context,
    egui_winit: Option<egui_winit::State>,
    egui_wgpu: Option<egui_wgpu::Renderer>,
    last_click: Option<Instant>,
    cursor_hidden: bool,
    file_hovered: bool,
    needs_redraw: bool,
    was_maximized_before_fs: bool,
    in_resize_border: bool,
    cursor_pos: winit::dpi::PhysicalPosition<f64>,
    window_title: String,
}

impl PlayerApp {
    /// Membuat instance `PlayerApp` dengan state pemutaran, clock, dan UI awal.
    fn new(
        cfg: Config,
        watcher: ConfigWatcher,
        playlist: Playlist,
        recent: RecentFiles,
        boot_time: Instant,
    ) -> Self {
        let clock = Arc::new(MasterClock::new());
        let audio_shared = AudioShared::new(clock.clone());
        audio_shared.set_volume(cfg.general.volume);
        let keymap = KeyMap::from_config(&cfg);
        let hdr_mode = cfg.video.hdr.clone();
        Self {
            cfg,
            keymap,
            watcher,
            playlist,
            recent,
            clock,
            audio_shared,
            audio: None,
            audio_tried: false,
            boot_time,
            subs: Arc::new(RwLock::new(SubtitleState::default())),
            info: Arc::new(RwLock::new(MediaInfo::default())),
            cached_info: MediaInfo::default(),
            session: None,
            pending_frames: VecDeque::new(),
            current_frame_pts: 0.0,
            current_frame_dur: 1.0 / 24.0,
            last_hw_decoded: false,
            video_eof: false,
            pending_step: false,
            ab: AbRepeat::Off,
            hdr_mode,
            modifiers: ModifiersState::empty(),
            ui: UiState::default(),
            window: None,
            renderer: None,
            egui_ctx: egui::Context::default(),
            egui_winit: None,
            egui_wgpu: None,
            last_click: None,
            cursor_hidden: false,
            file_hovered: false,
            needs_redraw: true,
            was_maximized_before_fs: false,
            in_resize_border: false,
            cursor_pos: winit::dpi::PhysicalPosition::new(0.0, 0.0),
            window_title: "Velo".into(),
        }
    }

    /// Menerapkan konfigurasi baru ke renderer, audio, jendela DWM, dan font UI.
    fn apply_config(&mut self, new_cfg: Config) {
        self.cfg = new_cfg;
        self.keymap = KeyMap::from_config(&self.cfg);
        self.audio_shared.set_volume(self.cfg.general.volume);
        if let Some(r) = &mut self.renderer {
            r.settings.scaler = Scaler::parse(&self.cfg.video.scaler);
            r.settings.sharpness = self.cfg.video.sharpness;
            r.settings.brightness = self.cfg.video.brightness;
            r.settings.contrast = self.cfg.video.contrast;
            r.settings.saturation = self.cfg.video.saturation;
            r.settings.gamma = self.cfg.video.gamma;
            r.settings.tonemap = ToneMap::parse(&self.cfg.video.tonemap);
            r.settings.peak_nits = self.cfg.video.hdr_peak_nits;
            r.settings.sdr_white_nits = self.cfg.video.sdr_white_nits;
            if self.cfg.video.lut.is_empty() {
                let _ = r.set_lut(None);
            } else {
                let _ = r.set_lut(Some(std::path::Path::new(&self.cfg.video.lut)));
            }
        }
        if let Some(w) = &self.window {
            win11::apply_dwm(
                w,
                &self.cfg.theme.backdrop,
                self.cfg.theme.dark_mode,
                self.cfg.theme.rounded_corners,
            );
            w.set_window_level(if self.cfg.general.always_on_top {
                winit::window::WindowLevel::AlwaysOnTop
            } else {
                winit::window::WindowLevel::Normal
            });
        }
        self.load_custom_font();
        self.ui.toast("Config reloaded");
    }

    /// Memuat font ikon Lucide dan font subtitel kustom ke konteks egui.
    fn load_custom_font(&self) {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "lucide".to_owned(),
            Arc::new(egui::FontData::from_static(LUCIDE_FONT)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push("lucide".to_owned());
        if !self.cfg.subtitle.font.is_empty() {
            if let Ok(bytes) = std::fs::read(&self.cfg.subtitle.font) {
                fonts.font_data.insert(
                    "custom-sub".to_owned(),
                    Arc::new(egui::FontData::from_owned(bytes)),
                );
                fonts
                    .families
                    .entry(egui::FontFamily::Proportional)
                    .or_default()
                    .insert(0, "custom-sub".to_owned());
            }
        }
        self.egui_ctx.set_fonts(fonts);
    }

    /// Mengaktifkan atau menonaktifkan mode layar penuh borderless beserta sudut jendela DWM.
    fn set_fullscreen_mode(&mut self, enter: bool) {
        let Some(w) = &self.window else { return };
        if enter {
            // Batalkan maximize terlebih dahulu dan hapus sudut membulat DWM agar layar penuh
            // borderless menutupi seluruh monitor tanpa celah sudut atau inset area kerja.
            self.was_maximized_before_fs = w.is_maximized();
            if self.was_maximized_before_fs {
                w.set_maximized(false);
            }
            win11::set_fullscreen_corners(w, true, self.cfg.theme.rounded_corners);
            w.set_fullscreen(Some(Fullscreen::Borderless(w.current_monitor())));
        } else {
            w.set_fullscreen(None);
            win11::set_fullscreen_corners(w, false, self.cfg.theme.rounded_corners);
            if self.was_maximized_before_fs {
                w.set_maximized(true);
                self.was_maximized_before_fs = false;
            }
        }
        self.needs_redraw = true;
    }

    /// Membuka output audio satu kali jika belum pernah dicoba sebelumnya.
    fn ensure_audio(&mut self) {
        if self.audio_tried {
            return;
        }
        self.audio_tried = true;
        match AudioOutput::open(self.audio_shared.clone()) {
            Ok(a) => self.audio = Some(a),
            Err(e) => log::warn!("audio output unavailable: {e}"),
        }
    }

    /// Membuka file media aktif dari daftar putar, memulai sesi demux, dan memuat subtitel otomatis.
    fn open_current(&mut self) {
        let Some(path) = self.playlist.current().cloned() else { return };
        self.ensure_audio();
        if let Some(s) = self.session.take() {
            s.close();
        }
        let serial = self.audio_shared.serial.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(a) = &self.audio {
            a.reset(serial);
        }
        self.pending_frames.clear();
        self.current_frame_pts = 0.0;
        self.video_eof = false;
        self.pending_step = false;
        self.ab = AbRepeat::Off;
        if let Some(r) = &mut self.renderer {
            r.clear_video();
        }
        {
            let mut sg = self.subs.write().unwrap();
            sg.clear();
            if self.cfg.general.autoload_subtitles {
                for p in autoload(&path) {
                    if let Some(track) = load_file(&p) {
                        sg.add_track(track, true);
                    }
                }
            }
        }

        let serial_arc = Arc::new(std::sync::atomic::AtomicU64::new(serial));
        self.clock.set(0.0);
        self.clock.set_paused(self.cfg.general.resume_paused);
        self.clock.set_audio_driven(false);
        self.audio_shared.active.store(false, Ordering::Release);

        let dxgi_adapter = self.renderer.as_ref().and_then(|r| r.dxgi_adapter_index);
        let audio_arg = self
            .audio
            .as_ref()
            .map(|a| (a.rate, a.channels, a.ring()));

        match MediaSession::open(
            &path,
            self.cfg.general.hwdec,
            dxgi_adapter,
            audio_arg,
            self.subs.clone(),
            self.info.clone(),
            serial_arc,
        ) {
            Ok(sess) => {
                let info = self.info.read().unwrap().clone();
                self.audio_shared.active.store(info.has_audio, Ordering::Release);
                self.clock.set_audio_driven(false);
                win11::inhibit_sleep(!self.clock.paused());
                self.cached_info = info;
                self.recent.push(&path);
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Velo".into());
                self.window_title = name.clone();
                if let Some(w) = &self.window {
                    w.set_title(&format!("{name} - Velo"));
                }
                self.session = Some(sess);
                self.ui.poke();
            }
            Err(e) => {
                log::error!("open failed: {e:#}");
                self.ui.toast(format!("Failed to open: {e}"));
            }
        }
    }

    /// Melakukan seek ke posisi waktu target dan menyinkronkan ulang clock serta antrean frame.
    fn seek_to(&mut self, target: f64) {
        let Some(sess) = &self.session else { return };
        let dur = self.cached_info.duration;
        let max_seek = if dur > 0.25 { dur - 0.08 } else { dur };
        let target = if dur > 0.0 { target.clamp(0.0, max_seek) } else { target.max(0.0) };
        let new_serial = sess.seek(target);
        self.audio_shared.serial.store(new_serial, Ordering::Release);
        if let Some(a) = &self.audio {
            a.reset(new_serial);
        }
        for f in self.pending_frames.drain(..) {
            sess.pool.recycle(f);
        }
        self.video_eof = false;
        self.pending_step = self.clock.paused();
        self.clock.set_audio_driven(false);
        self.clock.set(target);
        self.current_frame_pts = target;
    }

    /// Menjalankan aksi UI dari tombol, pintasan keyboard, atau menu ke state pemutar.
    fn handle_action(&mut self, action: UiAction, event_loop: &ActiveEventLoop) {
        self.ui.poke();
        match action {
            UiAction::PlayPause => {
                let p = !self.clock.paused();
                self.clock.set_paused(p);
                win11::inhibit_sleep(!p && self.session.is_some());
                self.ui.toast(if p { "Paused" } else { "Playing" });
            }
            UiAction::Stop => {
                self.clock.set_paused(true);
                self.seek_to(0.0);
                win11::inhibit_sleep(false);
            }
            UiAction::SeekRelative(d) => {
                let target = self.clock.get() + d;
                self.seek_to(target);
                self.ui.toast(format!("Seek {}", player_core::fmt_time(target)));
            }
            UiAction::SeekAbsolute(t) => {
                self.seek_to(t);
            }
            UiAction::VolumeDelta(d) => {
                let v = (self.audio_shared.volume() + d).clamp(0.0, 2.0);
                self.audio_shared.set_volume(v);
                self.audio_shared.muted.store(false, Ordering::Relaxed);
                self.ui.toast(format!("Volume {}%", (v * 100.0).round() as i32));
            }
            UiAction::SetVolume(v) => {
                self.audio_shared.set_volume(v);
                self.audio_shared.muted.store(false, Ordering::Relaxed);
            }
            UiAction::ToggleMute => {
                let m = !self.audio_shared.muted.load(Ordering::Relaxed);
                self.audio_shared.muted.store(m, Ordering::Relaxed);
                self.ui.toast(if m { "Muted" } else { "Unmuted" });
            }
            UiAction::SpeedDelta(d) => {
                let s = (self.clock.speed() + d).clamp(0.25, 4.0);
                self.clock.set_speed(s);
                self.ui.toast(format!("Speed {s:.2}x"));
            }
            UiAction::SetSpeed(s) => {
                self.clock.set_speed(s);
                self.ui.toast(format!("Speed {:.2}x", self.clock.speed()));
            }
            UiAction::FrameStep => {
                self.clock.set_paused(true);
                if let Some(sess) = &self.session {
                    sess.step_forward();
                    self.pending_step = true;
                }
            }
            UiAction::FrameBack => {
                self.clock.set_paused(true);
                let step = self.current_frame_dur.max(1.0 / 60.0);
                let target = (self.current_frame_pts - step * 1.1).max(0.0);
                if let Some(sess) = &self.session {
                    let s = sess.step_backward(target);
                    self.audio_shared.serial.store(s, Ordering::Release);
                    if let Some(a) = &self.audio {
                        a.reset(s);
                    }
                    for f in self.pending_frames.drain(..) {
                        sess.pool.recycle(f);
                    }
                    self.clock.set_audio_driven(false);
                    self.pending_step = true;
                }
            }
            UiAction::AbRepeat => {
                self.ab.cycle(self.clock.get());
                self.ui.toast(self.ab.label());
            }
            UiAction::ToggleAutoReplay => {
                self.cfg.general.auto_replay = !self.cfg.general.auto_replay;
                let msg = if self.cfg.general.auto_replay {
                    "Auto Replay: On"
                } else {
                    "Auto Replay: Off"
                };
                self.ui.toast(msg);
            }
            UiAction::SkipIntro => {
                let target = skip_intro_target(
                    &self.cached_info.chapters,
                    self.clock.get(),
                    self.cfg.general.skip_seconds,
                );
                self.seek_to(target);
                self.ui.toast(format!("Skipped to {}", player_core::fmt_time(target)));
            }
            UiAction::SkipOutro => {
                match skip_outro_target(&self.cached_info.chapters, self.clock.get()) {
                    Some(t) => {
                        self.seek_to(t);
                        self.ui.toast(format!("Skipped to {}", player_core::fmt_time(t)));
                    }
                    None => {
                        if self.playlist.next().is_some() {
                            self.open_current();
                        }
                    }
                }
            }
            UiAction::NextChapter => {
                let now = self.clock.get();
                if let Some((t, title)) = self
                    .cached_info
                    .chapters
                    .iter()
                    .find(|c| c.start > now + 0.5)
                    .map(|c| (c.start, c.title.clone()))
                {
                    self.seek_to(t);
                    self.ui.toast(title);
                }
            }
            UiAction::PrevChapter => {
                let now = self.clock.get();
                if let Some((t, title)) = self
                    .cached_info
                    .chapters
                    .iter()
                    .rev()
                    .find(|c| c.start < now - 2.0)
                    .map(|c| (c.start, c.title.clone()))
                {
                    self.seek_to(t);
                    self.ui.toast(title);
                }
            }
            UiAction::NextFile => {
                if self.playlist.next().is_some() {
                    self.open_current();
                }
            }
            UiAction::PrevFile => {
                if self.playlist.prev().is_some() {
                    self.open_current();
                }
            }
            UiAction::SelectPlaylist(idx) => {
                if self.playlist.select(idx).is_some() {
                    self.open_current();
                }
            }
            UiAction::SubDelayDelta(ms) => {
                let mut sg = self.subs.write().unwrap();
                sg.offset_ms += ms;
                self.ui.toast(format!("Subtitle sync {:+} ms", sg.offset_ms));
            }
            UiAction::SubCycle => {
                let mut sg = self.subs.write().unwrap();
                sg.cycle();
                self.ui.toast(format!("Subtitle: {}", sg.selected_name()));
            }
            UiAction::SelectSub(sel) => {
                self.subs.write().unwrap().selected = sel;
            }
            UiAction::RotateCw => {
                if let Some(r) = &mut self.renderer {
                    r.settings.transform.rotate_cw();
                    self.ui.toast(format!("Rotate {}°", r.settings.transform.rotation));
                }
            }
            UiAction::RotateCcw => {
                if let Some(r) = &mut self.renderer {
                    r.settings.transform.rotate_ccw();
                    self.ui.toast(format!("Rotate {}°", r.settings.transform.rotation));
                }
            }
            UiAction::ZoomDelta(d) => {
                if let Some(r) = &mut self.renderer {
                    let z = (r.settings.zoom + d).clamp(0.5, 4.0);
                    r.settings.zoom = z;
                    self.ui.toast(format!("Zoom {:.0}%", z * 100.0));
                }
            }
            UiAction::FlipH => {
                if let Some(r) = &mut self.renderer {
                    r.settings.transform.flip_h = !r.settings.transform.flip_h;
                }
            }
            UiAction::FlipV => {
                if let Some(r) = &mut self.renderer {
                    r.settings.transform.flip_v = !r.settings.transform.flip_v;
                }
            }
            UiAction::ToggleFullscreen => {
                let is_fs = self.window.as_ref().and_then(|w| w.fullscreen()).is_some();
                self.set_fullscreen_mode(!is_fs);
            }
            UiAction::ExitFullscreen => {
                let is_fs = self.window.as_ref().and_then(|w| w.fullscreen()).is_some();
                if is_fs {
                    self.set_fullscreen_mode(false);
                } else if self.ui.show_tools || self.ui.show_settings || self.ui.show_playlist {
                    self.ui.show_tools = false;
                    self.ui.show_settings = false;
                    self.ui.show_playlist = false;
                }
            }
            UiAction::OpenFile => {
                if let Some(files) = rfd::FileDialog::new()
                    .add_filter("Media", player_core::playlist::MEDIA_EXTENSIONS)
                    .pick_files()
                {
                    let idx = self.playlist.add(files);
                    self.playlist.select(idx);
                    self.open_current();
                }
            }
            UiAction::OpenPath(path) => {
                let idx = self.playlist.add([path]);
                self.playlist.select(idx);
                self.open_current();
            }
            UiAction::DragWindow => {
                if let Some(w) = &self.window {
                    let _ = w.drag_window();
                }
            }
            UiAction::MinimizeWindow => {
                if let Some(w) = &self.window {
                    w.set_minimized(true);
                }
            }
            UiAction::ToggleMaximizeWindow => {
                let is_fs = self.window.as_ref().and_then(|w| w.fullscreen()).is_some();
                if is_fs {
                    self.set_fullscreen_mode(false);
                } else if let Some(w) = &self.window {
                    w.set_maximized(!w.is_maximized());
                }
            }
            UiAction::OpenSubFile => {
                if let Some(file) = rfd::FileDialog::new()
                    .add_filter("Subtitles", &["srt", "vtt", "ass", "ssa"])
                    .pick_file()
                {
                    if let Some(t) = load_file(&file) {
                        let name = t.name.clone();
                        self.subs.write().unwrap().add_track(t, true);
                        self.ui.toast(format!("Loaded {name}"));
                    }
                }
            }
            UiAction::OpenLutFile => {
                if let Some(file) = rfd::FileDialog::new()
                    .add_filter("3D LUT", &["cube"])
                    .pick_file()
                {
                    if let Some(r) = &mut self.renderer {
                        match r.set_lut(Some(&file)) {
                            Ok(()) => self.ui.toast("LUT applied"),
                            Err(e) => self.ui.toast(format!("LUT error: {e}")),
                        }
                    }
                }
            }
            UiAction::ClearLut => {
                if let Some(r) = &mut self.renderer {
                    let _ = r.set_lut(None);
                }
            }
            UiAction::ToggleSettings => self.ui.show_settings = !self.ui.show_settings,
            UiAction::TogglePlaylist => self.ui.show_playlist = !self.ui.show_playlist,
            UiAction::ToggleInfo => self.ui.show_info = !self.ui.show_info,
            UiAction::SetScaler(s) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.scaler = Scaler::parse(&s);
                }
            }
            UiAction::SetSharpness(v) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.sharpness = v;
                }
            }
            UiAction::SetBrightness(v) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.brightness = v;
                }
            }
            UiAction::SetContrast(v) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.contrast = v;
                }
            }
            UiAction::SetSaturation(v) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.saturation = v;
                }
            }
            UiAction::SetGamma(v) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.gamma = v;
                }
            }
            UiAction::SetTonemap(t) => {
                if let Some(r) = &mut self.renderer {
                    r.settings.tonemap = ToneMap::parse(&t);
                }
            }
            UiAction::SetHdrMode(m) => {
                self.hdr_mode = m.clone();
                let want_hdr = match m.to_ascii_lowercase().as_str() {
                    "on" => true,
                    "off" => false,
                    _ => win11::monitor_supports_hdr(),
                };
                if let Some(r) = &mut self.renderer {
                    if r.set_hdr_output(want_hdr) {
                        self.egui_wgpu = Some(egui_wgpu::Renderer::new(
                            &r.device,
                            r.format(),
                            None,
                            1,
                            false,
                        ));
                    }
                    let label = if r.hdr_output { "HDR10 (scRGB)" } else { "SDR" };
                    self.ui.toast(format!("Output: {label}"));
                }
            }
            UiAction::ResetColor => {
                if let Some(r) = &mut self.renderer {
                    r.settings.brightness = 0.0;
                    r.settings.contrast = 1.0;
                    r.settings.saturation = 1.0;
                    r.settings.gamma = 1.0;
                }
            }
            UiAction::Quit => {
                if let Some(s) = self.session.take() {
                    s.close();
                }
                win11::inhibit_sleep(false);
                event_loop.exit();
            }
        }
    }

    /// Mengambil frame video dari sesi demux, menyinkronkan PTS dengan master clock, dan mengunggahnya ke GPU.
    fn pump_video(&mut self) {
        let Some(sess) = &self.session else { return };
        let cur_serial = sess.serial.load(Ordering::Acquire);
        let pool = sess.pool.clone();
        while self.pending_frames.len() < 3 {
            let Ok(msg) = sess.video_rx.try_recv() else { break };
            match msg {
                VideoMsg::Frame(f) => {
                    if f.serial >= cur_serial {
                        self.pending_frames.push_back(f);
                    } else {
                        pool.recycle(f);
                    }
                }
                VideoMsg::Eof(s) => {
                    if s >= cur_serial {
                        self.video_eof = true;
                    }
                }
            }
        }
        // Buang frame lama dari hasil seek sebelumnya.
        while let Some(front) = self.pending_frames.front() {
            if front.serial < cur_serial {
                if let Some(old) = self.pending_frames.pop_front() {
                    pool.recycle(old);
                }
            } else {
                break;
            }
        }

        // Frame pertama setelah membuka/seek, atau langkah satu frame non-blokir saat dijeda.
        let need_first = self.renderer.as_ref().map(|r| !r.has_video()).unwrap_or(false);
        if need_first || self.pending_step {
            if let Some(f) = self.pending_frames.pop_front() {
                self.pending_step = false;
                self.current_frame_pts = f.pts;
                if f.duration > 0.0 {
                    self.current_frame_dur = f.duration;
                }
                self.last_hw_decoded = f.hw_decoded;
                if self.clock.paused() {
                    self.clock.set(f.pts);
                }
                if let Some(r) = &mut self.renderer {
                    r.upload(&f);
                }
                pool.recycle(f);
                self.needs_redraw = true;
            }
        }

        if self.clock.paused() {
            return;
        }

        let now_pts = self.clock.get();
        if let Some(target) = self.ab.check(now_pts) {
            self.seek_to(target);
            return;
        }

        let mut chosen: Option<VideoFrame> = None;
        while let Some(front) = self.pending_frames.front() {
            if front.pts <= now_pts + 0.004 {
                if let Some(prev) = chosen.take() {
                    pool.recycle(prev);
                }
                chosen = self.pending_frames.pop_front();
            } else {
                break;
            }
        }
        if let Some(f) = chosen {
            self.current_frame_pts = f.pts;
            if f.duration > 0.0 {
                self.current_frame_dur = f.duration;
            }
            self.last_hw_decoded = f.hw_decoded;
            if let Some(r) = &mut self.renderer {
                r.upload(&f);
            }
            pool.recycle(f);
        }

        // Lanjutkan daftar putar secara otomatis saat semua stream aktif mencapai EOF.
        let has_video = self.cached_info.has_video;
        let has_audio = self.cached_info.has_audio && self.audio.is_some();
        let video_done = !has_video || (self.video_eof && self.pending_frames.is_empty());
        let audio_done =
            !has_audio || self.audio_shared.eof_serial.load(Ordering::Acquire) == cur_serial;
        if (has_video || has_audio) && video_done && audio_done {
            if self.cfg.general.auto_replay {
                self.seek_to(0.0);
                self.clock.set_paused(false);
                win11::inhibit_sleep(true);
            } else if self.playlist.next().is_some() {
                self.open_current();
            } else {
                self.clock.set_paused(true);
                win11::inhibit_sleep(false);
            }
        }
    }

    /// Merender frame video dan overlay egui ke swapchain lalu menampilkannya ke layar.
    fn render_frame(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else { return };
        let Some(renderer) = self.renderer.as_mut() else { return };
        let Some(egui_winit) = self.egui_winit.as_mut() else { return };
        let Some(egui_wgpu) = self.egui_wgpu.as_mut() else { return };

        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }

        let raw_input = egui_winit.take_egui_input(&window);
        let info = &self.cached_info;
        let subs = self.subs.read().unwrap();
        let snap = UiSnapshot {
            cfg: &self.cfg,
            info,
            playlist: &self.playlist,
            recent: &self.recent,
            subs: &subs,
            title: &self.window_title,
            pos: self.clock.get(),
            paused: self.clock.paused(),
            volume: self.audio_shared.volume(),
            muted: self.audio_shared.muted.load(Ordering::Relaxed),
            speed: self.clock.speed(),
            ab: self.ab,
            auto_replay: self.cfg.general.auto_replay,
            transform: renderer.settings.transform,
            scaler: renderer.settings.scaler.name(),
            sharpness: renderer.settings.sharpness,
            brightness: renderer.settings.brightness,
            contrast: renderer.settings.contrast,
            saturation: renderer.settings.saturation,
            gamma: renderer.settings.gamma,
            tonemap: renderer.settings.tonemap.name(),
            hdr_mode: &self.hdr_mode,
            hdr_output: renderer.hdr_output,
            lut_enabled: renderer.lut_enabled(),
            hw_decoded: self.last_hw_decoded,
            fullscreen: window.fullscreen().is_some(),
            maximized: window.is_maximized(),
            file_hovered: self.file_hovered,
        };
        let mut actions = Vec::new();
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            actions = self.ui.draw(ctx, &snap);
        });
        drop(subs);

        egui_winit.handle_platform_output(&window, full_output.platform_output);
        let paint_jobs = self.egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [size.width, size.height],
            pixels_per_point: full_output.pixels_per_point,
        };

        // Sembunyikan kursor otomatis saat layar penuh atau saat memutar dengan HUD tersembunyi.
        let hide_cursor = !self.ui.hud_visible(&self.cfg, info.has_video) && !self.clock.paused();
        if hide_cursor != self.cursor_hidden {
            window.set_cursor_visible(!hide_cursor);
            self.cursor_hidden = hide_cursor;
        }

        let frame = match renderer.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                renderer.reconfigure();
                return;
            }
            Err(e) => {
                log::warn!("surface error: {e}");
                return;
            }
        };
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = renderer.device.create_command_encoder(&Default::default());

        let bg = parse_hex_color(&self.cfg.theme.background).unwrap_or([0, 0, 0, 255]);
        let clear = [bg[0] as f32 / 255.0, bg[1] as f32 / 255.0, bg[2] as f32 / 255.0, 1.0];
        let vp = renderer.fit_rect(size.width as f32, size.height as f32);
        renderer.encode(&mut encoder, &view, vp, clear);

        for (id, delta) in &full_output.textures_delta.set {
            egui_wgpu.update_texture(&renderer.device, &renderer.queue, *id, delta);
        }
        if !paint_jobs.is_empty() {
            egui_wgpu.update_buffers(&renderer.device, &renderer.queue, &mut encoder, &paint_jobs, &screen_desc);
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui-hud"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            egui_wgpu.render(&mut pass.forget_lifetime(), &paint_jobs, &screen_desc);
        }
        for id in &full_output.textures_delta.free {
            egui_wgpu.free_texture(id);
        }

        renderer.queue.submit(std::iter::once(encoder.finish()));
        frame.present();

        for a in actions {
            self.handle_action(a, event_loop);
        }
    }
}

impl ApplicationHandler for PlayerApp {
    /// Membuat jendela utama, menginisialisasi renderer GPU serta egui, lalu membuka media awal.
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title("Velo")
            .with_decorations(false)
            .with_resizable(true)
            .with_visible(false)
            .with_min_inner_size(LogicalSize::new(420.0, 300.0))
            .with_inner_size(LogicalSize::new(1280.0, 720.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                win11::show_error_box("Velo", &format!("Failed to create window:\n{e}"));
                event_loop.exit();
                return;
            }
        };

        win11::apply_dwm(
            &window,
            &self.cfg.theme.backdrop,
            self.cfg.theme.dark_mode,
            self.cfg.theme.rounded_corners,
        );
        if self.cfg.general.always_on_top {
            window.set_window_level(winit::window::WindowLevel::AlwaysOnTop);
        }

        let want_hdr = match self.cfg.video.hdr.to_ascii_lowercase().as_str() {
            "on" => true,
            "off" => false,
            _ => win11::monitor_supports_hdr(),
        };
        let sz = window.inner_size();
        let mut renderer = match pollster::block_on(Renderer::new(window.clone(), sz.width, sz.height, want_hdr)) {
            Ok(r) => r,
            Err(e) => {
                win11::show_error_box(
                    "Velo: GPU Error",
                    &format!("DirectX 12 GPU initialization failed:\n{e:#}\n\nMake sure your GPU drivers support DirectX 12."),
                );
                event_loop.exit();
                return;
            }
        };
        renderer.settings.scaler = Scaler::parse(&self.cfg.video.scaler);
        renderer.settings.sharpness = self.cfg.video.sharpness;
        renderer.settings.brightness = self.cfg.video.brightness;
        renderer.settings.contrast = self.cfg.video.contrast;
        renderer.settings.saturation = self.cfg.video.saturation;
        renderer.settings.gamma = self.cfg.video.gamma;
        renderer.settings.tonemap = ToneMap::parse(&self.cfg.video.tonemap);
        renderer.settings.peak_nits = self.cfg.video.hdr_peak_nits;
        renderer.settings.sdr_white_nits = self.cfg.video.sdr_white_nits;
        if !self.cfg.video.lut.is_empty() {
            let _ = renderer.set_lut(Some(std::path::Path::new(&self.cfg.video.lut)));
        }

        let egui_wgpu = egui_wgpu::Renderer::new(&renderer.device, renderer.format(), None, 1, false);
        let egui_winit = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        self.load_custom_font();
        self.window = Some(window.clone());
        self.renderer = Some(renderer);
        self.egui_wgpu = Some(egui_wgpu);
        self.egui_winit = Some(egui_winit);

        if !self.playlist.is_empty() {
            self.open_current();
        }
        // Render frame awal saat jendela masih tersembunyi agar jendela muncul tanpa kilatan putih.
        self.render_frame(event_loop);
        window.set_visible(true);
        log::info!(
            "cold start: window visible in {:.1} ms",
            self.boot_time.elapsed().as_secs_f64() * 1000.0
        );
    }

    /// Menangani event jendela winit seperti resize, input keyboard/mouse, dan drag-and-drop file.
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.needs_redraw = true;
        // Tangani resize tepi jendela sebelum egui agar seretan tepi luar menang atas seretan bilah judul.
        if let WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } = &event {
            if let Some(w) = &self.window {
                if !w.is_maximized() && w.fullscreen().is_none() {
                    if let Some(dir) = resize_direction(self.cursor_pos, w.inner_size(), w.scale_factor()) {
                        let _ = w.drag_resize_window(dir);
                        return;
                    }
                }
            }
        }
        let egui_consumed = self
            .egui_winit
            .as_mut()
            .zip(self.window.as_ref())
            .map(|(ew, w)| ew.on_window_event(w, &event).consumed)
            .unwrap_or(false);

        match event {
            WindowEvent::CloseRequested => self.handle_action(UiAction::Quit, event_loop),
            WindowEvent::Resized(sz) => {
                if let Some(r) = &mut self.renderer {
                    r.resize(sz.width, sz.height);
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = position;
                self.ui.poke();
                if let Some(w) = &self.window {
                    if !w.is_maximized() && w.fullscreen().is_none() {
                        if let Some(dir) = resize_direction(position, w.inner_size(), w.scale_factor()) {
                            w.set_cursor(resize_cursor(dir));
                            self.in_resize_border = true;
                            return;
                        }
                    }
                    if self.in_resize_border {
                        w.set_cursor(CursorIcon::Default);
                        self.in_resize_border = false;
                    }
                }
            }
            WindowEvent::HoveredFile(_) => {
                self.file_hovered = true;
                self.ui.poke();
            }
            WindowEvent::HoveredFileCancelled => {
                self.file_hovered = false;
            }
            WindowEvent::MouseWheel { delta, .. } if !egui_consumed => {
                let y = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
                if y.abs() > 0.01 {
                    if self.modifiers.alt_key() {
                        self.handle_action(UiAction::ZoomDelta(y * 0.15), event_loop);
                    } else {
                        self.handle_action(UiAction::VolumeDelta(y * 0.05), event_loop);
                    }
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } =>
            {
                if !egui_consumed {
                    self.ui.show_tools = false;
                    self.ui.poke();
                    if let Some(prev) = self.last_click {
                        if prev.elapsed() < std::time::Duration::from_millis(320) {
                            self.handle_action(UiAction::ToggleFullscreen, event_loop);
                            self.last_click = None;
                            return;
                        }
                    }
                    self.last_click = Some(Instant::now());
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.file_hovered = false;
                let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
                match ext.as_deref() {
                    Some("srt" | "vtt" | "ass" | "ssa") => {
                        if let Some(t) = load_file(&path) {
                            let name = t.name.clone();
                            self.subs.write().unwrap().add_track(t, true);
                            self.ui.toast(format!("Loaded {name}"));
                        }
                    }
                    Some("cube") => {
                        if let Some(r) = &mut self.renderer {
                            let _ = r.set_lut(Some(&path));
                            self.ui.toast("LUT applied");
                        }
                    }
                    _ => {
                        let idx = self.playlist.add([path]);
                        self.playlist.select(idx);
                        self.open_current();
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed && !egui_consumed =>
            {
                if let Some(kname) = winit_key_name(&event.logical_key) {
                    let ctrl = self.modifiers.control_key();
                    let shift = self.modifiers.shift_key();
                    let alt = self.modifiers.alt_key();
                    if let Some(act_name) = self.keymap.lookup(ctrl, shift, alt, &kname).map(str::to_string) {
                        if let Some(act) = action_from_name(&act_name, &self.cfg) {
                            self.handle_action(act, event_loop);
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.pump_video();
                self.render_frame(event_loop);
            }
            _ => {}
        }
    }

    /// Memompa video, memantau hot-reload konfigurasi, dan menjadwalkan redraw frame berikutnya.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(new_cfg) = self.watcher.poll() {
            self.apply_config(new_cfg);
            self.needs_redraw = true;
        }
        let playing = !self.clock.paused() && self.session.is_some();
        if playing || self.pending_step || self.needs_redraw {
            self.needs_redraw = false;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
        if playing || self.pending_step {
            let wait_ms = if self.pending_step {
                8
            } else {
                self.pending_frames
                    .front()
                    .map(|f| ((f.pts - self.clock.get()) * 1000.0).clamp(2.0, 16.0) as u64)
                    .unwrap_or(12)
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + std::time::Duration::from_millis(wait_ms),
            ));
        } else if self.ui.hud_visible(&self.cfg, self.cached_info.has_video) {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + std::time::Duration::from_millis(100),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Memetakan arah resize jendela ke ikon kursor yang sesuai.
fn resize_cursor(dir: ResizeDirection) -> CursorIcon {
    match dir {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
    }
}

/// Menentukan arah resize berdasarkan posisi kursor di tepi jendela borderless.
fn resize_direction(
    pos: winit::dpi::PhysicalPosition<f64>,
    size: winit::dpi::PhysicalSize<u32>,
    scale_factor: f64,
) -> Option<ResizeDirection> {
    use winit::window::ResizeDirection as D;
    let m = (8.0 * scale_factor).max(6.0);
    let (x, y) = (pos.x, pos.y);
    let (w, h) = (size.width as f64, size.height as f64);
    let left = x < m;
    let right = x > w - m;
    let top = y < m;
    let bottom = y > h - m;
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => D::NorthWest,
        (_, true, true, _) => D::NorthEast,
        (true, _, _, true) => D::SouthWest,
        (_, true, _, true) => D::SouthEast,
        (true, ..) => D::West,
        (_, true, ..) => D::East,
        (_, _, true, _) => D::North,
        (_, _, _, true) => D::South,
        _ => return None,
    })
}

/// Mengonversi tombol keyboard winit menjadi nama string yang cocok dengan konfigurasi keymap.
fn winit_key_name(key: &Key) -> Option<String> {
    match key {
        Key::Character(c) => {
            let s = c.as_str();
            Some(match s {
                " " => "space",
                "," => "comma",
                "." => "period",
                "-" => "minus",
                "=" => "equal",
                "[" => "bracketleft",
                "]" => "bracketright",
                "\\" => "backslash",
                "/" => "slash",
                ";" => "semicolon",
                "'" => "quote",
                "`" => "backquote",
                other => return Some(other.to_ascii_lowercase()),
            }.to_string())
        }
        Key::Named(n) => Some(match n {
            NamedKey::Space => "space",
            NamedKey::Enter => "enter",
            NamedKey::Escape => "escape",
            NamedKey::Backspace => "backspace",
            NamedKey::Tab => "tab",
            NamedKey::Delete => "delete",
            NamedKey::ArrowLeft => "left",
            NamedKey::ArrowRight => "right",
            NamedKey::ArrowUp => "up",
            NamedKey::ArrowDown => "down",
            NamedKey::PageUp => "pageup",
            NamedKey::PageDown => "pagedown",
            NamedKey::Home => "home",
            NamedKey::End => "end",
            NamedKey::MediaPlayPause => "mediaplaypause",
            NamedKey::MediaStop => "mediastop",
            NamedKey::MediaTrackNext => "medianext",
            NamedKey::MediaTrackPrevious => "mediaprev",
            NamedKey::AudioVolumeUp => "volumeup",
            NamedKey::AudioVolumeDown => "volumedown",
            NamedKey::AudioVolumeMute => "mute",
            NamedKey::F1 => "f1",
            NamedKey::F2 => "f2",
            NamedKey::F3 => "f3",
            NamedKey::F4 => "f4",
            NamedKey::F5 => "f5",
            NamedKey::F6 => "f6",
            NamedKey::F7 => "f7",
            NamedKey::F8 => "f8",
            NamedKey::F9 => "f9",
            NamedKey::F10 => "f10",
            NamedKey::F11 => "f11",
            NamedKey::F12 => "f12",
            _ => return None,
        }.to_string()),
        _ => None,
    }
}
