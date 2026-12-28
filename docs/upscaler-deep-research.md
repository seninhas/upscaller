# Upscaler & The Personal Media Ecosystem — Technical Specification & Deep Research Dossier (`v0.9.0` / `v1.0-prep`)

> **Purpose of this document:** Self-contained technical specification and research dossier for **Upscaler** (`upscaler-gui.exe`, `upscaler.exe`, `upscaler-daemon.exe`) and its integration across the **Upscaler + Cubiculum + Windows Background Daemon + Android Companion** media ecosystem (`v0.9.0` / `v1.0-prep`, December 2026). Designed for ingestion by **Gemini Deep Research** with no access to the local filesystem: all architectural boundaries, Rust schemas, pure decision rules, FFmpeg/NVENC/ONNX pipelines, colour-science math, LAN HTTP/SSE wire contracts, measured RTX 5070 Ti + Ryzen 7 9800X3D benchmarks, and `v1.0+` open research frontiers are documented inline.

---

## 1. Executive Summary & Role in the Ecosystem

**Upscaler** (formerly *Video Upscaler* before unified image support) is a local-first Windows 11 media mastering, AI super-resolution, frame-interpolation, face-restoration, perceptual colour-grading, and web-acquisition engine written in **100% safe Rust** (`unsafe_code = "forbid"` crate-wide).

Compiled from a single unified Cargo workspace library (`upscaler` in `Cargo.toml`, Rust 2024 edition) alongside **Cubiculum** and paired with a native **Kotlin / Jetpack Compose Android Companion**, Upscaler operates in five tightly coupled roles:

1. **`upscaler-gui.exe` (`src/bin/upscaler-gui/`):** Non-blocking, preview-first desktop mastering studio (`eframe`/`egui` `0.37`, `glow` backend) built in the **`M3 · Cold Steel + Signal Red`** industrial aesthetic. Users drop videos, pictures, folders, or web URLs (`Ctrl+V`); inspect an `ffprobe`-filtered option matrix where invalid or lossy combinations are structurally excluded; scrub a 1:1 split-divider Before/After preview; view analytical size, duration, and disk-headroom estimates; apply **Oklab / `.cube` 3D LUT** colour grades and multi-file **Named Presets**; and run atomic-rename batch queues.
2. **`upscaler.exe` (`src/main.rs`):** Full-parity CLI (`check`, `info`, `run`, `download`, `copy`, `presets`, `watch`, `serve`, `update-ytdlp`, `install-face-models`, `init-config`) sharing the exact `Offer → Choices → Plan` decision engine, preset store, and GPU lockfile coordination.
3. **`upscaler-daemon.exe` (`src/bin/upscaler-daemon.rs`):** Windowless (`#![windows_subsystem = "windows"]`), low-energy Win32 system-tray daemon holding **`0 MB` idle VRAM** (lazy GPU detection deferred until the first upscale job) and zero idle polling threads. Registered at login under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, it hosts the LAN HTTP/1.1 + SSE companion server, background automation (`Chores`), and headless Cubiculum creation queue (`Makes`).
4. **Dual Coupling with Cubiculum (`cubiculum.exe` & `cubiculum-cli.exe`):**
   - **Desktop File Handover (`src/handover.rs`):** **`Edit in Cubiculum`** in Upscaler passes the source or finished file straight into Cubiculum's single-instance window via lockfile-guarded JSON `inbox/` messages (spawning `cubiculum.exe` if closed); Cubiculum's **`Upscale`** button hands generated works straight back into Upscaler.
   - **Embedded Post-Generation Finishing (`src/studio/finish.rs`):** Cubiculum embeds Upscaler's core pipeline (`smooth::run`, `job::run`, `job::run_picture`, `face::Restorer`) in-process inside `studio::run`, executing **`RIFE v4.26 2× FPS → ComfyUI POST /free VRAM Unload → TensorRT-RTX SPAN 2×/1080p/4K → Native ONNX Face Restoration → MP4 / ProRes 422 HQ / DNxHR HQX`** as one atomic transaction.
5. **Android Companion (`android/` + `src/server/` + `src/queue.rs`):** Pairs via QR over home Wi-Fi / Tailscale CGNAT to push links and chunked/resumable phone media into `Queue` (`DownloadOnly`, `Queue`, `Upscale` with `Natural`/`Sharp` and `2×`/`4K` `Wish` overrides), wake a sleeping PC via Wake-on-LAN (`src/wake.rs`), stream SSE progress and HTTP `Range` media, request compact `Small copy` transcodes (`src/share.rs`), and remotely drive Cubiculum creation + 4K finishing.

---

## 2. Target Hardware Envelope & Engineering Constraints

Every pipeline, tile dimension, buffer pool, and concurrency lock targets a reference Windows 11 workstation while retaining tested fallbacks (`DirectML` when TensorRT-RTX is absent; `libsvtav1`/`libx265`/`libx264` CPU encoders when NVENC is unavailable):

| Component | Target Specification | Architectural Consequences |
| :--- | :--- | :--- |
| **GPU** | **NVIDIA GeForce RTX 5070 Ti** (`16 GB` GDDR7, Blackwell `SM 12.0` / compute `12.0`, **2× 9th-gen NVENC**, **5th-gen Tensor Cores**, driver `621.14+`) | • **Dual NVENC Split-Frame Encoding (`-split_encode_mode 2`):** Splits every 1440p/4K frame across both encoders for AV1 & HEVC (`1.6×–1.9×` faster, same size, VMAF within `0.15`; up to `210 fps` 1080p→4K AV1).<br>• **Blackwell AV1 `-tune uhq`:** Probed at startup (`gpu.av1_uhq`); paired with `CQ - 1` (`Choices::smaller`), cuts file size `15–19%` at iso-VMAF (`~0.35×` speed).<br>• **Native 4:2:2 NVDEC (`compute >= 10.0`):** Decodes 8/10-bit `4:2:2` H.264/HEVC on-card (`135 fps` vs `93 fps` CPU decode).<br>• **16 GB VRAM Ceiling:** Cannot hold ComfyUI diffusion (`11–14 GB`) alongside 4K AI video (`4.2–6.4 GB` SPAN, `13 GB` x4plus). Enforces `graphics-card.lock` serialization and `POST /free` eviction. |
| **CPU** | **AMD Ryzen 7 9800X3D** (`8C / 16T`, Zen 5 3D V-Cache) | • Encodes 4K 10-bit 4:2:2 **ProRes 422 HQ (`prores_aw`) at `80–82 fps`** (`4×` faster than `prores_ks` at `21 fps`) and **DNxHR HQX (`dnxhd`) at `40 fps`**.<br>• Runs **`~180 fps`** 1080p 10-bit RGB tetrahedral 3D LUT filtering (`gbrp10le,lut3d`), `~90 fps` fallback decode, Q16 integer BT.709 YUV↔RGB math, and rawvideo pipe I/O. |
| **RAM** | **32 GB DDR5** | • Supports 4-buffer 4K `yuv444p` frame recycling (`4 × 24.88 MB ≈ 100 MB` per pipe), dual Natural+Sharp preview caching (`<= 4.2 MP` source → `~403 MB`), and an `18 GB` free-RAM preflight gate (`HIGH_RAM_MODEL_MIN_MB`) for heavy ComfyUI models. |
| **Toolchain & Safety** | **Rust 2024** (`1.96+`) · **FFmpeg 9.1** (`gyan.dev` full) · **`ort = "=2.0.0-rc.15"`** | • **`unsafe_code = "forbid"`** and **`unused_must_use = "deny"`** crate-wide.<br>• Zero custom FFI/COM `unsafe` blocks (uses window-title progress + taskbar flash instead of COM `ITaskbarList3`, and ONNX `TensorRT-RTX` EP instead of C-API `RTX Video SDK`).<br>• Patched `vendor/tiny_http`; deterministic OS threads + `mpsc::sync_channel` + `Condvar` (zero `async`/`tokio` bloat). |
| **Design System** | **`M3 · Cold Steel + Signal Red`** (`src/ui/theme.rs`) | • `#0F1012` canvas, `#16181B` Cold Steel panels, `#1E2125` controls, `#414750` 1 px Crisp Steel borders, `4 px` corners, `#EF4444` Signal Red CTAs/accents, `#34D399` emerald ready LEDs, `#F59E0B` amber active/warning LEDs, monospace telemetry pills. |

