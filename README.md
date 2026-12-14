# Velo

![Platform](https://img.shields.io/badge/Platform-Windows%2011%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-2021%20Edition-CE422B?logo=rust&logoColor=white)
![GPU](https://img.shields.io/badge/GPU-DirectX%2012%20%2B%20D3D11VA-76B900)
![FFmpeg](https://img.shields.io/badge/FFmpeg-8.1%20LGPL-007808)
![Mode](https://img.shields.io/badge/Runtime-100%25%20Offline-2EA043)

Pemutar video native Windows 11 berbasis Rust dengan pipeline **D3D11VA ke DirectX 12 zero-copy** dan audio **lock-free WASAPI**. Velo memutar video 4K 60fps H.264, HEVC 10-bit (`P010`), hingga rekaman kamera bitrate tinggi (`100+ Mbps` LPCM) dengan pemakaian RAM rendah dan latensi seek instan.

`[screenshot/demo: Tampilan utama Velo memutar video 4K HDR dengan HUD translucent Windows 11]`

---

## Masalah yang Diselesaikan

Pemutar bawaan Windows sering gagal membuka kontainer `.mkv`, subtitle `.ass`, atau codec audio kamera (`pcm_s16be` / AC3 5.1) tanpa ekstensi berbayar. Di sisi lain, pemutar lintas-platform lawas kerap menyalin frame 4K bolak-balik lewat CPU RAM atau terasa berat saat cold start.

Anda mendapatkan pemutar 100% offline dengan ukuran paket ringkas, akselerasi GPU murni dari dekoder hingga layar, serta integrasi penuh **Windows 11 Default Apps** untuk 25 format media.

---

## Fitur Utama

- **Zero-Copy 4K Hardware Decode:** Memindahkan tekstur `NV12` (8-bit) dan `P010` (10-bit HEVC) langsung dari dekoder D3D11VA ke DirectX 12 lewat *shared NT handle* dan *hardware fence* tanpa salinan CPU, dilengkapi fallback otomatis ke multi-thread software decode.
- **Shader Pipeline WGSL & HDR:** Mendukung output HDR10 (`scRGB`) maupun tone-mapping SDR (`ACES`, `Reinhard`, `Clip`) untuk sumber `PQ`/`HLG` BT.2020, upscaling `AMD FidelityFX CAS` & `Lanczos`, koreksi warna, serta 3D LUT (`.cube`).
- **Audio Lock-Free & Pitch-Preserving Speed:** Mesin audio SPSC ring buffer bebas alokasi di thread real-time, kecepatan putar `0.25x` sampai `4.0x` dengan algoritma WSOLA (tanpa efek suara cempreng), serta downmix otomatis stereo/5.1/7.1 dan PCM kamera (Sony XAVC).
- **Kontrol Putar Presisi:** Seek instan non-blocking, **Auto Replay** (`Ctrl+L`), **A-B Repeat** (`R`), frame-step maju/mundur (`.` / `,`), rotasi/flip gambar, dan tombol mengambang **Skip Intro** otomatis berbasis metadata chapter.
- **Subtitle Multi-Format:** Memuat otomatis file eksternal (`.srt`, `.vtt`, `.ass`, `.ssa`) maupun track embedded MKV/MP4 dengan pengaturan sinkronisasi milidetik (`Z` / `X`).
- **UI Native Windows 11:** Jendela borderless dengan backdrop Mica/Acrylic, custom title bar & control bar auto-hide, daftar *Recent Files*, drag-and-drop folder/file, dan konfigurasi TOML *hot-reload*.

`[screenshot/demo: Popover Tools (Auto Replay, A-B Repeat, Rotate, Flip) dan Panel Settings 4-Tab]`

---

## Tech Stack

| Komponen | Teknologi | Peran di Arsitektur |
| :--- | :--- | :--- |
| **Bahasa** | Rust (2021 Edition) | Memory safety, konkurensi multi-thread demux/decode/render |
| **Grafis & Shader** | `wgpu 25` (DirectX 12) + WGSL | Render YUV-ke-RGB, HDR tone-mapping, CAS upscaling, 3D LUT |
| **Demux & Decode** | `rsmpeg 0.18` (FFmpeg 8.1) + D3D11VA | Demux kontainer berbatas anggaran 24 MB, hardware & software decode |
| **Audio** | `cpal 0.15` (WASAPI) + Custom WSOLA | Output audio latensi rendah, SPSC `AudioRing`, seqlock `MasterClock` |
| **Window & UI** | `winit 0.30` + `egui 0.32` + Win32 DWM | Jendela borderless Windows 11, Mica backdrop, HUD & panel pengaturan |
| **Packaging** | PowerShell + Inno Setup 6 | Bundling portable `.zip` dan installer `.exe` + registrasi 25 ekstensi |

---

## Format yang Didukung

- **Video & Kontainer (15):** `.mkv`, `.mp4`, `.m4v`, `.avi`, `.mov`, `.webm`, `.flv`, `.ts`, `.m2ts`, `.mts`, `.wmv`, `.mpg`, `.mpeg`, `.3gp`, `.ogv` (H.264/AVC, H.265/HEVC 8-bit & 10-bit, VP9, AV1).
- **Audio (10):** `.mp3`, `.flac`, `.wav`, `.m4a`, `.aac`, `.ogg`, `.opus`, `.ac3`, `.dts`, `.mka` (AAC, AC3/E-AC3, DTS, Opus, Vorbis, FLAC, MP3, LPCM `pcm_s16be`/`pcm_s24be`).
- **Subtitle:** `.srt`, `.vtt`, `.ass`, `.ssa` (eksternal & embedded).

---

## Instalasi & Penggunaan

### A. Pengguna Umum (Siap Pakai)

1. **Installer Windows 11 (Direkomendasikan):** Jalankan `dist\Velo-setup-win64.exe`, lalu pilih **Velo** di *Windows Settings > Apps > Default apps* untuk membuka file video langsung dengan klik dua kali.
2. **Portable:** Ekstrak `dist\Velo-win64.zip` ke folder mana saja, lalu jalankan `Velo.exe`.

### B. Developer (Build dari Source)

**Prasyarat di Windows 11 x64:**
- Rust toolchain (`rustc` & `cargo`) + Visual Studio 2022 Build Tools (*Desktop development with C++* + Windows 11 SDK).
- FFmpeg 8.x shared dev (`include`, `lib`, `bin`) di `..\deps\ffmpeg`.
- LLVM/Clang (`libclang.dll` untuk `bindgen`) di `..\deps\llvm\bin`.
- *(Opsional)* Inno Setup 6 (`ISCC.exe`) di `..\deps\innosetup` untuk membangun installer.

```powershell
# 1. Masuk ke direktori repositori
cd rust-win11-player

# 2. Jalankan unit test seluruh workspace
$env:PATH = "..\deps\ffmpeg\bin;$env:PATH"
cargo test --workspace

# 3. Build release, paket portable (.zip), dan installer (.exe)
powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1
```

Hasil build tersimpan di `dist\Velo\Velo.exe`, `dist\Velo-win64.zip`, dan `dist\Velo-setup-win64.exe`.

### Pintasan Keyboard Utama

| Pintasan | Aksi | Pintasan | Aksi |
| :--- | :--- | :--- | :--- |
| `Space` / `K` | Play / Pause | `Ctrl+L` | Toggle Auto Replay (On/Off) |
| `Left` / `Right` | Mundur / Maju 5 detik | `R` | Siklus A-B Repeat |
| `Up` / `Down` | Maju / Mundur 60 detik | `[` / `]` / `Backspace` | Kecepatan `-0.25x` / `+0.25x` / Reset `1.0x` |
| `,` / `.` | Mundur / Maju 1 frame | `V` / `Z` / `X` | Ganti Subtitle / Delay `-50ms` / `+50ms` |
| `M` / `-` / `=` | Mute / Volume `-` / `+` | `Ctrl+R` / `H` | Rotasi `90°` / Flip Horizontal |
| `F` / `Enter` | Toggle Fullscreen | `Tab` / `I` / `Ctrl+O` | Panel Settings / Info Media / Buka File |

Konfigurasi tema, tombol HUD, dan keybinding dapat Anda ubah langsung saat aplikasi berjalan lewat `%APPDATA%\Velo\config.toml` (atau `config.toml` di sebelah `Velo.exe`).

---

## Struktur Folder & Kontribusi

Workspace Cargo ini terbagi menjadi 7 crate modular dengan batas tanggung jawab yang tegas:

```text
rust-win11-player/
├── crates/
│   ├── player-core/     # Seqlock MasterClock, lock-free SPSC AudioRing, Config, Playlist
│   ├── player-demux/    # Thread demuxer FFmpeg, dekoder video/audio, interop D3D11->DX12
│   ├── player-audio/    # Stream output WASAPI (cpal) & time-stretching WSOLA bebas alokasi
│   ├── player-render/   # Pipeline wgpu DirectX 12, import shared texture, 3D LUT loader
│   ├── player-sub/      # Parser & renderer subtitle SRT, WebVTT, ASS/SSA
│   ├── player-ui/       # Komponen HUD egui, tema Windows 11, panel Settings 4-tab
│   └── player-app/      # Entry point aplikasi, event loop winit, integrasi DWM Windows 11
├── shaders/             # Shader WGSL (yuv_to_rgb, hdr_tonemap, color_grade, upscale_cas)
├── installer/           # Script Inno Setup & registrasi ekstensi Windows Default Apps
├── scripts/             # Script build & packaging rilis (package.ps1)
├── assets/              # Ikon aplikasi (.ico/.png) dan subset font ikon Lucide
└── config.default.toml  # Konfigurasi bawaan aplikasi
```

### Kontribusi

1. Buat branch fitur dari `main` (`git checkout -b feat/nama-fitur`).
2. Pastikan kode bebas peringatan dan seluruh tes lulus (`cargo clippy --workspace --all-targets` dan `cargo test --workspace`).
3. Jaga jalur panas (*audio callback*, *decode loop*, *render pass*) bebas alokasi heap per-frame dan bebas *blocking lock*.
4. Buka Pull Request dengan deskripsi masalah serta hasil pengujian pada sampel 1080p dan 4K.
