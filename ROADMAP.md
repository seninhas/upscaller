# Roadmap — Cubiculum · Officina · Archivum · Nuntius (`v1.2.0`)

What to do next, in order. Each item says why it matters, what to build, where it goes in the
code, and how to know it's done. Each one has a GitHub issue for tracking.

Target machine: RTX 5070 Ti (16 GB), Ryzen 7 9800X3D, 32 GB RAM, Windows 11.

> **v1.0.0 Brand Unification:** *Upscaler* is now **Officina** (`officina-gui.exe`, `officina.exe`,
> `officina-daemon.exe`), the Android companion is **Nuntius** (`nuntius-v1.0.0.apk`), and the local
> AI Studio remains **Cubiculum** (`cubiculum.exe`, `cubiculum-cli.exe`). Full backward compatibility
> is preserved for `upscaler.toml`, `UPSCALER_CONFIG`, `%APPDATA%\Upscaler`, and
> `%LOCALAPPDATA%\Upscaler\tensorrt-cache`.

Ground rules for every item:
- `cargo clippy --all-targets --locked -- -D warnings` and `cargo test --locked` stay green
  (CI runs both on Windows).
- New decisions go in pure functions with unit tests (as in `src/options.rs`), so they can be
  tested without a GPU. Anything that needs the card is checked by hand on the target machine
  and the result written into the pull request.
- Slow work runs on named threads and reports to the window through the existing channel
  (`Msg` in `src/bin/upscaler-gui/main.rs`). The window must never freeze.

---

## 0. First run on the RTX 5070 Ti

Issue: #1

**Status: done.** Fixes in #10; measured speeds and sizes are in the README.

**Why.** None of the GPU paths have run yet. CI has no NVIDIA card, so it builds the app and
tests the logic but never touches NVDEC, CUDA or NVENC. Everything below builds on these paths,
so they must be proven first.

**Checklist.** Use FFmpeg from a gyan.dev "full" build, a real 1080p clip, and a 480p or 720p
clip:

1. `upscaler check` names the RTX 5070 Ti, its memory and the driver, and lists NVENC
   working for AV1, HEVC and H.264.
2. `upscaler run clip-1080p.mkv --resolution 2160` for each `--codec av1|hevc|h264` and each
   `--quality balanced|high|maximum`. Record the frames per second and the output size. These
   options are the least certain: `-multipass qres|fullres`, `-temporal-aq 1` and
   `-rc-lookahead` on `av1_nvenc`, and `scale_cuda` with `interp_algo=lanczos` and
   `format=p010le`.
3. A file the card's decoder can't read, so it takes the CPU-decode-then-`hwupload` path, for
   example ProRes or 4:2:2 H.264: `ffmpeg -f lavfi -i testsrc2=s=1920x1080:d=10 -c:v prores_ks clip.mov`.
4. An interlaced file, to exercise `bwdif_cuda`.
5. An HDR10 clip: the output should keep 10-bit and its `bt2020`/`smpte2084` tags.
6. `--container mp4` on a file with DTS audio and SRT subtitles: the DTS becomes AAC and the
   subtitles are left out.
7. In the window app: drop a file, start a job, cancel it, start again, then use "Play" and
   "Show in folder" **on a path containing spaces**. `explorer /select,<path>` is known to be
   fussy about quoting (`reveal()` in `src/bin/upscaler-gui/main.rs`).
8. With Real-ESRGAN installed: the AI method on the 720p clip. Check that `-j 4:2:4`
   (`Plan::esrgan_args`) is accepted and keeps the card busy, which you can see in the
   "Video Encode"/"3D" graphs in Task Manager.

**Done when** every step works, or the fixes for those that didn't are merged. The measured
speeds and sizes go into the README.

---

## 1. Before/after preview on the options screen

Issue: #2

**Status: done.** `src/preview.rs` and `src/ui/compare.rs`. The frame is taken a third of the way in by default (movable with a slider); the Fast preview is a CPU Lanczos frame, since the card's Lanczos gives the same picture. The viewer has a draggable divider, scroll zoom around the pointer, drag to pan, and double-click for 1:1.

