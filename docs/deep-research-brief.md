# Video Upscaler: project brief for a research review

This document describes a working Windows desktop app that upscales videos on an NVIDIA GPU.
It is written to be handed to a research assistant. Section 9 has the questions to research,
and section 10 says what form the answer should take. Everything in sections 1–8 is the
current state as of December 2026, and every speed and size quoted was measured on the target
machine.

---

## 1. What the app is

A personal, single-user Windows 11 app, written in Rust, that makes low-resolution videos
bigger (to 1080p, 1440p or 4K) and re-encodes them efficiently. It has a window app and a
command-line tool that share one library.

The user drops in videos or folders. For each file the app reads the resolution, frame rate,
length, codec, HDR type, interlacing, and audio and subtitle tracks. It then offers only the
choices that suit that file, with the best one pre-selected. It shows a before/after preview and
an estimate of size and time. Then it runs the queue, one video at a time.

**Design principles**
- The best option is pre-selected; the user should rarely need to change anything.
- Never offer a choice that would fail or lose something silently (for example: no 8-bit
  formats for HDR sources, no AI method for HDR, no H.264 above 4096 px wide).
- Plain language in the interface, no codec jargon unless the user opens "More options".
- Output is written as `name.partial.mkv` and renamed when complete, so a finished name always
  means a complete file.
- Decisions live in pure, unit-tested functions; only the GPU-dependent parts are tested by hand.

## 2. Target machine

| Part | Model |
|---|---|
| GPU | NVIDIA GeForce RTX 5070 Ti, 16 GB (Blackwell; two NVENC engines; AV1/HEVC/H.264 encode; 5th-gen Tensor cores) |
| Driver | 621.14 |
| CPU | AMD Ryzen 7 9800X3D (8 cores / 16 threads) |
| RAM | 32 GB |
| OS | Windows 11 Pro |

The app is tuned for this machine but falls back sensibly (CPU encoders if NVENC is missing).

## 3. Technology

- **Language/build:** Rust (edition 2024, toolchain 1.98), `unsafe_code = "forbid"` crate-wide,
  clippy with `-D warnings` in CI (GitHub Actions on Windows, no GPU there).
- **GUI:** egui / eframe 0.37 (glow backend), custom dark theme with Segoe UI.
- **Dependencies:** anyhow, clap, serde, toml, serde_json, rfd (file dialogs), fs4 (free disk
  space), keepawake (stops the PC sleeping during a job), tracing. No image crate: preview
  frames come from FFmpeg as raw RGBA over a pipe.
- **External tools (not bundled; the user downloads them):**
  - FFmpeg 9.1, gyan.dev "full" build (NVDEC, CUDA filters, NVENC, libvmaf, SVT-AV1, x265, x264).
  - Optional: `realesrgan-ncnn-vulkan` (Real-ESRGAN v0.2.5.0, Vulkan/ncnn) with its models.
- **Size:** about 4,750 lines of Rust; 42 unit tests.

### Code layout

| File | Role |
|---|---|
| `src/media.rs` | Reads a file with ffprobe (streams, colour, HDR type, interlacing, start time). |
| `src/gpu.rs` | Names the card with `nvidia-smi`; test-encodes 1 s with each NVENC encoder at start-up and offers only those that work. |
| `src/options.rs` | What to offer and recommend for a file (`Offer`), and the exact FFmpeg arguments for each job (`Plan`). The core of the app. |
| `src/job.rs` | Runs a job: progress parsing, cancel, partial-then-rename, the chunked AI pipeline, disk-space checks, resume. |
| `src/preview.rs` | Thumbnails and before/after frames. |
| `src/estimate.rs` | Output size and time from measured tables. |
| `src/watch.rs`, `src/main.rs` | Command line, including a "watch a folder" mode. |
| `src/bin/upscaler-gui/*` | Window: queue, options, preview viewer, theme, saved preferences. |

## 4. How it upscales

### 4.1 "Fast" method: everything on the GPU

```
NVDEC decode → bwdif_cuda (if interlaced) → scale_cuda (Lanczos, to p010le / nv12) → NVENC
```

- If NVDEC can't decode the source (ProRes, 4:2:2, odd pixel formats), the CPU decodes and
  the frames are uploaded (`hwupload`) for scaling and encoding.
- Output colour tags copy the source's. HDR10 sources stay 10-bit with bt2020/PQ tags (HDR10
  mastering metadata is *not* yet verified to survive; see roadmap).
- Audio is copied; MKV keeps all tracks and subtitles; MP4 converts what it can't carry
  (e.g. DTS → AAC) and drops text subtitles, and the app tells the user beforehand.

**Encoder settings (NVENC)**

