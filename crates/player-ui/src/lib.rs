//! HUD mengambang, bilah judul borderless yang sembunyi otomatis, panel pengaturan bertab,
//! laci daftar putar & bab, overlay subtitel, pencocok pintasan keyboard, dan
//! pemantau hot-reload `config.toml`.

use crossbeam_channel::Receiver;
use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use player_core::config::{parse_hex_color, Subtitle as SubCfg, Theme};
use player_core::{
    fmt_time, is_in_intro_chapter, AbRepeat, Config, MediaInfo, Playlist, RecentFiles, Transform,
};
use player_sub::SubtitleState;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const LUCIDE_FONT: &[u8] = include_bytes!("../../../assets/lucide.ttf");

/// Codepoint ikon Lucide (dari font `lucide-static`).
pub mod ic {
    pub const PLAY: &str = "\u{E13C}";
    pub const PAUSE: &str = "\u{E12E}";
    pub const STEP_BACK: &str = "\u{E3E9}";
    pub const STEP_FORWARD: &str = "\u{E3EA}";
    pub const VOLUME_ON: &str = "\u{E1AB}";
    pub const VOLUME_OFF: &str = "\u{E1AC}";
    pub const CAPTIONS: &str = "\u{E3A4}";
    pub const WRENCH: &str = "\u{E1B1}";
    pub const SLIDERS: &str = "\u{E29A}";
    pub const PLAYLIST: &str = "\u{E2E2}";
    pub const MAXIMIZE: &str = "\u{E112}";
    pub const MINIMIZE: &str = "\u{E11A}";
    pub const CLOSE: &str = "\u{E1B2}";
    pub const WIN_MIN: &str = "\u{E11C}";
    pub const WIN_MAX: &str = "\u{E167}";
    pub const ROTATE_CW: &str = "\u{E149}";
    pub const FLIP_H: &str = "\u{E35E}";
    pub const REPEAT: &str = "\u{E146}";
    pub const FAST_FWD: &str = "\u{E0BD}";
    pub const FILM: &str = "\u{E0D0}";
    pub const UPLOAD: &str = "\u{E19E}";
    pub const SUN: &str = "\u{E178}";
    pub const PALETTE: &str = "\u{E1DD}";
    pub const GAUGE: &str = "\u{E1BF}";
    pub const FOLDER_OPEN: &str = "\u{E247}";
    pub const CLOCK: &str = "\u{E087}";
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    PlayPause,
    Stop,
    SeekRelative(f64),
    SeekAbsolute(f64),
    VolumeDelta(f32),
    SetVolume(f32),
    ToggleMute,
    SpeedDelta(f64),
    SetSpeed(f64),
    FrameStep,
    FrameBack,
    AbRepeat,
    ToggleAutoReplay,
    SkipIntro,
    SkipOutro,
    NextChapter,
    PrevChapter,
    NextFile,
    PrevFile,
    SelectPlaylist(usize),
    SubDelayDelta(i64),
    SubCycle,
    SelectSub(Option<usize>),
    RotateCw,
    RotateCcw,
    FlipH,
    FlipV,
    ToggleFullscreen,
    ExitFullscreen,
    OpenFile,
    OpenPath(PathBuf),
    OpenSubFile,
    OpenLutFile,
    ClearLut,
    ToggleSettings,
    TogglePlaylist,
    ToggleInfo,
    SetScaler(String),
    SetSharpness(f32),
    SetBrightness(f32),
    SetContrast(f32),
    SetSaturation(f32),
    SetGamma(f32),
    SetTonemap(String),
    SetHdrMode(String),
    ResetColor,
    DragWindow,
    MinimizeWindow,
    ToggleMaximizeWindow,
    Quit,
}

pub struct KeyMap {
    map: HashMap<(bool, bool, bool, String), String>,
}

impl KeyMap {
    /// Membangun peta pintasan keyboard dari konfigurasi pengguna.
    pub fn from_config(cfg: &Config) -> Self {
        let mut map = HashMap::new();
        for (action, chords) in &cfg.keys {
            for chord in chords {
                if let Some((ctrl, shift, alt, key)) = parse_chord(chord) {
                    map.insert((ctrl, shift, alt, key), action.clone());
                }
            }
        }
        Self { map }
    }

    /// Mencari nama aksi yang terikat pada kombinasi tombol pengubah dan tombol tertentu.
    pub fn lookup(&self, ctrl: bool, shift: bool, alt: bool, key: &str) -> Option<&str> {
        self.map
            .get(&(ctrl, shift, alt, key.to_ascii_lowercase()))
            .map(String::as_str)
    }
}

/// Mem-parsing string kombinasi tombol seperti `"Ctrl+Shift+P"` menjadi tuple modifier dan nama tombol.
fn parse_chord(s: &str) -> Option<(bool, bool, bool, String)> {
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut key = None;
    for part in s.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" => alt = true,
            k if !k.is_empty() => key = Some(k.to_string()),
            _ => {}
        }
    }
    key.map(|k| (ctrl, shift, alt, k))
}

/// Mengonversi nama aksi dari konfigurasi menjadi `UiAction` yang sesuai.
pub fn action_from_name(name: &str, cfg: &Config) -> Option<UiAction> {
    Some(match name {
        "play_pause" => UiAction::PlayPause,
        "stop" => UiAction::Stop,
        "seek_forward" => UiAction::SeekRelative(cfg.general.seek_small),
        "seek_backward" => UiAction::SeekRelative(-cfg.general.seek_small),
        "seek_forward_large" => UiAction::SeekRelative(cfg.general.seek_large),
        "seek_backward_large" => UiAction::SeekRelative(-cfg.general.seek_large),
        "volume_up" => UiAction::VolumeDelta(0.05),
        "volume_down" => UiAction::VolumeDelta(-0.05),
        "mute" => UiAction::ToggleMute,
        "speed_up" => UiAction::SpeedDelta(0.25),
        "speed_down" => UiAction::SpeedDelta(-0.25),
        "speed_reset" => UiAction::SetSpeed(1.0),
        "frame_step" => UiAction::FrameStep,
        "frame_back" => UiAction::FrameBack,
        "ab_repeat" => UiAction::AbRepeat,
        "toggle_auto_replay" => UiAction::ToggleAutoReplay,
        "skip_intro" => UiAction::SkipIntro,
        "skip_outro" => UiAction::SkipOutro,
        "next_chapter" => UiAction::NextChapter,
        "prev_chapter" => UiAction::PrevChapter,
        "next_file" => UiAction::NextFile,
        "prev_file" => UiAction::PrevFile,
        "sub_delay_plus" => UiAction::SubDelayDelta(cfg.subtitle.offset_step_ms),
        "sub_delay_minus" => UiAction::SubDelayDelta(-cfg.subtitle.offset_step_ms),
        "sub_cycle" => UiAction::SubCycle,
        "rotate_cw" => UiAction::RotateCw,
        "rotate_ccw" => UiAction::RotateCcw,
        "flip_h" => UiAction::FlipH,
        "flip_v" => UiAction::FlipV,
        "fullscreen" => UiAction::ToggleFullscreen,
        "exit_fullscreen" => UiAction::ExitFullscreen,
        "open_file" => UiAction::OpenFile,
        "settings" => UiAction::ToggleSettings,
        "info" => UiAction::ToggleInfo,
        "quit" => UiAction::Quit,
        _ => return None,
    })
}

