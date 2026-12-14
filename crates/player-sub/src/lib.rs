//! Mesin subtitle: parser SRT / WebVTT / ASS, pemuat otomatis file eksternal,
//! dekode paket teks tertanam (MKV/MP4), dan penyimpan track thread-safe
//! dengan `sub_offset_ms` waktu nyata.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    pub name: String,
    pub source: TrackSource,
    /// Diurutkan berdasarkan waktu mulai.
    pub cues: Vec<Cue>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum TrackSource {
    #[default]
    None,
    External(PathBuf),
    /// Indeks stream tertanam di dalam container.
    Embedded(usize),
}

impl Track {
    /// Menyisipkan cue ke dalam track secara terurut dan melewati duplikat setelah seek.
    pub fn insert(&mut self, cue: Cue) {
        // Paket tertanam umumnya datang berurutan; jaga vec tetap terurut dan
        // lewati duplikat akibat demux ulang setelah seek.
        let pos = self.cues.partition_point(|c| c.start < cue.start);
        if self.cues[pos..]
            .iter()
            .take_while(|c| (c.start - cue.start).abs() < 1e-3)
            .any(|c| c.text == cue.text)
        {
            return;
        }
        self.cues.insert(pos, cue);
    }

    /// Mengembalikan semua cue yang aktif pada waktu `t` (detik) setelah koreksi offset.
    pub fn active(&self, t: f64) -> Vec<&Cue> {
        // Cue bisa saling tumpang tindih; pindai mundur dari titik partisi.
        let end = self.cues.partition_point(|c| c.start <= t);
        let mut out: Vec<&Cue> = self.cues[..end]
            .iter()
            .rev()
            .take(32)
            .filter(|c| c.end > t)
            .collect();
        out.reverse();
        out
    }
}

/// State subtitle bersama yang dipakai demuxer (penulis) dan renderer (pembaca).
#[derive(Default)]
pub struct SubtitleState {
    pub tracks: Vec<Track>,
    /// Indeks ke `tracks`; `None` menonaktifkan subtitle.
    pub selected: Option<usize>,
    /// Nilai positif menunda subtitle agar muncul lebih lambat.
    pub offset_ms: i64,
}

pub type SharedSubs = Arc<RwLock<SubtitleState>>;

impl SubtitleState {
    /// Menghapus seluruh track serta mereset pilihan dan offset subtitle.
    pub fn clear(&mut self) {
        self.tracks.clear();
        self.selected = None;
        self.offset_ms = 0;
    }

    /// Menambahkan track baru dan mengaktifkannya jika `select` bernilai true atau belum ada yang terpilih.
    pub fn add_track(&mut self, track: Track, select: bool) -> usize {
        self.tracks.push(track);
        let idx = self.tracks.len() - 1;
        if select || self.selected.is_none() {
            self.selected = Some(idx);
        }
        idx
    }

    /// Mencari track subtitle tertanam yang cocok dengan `stream_index`.
    pub fn embedded_track_mut(&mut self, stream_index: usize) -> Option<&mut Track> {
        self.tracks
            .iter_mut()
            .find(|t| t.source == TrackSource::Embedded(stream_index))
    }

    /// Menggilir pilihan track: track 0 -> 1 -> ... -> mati -> track 0.
    pub fn cycle(&mut self) {
        self.selected = match self.selected {
            None if !self.tracks.is_empty() => Some(0),
            Some(i) if i + 1 < self.tracks.len() => Some(i + 1),
            _ => None,
        };
    }

    /// Mengambil daftar teks subtitle yang aktif pada `media_time` saat ini.
    pub fn current_text(&self, media_time: f64) -> Vec<String> {
        let Some(track) = self.selected.and_then(|i| self.tracks.get(i)) else {
            return Vec::new();
        };
        let t = media_time - self.offset_ms as f64 / 1000.0;
        track.active(t).into_iter().map(|c| c.text.clone()).collect()
    }

    /// Mengembalikan nama track yang sedang aktif, atau `"Off"` jika nonaktif.
    pub fn selected_name(&self) -> String {
        self.selected
            .and_then(|i| self.tracks.get(i))
            .map(|t| t.name.clone())
            .unwrap_or_else(|| "Off".into())
    }
}

// ---------------------------------------------------------------- parsing --

