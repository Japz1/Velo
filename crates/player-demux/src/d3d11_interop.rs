//! Interop GPU D3D11VA ke DirectX 12 (`wgpu`) tanpa salinan CPU.
//!
//! Memisahkan slice array `AV_PIX_FMT_D3D11` (`NV12` 8-bit atau `P010` 10-bit) yang sudah didekode
//! di GPU ke dalam ring tekstur `(Y, UV)` berbasis NT-handle yang disinkronkan oleh
//! `ID3D11Fence` / `ID3D12Fence` bersama, menghindari `hwframe_transfer_data` dan seluruh
//! bolak-balik PCIe GPU ke CPU ke GPU.

use player_core::{GpuSharedPlanes, PixelLayout};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4,
    ID3D11Fence, ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_FENCE_FLAG_SHARED,
    D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_TEX2D_RTV, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_P016, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIResource1;

const RING_SIZE: usize = 16;
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

const HLSL_BLIT: &[u8] = b"
cbuffer CropCb : register(b0) { float2 uv_scale; float2 _pad; };
Texture2D src_tex : register(t0);
SamplerState samp : register(s0);
struct VsOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VsOut vs_main(uint vi : SV_VertexID) {
    VsOut o;
    float2 g = float2((vi << 1) & 2, vi & 2);
    o.pos = float4(g.x * 2.0 - 1.0, 1.0 - g.y * 2.0, 0.0, 1.0);
    o.uv = g * uv_scale;
    return o;
}
float4 ps_main(VsOut i) : SV_Target {
    return src_tex.SampleLevel(samp, i.uv, 0.0);
}
";

/// Memegang NT-handle untuk satu generasi tekstur bersama dan fence bersama agar
/// `CloseHandle` hanya berjalan setelah semua frame aktif dan decoder melepasnya.
struct HandleLease {
    handles: Vec<HANDLE>,
}

unsafe impl Send for HandleLease {}
unsafe impl Sync for HandleLease {}

