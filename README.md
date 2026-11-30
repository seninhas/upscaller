# Video Upscaler

A Windows 11 desktop app that upscales videos on an NVIDIA RTX 5070 Ti.

You choose a video, the app reads it (resolution, frame rate, length, codec, HDR, audio and
subtitle tracks), and then it offers only the options that suit that file, with the best one
already selected. Press **Start upscaling** and follow one progress bar.

## The 5070 Ti and the rest of this PC

The app is built for this PC: an RTX 5070 Ti with 16 GB, a Ryzen 7 9800X3D and 32 GB of RAM.

- **The fast method stays on the card from start to finish.** NVDEC decodes the video, CUDA
  resizes it (Lanczos), and NVENC encodes it. The CPU only handles file reading and the audio,
  so a 1080p→4K job should run well above real time.
- **AV1 is the default format.** The 5070 Ti encodes AV1 in hardware, and AV1 gives the
  smallest files. HEVC and H.264 are offered for older TVs and devices.
- **AV1 and HEVC are written in 10-bit.** On this card that costs nothing, and it avoids
  banding in skies and gradients after scaling.
- **The CPU fills in where the card can't.** If NVDEC can't read a file (ProRes, 4:2:2 or
  odd formats), the 9800X3D decodes it and the card does the rest. The AI method gives PNG
  reading and writing 4 threads each, so the card isn't left waiting on the CPU.
- **The card is checked at start-up.** The app runs each NVENC encoder on a second of test
  video and offers only those that work. The header shows the card, its memory and the
  driver version. If NVENC fails (old driver, or an FFmpeg build without NVENC), the app
  says so and falls back to the CPU.

## Setup

1. **FFmpeg**: download a *full* build from <https://www.gyan.dev/ffmpeg/builds/>. Put
   `ffmpeg.exe` and `ffprobe.exe` next to `upscaler-gui.exe`, or anywhere on `PATH`.
2. **Optional, for AI upscaling**: download `realesrgan-ncnn-vulkan` from
   <https://github.com/xinntao/Real-ESRGAN/releases>. Put the `.exe` and its `models`
   folder next to the app.
3. **Build** (Rust from <https://rustup.rs>; the toolchain is pinned in `rust-toolchain.toml`):
   ```
   cargo build --release --locked
   ```
   This produces `target\release\upscaler-gui.exe` (the app) and `target\release\upscaler.exe`
   (the command line).

## Using the app

1. Open `upscaler-gui.exe`. Then drop a video on the window or click **Choose a video…**.
   You can also drop a video onto the `.exe`, or use "Open with".
2. Check what the app found about the file, then choose:
   - **Upscale to**: the standard sizes above your video (1080p, 1440p, 4K, 8K), with the
     scale factor shown.
   - **Method**: **Fast** (GPU scaling) or **AI detail** (Real-ESRGAN). The AI method is
     recommended for 720p and below. It is not offered for HDR video.
   - **Format**: AV1, HEVC or H.264. H.264 is greyed out above 4096 pixels wide.
   - **Quality**: Balanced, High or Maximum.
   - **More options**: MKV or MP4 (the app shows what MP4 would drop or convert in this
     file), deinterlacing, and where to save. By default the output is saved next to the
     source as `name (upscaled 3840x2160).mkv`.
3. **Start upscaling** shows a progress bar, frames per second, speed and time left. **Cancel**
   stops the job, deletes the unfinished file and goes back to your choices.

The output is written as `….partial.mkv` and renamed only when it is complete, so a file
with the finished name is always a complete file.

## Command line

```
upscaler check                      # card, driver and which encoders work
upscaler info  movie.mkv            # what the app would show and recommend
upscaler run   movie.mkv            # upscale with the recommended settings
upscaler run   movie.mkv --resolution 2160 --codec hevc --quality maximum --container mp4
upscaler watch --input D:\in --output D:\out   # upscale whatever lands in a folder
```

Settings for `watch`, tool paths, and the AI scratch folder go in `upscaler.toml` next to the
app (see `upscaler.example.toml`). The window app works without one.

## How it is organised

| File | Role |
|---|---|
| `src/bin/upscaler-gui/main.rs` | the window app (egui): choose → options → working → finished |
| `src/main.rs` | the command line |
| `src/media.rs` | reading a file with ffprobe |
| `src/gpu.rs` | naming the card (`nvidia-smi`) and testing each NVENC encoder |
| `src/options.rs` | what to offer and recommend for a file, and the exact FFmpeg arguments |
| `src/job.rs` | running a job: progress, cancel, partial-then-rename, the AI frame pipeline |
| `src/tools.rs` | finding FFmpeg and Real-ESRGAN |
| `src/watch.rs` | detecting when a file in the watched folder has finished copying |

`cargo test` runs without a GPU or FFmpeg.

## Not done yet

- **NVIDIA RTX Video Super Resolution.** It's the obvious next method for this card: NVIDIA's
  AI upscaler running on the Tensor cores, much faster than Real-ESRGAN. It needs NVIDIA's SDK.
- **HDR10 metadata.** HDR video keeps 10-bit and its colour tags, but the mastering
  brightness metadata may not be carried over.
- **AI progress per file.** The AI method assumes a constant frame rate; variable-frame-rate
  video comes out at its average rate.
- **A queue of several files in the window app.** The command line's `watch` already does this.
- **Tuning.** The quality presets and the AI disk-space estimate are reasoned, not measured.
  They should be tuned on the 5070 Ti.
