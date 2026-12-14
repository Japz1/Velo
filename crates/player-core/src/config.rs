use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG: &str = include_str!("../../../config.default.toml");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct General {
    pub volume: f32,
    pub hwdec: bool,
    pub autoload_subtitles: bool,
    pub skip_seconds: f64,
    pub seek_small: f64,
    pub seek_large: f64,
    pub osd_timeout_ms: u64,
    pub resume_paused: bool,
    pub always_on_top: bool,
    pub auto_replay: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            volume: 1.0,
            hwdec: true,
            autoload_subtitles: true,
            skip_seconds: 85.0,
            seek_small: 5.0,
            seek_large: 60.0,
            osd_timeout_ms: 2500,
            resume_paused: false,
            always_on_top: false,
            auto_replay: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Theme {
    pub accent: String,
    pub background: String,
    pub panel: String,
    pub foreground: String,
    pub hud_opacity: f32,
    pub backdrop: String,
    pub dark_mode: bool,
    pub rounded_corners: bool,
    pub corner_radius: f32,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            accent: "#FF6B00".into(),
            background: "#000000".into(),
            panel: "#191614".into(),
            foreground: "#FFFFFF".into(),
            hud_opacity: 0.88,
            backdrop: "mica".into(),
            dark_mode: true,
            rounded_corners: true,
            corner_radius: 10.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Buttons {
    pub speed: bool,
    pub subtitles: bool,
    pub rotate: bool,
    pub flip: bool,
    pub ab_repeat: bool,
    pub skip: bool,
    pub settings: bool,
    pub volume: bool,
    pub playlist: bool,
    pub fullscreen: bool,
}

impl Default for Buttons {
    fn default() -> Self {
        Self {
            speed: true,
            subtitles: true,
            rotate: true,
            flip: true,
            ab_repeat: true,
            skip: true,
            settings: true,
            volume: true,
            playlist: true,
            fullscreen: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Video {
    pub scaler: String,
    pub sharpness: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub lut: String,
    pub hdr: String,
    pub tonemap: String,
    pub hdr_peak_nits: f32,
    pub sdr_white_nits: f32,
}

impl Default for Video {
    fn default() -> Self {
        Self {
            scaler: "lanczos".into(),
            sharpness: 0.25,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            lut: String::new(),
            hdr: "auto".into(),
            tonemap: "aces".into(),
            hdr_peak_nits: 1000.0,
            sdr_white_nits: 203.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Subtitle {
    pub font: String,
    pub size: f32,
    pub color: String,
    pub outline_color: String,
    pub outline: f32,
    pub shadow: f32,
    pub position: f32,
    pub offset_step_ms: i64,
}

impl Default for Subtitle {
    fn default() -> Self {
        Self {
            font: String::new(),
            size: 40.0,
            color: "#FFFFFF".into(),
            outline_color: "#000000".into(),
            outline: 2.0,
            shadow: 2.0,
            position: 0.92,
            offset_step_ms: 100,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub theme: Theme,
    pub buttons: Buttons,
    pub video: Video,
    pub subtitle: Subtitle,
    /// nama aksi -> daftar kombinasi tombol
    pub keys: BTreeMap<String, Vec<String>>,
}

impl Config {
    /// Mengurai string TOML dan mengisi kunci yang hilang dari konfigurasi bawaan.
    pub fn parse(s: &str) -> Result<Self, toml::de::Error> {
        let mut cfg: Config = toml::from_str(s)?;
        let defaults: Config = toml::from_str(DEFAULT_CONFIG).unwrap_or_default();
        for (k, v) in defaults.keys {
            cfg.keys.entry(k).or_insert(v);
        }
        Ok(cfg)
    }

    /// Mengembalikan konfigurasi bawaan yang tertanam di dalam biner.
    pub fn builtin() -> Self {
        Self::parse(DEFAULT_CONFIG).expect("built-in config.default.toml must parse")
    }

    /// Mengembalikan `%APPDATA%\Velo\config.toml`, atau `config.toml` di sebelah
    /// executable jika file tersebut ada (mode portabel).
    pub fn default_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let p = dir.join("config.toml");
                if p.exists() {
                    return p;
                }
            }
        }
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("Velo").join("config.toml")
    }

    /// Memuat konfigurasi dari disk, atau membuat file dari templat pada pemakaian pertama.
    pub fn load_or_create(path: &Path) -> Self {
        if !path.exists() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, DEFAULT_CONFIG);
        }
        match std::fs::read_to_string(path) {
            Ok(s) => match Self::parse(&s) {
                Ok(c) => c,
                Err(e) => {
                    log::error!("config parse error in {}: {e}", path.display());
                    Self::builtin()
                }
            },
            Err(_) => Self::builtin(),
        }
    }
}

/// Mengurai warna heksadesimal "#RRGGBB" atau "#RRGGBBAA" menjadi byte RGBA.
pub fn parse_hex_color(s: &str) -> Option<[u8; 4]> {
    let s = s.trim().trim_start_matches('#');
    let p = |i: usize| u8::from_str_radix(s.get(i..i + 2)?, 16).ok();
    match s.len() {
        6 => Some([p(0)?, p(2)?, p(4)?, 255]),
        8 => Some([p(0)?, p(2)?, p(4)?, p(6)?]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn builtin_parses() {
        let c = Config::builtin();
        assert!(c.keys.contains_key("play_pause"));
        assert_eq!(c.general.skip_seconds, 85.0);
        let partial = Config::parse("[video]\nscaler='cas'").unwrap();
        assert_eq!(partial.video.scaler, "cas");
        assert!(partial.keys.contains_key("fullscreen"));
        assert_eq!(parse_hex_color("#0078D4"), Some([0x00, 0x78, 0xD4, 255]));
    }
}
