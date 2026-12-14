//! Parser LUT 3D `.cube` untuk format Adobe/Resolve.

use anyhow::{anyhow, bail, Result};

pub struct Lut3d {
    pub size: u32,
    /// Triplet RGB dengan komponen merah paling cepat berubah (sesuai urutan `.cube`
    /// dan tata letak tekstur 3D x = r, y = g, z = b).
    pub data: Vec<[f32; 3]>,
}

/// Mem-parsing teks file `.cube` menjadi struktur `Lut3d` yang tervalidasi.
pub fn parse_cube(src: &str) -> Result<Lut3d> {
    let mut size = 0u32;
    let mut dmin = [0.0f32; 3];
    let mut dmax = [1.0f32; 3];
    let mut data = Vec::new();
    for line in src.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let first = it.next().unwrap_or("");
        match first {
            "TITLE" | "LUT_1D_INPUT_RANGE" => {}
            "LUT_1D_SIZE" => bail!("1D LUTs are not supported"),
            "LUT_3D_SIZE" => size = it.next().ok_or_else(|| anyhow!("missing size"))?.parse()?,
            "DOMAIN_MIN" | "DOMAIN_MAX" => {
                let v: Vec<f32> = it.filter_map(|s| s.parse().ok()).collect();
                if v.len() == 3 {
                    if first == "DOMAIN_MIN" {
                        dmin = [v[0], v[1], v[2]];
                    } else {
                        dmax = [v[0], v[1], v[2]];
                    }
                }
            }
            _ => {
                if let Ok(r) = first.parse::<f32>() {
                    let g: f32 = it.next().ok_or_else(|| anyhow!("bad row"))?.parse()?;
                    let b: f32 = it.next().ok_or_else(|| anyhow!("bad row"))?.parse()?;
                    let n = |v: f32, i: usize| (v - dmin[i]) / (dmax[i] - dmin[i]).max(1e-6);
                    data.push([n(r, 0), n(g, 1), n(b, 2)]);
                }
            }
        }
    }
    if !(2..=256).contains(&size) {
        bail!("invalid LUT_3D_SIZE {size}");
    }
    if data.len() != (size * size * size) as usize {
        bail!("expected {} entries, found {}", size * size * size, data.len());
    }
    Ok(Lut3d { size, data })
}

impl Lut3d {
    /// Membuat LUT 3D identitas berukuran `size` tanpa perubahan warna.
    pub fn identity(size: u32) -> Self {
        let mut data = Vec::with_capacity((size * size * size) as usize);
        let s = (size - 1) as f32;
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    data.push([r as f32 / s, g as f32 / s, b as f32 / s]);
                }
            }
        }
        Self { size, data }
    }

    /// Mengonversi data LUT menjadi byte texel RGBA16F untuk diunggah ke GPU.
    pub fn to_rgba16f(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len() * 8);
        for px in &self.data {
            for v in [px[0], px[1], px[2], 1.0] {
                out.extend_from_slice(&half::f16::from_f32(v).to_le_bytes());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Memverifikasi parsing LUT `.cube` berukuran kecil dan konversi RGBA16F.
    #[test]
    fn parse_small() {
        let mut s = String::from("TITLE \"t\"\nLUT_3D_SIZE 2\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    s += &format!("{r} {g} {b}\n");
                }
            }
        }
        let l = parse_cube(&s).unwrap();
        assert_eq!(l.size, 2);
        assert_eq!(l.data[1], [1.0, 0.0, 0.0]);
        assert_eq!(l.to_rgba16f().len(), 8 * 8);
    }
}
