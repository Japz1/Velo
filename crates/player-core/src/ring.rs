use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Buffer cincin PCM Single-Producer Single-Consumer bebas-kunci dengan tabel jangkar PTS
/// bebas-mutex pada jalur panas untuk transisi segmen dan seek.
///
/// Kapasitas dibulatkan ke atas ke pangkat dua agar pembungkusan indeks memakai bitmask.
pub struct AudioRing {
    buf: Box<[UnsafeCell<f32>]>,
    mask: usize,
    /// Kursor tulis yang terus bertambah (dalam sampel `f32`).
    write_pos: AtomicUsize,
    /// Kursor baca yang terus bertambah (dalam sampel `f32`).
    read_pos: AtomicUsize,
    /// Nomor seri aliran yang saat ini diterima ke dalam cincin.
    serial: AtomicU64,
    /// PTS (bit f64) yang sesuai dengan `pts_sample_pos`.
    pts_bits: AtomicU64,
    pts_sample_pos: AtomicUsize,
    pts_dirty: AtomicBool,
    /// Nomor seri saat produsen menandai EOF.
    eof_serial: AtomicU64,
    /// Mengoordinasikan seek/reset langka terhadap push produsen yang sedang berjalan agar tetap aman memori
    /// meskipun thread dekoder lama selesai bersamaan dengan seek baru.
    write_gate: Mutex<()>,
}

// Keamanan: akses SPSC ke slot `buf` diurutkan oleh Acquire/Release pada `write_pos` dan `read_pos`;
// beberapa produsen (sesi lama yang menutup vs sesi baru) diserialkan melalui `write_gate`.
unsafe impl Sync for AudioRing {}
unsafe impl Send for AudioRing {}

impl AudioRing {
    /// Membuat `AudioRing` baru dengan kapasitas minimal `min_samples` yang dibulatkan ke pangkat dua.
    pub fn new(min_samples: usize) -> Self {
        let cap = min_samples.max(4096).next_power_of_two();
        let buf: Vec<UnsafeCell<f32>> = (0..cap).map(|_| UnsafeCell::new(0.0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            mask: cap - 1,
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
            serial: AtomicU64::new(0),
            pts_bits: AtomicU64::new(0f64.to_bits()),
            pts_sample_pos: AtomicUsize::new(0),
            pts_dirty: AtomicBool::new(false),
            eof_serial: AtomicU64::new(u64::MAX),
            write_gate: Mutex::new(()),
        }
    }

    /// Mengembalikan kapasitas total buffer cincin dalam jumlah sampel `f32`.
    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    /// Mengembalikan jumlah sampel `f32` yang tersedia untuk dibaca.
    pub fn available(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Membuang sampel di buffer dan memulai segmen pemutaran baru `new_serial`.
    /// Dipanggil pada thread kontrol saat seek atau membuka media.
    pub fn reset(&self, new_serial: u64) {
        let _g = self.write_gate.lock().unwrap();
        self.serial.store(new_serial, Ordering::Release);
        self.eof_serial.store(u64::MAX, Ordering::Release);
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
        self.pts_dirty.store(true, Ordering::Release);
    }

    /// Menandai akhir aliran (EOF) untuk `serial` jika masih relevan.
    pub fn mark_eof(&self, serial: u64) {
        if serial >= self.serial.load(Ordering::Acquire) {
            self.eof_serial.store(serial, Ordering::Release);
        }
    }

    /// Mengembalikan `true` jika EOF telah ditandai untuk `serial`.
    pub fn eof_for(&self, serial: u64) -> bool {
        self.eof_serial.load(Ordering::Acquire) == serial
    }

    /// Produsen: menulis sebanyak mungkin sampel dari `src` tanpa alokasi.
    /// Mengembalikan jumlah sampel `f32` yang ditulis, atau `None` jika `chunk_serial` kedaluwarsa.
    pub fn push(&self, chunk_serial: u64, pts: f64, src: &[f32]) -> Option<usize> {
        let _g = self.write_gate.lock().unwrap();
        if chunk_serial < self.serial.load(Ordering::Acquire) {
            return None;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = self.capacity().saturating_sub(used);
        if free == 0 {
            return Some(0);
        }
        // Catat jangkar PTS di awal segmen baru atau saat kosong.
        // Selalu konsumsi `pts_dirty` agar push kedua saat `used > 0` tidak menimpa jangkar.
        let dirty = self.pts_dirty.swap(false, Ordering::AcqRel);
        if used == 0 || dirty {
            self.pts_sample_pos.store(w, Ordering::Relaxed);
            self.pts_bits.store(pts.to_bits(), Ordering::Release);
        }
        let n = src.len().min(free);
        for (i, &sample) in src[..n].iter().enumerate() {
            let slot = (w.wrapping_add(i)) & self.mask;
            unsafe { *self.buf[slot].get() = sample };
        }
        self.write_pos.store(w.wrapping_add(n), Ordering::Release);
        Some(n)
    }

    /// Konsumen (thread audio real-time, bebas kunci dan bebas alokasi):
    /// Mengambil hingga `max_samples` ke `push_fn`, mengembalikan `(read_count, new_pts_anchor)`.
    pub fn pop_into(&self, max_samples: usize, mut push_fn: impl FnMut(f32)) -> (usize, Option<(u64, f64)>) {
        let expected_serial = self.serial.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        if avail == 0 {
            return (0, None);
        }
        let anchor_pos = self.pts_sample_pos.load(Ordering::Acquire);
        let anchor = if anchor_pos == r {
            Some((expected_serial, f64::from_bits(self.pts_bits.load(Ordering::Acquire))))
        } else {
            None
        };
        let n = avail.min(max_samples);
        for i in 0..n {
            let slot = (r.wrapping_add(i)) & self.mask;
            let sample = unsafe { *self.buf[slot].get() };
            push_fn(sample);
        }
        self.read_pos.store(r.wrapping_add(n), Ordering::Release);
        (n, anchor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_push_pop() {
        let ring = AudioRing::new(16);
        ring.reset(1);
        assert_eq!(ring.push(1, 3.5, &[0.25, -0.5, 0.75, 1.0]), Some(4));
        let mut out = Vec::new();
        let (n, anchor) = ring.pop_into(4, |s| out.push(s));
        assert_eq!(n, 4);
        assert_eq!(anchor, Some((1, 3.5)));
        assert_eq!(out, vec![0.25, -0.5, 0.75, 1.0]);
        // Stale serial rejected:
        ring.reset(2);
        assert_eq!(ring.push(1, 0.0, &[1.0]), None);
        // Pushing twice after reset(2) before popping must preserve the first push's PTS anchor.
        assert_eq!(ring.push(2, 30.0, &[0.1, 0.2]), Some(2));
        assert_eq!(ring.push(2, 30.5, &[0.3, 0.4]), Some(2));
        let mut out2 = Vec::new();
        let (n2, anchor2) = ring.pop_into(4, |s| out2.push(s));
        assert_eq!(n2, 4);
        assert_eq!(anchor2, Some((2, 30.0)));
        assert_eq!(out2, vec![0.1, 0.2, 0.3, 0.4]);
    }
}
