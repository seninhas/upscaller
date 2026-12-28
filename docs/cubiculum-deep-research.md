# Cubiculum & The Upscaler Media Ecosystem — Technical Architecture & Deep Research Dossier (`v0.8.0`)

> **Purpose of this document:** This is a self-contained technical specification of **Cubiculum** and its integration across the **Upscaler + Cubiculum + Windows Background Daemon + Android Companion** media ecosystem (as of **`v0.8.0`**, December 2026). It is designed for ingestion by **Gemini Deep Research** (and other external research systems) with no access to the local filesystem: all architectural boundaries, data schemas, AI model pipelines, VRAM coordination protocols, LAN wire contracts, measured benchmarks, and open technical frontiers are documented inline.

---

## 1. Executive Summary

**Cubiculum** is a local-first Windows 11 creative studio for generating, editing, animating, tracking, and cutting images, video clips, multi-shot storyboards, and short films from natural-language descriptions, painted masks, and reference images.

Rather than existing as an isolated diffusion wrapper, Cubiculum is one half of a tightly coupled, zero-cloud personal media ecosystem written in **100% safe Rust** (`unsafe_code = "forbid"` crate-wide) plus a native **Kotlin / Jetpack Compose Android Companion**:

1. **Cubiculum (`cubiculum.exe` & `cubiculum-cli.exe`):** Operates at generative diffusion resolutions (`~1–4 MP` images, `480p–720p @ 16–24 fps` video clips) backed by a managed headless **ComfyUI** server (`Qwen-Image-2.1`, `Wan 2.2`, `SAM 3.1`), non-destructive multi-shot **Film** assembly (`FFmpeg` + Oklab colour matching), and persistent provenance tracking (`gallery.json`).
2. **Upscaler (`upscaler-gui.exe` & `upscaler.exe`):** Takes low/medium-resolution media (including Cubiculum outputs, web downloads via `yt-dlp`/`gallery-dl`, watched folders, and phone uploads) and scales/grades/restores them to `1080p` / `1440p` / `4K` (or `2×`/`4×` photo sizes) using hardware **NVDEC → CUDA → dual-engine NVENC** (`AV1` / `HEVC` 10-bit / `H.264` / `ProRes` / `DNxHR`), **ONNX Runtime** (`SPAN` & `Real-ESRGAN x4plus` on **TensorRT-RTX** or **DirectML**), **ComfyUI RIFE v4.26** (`2×` motion interpolation), **ONNX Face Restoration** (`YuNet` + `GFPGAN v1.4` / `CodeFormer`), and **Oklab / `.cube` 3D LUT** colour grading.
3. **Chained In-Process Finishing (`src/studio/finish.rs`):** Cubiculum embeds Upscaler's finishing engine directly inside its own job runner (`studio::run`), allowing a user (on PC, CLI, or phone) to request `"Create / Storyboard / Film → RIFE 2× FPS → ComfyUI VRAM Unload → SPAN 4K + Face Restoration"` as a single unattended transaction.
4. **Always-On LAN Server & Android Companion (`upscaler-daemon.exe` + `android/`):** A windowless ~30 MB RAM / `0 MB` idle VRAM Windows system-tray daemon (or `upscaler-gui` when open) exposes an authenticated LAN HTTP/1.1 + Server-Sent Events (SSE) API. The Android app acts both as an offline-capable media ingest proxy **and** as a remote Cubiculum client—supporting finger-painted inpaint masks, remote image/animation/clip creation with chained 4K finishing (even when `cubiculum.exe` is closed), and biometric-gated browsing/streaming of Cubiculum's desktop gallery.

---

## 2. Target Hardware & Engineering Constraints

Every pipeline, memory budget, tile size, and concurrency lock in the ecosystem is tuned around a specific reference workstation while retaining graceful fallbacks (DirectML when TensorRT-RTX is absent; `libx264`/CPU encode when NVENC is absent):

| Component | Target Specification | Architectural Consequence |
| :--- | :--- | :--- |
| **GPU** | NVIDIA GeForce RTX 5070 Ti (`16 GB` GDDR7, Blackwell, 2× NVENC engines, 5th-gen Tensor cores, native 4:2:2 H.264/HEVC NVDEC, AV1 `-tune uhq`) | **16 GB VRAM ceiling** cannot hold ComfyUI diffusion weights (`11–14 GB`) and 4K TensorRT-RTX upscaling (`4.2–13 GB`) simultaneously. Requires explicit cross-process GPU locking and `POST /free` VRAM handoffs without killing Python. |
| **CPU** | AMD Ryzen 7 9800X3D (8C / 16T) | Handles 4K ProRes 422 HQ (`~80 fps`) and DNxHR HQX (`~40 fps`) encoding, 180 fps 1080p LUT filtering, streaming SHA-256 hashing, and zero-copy raw video pipes between FFmpeg and ONNX Runtime. |
| **RAM** | 32 GB DDR5 | Bounds in-memory video clip preview caches (`<= 24 fps`, `<= 240` frames at `960×540` RGBA) and recycles 4K frame buffers (`24.88 MB`/frame) via bounded channels. |
| **OS & Toolchain** | Windows 11 Pro · Rust 2024 edition (`rustc 1.89+`) · Kotlin / Android SDK 35 | `#![forbid(unsafe_code)]` and `unused_must_use = "deny"` across the entire Rust workspace; zero COM/FFI wrappers outside safe `ort` (ONNX Runtime), `eframe`/`egui`, Win32 file locks (`std::fs::File::lock`), and `tray-icon`. |
| **Design System** | `M3 · Cold Steel + Signal Red` | Shared across Windows (`egui`) and Android (Jetpack Compose): `#0F1012` canvas, `#16181B` panels, `#1E2125` controls, `#414750` Crisp Steel 1 px borders, `4 px`/`4 dp` corners, `#EF4444` Signal Red accents, `#34D399` emerald status LEDs. |

---

## 3. Ecosystem Topology & Process Model

All five Windows executables compile from a single Cargo crate (`upscaler`) so Cubiculum, Upscaler, the CLI tools, and the background LAN daemon share identical media probing, ComfyUI orchestration, VRAM locking, ONNX inference, colour science, and gallery persistence code.