**Why.** It's the most useful thing the app could show before a long job: whether Fast is
enough, whether AI is worth hours, and which quality level is needed. It also makes the app
easier to understand at a glance.

**What.**
- Once the file has been read, take one frame from about 40% of the way through. Avoid 0% and
  50%, which are often black or a title card.
- Original: `-ss T -i input -frames:v 1 -vf scale=W:H:flags=bicubic -f rawvideo -pix_fmt rgb24 -`.
  This is plain enlarging to the output size, as a player would do it.
- Upscaled: the same frame through the plan's own filter (`Plan::filter`), then
  `hwdownload,format=p010le|nv12,format=rgb24` for the CUDA path, written to stdout the same
  way. For the AI method, write the frame as PNG and run Real-ESRGAN on that single image.
- Read the raw RGB from stdout. No image crate is needed: `egui::ColorImage::from_rgb` and
  `ctx.load_texture`.
- Show it on the options screen under the video card: one image with a draggable split line
  (left half original, right half upscaled), plus a 1:1 zoom toggle, because a 4K frame
  shrunk to fit hides the difference.
- Re-render when the size, method or format changes. Debounce 300 ms and cancel the previous
  render (the existing `job::Cancel`).

**Where.** A `preview` module beside `job.rs`. `Plan::preview_args` in `src/options.rs` (with
unit tests for the argument lists). A `Msg::Preview` and a widget in
`src/bin/upscaler-gui/main.rs`.

**Done when** the preview appears within about 2 s for Fast on the 5070 Ti, updates when the
options change, shows the AI result when that method is chosen, and never blocks the window.

---

## 2. Real-ESRGAN in chunks (bounded disk, resumable)

Issue: #3

**Status: done.** Chunks are sized by memory, not a fixed count: about 4 GB of PNGs (321 frames at 4K). Chunks are cut on a constant-rate frame grid (`fps` + `select` in `Plan::extract_chunk_args`), so variable frame rate files work and the output matches the one-pass method frame for frame. The next and previous chunks are extracted and encoded while Real-ESRGAN works, which made it about 9% faster.

**Why.** `job::ai` writes every source frame and every upscaled frame as PNG before encoding.
That's hundreds of GB for a film (the estimate is in `Offer::ai_scratch_bytes`), and a crash
near the end loses everything.

**What.** Process N frames at a time (default 2,000, set in `upscaler.toml`):
1. Extract chunk k with accurate input seeking: `-ss <k·N/fps> -i input -frames:v N`. FFmpeg's
   input-side `-ss` is frame-accurate when transcoding.
   shortcut: assumes constant frame rate, as now.
2. Run Real-ESRGAN on the chunk's folder.
3. Encode the chunk to `work/seg-0000k.mkv` with the final encoder and settings (NVENC,
   same CQ), with no audio.
4. Delete the chunk's PNGs.
5. When all chunks are done, join the segments with the concat demuxer (`-f concat -c copy`)
   and add audio, subtitles and chapters from the source in the same pass.
6. Resume: on start, keep any segment that is complete (written as `.partial` and renamed,
   like the final output) and carry on from the first missing one. The work folder is named
   after a hash of the input path, its size and the chosen settings, so the same job finds it
   again.

Progress becomes (chunks done + fraction of the current chunk) / chunks.

**Where.** `job::ai` in `src/job.rs`. The new argument builders go in `src/options.rs` with
tests: chunk boundaries, segment names, the concat list file. Add `ai_chunk_frames` to
`Config`.

**Done when** a 30-minute 720p video upscales with scratch space staying under about 10 GB,
killing the app mid-way and starting again resumes, and the joined output has no
missing/duplicated frames at the chunk joins. Compare `ffprobe -count_frames` on source and
output.

---

## 3. NVIDIA RTX Video Super Resolution as an AI method

Issue: #4

