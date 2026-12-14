<div align="center">
  <img src="assets/icon.png" alt="Velo Logo" width="96" />
  <h1>Velo</h1>
  <p><strong>Native Windows 11 4K Video Player in Rust</strong></p>

  ![Version](https://img.shields.io/badge/Version-0.1.0-0078D4?style=flat-square)
  ![Platform](https://img.shields.io/badge/Platform-Windows%2011%20x64-0078D4?style=flat-square&logo=windows11&logoColor=white)
  ![Rust](https://img.shields.io/badge/Rust-2021%20Edition-CE422B?style=flat-square&logo=rust&logoColor=white)
  ![GPU](https://img.shields.io/badge/GPU-DirectX%2012%20%2B%20D3D11VA-76B900?style=flat-square)
  ![FFmpeg](https://img.shields.io/badge/FFmpeg-8.1%20LGPL-007808?style=flat-square)
</div>

**Velo** is a native Windows 11 video player written in Rust. It decodes 4K 60fps H.264, 10-bit HEVC (`P010`), and high-bitrate camera footage through a **D3D11VA-to-DirectX 12 zero-copy** GPU pipeline paired with a lock-free WASAPI audio engine.

<p align="center">
  <img src="assets/screenshots/empty-state.png" alt="Velo Windows 11 Interface" width="820" />
</p>

---

## ✨ Why Velo

Windows built-in media players often require paid extensions for `.mkv`, `.ass` subtitles, or camera LPCM/AC3 audio tracks, while older cross-platform players copy 4K frames through system RAM. Velo keeps decoded video planes in VRAM from hardware decode to presentation and runs 100% offline.

- ⚡ **Zero-Copy 4K GPU Pipeline:** Transfers decoded `NV12` (8-bit) and `P010` (10-bit HEVC) frames from D3D11VA to DirectX 12 (`wgpu`) via shared NT handles and hardware fences, with automatic multi-threaded software fallback.
- 🎨 **WGSL Shaders & HDR Output:** Supports native HDR10 (`scRGB`) output, SDR tone-mapping (`ACES`, `Reinhard`, `Clip`) for BT.2020 `PQ`/`HLG` streams, `AMD FidelityFX CAS` and `Lanczos` upscaling, color controls, and `.cube` 3D LUTs.
- 🔊 **Lock-Free Audio & Speed Control:** Uses an allocation-free SPSC ring buffer ([`AudioRing`](crates/player-core/src/ring.rs)), a seqlock [`MasterClock`](crates/player-core/src/clock.rs), pitch-preserving WSOLA time-stretching (`0.25x` to `4.0x`), automatic 5.1/7.1 downmixing, and `AV_CHANNEL_ORDER_UNSPEC` normalization for camera PCM (`pcm_s16be`).
- 🎛️ **Precision Playback Controls:** Non-blocking seeks, **Auto Replay** (`Ctrl+L`), **A-B Repeat** (`R`), forward/backward frame-stepping (`.` / `,`), rotation/flip transforms, and chapter-aware **Skip Intro** pill.
- 💬 **Subtitles & Windows 11 Shell:** Auto-loads external `.srt`, `.vtt`, `.ass`, and `.ssa` files alongside embedded tracks; renders a borderless Mica/Acrylic window with auto-hiding HUD, *Recent Files*, and Windows Default Apps registration for 25 extensions.

---

## 🚀 Getting Started

### Option 1: Release Binary (Windows 11 x64)

Download the latest release (`v1.0`) from the **Releases** page:

- 📦 **Installer (`Velo-setup-win64.exe`):** Installs Velo and registers 25 video and audio extensions in *Windows Settings > Apps > Default apps*.
- 📁 **Portable (`Velo-win64.zip`):** Extract anywhere and run `Velo.exe`.

### Option 2: Build from Source

**Prerequisites:**
- Rust toolchain (`rustc` / `cargo`, 2021 edition) + Visual Studio 2022 Build Tools (*Desktop development with C++* and Windows 11 SDK).
- FFmpeg 8.x shared dev (`include`, `lib`, `bin`) at `../deps/ffmpeg` (configured in [`.cargo/config.toml`](.cargo/config.toml)).
- LLVM/Clang (`libclang.dll` for `bindgen`) at `../deps/llvm/bin`.
- *(Optional)* Inno Setup 6 at `../deps/innosetup` to build the Windows installer.

```powershell
# Run workspace unit tests
$env:PATH = "..\deps\ffmpeg\bin;$env:PATH"
cargo test --workspace

# Build release binary, portable zip, and Inno Setup installer
powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1
```

### Usage Examples

Launch from the terminal with one or more files or folders, or drag and drop media onto the window:

```powershell
# Play a single 4K video
.\dist\Velo\Velo.exe "D:\Videos\sample_4k.mp4"

# Open a folder as a playlist
.\dist\Velo\Velo.exe "D:\Videos\Series"
```

Customize theme, HUD buttons, and keybindings live (hot-reloaded) via `%APPDATA%\Velo\config.toml` or a local `config.toml` beside `Velo.exe` (see [`config.default.toml`](config.default.toml)):

```toml
[general]
volume = 1.0
hwdec = true
auto_replay = false

[theme]
accent = "#0078D4"
backdrop = "mica" # mica | acrylic | tabbed | none
```

### ⌨️ Keyboard Shortcuts

| Shortcut | Action | Shortcut | Action |
| :--- | :--- | :--- | :--- |
| `Space` / `K` | Play / Pause | `Ctrl+L` | Toggle Auto Replay (On/Off) |
| `Left` / `Right` | Seek `-5s` / `+5s` | `R` | Cycle A-B Repeat |
| `Up` / `Down` | Seek `+60s` / `-60s` | `[` / `]` / `Backspace` | Speed `-0.25x` / `+0.25x` / Reset `1.0x` |
| `,` / `.` | Step Backward / Forward 1 frame | `V` / `Z` / `X` | Cycle Subtitle / Delay `-50ms` / `+50ms` |
| `M` / `-` / `=` | Mute / Volume `-5%` / `+5%` | `Ctrl+R` / `H` | Rotate `90°` / Flip Horizontal |
| `F` / `Enter` | Toggle Fullscreen | `Tab` / `I` / `Ctrl+O` | Settings / Media Info / Open File |

---

## 🏗️ Architecture

```mermaid
flowchart LR
  File["Media File"] --> Demux["player-demux (FFmpeg)"]
  Demux -->|"D3D11VA Zero-Copy NT Handle"| Render["player-render (wgpu DX12 + WGSL)"]
  Demux -->|"SPSC AudioRing"| Audio["player-audio (WASAPI + WSOLA)"]
  Audio -->|"MasterClock Seqlock"| Render
  Sub["player-sub (SRT/VTT/ASS)"] --> UI["player-ui (egui HUD)"]
  Render --> App["player-app (winit + Win11 DWM)"]
  UI --> App
```

The workspace ([`Cargo.toml`](Cargo.toml)) separates media I/O, audio, rendering, subtitles, and UI into seven crates:

```text
rust-win11-player/
├── crates/
│   ├── player-core/     # MasterClock, lock-free AudioRing, Config, Playlist, RecentFiles
│   ├── player-demux/    # FFmpeg demuxer/decoders and D3D11->DX12 zero-copy interop
│   ├── player-audio/    # cpal/WASAPI output stream and allocation-free WSOLA stretcher
│   ├── player-render/   # wgpu DirectX 12 renderer, shared texture import, 3D LUTs
│   ├── player-sub/      # SRT, WebVTT, ASS/SSA parser and subtitle track state
│   ├── player-ui/       # egui HUD, translucent Windows 11 styling, 4-tab Settings
│   └── player-app/      # winit event loop, Win32 DWM backdrop, app state wiring
├── shaders/             # WGSL passes (yuv_to_rgb, hdr_tonemap, color_grade, upscale_cas)
├── installer/           # Inno Setup script and Default Apps registry entries
├── scripts/             # Release packaging script (scripts/package.ps1)
├── assets/              # Application icon, screenshots, and subsetted Lucide icon font
└── config.default.toml  # Default configuration template
```

---

## 💬 Getting Help

- **Bug Reports & Feature Requests:** Open an issue in the repository **Issues** tab and include your Windows 11 build, GPU model, and `RUST_LOG=info` output when reporting playback issues.
- **Configuration Reference:** Check [`config.default.toml`](config.default.toml) for all supported general, theme, button, subtitle, and keybinding options.

---

## 🤝 Maintaining & Contributing

Maintained by the repository owner. Contributions are welcome:

1. Fork the repository and create a branch from `main` (`git checkout -b feat/your-change`).
2. Keep real-time hot paths (audio callback, decode loops, render pass) free of per-frame heap allocations and blocking locks.
3. Verify code quality and tests before opening a Pull Request:
   ```powershell
   cargo clippy --workspace --all-targets
   cargo test --workspace
   ```