/// Mengurai string timestamp SRT, WebVTT, atau ASS menjadi detik.
fn parse_timestamp(s: &str) -> Option<f64> {
    // Menerima format HH:MM:SS,mmm  HH:MM:SS.mmm  MM:SS.mmm  H:MM:SS.cc (ASS)
    let s = s.trim().replace(',', ".");
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, sec) = match parts.len() {
        3 => (parts[0].trim().parse::<f64>().ok()?, parts[1].parse::<f64>().ok()?, parts[2]),
        2 => (0.0, parts[0].trim().parse::<f64>().ok()?, parts[1]),
        _ => return None,
    };
    let sec: f64 = sec.trim().parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Menghapus tag mirip HTML (`<i>`, `<b>`, `<font ...>`) dan blok override ASS.
pub fn strip_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth_angle = false;
    let mut depth_brace = false;
    for ch in s.chars() {
        match ch {
            '<' => depth_angle = true,
            '>' if depth_angle => depth_angle = false,
            '{' => depth_brace = true,
            '}' if depth_brace => depth_brace = false,
            _ if depth_angle || depth_brace => {}
            _ => out.push(ch),
        }
    }
    out.replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

/// Mengurai isi file subtitle berformat SRT menjadi daftar cue.
pub fn parse_srt(src: &str) -> Vec<Cue> {
    parse_blocks(src, false)
}

/// Mengurai isi file subtitle berformat WebVTT menjadi daftar cue.
pub fn parse_vtt(src: &str) -> Vec<Cue> {
    parse_blocks(src, true)
}

/// Mengurai blok teks SRT atau WebVTT menjadi daftar cue yang terurut.
fn parse_blocks(src: &str, vtt: bool) -> Vec<Cue> {
    let src = src.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in src.split("\n\n") {
        let mut lines = block.lines().map(str::trim_end).filter(|l| !l.is_empty()).peekable();
        // Lewati baris indeks / pengenal cue / header WEBVTT / NOTE / STYLE.
        let mut timing = None;
        for l in lines.by_ref() {
            if l.contains("-->") {
                timing = Some(l);
                break;
            }
            if vtt && (l.starts_with("NOTE") || l.starts_with("STYLE") || l.starts_with("REGION")) {
                break;
            }
        }
        let Some(timing) = timing else { continue };
        let mut it = timing.split("-->");
        let start = it.next().and_then(parse_timestamp);
        // Pengaturan VTT mengikuti timestamp akhir setelah spasi.
        let end = it
            .next()
            .and_then(|e| e.split_whitespace().next())
            .and_then(parse_timestamp);
        let (Some(start), Some(end)) = (start, end) else { continue };
        let text: Vec<&str> = lines.collect();
        let text = strip_markup(&text.join("\n"));
        if !text.is_empty() {
            cues.push(Cue { start, end, text });
        }
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues
}

/// Mengurai baris Dialogue `[Events]` dari skrip .ass/.ssa.
/// Tag gaya dan animasi dihapus agar teks dirender memakai gaya bawaan.
pub fn parse_ass(src: &str) -> Vec<Cue> {
    let src = src.trim_start_matches('\u{feff}');
    let mut format: Vec<String> = Vec::new();
    let mut in_events = false;
    let mut cues = Vec::new();
    for line in src.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Format:") {
            format = rest.split(',').map(|s| s.trim().to_ascii_lowercase()).collect();
        } else if let Some(rest) = line.strip_prefix("Dialogue:") {
            if format.is_empty() {
                format = "layer,start,end,style,name,marginl,marginr,marginv,effect,text"
                    .split(',')
                    .map(String::from)
                    .collect();
            }
            let fields: Vec<&str> = rest.splitn(format.len(), ',').collect();
            let get = |name: &str| format.iter().position(|f| f == name).and_then(|i| fields.get(i));
            let (Some(s), Some(e), Some(t)) = (get("start"), get("end"), get("text")) else {
                continue;
            };
            let (Some(start), Some(end)) = (parse_timestamp(s), parse_timestamp(e)) else {
                continue;
            };
            let text = strip_markup(t);
            if !text.is_empty() {
                cues.push(Cue { start, end, text });
            }
        }
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues
}