/// Memantau `config.toml` dan mengirim ulang nilai `Config` terbaru saat file berubah.
pub struct ConfigWatcher {
    _watcher: Option<RecommendedWatcher>,
    rx: Receiver<()>,
    path: PathBuf,
    last_reload: Instant,
}

impl ConfigWatcher {
    /// Membuat pemantau file untuk jalur konfigurasi yang ditentukan.
    pub fn new(path: PathBuf) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(4);
        let dir = path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        let target_name = path.file_name().map(|n| n.to_os_string());
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                let is_modify = matches!(ev.kind, EventKind::Modify(_) | EventKind::Create(_));
                let matches_file = target_name
                    .as_ref()
                    .map(|n| ev.paths.iter().any(|p| p.file_name() == Some(n)))
                    .unwrap_or(true);
                if is_modify && matches_file {
                    let _ = tx.try_send(());
                }
            }
        })
        .ok();
        if let Some(w) = watcher.as_mut() {
            if let Err(e) = w.watch(&dir, RecursiveMode::NonRecursive) {
                log::warn!("config watch failed: {e}");
            }
        }
        Self { _watcher: watcher, rx, path, last_reload: Instant::now() }
    }

    /// Memeriksa apakah file konfigurasi berubah dan memuat ulang nilainya dengan debounce 120 ms.
    pub fn poll(&mut self) -> Option<Config> {
        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        if !changed || self.last_reload.elapsed() < Duration::from_millis(120) {
            return None;
        }
        self.last_reload = Instant::now();
        Some(Config::load_or_create(&self.path))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    Playback,
    Video,
    Color,
    Subtitles,
}

pub struct UiSnapshot<'a> {
    pub cfg: &'a Config,
    pub info: &'a MediaInfo,
    pub playlist: &'a Playlist,
    pub recent: &'a RecentFiles,
    pub subs: &'a SubtitleState,
    pub title: &'a str,
    pub pos: f64,
    pub paused: bool,
    pub volume: f32,
    pub muted: bool,
    pub speed: f64,
    pub ab: AbRepeat,
    pub auto_replay: bool,
    pub transform: Transform,
    pub scaler: &'a str,
    pub sharpness: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub tonemap: &'a str,
    pub hdr_mode: &'a str,
    pub hdr_output: bool,
    pub lut_enabled: bool,
    pub hw_decoded: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub file_hovered: bool,
}

struct CachedSubtitleGalley {
    text: String,
    wrap_w_px: u32,
    cfg: SubCfg,
    fill: Arc<egui::Galley>,
    shadow: Option<Arc<egui::Galley>>,
    outline: Option<Arc<egui::Galley>>,
}

pub struct UiState {
    pub show_settings: bool,
    pub show_playlist: bool,
    pub show_info: bool,
    pub show_tools: bool,
    pub settings_tab: SettingsTab,
    pub last_activity: Instant,
    osd_toast: Option<(String, Instant)>,
    seeking: bool,
    seek_val: f64,
    applied_theme: Option<Theme>,
    sub_cache: Option<CachedSubtitleGalley>,
}

impl Default for UiState {
    /// Membuat state UI bawaan untuk pemutar video.
    fn default() -> Self {
        Self {
            show_settings: false,
            show_playlist: false,
            show_info: false,
            show_tools: false,
            settings_tab: SettingsTab::Playback,
            last_activity: Instant::now(),
            osd_toast: None,
            seeking: false,
            seek_val: 0.0,
            applied_theme: None,
            sub_cache: None,
        }
    }
}

impl UiState {
    /// Memperbarui waktu aktivitas terakhir agar HUD dan kursor tetap terlihat.
    pub fn poke(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Menampilkan pesan toast sementara di pojok kiri atas selama beberapa detik.
    pub fn toast(&mut self, msg: impl Into<String>) {
        self.osd_toast = Some((msg.into(), Instant::now()));
    }

    /// Menentukan apakah HUD harus ditampilkan berdasarkan status video, hover, dan batas waktu diam.
    pub fn hud_visible(&self, cfg: &Config, has_video: bool) -> bool {
        !has_video
            || self.show_settings
            || self.show_playlist
            || self.show_tools
            || self.seeking
            || self.last_activity.elapsed() < Duration::from_millis(cfg.general.osd_timeout_ms)
    }

    /// Merender seluruh elemen UI egui dan mengumpulkan aksi yang dipicu pengguna pada frame ini.
    pub fn draw(&mut self, ctx: &egui::Context, snap: &UiSnapshot<'_>) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let accent = hex_to_color(&snap.cfg.theme.accent, Color32::from_rgb(0xFF, 0x6B, 0x00));
        let accent_fg = contrast_text(accent);
        let panel_rgb = parse_hex_color(&snap.cfg.theme.panel).unwrap_or([25, 22, 20, 255]);
        let alpha = (snap.cfg.theme.hud_opacity.clamp(0.85, 0.95) * 255.0) as u8;
        let panel_bg = Color32::from_rgba_unmultiplied(panel_rgb[0], panel_rgb[1], panel_rgb[2], alpha);
        let border = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 20));
        let fg = hex_to_color(&snap.cfg.theme.foreground, Color32::WHITE);
        let muted_fg = Color32::from_rgba_unmultiplied(220, 224, 232, 165);
        let radius = CornerRadius::same(snap.cfg.theme.corner_radius.round().clamp(8.0, 12.0) as u8);