---

## 3. Ecosystem Architecture & Process Topology

```mermaid
flowchart TB
    subgraph Android["Android Companion (Kotlin / Compose)"]
        AShare["Share Sheet & Quick Settings Tile\n(Links, Chunked Uploads, Room v8 Offline Queue)"]
        ADeck["Command Deck & Library\n(Modes, Style/Size Wishes, SSE, Range Video, 16K Photo Zoom, WoL)"]
        ACub["Remote Create + MaskBrush + Cubiculum Vault\n(Picture/Edit/Animate/Clip + Chained 4K Finish)"]
    end

    subgraph Desktop["Windows 11 Workstation — Shared Safe-Rust Library (unsafe_code = forbid)"]
        UGui["upscaler-gui.exe (src/bin/upscaler-gui/)\nQueue · 1:1 Split Compare · Inspector\nMulti-Select Presets · Colours · GuiBridge"]
        UCli["upscaler.exe (src/main.rs)\ncheck · info · run · download · copy\npresets · watch · serve · install-face-models"]
        UDaemon["upscaler-daemon.exe (src/bin/upscaler-daemon.rs)\nWin32 Tray (0 MB Idle VRAM, Lazy GPU Probe)\ndaemon.lock · HKCU\\...\\Run Startup"]

        Server["LAN HTTP/1.1 + SSE + Range Server (src/server/)\nBearer 256-bit Auth · /verify HMAC Proof · mDNS · QR"]
        Queue["Headless Queue (src/queue.rs)\n2x Downloads · 1x GPU Job · server-queue.toml"]
        Chores["Zero-Polling Condvar Chores (src/chores.rs)\n6h Follows · 5s Settled Watch Folder · 24h yt-dlp -U"]

        Cub["Cubiculum Studio & CLI (cubiculum.exe / cubiculum-cli.exe)\nstudio::run -> studio::finish::apply (Embedded Upscaler)"]
        Handover["App Handover (src/handover.rs)\nwindow.lock + %APPDATA%\\<App>\\inbox\\*.json"]
        Vram["GPU & VRAM Coordinator (src/vram.rs)\ngraphics-card.lock + .next · Workload · Crowd"]
    end

    subgraph Runtimes["Local Execution Runtimes (CREATE_NO_WINDOW)"]
        FFmpeg["FFmpeg 9.1 + ffprobe\nNVDEC (4:2:2) · bwdif_cuda · scale_cuda (Lanczos)\nDual NVENC (AV1 uhq / HEVC High-Tier / H.264)\nprores_aw · dnxhd · gbrp10le lut3d · libaom-av1"]
        ORT["ONNX Runtime 2.0 (TensorRT-RTX / DirectML)\nSPAN 4x/2x (Yuv/Rgb) · Real-ESRGAN x4plus\nYuNet (640x640) + GFPGAN v1.4 / CodeFormer (512x512)"]
        Comfy["Headless ComfyUI 0.43+ (src/smooth.rs)\nUpscalerSmooth Streaming Node + RIFE v4.26\nPOST /free VRAM Unload · Win32 SYNCHRONIZE Reaper"]
        Web["Web & Universal Ingest (fetch.rs, gallery_page.rs, ingest.rs)\nyt-dlp + QuickJS (qjs.exe) / Deno · gallery-dl · curl.exe\nheif-oxide (.heic) · jxr (.jxr HDR) · libplacebo BT.2390"]
    end

    AShare & ADeck & ACub <-->|"Bearer Auth · HTTP/1.1 + SSE"| Server
    UDaemon --> Server & Queue & Chores
    UGui <-->|"GuiBridge OR 127.0.0.1 SSE + ServerTake"| Server
    UGui --> Chores
    UCli --> Queue
    UGui <-->|"Edit in Cubiculum / Upscale"| Handover <--> Cub
    Server -->|"make::produce()"| Cub
    UGui & UCli & Queue & Cub --> Vram & FFmpeg & ORT & Comfy
    UGui & UCli & Queue & Chores --> Web
```

### Process Coexistence & Daemon ↔ GUI Takeover Rules

