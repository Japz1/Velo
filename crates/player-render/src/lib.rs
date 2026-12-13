//! GPU renderer: wgpu on DirectX 12, multi-pass WGSL pipeline.
//!
//! Pass 1 `yuv_to_rgb`   : YUV planes -> linear RGB (Rgba16Float, video size)
//! Pass 2 `color_grade`  : brightness/contrast/saturation/gamma/3D LUT
//! Pass 3 `upscale_cas`  : rotate/flip, Lanczos/CAS scaling, HDR passthrough
//!                         or tone-mapping, into the swapchain viewport.

pub mod lut;

use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};
use player_core::{ColorMatrix, PixelLayout, Transfer, Transform, VideoFrame};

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
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "bilinear" | "linear" => Scaler::Bilinear,
            "cas" | "fsr" | "fsr-cas" => Scaler::Cas,
            _ => Scaler::Lanczos,
        }
    }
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
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "reinhard" => ToneMap::Reinhard,
            "clip" | "none" => ToneMap::Clip,
            _ => ToneMap::Aces,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            ToneMap::Clip => "clip",
            ToneMap::Aces => "aces",
            ToneMap::Reinhard => "reinhard",
        }
    }
}

/// User-adjustable picture settings.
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
}

impl Default for PictureSettings {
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
        }
    }
}

impl PictureSettings {
    fn grade_is_identity(&self) -> bool {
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
    _pad: [f32; 3],
}

struct VideoTargets {
    width: u32,
    height: u32,
    layout: PixelLayout,
    planes: Vec<wgpu::Texture>,
    yuv_bg: wgpu::BindGroup,
    grade_bg: wgpu::BindGroup,
    out_bg_a: wgpu::BindGroup,
    out_bg_b: wgpu::BindGroup,
    view_a: wgpu::TextureView,
    view_b: wgpu::TextureView,
}

pub struct Renderer {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub adapter_info: wgpu::AdapterInfo,
    pub hdr_output: bool,
    pub supports_16bit: bool,
    pub settings: PictureSettings,
    yuv_pipeline: wgpu::RenderPipeline,
    grade_pipeline: wgpu::RenderPipeline,
    out_pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    yuv_ub: wgpu::Buffer,
    grade_ub: wgpu::Buffer,
    out_ub: wgpu::Buffer,
    lut_view: wgpu::TextureView,
    lut_size: u32,
    lut_enabled: bool,
    targets: Option<VideoTargets>,
    frame_color: player_core::ColorInfo,
    frame_aspect: f32,
    dirty: bool,
    last_settings: Option<PictureSettings>,
}

impl Renderer {
    /// Create the DX12 device and swapchain. `want_hdr` selects an
    /// Rgba16Float (scRGB) swapchain when the adapter supports it.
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
        let supports_16bit = adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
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

        let caps = surface.get_capabilities(&adapter);
        let hdr_output = want_hdr && caps.formats.contains(&wgpu::TextureFormat::Rgba16Float);
        let format = if hdr_output {
            wgpu::TextureFormat::Rgba16Float
        } else {
            caps.formats
                .iter()
                .copied()
                .find(|f| matches!(f, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm))
                .unwrap_or(caps.formats[0])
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
            "wgpu: {} ({:?}), swapchain {:?} {:?}, 16-bit norm: {supports_16bit}",
            adapter_info.name,
            adapter_info.backend,
            format,
            present_mode
        );

        let make = |label: &str, src: &str, fmt: wgpu::TextureFormat| {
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
        };
        let yuv_pipeline = make("yuv_to_rgb", YUV_SRC, INTERMEDIATE);
        let grade_pipeline = make("color_grade", GRADE_SRC, INTERMEDIATE);
        let out_pipeline = make("upscale_cas", OUT_SRC, format);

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

        let r = Self {
            lut_view: create_lut_texture(&device, &queue, &lut::Lut3d::identity(2)),
            device,
            queue,
            surface,
            config,
            adapter_info,
            hdr_output,
            supports_16bit,
            settings: PictureSettings::default(),
            yuv_pipeline,
            grade_pipeline,
            out_pipeline,
            sampler,
            yuv_ub,
            grade_ub,
            out_ub,
            lut_size: 2,
            lut_enabled: false,
            targets: None,
            frame_color: Default::default(),
            frame_aspect: 16.0 / 9.0,
            dirty: false,
            last_settings: None,
        };
        r.write_grade_params();
        Ok(r)
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn reconfigure(&self) {
        self.surface.configure(&self.device, &self.config);
    }