        // Terapkan egui::Style hanya saat Theme berubah (tanpa kloning Style atau alokasi BTreeMap tiap frame).
        if self.applied_theme.as_ref() != Some(&snap.cfg.theme) {
            let mut style = (*ctx.style()).clone();
            style.visuals.dark_mode = true;
            style.visuals.window_fill = panel_bg;
            style.visuals.window_stroke = border;
            style.visuals.window_corner_radius = radius;
            style.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 16);
            style.visuals.widgets.inactive.bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 22);
            style.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 34);
            style.visuals.widgets.hovered.bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 42);
            style.visuals.widgets.active.bg_fill = accent;
            style.visuals.selection.bg_fill = accent;
            style.visuals.selection.stroke = Stroke::new(1.0_f32, accent_fg);
            style.visuals.override_text_color = Some(fg);
            style.spacing.button_padding = Vec2::new(8.0, 5.0);
            ctx.set_style(style);
            self.applied_theme = Some(snap.cfg.theme.clone());
        }

        let is_audio_only = !snap.info.has_video && snap.info.has_audio;

        // 1. Subtitel (hanya untuk pemutaran video).
        if !is_audio_only {
            self.draw_subtitles(ctx, snap);
        }

        // 2. Kondisi kosong / Zona drop file, atau stage audio khusus.
        if !snap.info.has_video && !snap.info.has_audio {
            self.draw_empty_state(ctx, snap, panel_bg, border, radius, accent, accent_fg, fg, muted_fg, &mut actions);
        } else if is_audio_only {
            self.draw_audio_stage(ctx, snap, panel_bg, border, radius, accent, fg, muted_fg);
        }

        // 3. Toast OSD sementara (kiri atas di bawah bilah judul).
        if let Some((msg, at)) = &self.osd_toast {
            if at.elapsed() < Duration::from_millis(1600) {
                egui::Area::new("osd-toast".into())
                    .anchor(Align2::LEFT_TOP, Vec2::new(18.0, 48.0))
                    .interactable(false)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(panel_bg)
                            .stroke(border)
                            .corner_radius(radius)
                            .inner_margin(egui::Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.label(RichText::new(msg).size(14.0).color(fg));
                            });
                    });
            } else {
                self.osd_toast = None;
            }
        }

        // 4. Overlay statistik / info media (kanan atas, dibuka dengan `I`).
        if self.show_info {
            egui::Area::new("media-info".into())
                .anchor(Align2::RIGHT_TOP, Vec2::new(-16.0, 48.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(panel_bg)
                        .stroke(border)
                        .corner_radius(radius)
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.label(RichText::new("Playback Info").strong());
                            ui.separator();
                            let i = snap.info;
                            ui.label(format!("Container: {}", i.container));
                            if !is_audio_only {
                                ui.label(format!(
                                    "Video: {} {}x{} @ {:.2} fps ({})",
                                    i.video_codec,
                                    i.width,
                                    i.height,
                                    i.fps,
                                    if snap.hw_decoded { "D3D11VA" } else { "SW" }
                                ));
                            }
                            ui.label(format!("Audio: {}", i.audio_codec));
                            if is_audio_only {
                                ui.label(format!("Duration: {}", fmt_time(i.duration.max(0.0))));
                            } else {
                                ui.label(format!(
                                    "Output: {} | Scaler: {}",
                                    if snap.hdr_output { "HDR10 (scRGB)" } else { "SDR" },
                                    snap.scaler
                                ));
                                ui.label(format!("Sub: {} ({:+} ms)", snap.subs.selected_name(), snap.subs.offset_ms));
                            }
                        });
                });
        }

        let hud_up = self.hud_visible(snap.cfg, snap.info.has_video);
        if !hud_up {
            return actions;
        }

        // 5. Bilah judul borderless yang sembunyi otomatis.
        self.draw_titlebar(ctx, snap, is_audio_only, panel_bg, border, fg, muted_fg, &mut actions);

        // 6. Pil Lewati Intro mengambang (hanya saat pemutaran berada di dalam bab intro).
        if snap.info.has_video && is_in_intro_chapter(&snap.info.chapters, snap.pos) {
            egui::Area::new("skip-intro-pill".into())
                .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-24.0, -104.0))
                .show(ctx, |ui| {
                    let btn = egui::Button::new(
                        RichText::new(format!("{}  Skip Intro", ic::FAST_FWD))
                            .color(accent_fg)
                            .strong()
                            .size(13.5),
                    )
                    .fill(accent)
                    .corner_radius(CornerRadius::same(16));
                    if ui.add(btn).on_hover_text("Skip intro (S)").clicked() {
                        actions.push(UiAction::SkipIntro);
                    }
                });
        }

        // 7. Bilah kontrol bawah mengambang.
        let screen = ctx.screen_rect();
        let hud_w = (screen.width() - 32.0).clamp(360.0, 920.0);
        egui::Area::new("floating-hud".into())
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -16.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(panel_bg)
                    .stroke(border)
                    .corner_radius(radius)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width(hud_w);
                        let dur = snap.info.duration.max(0.0);
                        let mut slider_pos = if self.seeking { self.seek_val } else { snap.pos };

                        // Seekbar dengan isian jalur aktif.
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(fmt_time(slider_pos)).size(12.5).color(muted_fg));
                            let track_w = (ui.available_width() - 52.0).max(80.0);
                            let resp = draw_seekbar(ui, &mut slider_pos, 0.0..=dur.max(0.1), track_w, accent);
                            if resp.dragged() {
                                self.seeking = true;
                                self.seek_val = slider_pos;
                                self.poke();
                            }
                            if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                                self.seeking = false;
                                actions.push(UiAction::SeekAbsolute(slider_pos));
                            }
                            ui.label(RichText::new(fmt_time(dur)).size(12.5).color(muted_fg));
                        });

                        ui.add_space(4.0);

                        // Baris tombol transport & ikon.
                        ui.horizontal(|ui| {
                            let b = &snap.cfg.buttons;
                            let play_icon = if snap.paused { ic::PLAY } else { ic::PAUSE };
                            let play_btn = egui::Button::new(
                                RichText::new(play_icon).size(15.0).color(accent_fg),
                            )
                            .fill(accent)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add(play_btn).on_hover_text("Play / Pause (Space)").clicked() {
                                actions.push(UiAction::PlayPause);
                            }

                            if is_audio_only {
                                let step = snap.cfg.general.seek_small;
                                if icon_btn(ui, ic::STEP_BACK, false, accent, accent_fg, fg)
                                    .on_hover_text(format!("Seek back {:.0}s (Left)", step))
                                    .clicked()
                                {
                                    actions.push(UiAction::SeekRelative(-step));
                                }
                                if icon_btn(ui, ic::STEP_FORWARD, false, accent, accent_fg, fg)
                                    .on_hover_text(format!("Seek forward {:.0}s (Right)", step))
                                    .clicked()
                                {
                                    actions.push(UiAction::SeekRelative(step));
                                }
                            } else {
                                if icon_btn(ui, ic::STEP_BACK, false, accent, accent_fg, fg)
                                    .on_hover_text("Step back (,)")
                                    .clicked()
                                {
                                    actions.push(UiAction::FrameBack);
                                }
                                if icon_btn(ui, ic::STEP_FORWARD, false, accent, accent_fg, fg)
                                    .on_hover_text("Step forward (.)")
                                    .clicked()
                                {
                                    actions.push(UiAction::FrameStep);
                                }
                            }

                            if b.volume {
                                ui.add_space(6.0);
                                let vol_icon = if snap.muted || snap.volume < 0.01 {
                                    ic::VOLUME_OFF
                                } else {
                                    ic::VOLUME_ON
                                };
                                if icon_btn(ui, vol_icon, false, accent, accent_fg, fg)
                                    .on_hover_text("Mute / Unmute (M)")
                                    .clicked()
                                {
                                    actions.push(UiAction::ToggleMute);
                                }
                                let mut v = snap.volume as f64 * 100.0;
                                let resp = draw_seekbar(ui, &mut v, 0.0..=200.0, 68.0, accent)
                                    .on_hover_text(format!("Volume {:.0}% (Scroll / Shift+Up/Down)", v));
                                if resp.double_clicked() {
                                    actions.push(UiAction::SetVolume(1.0));
                                } else if resp.changed() {
                                    actions.push(UiAction::SetVolume((v / 100.0) as f32));
                                }
                            }

                            if b.speed {
                                ui.add_space(4.0);
                                let sp_active = (snap.speed - 1.0).abs() > 1e-2;
                                let sp_btn = egui::Button::new(
                                    RichText::new(format!("{:.2}x", snap.speed))
                                        .size(12.5)
                                        .color(if sp_active { accent_fg } else { fg }),
                                )
                                .fill(if sp_active { accent } else { Color32::from_rgba_unmultiplied(255, 255, 255, 16) })
                                .corner_radius(CornerRadius::same(7));
                                if ui
                                    .add(sp_btn)
                                    .on_hover_text("Playback speed — click to reset 1.00x ([ / ])")
                                    .clicked()
                                {
                                    actions.push(UiAction::SetSpeed(1.0));
                                }
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if !is_audio_only && b.fullscreen {
                                    let f_icon = if snap.fullscreen { ic::MINIMIZE } else { ic::MAXIMIZE };
                                    if icon_btn(ui, f_icon, snap.fullscreen, accent, accent_fg, fg)
                                        .on_hover_text("Fullscreen (F / Enter)")
                                        .clicked()
                                    {
                                        actions.push(UiAction::ToggleFullscreen);
                                    }
                                }
                                if b.settings
                                    && icon_btn(ui, ic::SLIDERS, self.show_settings, accent, accent_fg, fg)
                                        .on_hover_text("Settings (Tab)")
                                        .clicked()
                                {
                                    actions.push(UiAction::ToggleSettings);
                                }
                                if b.playlist
                                    && icon_btn(ui, ic::PLAYLIST, self.show_playlist, accent, accent_fg, fg)
                                        .on_hover_text("Playlist & Chapters")
                                        .clicked()
                                {
                                    actions.push(UiAction::TogglePlaylist);
                                }
                                let show_tools_btn = if is_audio_only {
                                    b.ab_repeat
                                } else {
                                    b.ab_repeat || b.rotate || b.flip
                                };
                                if show_tools_btn {
                                    let tools_active = self.show_tools
                                        || !matches!(snap.ab, AbRepeat::Off)
                                        || snap.auto_replay
                                        || (!is_audio_only
                                            && (snap.transform.rotation != 0
                                                || snap.transform.flip_h
                                                || snap.transform.flip_v));
                                    let tools_tip = if is_audio_only {
                                        "Tools: Auto Replay, A-B Repeat"
                                    } else {
                                        "Tools: Auto Replay, A-B Repeat, Rotate, Flip"
                                    };
                                    if icon_btn(ui, ic::WRENCH, tools_active, accent, accent_fg, fg)
                                        .on_hover_text(tools_tip)
                                        .clicked()
                                    {
                                        self.show_tools = !self.show_tools;
                                    }
                                }
                                if !is_audio_only && b.subtitles {
                                    let sub_on = snap.subs.selected.is_some();
                                    if icon_btn(ui, ic::CAPTIONS, sub_on, accent, accent_fg, fg)
                                        .on_hover_text(format!("Subtitles: {} (V)", snap.subs.selected_name()))
                                        .clicked()
                                    {
                                        actions.push(UiAction::SubCycle);
                                    }
                                }
                            });
                        });
                    });
            });

        // 8. Popover alat (Ulang A-B, Putar, Balik).
        if self.show_tools {
            egui::Area::new("tools-popover".into())
                .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-140.0, -104.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(panel_bg)
                        .stroke(border)
                        .corner_radius(radius)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(190.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Tools").strong().size(13.0));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.add(egui::Button::new(RichText::new(ic::CLOSE).size(12.0)).frame(false)).clicked() {
                                        self.show_tools = false;
                                    }
                                });
                            });
                            ui.separator();
                            if tool_row_btn(
                                ui,
                                ic::REPEAT,
                                if snap.auto_replay { "Auto Replay: On" } else { "Auto Replay: Off" },
                                "Ctrl+L",
                                snap.auto_replay,
                                accent,
                                accent_fg,
                                fg,
                            )
                            .clicked()
                            {
                                actions.push(UiAction::ToggleAutoReplay);
                            }
                            let ab_on = !matches!(snap.ab, AbRepeat::Off);
                            if tool_row_btn(ui, ic::REPEAT, &snap.ab.label(), "R", ab_on, accent, accent_fg, fg).clicked() {
                                actions.push(UiAction::AbRepeat);
                            }
                            if !is_audio_only {
                                if tool_row_btn(
                                    ui,
                                    ic::ROTATE_CW,
                                    &format!("Rotate ({}°)", snap.transform.rotation),
                                    "Ctrl+R",
                                    snap.transform.rotation != 0,
                                    accent,
                                    accent_fg,
                                    fg,
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::RotateCw);
                                }
                                if tool_row_btn(
                                    ui,
                                    ic::FLIP_H,
                                    "Flip Horizontal",
                                    "H",
                                    snap.transform.flip_h,
                                    accent,
                                    accent_fg,
                                    fg,
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::FlipH);
                                }
                                if tool_row_btn(
                                    ui,
                                    ic::FLIP_H,
                                    "Flip Vertical",
                                    "Ctrl+H",
                                    snap.transform.flip_v,
                                    accent,
                                    accent_fg,
                                    fg,
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::FlipV);
                                }
                            }
                        });
                });
        }

        // 9. Panel Pengaturan bertab (untuk audio hanya menampilkan kontrol Playback).
        if self.show_settings {
            self.draw_settings(ctx, snap, is_audio_only, panel_bg, border, radius, accent, accent_fg, fg, muted_fg, &mut actions);
        }

        // 10. Laci Daftar Putar & Bab.
        if self.show_playlist {
            egui::Area::new("playlist-drawer".into())
                .anchor(Align2::LEFT_BOTTOM, Vec2::new(16.0, -104.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(panel_bg)
                        .stroke(border)
                        .corner_radius(radius)
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(300.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{}  Playlist & Chapters", ic::PLAYLIST)).strong());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.add(egui::Button::new(RichText::new(ic::CLOSE).size(13.0)).frame(false)).clicked() {
                                        self.show_playlist = false;
                                    }
                                    if ui
                                        .add(egui::Button::new(RichText::new(ic::FOLDER_OPEN).size(13.0)).frame(false))
                                        .on_hover_text("Open / Add File (Ctrl+O)")
                                        .clicked()
                                    {
                                        actions.push(UiAction::OpenFile);
                                    }
                                });
                            });
                            ui.separator();
                            egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                                for (idx, p) in snap.playlist.items().iter().enumerate() {
                                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                    let active = idx == snap.playlist.index();
                                    let btn = egui::Button::new(RichText::new(name).color(if active { accent_fg } else { fg }))
                                        .fill(if active { accent } else { Color32::TRANSPARENT })
                                        .corner_radius(CornerRadius::same(6));
                                    if ui.add_sized([ui.available_width(), 24.0], btn).clicked() {
                                        actions.push(UiAction::SelectPlaylist(idx));
                                    }
                                }
                            });
                            if !snap.info.chapters.is_empty() {
                                ui.separator();
                                ui.label(RichText::new("Chapters").size(12.0).color(muted_fg));
                                egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                                    for ch in &snap.info.chapters {
                                        let label = format!("{}  {}", fmt_time(ch.start), ch.title);
                                        let active = snap.pos >= ch.start && snap.pos < ch.end;
                                        let btn = egui::Button::new(RichText::new(label).color(if active { accent_fg } else { fg }))
                                            .fill(if active { accent } else { Color32::TRANSPARENT })
                                            .corner_radius(CornerRadius::same(6));
                                        if ui.add_sized([ui.available_width(), 24.0], btn).clicked() {
                                            actions.push(UiAction::SeekAbsolute(ch.start));
                                        }
                                    }
                                });
                            }
                        });
                });
        }

        actions
    }

    #[allow(clippy::too_many_arguments)]
    /// Menggambar bilah judul borderless kustom lengkap dengan tombol jendela dan area seret.
    fn draw_titlebar(
        &self,
        ctx: &egui::Context,
        snap: &UiSnapshot<'_>,
        is_audio_only: bool,
        panel_bg: Color32,
        border: Stroke,
        fg: Color32,
        muted_fg: Color32,
        actions: &mut Vec<UiAction>,
    ) {
        let w = ctx.screen_rect().width();
        egui::Area::new("custom-titlebar".into())
            .fixed_pos(Pos2::ZERO)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(panel_bg)
                    .stroke(border)
                    .inner_margin(egui::Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.set_width((w - 24.0).max(200.0));
                        ui.horizontal(|ui| {
                            let drag_w = (ui.available_width() - 140.0).max(60.0);
                            let (drag_rect, drag_resp) =
                                ui.allocate_exact_size(Vec2::new(drag_w, 22.0), Sense::click_and_drag());
                            let title_icon = if is_audio_only { ic::VOLUME_ON } else { ic::FILM };
                            ui.painter().text(
                                Pos2::new(drag_rect.left() + 4.0, drag_rect.center().y),
                                Align2::LEFT_CENTER,
                                format!("{title_icon}   {}", snap.title),
                                FontId::proportional(13.0),
                                muted_fg,
                            );
                            if drag_resp.double_clicked() {
                                actions.push(UiAction::ToggleMaximizeWindow);
                            } else if drag_resp.drag_started() {
                                actions.push(UiAction::DragWindow);
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let close = egui::Button::new(RichText::new(ic::CLOSE).size(13.0).color(fg))
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(CornerRadius::same(6));
                                if ui.add_sized([28.0, 22.0], close).on_hover_text("Close (Ctrl+Q)").clicked() {
                                    actions.push(UiAction::Quit);
                                }
                                let max_btn = egui::Button::new(RichText::new(ic::WIN_MAX).size(12.0).color(fg))
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(CornerRadius::same(6));
                                if ui
                                    .add_sized([28.0, 22.0], max_btn)
                                    .on_hover_text(if snap.maximized { "Restore" } else { "Maximize" })
                                    .clicked()
                                {
                                    actions.push(UiAction::ToggleMaximizeWindow);
                                }
                                let min_btn = egui::Button::new(RichText::new(ic::WIN_MIN).size(12.0).color(fg))
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(CornerRadius::same(6));
                                if ui.add_sized([28.0, 22.0], min_btn).on_hover_text("Minimize").clicked() {
                                    actions.push(UiAction::MinimizeWindow);
                                }
                                let open_btn = egui::Button::new(RichText::new(ic::FOLDER_OPEN).size(12.5).color(fg))
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(CornerRadius::same(6));
                                if ui.add_sized([28.0, 22.0], open_btn).on_hover_text("Open File (Ctrl+O)").clicked() {
                                    actions.push(UiAction::OpenFile);
                                }
                            });
                        });
                    });
            });
    }

    #[allow(clippy::too_many_arguments)]
    /// Menggambar tampilan kosong berisi zona drop file dan daftar file terbaru.
    fn draw_empty_state(
        &self,
        ctx: &egui::Context,
        snap: &UiSnapshot<'_>,
        panel_bg: Color32,
        border: Stroke,
        radius: CornerRadius,
        accent: Color32,
        accent_fg: Color32,
        fg: Color32,
        muted_fg: Color32,
        actions: &mut Vec<UiAction>,
    ) {
        egui::Area::new("empty-drop".into())
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                let frame = egui::Frame::new()
                    .fill(panel_bg)
                    .stroke(if snap.file_hovered { Stroke::new(2.0_f32, accent) } else { border })
                    .corner_radius(radius)
                    .inner_margin(egui::Margin::same(28))
                    .show(ui, |ui| {
                        ui.set_width(380.0);
                        ui.vertical_centered(|ui| {
                            let icon = if snap.file_hovered { ic::UPLOAD } else { ic::FILM };
                            let icon_col = if snap.file_hovered { accent } else { muted_fg };
                            ui.label(RichText::new(icon).size(42.0).color(icon_col));
                            ui.add_space(8.0);
                            ui.label(RichText::new("Velo").size(20.0).strong().color(fg));
                            ui.label(RichText::new("by VDayoh").size(11.0).color(muted_fg));
                            ui.add_space(4.0);
                            let sub = if snap.file_hovered {
                                "Release to play media or load subtitle / LUT"
                            } else {
                                "Drop a video file here or click Open File (Ctrl+O)"
                            };
                            ui.label(RichText::new(sub).size(13.0).color(muted_fg));
                            ui.add_space(14.0);
                            let open_btn = egui::Button::new(
                                RichText::new(format!("{}  Open File...", ic::FOLDER_OPEN))
                                    .color(accent_fg)
                                    .strong(),
                            )
                            .fill(accent)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add_sized([160.0, 32.0], open_btn).clicked() {
                                actions.push(UiAction::OpenFile);
                            }

                            if !snap.recent.items.is_empty() {
                                ui.add_space(16.0);
                                ui.separator();
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!("{}  Recent Files", ic::CLOCK))
                                        .size(12.0)
                                        .color(muted_fg),
                                );
                                ui.add_space(4.0);
                                for p in &snap.recent.items {
                                    let name = p
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| p.display().to_string());
                                    let row = egui::Button::new(RichText::new(name).size(12.5).color(fg))
                                        .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 10))
                                        .corner_radius(CornerRadius::same(6));
                                    if ui
                                        .add_sized([ui.available_width(), 26.0], row)
                                        .on_hover_text(p.display().to_string())
                                        .clicked()
                                    {
                                        actions.push(UiAction::OpenPath(p.clone()));
                                    }
                                }
                            }
                        });
                    });

                if snap.file_hovered {
                    let r = frame.response.rect.expand(4.0);
                    let glow = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 180);
                    draw_dashed_rect(ui.painter(), r, 10.0, 6.0, Stroke::new(2.0_f32, glow), 12.0);
                }
            });
    }

    #[allow(clippy::too_many_arguments)]
    /// Menggambar tampilan tengah khusus pemutaran audio (nama trek, format, codec, durasi).
    fn draw_audio_stage(
        &self,
        ctx: &egui::Context,
        snap: &UiSnapshot<'_>,
        panel_bg: Color32,
        border: Stroke,
        radius: CornerRadius,
        accent: Color32,
        fg: Color32,
        muted_fg: Color32,
    ) {
        egui::Area::new("audio-stage".into())
            .anchor(Align2::CENTER_CENTER, Vec2::new(0.0, -32.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(panel_bg)
                    .stroke(border)
                    .corner_radius(radius)
                    .inner_margin(egui::Margin::symmetric(28, 24))
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new(ic::VOLUME_ON).size(40.0).color(accent));
                            ui.add_space(10.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(snap.title).size(17.0).strong().color(fg),
                                )
                                .wrap(),
                            );
                            ui.add_space(6.0);
                            let i = snap.info;
                            let state = if snap.paused { "Paused" } else { "Playing" };
                            let meta = format!(
                                "{} • {} • {} • {}",
                                state,
                                i.container,
                                i.audio_codec,
                                fmt_time(i.duration.max(0.0))
                            );
                            ui.label(RichText::new(meta).size(12.5).color(muted_fg));
                        });
                    });
            });
    }

    #[allow(clippy::too_many_arguments)]
    /// Menggambar panel pengaturan bertab untuk pemutaran, video, warna, dan subtitel.
    /// Saat memutar audio, hanya menampilkan pengaturan Playback tanpa tab Video/Color/Subtitles.
    fn draw_settings(
        &mut self,
        ctx: &egui::Context,
        snap: &UiSnapshot<'_>,
        is_audio_only: bool,
        panel_bg: Color32,
        border: Stroke,
        radius: CornerRadius,
        accent: Color32,
        accent_fg: Color32,
        fg: Color32,
        muted_fg: Color32,
        actions: &mut Vec<UiAction>,
    ) {
        if is_audio_only {
            self.settings_tab = SettingsTab::Playback;
        }
        egui::Area::new("settings-panel".into())
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -104.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(panel_bg)
                    .stroke(border)
                    .corner_radius(radius)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(336.0);
                        ui.horizontal(|ui| {
                            let heading = if is_audio_only {
                                format!("{}  Audio Settings", ic::SLIDERS)
                            } else {
                                format!("{}  Settings", ic::SLIDERS)
                            };
                            ui.label(RichText::new(heading).strong().size(15.0));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let close = egui::Button::new(RichText::new(ic::CLOSE).size(13.0).color(muted_fg))
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(CornerRadius::same(6));
                                if ui.add_sized([24.0, 24.0], close).on_hover_text("Close (Tab)").clicked() {
                                    self.show_settings = false;
                                }
                            });
                        });
                        ui.add_space(6.0);

                        if !is_audio_only {
                            let tabs = [
                                (SettingsTab::Playback, ic::GAUGE, "Playback"),
                                (SettingsTab::Video, ic::SUN, "Video/HDR"),
                                (SettingsTab::Color, ic::PALETTE, "Color"),
                                (SettingsTab::Subtitles, ic::CAPTIONS, "Subtitles"),
                            ];
                            egui::Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(14, 14, 18, 220))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(egui::Margin::same(3))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let tab_w = (ui.available_width() - 12.0) / 4.0;
                                        for (tab, icon, label) in tabs {
                                            let sel = self.settings_tab == tab;
                                            let btn = egui::Button::new(
                                                RichText::new(format!("{icon} {label}"))
                                                    .size(11.5)
                                                    .color(if sel { accent_fg } else { muted_fg }),
                                            )
                                            .fill(if sel { accent } else { Color32::TRANSPARENT })
                                            .corner_radius(CornerRadius::same(6));
                                            if ui.add_sized([tab_w, 26.0], btn).clicked() {
                                                self.settings_tab = tab;
                                            }
                                        }
                                    });
                                });
                            ui.add_space(10.0);
                        }

                        match self.settings_tab {
                            SettingsTab::Playback => {
                                let mut sp = snap.speed as f32;
                                if aligned_slider(ui, "Speed", &mut sp, 0.25..=4.0, 1.0, |x| format!("{x:.2}x"), true, accent) {
                                    actions.push(UiAction::SetSpeed(sp as f64));
                                }
                                let mut vol = snap.volume * 100.0;
                                if aligned_slider(ui, "Volume", &mut vol, 0.0..=200.0, 100.0, |x| format!("{x:.0}%"), true, accent) {
                                    actions.push(UiAction::SetVolume(vol / 100.0));
                                }
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Speed 1.0x").clicked() {
                                        actions.push(UiAction::SetSpeed(1.0));
                                    }
                                    if ui.button("Reset A-B").clicked() && !matches!(snap.ab, AbRepeat::Off) {
                                        actions.push(UiAction::AbRepeat);
                                    }
                                    let label = if snap.auto_replay { "Auto Replay: On" } else { "Auto Replay: Off" };
                                    if ui.selectable_label(snap.auto_replay, label).clicked() {
                                        actions.push(UiAction::ToggleAutoReplay);
                                    }
                                });
                            }
                            SettingsTab::Video => {
                                ui.label(RichText::new("Scaler").size(12.0).color(muted_fg));
                                if let Some(s) = segmented_control(ui, &["bilinear", "lanczos", "cas"], snap.scaler, accent, accent_fg, muted_fg) {
                                    actions.push(UiAction::SetScaler(s.into()));
                                }
                                ui.add_space(6.0);
                                let cas_active = snap.scaler == "cas";
                                let mut sharp = snap.sharpness;
                                if aligned_slider(ui, "CAS Sharp", &mut sharp, 0.0..=1.0, 0.25, |x| format!("{x:.2}"), cas_active, accent) {
                                    actions.push(UiAction::SetSharpness(sharp));
                                }
                                ui.add_space(6.0);
                                ui.label(RichText::new("Tone-mapping").size(12.0).color(muted_fg));
                                if let Some(t) = segmented_control(ui, &["aces", "reinhard", "clip"], snap.tonemap, accent, accent_fg, muted_fg) {
                                    actions.push(UiAction::SetTonemap(t.into()));
                                }
                                ui.add_space(6.0);
                                ui.label(RichText::new("HDR Output").size(12.0).color(muted_fg));
                                if let Some(m) = segmented_control(ui, &["auto", "on", "off"], snap.hdr_mode, accent, accent_fg, muted_fg) {
                                    actions.push(UiAction::SetHdrMode(m.into()));
                                }
                            }
                            SettingsTab::Color => {
                                let mut br = snap.brightness;
                                let mut co = snap.contrast;
                                let mut sa = snap.saturation;
                                let mut ga = snap.gamma;
                                if aligned_slider(ui, "Brightness", &mut br, -0.5..=0.5, 0.0, |x| format!("{x:+.2}"), true, accent) {
                                    actions.push(UiAction::SetBrightness(br));
                                }
                                if aligned_slider(ui, "Contrast", &mut co, 0.2..=2.0, 1.0, |x| format!("{x:.2}"), true, accent) {
                                    actions.push(UiAction::SetContrast(co));
                                }
                                if aligned_slider(ui, "Saturation", &mut sa, 0.0..=2.0, 1.0, |x| format!("{x:.2}"), true, accent) {
                                    actions.push(UiAction::SetSaturation(sa));
                                }
                                if aligned_slider(ui, "Gamma", &mut ga, 0.3..=2.5, 1.0, |x| format!("{x:.2}"), true, accent) {
                                    actions.push(UiAction::SetGamma(ga));
                                }
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Load .cube LUT").clicked() {
                                        actions.push(UiAction::OpenLutFile);
                                    }
                                    if snap.lut_enabled && ui.button("Clear LUT").clicked() {
                                        actions.push(UiAction::ClearLut);
                                    }
                                    if ui.button("Reset").clicked() {
                                        actions.push(UiAction::ResetColor);
                                    }
                                });
                            }
                            SettingsTab::Subtitles => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Active:").color(muted_fg));
                                    ui.label(RichText::new(snap.subs.selected_name()).color(fg).strong());
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Load .srt / .vtt / .ass").clicked() {
                                        actions.push(UiAction::OpenSubFile);
                                    }
                                    if ui.button("Cycle Track").clicked() {
                                        actions.push(UiAction::SubCycle);
                                    }
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Sync:").color(muted_fg));
                                    if ui.button("-100 ms").clicked() {
                                        actions.push(UiAction::SubDelayDelta(-100));
                                    }
                                    if ui.button("+100 ms").clicked() {
                                        actions.push(UiAction::SubDelayDelta(100));
                                    }
                                    ui.label(format!("{:+} ms", snap.subs.offset_ms));
                                });
                            }
                        }
                    });
            });
    }

    /// Merender teks subtitel aktif di bagian bawah layar beserta garis tepi atau latar belakang.
    fn draw_subtitles(&mut self, ctx: &egui::Context, snap: &UiSnapshot<'_>) {
        let lines = snap.subs.current_text(snap.pos);
        if lines.is_empty() {
            return;
        }
        let text = lines.join("\n");
        let rect = ctx.screen_rect();
        let sc = &snap.cfg.subtitle;
        let anchor_y = rect.top() + rect.height() * sc.position.clamp(0.05, 0.96);
        let pos = Pos2::new(rect.center().x, anchor_y);

        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("subtitle-layer"),
        ));
        let wrap_w = (rect.width() * 0.88).max(200.0);
        let wrap_w_px = wrap_w.round() as u32;

        let hit = self.sub_cache.as_ref().map(|c| {
            c.text == text && c.wrap_w_px == wrap_w_px && &c.cfg == sc
        }).unwrap_or(false);

        if !hit {
            let font = FontId::proportional(sc.size.clamp(12.0, 96.0));
            let color = hex_to_color(&sc.color, Color32::WHITE);
            let outline_col = hex_to_color(&sc.outline_color, Color32::BLACK);
            let fill = painter.layout(text.clone(), font.clone(), color, wrap_w);
            let shadow = (sc.shadow > 0.1).then(|| {
                painter.layout(
                    text.clone(),
                    font.clone(),
                    Color32::from_rgba_unmultiplied(0, 0, 0, 170),
                    wrap_w,
                )
            });
            let outline = (sc.outline > 0.1).then(|| {
                painter.layout(text.clone(), font, outline_col, wrap_w)
            });
            self.sub_cache = Some(CachedSubtitleGalley {
                text,
                wrap_w_px,
                cfg: sc.clone(),
                fill,
                shadow,
                outline,
            });
        }

        let cache = self.sub_cache.as_ref().unwrap();
        let top_left = Pos2::new(pos.x - cache.fill.size().x * 0.5, pos.y - cache.fill.size().y);

        if let Some(g_sh) = &cache.shadow {
            painter.galley(top_left + Vec2::splat(sc.shadow), g_sh.clone(), Color32::TRANSPARENT);
        }
        if let Some(g_ol) = &cache.outline {
            let d = sc.outline.clamp(0.5, 5.0);
            for (ox, oy) in [(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d), (-d, -d), (d, -d), (-d, d), (d, d)] {
                painter.galley(top_left + Vec2::new(ox, oy), g_ol.clone(), Color32::TRANSPARENT);
            }
        }
        painter.galley(top_left, cache.fill.clone(), Color32::TRANSPARENT);
    }
}