**Closed: superseded by SPAN in ONNX Runtime (item 9).** An outside review of the code
(December 2026) came to the same view: SPAN on TensorRT-RTX already runs on the Tensor cores
at about 40 fps from 720p to 4K, through a runtime the app loads without unsafe code, and its
look is measured and documented. RTX VSR would add a C API behind `unsafe`, a separate SDK the
user must fetch under NVIDIA's licence, and a model tuned for live playback rather than
archiving. The notes below are kept for reference.

**Why.** It is NVIDIA's own video upscaler, running on the Tensor cores that Real-ESRGAN
(via Vulkan) leaves idle. It should be much faster, so AI upscaling of full films becomes
practical on this card.

**First, find out.** Check what NVIDIA currently offers for this. Candidates are the
**RTX Video SDK** (Video Super Resolution) and the **Maxine Video Effects SDK** (Super
Resolution / upscale effects). For each, check the licence (may a personal app load it?), the
Windows API (C, D3D11/D3D12 or CUDA surfaces), the supported input/output formats and scale
factors, and whether it needs the user to download it separately, as this app does with FFmpeg.
Write the findings into the issue before writing code.

**Then build** (likely shape):
- A `vsr` module behind a cargo feature, loading NVIDIA's DLL at run time (`libloading`), so
  the app still runs without it.
- `Cargo.toml` has `unsafe_code = "forbid"`, which can't be relaxed per module. Change it to
  `"deny"` and put `#![allow(unsafe_code)]` with a `// SAFETY:` comment on every block in the
  `vsr` module only.
- Pipeline: FFmpeg decodes to raw frames on a pipe (`-f rawvideo -pix_fmt nv12|p010le`), VSR
  upscales on the card, and a second FFmpeg encodes from a pipe with NVENC, taking audio and
  subtitles from the source. A 4K 10-bit frame is about 24 MB, so pipes at 60+ fps are fine
  with 32 GB RAM. A zero-copy CUDA path can come later.
- Add it to `Method` in `src/options.rs` (for example `Method::RtxVsr`, labelled "AI (RTX Video)")
  and have `Offer::new` recommend it over Real-ESRGAN when it's available. Real-ESRGAN stays
  as the choice for animation.

**Done when** a 1080p→4K job runs with RTX VSR on the 5070 Ti with progress and cancel like
the other methods, and its speed and look against Fast and Real-ESRGAN are recorded in the
README.

---

## 4. Size and time estimate before starting

Issue: #5

**Status: done.** `src/estimate.rs`, from the README's measured table, shown beside the options and as totals under the queue.

**Why.** "Will this take 10 minutes or 3 hours, and 2 GB or 40 GB?" is the question the
options screen doesn't answer yet.

**What.** On request ("Estimate" button), or automatically after the options settle:
- Encode three 5-second samples (from 25%, 50% and 75%) with the exact plan to a null
  output, measuring wall time and output bytes.
- Extrapolate to the whole length: size ≈ bytes/second × duration (video only, plus audio
  copied as is); time ≈ processing speed × duration, plus a fixed start-up cost.
- Show "about 4.2 GB · about 12 min" beside the Start button, marked as an estimate. The AI
  method keeps using its disk-space estimate and gets a time estimate from one chunk.

**Where.** A sample-args builder in `src/options.rs` (tested), the measurement in `src/job.rs`,
and the display in `options_screen`.

**Done when** the estimates for the checklist clips in item 0 land within ±25% of the real
results.

---

## 5. Remember choices, and a queue in the window

Issue: #6

**Status: done.** Remembered choices in `%APPDATA%\Upscaler\settings.toml` (`Video Upscaler` before the rename) (`src/prefs.rs`); the queue, folders and "Use these settings for every video" in the window. The window title shows progress and the taskbar button flashes when the queue ends; a taskbar progress bar would need COM calls, so `unsafe`.

**Why.** You usually upscale several files the same way, and the app forgets everything
between launches.