1. **Single-Instance File Locks:** `upscaler-daemon.exe` locks `%LOCALAPPDATA%\Upscaler\daemon.lock`; `upscaler-gui.exe` locks `%APPDATA%\Upscaler\window.lock` (`handover::Window::claim`), forwarding subsequent Explorer *"Open with"* CLI args via `%APPDATA%\Upscaler\inbox\<020-ms>-<pid>.json` (polled every `1 s`).
2. **Seamless LAN Server Ownership (`CompanionBackend`):** Implemented by both headless `Arc<Queue>` and GUI `Arc<GuiBridge>` (`src/bin/upscaler-gui/companion.rs`). On launch, `upscaler-gui` probes `127.0.0.1:7865/api/v1/health`:
   - If `upscaler-daemon` is already listening, the GUI attaches as a localhost SSE client (`auto::watch_server`), rendering daemon items live in a **`BACKGROUND SERVER [N]`** rail section with **`START` / `CANCEL` / `RETRY` / `PLAY` / `SHOW` / `OPEN IN STUDIO`** (`Auto::ServerTake` pulls a `Ready` file out of the daemon into the GUI's interactive preview!). If the daemon exits while the GUI is open, SSE EOF triggers `CompanionState::start`, binding `:7865` inside the GUI with zero phone disruption.
   - If no daemon is running, `upscaler-gui` binds `0.0.0.0:7865` directly via `GuiBridge`.
3. **Exclusive Chore Locks:** Both `upscaler-gui` and `upscaler-daemon` run `Chores`, arbitrated via non-blocking Win32 locks in `%APPDATA%\Upscaler\` (`follows-check.lock`, `watched.lock`, `yt-dlp.lock`) so work never duplicates and fail-over on process exit is instantaneous.

---

## 4. Media Analysis & The `Offer` → `Choices` → `Plan` Decision Engine

Every decision in `src/options.rs` (video) and `src/picture.rs` (still images) is a pure, GPU-independent function of `Media` and `Gpu` that structurally eliminates invalid or silently lossy configurations.

### 4.1 Probing (`src/media.rs`) & Live GPU Verification (`src/gpu.rs`)

`Media::probe` runs `ffprobe -v error -print_format json -show_format -show_streams`:
- **Image vs Video & Cover-Art Filtering:** Ignores `disposition.attached_pic != 0`. Classifies `*_pipe`, `image2`, or single-frame (`frames == Some(1)`) audio-less containers (`avif`, still `gif`) as `Kind::Image`; animated GIFs become `Kind::Video`.
- **EXIF & Display-Matrix Upright Size:** Because FFmpeg image decoders auto-rotate raw output from frame-level EXIF side data (invisible in `-show_streams`), `Media::probe` queries frame `0` (`-read_intervals %+#1 -show_frames -show_entries frame=side_data_list`) on images and swaps `(width, height)` + sets `rotated = true` on `±90°/270°` video/image matrices.
- **Dynamic Range (`Dynamic`):** Maps `color_transfer == "smpte2084"` (PQ: HDR10, HDR10+, PQ Dolby Vision Profile 8.1) → `Dynamic::Hdr10`; `"arib-std-b67"` → `Dynamic::Hlg`; everything else → `Dynamic::Sdr`.
- **Parallel Hardware Verification (`gpu::detect`):** Queries `nvidia-smi` (`name, memory.total, driver_version, compute_cap`) in parallel with 8-frame live `testsrc2` CUDA encodes (`format=nv12,hwupload,scale_cuda=w=640:h=360:interp_algo=lanczos:format=p010le`) across `av1_nvenc`, `hevc_nvenc`, `h264_nvenc`, plus CPU `prores_aw` and `dnxhd`. When NVENC passes, additionally probes `av1_nvenc -tune uhq` (`gpu.av1_uhq`) and `-split_encode_mode 2` (`gpu.split_encode`); otherwise probes CPU fallbacks (`libx265`, `libsvtav1`, `libx264`).

### 4.2 Video Decision Rules (`src/options.rs`)

```rust
pub struct Choices {
    pub resolution: u32,          // Target short side: 720, 1080, 1440, 2160 (portrait-aware)
    pub method: Method,           // Fast | Ai
    pub codec: Codec,             // Av1 | Hevc | H264 | ProRes | DnxHr
    pub quality: Quality,         // Balanced | High | Maximum
    pub container: Container,     // Mkv | Mp4 (auto-overridden to Container::Mov for ProRes/DnxHr)
    pub deinterlace: bool,        // Defaults to media.video.interlaced
    pub smaller: bool,            // Blackwell AV1 -tune uhq + (CQ - 1)
    pub sharp: bool,              // false = Natural (SPAN), true = Sharp (Real-ESRGAN x4plus)
    pub trim_start: Option<f64>,
    pub trim_end: Option<f64>,
    pub clean: Option<Area>,      // 8-bit SDR delogo box { x, y, w, h } >= 1 px inside frame
    pub smooth: bool,             // ComfyUI RIFE v4.26 2x FPS pre-upscale
    pub faces: Option<f32>,       // ONNX YuNet + GFPGAN/CodeFormer strength (0.1..=1.0)
    pub colours: Grade,           // Oklab sliders + .cube 3D LUT (SDR only)
}
```

- **Resolutions & Recommendations:** Filters `[(720, "720p"), (1080, "1080p"), (1440, "1440p"), (2160, "4K")]` to `short > media.short_side()` and even-rounded `long_side <= 8192`. If empty, returns `LARGEST_MADE` (web links already at 4K keep the downloaded original as finished). Recommends `Method::Ai` for SDR `short_side <= 720` (`sharp = true` up to `576p`, `Natural` at `720p`, `sharp_ok` capped at `<= 720p`), and largest target `<= 2160p` within `4.0×` (`Ai`) or `3.0×` (`Fast`). Native `span2x` activates automatically when `span2x-<ep>.onnx` is installed, `!sharp`, and `target <= 2× source`.
- **NVDEC Routing (`gpu_decode`):** True on NVIDIA when `!rotated`, no CPU pre-filters (`clean.is_none() && colours.is_neutral() && !codec.for_editing()`), and `(codec ∈ {h264,hevc,av1,vp9,vp8,mpeg2video,mpeg4,vc1} && pix_fmt ∈ {yuv420p,yuvj420p,nv12,yuv420p10le,p010le})` **or** `(gpu.decodes_422() [compute >= 10.0] && codec ∈ {h264,hevc} && pix_fmt ∈ {yuv422p,yuvj422p,yuv422p10le})`. Otherwise CPU decodes and uploads via `format=nv12|p010le,hwupload`.
- **Bit Depth, H.264 Limits & Untagged SD Protection:** `Av1` and `Hevc` always encode **10-bit `p010le`** (`max_side = 8192`). `H264` (`8-bit`, `max_side = 4096`) is excluded for HDR (`Dynamic != Sdr`) and ultrawide 4K (`> 4096 px`). Untagged `< 720p` SD sources in `Fast` mode receive synthesized PAL (`576p` or `25`/`50 fps` → `bt470bg`/`smpte170m`) or NTSC (`smpte170m`) `setparams` + container tags to prevent BT.709 skin-tone shifts.
- **NLE Mastering (`ProRes` & `DNxHR`):** `prores_aw -profile:v 3 -vendor apl0` (ProRes 422 HQ) and `dnxhd -profile:v dnxhr_hqx` write 10-bit `yuv422p10le` `.mov` on the 9800X3D with 24-bit PCM audio (`pcm_s24le`, `aresample=async=1:first_pts=0`), snapping near-standard VFR (`±0.5%` via `standard_rate`) to exact CFR (`fps=<rate>:start_time=0`), converting SDR matrices to `BT.709`, and writing `.mov` AI segments to avoid Matroska `1 ms` timestamp rounding.
- **MP4 Stream-Loss Warnings (`Offer::losses`):** `Mkv` copies all audio, subtitles (`mov_text → srt`), and attachments (`-copypriorss:a 0 -copypriorss:s 0` when trimmed). `Mp4` warns upfront which subtitle tracks are dropped and which non-`MP4_AUDIO` tracks (`dts`, `truehd`, `pcm`) will transcode to AAC (`640 kb/s` `>2ch`, `256 kb/s` stereo), adding `-tag:v hvc1` (HEVC) and `+faststart`.
- **Feature Guards:** `can_smooth()` requires NVIDIA + SDR + `fps <= 30.5` (post-deinterlace) + `160..=1088` short side (`<= 2048` long) + ComfyUI `>= 0.43` with `rife_v4.26.safetensors`. `can_faces()` on video requires `Method::Ai` + SDR + face models. `can_clean()` requires local user-added (`own_file()`) 8-bit YUV SDR video.

#### VMAF-Calibrated NVENC Constant-Quality (`nvenc_cq`) Table

Calibrated via a **108-encode sweep** against lossless CPU Lanczos 4K upscales (`vmaf_4k_v0.6.1`) and verified on a held-out clip:

| Preset | Target VMAF | Held-Out VMAF | `av1_nvenc` CQ (`p010le`) | `hevc_nvenc` CQ (`p010le`) | `h264_nvenc` CQ (`nv12`) | NVENC Rate-Control & Architecture Flags |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| **`Balanced`** | `~98.0` | `98.5–98.8` | **`34`** (`33` w/ `smaller`) | **`26`** | **`25`** | `-preset p5 -tune hq -rc vbr -b:v 0 -rc-lookahead 20 -spatial-aq 1` |
| **`High`** *(default)* | `~99.2` | `99.4–99.6` | **`28`** (`27` w/ `smaller`) | **`23`** | **`22`** | `-preset p6 -tune hq -rc vbr -b:v 0 -multipass qres -rc-lookahead 32 -spatial-aq 1 -temporal-aq 1` |
| **`Maximum`** | `~99.7` | `99.8–100` | **`21`** (`20` w/ `smaller`) | **`20`** | **`20`** | `-preset p7 -tune hq -rc vbr -b:v 0 -multipass fullres -rc-lookahead 48 -spatial-aq 1 -temporal-aq 1` |

- **HEVC High-Tier Unlock:** Always appends `-tier high -maxrate 160M -bufsize 160M` on `hevc_nvenc` (preventing FFmpeg's silent Level 5.1 Main-tier `~31 Mbit/s` cap).
- **Dual-NVENC Split-Frame:** Appends `-split_encode_mode 2` on verified `AV1` and `HEVC` hardware.
- **AV1 Smaller Files (`--smaller`):** Switches `av1_nvenc` to `-tune uhq` at `CQ - 1`, saving `15–19%` size at iso-VMAF.

### 4.3 Picture Decision Rules (`src/picture.rs`) & Compact Copies (`src/share.rs`)

- **Pictures (`picture::Offer`):** Filters `[2×, 3×, 4×, 4K (Long 3840), 8K (Long 7680)]` to `> long_side` and `<= 16384 px`, deduplicating equal pixel dimensions; recommends `4×` up to `1.1 MP` and `2×` above (`<= 8192 px`). `Method::Ai` is offered for 8-bit SDR images up to `4096 px` long side (`4× <= 16384`), defaulting to `Sharp` (`strength = 100`). Formats: `PNG`, `JPEG` (`mjpeg -q:v 2 -pix_fmt yuvj444p`), `WebP` (`-quality 90`, `<= 16383 px`), `AVIF` (`libaom-av1 -crf 18 -cpu-used 6 -tiles 2x2` full-range BT.709 `yuv444p`). Alpha disables `JPEG` and `AVIF`; `can_faces()` works on **both** `Fast` and `Ai` 8-bit SDR pictures.
- **Small Copies (`src/share.rs`):** `Preset::Phone` (`<= 1080p60` H.264 `CQ 24` `-maxrate 12M` + `160k` AAC `.mp4`, HDR Hable tone-mapped; `<= 1600 px` `.jpg` for images) and `Preset::Mb25` / `Preset::Mb10` (`94%` payload budget, `48–128k` AAC, stepping `[1080..360p]` for `>= 0.06 bpp`, rejecting `< 0.035 bpp`, with up to 4 VBR size-cap retries).

---

## 5. GPU & AI Processing Pipelines (With Measured RTX 5070 Ti Benchmarks)

All benchmarks were measured on **RTX 5070 Ti (16 GB, driver 621.14) + Ryzen 7 9800X3D (32 GB DDR5) + FFmpeg 9.1 + ORT 2.0-rc.15**. Every output writes to `<name>.partial.<ext>` (`job::partial_path`) and atomically renames on completion.

### 5.1 Fast GPU Pipeline (`NVDEC → bwdif_cuda → scale_cuda → Dual NVENC`)

When `gpu_decode == true`, frames remain exclusively in GDDR7 memory (`-hwaccel cuda -hwaccel_output_format cuda`), running `bwdif_cuda=mode=send_field` (`50i→50p`, `60i→60p`) and `scale_cuda=w=W:h=H:interp_algo=lanczos:format=p010le|nv12` straight into dual NVENC. HDR10 static `Mastering Display` and `MaxCLL`/`MaxFALL` frame side data survive intact in MKV and MP4.

| 1080p60 → 4K Format | Quality | Dual-NVENC Speed | Single-NVENC | × Real Time | Bitrate (Game Clip) | Size / Hour |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| **AV1 10-bit** | `Balanced` (`CQ 34`) | **`210 fps`** | `128 fps` | **`3.5×`** | `20 Mbit/s` | `9 GB` |
| **AV1 10-bit** *(Default)* | **`High`** (`CQ 28`) | **`143 fps`** | `84 fps` | **`2.4×`** | `28 Mbit/s` | `13 GB` |
| **AV1 10-bit** | `Maximum` (`CQ 21`) | **`95 fps`** | `57 fps` | **`1.6×`** | `65 Mbit/s` | `29 GB` |
| **AV1 10-bit (`--smaller`)** | `High` (`-tune uhq`, `CQ 27`) | **`50 fps`** | — | **`0.8×`** | `~22.7 Mbit/s` (`-19%`) | `~10.5 GB` |
| **HEVC 10-bit** | `Balanced` / `High` / `Max` | **`186` / `72` / `61 fps`** | `117/45/34` | `3.1×/1.2×/1.0×` | `26` / `39` / `55 Mbit/s` | `12/17/25 GB` |
| **H.264 8-bit** | `Balanced` / `High` / `Max` | **`76` / `85` / `63 fps`** | *(1 engine)* | `1.3×/1.4×/1.1×` | `37` / `53` / `67 Mbit/s` | `17/24/30 GB` |
| **ProRes 422 HQ** / **DNxHR HQX** | 10-bit `yuv422p10le` `.mov` | **`80–82 fps`** / **`40 fps`** | *(9800X3D)* | `2.7×` / `1.3× @30p` | `~800` / `880 Mbit/s @30p` | `~360/396 GB` |

*Additional 1080p→4K AV1 High paths:* **H.264 4:2:2 60p:** `135 fps` (Blackwell NVDEC) vs `93 fps` (CPU decode) · **1080i30 → 4K60p (`bwdif_cuda`):** `144 fps` (`2.4×` RT) · **ProRes 422 HQ 25p:** `71 fps` · **HEVC HDR10 60p:** `93 fps` (pre-split-encode).

### 5.2 Chunked Pipe-Driven AI Video Pipeline (`src/job.rs`, `src/onnx.rs`)

`job::ai_span` eliminates intermediate PNGs completely, processing ~1-minute chunks (`round(fps * 60).clamp(600, 7200)` frames) over pipes:

```mermaid
flowchart LR
    Dec["Decoder FFmpeg\n-noaccurate_seek -ss (T-1s) -copyts\nfps=RATE,select='gte(t,a)*lt(t,b)'\n[lut3d] -> rgb24 pipe:1"] --> P1["4-Frame Pool\nsync_channel(4)"]
    P1 --> ORT["ORT Session (run_ref_into)\nSPAN 4x/2x (in-graph resize + yuv444p)\nOR x4plus (4x yuv444p)"]
    ORT --> Face["Optional Face ROI\nrestore_yuv444_cancellable"]
    Face --> P2["4-Frame Pool\n24.88 MB x 4"]
    P2 --> Enc["Encoder FFmpeg\nyuv444p pipe:0 -> hwupload\nscale_cuda -> Dual NVENC / MOV"]
    Enc --> Mux["ffmpeg -f concat -c:v copy\n+ Audio/Subs -> Atomic Rename"]
```

- **In-Graph Resize/YUV & Sentinel Patching (`OUT_SIZE_SENTINEL`):** Video SPAN graphs (`4xNomosUni_span_multijpg`, CC BY 4.0) take `[H, W, 3]` `rgb24` `u8`, run FP16 SPAN, resize inside the graph (`cubic` in `span4x-tensorrt.onnx`; antialiased `bilinear` in `span4x-directml.onnx` because DirectML `cubic` runs on CPU at `13 s/frame`), and emit planar **BT.709 limited-range `yuv444p` `u8`**. Before session creation, `onnx::patch_size` replaces `OUT_SIZE_SENTINEL = [1, 3, 7_777_001, 7_777_002]` in memory with `[1, 3, out_h, out_w]`. `realesrgan-x4plus.onnx` (FP16 BSD-3) outputs fixed `4×` `yuv444p` (selected via `OutputSelector`), downscaled to target by encoder `scale_cuda`.
- **TensorRT-RTX Cache vs DirectML:** Registers `NvTensorRtRtx` (`tensorrt-rtx\onnxruntime_providers_nv_tensorrt_rtx.dll`) with `nv_runtime_cache_path = %LOCALAPPDATA%\Upscaler\tensorrt-cache` (`~1 s` warm start after initial `~4 s` engine build), falling back automatically to Windows 11 `DirectML`.
- **Zero-Allocation 4-Frame Pool & Q16 BT.709 Math:** Pre-allocates `FRAME_POOL = 4` input and output `Vec<u8>` buffers recycled across reader, inference (`Upscaler::run_ref_into`), and writer threads (zero per-frame heap allocations). GUI video previews convert `yuv444p → RGBA` on CPU via Q16 fixed-point BT.709 integer math (`onnx::yuv444_to_rgba`: `C_Y = 76_309`, `C_RV = 117_489`, `C_GU = 13_976`, `C_GV = 34_925`, `C_BU = 138_440`).
- **VFR-Safe Frame Grid & Crash Resume (`job_key`):** `pipe_read_args` seeks 1 s early with `-copyts` and slices global CFR timestamp slots via `fps` + `select` so VFR phone videos stay locked to audio across chunk joins. Segments write to `upscaler-work-<16-hex-job_key>/seg-0000k.mkv` (`.mov` for NLE codecs). `job_key` hashes input path, size, `mtime`, model/EP, `use_span2x`, chunk size, FFmpeg args, **`colours.mark()`** (including `.cube` size + `mtime`), and quantized face strength. `RemoveOnDrop::resumable` sweeps `.partial` files on cancel/crash while preserving finished segments for instant resume.
- **Scratch Space & Low-Disk Fallback (`queue::video_choices`):** Enforces `need * 1.10 + 2 GiB <= free` (`2 × est_bytes` when scratch sits on the output drive). Unattended queues (`Queue` / watch / follow / phone) automatically fall back from `Method::Ai` to `Method::Fast` when scratch space is tight, preserving target resolution, codec, smoothing, and `Grade` colours!

| AI Video Path (→ 4K AV1 High) | TensorRT-RTX Speed | DirectML Speed | Peak VRAM | Visual & Performance Characteristics |
| :--- | :---: | :---: | :---: | :--- |
| **`720p60` → 4K (`SPAN 4×`, Natural)** | **`43 fps`** (`1.4×` @30p) | **`20 fps`** | **`4.2 GB`** | Retains fine grass/gravel texture (`3.6×` faster than ncnn `12 fps`). |
| **`1080i30` → 4K60p (`SPAN 4×` / `2×`)** | **`23 fps`** (`~64 fps` w/ `span2x`) | `~11 fps` | **`6.4 GB`** | Native `span2x` gives **`2.8×`** source-pixel throughput when `<= 2×`. |
| **`480p` → 4K (`SPAN 4×`, Natural)** | **`~70 fps`** | `~35 fps` | `< 3.0 GB` | Clean compression de-artifacting; faithful to soft edges. |
| **`480p` → 4K (`x4plus`, Sharp)** | **`4.2 fps`** | **`~2.1 fps`** | `5.5 GB` (`13 GB` @720p) | `~15 TFLOP`/frame; crisp reconstructed edges (`2.6×` ncnn `1.6 fps`). |

### 5.3 Tiled AI Picture Pipeline (`src/image.rs`, `src/picture.rs`, `src/preview.rs`)

- **Full-Range `Output::Rgb`:** 8-bit limited-range YUV loses precision (`220/256` grey levels, `158/256` blue levels). Pictures therefore use `span4x-rgb.onnx` (dedicated graph because adding an unused RGB head slowed video SPAN by `15%`) and the `rgb24` head of `realesrgan-x4plus.onnx`, rounding/clamping `[0, 255]` inside ONNX to prevent TensorRT uint8 wrap-around.
- **Fixed-Shape Overlapped Tiling (`~1 GB` VRAM):** Overrides dynamic dimensions (`h`, `w`) to **`768 × 768`** for Natural (`0.09 s/MP` TRT, `0.12 s/MP` DML) and **`256 × 256`** for Sharp (`0.57 s/MP` TRT, `0.85 s/MP` DML)—shrinking Sharp's VRAM from `8.7 GB` (DML `@768`) to **`~1.0 GB`** with `53 dB` PSNR parity! Tiles overlap by `OVERLAP = 32 px`, mirror-pad past borders (`image::mirror`), and blend seamlessly via the 2D corner-product linear ramp `ramp(ty, band_y) * ramp(tx, band_x)`.
- **Natural/Sharp Strength Slider (`0..=100%`) & `SEEN` Cache:** `0 < strength < 100` runs both models (`~1.1×` Sharp's time) and mixes pixels linearly (`image::mix`). Up to `4.2 MP` (`SEEN_MAX`), `job::SEEN` caches both `4×` `Arc<Rgb>` buffers in RAM so dragging the slider updates in **`< 0.4 s`**.
- **ICC Profile & Alpha Preservation:** `-filter_complex` overlays the `rgb24` AI output `[1:v]` onto the scaled original `[0:v]` (`[bg][up]overlay=format=auto`), carrying PNG/JPEG ICC profiles automatically, while splitting/Lanczos-scaling/re-merging `[0:v]`'s alpha channel (`alphaextract` → `alphamerge`).
- **Preview-Is-The-Result vs `< 1 s` `768×768` `:exact=1` Center Crop:** For photos `<= 4 MP`, the preview renders the complete output file (`PictureItem::made`) and **`Start`** saves it instantly without re-running AI. For photos **`> 4 MP`** (e.g., `12 MP` `4000×3000` → `8000×6000`: **`0.4 s` Fast, `3.4 s` Natural, `13.0 s` Sharp**), `preview::picture_crop_pair` defaults to a single `crop=768:768:x0:y0:exact=1` 1:1 center-crop preview that renders in **`< 1 s`** even on Sharp.

### 5.4 ComfyUI RIFE v4.26 Motion Smoothing (`src/smooth.rs`, `assets/comfy/upscaler_smooth.py`)

Doubles SDR video frame rates (`24→48`, `30→60 fps`, up to `1080p`) **before** upscaling:
- **Streaming `UpscalerSmooth` Node:** Replaces ComfyUI's RAM-heavy stock video nodes with an injected 183-line Python node that streams raw `rgb24` (or **`rgb48le`** for `> 8-bit` sources) from decoder FFmpeg (`Queue(4)`) through GPU `rife_v4.26.safetensors` (caching feature pyramids so each frame encodes once) into encoder FFmpeg (`Queue(8)`, `hevc_nvenc -preset p4 -cq 16 -tier high -maxrate 160M`).
- **Scene-Cut & Static Suppression (`is_cut`):** Downsamples `4×` on GPU and compares a **512-bin 3D RGB histogram** (`colours`) + spatial L1 motion (`moves`); duplicates frames instead of interpolating whenever `moves == 0` or `colours > 0.4 or (colours > 0.2 and min(moves, abs(moves - moved)) > 15.0)`.
- **Resumable 30 s Pieces & Safety:** Splits into `round(fps * 30).clamp(300, 1800)`-frame pieces, reading **`piece + 1`** frames per chunk for seamless boundary interpolation, applying `trim`/`deinterlace`/`delogo`/`lut3d` once upfront into `smoothed.mkv`. `FreeVramOnDrop` calls `POST /free` before SPAN loads, and a Win32 `SYNCHRONIZE` watchdog (`UPSCALER_PID`) kills orphaned Python servers on hard parent exit. Measured: **`12.5 s` per `480` frames at `1080p`** (~80 min for a 2-hour 1080p24 film).

### 5.5 Native ONNX Face Restoration (`src/face.rs`)

Zero-`unsafe`, zero-Python face restoration sharing `onnx::environment()`:
- **Verified 1-Click Installer (`face::install`):** Downloads OpenCV **YuNet** (`face_detection_yunet_2023mar.onnx`, MIT, `232 KB`, SHA-256 `8f2383e4...`) and **GFPGAN v1.4** (`gfpgan_1.4.onnx`, Apache-2.0, `340.3 MB`, SHA-256 `accc4757...`) via `curl.exe --proto-redir =https`, verifies SHA-256 digests under `face.partial/lock`, and moves atomically into `models/`. Automatically prefers drop-in **`codeformer.onnx`** if present (dynamically matching `f32`/`f64` fidelity weight `w = 0.5`).
- **Direct `yuv444p → 640×640` Full-Coord Detection:** `prepare_yunet_input_yuv444_into` box-averages planar `yuv444p` directly into YuNet's `[1, 3, 640, 640]` BGR buffer without converting the 4K frame. `decode_yunet` decodes strides `8, 16, 32` (`score >= 0.65`, NMS IoU `0.3`) and **rescales boxes + 5 landmarks to full 4K coordinates *before* filtering `MIN_FACE_PX = 24.0`**. Frames with 0 faces return in `< 3 ms` with **zero heap allocations and zero full-res pixel touches**.
- **Closed-Form Umeyama Alignment & 4-Corner Affine ROI (`roi_for_affine`):** Solves the exact reflection-free 2D similarity matrix $M \in \mathbb{R}^{2 \times 3}$ to canonical `512×512` `FFHQ_TEMPLATE` landmarks, projects all four `512×512` corners through $M^{-1}$ (`±2 px` margin) so tilted faces never clip, converts **only that tight `yuv444p` sub-rectangle** to `self.roi_rgb`, runs GFPGAN/CodeFormer (DirectML with CPU fallback; mid-frame `cancel.check()` before every face), and warps directly back through a **`48 px` raised-cosine feather mask** weighted by `alpha * strength` (default `0.65`, single bilinear pass).

### 5.6 Perceptual Colour Grading (`src/look.rs`) & Named Presets (`src/preset.rs`)

- **Oklab + `.cube` 3D LUT Baker (`src/look.rs`):** `Grade` combines an optional user `.cube` LUT (`1D` or `3D` up to `129³`, including Resolve `LUT_3D_INPUT_RANGE`, evaluated first via **tetrahedral interpolation**) with luminance-normalized linear-RGB `temperature` and monotonic **Oklab** `brightness`, `contrast` (cubic S-curve), and `saturation` (`-100..=100`). Bakes into a temporary `33³` (or `clamp(33, 65)`) `.cube` file (`TableFile` with two-level FFmpeg `:` and `'` path escaping: `lut3d=file='C\:/it\'\''s/a.cube':interp=tetrahedral`), applied in `gbrp10le` pre-upscale on video (`~180 fps` @ 1080p) and post-upscale `gbrp`/`gbrap16le` on pictures (`< 2.5 / 255` preview-to-encode parity). `Grade::sanitized()` + `Offer::choices_again` bitmasks gracefully strip deleted `.cube` files without losing slider grades.
- **Multi-Select Presets (`%APPDATA%\Upscaler\presets.json`):** Lockfile-backed `Preset { name, video, picture }` applies across GUI multi-selection (`Ctrl`/`Shift`/`Ctrl+A`/`FOR ALL`), CLI `--preset`, watched folders, and followed channels, adapting per file (`choices_saved`) and reporting exact incompatible features (`missed`).

---

## 6. Web Acquisition, Background Automation & Power Management

1. **Web Acquisition (`src/fetch.rs`, `src/gallery_page.rs`, `src/ingest.rs`):**
   - **Direct URLs:** Stream-copied by FFmpeg (`-c copy` for video/HLS; **`-f data`** raw byte copy for pictures so servers omitting `Content-Length` never drop files), post-verified via `Media::probe`.
   - **`yt-dlp` + QuickJS (`qjs.exe` > `deno.exe`):** Prefers lightweight `qjs.exe` (`--js-runtimes quickjs:<path>`) over `deno.exe` for YouTube signature challenges; excludes YouTube's synthetic server-upscaled streams via **`-f "bv*[format_id!$=-sr]+ba/b[format_id!$=-sr]" -S "res,fps,br"`**; supports browser profile (`Firefox`, `Edge`, `Chrome`, `Brave`) and `cookies.txt` sign-in with DPAPI lock diagnostics; kills PyInstaller process trees cleanly via `taskkill /T /F`.
   - **`gallery-dl` Multi-Image Picker:** Disambiguates non-`yt-dlp` image albums offline (`gallery-dl -E` + network-isolated `yt-dlp --ies all,-generic --proxy http://127.0.0.1:9 --simulate`), listing up to `200` images and encoding local filename + `-referer` metadata into `#upscaler-name=...&on=...`.
   - **Universal Ingest (`src/ingest.rs`):** Normalizes clipboard bitmaps (`arboard`), `.heic`/`.heif` (`heif-oxide`), `.jxr` HDR captures (`jxr` + BT.2446a/Reinhard), and HDR videos (`libplacebo` BT.2390 / `zscale` Hable) into a `10 GB` / `48 h` LRU cache (`Lineage.imported = true`).
2. **SSRF & Redirect Hardening (`check_companion_url`):** Rejects `localhost`, IPv4/v6 loopback, unspecified, link-local (`169.254.0.0/16`), the host PC's own LAN IP, hex/octal/dword IPv4 aliases (`127.1`, `0x7f000001`), and Windows DOS device stems (`CON`, `NUL.*`). Both `gallery_page` and `curl_download_direct` (manual hop loop without `-L`, up to 5 hops + 64-byte magic-header sniffing + `512 MB` cap) re-validate **every redirect hop** against `check_companion_url`.
3. **Zero-Polling `Condvar` `Chores` & `WhenDone` Power Control (`chores.rs`, `follow.rs`, `watch.rs`, `power.rs`):**
   - Single `Condvar`-timed thread coordinates: (a) **6-hour Followed Channels** (`follows.toml`, snapshotting initial videos as `seen`, skipping live premieres, pausing below `20 GB` free disk, max `10` oldest-first per check); (b) **Two-Scan Settled Watched Folder** (`watched.toml`, ingesting files once `(len, mtime)` hold still across two 5 s scans, keeping session failures in an in-memory `(Settled, preset)` map so fixing a broken preset retries without poisoning `watched.toml`); and (c) **24-hour + on-failure `yt-dlp -U`** (`yt-dlp.lock` shared-read vs exclusive-update lock).
   - **`WhenDone` (`Sleep` / `Shut down`):** Waits until local queues, daemon SSE items, phone chunked uploads (`MORE_TO_COME` 30 s grace window), `Makes`, and even the user's external ComfyUI (`users_comfy_busy`) are idle, then runs a cancellable **60 s countdown** into true S3/Modern Standby sleep (`SetSuspendState('Suspend', $false, $false)`, keeping Wake-on-LAN active) or `shutdown /s /t 0`.

---

## 7. Cross-Ecosystem Integration

1. **Two-Level GPU & 16 GB VRAM Arbitration (`src/vram.rs`):**
   - **Starvation-Free FIFO Lockfiles:** Waiting processes claim `%LOCALAPPDATA%\Upscaler\graphics-card.next` (*next in line*) before polling `graphics-card.lock`, forcing long batch queues to yield fairly at job boundaries and triggering `comfy::free_others()` (`comfy-*.port` → `POST /free`) on turn handoff.
   - **`Workload` Transitions & `Crowd` Telemetry:** `transition(current, next)` drops cached ONNX sessions (`onnx::release_kept()`) before `VideoUpscale` or ComfyUI `Edit`, keeps tile models warm across `PictureAi` batches, releases GUI ONNX models automatically when the daemon starts working, checks `>= 18 GB` free RAM (`check_ram_for`) for 9B+ models, and warns via `nvidia-smi` `Crowd` sampling when external apps leave `< 6 GB` (SPAN) / `< 13 GB` (x4plus) / `< 5 GB` (ComfyUI) free VRAM.
2. **Desktop Handover (`src/handover.rs`) & Embedded Cubiculum `finish::apply` (`src/studio/finish.rs`):**
   - Atomic `.partial → .json` letters in `%APPDATA%\<App>\inbox\` pass files bidirectionally between `upscaler-gui.exe` and `cubiculum.exe`.
   - Inside Cubiculum, `studio::finish::apply` chains `RIFE 2×` (while ComfyUI is warm) → `POST /free` → `SPAN 2×/1080p/4K` + inline `faces` (or true **`1×` native-resolution `native_face_video` / `native_face_picture_plan`** when `FinishScale::Off`), preserving `ProRes`/`DNxHR` `.mov` mastering on Film exports and keeping raw diffusion outputs with a warning if post-finishing encounters an error.
3. **Tray Daemon (`upscaler-daemon.exe`) & LAN Wire Contract (`src/server/`):**
   - Renders a procedural `32×32` `M3` tray icon (`#34D399` idle / `#F59E0B` active LED) on a `0%`-CPU `winit` `ControlFlow::Wait` message loop; registers `HKCU\...\Run\Upscaler Companion` via `reg.exe`.
   - Authenticates all `/api/v1/*` routes (`0.0.0.0:7865`, mDNS `_upscaler._tcp.local.`) with constant-time 256-bit Bearer tokens; `/api/v1/verify?nonce=<hex>` returns `HMAC-SHA256(token, nonce)` so phones verify PC identity after DHCP IP changes before sending credentials.
   - Exposes `/health` (with `wake::Target { mac, broadcast }` + `features`), `/events` (SSE merging `Queue` + `Makes`), `/ingest/link` (idempotent `X-Phone-Id`/`X-Item-Key`), `/ingest/piece` (`GET` offset, `POST` resumable chunk, `DELETE` abort), `/items/<id>/*` (RFC-7233 `Range` streaming), `/library/*`, `/follows/*`, `/diagnostics`, `/make/{photo,mask,ref}`, `/make` (`adult = false`), and dual-gated `/cubiculum/works/*` (`settings.adult && X-Cubiculum-Private: 1`). `wake::KeepAwake` holds the PC awake during phone jobs plus 5 minutes after `last_request`.

---

## 8. Open Technical Frontiers & Research Questions for Gemini Deep Research (`v1.0+`)

Please research these **six high-leverage frontiers** for Upscaler `v1.0+` on **RTX 5070 Ti (16 GB, Blackwell SM 12.0) + Ryzen 7 9800X3D + Windows 11**, citing late-2025/2026 primary sources, exact licenses, and measured GPU metrics:

1. **HDR AI Super-Resolution (PQ / HLG / ICtCp / Linear) & Dynamic HDR Metadata Pass-Through in FFmpeg 9:**
   - Today `Method::Ai`, `colours`, `faces`, and `smooth` are SDR-only, and `Media::dynamic()` only classifies `smpte2084` (`Hdr10`) and `arib-std-b67` (`Hlg`).
   - *Questions:* (a) What exact FFmpeg 9.x flags, bitstream filters, or `libdovi`/`hdr10plus` pipelines preserve **Dolby Vision (Profile 8.1 / Profile 5 RPU)** and **HDR10+ (`SMPTE 2094-40`)** dynamic metadata through `scale_cuda` and `hevc_nvenc` / `av1_nvenc` (`ITU-T T.35` OBUs) into MKV and MP4? (b) Compare native 16-bit/float PQ/HLG-trained ONNX SR models vs reversible `ICtCp` intensity `I` (or Reinhard-tonemapped luminance) upscaling with `SPAN` + Lanczos chroma scaling for 10-bit `p010le` output without highlight clipping or gamut shift.
2. **Zero-Copy GPU Device-Pointer Pipeline (`NVDEC → CUDA / ORT TensorRT-RTX IoBinding → NVENC`):**
   - `job::span_chunk` currently moves `~1.3 GB/s` of uncompressed `rgb24` and 4K `yuv444p` frames across anonymous OS pipes and PCIe between two FFmpeg processes and Rust `ort`.
   - *Questions:* (a) How much throughput (`43 fps → ? fps` on 720p→4K SPAN; `~64 fps → ? fps` on 1080p→4K `span2x`) is gained by keeping frames in GDDR7 via `ort::IoBinding` CUDA/D3D12 device memory? (b) Compare architectural trade-offs between an isolated `#[allow(unsafe_code)]` Rust crate linking `libavcodec`/`AVHWFramesContext` (`AV_PIX_FMT_CUDA`) to `ort::IoBinding`, a custom FFmpeg `vf_dnn_processing` TensorRT plugin / VapourSynth `vs-mlrt` worker, vs D3D11/CUDA IPC shared handles across child processes.
3. **Temporal Video Super-Resolution & Pre-Upscale Denoise/Deblock ONNX Models on Blackwell (`FP8` / `NVFP4`):**
   - Single-frame `SPAN` (`43 fps`) is texture-faithful while `x4plus` (`4.2 fps`, `13 GB` VRAM @720p) is `10×` slower and lacks temporal consistency; neither has a dedicated DVD/VHS deblock/dehalo stage.
   - *Questions:* (a) Which late-2026 open-weight spatial or sliding-window temporal SR architectures (**PLKSR / RealPLKSR**, **DAT-light**, **SRVGGNetCompact**, **RVRT-light**, **RealBasicVSR**, or 1-step distilled flow upscalers) reach **`>= 15–25 fps` (`720p→4K`) within `<= 8 GB` VRAM** with lower temporal flicker (tOF/tLP) than `x4plus`? (b) What speed/VRAM gains and VMAF/band-artifact costs come from Blackwell **`FP8` (`E4M3`)** or **`NVFP4`** quantization in `TensorRT-RTX`? (c) Which MIT/Apache-2.0/CC-BY pre-upscale ONNX denoise/deblock models (`SCUNet-tiny`, `NAFNet`) best clean 240p–576p web/DVD sources?
4. **Native Rust ONNX / TensorRT-RTX Motion Smoothing Replacing Python ComfyUI (`src/smooth.rs`):**
   - `Smoother motion` is the *only* Upscaler feature requiring a multi-GB Python ComfyUI install (`10 s` cold start, intermediate `smoothed.mkv` disk pass) just to run `22.7 MB` `rife_v4.26`.
   - *Questions:* (a) Can **RIFE v4.26** (or newer 2026 VFI models like **VFIMamba** / **EMA-VFI-small**) run natively as an FP16 ONNX graph in Rust `ort` on **TensorRT-RTX** and **DirectML** (evaluating `GridSample` EP support and `1080p`/`4K` fps vs PyTorch ComfyUI's `38.4` source fps)? (b) Can scene-cut detection + `2×` RIFE + `SPAN 4K` + `YuNet/GFPGAN` fuse into a single-pass Rust memory pipeline eliminating `smoothed.mkv`? (c) Does NVIDIA's Blackwell Optical Flow / FRUC SDK offer any advantage over native ONNX RIFE given its `unsafe` C-API and license?
5. **Perceptual Quality Metrics for Restored Video & Sample-Driven Per-Shot NVENC CQ Targeting:**
   - Fixed `nvenc_cq` (`AV1 34/28/21`) varies `2×–4×` in bitrate across anime vs 35mm grain, and standard VMAF over-rewards `x4plus` sharpening halos.
   - *Questions:* (a) How do **CVVDP (ColorVideoVDP)**, **VMAF NEG**, **XPSNR**, and **SSIMULACRA2** compare in 2026 for scoring encoder loss and AI hallucination/flicker? (b) At `143–210 fps` dual-NVENC speeds, can encoding three `1–2 s` GOP samples (`25%/50%/75%`) tighten `estimate.rs` size accuracy to **`±10%`** and power an `ab-av1`-style **"Target Perceptual Quality"** per-file/per-shot CQ search in `< 3 seconds`?
6. **Windows Packaging, Authenticoded CI Releases, License Compliance & Delta Auto-Updates:**
   - Users currently bypass SmartScreen on unsigned `.zip` binaries and fetch `FFmpeg` (`264 MB`), `tensorrt-rtx` (`220 MB` PyPI wheel), `yt-dlp`, `qjs`, and `gallery-dl` separately.
   - *Questions:* (a) Quote exact 2026 redistribution rules for bundling or 1-click-installing **NVIDIA TensorRT-RTX** (`TRTRTX_*.txt`) and an **LGPLv2.1+ vs GPLv3 FFmpeg 9.1** build (`NVDEC`/`NVENC`/`scale_cuda`/`bwdif_cuda`/`libplacebo`/`libsvtav1`—isolating GPL-only filters like `delogo`). (b) Compare **Microsoft Trusted Signing**, **SignPath.io**, and EV tokens for zero-SmartScreen GitHub Actions Rust releases. (c) Design an Ed25519-verified atomic/delta self-updater coordinating cleanly across `window.lock`, `daemon.lock`, and active GPU jobs.