/// Menggambar tombol ikon bundar dengan status aktif dan tooltip opsional.
fn icon_btn(
    ui: &mut egui::Ui,
    icon: &str,
    active: bool,
    accent: Color32,
    accent_fg: Color32,
    fg: Color32,
) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(icon).size(15.0).color(if active { accent_fg } else { fg }),
    )
    .fill(if active { accent } else { Color32::from_rgba_unmultiplied(255, 255, 255, 16) })
    .corner_radius(CornerRadius::same(7));
    ui.add_sized([30.0, 28.0], btn)
}

#[allow(clippy::too_many_arguments)]
/// Menggambar tombol baris di dalam popover alat.
fn tool_row_btn(
    ui: &mut egui::Ui,
    icon: &str,
    label: &str,
    shortcut: &str,
    active: bool,
    accent: Color32,
    accent_fg: Color32,
    fg: Color32,
) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(format!("{icon}  {label} ({shortcut})"))
            .size(12.5)
            .color(if active { accent_fg } else { fg }),
    )
    .fill(if active { accent } else { Color32::TRANSPARENT })
    .corner_radius(CornerRadius::same(6));
    ui.add_sized([ui.available_width(), 26.0], btn)
}

/// Menggambar kontrol pilihan bersegmen untuk memilih satu nilai dari beberapa opsi.
fn segmented_control<'a>(
    ui: &mut egui::Ui,
    options: &[&'a str],
    current: &str,
    accent: Color32,
    accent_fg: Color32,
    muted_fg: Color32,
) -> Option<&'a str> {
    let mut picked = None;
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(14, 14, 18, 220))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let n = options.len().max(1) as f32;
                let w = (ui.available_width() - (n - 1.0) * 4.0) / n;
                for &opt in options {
                    let sel = opt == current;
                    let btn = egui::Button::new(
                        RichText::new(opt).size(12.0).color(if sel { accent_fg } else { muted_fg }),
                    )
                    .fill(if sel { accent } else { Color32::TRANSPARENT })
                    .corner_radius(CornerRadius::same(6));
                    if ui.add_sized([w, 24.0], btn).clicked() && !sel {
                        picked = Some(opt);
                    }
                }
            });
        });
    picked
}