```mermaid
flowchart TB
    subgraph Phone["Android Companion (Kotlin / Compose v0.8.0)"]
        PDeck["Command Deck & Share Sheet\n(Links, Photos, Videos, Offline Room Queue)"]
        PCreate["Remote CreateScreen + MaskBrushDialog\n(Picture, Masked Edit, Animate, Clip + Finish)"]
        PLib["Dual LibraryScreen\n(Phone Items | Cubiculum Gallery + Biometric Private Vault)"]
    end

    subgraph Win["Windows 11 Workstation (Shared Rust Library — unsafe_code = forbid)"]
        Server["LAN HTTP/1.1 + SSE Server (src/server/, src/make.rs)\nHosted by upscaler-daemon.exe (0 MB idle VRAM) or upscaler-gui.exe"]
        UpGui["Upscaler Studio & CLI\n(upscaler-gui.exe / upscaler.exe)\nQueue, Presets, Colours, Compare Viewer"]
        CubGui["Cubiculum Studio & CLI\n(cubiculum.exe / cubiculum-cli.exe)\nCreate, Edit, Animate, Storyboard, Film Room, Gallery"]
        Engine["Cubiculum Core Engine (src/studio/mod.rs :: studio::run)\nLineage & Content Gate -> Generate/Cut -> Finish -> Atomic Save"]
        Handover["App-to-App Handover (src/handover.rs)\nwindow.lock + %APPDATA%\\<App>\\inbox\\*.json"]
        VramLock["Cross-Process GPU Coordinator (src/vram.rs)\n%LOCALAPPDATA%\\Upscaler\\graphics-card.lock"]
    end

    subgraph Runtimes["Local GPU / Media Runtimes (100% Offline)"]
        Comfy["Headless ComfyUI Server (src/comfy.rs)\nQwen-Image-2.1 · Turbo · Qwen3.5-9B Rewriter\nWan 2.2 I2V 14B · Fun VACE 14B · TI2V-5B\nSAM 3.1 Multiplex · RIFE v4.26"]
        Onnx["ONNX Runtime (src/onnx.rs, src/face.rs)\nTensorRT-RTX / DirectML\nSPAN 4x/2x · Real-ESRGAN x4plus · YuNet · GFPGAN 1.4 / CodeFormer"]
        Ffmpeg["FFmpeg 9.1 + ffprobe (src/options.rs, src/studio/cut.rs)\nNVDEC · CUDA · Dual NVENC (AV1/HEVC/H.264) · ProRes/DNxHR · lut3d"]
    end

    subgraph Storage["Shared Local State & Filesystem"]
        CubData["%APPDATA%\\Cubiculum\\\ngallery.json · queue.json · settings.json\nfilms\\*.json · masks\\*.png · thumbs\\*.png"]
        CubOut["Pictures\\Cubiculum\\ (& Private\\)\nMetadata-stripped PNG / MP4 / MOV works"]
        UpData["%APPDATA%\\Upscaler\\\nsettings.toml · presets.json · companion.toml\nfollows.toml · watched.toml · phone-pictures.json"]
    end

    PDeck & PCreate & PLib <-->|"Bearer Auth over RFC-1918 LAN / Tailscale\nChunked Uploads · Range Media · SSE"| Server
    Server -->|"make::produce()"| Engine
    Server <-->|"Read/Favourite/Stream (403 Vault Gate)"| CubData & CubOut
    CubGui --> Engine
    UpGui <-->|"Edit in Cubiculum / Upscale"| Handover <--> CubGui
    Engine --> VramLock
    UpGui --> VramLock
    Engine --> Comfy & Onnx & Ffmpeg
    UpGui --> Onnx & Ffmpeg & Comfy
    Engine --> CubData & CubOut
    UpGui & Server --> UpData
```

### Shared Module Map

| Subsystem | Key Rust / Kotlin Files | Responsibility |
| :--- | :--- | :--- |
| **Cubiculum Studio Core** | `src/studio/mod.rs`, `gallery.rs`, `queue.rs`, `settings.rs`, `store.rs`, `content.rs`, `brush.rs` | Unified `Task` / `Request` schema, transitive safety `Lineage`, `studio::run` execution pipeline, model-affinity `Queue`, lockfile-synchronized JSON `Store`, SHA-256 `Gallery`, undoable mask `Brush`. |
| **Multi-Shot & Film Engine** | `src/studio/storyboard.rs`, `src/studio/film.rs`, `src/studio/cut.rs`, `src/look.rs` | Hot-VRAM multi-shot Wan 2.2 storyboards & clip extension; non-destructive `Film` planner (`1–100` shots, approval workflow, `Fit` dependency tracking); `Cut` FFmpeg assembler + Oklab shot colour matching & `33³` `.cube` LUT baker. |
| **Chained AI Finishing** | `src/studio/finish.rs`, `src/smooth.rs`, `src/face.rs`, `src/job.rs`, `src/options.rs`, `src/picture.rs` | Post-generation RIFE 2× frame doubling, ComfyUI VRAM release, SPAN/x4plus AI upscaling (`2×`/`1080p`/`4K`), native `1×` or upscaled ONNX face restoration, and ProRes/DNxHR packaging. |
| **ComfyUI & Diffusion Workflows** | `src/comfy.rs`, `src/create.rs`, `src/edit.rs`, `src/animate.rs`, `src/video_edit.rs`, `src/track.rs`, `src/rewrite.rs` | ComfyUI discovery, headless lifecycle, `/prompt` & `/free` control, `.safetensors` LoRA shape & tag inspection, programmatic workflow builders for Qwen-Image-2.1, Wan 2.2, SAM 3.1 subject tracking, and Qwen3.5-9B prompt rewriting. |
| **Desktop UIs & Handover** | `src/bin/cubiculum/{main,panels,canvas,works,film}.rs`, `src/bin/cubiculum-cli.rs`, `src/bin/upscaler-gui/*`, `src/handover.rs` | `egui` industrial desktop apps, full CLI automation parity, single-window lock + JSON `inbox` file passing between Cubiculum and Upscaler. |
| **GPU & LAN Companion Bridge** | `src/vram.rs`, `src/make.rs`, `src/server/{mod,routes,auth,qr,startup}.rs`, `src/bin/upscaler-daemon.rs`, `android/app/src/main/...` | Cross-process GPU file lock, VRAM crowd monitor, headless phone creation queue (`Makes`), LAN HTTP/SSE endpoints, QR/mDNS pairing, Android touch mask brush & biometric Cubiculum gallery viewer. |

