# Video Upscaler

A Windows 11 desktop app that upscales videos on an NVIDIA RTX 5070 Ti.

You choose a video, the app reads it (resolution, frame rate, length, codec, HDR, audio and
subtitle tracks), and then it offers only the options that suit that file, with the best one
already selected. Press **Start upscaling** and follow one progress bar.

## The 5070 Ti and the rest of this PC

The app is built for this PC: an RTX 5070 Ti with 16 GB, a Ryzen 7 9800X3D and 32 GB of RAM.

- **The fast method stays on the card from start to finish.** NVDEC decodes the video, CUDA
  resizes it (Lanczos), and NVENC encodes it. The CPU only handles file reading and the audio,
  so a 1080p→4K job with the default settings runs at about 2.3× real time (see
  [Measured speed and size](#measured-speed-and-size)).
- **AV1 is the default format.** The 5070 Ti encodes AV1 in hardware, and AV1 gives the
  smallest files. HEVC and H.264 are offered for older TVs and devices.
- **AV1 and HEVC are written in 10-bit.** On this card that costs nothing, and it avoids
  banding in skies and gradients after scaling.
- **AV1 and HEVC use both of the card's encoders.** Split-frame encoding gives each NVENC
  engine half of every frame: 1.6× to 1.9× faster, with the same size and quality.
- **The CPU fills in where the card can't.** If NVDEC can't read a file (ProRes, 4:2:2 or
  odd formats), the 9800X3D decodes it and the card does the rest. The AI method gives PNG
  reading and writing 8 threads each, which roughly triples Real-ESRGAN's default speed
  (about 14 fps for 720p→4K). PNG handling on the CPU is still the limit there: the card
  sits at about 60%.
- **The card is checked at start-up.** The app runs each NVENC encoder on a second of test
  video and offers only those that work. The header shows the card, its memory and the
  driver version. If NVENC fails (old driver, or an FFmpeg build without NVENC), the app
  says so and falls back to the CPU.

## Measured speed and size

Measured on this PC (RTX 5070 Ti, driver 621.14) with FFmpeg 9.1 (gyan.dev full build). The
test clip is 12 s of 60 fps game footage, scaled from a 1440p capture to 1080p. Each speed
is from a single run, as the app reported it at the end of the job. Sizes depend heavily on
the content: busy game footage like this is near the top of the range, and calm film scenes
come out smaller.

**1080p → 4K, Fast method** (real time = 60 fps):

| Format | Quality | Speed | × real time | Bitrate | Per hour of video |
|---|---|---|---|---|---|
| AV1 10-bit | Balanced | 222 fps | 3.7× | 36 Mbit/s | 16 GB |
| AV1 10-bit | **High** (default) | 139 fps | 2.3× | 65 Mbit/s | 29 GB |
| AV1 10-bit | Maximum | 104 fps | 1.7× | 80 Mbit/s | 36 GB |
| HEVC 10-bit | Balanced | 205 fps | 3.4× | 33 Mbit/s | 15 GB |
| HEVC 10-bit | High | 84 fps | 1.4× | 49 Mbit/s | 22 GB |
| HEVC 10-bit | Maximum | 63 fps | 1.1× | 68 Mbit/s | 31 GB |
| H.264 | Balanced | 79 fps | 1.3× | 41 Mbit/s | 19 GB |
| H.264 | High | 93 fps | 1.5× | 59 Mbit/s | 27 GB |
| H.264 | Maximum | 66 fps | 1.1× | 79 Mbit/s | 35 GB |

AV1 and HEVC are with split-frame encoding. Without it, on the same clip, they ran at
128/84/57 fps (AV1) and 117/45/34 fps (HEVC), at the same sizes. VMAF against a CPU Lanczos
upscale of the source moved by at most 0.15 either way (AV1 High: 99.89 both ways).

The quality presets use the same CQ for all three formats, so the same preset doesn't give
the same quality in each. Tuning them is [roadmap item 8](ROADMAP.md).

**Other sources, 1080p → 4K, AV1 High** (measured before split-frame encoding was on):

| Source | Path | Speed |
|---|---|---|
| ProRes 422 HQ, 25 fps | CPU decodes, card scales and encodes | 71 fps |
| H.264 4:2:2, 60 fps | CPU decodes, card scales and encodes | 93 fps |
| H.264 1080i, 30 fps | all on the card, deinterlaced by `bwdif_cuda` | 87 fps |
| HEVC HDR10 10-bit, 60 fps | all on the card; colour tags and HDR10 metadata kept | 93 fps |

**720p → 4K, AI method** (Real-ESRGAN `realesr-animevideov3` at 3×, then AV1 High): a 15 s,
60 fps clip took 78 s, about 5 hours per hour of video. Real-ESRGAN ran at 14 fps and the
encode at 86 fps. The output was 22 Mbit/s (10 GB per hour). The card is about 60% busy
during the Real-ESRGAN step, because the CPU's PNG reading and writing can't keep up.
Running two Real-ESRGAN processes side by side, or using bigger tiles, made no difference
(13 to 14 fps). The PNGs took about 0.9 bytes per pixel on disk; before it starts, the app
checks that the frames will fit in the scratch folder.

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
   - **Upscale to**: the standard sizes above your video (1080p, 1440p, 4K), with the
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

## Next steps

The plan, in order, is in [ROADMAP.md](ROADMAP.md), with a GitHub issue for each item. The
first item, a test run on the RTX 5070 Ti, is done: the GPU paths work, and the results are
under [Measured speed and size](#measured-speed-and-size). CI has no NVIDIA card, so it still
only builds the app and tests the logic. Next come a before/after preview, Real-ESRGAN in chunks,
NVIDIA RTX Video Super Resolution, size and time estimates, remembered choices and a queue,
downloadable releases, HDR10 metadata, and quality presets tuned by measurement.
