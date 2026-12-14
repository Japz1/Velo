//! Pengubah tempo WSOLA (Waveform Similarity Overlap-Add).
//!
//! Mengubah tempo tanpa mengubah nada. Bekerja pada frame f32 berselang.
//! Hop sintesis tetap (setengah jendela); hop analisis diskalakan dengan
//! kecepatan pemutaran. Setiap segmen baru diselaraskan ke kelanjutan alami
//! segmen sebelumnya melalui korelasi silang.

use std::collections::VecDeque;

pub struct Wsola {
    ch: usize,
    n: usize,
    hs: usize,
    search: usize,
    window: Vec<f32>,
    overlap: Vec<f32>,
    /// Buffer sementara pra-alokasi untuk korelasi silang (nol alokasi di callback WASAPI).
    refv: Vec<f32>,
    /// Posisi analisis ideal (frame, relatif terhadap depan fifo).
    ideal: f64,
    /// Kelanjutan alami dari segmen sebelumnya (frame, relatif terhadap depan fifo).
    natural: Option<usize>,
    pub out: VecDeque<f32>,
}

impl Wsola {
    /// Membuat instance `Wsola` baru untuk laju sampel `rate` dan jumlah kanal `ch`.
    pub fn new(rate: u32, ch: usize) -> Self {
        // Jendela ~42 ms, radius pencarian ~12 ms.
        let n = ((rate as usize * 42 / 1000) / 2 * 2).max(256);
        let hs = n / 2;
        let search = (rate as usize * 12 / 1000).max(32);
        let window = (0..n)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos())
            .collect();
        Self {
            ch,
            n,
            hs,
            search,
            window,
            overlap: vec![0.0; hs * ch],
            refv: Vec::with_capacity(hs.div_ceil(2)),
            ideal: 0.0,
            natural: None,
            out: VecDeque::with_capacity(n * ch * 4),
        }
    }

    /// Mengosongkan state internal WSOLA dan antrean keluarannya.
    pub fn reset(&mut self) {
        self.overlap.iter_mut().for_each(|v| *v = 0.0);
        self.ideal = 0.0;
        self.natural = None;
        self.out.clear();
    }

    /// Posisi masukan (frame dari depan fifo) yang cocok dengan akhir keluaran yang dihasilkan.
    pub fn input_cursor(&self) -> f64 {
        self.natural.map(|n| n as f64).unwrap_or(self.ideal)
    }

    /// Mengembalikan jumlah frame keluaran yang saat ini tersedia di `out`.
    pub fn out_frames(&self) -> usize {
        self.out.len() / self.ch
    }

    /// Menghasilkan satu hop sintesis jika masukan yang di-buffer mencukupi.
    /// Mengembalikan jumlah frame yang boleh dibuang dari depan fifo.
    pub fn step(&mut self, fifo: &VecDeque<f32>, speed: f64) -> Option<usize> {
        let ch = self.ch;
        let frames = fifo.len() / ch;
        let ideal = self.ideal.floor() as usize;
        let hi = ideal + self.search;
        if hi + self.n > frames {
            return None;
        }
        if let Some(nat) = self.natural {
            if nat + self.hs > frames {
                return None;
            }
        }

        let cand = match self.natural {
            None => ideal,
            Some(nat) => {
                let lo = ideal.saturating_sub(self.search);
                let mut best = ideal;
                let mut best_score = f32::MIN;
                // Pencarian kasar pada sinyal mono yang didesimasi 2x.
                let mono = |pos: usize, i: usize| -> f32 {
                    let base = (pos + i) * ch;
                    let mut s = 0.0;
                    for c in 0..ch.min(2) {
                        s += fifo[base + c];
                    }
                    s
                };
                self.refv.clear();
                for i in (0..self.hs).step_by(2) {
                    self.refv.push(mono(nat, i));
                }
                let mut c = lo;
                while c <= hi {
                    let mut dot = 0.0f32;
                    let mut energy = 1e-9f32;
                    for (k, i) in (0..self.hs).step_by(2).enumerate() {
                        let v = mono(c, i);
                        dot += v * self.refv[k];
                        energy += v * v;
                    }
                    let score = dot / energy.sqrt();
                    if score > best_score {
                        best_score = score;
                        best = c;
                    }
                    c += 2;
                }
                best
            }
        };

        for i in 0..self.hs {
            let w0 = self.window[i];
            let w1 = self.window[i + self.hs];
            for c in 0..ch {
                let a = fifo[(cand + i) * ch + c];
                self.out.push_back(self.overlap[i * ch + c] + a * w0);
                self.overlap[i * ch + c] = fifo[(cand + self.hs + i) * ch + c] * w1;
            }
        }

        let nat = cand + self.hs;
        self.natural = Some(nat);
        self.ideal += self.hs as f64 * speed;

        // Simpan riwayat yang cukup untuk jendela pencarian mundur.
        let keep_from = nat.min(self.ideal.floor() as usize).saturating_sub(self.search);
        if keep_from > 0 {
            self.natural = Some(nat - keep_from);
            self.ideal -= keep_from as f64;
        }
        Some(keep_from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tempo_ratio() {
        let rate = 48000;
        let mut w = Wsola::new(rate, 2);
        let mut fifo: VecDeque<f32> = VecDeque::new();
        for i in 0..rate as usize * 4 {
            let v = (i as f32 * 440.0 * 2.0 * std::f32::consts::PI / rate as f32).sin();
            fifo.push_back(v);
            fifo.push_back(v);
        }
        let total_in = fifo.len() / 2;
        let mut consumed = 0;
        while let Some(drop) = w.step(&fifo, 2.0) {
            fifo.drain(..drop * 2);
            consumed += drop;
        }
        let out = w.out_frames() as f64;
        let ratio = (consumed as f64 + w.input_cursor()) / out;
        assert!((ratio - 2.0).abs() < 0.1, "ratio {ratio}");
        assert!(consumed <= total_in);
    }
}
