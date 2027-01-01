//! Renderer GPU: wgpu di atas DirectX 12, pipeline WGSL multi-pass dengan
//! impor shared-handle D3D11 zero-copy, alokasi pass/VRAM color-grading secara lazy,
//! dan jalur cepat perseptual SDR.

pub mod lut;

use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};
use player_core::{
    ColorInfo, ColorMatrix, GpuSharedPlanes, PixelLayout, Transfer, Transform, VideoFrame,
};
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Graphics::Direct3D12::{ID3D12Fence, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

const COLOR_LIB: &str = include_str!("../../../shaders/hdr_tonemap.wgsl");
const YUV_SRC: &str = include_str!("../../../shaders/yuv_to_rgb.wgsl");
const GRADE_SRC: &str = include_str!("../../../shaders/color_grade.wgsl");
const OUT_SRC: &str = include_str!("../../../shaders/upscale_cas.wgsl");

const INTERMEDIATE: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scaler {
    Bilinear,
    Lanczos,
    Cas,
}

impl Scaler {
    /// Mem-parsing nama scaler dari string konfigurasi.
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "bilinear" | "linear" => Scaler::Bilinear,
            "cas" | "fsr" | "fsr-cas" => Scaler::Cas,
            _ => Scaler::Lanczos,
        }
    }
    /// Mengembalikan nama string kanonik untuk scaler ini.
    pub fn name(self) -> &'static str {
        match self {
            Scaler::Bilinear => "bilinear",
            Scaler::Lanczos => "lanczos",
            Scaler::Cas => "cas",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToneMap {
    Clip,
    Aces,
    Reinhard,
}

impl ToneMap {
    /// Mem-parsing nama mode tone-mapping dari string konfigurasi.
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "reinhard" => ToneMap::Reinhard,
            "clip" | "none" => ToneMap::Clip,
            _ => ToneMap::Aces,
        }
    }
    /// Mengembalikan nama string kanonik untuk mode tone-mapping ini.
    pub fn name(self) -> &'static str {
        match self {
            ToneMap::Clip => "clip",
            ToneMap::Aces => "aces",
            ToneMap::Reinhard => "reinhard",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PictureSettings {
    pub scaler: Scaler,
    pub sharpness: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub tonemap: ToneMap,
    pub peak_nits: f32,
    pub sdr_white_nits: f32,
    pub transform: Transform,
    pub zoom: f32,
}

impl Default for PictureSettings {
    /// Membuat pengaturan gambar bawaan untuk pemutaran video.
    fn default() -> Self {
        Self {
            scaler: Scaler::Lanczos,
            sharpness: 0.25,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            tonemap: ToneMap::Aces,
            peak_nits: 1000.0,
            sdr_white_nits: 203.0,
            transform: Transform::default(),
            zoom: 1.0,
        }
    }
}

impl PictureSettings {
    /// Mengembalikan `true` jika parameter color grading berada pada nilai netral.
    pub fn grade_is_identity(&self) -> bool {
        self.brightness.abs() < 1e-4
            && (self.contrast - 1.0).abs() < 1e-4
            && (self.saturation - 1.0).abs() < 1e-4
            && (self.gamma - 1.0).abs() < 1e-4
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct YuvParams {
    row0: [f32; 4],
    row1: [f32; 4],
    row2: [f32; 4],
    offset: [f32; 4],
    layout: u32,
    transfer: u32,
    bt2020: u32,
    bit_scale: f32,
    misc: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GradeParams {
    brightness: f32,
    contrast: f32,
    saturation: f32,
    gamma: f32,
    lut_enabled: u32,
    lut_size: f32,
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct OutParams {
    uv_m: [f32; 4],
    uv_o: [f32; 4],
    src_size: [f32; 2],
    sharpness: f32,
    scaler: u32,
    tonemap: u32,
    output_hdr: u32,
    content_hdr: u32,
    white: f32,
    sdr_white: f32,
    srgb_fast: u32,
    _pad: [f32; 2],
}

/// Target color-grading yang dialokasikan secara lazy (`view_b` + bind group).
/// Dilewati saat pemutaran normal untuk menghemat ~66 MB VRAM pada video 4K.
struct GradeTargets {
    grade_bg: wgpu::BindGroup,
    out_bg_b: wgpu::BindGroup,
    view_b: wgpu::TextureView,
}

/// Penjaga satu kali agar kegagalan impor zero-copy hanya dilaporkan sekali, bukan tiap frame.
static ZC_IMPORT_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct VideoTargets {
    width: u32,
    height: u32,
    layout: PixelLayout,
    planes: Vec<wgpu::Texture>,
    yuv_bg: wgpu::BindGroup,
    out_bg_a: wgpu::BindGroup,
    view_a: wgpu::TextureView,
    grade: Option<GradeTargets>,
}

struct ZeroCopySlot {
    _tex_y: wgpu::Texture,
    _tex_uv: wgpu::Texture,
    yuv_bg: wgpu::BindGroup,
}

struct ZeroCopyImport {
    generation: u64,
    fence: ID3D12Fence,
    slots: Vec<Option<ZeroCopySlot>>,
    active_slot: Option<usize>,
    _owner: std::sync::Arc<dyn std::any::Any + Send + Sync>,
}

pub struct Renderer {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub adapter_info: wgpu::AdapterInfo,
    pub dxgi_adapter_index: Option<u32>,
    pub hdr_output: bool,
    pub supports_hdr_swapchain: bool,
    sdr_format: wgpu::TextureFormat,
    pub supports_16bit: bool,
    pub settings: PictureSettings,
    yuv_pipeline: wgpu::RenderPipeline,
    /// Dikompilasi secara lazy saat aktivasi color grade / LUT 3D pertama untuk mempercepat startup.
    grade_pipeline: Option<wgpu::RenderPipeline>,
    out_pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    yuv_ub: wgpu::Buffer,
    grade_ub: wgpu::Buffer,
    out_ub: wgpu::Buffer,
    lut_view: Option<wgpu::TextureView>,
    lut_size: u32,
    lut_enabled: bool,
    targets: Option<VideoTargets>,
    zc_import: Option<ZeroCopyImport>,
    frame_color: ColorInfo,
    frame_layout: PixelLayout,
    frame_aspect: f32,
    last_srgb_fast: bool,
    dirty: bool,
    last_settings: Option<PictureSettings>,
}

impl Renderer {
    /// Menginisialisasi renderer wgpu berbasis DirectX 12, surface swapchain, dan pipeline shader awal.
    pub async fn new(
        target: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
        want_hdr: bool,
    ) -> Result<Self> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..Default::default()
        });
        let surface = instance.create_surface(target).context("create surface")?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .context("no DX12 adapter")?;
        let adapter_info = adapter.get_info();
        let supports_16bit = adapter
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        let mut features = wgpu::Features::empty();
        if supports_16bit {
            features |= wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("player-device"),
                required_features: features,
                required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            })
            .await
            .context("request device")?;

        let dxgi_adapter_index = find_dxgi_adapter_index(&device);

        let caps = surface.get_capabilities(&adapter);
        let supports_hdr_swapchain = caps.formats.contains(&wgpu::TextureFormat::Rgba16Float);
        let sdr_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| matches!(f, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm))
            .unwrap_or(caps.formats[0]);
        let hdr_output = want_hdr && supports_hdr_swapchain;
        let format = if hdr_output {
            wgpu::TextureFormat::Rgba16Float
        } else {
            sdr_format
        };
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&device, &config);
        log::info!(
            "wgpu: {} ({:?}, dxgi={:?}), swapchain {:?} {:?}, 16-bit norm: {supports_16bit}",
            adapter_info.name,
            adapter_info.backend,
            dxgi_adapter_index,
            format,
            present_mode
        );

        // Kompilasi hanya 2 shader startup yang aktif; `color_grade` dikompilasi secara lazy sesuai kebutuhan.
        let yuv_pipeline = build_pipeline(&device, "yuv_to_rgb", YUV_SRC, INTERMEDIATE);
        let out_pipeline = build_pipeline(&device, "upscale_cas", OUT_SRC, format);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear-clamp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let ub = |label: &str, size: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let yuv_ub = ub("yuv-params", std::mem::size_of::<YuvParams>());
        let grade_ub = ub("grade-params", std::mem::size_of::<GradeParams>());
        let out_ub = ub("out-params", std::mem::size_of::<OutParams>());

        Ok(Self {
            device,
            queue,
            surface,
            config,
            adapter_info,
            dxgi_adapter_index,
            hdr_output,
            supports_hdr_swapchain,
            sdr_format,
            supports_16bit,
            settings: PictureSettings::default(),
            yuv_pipeline,
            grade_pipeline: None,
            out_pipeline,
            sampler,
            yuv_ub,
            grade_ub,
            out_ub,
            lut_view: None,
            lut_size: 2,
            lut_enabled: false,
            targets: None,
            zc_import: None,
            frame_color: Default::default(),
            frame_layout: PixelLayout::Nv12,
            frame_aspect: 16.0 / 9.0,
            last_srgb_fast: false,
            dirty: false,
            last_settings: None,
        })
    }

    /// Mengembalikan format tekstur swapchain yang sedang aktif.
    pub fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    /// Mengaktifkan atau menonaktifkan output HDR pada swapchain jika didukung perangkat keras.
    pub fn set_hdr_output(&mut self, want_hdr: bool) -> bool {
        let next_hdr = want_hdr && self.supports_hdr_swapchain;
        if next_hdr == self.hdr_output {
            return false;
        }
        self.hdr_output = next_hdr;
        let fmt = if next_hdr {
            wgpu::TextureFormat::Rgba16Float
        } else {
            self.sdr_format
        };
        self.config.format = fmt;
        self.surface.configure(&self.device, &self.config);
        self.out_pipeline = build_pipeline(&self.device, "upscale_cas", OUT_SRC, fmt);
        if let Some(t) = &self.targets {
            let (w, h, layout) = (t.width, t.height, t.layout);
            self.targets = None;
            self.ensure_targets(w, h, layout);
        }
        self.dirty = true;
        true
    }

    /// Mengubah ukuran konfigurasi swapchain saat ukuran jendela berubah.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// Mengonfigurasi ulang surface swapchain dengan pengaturan saat ini.
    pub fn reconfigure(&self) {
        self.surface.configure(&self.device, &self.config);
    }

    /// Mengembalikan `true` jika sudah ada frame video yang diunggah ke GPU.
    pub fn has_video(&self) -> bool {
        self.targets.is_some()
    }

    /// Menghapus target video dan cache impor zero-copy saat pemutaran dihentikan.
    pub fn clear_video(&mut self) {
        self.targets = None;
        self.zc_import = None;
    }

    /// Memuat file LUT 3D `.cube` ke tekstur GPU atau menonaktifkan LUT jika `path` kosong.
    pub fn set_lut(&mut self, path: Option<&std::path::Path>) -> Result<()> {
        match path {
            None => self.lut_enabled = false,
            Some(p) => {
                let src =
                    std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
                let l = lut::parse_cube(&src)?;
                self.lut_view = Some(create_lut_texture(&self.device, &self.queue, &l));
                self.lut_size = l.size;
                self.lut_enabled = true;
                if let Some(t) = &mut self.targets {
                    t.grade = None;
                }
            }
        }
        self.write_grade_params();
        self.dirty = true;
        Ok(())
    }

    /// Mengembalikan `true` jika LUT 3D sedang aktif.
    pub fn lut_enabled(&self) -> bool {
        self.lut_enabled
    }

    /// Menulis parameter color grading dan status LUT ke uniform buffer GPU.
    fn write_grade_params(&self) {
        let s = &self.settings;
        let p = GradeParams {
            brightness: s.brightness,
            contrast: s.contrast,
            saturation: s.saturation,
            gamma: s.gamma,
            lut_enabled: self.lut_enabled as u32,
            lut_size: self.lut_size as f32,
            _pad: [0.0; 2],
        };
        self.queue.write_buffer(&self.grade_ub, 0, bytemuck::bytes_of(&p));
    }

    /// Menentukan format tekstur wgpu yang sesuai untuk plane dan layout piksel tertentu.
    fn plane_format(&self, layout: PixelLayout, plane: usize) -> wgpu::TextureFormat {
        use wgpu::TextureFormat as F;
        match (layout, plane) {
            (PixelLayout::Nv12, 0) | (PixelLayout::Yuv420p, _) => F::R8Unorm,
            (PixelLayout::Nv12, _) => F::Rg8Unorm,
            (PixelLayout::P010, 0) | (PixelLayout::Yuv420p10, _) => F::R16Unorm,
            (PixelLayout::P010, _) => F::Rg16Unorm,
        }
    }

    /// Memastikan tekstur target video dan bind group tersedia sesuai dimensi dan layout frame.
    fn ensure_targets(&mut self, w: u32, h: u32, layout: PixelLayout) {
        if let Some(t) = &self.targets {
            if t.width == w && t.height == h && t.layout == layout {
                return;
            }
        }
        let dev = &self.device;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let mut planes = Vec::new();
        for i in 0..layout.plane_count() {
            let (pw, ph) = if i == 0 { (w, h) } else { (cw, ch) };
            planes.push(dev.create_texture(&wgpu::TextureDescriptor {
                label: Some("yuv-plane"),
                size: wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.plane_format(layout, i),
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            }));
        }
        let views: Vec<wgpu::TextureView> =
            planes.iter().map(|t| t.create_view(&Default::default())).collect();
        let v_view = if views.len() > 2 { &views[2] } else { &views[1] };

        let view_a = dev
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("rgb-a"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: INTERMEDIATE,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());

        let yuv_bg = dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-bg"),
            layout: &self.yuv_pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(v_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.yuv_ub.as_entire_binding(),
                },
            ],
        });
        let out_bg_a = dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("out-bg-a"),
            layout: &self.out_pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view_a),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.out_ub.as_entire_binding(),
                },
            ],
        });
        self.targets = Some(VideoTargets {
            width: w,
            height: h,
            layout,
            planes,
            yuv_bg,
            out_bg_a,
            view_a,
            grade: None,
        });
    }

    /// Mengalokasikan target dan pipeline color grading secara lazy saat dibutuhkan.
    fn ensure_grade_targets(&mut self) {
        if self.grade_pipeline.is_none() {
            self.grade_pipeline =
                Some(build_pipeline(&self.device, "color_grade", GRADE_SRC, INTERMEDIATE));
        }
        if self.lut_view.is_none() {
            self.lut_view =
                Some(create_lut_texture(&self.device, &self.queue, &lut::Lut3d::identity(2)));
        }
        let Some(t) = &mut self.targets else { return };
        if t.grade.is_some() {
            return;
        }
        let gp = self.grade_pipeline.as_ref().unwrap();
        let lut_view = self.lut_view.as_ref().unwrap();
        let view_b = self
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("rgb-b"),
                size: wgpu::Extent3d { width: t.width, height: t.height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: INTERMEDIATE,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let grade_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("grade-bg"),
            layout: &gp.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&t.view_a),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(lut_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.grade_ub.as_entire_binding(),
                },
            ],
        });
        let out_bg_b = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("out-bg-b"),
            layout: &self.out_pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view_b),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.out_ub.as_entire_binding(),
                },
            ],
        });
        t.grade = Some(GradeTargets { grade_bg, out_bg_b, view_b });
    }

    /// Mengimpor tekstur D3D11 shared-handle secara zero-copy ke wgpu tanpa menyalin ke CPU.
    fn import_zero_copy(&mut self, f: &VideoFrame, gp: &GpuSharedPlanes) -> bool {
        let need_new_gen = self
            .zc_import
            .as_ref()
            .map(|z| z.generation != gp.generation)
            .unwrap_or(true);
        if need_new_gen {
            let fence: Option<ID3D12Fence> = unsafe {
                self.device.as_hal::<wgpu::hal::api::Dx12, _, _>(|hal_dev| {
                    let raw_dev = hal_dev?.raw_device();
                    let mut f_out: Option<ID3D12Fence> = None;
                    raw_dev
                        .OpenSharedHandle(HANDLE(gp.fence_handle as *mut _), &mut f_out)
                        .ok()?;
                    f_out
                })
            };
            let Some(fence) = fence else {
                if !ZC_IMPORT_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!("zero-copy: OpenSharedHandle(fence) failed, using CPU staging fallback");
                }
                return false;
            };
            log::info!("zero-copy: imported D3D11 shared fence/textures (generation {})", gp.generation);
            self.zc_import = Some(ZeroCopyImport {
                generation: gp.generation,
                fence,
                slots: Vec::new(),
                active_slot: None,
                _owner: gp.owner.clone(),
            });
        }

        let y_fmt = self.plane_format(f.layout, 0);
        let uv_fmt = self.plane_format(f.layout, 1);

        let zc = self.zc_import.as_mut().unwrap();
        if zc.slots.len() <= gp.slot {
            zc.slots.resize_with(gp.slot + 1, || None);
        }
        if zc.slots[gp.slot].is_none() {
            let opened: Option<(ID3D12Resource, ID3D12Resource)> = unsafe {
                self.device.as_hal::<wgpu::hal::api::Dx12, _, _>(|hal_dev| {
                    let raw_dev = hal_dev?.raw_device();
                    let mut ry: Option<ID3D12Resource> = None;
                    let mut ruv: Option<ID3D12Resource> = None;
                    raw_dev.OpenSharedHandle(HANDLE(gp.y_handle as *mut _), &mut ry).ok()?;
                    raw_dev.OpenSharedHandle(HANDLE(gp.uv_handle as *mut _), &mut ruv).ok()?;
                    Some((ry?, ruv?))
                })
            };
            let Some((res_y, res_uv)) = opened else {
                if !ZC_IMPORT_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!("zero-copy: OpenSharedHandle(planar texture) failed, using CPU staging fallback");
                }
                return false;
            };

            let wrap = |res: ID3D12Resource, w: u32, h: u32, fmt: wgpu::TextureFormat| unsafe {
                let size = wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 };
                let hal_tex = wgpu::hal::dx12::Device::texture_from_raw(
                    res,
                    fmt,
                    wgpu::TextureDimension::D2,
                    size,
                    1,
                    1,
                );
                self.device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                    hal_tex,
                    &wgpu::TextureDescriptor {
                        label: Some("zc-shared-plane"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: fmt,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                )
            };

            let tex_y = wrap(res_y, f.width, f.height, y_fmt);
            let tex_uv = wrap(res_uv, f.width.div_ceil(2), f.height.div_ceil(2), uv_fmt);
            let vy = tex_y.create_view(&Default::default());
            let vuv = tex_uv.create_view(&Default::default());
            let yuv_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("zc-yuv-bg"),
                layout: &self.yuv_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&vy),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&vuv),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&vuv),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: self.yuv_ub.as_entire_binding(),
                    },
                ],
            });
            zc.slots[gp.slot] = Some(ZeroCopySlot { _tex_y: tex_y, _tex_uv: tex_uv, yuv_bg });
        }

        // Antrekan tunggu di sisi GPU pada nilai fence bersama D3D11 (tanpa memblokir CPU).
        let fence_clone = zc.fence.clone();
        let fence_val = gp.fence_value;
        unsafe {
            self.device.as_hal::<wgpu::hal::api::Dx12, _, _>(|hal_dev| {
                if let Some(d) = hal_dev {
                    let _ = d.raw_queue().Wait(&fence_clone, fence_val);
                }
            });
        }
        zc.active_slot = Some(gp.slot);
        true
    }

    /// Mengunggah frame video ke GPU melalui jalur zero-copy atau salinan buffer CPU.
    pub fn upload(&mut self, f: &VideoFrame) {
        self.ensure_targets(f.width, f.height, f.layout);

        let used_zc = if let Some(gp) = &f.gpu_planes {
            self.import_zero_copy(f, gp)
        } else {
            false
        };

        if !used_zc {
            if let Some(zc) = &mut self.zc_import {
                zc.active_slot = None;
            }
            let Some(t) = &self.targets else { return };
            let bpp = if f.layout.is_16bit() { 2 } else { 1 };
            for (i, (plane, tex)) in f.planes.iter().zip(&t.planes).enumerate() {
                let comps = if i == 1 && f.layout.plane_count() == 2 { 2 } else { 1 };
                let size = tex.size();
                let row = size.width as usize * comps * bpp;
                if plane.stride < row
                    || plane.data.len() < plane.stride * (size.height as usize - 1) + row
                {
                    log::warn!("plane {i} too small, skipping upload");
                    continue;
                }
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &plane.data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(plane.stride as u32),
                        rows_per_image: Some(size.height),
                    },
                    size,
                );
            }
        }

        self.frame_color = f.color;
        self.frame_layout = f.layout;
        self.frame_aspect = f.display_aspect();
        self.write_yuv_params(self.last_srgb_fast);
        self.dirty = true;
    }

    /// Menulis matriks konversi warna YUV dan parameter transfer ke uniform buffer GPU.
    fn write_yuv_params(&self, srgb_fast: bool) {
        let c = self.frame_color;
        let layout = self.frame_layout;
        let (kr, kb) = match c.matrix {
            ColorMatrix::Bt601 => (0.299f32, 0.114f32),
            ColorMatrix::Bt709 => (0.2126, 0.0722),
            ColorMatrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        let ten = layout.is_16bit();
        let (y_off, c_off, ys, cs) = match (c.full_range, ten) {
            (true, false) => (0.0, 128.0 / 255.0, 1.0, 1.0),
            (true, true) => (0.0, 512.0 / 1023.0, 1.0, 1.0),
            (false, false) => (16.0 / 255.0, 128.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0),
            (false, true) => (64.0 / 1023.0, 512.0 / 1023.0, 1023.0 / 876.0, 1023.0 / 896.0),
        };
        let transfer = match c.transfer {
            Transfer::Sdr if srgb_fast => 3,
            Transfer::Sdr => 0,
            Transfer::Pq => 1,
            Transfer::Hlg => 2,
        };
        let p = YuvParams {
            row0: [ys, 0.0, 2.0 * (1.0 - kr) * cs, 0.0],
            row1: [
                ys,
                -2.0 * kb * (1.0 - kb) / kg * cs,
                -2.0 * kr * (1.0 - kr) / kg * cs,
                0.0,
            ],
            row2: [ys, 2.0 * (1.0 - kb) * cs, 0.0, 0.0],
            offset: [y_off, c_off, c_off, 0.0],
            layout: (layout.plane_count() == 3) as u32,
            transfer,
            bt2020: c.bt2020_primaries as u32,
            bit_scale: if layout == PixelLayout::Yuv420p10 { 65535.0 / 1023.0 } else { 1.0 },
            misc: [self.settings.sdr_white_nits, self.settings.peak_nits, 0.0, 0.0],
        };
        self.queue.write_buffer(&self.yuv_ub, 0, bytemuck::bytes_of(&p));
    }

    /// Menghitung rasio aspek frame setelah memperhitungkan rotasi saat ini.
    pub fn rotated_aspect(&self) -> f32 {
        if self.settings.transform.is_portrait_swap() {
            1.0 / self.frame_aspect
        } else {
            self.frame_aspect
        }
    }

    /// Menghitung persegi panjang tampilan video agar pas di dalam area berukuran `area_w` x `area_h`.
    pub fn fit_rect(&self, area_w: f32, area_h: f32) -> (f32, f32, f32, f32) {
        let a = self.rotated_aspect().max(0.01);
        let (mut w, mut h) = (area_w, area_w / a);
        if h > area_h {
            h = area_h;
            w = area_h * a;
        }
        let w = w.round().max(1.0);
        let h = h.round().max(1.0);
        let z = self.settings.zoom.clamp(0.5, 4.0);
        // Untuk zoom < 1.0, kecilkan viewport agar tetap dalam batas swapchain tanpa artefak edge clamp.
        if z < 1.0 {
            let zw = (w * z).round().max(1.0);
            let zh = (h * z).round().max(1.0);
            return (((area_w - zw) / 2.0).floor(), ((area_h - zh) / 2.0).floor(), zw, zh);
        }
        (((area_w - w) / 2.0).floor(), ((area_h - h) / 2.0).floor(), w, h)
    }

    /// Menghitung matriks dan offset UV berdasarkan rotasi, flip, dan zoom gambar.
    fn uv_transform(&self) -> ([f32; 4], [f32; 4]) {
        let t = self.settings.transform;
        let (fx, fy) = (if t.flip_h { -1.0 } else { 1.0 }, if t.flip_v { -1.0 } else { 1.0 });
        let (ox, oy) = (if t.flip_h { 1.0 } else { 0.0 }, if t.flip_v { 1.0 } else { 0.0 });
        let (m, o): ([f32; 4], [f32; 2]) = match t.rotation {
            90 => ([0.0, fy, -fx, 0.0], [oy, 1.0 - ox]),
            180 => ([-fx, 0.0, 0.0, -fy], [1.0 - ox, 1.0 - oy]),
            270 => ([0.0, -fy, fx, 0.0], [1.0 - oy, ox]),
            _ => ([fx, 0.0, 0.0, fy], [ox, oy]),
        };
        let z = self.settings.zoom.clamp(0.5, 4.0).max(1.0);
        let inv = 1.0 / z;
        let shift = 0.5 - 0.5 * inv;
        let zm = [m[0] * inv, m[1] * inv, m[2] * inv, m[3] * inv];
        let zo = [
            o[0] + (m[0] + m[1]) * shift,
            o[1] + (m[2] + m[3]) * shift,
            0.0,
            0.0,
        ];
        (zm, zo)
    }

    /// Merekam seluruh pass render video (YUV, color grade opsional, dan upscale/output) ke command encoder.
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: (f32, f32, f32, f32),
        clear: [f32; 4],
    ) {
        if self.last_settings.as_ref() != Some(&self.settings) {
            self.write_grade_params();
            self.last_settings = Some(self.settings.clone());
            self.dirty = true;
        }
        let use_grade = self.lut_enabled || !self.settings.grade_is_identity();
        if use_grade {
            self.ensure_grade_targets();
        }

        // Tentukan scaler & jalur cepat SDR (melewati 2x pow sRGB<->Linear saat SDR + bilinear + tanpa grade).
        let (scaler_code, srgb_fast) = if let Some(t) = &self.targets {
            let s = &self.settings;
            let (src_w, src_h) = if s.transform.is_portrait_swap() {
                (t.height as f32, t.width as f32)
            } else {
                (t.width as f32, t.height as f32)
            };
            let upscaling = viewport.2 > src_w + 1.0 || viewport.3 > src_h + 1.0;
            let code = match s.scaler {
                Scaler::Bilinear => 0,
                Scaler::Lanczos => if upscaling { 1 } else { 0 },
                Scaler::Cas => 2,
            };
            let fast = !use_grade
                && !self.hdr_output
                && !self.frame_color.is_hdr()
                && !self.frame_color.bt2020_primaries
                && code == 0;
            (code, fast)
        } else {
            (0, false)
        };

        if srgb_fast != self.last_srgb_fast {
            self.last_srgb_fast = srgb_fast;
            self.write_yuv_params(srgb_fast);
            self.dirty = true;
        }

        if let Some(t) = &self.targets {
            if self.dirty {
                let zc_bg = self
                    .zc_import
                    .as_ref()
                    .and_then(|z| z.active_slot.and_then(|i| z.slots.get(i)?.as_ref()))
                    .map(|s| &s.yuv_bg);
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("yuv_to_rgb"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &t.view_a,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        ..Default::default()
                    });
                    pass.set_pipeline(&self.yuv_pipeline);
                    pass.set_bind_group(0, zc_bg.unwrap_or(&t.yuv_bg), &[]);
                    pass.draw(0..3, 0..1);
                }
                if use_grade {
                    if let (Some(gp), Some(gt)) = (&self.grade_pipeline, &t.grade) {
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("color_grade"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &gt.view_b,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            ..Default::default()
                        });
                        pass.set_pipeline(gp);
                        pass.set_bind_group(0, &gt.grade_bg, &[]);
                        pass.draw(0..3, 0..1);
                    }
                }
                self.dirty = false;
            }

            let s = &self.settings;
            let (uv_m, uv_o) = self.uv_transform();
            let p = OutParams {
                uv_m,
                uv_o,
                src_size: [t.width as f32, t.height as f32],
                sharpness: if s.scaler == Scaler::Cas { s.sharpness.max(0.05) } else { 0.0 },
                scaler: scaler_code,
                tonemap: match s.tonemap {
                    ToneMap::Clip => 0,
                    ToneMap::Aces => 1,
                    ToneMap::Reinhard => 2,
                },
                output_hdr: self.hdr_output as u32,
                content_hdr: self.frame_color.is_hdr() as u32,
                white: (s.peak_nits / s.sdr_white_nits).max(1.0),
                sdr_white: s.sdr_white_nits,
                srgb_fast: srgb_fast as u32,
                _pad: [0.0; 2],
            };
            self.queue.write_buffer(&self.out_ub, 0, bytemuck::bytes_of(&p));
        }

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("upscale_cas"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: clear[0] as f64,
                        g: clear[1] as f64,
                        b: clear[2] as f64,
                        a: clear[3] as f64,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        if let Some(t) = &self.targets {
            let (x, y, w, h) = viewport;
            let max_w = self.config.width as f32;
            let max_h = self.config.height as f32;
            let x = x.clamp(0.0, max_w - 1.0);
            let y = y.clamp(0.0, max_h - 1.0);
            let w = w.min(max_w - x).max(1.0);
            let h = h.min(max_h - y).max(1.0);
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_pipeline(&self.out_pipeline);
            let bg = if use_grade {
                t.grade.as_ref().map(|g| &g.out_bg_b).unwrap_or(&t.out_bg_a)
            } else {
                &t.out_bg_a
            };
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Membangun render pipeline WGSL dengan layout bind group dan format target yang ditentukan.
fn build_pipeline(
    device: &wgpu::Device,
    label: &str,
    src: &str,
    fmt: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(format!("{COLOR_LIB}\n{src}").into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: None,
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: fmt,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

/// Mencari indeks adapter DXGI yang cocok dengan LUID perangkat Direct3D 12 aktif.
fn find_dxgi_adapter_index(device: &wgpu::Device) -> Option<u32> {
    let luid: LUID = unsafe {
        device.as_hal::<wgpu::hal::api::Dx12, _, _>(|hal_dev| {
            Some(hal_dev?.raw_device().GetAdapterLuid())
        })?
    };
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            if let Ok(desc) = adapter.GetDesc1() {
                if desc.AdapterLuid.LowPart == luid.LowPart
                    && desc.AdapterLuid.HighPart == luid.HighPart
                {
                    return Some(idx);
                }
            }
            idx += 1;
        }
        None
    }
}

/// Membuat tekstur 3D RGBA16F pada GPU dan mengunggah data LUT ke dalamnya.
fn create_lut_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    l: &lut::Lut3d,
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: l.size,
        height: l.size,
        depth_or_array_layers: l.size,
    };
    let tex3d = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("lut3d"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex3d,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &l.to_rgba16f(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(l.size * 8),
            rows_per_image: Some(l.size),
        },
        size,
    );
    tex3d.create_view(&Default::default())
}