    pub fn has_video(&self) -> bool {
        self.targets.is_some()
    }

    pub fn clear_video(&mut self) {
        self.targets = None;
    }

    /// Load a `.cube` LUT, or disable the LUT with `None`.
    pub fn set_lut(&mut self, path: Option<&std::path::Path>) -> Result<()> {
        match path {
            None => self.lut_enabled = false,
            Some(p) => {
                let src = std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
                let l = lut::parse_cube(&src)?;
                self.lut_view = create_lut_texture(&self.device, &self.queue, &l);
                self.lut_size = l.size;
                self.lut_enabled = true;
                // Bind groups reference the old LUT view.
                if let Some(t) = &self.targets {
                    let (w, h, layout) = (t.width, t.height, t.layout);
                    self.targets = None;
                    self.ensure_targets(w, h, layout);
                }
            }
        }
        self.write_grade_params();
        self.dirty = true;
        Ok(())
    }

    pub fn lut_enabled(&self) -> bool {
        self.lut_enabled
    }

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

    fn plane_format(&self, layout: PixelLayout, plane: usize) -> wgpu::TextureFormat {
        use wgpu::TextureFormat as F;
        match (layout, plane) {
            (PixelLayout::Nv12, 0) | (PixelLayout::Yuv420p, _) => F::R8Unorm,
            (PixelLayout::Nv12, _) => F::Rg8Unorm,
            (PixelLayout::P010, 0) | (PixelLayout::Yuv420p10, _) => F::R16Unorm,
            (PixelLayout::P010, _) => F::Rg16Unorm,
        }
    }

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
        let views: Vec<wgpu::TextureView> = planes.iter().map(|t| t.create_view(&Default::default())).collect();
        let v_view = if views.len() > 2 { &views[2] } else { &views[1] };

        let inter = |label| {
            dev.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: INTERMEDIATE,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default())
        };
        let view_a = inter("rgb-a");
        let view_b = inter("rgb-b");