| Preset | NVENC preset | Extra |
|---|---|---|
| Balanced | p5 | lookahead 20, spatial AQ |
| High (default) | p6 | multipass qres, lookahead 32, spatial + temporal AQ |
| Maximum | p7 | multipass fullres, lookahead 48, spatial + temporal AQ |

All use `-tune hq -rc vbr -b:v 0 -cq N`. AV1 and HEVC are 10-bit and use
`-split_encode_mode 2` (both NVENC engines each encode half of every frame: 1.6–1.9× faster,
same size, VMAF within 0.15). HEVC also uses `-tier high -maxrate 160M -bufsize 160M`, because
without a maxrate `hevc_nvenc` silently capped itself at about 31 Mbit/s (Main tier limit).

**CQ per format, tuned with VMAF**

Targets: Balanced ≈ VMAF 98, High ≈ 99.2, Maximum ≈ 99.7. VMAF used the 4K model
(`vmaf_4k_v0.6.1`), with a CPU Lanczos upscale of the source as the reference, so only the
encoder's loss is measured. The values come from a 108-encode sweep on three game clips and
were checked on a fourth clip.

| Preset | AV1 | HEVC | H.264 | VMAF on the held-out clip |
|---|---|---|---|---|
| Balanced | 34 | 26 | 25 | 98.5–98.8 |
| High | 28 | 23 | 22 | 99.4–99.6 |
| Maximum | 21 | 20 | 20 | 99.8–100 |

The encoder effort setting (p5 → p7, multipass) changed VMAF by under 0.3 at a fixed CQ.

**Measured, 1080p60 game footage → 4K**

| Format | Preset | Speed | × real time | Bitrate | GB per hour |
|---|---|---|---|---|---|
| AV1 10-bit | Balanced | 210 fps | 3.5× | 20 Mbit/s | 9 |
| AV1 10-bit | **High** | 143 fps | 2.4× | 28 Mbit/s | 13 |
| AV1 10-bit | Maximum | 95 fps | 1.6× | 65 Mbit/s | 29 |
| HEVC 10-bit | Balanced | 186 fps | 3.1× | 26 Mbit/s | 12 |
| HEVC 10-bit | High | 72 fps | 1.2× | 39 Mbit/s | 17 |
| HEVC 10-bit | Maximum | 61 fps | 1.0× | 55 Mbit/s | 25 |
| H.264 | Balanced | 76 fps | 1.3× | 37 Mbit/s | 17 |
| H.264 | High | 85 fps | 1.4× | 53 Mbit/s | 24 |
| H.264 | Maximum | 63 fps | 1.1× | 67 Mbit/s | 30 |

Other sources (AV1 High, before split-frame encoding): ProRes 422 HQ 71 fps (CPU decode);
H.264 4:2:2 93 fps; 1080i deinterlaced on GPU 87 fps; HEVC HDR10 93 fps.

### 4.2 "AI detail" method: Real-ESRGAN

Recommended for sources of 720p and below; not offered for HDR (the model is 8-bit RGB).

Pipeline, in chunks of about 4 GB of frames (321 frames when the model outputs 4K):

1. FFmpeg extracts a chunk of frames as PNG (RGB, full range), on a constant-rate frame grid
   (`fps` + `select` with `-copyts`), so variable-frame-rate files work.
2. `realesrgan-ncnn-vulkan` upscales the folder (model `realesr-animevideov3` at 2×/3×/4×,
   `-j 4:2:4` threads, which roughly tripled its speed).
3. FFmpeg scales to the exact size and encodes the chunk to an MKV segment with NVENC.
4. The chunk's PNGs are deleted. While Real-ESRGAN works on chunk k, a helper thread encodes
   chunk k−1 and extracts chunk k+1.
5. At the end, segments are joined with the concat demuxer (`-c:v copy`) and the source's
   audio and subtitles are added.

Properties: scratch space stays near 10 GB at any length; a crashed or closed job resumes from
the last finished segment (work folder named from a hash of input + settings); the output is
frame-for-frame identical (framemd5) to the old single-pass method.

**Measured:** 720p60 → 4K, 15 s clip: 74 s (about 5 hours per hour of video). Real-ESRGAN runs
at about 14 fps and is the bottleneck; the GPU is only about 60% busy because PNG reading and
writing on the CPU can't keep up. Two parallel Real-ESRGAN processes or bigger tiles made no
difference. Real-ESRGAN takes about 1.1 s to start per chunk.

**Quality finding:** `realesr-animevideov3` is the only bundled model fast enough for video,
but it is trained on animation. On realistic content (game footage, live action) it smears
grass, foliage and fine texture into a painted look. `realesrgan-x4plus` looks far better on
realistic content but runs at about 8 s per 720p frame: far too slow for video.

## 5. The window app

