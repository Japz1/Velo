use std::sync::Arc;

/// Tata letak piksel frame video yang sudah didekode untuk diunggah ke GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
    /// Bidang Y + bidang UV berselang, 8-bit (NV12).
    Nv12,
    /// Bidang Y + bidang UV berselang, 16-bit rata MSB (P010/P016).
    P010,
    /// Tiga bidang, 8-bit, 4:2:0.
    Yuv420p,
    /// Tiga bidang, 16-bit little endian, 10-bit rata LSB (yuv420p10le).
    Yuv420p10,
}

impl PixelLayout {
    /// Mengembalikan `true` jika tata letak piksel menggunakan komponen 16-bit.
    pub fn is_16bit(self) -> bool {
        matches!(self, PixelLayout::P010 | PixelLayout::Yuv420p10)
    }
    /// Mengembalikan jumlah bidang (plane) pada tata letak piksel ini.
    pub fn plane_count(self) -> usize {
        match self {
            PixelLayout::Nv12 | PixelLayout::P010 => 2,
            _ => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorMatrix {
    Bt601,
    #[default]
    Bt709,
    Bt2020,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Transfer {
    #[default]
    Sdr,
    Pq,
    Hlg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ColorInfo {
    pub matrix: ColorMatrix,
    pub full_range: bool,
    pub transfer: Transfer,
    /// Warna primer menggunakan BT.2020 (perlu konversi ke BT.709 untuk tampilan).
    pub bt2020_primaries: bool,
}

impl ColorInfo {
    /// Mengembalikan `true` jika fungsi transfer memakai HDR (PQ atau HLG).
    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer, Transfer::Pq | Transfer::Hlg)
    }
}

#[derive(Clone, Debug)]
pub struct Plane {
    pub data: Vec<u8>,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

/// Tekstur bidang GPU bersama D3D11 -> DX12 tanpa salin + sinkronisasi fence bersama.
/// `owner` menjaga handle Windows NT tetap hidup hingga renderer melepasnya.
#[derive(Clone, Debug)]
pub struct GpuSharedPlanes {
    pub generation: u64,
    pub slot: usize,
    pub y_handle: usize,
    pub uv_handle: usize,
    pub fence_handle: usize,
    pub fence_value: u64,
    pub owner: Arc<dyn std::any::Any + Send + Sync>,
}

/// Gambar hasil dekode yang siap diunggah ke GPU atau disampel langsung DX12 tanpa salin.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub serial: u64,
    pub pts: f64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub layout: PixelLayout,
    pub color: ColorInfo,
    pub planes: Vec<Plane>,
    pub gpu_planes: Option<GpuSharedPlanes>,
    pub hw_decoded: bool,
    /// Rasio aspek piksel (sampel); 1.0 untuk piksel persegi.
    pub sample_aspect: f32,
}

impl VideoFrame {
    /// Mengembalikan rasio aspek tampilan (lebar / tinggi) termasuk piksel anamorfik.
    pub fn display_aspect(&self) -> f32 {
        self.width as f32 * self.sample_aspect / self.height.max(1) as f32
    }

    /// Mengembalikan total ukuran byte dari seluruh bidang frame.
    pub fn byte_size(&self) -> usize {
        self.planes.iter().map(|p| p.data.len()).sum()
    }
}

/// PCM f32 berselang pada laju dan jumlah kanal perangkat keluaran.
#[derive(Clone, Debug)]
pub struct AudioChunk {
    pub serial: u64,
    pub pts: f64,
    pub samples: Vec<f32>,
}

/// Pesan yang mengalir dari dekoder ke thread render atau audio.
#[derive(Debug)]
pub enum VideoMsg {
    Frame(VideoFrame),
    Eof(u64),
}

#[derive(Debug)]
pub enum AudioMsg {
    Chunk(AudioChunk),
    Eof(u64),
}

#[derive(Clone, Debug)]
pub struct Chapter {
    pub title: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub index: usize,
    pub kind: StreamKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
}

/// Informasi statis mengenai file media yang dibuka.
#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub path: String,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub audio_codec: String,
    pub container: String,
    pub chapters: Vec<Chapter>,
    pub streams: Vec<StreamInfo>,
    pub has_video: bool,
    pub has_audio: bool,
    pub rotation_hint: i32,
}

pub type SharedMediaInfo = Arc<std::sync::RwLock<MediaInfo>>;