#[allow(clippy::too_many_arguments)]
/// Menggambar slider dengan label rata kiri dan pembacaan nilai rata kanan.
fn aligned_slider(
    ui: &mut egui::Ui,
    label: &str,
    val: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default_val: f32,
    fmt: fn(f32) -> String,
    enabled: bool,
    accent: Color32,
) -> bool {
    let mut changed = false;
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal(|ui| {
            ui.add_sized([74.0, 20.0], egui::Label::new(RichText::new(label).size(12.5)));
            let slider_w = (ui.available_width() - 52.0).max(80.0);
            let mut v = *val as f64;
            let resp = draw_seekbar(
                ui,
                &mut v,
                (*range.start() as f64)..=(*range.end() as f64),
                slider_w,
                accent,
            );
            if resp.double_clicked() {
                *val = default_val;
                changed = true;
            } else if resp.changed() {
                *val = v as f32;
                changed = true;
            }
            ui.add_sized(
                [44.0, 20.0],
                egui::Label::new(RichText::new(fmt(*val)).size(12.0)),
            );
        });
    });
    changed
}

/// Menggambar seekbar / slider kustom dengan isian jalur aktif di sebelah kiri kenop.
fn draw_seekbar(
    ui: &mut egui::Ui,
    val: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    width: f32,
    accent: Color32,
) -> egui::Response {
    let height = 18.0;
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    let min = *range.start();
    let max = (*range.end()).max(min + 1e-6);

    if (resp.dragged() || resp.clicked()) && ui.is_enabled() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let t = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
            let new_val = min + t * (max - min);
            if (new_val - *val).abs() > 1e-6 {
                *val = new_val;
                resp.mark_changed();
            }
        }
    }

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let t = ((*val - min) / (max - min)).clamp(0.0, 1.0) as f32;
        let track_h = 4.0;
        let track_rect = Rect::from_min_size(
            Pos2::new(rect.left(), rect.center().y - track_h * 0.5),
            Vec2::new(rect.width(), track_h),
        );
        let fill_rect = Rect::from_min_size(track_rect.min, Vec2::new(track_rect.width() * t, track_h));
        let alpha = if ui.is_enabled() { 255 } else { 90 };
        let track_col = Color32::from_rgba_unmultiplied(255, 255, 255, if ui.is_enabled() { 45 } else { 20 });
        let fill_col = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha);
        painter.rect_filled(track_rect, CornerRadius::same(2), track_col);
        if fill_rect.width() > 0.5 {
            painter.rect_filled(fill_rect, CornerRadius::same(2), fill_col);
        }
        let knob_x = track_rect.left() + track_rect.width() * t;
        let knob_r = if resp.hovered() || resp.dragged() { 6.5 } else { 5.0 };
        painter.circle_filled(
            Pos2::new(knob_x, rect.center().y),
            knob_r,
            Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
        );
    }
    resp
}