- **Header:** GPU name, memory and driver; "AI ready" if Real-ESRGAN was found.
- **Queue (left):** cards with thumbnail, name, "720p → 4K · AI · AV1 High" summary, status,
  progress bar; remove on hover. Folders expand; duplicates and partial files are skipped.
- **Detail (right):** file facts as pills; size as a segmented control; method as two tiles
  with a "Recommended" badge and a plain-language explanation; format; quality; "More
  options" (container, deinterlace, save location); notes (e.g. "MP4 would convert DTS to
  AAC"); "Use these settings for every video" (also saved to
  `%APPDATA%\Video Upscaler\settings.toml`).
- **Estimate card:** output size, time, and free space on the output and scratch drives.
- **Preview:** one frame before/after with a draggable divider; scroll to zoom around the
  pointer, drag to pan, double-click for 1:1; a slider picks the moment. The Fast preview
  is a CPU Lanczos frame; the AI preview runs Real-ESRGAN on one frame (a few seconds).
  HDR previews are tone-mapped for display.
- **Bottom bar:** totals ("3 videos ready · about 1:50 · about 140 MB"), Start all, Cancel
  current, Stop all, Clear finished.
- **While running:** percent, elapsed, time left, frames/s; window title shows the percentage;
  taskbar button flashes when the queue finishes. Finished items show size, time, frames/s,
  × real time, Play and Show in folder.
- **Not done:** a taskbar progress bar (needs COM via `ITaskbarList3`, so `unsafe`, which is
  forbidden crate-wide).

## 6. Estimates

`src/estimate.rs` uses the measured 4K60 table above, scaled by pixel count (speed linearly;
bitrate by pixels^0.75 and (fps/60)^0.75), plus 256 kbit/s per audio track. The AI method
takes the slower of Real-ESRGAN's rate (≈14.3 × 4K pixels/s) and the encoder. Scratch space
for AI = 2 chunks of source + upscaled PNGs at 1.5 bytes/pixel + the output size. CPU-encoder
speeds are guesses. Estimates are not yet validated across varied content (film grain,
animation, static scenes compress very differently).

## 7. Roadmap status

| # | Item | Status |
|---|---|---|
| 0 | First run on the RTX 5070 Ti, fixes | Done |
| 1 | Before/after preview | Done |
| 2 | Real-ESRGAN in chunks, bounded disk, resume | Done |
| 3 | **NVIDIA RTX Video Super Resolution as an AI method** | Not started; research first |
| 4 | Size and time estimates | Done (from tables, not from sample encodes) |
| 5 | Remembered choices and a queue | Done |
| 6 | Downloadable releases, "download FFmpeg for me", app icon | Not started |
| 7 | Keep HDR10 mastering/content-light metadata | Not started; needs measuring first |
| 8 | Quality presets tuned with VMAF | Done |