/// Memuat dan mengurai file subtitle eksternal (`.srt`, `.vtt`, `.ass`, `.ssa`).
pub fn load_file(path: &Path) -> Option<Track> {
    let bytes = std::fs::read(path).ok()?;
    let text = decode_text(&bytes);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let cues = match ext.as_str() {
        "srt" => parse_srt(&text),
        "vtt" => parse_vtt(&text),
        "ass" | "ssa" => parse_ass(&text),
        _ => return None,
    };
    Some(Track {
        name: path.file_name()?.to_string_lossy().into_owned(),
        source: TrackSource::External(path.to_path_buf()),
        cues,
    })
}

/// Mendekode byte menjadi string dengan dukungan UTF-8, UTF-16 (BOM), dan fallback Windows-1252.
fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let le = bytes[0] == 0xFF;
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) })
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// Mencari file subtitle di sebelah `video` yang awalan namanya cocok dengan stem video
/// (`movie.srt`, `movie.en.srt`, `movie.English.ass`, ...).
pub fn autoload(video: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem()) else {
        return Vec::new();
    };
    let stem = stem.to_string_lossy().to_lowercase();
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let ext_ok = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "srt" | "vtt" | "ass" | "ssa"))
                        .unwrap_or(false);
                    let name_ok = p
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_lowercase().starts_with(&stem))
                        .unwrap_or(false);
                    ext_ok && name_ok
                })
                .collect()
        })
        .unwrap_or_default();
    // Utamakan kecocokan stem persis terlebih dahulu.
    found.sort_by_key(|p| {
        let exact = p.file_stem().map(|s| s.to_string_lossy().to_lowercase() == stem).unwrap_or(false);
        (!exact, p.clone())
    });
    found
}

/// Mendekode payload paket subtitle teks tertanam.
/// `codec` adalah nama codec FFmpeg (`subrip`, `ass`, `ssa`, `mov_text`, `webvtt`, `text`).
pub fn decode_packet_text(codec: &str, data: &[u8]) -> Option<String> {
    let text = match codec {
        "mov_text" | "tx3g" => {
            if data.len() < 2 {
                return None;
            }
            let len = u16::from_be_bytes([data[0], data[1]]) as usize;
            let body = data.get(2..2 + len.min(data.len() - 2))?;
            String::from_utf8_lossy(body).into_owned()
        }
        "ass" | "ssa" => {
            // Paket ASS Matroska: ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text
            let s = String::from_utf8_lossy(data);
            let s = s.strip_prefix("Dialogue:").unwrap_or(&s).to_string();
            s.splitn(9, ',').nth(8).unwrap_or("").to_string()
        }
        _ => String::from_utf8_lossy(data).into_owned(),
    };
    let t = strip_markup(text.trim_end_matches('\0'));
    (!t.is_empty()).then_some(t)
}

/// Memeriksa apakah nama codec FFmpeg termasuk format subtitle teks.
pub fn is_text_codec(codec: &str) -> bool {
    matches!(codec, "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text" | "tx3g")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt() {
        let s = "1\r\n00:00:01,000 --> 00:00:02,500\r\n<i>Hello</i>\r\nWorld\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nBye\r\n";
        let c = parse_srt(s);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].text, "Hello\nWorld");
        assert!((c[0].end - 2.5).abs() < 1e-9);
    }

    #[test]
    fn vtt() {
        let s = "WEBVTT\n\nNOTE comment\n\nid1\n00:01.000 --> 00:02.000 align:start\nHi\n";
        let c = parse_vtt(s);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "Hi");
        assert_eq!(c[0].start, 1.0);
    }

    #[test]
    fn ass() {
        let s = "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,{\\an8}Top, text\\Nline2\n";
        let c = parse_ass(s);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "Top, text\nline2");
        assert_eq!(c[0].start, 1.5);
    }

    #[test]
    fn offset_and_active() {
        let mut st = SubtitleState::default();
        st.add_track(
            Track { name: "a".into(), source: TrackSource::None, cues: vec![Cue { start: 1.0, end: 2.0, text: "x".into() }] },
            true,
        );
        assert_eq!(st.current_text(1.5), vec!["x".to_string()]);
        st.offset_ms = 1000;
        assert!(st.current_text(1.5).is_empty());
        assert_eq!(st.current_text(2.5), vec!["x".to_string()]);
    }

    #[test]
    fn mkv_ass_packet() {
        let t = decode_packet_text("ass", b"3,0,Default,,0,0,0,,Hello, there").unwrap();
        assert_eq!(t, "Hello, there");
    }
}