---

## 4. Cubiculum's Core Architecture (`src/studio/`)

### 4.1 Everything Is a `Request` (`Task` + `source` + `Finish` + `Spot`)

Whether triggered from Cubiculum's GUI window, `cubiculum-cli`, a Film shot card, or an Android phone over Wi-Fi, every operation reduces to one serializable `studio::Request`:

```rust
pub struct Request {
    pub task: Task,
    pub source: Option<PathBuf>,      // Input picture or video (for Edit, Animate, EditVideo, Frame, Splice, Storyboard)
    pub group: Option<String>,        // Shared ID across 2–4 parallel "Takes" of the same prompt
    pub finish: finish::Finish,       // Optional chained upscale (Off | Hd | Uhd4k), RIFE 2x smooth, ONNX faces
    pub film: Option<film::Spot>,     // Optional { film_id, shot_id } binding the output to a Film shot
}
```

`Task` has **9 self-contained variants** (storing every parameter needed to reproduce the work verbatim later):

1. `Task::Picture(create::PictureChoices)` — Text-to-image (`Square 1:1`, `Portrait 3:4`, `Tall 9:16`, `Landscape 4:3`, `Wide 16:9`), `Fast` or `Best`, optional LoRA, and optional **subject reference pictures** (`refs: Vec<PathBuf>`).
2. `Task::Clip(create::ClipChoices)` — Text-to-video (`2 s`, `3 s`, or `5 s` at `480p`/`720p`, `Fast`/`Best`, negative prompt, optional LoRA).
3. `Task::Edit(edit::Choices)` — Instruction-guided image edit with optional grayscale PNG `mask`, optional bounding box `area` (`Fill a box`), up to `9` additional reference images (`refs`), `Fast`/`Best`, and LoRA.
4. `Task::Animate(animate::Choices)` — Image-to-video (`Wan 2.2`), `2 s` / `3 s` / `5 s`, `480p` / `720p`, `Fast` / `Best`, optional `end_frame` target image, LoRA, and selectable Wan 2.2 backend.
5. `Task::EditVideo(video_edit::Choices)` — AI video-to-video or masked video inpainting on a `<= 5.0 s` window (`start`, `duration`), optional static PNG mask or SAM 3.1 tracked video mask (`place`), optional `ref_image`, strength (`0.1..=1.0`), and backend (`Wan 2.2 Fun VACE 14B` or `Lucy Edit`).
6. `Task::Frame { at: f64 }` — Exact timestamp frame extraction from a video into a gallery picture (for editing a keyframe and animating or referencing it).
7. `Task::Splice { clip, start, duration, mask }` — Non-destructive re-insertion of an edited video segment back into the full-length original video (compositing only the masked/tracked region at native resolution when `mask` is present, preserving outside pixels and original audio).
8. `Task::Storyboard(storyboard::StoryboardChoices)` — `1..=8` sequential Wan 2.2 shots (`Shot { prompt, length, end_frame }`) chained in a single hot-VRAM session, optionally starting from `Request.source` (a picture) or `prepend_clip` (1-click **`EXTEND`** of an existing video).
9. `Task::Film(cut::Cut)` — Full multi-shot film assembly (`pieces`, frame rate, target dimensions, per-piece Oklab colour stats, global `Look`/`.cube` LUT, and output codec `MP4` / `ProRes` / `DNxHR`).

### 4.2 The Single Execution Funnel (`studio::run`)

Every job executes through `studio::run(s: &Studio, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Work>`:

1. **Path Normalization & Input Verification:** Resolves `Task::Film` relative paths and verifies all input files (`source` + `task.inputs()`) still exist on disk.
2. **Provenance & Safety Gate (`lineage` + `allowed`):** Walks the gallery DAG transitively to compute `Lineage { parents, imported, adult, minor }` and enforces content rules before touching the GPU (see Section 8).
3. **Generation (`make`):** Runs the ComfyUI workflow or FFmpeg operation into `s.scratch`, producing a `Raw { path, model, warning, span, place }`.
4. **Chained AI Finishing (`finish::apply`):** If `request.finish.is_active()`, executes RIFE 2× smoothing, frees ComfyUI VRAM, and runs Upscaler's SPAN/x4plus + ONNX Face Restoration pipeline. Crucially, if finishing fails for a non-cancellation reason (e.g., disk/tool hiccup after a 4-minute video generation), `studio::run` preserves the raw generated work with an attached `warning` rather than discarding minutes of diffusion work.
5. **Metadata-Stripped Atomic Save (`save`):**
   - **Pictures:** Pure-Rust PNG chunk filter strips all `tEXt`, `zTXt`, and `iTXt` chunks (guaranteeing ComfyUI workflow graphs and prompts never leak inside exported files, reinforced by launching ComfyUI with `--disable-metadata`).
   - **Videos:** Remuxes via `ffmpeg -map 0 -map_metadata -1 -c copy -movflags +faststart` into `<name>.partial.<ext>` before atomic rename into `Pictures\Cubiculum\` (or `Pictures\Cubiculum\Private\` when `adult == true`).
6. **Gallery & Film Registration:** Computes a cached SHA-256 fingerprint, appends the `Work` record to `%APPDATA%\Cubiculum\gallery.json` under an exclusive file lock, and—if `request.film` is set—atomically updates the target `Film` (`Films::show_take`) even if the user closed the Film tab while the job was queued.

### 4.3 Model-Affinity Queue (`src/studio/queue.rs`)

Loading a 14B diffusion model from SSD into VRAM takes `20–35 s`—longer than many generation jobs themselves (`3.7–9 s` for a picture). Cubiculum's `Queue` groups tasks into three `model_family` classes:
- `"picture"` (`Task::Picture`, `Task::Edit` → Qwen-Image-2.1)
- `"animate"` (`Task::Animate`, `Task::Storyboard` → Wan 2.2 I2V)
- `"video"` (`Task::Clip`, `Task::EditVideo` → Wan 2.2 Fun VACE / TI2V)
- `None` (`Task::Frame`, `Task::Splice`, `Task::Film` → FFmpeg only)

When selecting the next waiting job (`Queue::start_next`), if a waiting job further back matches `self.loaded` (the currently resident model family), it jumps ahead—**up to `AHEAD = 4` times** before the oldest waiting job is guaranteed to run (preventing starvation). Manual user reordering (`↑` / `↓`) immediately sets `ahead = AHEAD` so explicit user order wins. `queue.json` persists across restarts; any job in `State::Running` at exit reverts cleanly to `State::Waiting`.

### 4.4 Lockfile-Synchronized Store & Content-Addressed Gallery (`store.rs`, `gallery.rs`)

Because `cubiculum.exe`, `cubiculum-cli.exe`, `upscaler-gui.exe`, and `upscaler-daemon.exe` can read and update `%APPDATA%\Cubiculum\{gallery,films,settings}.json` concurrently:
- **`Store`** coordinates every read and read-modify-write via a sibling `.lock` file (`std::fs::File::lock_shared()` for readers, `File::lock()` for writers) and writes to `.partial.json` with a bounded retry loop on `std::fs::rename` (handling transient Windows Defender / indexer `ERROR_ACCESS_DENIED` locks). Corrupt JSON is never silently overwritten with defaults.
- **Tamper-Aware Provenance (`gallery::made_here`):** Every `Work` stores its `sha256` (with an in-memory `(path, len, mtime) -> sha256` cache so multi-GB ProRes cuts aren't re-hashed repeatedly). When a file from `Pictures\Cubiculum` is fed back into a new job, `made_here` verifies its SHA-256 still matches: if the user overwrote that filename externally with a real photograph, it no longer matches `Work.sha256` and is automatically treated as `imported = true`.

---

## 5. Generative & Editing Pipelines (ComfyUI Integration)

Cubiculum does not bundle model weights (respecting `Qwen-Image-2.1`'s non-commercial research/evaluation license and keeping the app binary ~33 MB). Instead, `src/comfy.rs` auto-discovers the user's local **Comfy Desktop** installation (or custom paths in `upscaler.toml`) and manages a dedicated headless ComfyUI Python server on an ephemeral localhost port.

### 5.1 Supported Model Matrix & Measured RTX 5070 Ti Performance

| Capability | Model(s) Discovered in ComfyUI | Precision / VRAM | Measured Speed (RTX 5070 Ti 16 GB) |
| :--- | :--- | :--- | :--- |
| **Text-to-Image (Fast, Turbo)** | `qwen_image_2.1_turbo_int8_convrot` + `Qwen3-VL-8B` | INT8 (`~10 GB`) | **`3.7 s`** / 1 MP image (8 steps; cleanest lettering) |
| **Text-to-Image (Fast / Best)** | `Qwen-Image-2.1` base + `Qwen3-VL-8B` | FP8/BF16 (`~11 GB`) | **`9.7 s`** (Fast, 25 steps) · **`27 s`** (Best, 40 steps); used automatically when a LoRA is active |
| **Instruction Image Edit** | `Qwen-Image-2.1` (+ optional mask & `1–9` refs) | `~11 GB` | **`5–9 s`** (Fast, 8 steps) · **`39 s`** (Best, 40 steps); `27 s` / `62 s` / `135 s` cold-start with `1` / `4` / `9` refs |
| **Prompt Rewriter ("Write it out")** | `qwen3.5_9b_qwen_image_2.1_pe_i2i` | `9.5 GB` | **`13–53 s`** (image edits) · **`15–90 s`** (video clips) |
| **Image-to-Video (`Animate` / `Storyboard`)** | `wan2.2_i2v_high_noise_14B_fp8_scaled` + `low_noise` (+ 4-step Lightning/LightX2V LoRA), or community single-file uncensored Wan 2.2 checkpoints, or `Wan2.2-TI2V-5B` | FP8 (`12–14 GB`) | **`~45 s`** warm (`3 s` @ `480p`, 4-step Fast) |
| **Text-to-Video & Video Edit** | `wan2.2_fun_vace_14B_fp8_scaled` (+ 4-step LoRA) or `Lucy Edit` | FP8 (`12–14 GB`) | **`83 s`** cold / **`~45 s`** warm (`3 s` @ `480p`, Fast) · **`~4–6 min`** (Best) |
| **Video Subject Tracking ("Follow it")** | `sam3.1_multiplex_fp16` (`checkpoints/`) | FP16 (`1.7 GB` disk) | **`+~8 s`** overhead on a `3 s` video edit |
| **Motion Smoothing (`Finish` / Upscaler)** | `rife_v4.26.safetensors` (`frame_interpolation/`) | `~23 MB` disk | Doubles `16 → 32 fps` or `24 → 48 fps` (`~1.5×` realtime at 1080p) |

### 5.2 Key Diffusion Pipeline Engineering Details

1. **Content-Salted Edit Noise Seed (`noise_seed` in `src/studio/mod.rs`):**
   - Early testing revealed a subtle failure mode: when a picture generated in Cubiculum with `seed = 42` was immediately edited with the default `seed = 42`, starting diffusion from the identical initial Gaussian noise tensor caused harsh artifacts and ignored the edit instruction.
   - Cubiculum hashes the first 48 bits of the source file's SHA-256 into `seed` modulo `2^53 - 1` (ComfyUI's JavaScript IEEE-754 integer ceiling). Edits remain 100% deterministic for the same `(file, seed)` while never colliding with the creation noise.
2. **Up-Close Masked Image Editing (`src/edit.rs`, `src/studio/brush.rs`):**
   - Rather than running full-image diffusion and losing resolution on small edits, when a user paints a localized mask (e.g. changing a sign or removing a distant object), `edit.rs` crops a padded context window around the mask bounding box, runs Qwen-Image-2.1 at full latent density on that region, and composites *only* the painted area back over the untouched original via FFmpeg (`gblur` soft feathering + `alphamerge` + `overlay`). Every pixel outside the feathered brush stroke stays bit-for-bit identical to the source.
3. **Zero-Execution `.safetensors` LoRA Compatibility (`comfy::lora_fit`):**
   - Before ComfyUI ever loads a LoRA, Cubiculum reads only the 8-byte length prefix + JSON tensor header of both the active diffusion checkpoint and every `.safetensors` file in `models/loras/`.
   - It matches `lora_A`/`lora_B` and `lora_down`/`lora_up` tensor shapes against the base model (including Qwen-Image-2.1's fused `img_mlp.gate_up.weight` half-dimension split), greying out incompatible LoRAs (e.g. SDXL/Flux LoRAs when Qwen or Wan 2.2 is selected) and warning when only a subset of layers match.
4. **Prompt Rewriting Findings (`src/rewrite.rs`):**
   - Empirically benchmarked across 12 image edits and 12 video prompts: for **images**, rewriting unlocks accurate rendered typography (e.g. poster titles) and cardinality constraints (*"only one boat"*); for **clips**, rewriting dramatically improves multi-action recall (balloons taking off, snow falling, candles being blown out) where switching from `Fast` (45 s) to `Best` (5–6 min) failed to add the missing motion. Both the user's short prompt and the rewriter's expanded text pass through `studio::allowed`.
5. **SAM 3.1 Video Subject Tracking & Masked Splice (`src/track.rs`, `src/video_edit.rs`):**
   - The user paints a rough mask or box on **frame 0** of a `<= 5 s` video window and can click **`TRY IT`** to preview tracking in ~8 s before running Wan 2.2 VACE.
   - `track.rs` distinguishes brief occlusions/blinks from losing the subject: if SAM 3.1 loses the subject for a sustained span, it aborts early and reports the exact timestamp instead of hallucinating an unmasked edit.
   - When **`Put back into the video`** (`Task::Splice`) runs with a static or tracked mask, FFmpeg composites only the masked pixels back onto the full-resolution source clip across `[start, start + duration]` and stream-copies/splices the surrounding video and original audio track.

---

## 6. Long-Form & Narrative Video: Storyboards, Clip Extension & The Film Room

Single diffusion video passes on 16 GB VRAM top out around `5 seconds` (`81` frames at `16 fps`, satisfying Wan 2.2's `4n + 1` latent frame rule). Cubiculum provides two distinct architectures for breaking past the 5-second ceiling:

### 6.1 Fast Linear Chaining: `EXTEND` & `Task::Storyboard` (`src/studio/storyboard.rs`)
- **Use case:** Immediate `10–30+ s` continuous clips (`1..=8` shots) or 1-click **`EXTEND`** on any gallery clip.
- **Hot-VRAM Execution:** Acquires a single ComfyUI server lease for all `N` shots so Wan 2.2 14B loads once.
- **Frame Continuity & Zero-Freeze Concat:**
  - Shot $k$ extracts the exact final decoded frame of Shot $k-1$ (or `prepend_clip`) via `video_edit::extract_last_frame` (`ffmpeg -sseof -0.15 ... -update 1` with duration fallback).
  - Because Wan 2.2 I2V's frame `0` reproduces its `start_image`, naively concatenating shots causes a visible 1-frame freeze (`62.5 ms` stutter at 16 fps) at every cut. `storyboard::join_shots_args` applies `trim=start_frame=1,setpts=PTS-STARTPTS` on all continuation segments (including Shot 1 when extending `prepend_clip`), normalizes anamorphic SAR (`scale=trunc(iw*sar/2)*2:ih,setsar=1`) and VFR frame rates (`1..=120 fps`), preserves any audio track on `prepend_clip` (padding silence across newly generated extensions via `apad`), and encodes with `h264_nvenc` (`+faststart`).

### 6.2 Non-Destructive Short Filmmaking: The `FILM` Room (`src/studio/film.rs`, `src/studio/cut.rs`, `src/look.rs`)

Storyboards run all shots in one batch; **Films** (`%APPDATA%\Cubiculum\films\<id>.json`, up to `100` shots) separate **planning**, **art direction**, **shot generation**, **editorial trimming**, and **colour grading** so individual shots can be redone without re-rendering the rest of the film:

```mermaid
flowchart LR
    Plan["1. Plan Shots (1..100)\n• Start::Picture (hard cut)\n• Start::CarryOn (from prev end)\n• Start::Own (user/gallery video)"] --> Stills["2. Batch Stills (~4-9s each)\nQwen-Image-2.1 + shared Film.style\nEdit or re-roll individual stills"]
    Stills --> Approve["3. Human Approval Gate\nUser clicks APPROVE on stills\nbefore expensive video diffusion"]
    Approve --> Clips["4. Render Clips (Wan 2.2)\nEach take saved as a Gallery Work\ntagged with Spot { film, shot }"]
    Clips --> Cut["5. Timeline Trim & Reorder\nDrag shot order & off_start/off_end\nDependency tracker flags OUT OF DATE"]
    Cut --> Grade["6. Oklab Shot Match & Look\nMatch shots to reference shot\n+ 8 Oklab presets + .cube 3D LUT"]
    Grade --> Export["7. PLAY Draft or Full EXPORT\nMP4 (NVENC) | ProRes 422 HQ | DNxHR HQX\n+ Optional Chained Finish (RIFE + 4K + Faces)"]