Researched but not built: **image upscaling** (PNG/JPEG/WebP/AVIF through the same queue;
`realesrgan-x4plus` as the model; about a day's work). FFmpeg can't read Game Bar's `.jxr` HDR
screenshots, but Game Bar also saves a tone-mapped `.png`.

## 8. Known limits and open problems

1. **AI quality on realistic video** is the biggest gap (section 4.2). The fast model paints;
   the good model is about 100× too slow.
2. **AI speed** is bound by PNG round-trips on the CPU and process start-up, not by the GPU.
3. **No AI for HDR** sources.
4. **HDR10 static metadata** (mastering display, MaxCLL/MaxFALL) may be lost; unverified.
5. **Constraint:** no `unsafe` Rust today. Loading a vendor SDK DLL or calling COM would
   require relaxing this to `deny` with `#[allow]` in one isolated, reviewed module.
6. **Distribution:** users must build from source and download FFmpeg and Real-ESRGAN
   themselves.
7. **Estimates** come from one clip's measurements; content-dependent accuracy is unknown.
8. **Preview** shows scaling only, not the encoder's compression.

## 9. Questions to research

Please research these, most important first. For each, prefer primary sources (vendor docs,
SDK licences, GitHub repos, papers, benchmark data) and say how recent the information is.

**A. Better AI upscaling for realistic video on an RTX 5070 Ti**
1. **NVIDIA RTX Video Super Resolution:** what SDK exposes it to third-party apps today (RTX
   Video SDK? Maxine Video Effects SDK? NVIDIA Video Effects / "AI upscaler" in the Optical
   Flow or Broadcast SDKs?). For each: licence terms for a personal/free app, redistribution
   rules, Windows API shape (C/C++, D3D11/D3D12/CUDA surfaces), supported input/output
   formats (NV12, P010, RGB), scale factors and maximum output size, quality modes, HDR
   support, whether it runs on Blackwell, and any known speed numbers. Is there an FFmpeg
   filter or an existing open-source wrapper (e.g. in VLC, mpv, Chrome, or OBS) that uses it?
2. **Faster or better open models** for live-action / game video upscaling that can run on
   this card at useful speed (target: ≥ 30 fps for 720p → 4K, or ≥ 10 fps with clearly better
   quality than `realesr-animevideov3`). Consider: Real-ESRGAN general models (e.g.
   `realesr-general-x4v3`), SPAN, Compact/SRVGGNet variants, RealBasicVSR, BasicVSR++,
   AnimeJaNai-style compact models for live action, video-specific models with temporal
   consistency, and diffusion-based upscalers (likely too slow, but say so with numbers).
   For each: quality evidence, speed on comparable GPUs, temporal stability (flicker), and
   available runtimes.
3. **Runtimes:** the best way to run such models from a Rust app on Windows with NVIDIA:
   TensorRT (and its RTX/consumer variant), ONNX Runtime with the TensorRT or CUDA execution
   provider, DirectML, ncnn/Vulkan, or VapourSynth with vs-mlrt. Compare speed (FP16/INT8/FP8
   on Blackwell), packaging size, licence, and how much `unsafe`/FFI each needs. Are there
   maintained Rust crates (e.g. `ort`)?
4. **Eliminating the PNG round-trip:** practical ways to keep frames in memory or on the GPU
   between FFmpeg decode, the model, and NVENC (raw pipes, shared CUDA memory, FFmpeg's
   `dnn_processing` filter with a TensorRT/ONNX backend, VapourSynth pipelines). What
   throughput gain is realistic?

**B. Encoding**
5. Are the NVENC settings above good for Blackwell (RTX 50) in late 2026? Anything newer:
   UHQ tuning (`-tune uhq`), AV1 lookahead level, temporal filtering, B-frame reference
   modes, "AV1 ultra-high quality mode" that NVIDIA announced for Blackwell, 4:2:2 encode?
   Expected VMAF/bitrate gains.
6. Is VMAF 4K model against a Lanczos reference a sound way to tune presets for upscaled
   content? Would SSIMULACRA2, XPSNR, CVVDP (ColorVideoVDP) or VMAF NEG be better, especially
   when the AI method invents detail?
7. How do other tools pick per-file quality automatically (e.g. Netflix per-title/per-shot
   encoding, `ab-av1`, Av1an target-quality)? Would a short sample-based target-VMAF search
   per file be worth its time at NVENC speeds?

**C. HDR**
8. How to carry HDR10 mastering-display and content-light-level metadata through FFmpeg 9.x
   `hevc_nvenc` / `av1_nvenc` into MKV and MP4. Which versions pass frame side data
   automatically, and which need options? What about HDR10+ and Dolby Vision (profile 8.1)
   pass-through when upscaling?
9. Options for AI upscaling of HDR video: models or pipelines that work in linear or PQ
   space, or a tone-map → upscale → inverse-tone-map approach, and its quality cost.

**D. Product and features**
10. A feature comparison of current video upscaling apps (Topaz Video AI, Video2X, Waifu2x-
    Extension-GUI, Upscayl for images, Flowframes, HandBrake-like encoders, NVIDIA's own RTX
    Video in browsers/players): what features do users value most that this app lacks?
    Candidates: frame interpolation (RIFE, DLSS frame generation-style), denoise/deblock
    before upscaling, face restoration, deinterlace quality, stabilisation, colour/SDR→HDR
    conversion, batch presets, scene-aware settings, trimming.
11. Frame interpolation on this card: RIFE (ncnn/TensorRT) speed and quality at 4K, and
    whether NVIDIA's Optical Flow SDK / FRUC library is usable from a third-party app.
12. Pre-processing for old or compressed sources (DVD, VHS captures, low-bitrate web video):
    which denoise/deblock/dehalo filters or models help an upscaler most, and their costs.
13. Distribution on Windows: the cleanest way to ship FFmpeg (licence: GPL vs LGPL builds,
    which builds include CUDA filters and NVENC), Real-ESRGAN models, and possibly a
    TensorRT/ONNX runtime, as a downloadable zip or installer; code signing for a hobby app;
    automatic updates.

## 10. What the answer should look like

- One section per question above, each ending with a **recommendation** and a **confidence**
  (high/medium/low).
- Concrete numbers wherever possible (fps, VMAF, bitrate, VRAM, download size), with the
  hardware they were measured on.
- Licences quoted precisely where they decide whether something can be used.
- A final **prioritised list of the 5–8 improvements** with the best value for this app on
  this machine, each with: expected benefit, rough effort (days), risks, and the first
  experiment to run to confirm it.
- Links to every source.
