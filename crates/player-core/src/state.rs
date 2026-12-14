use crate::Chapter;

/// Mesin status pengulangan A-B. `L` berputar: Off -> A terpasang -> A+B terpasang -> Off.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AbRepeat {
    #[default]
    Off,
    A(f64),
    Ab(f64, f64),
}

impl AbRepeat {
    /// Memutar status pengulangan A-B berdasarkan waktu `now` saat ini.
    pub fn cycle(&mut self, now: f64) {
        *self = match *self {
            AbRepeat::Off => AbRepeat::A(now),
            AbRepeat::A(a) if now > a + 0.05 => AbRepeat::Ab(a, now),
            AbRepeat::A(_) => AbRepeat::Off,
            AbRepeat::Ab(..) => AbRepeat::Off,
        };
    }

    /// Mengembalikan target seek saat `pts >= point_b`.
    pub fn check(&self, pts: f64) -> Option<f64> {
        match *self {
            AbRepeat::Ab(a, b) if pts >= b => Some(a),
            _ => None,
        }
    }

    /// Mengembalikan label teks status A-B untuk ditampilkan di UI.
    pub fn label(&self) -> String {
        match *self {
            AbRepeat::Off => "A-B off".into(),
            AbRepeat::A(a) => format!("A = {}", fmt_time(a)),
            AbRepeat::Ab(a, b) => format!("A-B {} - {}", fmt_time(a), fmt_time(b)),
        }
    }
}

/// Rotasi video dalam derajat searah jarum jam.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transform {
    pub rotation: u32,
    pub flip_h: bool,
    pub flip_v: bool,
}

impl Transform {
    /// Memutar video 90 derajat searah jarum jam.
    pub fn rotate_cw(&mut self) {
        self.rotation = (self.rotation + 90) % 360;
    }
    /// Memutar video 90 derajat berlawanan arah jarum jam.
    pub fn rotate_ccw(&mut self) {
        self.rotation = (self.rotation + 270) % 360;
    }
    /// Mengembalikan `true` jika rotasi menukar orientasi lebar dan tinggi (90 atau 270 derajat).
    pub fn is_portrait_swap(&self) -> bool {
        self.rotation == 90 || self.rotation == 270
    }
}

/// Mencari indeks bab yang mencakup waktu `pts`.
pub fn find_chapter(chapters: &[Chapter], pts: f64) -> Option<usize> {
    chapters.iter().position(|c| pts >= c.start && pts < c.end)
}

/// Mengembalikan `true` jika judul bab cocok dengan salah satu kata kunci.
fn title_matches(title: &str, keys: &[&str]) -> bool {
    let t = title.to_ascii_lowercase();
    keys.iter().any(|k| {
        t == *k
            || t.starts_with(&format!("{k} "))
            || t.contains(&format!(" {k}"))
            || t.starts_with(k) && t.len() <= k.len() + 3
    })
}

const INTRO_KEYS: &[&str] = &["intro", "opening", "op", "prologue", "recap", "opening credits"];
const OUTRO_KEYS: &[&str] = &["outro", "ending", "ed", "credits", "end credits", "preview", "next episode"];

/// Mengembalikan `true` saat `pts` berada di dalam bab yang judulnya menyerupai intro.
pub fn is_in_intro_chapter(chapters: &[Chapter], pts: f64) -> bool {
    find_chapter(chapters, pts)
        .map(|i| title_matches(&chapters[i].title, INTRO_KEYS))
        .unwrap_or(false)
}

/// Target lewati intro: akhir bab intro saat ini, atau akhir bab intro pertama
/// dalam 10 menit ke depan, atau `pts + fallback`.
pub fn skip_intro_target(chapters: &[Chapter], pts: f64, fallback: f64) -> f64 {
    if let Some(i) = find_chapter(chapters, pts) {
        if title_matches(&chapters[i].title, INTRO_KEYS) {
            return chapters[i].end;
        }
    }
    if let Some(c) = chapters
        .iter()
        .find(|c| c.start >= pts && c.start - pts < 600.0 && title_matches(&c.title, INTRO_KEYS))
    {
        return c.end;
    }
    pts + fallback
}

/// Target lewati outro: `None` berarti lompat ke akhir atau item daftar putar berikutnya.
pub fn skip_outro_target(chapters: &[Chapter], pts: f64) -> Option<f64> {
    let i = find_chapter(chapters, pts)?;
    if title_matches(&chapters[i].title, OUTRO_KEYS) {
        // Lompati semua bab mirip outro yang berurutan.
        let mut j = i;
        while j + 1 < chapters.len() && title_matches(&chapters[j + 1].title, OUTRO_KEYS) {
            j += 1;
        }
        return chapters.get(j + 1).map(|c| c.start);
    }
    // Tidak berada di dalam outro: lompat ke awal bab outro berikutnya jika ada.
    chapters
        .iter()
        .skip(i + 1)
        .find(|c| title_matches(&c.title, OUTRO_KEYS))
        .map(|c| c.end)
}

/// Memformat durasi dalam detik menjadi string `HH:MM:SS` atau `MM:SS`.
pub fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let s = t as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ab_cycle() {
        let mut ab = AbRepeat::default();
        ab.cycle(10.0);
        assert_eq!(ab, AbRepeat::A(10.0));
        ab.cycle(20.0);
        assert_eq!(ab, AbRepeat::Ab(10.0, 20.0));
        assert_eq!(ab.check(19.9), None);
        assert_eq!(ab.check(20.0), Some(10.0));
        ab.cycle(0.0);
        assert_eq!(ab, AbRepeat::Off);
    }

    #[test]
    fn intro_skip() {
        let ch = vec![
            Chapter { title: "Prologue".into(), start: 0.0, end: 60.0 },
            Chapter { title: "Opening".into(), start: 60.0, end: 150.0 },
            Chapter { title: "Part A".into(), start: 150.0, end: 1200.0 },
            Chapter { title: "Ending".into(), start: 1200.0, end: 1290.0 },
            Chapter { title: "Preview".into(), start: 1290.0, end: 1320.0 },
        ];
        assert_eq!(skip_intro_target(&ch, 70.0, 85.0), 150.0);
        assert_eq!(skip_intro_target(&ch, 300.0, 85.0), 385.0);
        assert_eq!(skip_outro_target(&ch, 1210.0), None);
        assert_eq!(fmt_time(3725.0), "1:02:05");
    }
}