```

- **Decoupled Storage via `Spot`:** A `Film` JSON file stores only shot descriptions, trim offsets (`off_start`, `off_end`), colour settings, and selected `Work` IDs. Every generated still and clip is an ordinary `Work` in `gallery.json` tagged with `Spot { film, shot }`. Deleting a film plan never deletes the works made for it; background jobs finishing while the Film tab is closed automatically bind to their shot.
- **Explicit Staleness State Machine (`Fit`):** Cubiculum never silently discards or auto-regenerates expensive clips. Each shot computes `still_fit` and `clip_fit` live against `works`:
  - `Fit::Missing` — No take rendered yet.
  - `Fit::Good` — Matches current prompt, approved still, and (for `Start::CarryOn`) starts within `0.03 s` (half a frame) of the preceding shot's trimmed end (`length - before.off_end`).
  - `Fit::Changed` — Prompt, film `style`, or duration changed since this take was rendered.
  - `Fit::OutOfDate` — The approved picture changed, the preceding `CarryOn` shot was re-trimmed or replaced, or trimming left `< 0.1 s`. A single **`REMAKE N OUT OF DATE`** button queues only the invalidated shots.
- **Perceptual Shot-to-Shot Colour Matching (`src/look.rs`):**
  - Different diffusion seeds or mixed user clips often drift in exposure and colour cast. When the user designates one shot as `match_to`, `cut.rs` samples frames from each shot (`Stats::measure`) and computes mean and standard deviation in **Oklab** perceptual colour space `(L, a, b)`.
  - It constructs a bounded Reinhard-in-Oklab transfer (clamping lightness/chroma shift and gain so a deliberately dark night shot moves closer to the reference's palette without blowing out into daylight), composes it with any user `.cube` LUT (up to `129³`, evaluated via tetrahedral interpolation) and one of 8 Oklab film looks (`Warm`, `Cool`, `Film`, `Muted`, `Vivid`, `Night`, `Mono`) scaled by `strength ∈ [0, 1]`, and bakes the combined transform into a temporary `33×33×33` `.cube` table applied by FFmpeg's `lut3d=interp=tetrahedral` in a single pass.
- **NLE-Ready Mastering (`MP4` vs `ProRes` / `DNxHR`):**
  - Standard exports produce stream-ready H.264 `.mp4` (`+faststart`).
  - Selecting **`PRORES`** (`prores_ks`, Profile 3 / 422 HQ, 10-bit `yuv422p10le`) or **`DNXHR`** (`dnxhd`, `dnxhr_hqx`, 10-bit `yuv422p10le`) with frame rate override (`24`, `25`, or `30 fps`) produces an edit-grade `.mov` with uncompressed PCM audio (`pcm_s16le`) for DaVinci Resolve, Premiere Pro, Final Cut Pro, or Avid.

---

## 7. Ecosystem Integration Mechanics

### 7.1 Chained Post-Generation AI Finishing (`src/studio/finish.rs`)

Diffusion models excel at semantic synthesis at `480p–720p` (`16 fps`) and `1–2 MP`, whereas spatial super-resolution, temporal interpolation, and facial detail recovery are far faster and cleaner in specialized models. Attaching `Finish { scale: Off | Hd | Uhd4k, smooth: bool, faces: Option<f32> }` to any Cubiculum request chains Upscaler's engine directly inside `studio::run`:

1. **Step 1 — Temporal Doubling (`smooth::run` while ComfyUI is warm):**
   - For clips (`< 40 fps`) with `finish.smooth = true`, runs `rife_v4.26.safetensors` inside the already-running ComfyUI server (`16 → 32 fps` or `24 → 48 fps`), suppressing interpolation across hard scene cuts.
2. **Step 2 — Explicit VRAM Handoff (`comfy::free_vram()`):**
   - Sends `POST /free` (`{"unload_models": true, "free_memory": true}`) to ComfyUI, releasing `11–14 GB` of diffusion/RIFE weights in `< 1 s` while keeping the Python server process alive for the next job.
3. **Step 3 — Spatial Super-Resolution (`SPAN` / `x4plus` on TensorRT-RTX or DirectML):**
   - **Pictures:** `Hd` → `2×` (`span2x` or `span4x-rgb` downsampled), `Uhd4k` → `4K` long side (`3840 px`), tiled in `onnx.rs` (`~1 GB` VRAM) preserving ICC colour profiles and alpha channels.
   - **Clips:** `Hd` → `1080p` short side, `Uhd4k` → `2160p` short side. FFmpeg decodes raw frames over a pipe into recycled 4-buffer Rust frame pools (`Upscaler::run_ref_into`, zero heap allocations per 4K frame), runs SPAN on TensorRT-RTX (`~43 fps` 720p→4K), and pipes straight into NVENC (or ProRes/DNxHR when finishing a Film export for NLEs).
4. **Step 4 — Native ONNX Face Restoration (`src/face.rs`):**
   - Can run inline on every upscaled 4K frame **or** at true `1×` native resolution (`native_face_video` / `native_face_picture_plan`) when `FinishScale::Off` (`Raw + Faces`) or already-1080p/4K media is used.
   - **Pipeline:** Box-averages the full frame directly into **YuNet** (`face_detection_yunet_2023mar.onnx`, MIT, 228 KB) at `640×640`, decodes multi-stride (`8, 16, 32`) anchor-free detections + 5 facial landmarks in full output coordinates (`>= 24 px` faces), computes a closed-form **2D Umeyama similarity transform** $M \in \mathbb{R}^{2 \times 3}$ to canonical `512×512` FFHQ landmarks, projects the 4 corners of `[0..511]^2` through $M^{-1}$ to extract an exact clip-free BT.709 `yuv444p`↔`rgb24` ROI (touching zero background pixels on 4K video!), runs **GFPGAN v1.4** (`gfpgan_1.4.onnx`, Apache-2.0, 1-click SHA-256 verified installer) or user-dropped **CodeFormer** (`codeformer.onnx`, dynamic `w` fidelity scalar), and warps directly back into the frame through a `48 px` cosine-feathered mask weighted by `alpha * strength` (avoiding double-bilinear resampling blur).

### 7.2 Desktop App-to-App Handover (`src/handover.rs`)

Cubiculum and Upscaler maintain a strict UI separation of concerns (generative studio vs batch mastering/download queue) while feeling like one suite:
- Each GUI claims an OS file lock on `%APPDATA%\<AppName>\window.lock`.
- Clicking **`Upscale`** on a work in Cubiculum calls `handover::open_in("%APPDATA%\Upscaler", "upscaler-gui.exe", &[work.file])`; clicking **`Edit in Cubiculum`** in Upscaler does the reverse.
- `handover::send` writes `[ "C:\\...\\file.png" ]` to `%APPDATA%\<TargetApp>\inbox\<20-digit-unix-ms>-<pid>.partial` and atomically renames it to `.json`. If the target app isn't running (`Window::claim` succeeds momentarily), `open_in` spawns the sibling `.exe`; the open window polls `inbox/` once per second (`handover::LOOK`), ingests the files in timestamp order, and brings itself to the foreground.

### 7.3 Two-Level GPU & 16 GB VRAM Arbitration (`src/vram.rs`, `src/comfy.rs`)

Because five different executables (`cubiculum`, `cubiculum-cli`, `upscaler-gui`, `upscaler`, `upscaler-daemon`) can run simultaneously on one 16 GB GPU:
1. **Cross-Process Turn Lock (`%LOCALAPPDATA%\Upscaler\graphics-card.lock`):**
   - `vram::turn()` / `vram::alone()` acquires an exclusive OS file lock on `graphics-card.lock` (cancellable while waiting, displaying `"Waiting for the other job"` in the UI). If the user starts a 4K batch in Upscaler while a Film is rendering in Cubiculum, the second program queues cleanly at the OS lock boundary and automatically proceeds the instant the first releases the lock (even on a hard process crash, since Windows releases file locks on handle close).
2. **Cross-Process ComfyUI Port & State File (`%LOCALAPPDATA%\Upscaler\comfy-*.port`):**
   - Records the active headless ComfyUI localhost port, owning PID, and whether weights are currently resident in VRAM, allowing `vram::claim_video_upscale()` or `claim_picture_ai()` to issue `POST /free` before allocating TensorRT-RTX engines, and automatically shutting down idle ComfyUI servers after `5 minutes` (Cubiculum GUI) or `10 minutes` (phone companion server).
3. **External VRAM Crowd Telemetry (`vram::glance` / `Crowd`):**
   - Periodically samples `nvidia-smi` when the suite's own models are unloaded. When external applications (e.g. a game or browser tabs) leave `< 5.0 GB` free VRAM for Cubiculum (`< 6.0 GB` for SPAN video, `< 13.0 GB` for x4plus Sharp video), the UI surfaces a live non-blocking warning explaining the expected PCIe paging slowdown (`1.25×` at 4.4 GB free, `2×` at 1.1–2.4 GB free).

### 7.4 Headless Phone Creation & Dual-Gated Cubiculum Gallery (`src/make.rs`, `src/server/`, `android/`)

The Windows companion server (`upscaler-daemon.exe` at login, or `upscaler-gui.exe`) integrates Cubiculum over LAN HTTP/1.1 + SSE (`Authorization: Bearer <256-bit-token>`, guarded on Android by `LanGuard` RFC-1918 / link-local / `.local` / Tailscale CGNAT `100.64.0.0/10` host validation and Android Keystore AES-256-GCM token storage):

1. **Zero-Window Remote Creation (`make::Makes`):**
   - **Android `CreateScreen` + `MaskBrushDialog`:** Users choose `PICTURE`, `EDIT PHOTO` (with a fullscreen 1-finger Signal Red touch mask brush + 2-finger pinch/pan zoom that rasterizes an aspect-matched `<= 1024 px` white-on-black grayscale PNG mask), `ANIMATE` (`Wan 2.2`, `2s`/`3s`/`5s`), or `CLIP` (text-to-video), plus `FINISH` (`Raw` / `2× · 1080p` / `4K`, `Smooth 2× FPS`, `Restore Faces`).
   - **Offline-Resilient Sync (`PendingIngestDb` Room v7 + `IngestWorker`):** If the user is away from home Wi-Fi, the prompt, staged photo, and staged mask PNG are persisted locally in Room (`WorkManager` `NetworkType.UNMETERED`). Upon reconnecting to home Wi-Fi, `IngestWorker` uploads the photo (`POST /api/v1/make/photo`, chunked/resumable), uploads the mask (`POST /api/v1/make/mask`, PNG-magic verified, race-safe against `DELETE /api/v1/ingest/piece`), and submits `POST /api/v1/make`.
   - **Task-Specific Model Validation & Unified Output:** `Makes::ask` validates that the specific ComfyUI models required for that task (`Qwen-Image-2.1` vs `Wan 2.2 I2V` vs `Wan 2.2 VACE`) are installed (`HTTP 422` immediately if missing), queues the job (`ID >= 2^40` so IDs never collide with Upscaler's queue, merged into `upscaler-daemon`'s tray LED & SSE stream), and executes `make::produce` → `studio::run`. The finished image or MP4 lands **simultaneously** in the PC's `Pictures\Cubiculum` (`gallery.json`) and in the phone's `SENT BY PHONE` library.
2. **Remote Cubiculum Gallery & Dual-Lock `Private/` Vault (`/api/v1/cubiculum/works/*`):**
   - Android's `LibraryScreen` switches between **`SENT BY PHONE | CUBICULUM`**, routing `cub:<work_id>` items transparently through ExoPlayer video streaming (HTTP `Range` + `ETag`), `16384×16384` tiled `BitmapRegionDecoder` photo zoom (`ZoomablePicture`), `★` favourite toggling (`POST .../favourite`), and `MediaStore` saving (`SaveWorker`).
   - **Strict Dual-Gate Vault Security:** Works with `adult == true` are completely omitted from `GET /api/v1/cubiculum/works` and return `HTTP 403 Forbidden` on `/thumbnail`, `/file`, and `/favourite` unless **both**:
     1. Adult Content is currently enabled on the PC (`%APPDATA%\Cubiculum\settings.json` `adult == true`), **and**
     2. The phone user unlocks the session via Android's system credential/biometric prompt (`KeyguardManager`), which attaches `X-Cubiculum-Private: 1`.
   - Private streams emit `Cache-Control: no-store`, Android sets `WindowManager.LayoutParams.FLAG_SECURE` on `PlayerActivity` (blocking Recents screenshots), isolates temporary private views under `cacheDir/shared/private/`, and automatically re-locks + purges memory/disk caches the instant the app leaves the foreground.

---

## 8. Safety, Provenance & Privacy Architecture (`src/studio/content.rs`)

Because Cubiculum wraps local uncensored-capable open-weight models (including community Wan 2.2 checkpoints and arbitrary user LoRAs), safety and consent rules are enforced structurally at the `studio::run` choke point rather than relying on cloud moderation:

1. **Unconditional Minor Protection (`content::NEVER` + Transitive `Lineage.minor`):**
   - Any prompt, negative prompt, or LoRA training tag (`ss_tag_frequency` parsed directly from `.safetensors` metadata headers) combining minor/youth indicators with sexual, undressing, or revealing terms is unconditionally rejected (`adult_on` cannot override it).
   - **Multi-Step & Film-Shot Transitivity:** Benign depictions of children (e.g. *"a 10-year-old child in a park"*) are allowed, **but** the resulting `Work` persists `minor: true` and `studio::lineage` walks `Work.parents` transitively across the entire ancestor graph (cycle-safe). Any downstream `Edit`, `Animate`, `EditVideo`, `Picture` reference, or `Storyboard` continuation on a minor-lineage work sets `Asked.from_minor = true` and blocks sexual/revealing follow-ups across arbitrary N-step chains. In `Film`, `check_shot_safety` evaluates `shot.picture + shot.motion + film.style + film.negative + LoRAs` (plus `CarryOn` ancestors) together before generating even the still frame.
2. **Non-Consensual Real-Person Protection (`Lineage.imported`):**
   - Even when the user explicitly enables Adult Content (18+ opt-in, off by default), adult generation is permitted **only for synthetic works created from scratch inside Cubiculum** (`imported == false` across every ancestor, source, reference picture, and Film clip). Any imported photograph or video—or any gallery file whose SHA-256 no longer matches its recorded creation hash—sets `imported = true` transitively and refuses adult prompts/LoRAs.
3. **Hard Boundary on Remote Phone Creation:**
   - `make.rs` hardcodes `adult = false` on both `Wanted::request` and `make::produce`, regardless of the PC's Cubiculum settings.
4. **Zero-Trace Vault Toggle & Metadata Stripping:**
   - Turning Adult Content off in Cubiculum (`App::turn_off_adult`) immediately purges private works from active stages, selections, reference slots, look caches, and queue prompt previews, while LAN endpoints drop `private_locked_count` to `0`. All saved PNGs and MP4/MOVs have generation metadata stripped before hitting disk.

---

## 9. Known Limitations & Open Technical Frontiers (For Deep Research)

When analyzing Cubiculum and its ecosystem for architectural improvements, model upgrades, or next-generation features (`v0.9.0+`), the following constraints and open problems represent the highest-leverage areas for investigation:

1. **Silent AI Films — Local Audio, Foley, Dialogue & Music Generation (`Film` / `Cut`):**
   - Currently, generated Wan 2.2 clips and Film cuts are silent (only user-supplied `Start::Own` clips carry audio, padded with silence across generated shots).
   - *Research frontier:* What open-weight video-to-audio / Foley / ambient SFX models (e.g., **MMAudio**, **FoleyCrafter**, **V2A**, **Stable Audio Open**, **AudioLDM 2**) and local speech/dialogue models (e.g., **Qwen3-TTS**, **F5-TTS**, **Kokoro**, **Chatterbox**) fit comfortably in a sequential `16 GB VRAM` ComfyUI or ONNX Runtime pipeline on Windows, what are their exact licenses, and how should `Film` / `cut.rs` structure multi-track audio timelines (bed music + per-shot foley + dialogue + EBU R128 loudness normalization / sidechain ducking + J/L-cut crossfades)?
2. **Multi-Shot Identity, Wardrobe & World Consistency Across `Film` Cuts:**
   - While `Start::CarryOn` preserves frame-to-frame continuity across continuous takes and `Task::Picture` accepts reference images (`refs`), hard cuts (`Start::Picture` on Shot 1 vs Shot 5) still rely on text prompts (`Film.style`) + manual `--ref` selection to keep characters and locations consistent.
   - *Research frontier:* Best local practices on `Qwen-Image-2.1` + `Wan 2.2` (or newer late-2026 open image/video models fitting `16 GB VRAM` in FP8/INT8/GGUF) for persistent **Cast / Location sheets** inside `Film` (automatic multi-angle character turnaround sheets, VACE multi-reference conditioning, IP-Adapter / Phantom / SkyReels / FramePack / LTX-Video / HunyuanVideo alternatives, and identity-drift scoring).
3. **Diffusion Speed & Prompt Adherence on Blackwell (`RTX 5070 Ti` SM 12.0):**
   - `Wan 2.2 14B FP8` with 4-step Lightning takes `~45 s` per `3 s` `480p` clip, and sometimes drops secondary actions unless `Write it out` (`15–90 s` extra for Qwen3.5-9B) is run first.
   - *Research frontier:* Practical speed/quality gains on Blackwell consumer GPUs in ComfyUI or native Rust/C++ runtimes (`stable-diffusion.cpp`, `SageAttention 2+`, `TeaCache` / `First-Block Cache`, `torch.compile` on Windows, FP4/NVFP4 quantization native to Blackwell Tensor Cores, or newer compact prompt rewriters that run in `< 3 s` instead of `15–90 s`).
4. **Camera Motion & Spatial Control in `Animate` / `Film`:**
   - Camera movement is currently specified purely through natural-language prompts (which diffusion models occasionally interpret inconsistently, e.g., panning the camera while freezing vehicle motion).
   - *Research frontier:* Explicit camera-trajectory LoRAs / VACE depth/pose/optical-flow control nets for `Wan 2.2` that could be driven by simple 2D UI arrows/paths in Cubiculum's canvas without requiring technical 3D gizmos.
5. **Color Pipeline & HDR Interoperability:**
   - Cubiculum's generative models (`Qwen-Image-2.1`, `Wan 2.2`), ONNX SPAN/GFPGAN models, and `look.rs` `33³` Oklab `.cube` LUTs operate in 8-bit/float SDR (`sRGB` / `BT.709`). HDR phone clips (`HLG` / `PQ` Dolby Vision from modern smartphones) must currently be tone-mapped to SDR in Upscaler before entering Cubiculum `Film` cuts (`cut.rs` normalizes SDR colour matrices `BT.601`↔`BT.709` and full/limited YUV range, and exports 10-bit `yuv422p10le` ProRes/DNxHR, but cannot grade or splice HDR timelines natively).
   - *Research frontier:* Best-practice automatic HDR-to-SDR tone-mapping (`libplacebo` / `tonemapx` / ITU-R BT.2446) when importing mobile HDR clips directly into a Cubiculum `Film`, and whether inverse tone-mapping / 10-bit finishing is viable without halos.
6. **Input Format Gaps & Desktop ↔ Mobile Creative Continuity:**
   - FFmpeg lacks native decoding for iPhone/Android `.heic`/`.heif` (with Apple/ISO gain-map HDR) and Windows `.jxr` screenshots; Android Companion (`v0.8.0`) does not yet expose PC named `Presets` (`presets.json`) or remote `Film` cut monitoring/draft playback.