**What.**
- Save the last format, quality, method preference, container and output folder to
  `%APPDATA%\video-upscaler\settings.toml` (serde + toml, already dependencies). Use them as
  the starting choices whenever the file allows, and fall back to the recommendation where it
  doesn't. That fallback rule already exists in `watch_loop` in `src/main.rs`; move it into
  `src/options.rs` and share it.
- Allow dropping or choosing several files. Each gets read and an `Offer`, and appears in a
  list with its own resolution/format summary, editable by clicking it.
- Run them one after another (one GPU job at a time, as `watch` does), with per-file and
  overall progress. Cancel stops the current file only, or all of them.

**Done when** ten files dropped at once run unattended, and the app reopens with the previous
choices.

---

## 6. Easier setup and downloadable releases

Issue: #7

**Status: done.** `.github/workflows/release.yml`,
`scripts/package.ps1`, `src/ffmpeg.rs`, `build.rs`. Unlike the plan below, the download uses the
`curl` and `tar` that come with Windows, and one fixed FFmpeg build with its checksum.

**Why.** Today you need Rust to build the app and must fetch FFmpeg yourself.

**What.**
- **Release workflow** (`.github/workflows/release.yml`): on a `v*` tag, build `--release` on
  `windows-latest` and attach a zip with `upscaler-gui.exe`, `upscaler.exe`, `README.md` and
  `upscaler.example.toml` to a GitHub Release.
- **"Download FFmpeg for me"** on the setup screen. First pick a build that is a plain `.zip`
  and includes NVENC/NVDEC, `scale_cuda`, `bwdif_cuda` and `libsvtav1`. BtbN's
  `ffmpeg-master-latest-win64-gpl.zip` or a gyan.dev zip are the candidates; check which have
  `scale_cuda`, since it needs FFmpeg built with CUDA support. Download it with a small HTTP
  client (`ureq`) and unpack `ffmpeg.exe` and `ffprobe.exe` next to the app (`zip` crate),
  with a progress bar and a size/source notice before downloading.
- An app icon and version info in the `.exe` (`winresource` build script).

**Done when** someone with no Rust and no FFmpeg can download the release, unzip it, click
"Download FFmpeg for me", and upscale a file.

---

## 7. Keep HDR10 brightness metadata

Issue: #8

**Why.** HDR10 video carries mastering-display and content-light-level metadata. Without
it, TVs guess the tone mapping. The output keeps 10-bit and its colour tags today, but
probably not this metadata.

**What.**
- First measure. Run `ffprobe -show_frames -read_intervals %+#1 -show_entries frame=side_data_list`
  on an HDR10 source and on its output from the Fast method, and compare.
- If it's missing: check whether the installed FFmpeg's NVENC encoders pass frame side data
  through (newer versions may). If not, check whether the Matroska/MP4 muxer writes
  container-level mastering metadata from the stream's side data, and copy it there
  (`-map_metadata`, codec-level side data). As a last resort, read the values with ffprobe
  and write them with the encoder's own options where one exists.
- Show "HDR10 metadata kept" or "not kept" in the notes on the options screen, instead of
  today's "may not be carried over".

**Done when** the side-data comparison above matches for an HDR10 test clip.

---

## 8. Tune the quality presets with measurements

Issue: #9

**Status: done.** CQ per format and preset (`nvenc_cq` in `src/options.rs`) from a 108-encode VMAF sweep; the method and results are in the README.

**Why.** Balanced/High/Maximum use one CQ scale for all three NVENC codecs (marked `shortcut:`
in `Plan::encoder_args`). AV1 at CQ 21 and H.264 at CQ 21 don't look the same, so the
presets don't mean the same thing for each format.

**What.**
- Three 20-second test clips: live action, animation, and grainy/dark.
- For each codec and a range of CQ values, upscale 1080p→4K with Fast. Score each result with
  FFmpeg's `libvmaf` filter against the same upscale encoded losslessly, which isolates the
  encoder's loss from the scaling.
- For each codec, pick the CQ that reaches VMAF about 93 (Balanced), 95 (High) and 97
  (Maximum). Also check that the `p5/p6/p7` presets and multipass settings earn their time.
