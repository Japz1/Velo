use std::sync::Arc;

/// Pixel layout of a decoded video frame as uploaded to the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
    /// Y plane + interleaved UV plane, 8-bit (NV12).
    Nv12,
    /// Y plane + interleaved UV plane, 16-bit MSB-aligned (P010/P016).
    P010,
    /// Three planes, 8-bit, 4:2:0.
    Yuv420p,
    /// Three planes, 16-bit little endian, LSB-aligned 10-bit (yuv420p10le).
    Yuv420p10,
}

impl PixelLayout {
    pub fn is_16bit(self) -> bool {
        matches!(self, PixelLayout::P010 | PixelLayout::Yuv420p10)
    }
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
    /// Primaries are BT.2020 (need conversion to BT.709 for display).
    pub bt2020_primaries: bool,
}

impl ColorInfo {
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

/// Zero-copy D3D11 -> DX12 shared GPU plane textures + shared fence sync.
/// `owner` keeps the underlying Windows NT handles alive until the renderer drops them.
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

/// A decoded picture ready for GPU upload or direct zero-copy DX12 sampling.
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
    /// Pixel (sample) aspect ratio; 1.0 for square pixels.
    pub sample_aspect: f32,
}

impl VideoFrame {
    /// Display aspect ratio (width / height) including anamorphic pixels.
    pub fn display_aspect(&self) -> f32 {
        self.width as f32 * self.sample_aspect / self.height.max(1) as f32
    }

    pub fn byte_size(&self) -> usize {
        self.planes.iter().map(|p| p.data.len()).sum()
    }
}

/// Interleaved f32 PCM at the output device rate and channel count.
#[derive(Clone, Debug)]
pub struct AudioChunk {
    pub serial: u64,
    pub pts: f64,
    pub samples: Vec<f32>,
}

/// Messages flowing from the decoders to the render / audio threads.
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

/// Static information about an opened media file.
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