        let yuv_bg = dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-bg"),
            layout: &self.yuv_pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&views[0]) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&views[1]) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(v_view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: self.yuv_ub.as_entire_binding() },
            ],
        });
        let grade_bg = dev.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("grade-bg"),
            layout: &self.grade_pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view_a) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&self.lut_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 3, resource: self.grade_ub.as_entire_binding() },
            ],
        });
        let out_bg = |view: &wgpu::TextureView| {
            dev.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("out-bg"),
                layout: &self.out_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: self.out_ub.as_entire_binding() },
                ],
            })
        };
        let out_bg_a = out_bg(&view_a);
        let out_bg_b = out_bg(&view_b);
        self.targets = Some(VideoTargets {
            width: w,
            height: h,
            layout,
            planes,
            yuv_bg,
            grade_bg,
            out_bg_a,
            out_bg_b,
            view_a,
            view_b,
        });
    }

    /// Upload a decoded frame into the plane textures.
    pub fn upload(&mut self, f: &VideoFrame) {
        self.ensure_targets(f.width, f.height, f.layout);
        let Some(t) = &self.targets else { return };
        let bpp = if f.layout.is_16bit() { 2 } else { 1 };
        for (i, (plane, tex)) in f.planes.iter().zip(&t.planes).enumerate() {
            let comps = if i == 1 && f.layout.plane_count() == 2 { 2 } else { 1 };
            let size = tex.size();
            let row = size.width as usize * comps * bpp;
            if plane.stride < row || plane.data.len() < plane.stride * (size.height as usize - 1) + row {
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

        let c = f.color;
        let (kr, kb) = match c.matrix {
            ColorMatrix::Bt601 => (0.299f32, 0.114f32),
            ColorMatrix::Bt709 => (0.2126, 0.0722),
            ColorMatrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        let ten = f.layout.is_16bit();
        let (y_off, c_off, ys, cs) = match (c.full_range, ten) {
            (true, false) => (0.0, 128.0 / 255.0, 1.0, 1.0),
            (true, true) => (0.0, 512.0 / 1023.0, 1.0, 1.0),
            (false, false) => (16.0 / 255.0, 128.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0),
            (false, true) => (64.0 / 1023.0, 512.0 / 1023.0, 1023.0 / 876.0, 1023.0 / 896.0),
        };
        let p = YuvParams {
            row0: [ys, 0.0, 2.0 * (1.0 - kr) * cs, 0.0],
            row1: [ys, -2.0 * kb * (1.0 - kb) / kg * cs, -2.0 * kr * (1.0 - kr) / kg * cs, 0.0],
            row2: [ys, 2.0 * (1.0 - kb) * cs, 0.0, 0.0],
            offset: [y_off, c_off, c_off, 0.0],
            layout: (f.layout.plane_count() == 3) as u32,
            transfer: match c.transfer {
                Transfer::Sdr => 0,
                Transfer::Pq => 1,
                Transfer::Hlg => 2,
            },
            bt2020: c.bt2020_primaries as u32,
            bit_scale: if f.layout == PixelLayout::Yuv420p10 { 65535.0 / 1023.0 } else { 1.0 },
            misc: [self.settings.sdr_white_nits, self.settings.peak_nits, 0.0, 0.0],
        };
        self.queue.write_buffer(&self.yuv_ub, 0, bytemuck::bytes_of(&p));
        self.frame_color = c;
        self.frame_aspect = f.display_aspect();
        self.dirty = true;
    }

    /// Display aspect of the current video after rotation.
    pub fn rotated_aspect(&self) -> f32 {
        if self.settings.transform.is_portrait_swap() {
            1.0 / self.frame_aspect
        } else {
            self.frame_aspect
        }
    }

    /// Letterboxed viewport (x, y, w, h) inside an area of the window.
    pub fn fit_rect(&self, area_w: f32, area_h: f32) -> (f32, f32, f32, f32) {
        let a = self.rotated_aspect().max(0.01);
        let (mut w, mut h) = (area_w, area_w / a);
        if h > area_h {
            h = area_h;
            w = area_h * a;
        }
        let w = w.round().max(1.0);
        let h = h.round().max(1.0);
        (((area_w - w) / 2.0).floor(), ((area_h - h) / 2.0).floor(), w, h)
    }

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
        (m, [o[0], o[1], 0.0, 0.0])
    }

    /// Encode the video passes. Clears the whole target with `clear` and
    /// draws the video into `viewport` (x, y, w, h in physical pixels).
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

        if let Some(t) = &self.targets {
            if self.dirty {
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("yuv_to_rgb"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &t.view_a,
                            resolve_target: None,
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                        })],
                        ..Default::default()
                    });
                    pass.set_pipeline(&self.yuv_pipeline);
                    pass.set_bind_group(0, &t.yuv_bg, &[]);
                    pass.draw(0..3, 0..1);
                }
                if use_grade {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("color_grade"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &t.view_b,
                            resolve_target: None,
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                        })],
                        ..Default::default()
                    });
                    pass.set_pipeline(&self.grade_pipeline);
                    pass.set_bind_group(0, &t.grade_bg, &[]);
                    pass.draw(0..3, 0..1);
                }
                self.dirty = false;
            }

            let s = &self.settings;
            let (uv_m, uv_o) = self.uv_transform();
            let p = OutParams {
                uv_m,
                uv_o,
                src_size: [t.width as f32, t.height as f32],
                sharpness: if s.scaler == Scaler::Cas { s.sharpness.max(0.2) } else { s.sharpness },
                scaler: match s.scaler {
                    Scaler::Bilinear => 0,
                    Scaler::Lanczos => 1,
                    Scaler::Cas => 2,
                },
                tonemap: match s.tonemap {
                    ToneMap::Clip => 0,
                    ToneMap::Aces => 1,
                    ToneMap::Reinhard => 2,
                },
                output_hdr: self.hdr_output as u32,
                content_hdr: self.frame_color.is_hdr() as u32,
                white: (s.peak_nits / s.sdr_white_nits).max(1.0),
                sdr_white: s.sdr_white_nits,
                _pad: [0.0; 3],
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
            pass.set_bind_group(0, if use_grade { &t.out_bg_b } else { &t.out_bg_a }, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

fn create_lut_texture(device: &wgpu::Device, queue: &wgpu::Queue, l: &lut::Lut3d) -> wgpu::TextureView {
    let size = wgpu::Extent3d { width: l.size, height: l.size, depth_or_array_layers: l.size };
    let tex = device.create_texture(&wgpu::TextureDescriptor {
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
        wgpu::TexelCopyTextureInfo { texture: &tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        &l.to_rgba16f(),
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(l.size * 8), rows_per_image: Some(l.size) },
        size,
    );
    tex.create_view(&Default::default())
}