/// Menggambar persegi panjang bergaris putus-putus untuk zona drop file.
fn draw_dashed_rect(
    painter: &egui::Painter,
    rect: Rect,
    dash: f32,
    gap: f32,
    stroke: Stroke,
    rounding: f32,
) {
    let r = rounding.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let edges = [
        (Pos2::new(rect.left() + r, rect.top()), Pos2::new(rect.right() - r, rect.top())),
        (Pos2::new(rect.right(), rect.top() + r), Pos2::new(rect.right(), rect.bottom() - r)),
        (Pos2::new(rect.right() - r, rect.bottom()), Pos2::new(rect.left() + r, rect.bottom())),
        (Pos2::new(rect.left(), rect.bottom() - r), Pos2::new(rect.left(), rect.top() + r)),
    ];
    for (a, b) in edges {
        let len = a.distance(b);
        if len < 1.0 {
            continue;
        }
        let dir = (b - a) / len;
        let mut d = 0.0;
        while d < len {
            let end = (d + dash).min(len);
            painter.line_segment([a + dir * d, a + dir * end], stroke);
            d += dash + gap;
        }
    }
    let _ = StrokeKind::Outside;
}

/// Mengonversi string warna hex menjadi `Color32` atau mengembalikan warna cadangan jika gagal.
pub fn hex_to_color(s: &str, fallback: Color32) -> Color32 {
    match parse_hex_color(s) {
        Some([r, g, b, a]) => Color32::from_rgba_unmultiplied(r, g, b, a),
        None => fallback,
    }
}

/// Memilih warna teks hitam atau putih agar tetap kontras di atas warna latar `bg`.
fn contrast_text(bg: Color32) -> Color32 {
    let luma = 0.2126 * bg.r() as f32 + 0.7152 * bg.g() as f32 + 0.0722 * bg.b() as f32;
    if luma > 125.0 {
        Color32::from_rgb(0x0B, 0x12, 0x20)
    } else {
        Color32::WHITE
    }
}