impl Drop for HandleLease {
    /// Menutup seluruh NT-handle yang masih valid saat lease dilepas.
    fn drop(&mut self) {
        unsafe {
            for h in self.handles.drain(..) {
                if !h.is_invalid() {
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

struct SharedSlot {
    _tex_y: ID3D11Texture2D,
    _tex_uv: ID3D11Texture2D,
    rtv_y: ID3D11RenderTargetView,
    rtv_uv: ID3D11RenderTargetView,
    y_handle: usize,
    uv_handle: usize,
}

pub struct D3d11ZeroCopy {
    generation: u64,
    dev_ptr: usize,
    tex_w: u32,
    tex_h: u32,
    vis_w: u32,
    vis_h: u32,
    src_fmt: DXGI_FORMAT,
    layout: PixelLayout,
    _dev: ID3D11Device5,
    ctx: ID3D11DeviceContext4,
    multithread: Option<ID3D11Multithread>,
    gpu_src: ID3D11Texture2D,
    srv_y: ID3D11ShaderResourceView,
    srv_uv: ID3D11ShaderResourceView,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    slots: Vec<SharedSlot>,
    fence: ID3D11Fence,
    fence_handle: usize,
    fence_val: u64,
    cursor: usize,
    lease: Arc<HandleLease>,
}

impl D3d11ZeroCopy {
    /// Mengekstrak handle DX12 bersama tanpa salinan CPU dari frame `AV_PIX_FMT_D3D11`.
    /// Menginisialisasi ulang resource internal secara otomatis saat resolusi atau format berubah.
    ///
    /// # Safety
    ///
    /// Pemanggil harus memastikan `raw_tex_ptr` menunjuk ke `ID3D11Texture2D` yang valid
    /// dan `subresource_idx` berada dalam batas array tekstur tersebut.
    pub unsafe fn process(
        state: &mut Option<Self>,
        raw_tex_ptr: *mut u8,
        subresource_idx: u32,
        vis_w: u32,
        vis_h: u32,
    ) -> Option<(PixelLayout, GpuSharedPlanes)> {
        if raw_tex_ptr.is_null() || vis_w == 0 || vis_h == 0 {
            return None;
        }
        let raw_void = raw_tex_ptr as *mut c_void;
        let src_tex = ID3D11Texture2D::from_raw_borrowed(&raw_void)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        src_tex.GetDesc(&mut desc);

        let layout = match desc.Format {
            DXGI_FORMAT_NV12 => PixelLayout::Nv12,
            DXGI_FORMAT_P010 | DXGI_FORMAT_P016 => PixelLayout::P010,
            _ => return None,
        };
        let dev: ID3D11Device = src_tex.GetDevice().ok()?;
        let dev_ptr = dev.as_raw() as usize;

        let needs_rebuild = match state.as_ref() {
            Some(s) => {
                s.dev_ptr != dev_ptr
                    || s.tex_w != desc.Width
                    || s.tex_h != desc.Height
                    || s.vis_w != vis_w
                    || s.vis_h != vis_h
                    || s.src_fmt != desc.Format
            }
            None => true,
        };
        if needs_rebuild {
            *state = Self::build(&dev, desc.Width, desc.Height, vis_w, vis_h, desc.Format, layout);
        }
        let s = state.as_mut()?;
        s.blit_frame(src_tex, subresource_idx)
    }

    /// Membangun pipeline blit D3D11, shader, fence bersama, dan ring tekstur `(Y, UV)`.
    unsafe fn build(
        dev: &ID3D11Device,
        tex_w: u32,
        tex_h: u32,
        vis_w: u32,
        vis_h: u32,
        src_fmt: DXGI_FORMAT,
        layout: PixelLayout,
    ) -> Option<Self> {
        // Diagnostik sekali jalan: decoder mencoba ulang tiap frame, jadi catat sekali saja.
        static DIAG: AtomicBool = AtomicBool::new(false);
        macro_rules! need {
            ($e:expr, $what:expr) => {
                match $e {
                    Some(v) => v,
                    None => {
                        if !DIAG.swap(true, Ordering::Relaxed) {
                            log::warn!("D3D11->DX12 zero-copy init failed: {}", $what);
                        }
                        return None;
                    }
                }
            };
        }
        let dev5: ID3D11Device5 =
            need!(dev.cast().ok(), "ID3D11Device5 (D3D11.1+) unavailable");
        let base_ctx: ID3D11DeviceContext =
            need!(dev.GetImmediateContext().ok(), "GetImmediateContext");
        let ctx: ID3D11DeviceContext4 =
            need!(base_ctx.cast().ok(), "ID3D11DeviceContext4 (D3D11.1+) unavailable");
        let multithread: Option<ID3D11Multithread> = dev.cast().ok();
        if let Some(mt) = &multithread {
            let _ = mt.SetMultithreadProtected(true);
        }

        // 1. Tekstur GPU NV12/P010 satu slice dengan flag SHADER_RESOURCE.
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: tex_w,
            Height: tex_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut gpu_src_opt = None;
        need!(
            dev.CreateTexture2D(&src_desc, None, Some(&mut gpu_src_opt)).ok(),
            "CreateTexture2D (NV12/P010 source SRV)"
        );
        let gpu_src = gpu_src_opt?;

        let (y_fmt, uv_fmt) = if layout == PixelLayout::P010 {
            (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
        } else {
            (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
        };

        let make_srv = |fmt: DXGI_FORMAT| -> Option<ID3D11ShaderResourceView> {
            let sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                },
            };
            let mut srv = None;
            dev.CreateShaderResourceView(&gpu_src, Some(&sd), Some(&mut srv)).ok()?;
            srv
        };
        let srv_y = need!(make_srv(y_fmt), "CreateShaderResourceView (Y plane)");
        let srv_uv = need!(make_srv(uv_fmt), "CreateShaderResourceView (UV plane)");

        // 2. Kompilasi shader blit HLSL berukuran kecil.
        let compile = |entry: &[u8], target: &[u8]| -> Option<windows::Win32::Graphics::Direct3D::ID3DBlob> {
            let mut blob = None;
            D3DCompile(
                HLSL_BLIT.as_ptr() as *const c_void,
                HLSL_BLIT.len(),
                None,
                None,
                None,
                PCSTR(entry.as_ptr()),
                PCSTR(target.as_ptr()),
                0,
                0,
                &mut blob,
                None,
            )
            .ok()?;
            blob
        };
        let vs_blob = need!(compile(b"vs_main\0", b"vs_5_0\0"), "D3DCompile vs_main");
        let ps_blob = need!(compile(b"ps_main\0", b"ps_5_0\0"), "D3DCompile ps_main");
        let vs_slice = std::slice::from_raw_parts(vs_blob.GetBufferPointer() as *const u8, vs_blob.GetBufferSize());
        let ps_slice = std::slice::from_raw_parts(ps_blob.GetBufferPointer() as *const u8, ps_blob.GetBufferSize());
        let mut vs_opt = None;
        let mut ps_opt = None;
        need!(
            dev.CreateVertexShader(vs_slice, None, Some(&mut vs_opt)).ok(),
            "CreateVertexShader"
        );
        need!(
            dev.CreatePixelShader(ps_slice, None, Some(&mut ps_opt)).ok(),
            "CreatePixelShader"
        );
        let (vs, ps) = (vs_opt?, ps_opt?);

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut samp_opt = None;
        need!(
            dev.CreateSamplerState(&samp_desc, Some(&mut samp_opt)).ok(),
            "CreateSamplerState"
        );
        let sampler = samp_opt?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cb_opt = None;
        need!(
            dev.CreateBuffer(&cb_desc, None, Some(&mut cb_opt)).ok(),
            "CreateBuffer (crop constants)"
        );
        let cb = cb_opt?;

        // 3. Fence bersama dan ring tekstur plane Y & UV berbagi NT-handle.
        let mut handles = Vec::with_capacity(RING_SIZE * 2 + 1);
        let mut fence_opt: Option<ID3D11Fence> = None;
        need!(
            dev5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence_opt).ok(),
            "CreateFence (shared)"
        );
        let fence = fence_opt?;
        let fence_nt = need!(
            fence.CreateSharedHandle(None, GENERIC_ALL_ACCESS, None).ok(),
            "CreateSharedHandle (fence)"
        );
        handles.push(fence_nt);

        let cw = vis_w.div_ceil(2);
        let ch = vis_h.div_ceil(2);
        let make_shared_tex = |w: u32, h: u32, fmt: DXGI_FORMAT, handles: &mut Vec<HANDLE>| -> Option<(ID3D11Texture2D, ID3D11RenderTargetView, usize)> {
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                // Berbagi NT-handle harus digabung dengan bit SHARED lama;
                // SHARED_NTHANDLE saja membuat CreateTexture2D mengembalikan E_INVALIDARG.
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | 2) as u32,
            };
            let mut tex_opt = None;
            if let Err(e) = dev.CreateTexture2D(&td, None, Some(&mut tex_opt)) {
                if !DIAG.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "D3D11->DX12 zero-copy: CreateTexture2D shared plane {:?} {}x{} failed: {e:?}",
                        fmt,
                        w,
                        h
                    );
                }
                return None;
            }
            let tex = tex_opt?;
            let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            };
            let mut rtv_opt = None;
            need!(
                dev.CreateRenderTargetView(&tex, Some(&rtv_desc), Some(&mut rtv_opt)).ok(),
                "CreateRenderTargetView (shared plane)"
            );
            let dxgi_res: IDXGIResource1 = need!(tex.cast().ok(), "IDXGIResource1 cast");
            // Resource berbagi NT-handle butuh hak akses generik (bukan bit
            // DXGI_SHARED_RESOURCE_* lama yang dipakai keyed-mutex).
            let nt = need!(
                dxgi_res.CreateSharedHandle(None, GENERIC_ALL_ACCESS, None).ok(),
                "CreateSharedHandle (plane)"
            );
            let raw_val = nt.0 as usize;
            handles.push(nt);
            Some((tex, rtv_opt?, raw_val))
        };