- Put the per-codec values in `Plan::encoder_args` and the measurement table in
  `docs/quality.md`. Update the unit tests.

**Done when** the three presets land at similar VMAF across AV1, HEVC and H.264 on all three
clips.

## 9. A faster, better AI model: SPAN in ONNX Runtime

**Status: done.** `src/onnx.rs`, `job::ai_span`, `assets/onnx/`. Measurements in
[docs/ai-spike-results.md](docs/ai-spike-results.md) and the README.

**Why.** Real-ESRGAN ran at 12 fps for 720p to 4K, held back by PNG files on the CPU, and its
video model paints fine texture flat. Item 3 (RTX Video Super Resolution) remains an option
to compare against.

**What was built.** The SPAN 4x model `4xNomosUni_span_multijpg` (CC BY 4.0), wrapped so the
whole frame is processed on the card: rgb24 in, resized to the output size and converted to
yuv444p out. It runs in ONNX Runtime (`ort`) on NVIDIA's TensorRT-RTX when its files are next
to the app, else on DirectML. Frames go over pipes, so no frames are written to disk, and the
one-minute segments resume as before. Real-ESRGAN stays available with
`ai_engine = "realesrgan"`.

**Results.** 720p60 to 4K at 43 fps on TensorRT-RTX (3.5x the old speed), 20 fps on DirectML.

**Still open.** Flicker checks on long clips of different kinds; a 2x model for 1080p
sources (today they are upscaled 4x and resized down); I/O binding to skip the CPU copy of
each 4K frame; and shipping the TensorRT-RTX files with releases (item 6).

## 10. Videos from the web

**Status: done.** `src/fetch.rs`; the design and the spike's findings are in
[docs/web-download.md](docs/web-download.md).

Paste a link (button or Ctrl+V) or give one to `upscaler run`. Direct links to video files
and streams are copied by FFmpeg; web pages go through yt-dlp (with Deno for YouTube). The
download joins the queue like any other video.

**Since then.** Playlists and followed channels (`src/follow.rs`), signed-in downloads (from a browser or `cookies.txt`), and automatic `yt-dlp` self-updates (`src/chores.rs`, `upscaler update-ytdlp`).

**Still open.** Shipping yt-dlp and Deno with releases (item 6).

## 11. A Sharp AI style for soft video

**Status: done.** `Choices::sharp`, `onnx::X4PLUS_MODEL`, `assets/onnx/realesrgan-x4plus.onnx`.

**Why.** On a 480p clip at 430 kbit/s, SPAN looked almost the same as plain scaling: it is
faithful, and the source has little detail left. Real-ESRGAN `x4plus`, trained on blurred and
compressed images, gives crisp edges.