        let mut slots = Vec::with_capacity(RING_SIZE);
        for _ in 0..RING_SIZE {
            let (ty, ry, hy) =
                need!(make_shared_tex(vis_w, vis_h, y_fmt, &mut handles), "shared Y plane");
            let (tuv, ruv, huv) = need!(
                make_shared_tex(cw, ch, uv_fmt, &mut handles),
                "shared UV plane"
            );
            slots.push(SharedSlot {
                _tex_y: ty,
                _tex_uv: tuv,
                rtv_y: ry,
                rtv_uv: ruv,
                y_handle: hy,
                uv_handle: huv,
            });
        }

        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        log::info!(
            "D3D11->DX12 zero-copy active: {}x{} (padded {}x{}) {:?}",
            vis_w,
            vis_h,
            tex_w,
            tex_h,
            layout
        );

        Some(Self {
            generation,
            dev_ptr: dev.as_raw() as usize,
            tex_w,
            tex_h,
            vis_w,
            vis_h,
            src_fmt,
            layout,
            _dev: dev5,
            ctx,
            multithread,
            gpu_src,
            srv_y,
            srv_uv,
            vs,
            ps,
            sampler,
            cb,
            slots,
            fence,
            fence_handle: fence_nt.0 as usize,
            fence_val: 0,
            cursor: 0,
            lease: Arc::new(HandleLease { handles }),
        })
    }

    /// Menyalin slice tekstur sumber ke slot ring berikutnya dan memberi sinyal fence.
    unsafe fn blit_frame(
        &mut self,
        src_tex: &ID3D11Texture2D,
        subresource_idx: u32,
    ) -> Option<(PixelLayout, GpuSharedPlanes)> {
        if let Some(mt) = &self.multithread {
            mt.Enter();
        }
        let result = (|| -> Option<(PixelLayout, GpuSharedPlanes)> {
            // 1. Salin slice array hasil dekode ke tekstur SRV satu slice (VRAM ke VRAM).
            self.ctx.CopySubresourceRegion(&self.gpu_src, 0, 0, 0, 0, src_tex, subresource_idx, None);

            // 2. Unggah skala UV crop `(vis_w / tex_w, vis_h / tex_h)`.
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)).ok()?;
            let scale = [
                self.vis_w as f32 / self.tex_w.max(1) as f32,
                self.vis_h as f32 / self.tex_h.max(1) as f32,
                0.0f32,
                0.0f32,
            ];
            std::ptr::copy_nonoverlapping(scale.as_ptr(), mapped.pData as *mut f32, 4);
            self.ctx.Unmap(&self.cb, 0);

            let slot_idx = self.cursor;
            self.cursor = (self.cursor + 1) % self.slots.len();
            let slot = &self.slots[slot_idx];

            self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.ctx.PSSetShader(&self.ps, None);
            self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));

            // Blit plane Y
            let vp_y = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.vis_w as f32,
                Height: self.vis_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[vp_y]));
            self.ctx.OMSetRenderTargets(Some(&[Some(slot.rtv_y.clone())]), None);
            self.ctx.PSSetShaderResources(0, Some(&[Some(self.srv_y.clone())]));
            self.ctx.Draw(3, 0);

            // Blit plane UV
            let vp_uv = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.vis_w.div_ceil(2) as f32,
                Height: self.vis_h.div_ceil(2) as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[vp_uv]));
            self.ctx.OMSetRenderTargets(Some(&[Some(slot.rtv_uv.clone())]), None);
            self.ctx.PSSetShaderResources(0, Some(&[Some(self.srv_uv.clone())]));
            self.ctx.Draw(3, 0);

            // Lepas ikatan SRV/RTV agar frame berikutnya tidak memicu peringatan hazard D3D11.
            self.ctx.PSSetShaderResources(0, Some(&[None]));
            self.ctx.OMSetRenderTargets(None, None);

            self.fence_val += 1;
            self.ctx.Signal(&self.fence, self.fence_val).ok()?;
            self.ctx.Flush();

            Some((
                self.layout,
                GpuSharedPlanes {
                    generation: self.generation,
                    slot: slot_idx,
                    y_handle: slot.y_handle,
                    uv_handle: slot.uv_handle,
                    fence_handle: self.fence_handle,
                    fence_value: self.fence_val,
                    owner: self.lease.clone(),
                },
            ))
        })();
        if let Some(mt) = &self.multithread {
            mt.Leave();
        }
        result
    }
}

const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;