**What was built.** The x4plus weights were converted to fp16 ONNX by hand (no PyTorch). They
run on TensorRT-RTX at 4.2 fps for 480p (2.6x Real-ESRGAN's own ncnn program, at 1.6 fps), and
about 2 fps on DirectML. The model outputs 4x frames and FFmpeg's `scale_cuda` resizes them,
so one file serves both runtimes. Sharp is offered up to 720p and suggested up to 576p.

**Since then.** A **Strength** slider (0–100) blending Natural and Sharp for pictures (`--strength`).

**Still open.** A lighter sharp model (x4plus is about 15 TFLOP a frame at 480p), which would also make strength blending practical for video.

## 12. Pictures

**Status: done.** `src/picture.rs`, `src/image.rs`, `job::run_picture`; the design and the
measurements are in [docs/image-upscaling.md](docs/image-upscaling.md). The app is now called
Upscaler.

**Why.** Everything a picture needs was already in the app: FFmpeg reads and writes the
formats, the AI models upscale single frames, and the queue, preview and estimates work the
same way.

**What was built.** Pictures join the queue beside videos, with their own options: 2×, 3×,
4×, or 4K and 8K on the long side; Fast or AI (Natural or Sharp); PNG, JPEG, WebP or AVIF.
The AI runs in 768-pixel tiles with blended overlaps, on a fixed shape so TensorRT-RTX and
DirectML both stay fast, and returns RGB (a new `span4x-rgb.onnx`, and an `rgb24` output on
x4plus) because the video models' YUV loses levels. The preview is the finished picture, and
Start saves it. Orientation, transparency and (for PNG and JPEG) colour profiles are kept.
Direct links to pictures, `upscaler run photo.jpg`, `info` and `watch` work too.

**Results.** A 12 MP photo to 2×: Fast 0.4 s, Natural 3.4 s, Sharp 13 s on TensorRT-RTX.

**Since then.** Gallery pages through `gallery-dl` (`src/gallery_page.rs`).

**Still open.** A quick crop preview for very large pictures; more picture models; HEIC and
JPEG XR, which FFmpeg can't read.

## 13. AI editing of pictures by text prompt

**Status: built.** The findings and how it runs are in [docs/ai-editing.md](docs/ai-editing.md).

**Why.** After upscaling, the next thing to want is changing a picture: "make the sky
stormy", "remove the car". Locally, with no service in between.

**What was found.** Qwen-Image-2.1, an open-weight 7B model that edits from an instruction,
is already on this PC in ComfyUI (Comfy Desktop), with its Qwen3-VL-8B encoder and an
official 9B prompt rewriter. Run headless, an edit at about 1 MP took 5–9 s at 8 steps and
39 s at 40 steps, and both test edits were clean. Its licence is for research and personal
use, so the app uses the user's copy and never ships it. stable-diffusion.cpp (one exe)
generates with 2.1 but doesn't edit with it yet.

**What was built.** "Edit with AI" on a picture, and `upscaler edit`: a prompt, Fast (8 steps)
or Best (40), a size, and the edit run through ComfyUI's local HTTP API on a thread with
progress and Cancel. ComfyUI is started on a free port with its folders in the scratch folder,
kept running between edits so the model stays loaded, and stopped when the app closes. The
result is shown in the before/after viewer and kept as `name (edited).png`, added to the queue
ready to upscale. The workflow is built in one tested function (`edit::workflow`), so the
runtime can change to stable-diffusion.cpp later. LoRAs from ComfyUI's loras folder can be
applied at a chosen strength; ones made for other models are recognised from their headers. No filter is added by the app; it has no
features aimed at sexual edits of real, identifiable people or anything involving minors.

This now lives in Cubiculum (item 14), with a mask brush. The command is `cubiculum-cli edit`.

**Still open.** stable-diffusion.cpp once it edits with 2.1.

## 14. Cubiculum: an app of its own for creating and editing

**Status: built.** `src/bin/cubiculum/`, `src/studio/`; how it works, what was measured and its
rules are in [docs/cubiculum.md](docs/cubiculum.md).

**Why.** Editing had been squeezed into tabs on an item in Upscaler's queue: one thing at a time,
no history, and no way to start from nothing.

**What was built.** Pictures and clips from a description, edits, animation, a brush, several
reference pictures, takes side by side, a queue that survives a restart, and a gallery that
remembers how everything was made. Upscaler no longer has these; the two hand files to each other.

**Since then.** **Write it out** (Qwen's own prompt rewriter as a button, after measuring where it helps), **follow it** (a painted place that tracks the subject in video via SAM 3.1, `src/track.rs`), and the **Turbo** picture model (`qwen_image_2.1_turbo_int8_convrot`).

**Still open.** Clips that follow the description more closely.

## 15. The phone app: transfers, zoom and wishes

**Status: built** (phone app 0.8.0). `src/upload.rs`, `android/`.

**What was built.** Uploads and downloads that go on after a lost connection: uploads in pieces at
an offset the PC decides, downloads with Range and an ETag. A live connection only while the main
screen is visible. Pictures that zoom, read in parts so that 16384 pixels a side fit in memory.
Natural or Sharp and 2× or 4K with *Auto-upscale*, where the file's own offer has it. Older phone
apps and older PC versions keep working with the new ones.

**Still open.** A try on more phones, Android 8 and 9 above all.

## 16. Face restoration, chained finishing and storyboards

**Status: built** (`v0.6.0`–`v0.6.1`). `src/face.rs`, `src/studio/finish.rs`, `src/studio/storyboard.rs`, `android/.../MaskBrushDialog.kt`.

**What was built.** Native ONNX face restoration (`YuNet` + `GFPGAN v1.4` 1-click verified installer, or user-dropped `codeformer.onnx`) with ROI-only `yuv444p` processing for 4K video and continuous strength blending (`--faces`). Chained post-generation finishing in Cubiculum (`Raw` / `2×` / `1080p` / `4K` + optional `RIFE 2×` smoothing + face restoration, with explicit ComfyUI VRAM handoff). Seamless clip extension (`EXTEND`) and multi-shot Wan 2.2 storyboards (`1–8` shots with zero-duplicate-frame joins). Full phone ↔ Cubiculum loop with touch mask painting, remote `ANIMATE`/`CLIP`/`FINISH`, and device-lock-gated Cubiculum gallery browsing (`FLAG_SECURE` + `no-store`).

## 17. Films and reference pictures in Cubiculum

**Status: built** (`v0.7.0`). `src/studio/film.rs`, `src/studio/cut.rs`, `src/bin/cubiculum/film.rs`.

**What was built.** End-to-end short film planning inside Cubiculum: shot lists mixing generated pictures, `CarryOn` continuations, and user-supplied clips; approval workflow for stills before rendering clips; per-shot trims, colour looks, draft previews, and finished cuts with transitive safety-lineage protection across multi-step shots. Text-to-image (`Task::Picture`) also accepts reference pictures of subjects.

**Still open.** Multi-track film sound, background music with ducking, and local video-to-audio SFX generation.

## 18. Presets, colour correction and editing formats

**Status: built** (`v0.8.0`). `src/preset.rs`, `src/look.rs`, `src/bin/upscaler-gui/{presets,colours}.rs`.

**What was built.** Named Upscaler presets (`presets.json`) usable across GUI multi-selection, CLI (`--preset`), watched folders, and followed channels. Live colour correction (exposure, contrast, saturation, temperature, tint, highlights/shadows, and `.cube` 3D LUTs via Oklab tetrahedral interpolation) with synchronized CPU preview and FFmpeg export paths. Native `ProRes` and `DNxHR` `.mov` export in both Upscaler and Cubiculum Film cuts.

**Still open.** Exposing PC presets directly on the Android companion Share Sheet and Command Deck.

## 19. Unified AI Studio, universal ingest, contextual models and Film cast sheets

**Status: built** (`v0.9.0`). `src/ingest.rs`, `src/models.rs`, `src/studio/film.rs`, `src/bin/cubiculum/`, `src/make.rs`, `android/`.

**What was built.** Pure-Rust universal ingest (`heif-oxide` for `.heic`/`.heif`, `jxr` + BT.2446a/Reinhard tone-mapping for `.jxr` HDR captures, FFmpeg `libplacebo`/`zscale` HDR video SDR normalization, `arboard` `Ctrl+V` clipboard paste, QuickJS-preferred `yt-dlp`/`gallery-dl` URL ingest, `10 GB`/`48 h` LRU cache, guaranteed `Lineage.imported = true`). Contextual model registry & resumable SHA-256 downloader/updater (`Qwen-Image-2.1` Turbo/Base with `QwenImage21Cache` GPU prefix caching and strict resolution guard, optional `FLUX.2 [klein]` 4B/9B, `Wan 2.2`, optional `LTX-2.3`, Tier-1 Fast `Qwen3-4B` rewriter, `>= 18 GB` free RAM & ComfyUI `>= v0.40.0` guards). Unified 3-room `STUDIO | FILM ROOM | GALLERY` canvas with `@1..@9` Reference Tray, 2D Camera Motion presets, and `Spacebar` hold-to-compare. Film Room `Cast & Locations` sheets with `@Name` auto-binding, `Fit::Changed` staleness, and transitive safety checks. LAN `/api/v1/cubiculum/models`, `/api/v1/make/ref`, `source_url`, `model_override`, and Android `CreateScreen` multi-ref/URL/model parity (Room `v8`).

## 20. Unified `v1.0.0` release: Cubiculum · Officina · Nuntius

**Status: built** (`v1.0.0`). `Cargo.toml`, `build.rs`, `src/lib.rs`, `src/config.rs`, `src/server/startup.rs`, `scripts/package.ps1`, `.github/workflows/release.yml`, `android/`.

**What was built.** Unified classical Latin branding across the ecosystem (**Officina** for GPU upscaling & LAN daemon, **Cubiculum** for local AI Studio & Film Room, **Nuntius** for the Android companion) with zero-data-loss automatic migration from `%APPDATA%\Upscaler` (leaving legacy files intact as backups), direct reuse of existing `%LOCALAPPDATA%\Upscaler\tensorrt-cache`, full `officina.toml` → `upscaler.toml` and `OFFICINA_CONFIG` → `UPSCALER_CONFIG` fallback precedence, automatic cleanup of legacy `"Upscaler Companion"` Windows Startup entries, preserved wire compatibility (`_upscaler._tcp.local.` mDNS and `upscaler://pair?`), persistent rolling logs + crash capture, and WDDM VRAM soak verification.

**Still open (post-`v1.0.0`).** Sequential post-`/free` AI Film audio/Foley/TTS mixer, `SFace` ONNX identity-drift scoring, and Android PC preset sync + Film draft streaming.

## 21. Repair, better sound, sending to the phone, and a widget

**Status: built** (`v1.1.0`). `src/repair.rs`, `src/sound.rs`, `src/outbox.rs`, `src/bin/upscaler-gui/{restore,post}.rs`, `android/.../work/{PostWorker,Widget}.kt`.

**What was built.** Repair of old videos in the normal job: noise (`fftdnoiz`), black bars found by themselves, steadying (`vidstab`), and undoing the conversion of film for TV. Better sound: an even loudness measured first and then set, less hiss and hum, clearer speech. Both with samples to look at or listen to. Files, links and texts from the PC to a phone, with resuming, from the window, Explorer or `officina send`. A home screen widget made with Android's own parts.

**Still open.** Repair for HDR video.

## 22. Archivum, photo backup, and scanning old photos

**Status: built** (`v1.2.0`). `src/archive/`, `src/bin/archivum/`, `src/bin/archivum-cli.rs`, `src/backup.rs`, `src/old_photo.rs`, `android/.../work/BackupWorker.kt`, `android/.../ui/ScanActivity.kt`, `android/.../data/{PhoneGallery,Corners,Scan}.kt`.

**What was built.** A library that finds pictures and videos by describing them (SigLIP 2), by what is said in them (Whisper, on the processor) and by name, with duplicates, in one SQLite file. The phone's photos copied to the PC, checked by checksum and never twice. Old photos scanned with the phone: corners found and draggable, straightened there, repaired and enlarged on the PC; the repair is also in Officina's picture settings. New programs are in a list of their own in the update manifest (`later`), as 1.1.0 refuses one with names it doesn't know.

**What was measured.** The corner finder is within 3 % on 97 of 100 photos on made-up tables, in 8 ms. Grain is measured in three sizes in the calmest 5 % of a picture; the filter's strengths came from 72 made-up scans (coarse grain in the brightness: 33.5 to 37 dB, in the colours: 38.6 to 44.6 dB). Artificially faded pictures came from 18.5 to 26.1 dB of the originals, 33 of 36 closer than before.

**Still open.** Scratches and creases, which would need a model that fills them in.

## 23. What comes next

In this order, one release each:

1. **Theatrum** (1.3.0): your files on a Samsung or LG TV over the home network (DLNA), with the phone as remote.
2. Cubiculum (1.4.0): LoRAs for made-up characters, and a film plan from a story.
3. **Sound in films** and **Sonus** (1.5.0): music, effects and a narrator with made-up voices, also as an app of its own.
