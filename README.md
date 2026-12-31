# Officina · Cubiculum · Archivum · Nuntius (`v1.2.0`)

A local Windows 11 media suite tuned for an NVIDIA RTX 5070 Ti:

- **Officina** (`officina-gui.exe`, `officina.exe`, `officina-daemon.exe`) — GPU video and picture
  upscaling (SDR + dynamic HDR10/HLG/Dolby Vision/HDR10+ via `ICtCp` AI SR & dual-plane UltraHDR),
  native ONNX `RIFE v4.25` single-pass `2×` motion smoothing, `< 20 ms` viewport-cropped preview,
  packet-quantile GOP & `TargetVmaf` estimation, web downloads, presets, color grading, repair of
  old videos, better sound, face restoration, Ed25519/Zstd atomic self-updates (for [signed releases](docs/releasing.md)), and the SPKI-pinned TLS 1.3 + Tailscale LAN
  companion server (formerly *Upscaler* / *Video Upscaler*).
- **Cubiculum** (`cubiculum.exe`, `cubiculum-cli.exe`) — local AI Studio and Film Room for creating
  and editing pictures, animations, and short films on your own ComfyUI with chained native ONNX
  finishing: [docs/cubiculum.md](docs/cubiculum.md).
- **Archivum** (`archivum.exe`, `archivum-cli.exe`) — a library that finds your pictures and videos
  by what they show, what is said in them, or their name, and finds duplicates. On the processor,
  only in folders you choose: [docs/archivum.md](docs/archivum.md).
- **Nuntius** (`nuntius-…apk`, `~2.6 MiB` R8 APK) — native Android companion app that pairs with
  Officina over SPKI-pinned TLS 1.3 (home Wi-Fi LAN + Tailscale Happy-Eyeballs) for offline-queued
  sharing, receiving from the PC, photo backup, scanning old photos, a home screen widget, `[In/Out]` trim, offline presets, O(1) `ALPHA_8` touch mask painting + SAM 3.1 auto-mask,
  UltraHDR `Before | After` compare, UnifiedPush wakeups, and remote Cubiculum Studio + Film Deck
  supervision.

Drop in videos, pictures or a whole folder. Officina reads each file (resolution, frame rate,
length, codec, HDR, audio and subtitle tracks; for a picture its size, format, transparency
and orientation) and offers only the options that suit it, with the best one already
selected. A before/after preview shows what you'll get, and an estimate says how big the file
will be and how long it will take. Press **Start** and the queue runs one item after
another.

> **Upgrading from Upscaler:** Existing config (`upscaler.toml`, `UPSCALER_CONFIG`), data files in
> `%APPDATA%\Upscaler` (including pairing tokens, presets, queue, library, and follows), and
> `%LOCALAPPDATA%\Upscaler\tensorrt-cache` are read and migrated automatically with zero data loss;
> legacy files stay untouched as backups.

## The 5070 Ti and the rest of this PC

The app is built for this PC: an RTX 5070 Ti with 16 GB, a Ryzen 7 9800X3D and 32 GB of RAM.

- **The fast method stays on the card from start to finish.** NVDEC decodes the video, CUDA
  resizes it (Lanczos), and NVENC encodes it. The CPU only handles file reading and the audio,
  so a 1080p→4K job with the default settings runs at about 2.4× real time (see
  [Measured speed and size](#measured-speed-and-size)).
- **AV1 is the default format.** The 5070 Ti encodes AV1 in hardware, and AV1 gives the
  smallest files. HEVC and H.264 are offered for older TVs and devices.
- **AV1 and HEVC are written in 10-bit.** On this card that costs nothing, and it avoids
  banding in skies and gradients after scaling.
- **AV1 and HEVC use both of the card's encoders.** Split-frame encoding gives each NVENC
  engine half of every frame: 1.6× to 1.9× faster, with the same size and quality.
- **The CPU fills in where the card can't.** If NVDEC can't read a file (ProRes or odd
  formats), the 9800X3D decodes it and the card does the rest. The RTX 50 series decodes
  4:2:2 H.264 and HEVC itself, so those stay on the card (135 fps against 93 fps when the CPU
  decoded them). For the AI method, SPAN (Natural) and Real-ESRGAN x4plus (Sharp) run in ONNX
  Runtime on TensorRT-RTX (or DirectML), with FFmpeg decoding and encoding frames over pipes
  in resumable one-minute chunks so no intermediate frame images are written to disk.
- **The card is checked at start-up.** The app runs each NVENC encoder on a second of test
  video and offers only those that work. The header shows the card, its memory and the
  driver version. If NVENC fails (old driver, or an FFmpeg build without NVENC), the app
  says so and falls back to the CPU.

## Measured speed and size

Measured on this PC (RTX 5070 Ti, driver 621.14) with FFmpeg 9.1 (gyan.dev full build). The
test clip is 12 s of 60 fps game footage, scaled from a 1440p capture to 1080p. Each speed
is from a single run. Sizes depend heavily on the content: busy game footage like this is
near the top of the range, and calm film scenes come out smaller. The app's estimates use
these numbers.

**1080p → 4K, Fast method** (real time = 60 fps):

| Format | Quality | Speed | × real time | Bitrate | Per hour of video |
|---|---|---|---|---|---|
| AV1 10-bit | Balanced | 210 fps | 3.5× | 20 Mbit/s | 9 GB |
| AV1 10-bit | **High** (default) | 143 fps | 2.4× | 28 Mbit/s | 13 GB |
| AV1 10-bit | Maximum | 95 fps | 1.6× | 65 Mbit/s | 29 GB |
| HEVC 10-bit | Balanced | 186 fps | 3.1× | 26 Mbit/s | 12 GB |
| HEVC 10-bit | High | 72 fps | 1.2× | 39 Mbit/s | 17 GB |
| HEVC 10-bit | Maximum | 61 fps | 1.0× | 55 Mbit/s | 25 GB |
| H.264 | Balanced | 76 fps | 1.3× | 37 Mbit/s | 17 GB |
| H.264 | High | 85 fps | 1.4× | 53 Mbit/s | 24 GB |
| H.264 | Maximum | 63 fps | 1.1× | 67 Mbit/s | 30 GB |

AV1 and HEVC use split-frame encoding (both NVENC engines). Without it they ran at
128/84/57 fps (AV1) and 117/45/34 fps (HEVC), at the same sizes and quality.

**Smaller files (AV1, under More options):** NVENC's ultra-high-quality mode (`-tune uhq`, new
for AV1 on the RTX 50 series), one CQ step lower so the quality stays the same. On the same
clip, at the same VMAF (4K NEG model), files were about 19% smaller on High and about 15% on
Balanced and Maximum, at about a third of the speed (High: 147 → 50 fps, 0.8× real time).
HEVC's version saved only about 5% at half the speed, so it isn't offered.

### How the quality presets were set

Each preset aims for the same picture quality in every format, measured with VMAF (the 4K
model, against a CPU Lanczos upscale of the source, so only the encoder's loss is counted):

| Preset | Target VMAF | AV1 CQ | HEVC CQ | H.264 CQ |
|---|---|---|---|---|
| Balanced | about 98: same as the source to most eyes | 34 | 26 | 25 |
| High | about 99.2: hard to tell apart even up close | 28 | 23 | 22 |
| Maximum | about 99.7: margin for editing or archiving | 21 | 20 | 20 |

The CQ values came from a sweep of 108 encodes on three game clips. A fourth clip that
wasn't used for tuning scored 98.5 to 98.8 (Balanced), 99.4 to 99.6 (High) and 99.8 to 100
(Maximum) in all three formats. The encoder's effort setting (preset p5 to p7, multipass)
moved VMAF by less than 0.3, so it is kept for its effect on speed and size only. Before this
tuning every format used the same CQ, and AV1 High came out at about 65 Mbit/s for the same
quality it now gets at 28.

**Other sources, 1080p → 4K, AV1 High** (measured before split-frame encoding was on):

| Source | Path | Speed |
|---|---|---|
| ProRes 422 HQ, 25 fps | CPU decodes, card scales and encodes | 71 fps |
| H.264 4:2:2, 60 fps | CPU decodes, card scales and encodes (now decoded on the card: 135 fps) | 93 fps |
| H.264 1080i, 30 fps | all on the card, deinterlaced by `bwdif_cuda` to 60p (a frame per field) | 144 fps out, 2.4× real time |
| HEVC HDR10 10-bit, 60 fps | all on the card; colour tags and HDR10 metadata kept | 93 fps |

**AI method** (SPAN 4×, then AV1 High). The model runs in ONNX Runtime on NVIDIA's
TensorRT-RTX. Frames go from one FFmpeg to the model and on to another FFmpeg over pipes, so
no frames are written to disk. Each minute or so of video is encoded as its own part, kept in
a folder beside the output (`upscaler-work-…`) and joined into the finished video at the end,
so a stopped job carries on where it was:

| Source → 4K | AI runtime | Speed |
|---|---|---|
| 720p60 game footage | TensorRT-RTX | 43 fps, about 1.4× real time |
| 720p60 game footage | DirectML (no TensorRT files) | 20 fps |
| 1080i 30 fps (60p out) | TensorRT-RTX | 23 fps |
| 720p60, the old way (Real-ESRGAN `realesr-animevideov3`) | ncnn / Vulkan | 12 fps (74 s for 15 s) |

SPAN keeps fine texture such as grass and gravel, where Real-ESRGAN's video model paints it
flat. That is the AI method's **Natural** style.

For soft, blurry or heavily compressed video (480p web video, old SD recordings), SPAN stays
faithful to the blur. The **Sharp** style runs Real-ESRGAN `x4plus` instead, also on
TensorRT-RTX. It gives crisp edges, but fine texture looks slightly painted, and it is much
slower: about 4 fps for 480p to 4K (2 fps on DirectML), where SPAN runs at about 70.
It is offered for video up to 720p, and suggested up to 576p. The comparison is in [docs/ai-spike-results.md](docs/ai-spike-results.md). The first
job at a new size spends a few seconds preparing TensorRT for it; after that it is cached in
`%LOCALAPPDATA%\Officina\tensorrt-cache` (reusing an existing `%LOCALAPPDATA%\Upscaler\tensorrt-cache`
if present).

The AI method works in one-minute chunks. Each chunk is encoded to a segment; at the end the
segments are joined without re-encoding, and the audio and subtitles are added. If the app
is closed or crashes, the next run of the same job carries on from the last finished chunk.

## Setup

Get `officina-…-win64.zip` from [Releases](https://github.com/seninhas/upscaller/releases) and
unpack it into a folder of its own. For Cubiculum and Archivum, unpack
`cubiculum-…-win64.zip` and `archivum-…-win64.zip` there too. The
programs aren't signed, so Windows may ask the first time: **More info**, then **Run anyway**.

1. **FFmpeg**: open the app and click **Download FFmpeg**. It gets FFmpeg 9.1 (264 MB) from
   <https://github.com/GyanD/codexffmpeg/releases>, checks it, and puts it next to the app. Or do
   it yourself: put `ffmpeg.exe` and `ffprobe.exe` from a *full* build
   (<https://www.gyan.dev/ffmpeg/builds/>) next to `officina-gui.exe`, or anywhere on `PATH`.
2. **Optional, for faster AI upscaling on an NVIDIA RTX card**: the AI method works out of
   the box on DirectML. For twice the speed, get NVIDIA's TensorRT-RTX for ONNX Runtime: the
   Python wheel `onnxruntime-ep-nv-tensorrt-rtx-cu13` from
   <https://pypi.org/project/onnxruntime-ep-nv-tensorrt-rtx-cu13/> (a `.whl` is a zip file).
   Copy the DLLs and NVIDIA's two `TRTRTX_*.txt` files from its
   `onnxruntime_ep_nv_tensorrt_rtx` folder into a `tensorrt-rtx` folder next to the app
   (about 220 MB). `officina check` shows which runtime the AI method
   will use.
3. **AI models** live in the `models` folder next to the app (`span4x-tensorrt.onnx`,
   `span4x-directml.onnx`, `span4x-rgb.onnx` for Natural, and `realesrgan-x4plus.onnx` for Sharp).
   The release zip includes all of them. If you build the app yourself, copy them from
   `assets\onnx` (or set `models` in `officina.toml` / `upscaler.toml`); without `realesrgan-x4plus.onnx`, Sharp
   is greyed out.
4. **Optional, for videos from web pages** (YouTube, Vimeo, …): put `yt-dlp.exe` from
   <https://github.com/yt-dlp/yt-dlp/releases/latest> next to the app. For YouTube, put
   `qjs.exe` (QuickJS, preferred) or `deno.exe` from <https://github.com/denoland/deno/releases/latest> there too. Direct links
   to video files and streams (`.mp4`, `.m3u8`, …) need neither.
   For **pages with many pictures** (albums, galleries), also put `gallery-dl.exe` (22 MB) from
   <https://codeberg.org/mikf/gallery-dl/releases> there.
5. **To build it yourself instead** (Rust from <https://rustup.rs>; the toolchain is pinned in `rust-toolchain.toml`):
   ```
   cargo build --release --locked
   ```
   This produces `target\release\officina-gui.exe` (the app), `target\release\officina.exe`
   (the command line), `target\release\officina-daemon.exe` (the tray daemon), Cubiculum's
   `cubiculum.exe` and `cubiculum-cli.exe`, and Archivum's `archivum.exe` and `archivum-cli.exe`.

## Using the app

1. Open `officina-gui.exe`, then drop videos, pictures or folders on the window, or click
   **Add**. You can also drop them onto the `.exe`, or use "Open with".
   For a video on the web, click **Link** and paste its address, or just press Ctrl+V with
   a link copied. It downloads to `Videos\Downloaded` in your user folder, then joins the
   queue like any other video. The app picks the best original copy: on YouTube, the
   highest resolution with the most bits, never YouTube's own AI-upscaled copies. Only
   download videos you have the right to: your own, Creative Commons or public domain.
   Some videos are shown only to signed-in viewers (on X, posts marked sensitive). For
   those, pick your browser under **Use my sign-in from**: yt-dlp then uses your sign-in
   from that browser, sending it only to the site. Firefox works best; Edge and Chrome
   must be closed completely, and newer versions may refuse. If yours refuses, export a
   `cookies.txt` from it with a browser extension while signed in, and pick **Cookies file**
   instead. Two downloads run at a time; more links wait their turn.
2. Each video goes into the queue on the left, with a thumbnail. Click one to see what the
   app found and to choose:
   - **Upscale to**: the standard sizes above your video (1080p, 1440p, 4K), with the
     scale factor shown.
   - **Method**: **Fast** (GPU scaling) or **AI detail** (a neural network). The AI method is
     recommended for 720p and below. It is not offered for HDR video. For video up to 720p,
     **AI style** picks **Natural** (SPAN: faithful, fast) or **Sharp** (Real-ESRGAN x4plus:
     crisp edges for soft video, much slower).
   - **Format**: AV1, HEVC or H.264, or ProRes and DNxHR [for editing programs](#for-editing-programs).
   - **Quality**: Balanced, High or Maximum (see
     [How the quality presets were set](#how-the-quality-presets-were-set)).
   - **More options**: MKV or MP4 (the app shows what MP4 would drop or convert in this
     file), deinterlacing, smaller AV1 files (slower), and where to save. Deinterlacing
     makes a frame of each field, so 50i becomes 50p and motion stays smooth. By default the output is saved next to the
     source as `name (upscaled 3840x2160).mkv`.
   - **Use these settings for every video** applies the choices to the rest of the queue
     where each file allows them, and remembers them for next time.
     Files still waiting when you close the app keep their own settings.
3. The **preview** shows one frame before and after, with a divider you can drag. Scroll to
   zoom, drag to move around, and double-click to see it at 1:1. The slider picks the frame.
   The AI preview takes about two seconds.
4. The **estimate** shows the output size, how long it will take, and free disk space.
5. **Start all** runs the queue one video at a time. The window title shows the progress, and
   the taskbar button flashes when the queue is done. **Cancel current** stops one video;
   **Stop all** stops the queue. Finished videos show their size, time and speed, with
   **Play** and **Show in folder**. If the window isn't in front, Windows shows a
   notification when the queue is done or an item fails. The queue, and what comes from your
   phone, goes on while the window is minimized.
6. **Small copy** on a finished video makes an MP4 that plays nearly anywhere, next to the
   original: **For phone and TV** (H.264, up to 1080p), **Under 25 MB** or **Under 10 MB**. If
   a video is too long to look good at that size, the app says so instead.

7. **When done** in the bottom bar can put the PC to **sleep** or **shut it down** once
   everything is finished, this time only. It waits for downloads, your phone's items and
   ComfyUI, then counts down 60 seconds with a **Cancel** button. It is normal sleep, not
   hibernation, so your phone can still wake the PC. Closing the window while something is
   running asks first.

**Presets.** Under **Preset**, at the top of a file's settings, **Save…** keeps them all under a
name: size, engine, format, quality, motion, faces and colours, but not the trim or a marked area. Choose
one from the list for the selected file, or for several: Ctrl+click adds a file to the selection,
Shift+click takes all up to it, and Ctrl+A every one. **For all** uses it for the whole queue.
Each file takes what fits it, and the window says what was left out. Saving a picture's settings
under the name of a preset for videos makes it good for both. The watched folder and each followed
channel can have a preset of their own, under **Auto**. Presets don't change your usual settings.

**Colours.** Open **Colours** in a file's settings for brightness, contrast, saturation and
temperature, each from -100 to 100, and for a colour table of your own (a `.cube` file, which goes
before the sliders). The preview shows the result. It works for videos and pictures, but not for HDR.
They are changed on the processor, at about 180 frames a second for
1080p; AI detail is slower than that anyway, and the time shown for a file includes it.

**Repair old videos.** Open **Repair** in a video's settings. The heading says when black bars or a
film converted for TV were found.

- **Noise and grain**: light, medium or strong. The stronger, the more fine detail goes too.
- **Cut off black bars**: found by themselves, and cut only when you switch it on.
- **Steady a shaky picture**: follows the camera through the whole video first, so it takes
  longer, and enlarges the picture a little to hide the moving edges.
- **Undo the conversion for TV**: for film shown on American or Japanese TV or DVD at 29.97 frames a
  second. It gets its own 24 back, which takes out the stutter.

The preview shows noise and bars; **Play 5 seconds** shows the rest in motion. The first two are for
SDR video, the last two for 8-bit SDR. They run on the processor, before the upscaling. A preset
keeps the noise setting, but not what belongs to one video. No AI is used, so nothing is made up
that wasn't there.

**Better sound.** Under **Sound**: **Even loudness** makes a video as loud as your others (-16 LUFS),
with less between its quiet and loud parts; **Less hiss and hum** listens for the noise in each
track and takes that out; **Clearer speech** brings voices forward. **Hear before** and **Hear
after** play the same 10 seconds. All are off at first, and then the sound is copied untouched. When
one is on, the sound is written again, and the app says what that loses, such as Dolby Atmos.

<a id="for-editing-programs"></a>
**For editing programs.** Under **Format**, **ProRes** (422 HQ) and **DNxHR** (HQX) make a file for
an editing program such as DaVinci Resolve, Premiere Pro, Final Cut Pro or Avid: a `.mov` in 10-bit
4:2:2 with uncompressed sound, at a steady frame rate, without subtitles. These files are many
times larger. At 4K and 30 frames a second, DNxHR always takes about 6.6 GB a minute; ProRes takes
about the same, less for calm pictures and more for grainy ones. They have one quality, so
**Quality** and MKV or MP4 don't apply. No graphics card writes them, so the processor does; on a
Ryzen 7 9800X3D, that ran at 40 (DNxHR) to 80 (ProRes) frames a second in 4K. SDR video becomes BT.709, HDR stays
HDR. Many video players and phones can't play them. The next file starts with your usual format
again; save a preset to use one of these often.

**Clean up an area.** Under **Trim**, **Draw a box** marks a place in your own video, such as a
date stamp or a scratch, and fills it in from what is around it, before upscaling. The preview
shows it before and after, and the original is never changed. It suits small marks on a plain
background; over detail it leaves a soft patch. It is for 8-bit SDR video you add yourself, one
at a time: it isn't offered for downloads, files from a phone or the watched folder, and it
never looks for marks on its own. For pictures, use
**Fill a box** in Cubiculum.

**Smoother motion.** Under **Motion**, **Smoother** doubles the frame rate before upscaling: 24
frames a second become 48, and 30 become 60. An AI model (RIFE) in your own ComfyUI makes a
frame between every two. Where the scene changes or nothing moves, a frame is shown twice
instead. It is for SDR video up to 1080p and 30 fps, on an NVIDIA card. Two hours of 1080p at 24
fps take about 80 minutes on the RTX 5070 Ti, before the upscaling. A stopped job carries on from
its last finished half minute. Films lose some of their film look, and very fast movement can
smear. It needs ComfyUI 0.43 or later and `rife_v4.26.safetensors` (22.7 MB, from
[Comfy-Org/frame_interpolation](https://huggingface.co/Comfy-Org/frame_interpolation)) in
ComfyUI's `models/frame_interpolation` folder.

**Face restoration.** Optional native ONNX face restoration sharpens and recovers faces in
pictures and videos after upscaling using **YuNet** face detection and **GFPGAN v1.4** (or an
optional manually installed `codeformer.onnx` in `models/`), with adjustable blend strength
(`0.1`–`1.0`, default `0.65`). Install the verified models once via **GET FACE MODELS** in the app
or `officina install-face-models`, then toggle **Restore faces** in the app or pass
`--faces [STRENGTH]` on the command line.

**Playlists and channels.** Paste a playlist or channel link and the app lists its videos (up
to 200) with a tick box each. If the link also names one video, **Just this video** downloads
only that. **Follow** looks for new videos every 6 hours, and downloads, queues or upscales
them, as you choose for each, with your usual settings or a preset. Videos already there when you start following are left alone. It
adds at most 10 per check, and none when less than 20 GB is free. The list is under **Auto** in
the top bar and in `%APPDATA%\Officina\follows.toml`.

**Gallery pages.** Paste a link to an album or a page with many pictures and the app lists them
(up to 200): tick the ones you want, and they download and join the queue. It needs
`gallery-dl.exe` next to the app, and uses the sign-in you picked. It only takes pages that
yt-dlp doesn't know; a link that yt-dlp does know is downloaded as before. As with videos, only
download what you have the right to. It doesn't get around paywalls or copy protection.

**Watched folder** (under **Auto**). Pick a folder, and new videos and pictures that land in it
are upscaled with your usual settings or a preset into its `Upscaled` folder, or another one you
pick.
Files that were there already are left alone, and finished ones aren't done again after a
restart. Following and watching work while the window or the background server is open.

**Send to your phone.** **To phone** on a finished item sends it to Nuntius. In the phone window
(**LAN** in the top bar) you can also drop files on it, pick them, or type a link or a text. There
you can put the phone into Explorer's **Send to** menu too, which works without opening the window.
Each thing goes only to the phone you pick, and says when it has arrived. Keep a file where it is
until then: it is sent from there, not copied. It arrives at once while Nuntius is open or push is
set up, otherwise within about 15 minutes. Cubiculum's private works can't be sent.

**The background server's items**, mostly from your phone, have their own section under the
window's queue, with the same controls. The window, the background server and the command line
use the graphics card one at a time, in the order they asked; the others show "Waiting for the
other job". When programs outside Upscaler have filled the card's memory, the window says so
before you start an AI video, which can then take several times as long. Pictures aren't
affected.

**yt-dlp** updates itself once a day when nothing is downloading, and when a download fails for
an unclear reason, which is then tried once more. The switch is under **Auto**.

Your last choices and folder are saved in `%APPDATA%\Officina\settings.toml` (automatically
migrated from `%APPDATA%\Upscaler` or `%APPDATA%\Video Upscaler` on first run), and presets in
`presets.json` next to it.

### New versions

Officina, Cubiculum and Archivum show a line at the top when a newer version is out, with a button to its
page. They never install anything themselves. To know, they ask GitHub for the latest release at
most once a day, and send nothing about you or your PC. The switch is under **AUTO** in Officina
and under **SETTINGS** in Cubiculum; it counts for all.

### Pictures

PNG, JPEG, WebP, AVIF, BMP, TIFF and still GIF pictures go in the same queue. A picture's
options are:

- **Upscale to**: 2×, 3× or 4×, or 4K or 8K on the long side.
- **Method**: **Fast** (Lanczos) or **AI detail**, with the same **Natural** and **Sharp**
  styles as video. AI is offered up to 4096 pixels on the long side, for 8-bit pictures.
- **Strength**, for Sharp: from 0 (like Natural) to 100 (all of Sharp, the default). In between
  both run and their pictures are mixed, which takes about a tenth longer than Sharp alone. The
  preview follows as you move it, and the app remembers it for the next pictures.
- **Format**: the original's, PNG, JPEG, WebP or AVIF. Formats that would lose the picture's
  transparency are greyed out.
- **Old photo**, for a scan or a photograph of a print: takes out grain and brings faded colours
  back. Both are measured first, so a good picture stays nearly as it is, and a brown photo stays
  brown. The original isn't touched. Not for HDR, HEIC or transparent pictures.

For a picture, the preview *is* the result: the app does the whole job and shows it in the
before/after viewer, and **Start** saves that file without doing the work again. The picture
is turned upright from its EXIF orientation, and transparency is kept exactly. PNG and JPEG
keep the colour profile; WebP and AVIF are written as sRGB.

| 4000 × 3000 photo to 8000 × 6000 | Time |
|---|---|
| Fast | 0.4 s |
| AI, Natural (TensorRT-RTX) | 3.4 s |
| AI, Sharp (TensorRT-RTX) | 13 s |

How it works, and what was measured, is in [docs/image-upscaling.md](docs/image-upscaling.md).

### Creating and editing with AI

This moved to its own app, Cubiculum, with a queue, a gallery, painting and creating from text:
[docs/cubiculum.md](docs/cubiculum.md). **Edit in Cubiculum**, above the preview, opens the
video or picture there, or the finished file once there is one. Cubiculum's
**Upscale** button brings a result back here to make it larger.

The output is written as `….partial.mkv` and renamed only when it is complete, so a file
with the finished name is always a complete file.

## Command line

```
officina check                      # card, driver and which encoders work
officina info  movie.mkv            # what the app would show and recommend
officina info  https://www.youtube.com/watch?v=...   # what a download would get, without downloading
officina run   movie.mkv            # upscale with the recommended settings
officina run   movie.mkv --resolution 2160 --codec hevc --quality maximum --container mp4
officina run   movie.mkv --codec prores     # for an editing program, a .mov; or dnxhr
officina run   movie.mkv --smaller          # AV1: about 15-20% smaller, about 3x slower
officina run   old-480p.mp4 --method ai --sharp   # Sharp AI style for soft video (--natural for SPAN)
officina run   movie.mkv --start 0:15 --end 1:30  # upscale only a trimmed clip
officina run   movie.mp4 --clean 440,400,160,40  # fill in a date stamp: x,y,width,height in pixels
officina run   movie.mkv --smooth   # twice the frame rate, made in your ComfyUI
officina run   portrait.jpg --faces=0.7     # restore faces with ONNX (default strength 0.65)
officina run   movie.mp4 --brightness 15 --temperature -20 --cube film.cube  # colours; --contrast and --saturation too
officina info  old.mkv              # also says whether it has black bars, or is film converted for TV
officina run   old.mkv --noise medium --cut-bars --steady   # repair: --undo-tv too; --cut-bars=x,y,width,height by hand
officina run   old.mkv --even-loudness --less-hiss --clear-speech   # better sound
officina presets                    # the presets saved in the window
officina run   movie.mkv --preset "TV"   # with one of them; other options go on top (watch has it too)
officina install-face-models        # download and verify YuNet + GFPGAN v1.4 face models
officina run   https://www.youtube.com/watch?v=...   # download first, then upscale
officina run   https://www.youtube.com/playlist?list=... --playlist   # expand playlist (up to 50)
officina run   https://example.com/album/1 --playlist   # the first 50 pictures of a gallery page
officina run   photo.jpg --scale 4 --sharp --format avif   # pictures: --scale or --long, --format
officina run   photo.jpg --strength 60   # pictures: between Natural (0) and Sharp (100)
officina run   scan.jpg --old-photo      # pictures: less grain, faded colours back
officina run   https://example.com/photo.png   # a direct link to a picture works too
officina download <link>            # only download, into the download folder
officina copy  movie.mkv --for phone   # a small MP4: phone, 25mb or 10mb
officina send  movie.mp4 https://example.org --text "Hello"   # to a phone with Nuntius (--to NAME if there are more)
officina send                       # the phones, and what is on its way
officina update-ytdlp               # sites change often; a newer yt-dlp fixes most failures
officina serve                      # run the Wi-Fi LAN companion server + print QR pairing code
officina serve --install-startup    # start the windowless background daemon (officina-daemon.exe) on login
# sign_in_browser = "firefox" (or a cookies.txt path) in officina.toml (or upscaler.toml): download signed in
officina watch --input D:\in --output D:\out   # upscale videos and pictures that land in a folder
```

### Nuntius Android companion app (Wi-Fi LAN proxy)

The `android/` folder contains a native Kotlin + Jetpack Compose companion app (**Nuntius**) that pairs with your Windows PC over home Wi-Fi via QR code (`LAN` button in the top bar or `officina serve`):

- **Share Sheet proxy:** Share links (YouTube, X, Vimeo, direct video/image URLs) or local phone photos/videos straight to **Send to Officina PC** in *Queue*, *Auto-upscale*, or *Download only* mode.
- **Style and size:** With *Auto-upscale* you can also ask for *Natural* or *Sharp*, and for *2×* or *4K*. Left alone, the PC decides as before. What a video or picture can't have, it gets as the PC suggests. The phone remembers the choice.
- **Lost connections:** Sending a file, saving to the gallery and sharing go on where they stopped. The PC keeps an unfinished file for 3 days. A file shows up in the gallery, or in the PC's download folder under its own name, only once it is whole.
- **Quick Settings tile ("Send link") & Paste:** Copy a link anywhere, then either swipe down and tap the **Send link** Quick Settings tile (added from the app's PC sheet) to send it from a small translucent sheet over any app, or open the app and paste it straight from the clipboard—no overlay permission needed.
- **Check this phone:** In the app's PC sheet. Tests the network, pairing, permissions, battery settings, queue health, and recent process exits, and sends the result to the PC, where it opens in the phone window (kept in `%APPDATA%\Officina\phone-reports`). No links, copied text or pairing token are included.
- **Dual offline queue:** When you are away from home Wi-Fi or the PC is asleep, shared URLs and staged copies of local images/videos queue safely on-device in Room and flush automatically over Wi-Fi via `WorkManager` as soon as the PC (or its low-energy background `officina-daemon.exe`) is reachable. If the router gave the PC a new address, the phone finds it again by itself, and sends nothing until that PC has proved it knows the pairing token. Items the PC refuses, such as a file over its size limit, stay in the list with the reason and are sent again only when you tap SYNC.
- **Background server:** `officina serve` and the daemon use the sign-in and preferred format and quality set in the window, and keep unfinished items in `%APPDATA%\Officina\server-queue.toml`, so they carry on after a restart.
- **Live progress & Gallery round-trip:** Streams live progress over Server-Sent Events (SSE) and saves finished upscaled files straight into Android Gallery (`Pictures/Officina` or `Movies/Officina`).
- **Finished notifications:** While something you sent is unfinished, a quiet notification shows its progress, with **Cancel** to stop it, on the PC too, or to stop sending it. Then the phone says it's finished, with **Play** and **Save**, or why it failed. Android allows about 6 hours of this a day; after that the phone checks every 15 minutes. **Save finished files to this phone** in the PC sheet saves them by itself (off by default).
- **Library:** Everything this phone sent that has finished, kept in `%APPDATA%\Officina\phone-library.toml`. Play it without saving it first (pictures zoom to their single pixels), save, share, or have the PC make a small copy, which also helps when the phone can't play the format. Search it by name, show only videos or pictures, sort it, or hold an item to select several to save or remove at once. **Remove** only takes it off the list; the file stays on the PC. A phone sees only what it sent.
- **From your PC:** Files, links and texts that you send in Officina. Pictures and videos go to the gallery, other files to `Download/Officina`, and a cut connection goes on where it stopped. The Library lists them under **From PC**. Links open only when you tap them, and nothing opens by itself. They arrive at once while the app is open or push is set up, otherwise within about 15 minutes (Android's shortest interval; battery savers can make it longer). The switch is **Receive from the PC** in the PC sheet. It needs 1.1 on both sides.
- **Photo backup:** Copies the phone's photos and videos to `Pictures\From phone\<year-month>` on the PC. Off until you turn on **Back up photos and videos** in the PC sheet; then choose **EVERYTHING** or **FROM TODAY**, and, if you like, **Only while charging**. It uses Wi-Fi only, goes on where a cut connection stopped, checks every file, and sends none twice. Nothing is upscaled by itself, and **nothing is ever deleted**, on the phone or the PC: a photo you delete on the phone stays on the PC. It stops when the PC has less than 20 GB free, and says so. For another folder, set `phone_folder` in `officina.toml`. It needs 1.2 on both sides.
- **Scan old photos:** **SCAN AN OLD PHOTO**, under **+ SEND LINK / MEDIA**. Lay the photo on something plain and take a picture, or choose one you have. The app finds its four corners; drag them if they aren't right. The phone straightens it, and the PC takes out grain, brings faded colours back and enlarges it. **Repair faces** is off unless you tick it, because it can change how someone looks; the tick is only there when the PC has the face models. The PC keeps the straightened, unrepaired scan in its download folder too. It needs 1.2 on both sides.
- **Home screen widget:** What the PC is doing, the latest finished files, and a button that sends the link you copied. While the app is closed it is updated about every 15 minutes. **Hide names on the widget** in the PC sheet leaves only the progress; private works never show. **Add widget** is in the same place.
- **Playlists and followed channels:** Send a playlist or channel link and choose from its videos, or tap **FOLLOW** to have the PC look for new ones. The PC sheet lists what is followed. It needs the PC version that has this.
- **Gallery pages:** Send a link to a page with many pictures and tick the ones you want. It needs `gallery-dl` on the PC (see Setup).
- **Create & finish from the phone:** Describe a picture, edit a photo (including a **touch mask brush** to paint exactly where changes apply), **animate** a photo into a 2–5 s clip, or create a **clip from text**, optionally chaining post-generation **AI finishing** (HD/4K upscale, 2× motion smoothing for clips, and ONNX face restoration). Cubiculum itself doesn't have to be open; the PC hands VRAM cleanly from ComfyUI to Officina, and the result lands in both the phone's Library and Cubiculum's gallery. Requests wait on the phone while the PC is away. Requests for adult content from a phone are always refused, whatever Cubiculum's setting.
- **Cubiculum Gallery on the phone:** Browse, search, favourite, stream, and save works from the PC's Cubiculum gallery directly over Wi-Fi. Works in Cubiculum's `Private/` vault stay hidden (and blocked with HTTP 403) unless Cubiculum's Adult setting is enabled on the PC **and** the phone explicitly unlocks the vault behind Android device lock.
- **Wake the PC:** A switch in the PC sheet, with a **Test** button (off by default). When you send something, tap SYNC or open the Library and the PC is asleep, the phone wakes it and waits up to 45 seconds. Automatic retries never wake it. It works from sleep, not after a shutdown, and the PC needs a wired connection and a network card that Windows allows to wake it. The PC then stays awake until your items are done, plus 5 minutes.
- **Install:** When a [GitHub release](https://github.com/seninhas/upscaller/releases/latest) has a `nuntius-v….apk`, download and open it on the phone, which asks once whether to allow it. Releases have one once the app's signing key is set up ([docs/releasing.md](docs/releasing.md)); 1.0.0 and 1.0.1 don't. It keeps the `com.upscaler.companion` package ID, so upgrading from an *Upscaler Companion* signed with the same key preserves your pairing and queue. **Apps from before 1.0 can't connect to a PC with 1.0 or later**, which takes only encrypted connections; until you have the new app, set `require_tls = false` under `[companion]` in `officina.toml`.
- **Build:** `cd android && .\gradlew.bat testDebugUnitTest lintDebug assembleDebug` (also built automatically by `.github/workflows/android.yml`).

Settings for `watch`, tool paths, the AI runtime and its scratch folder go in
`officina.toml` next to the app (see `officina.example.toml`; legacy `upscaler.toml` and `UPSCALER_CONFIG` are still supported). The window app works without one.

## How it is organised

| File | Role |
|---|---|
| `src/bin/upscaler-gui/main.rs` | the window app (egui): the queue, background work, messages |
| `src/bin/upscaler-gui/companion.rs` | Phone Companion bridge and QR pairing state for the window app |
| `src/bin/upscaler-gui/colours.rs` | the colour correction in the settings |
| `src/bin/upscaler-gui/restore.rs` | repair and sound in the settings, and their samples |
| `src/bin/upscaler-gui/post.rs` | sending to the phone: the button, the phone window's part, Explorer's menu |
| `src/bin/upscaler-gui/presets.rs` | choosing and saving presets, and selecting several files |
| `src/bin/upscaler-gui/auto.rs` | the background server's items, playlists, followed channels, the watched folder's settings and "when done" |
| `src/bin/upscaler-daemon.rs` | low-energy, windowless Windows background companion daemon |
| `src/bin/upscaler-gui/views.rs` | the window's screens and panels |
| `src/ui/compare.rs` | the before/after viewer (divider, zoom, pan) |
| `src/ui/ffmpeg.rs` | the in-app **Download FFmpeg** button and progress widget |
| `src/ui/news.rs` | the new-version banner and toggle shared by the windows |
| `src/ui/test_harness.rs` | shared headless `egui` test harness for window integration tests |
| `src/ui/theme.rs` | colours, fonts and the shared widgets |
| `src/config.rs` | reading and writing `upscaler.toml` settings |
| `src/prefs.rs` | remembered choices and unfinished queue persistence, shared by the window and the background server |
| `src/main.rs` | the command line (`check`, `info`, `run`, `serve`, `watch`, …) |
| `src/queue.rs` | shared headless ingestion, download and upscaling queue |
| `src/report.rs` | self-check reports sent by the phone |
| `src/server/` | Wi-Fi LAN HTTP/1.1 + SSE + Range companion server (`mod`, `auth`, `qr`, `routes`, `startup`), QR pairing, mDNS |
| `src/client.rs` | how the window talks to the background server |
| `src/look.rs` | colour tables: correction for one file, and matching and looks for films |
| `src/repair.rs` | repairing old videos: noise, black bars, shaking, film converted for TV |
| `src/old_photo.rs` | old photos: measuring and removing grain, and bringing faded colours back |
| `src/backup.rs` | the phone's photo backup: where a file goes, and which are there already |
| `src/sound.rs` | better sound: measuring and setting the loudness, hiss and hum, speech |
| `src/outbox.rs` | what waits for which phone, and Explorer's "Send to" menu |
| `src/preset.rs` | settings saved under a name, shared by the window, the background server and the command line |
| `src/chores.rs` | what goes on by itself: checking followed channels, the watched folder, yt-dlp updates |
| `src/follow.rs` | followed channels and which of their videos are new |
| `src/power.rs` | sleep or shut down |
| `src/vram.rs` | GPU/VRAM handoff between ONNX/NVENC and ComfyUI, and the programs taking turns on the card |
| `android/` | native Kotlin + Jetpack Compose Android Companion proxy app |
| `src/media.rs` | reading a file with ffprobe |
| `src/hdr.rs` | HDR: Dolby Vision and HDR10+ data for each frame, and AI scaling of HDR pictures |
| `src/mkv.rs` | going through a Matroska stream frame by frame, for `hdr.rs` |
| `src/gpu.rs` | naming the card (`nvidia-smi`) and testing each NVENC encoder |
| `src/options.rs` | what to offer and recommend for a video, and the exact FFmpeg arguments |
| `src/picture.rs` | the same for a picture: sizes, method, format, and the FFmpeg arguments |
| `src/image.rs` | running an AI model on a picture in overlapping tiles |
| `src/job.rs` | running a job: progress, cancel, partial-then-rename, the chunked AI pipeline, pictures |
| `src/onnx.rs` | the AI model in ONNX Runtime (TensorRT-RTX or DirectML) |
| `src/face.rs` | native ONNX face detection (YuNet) and restoration (GFPGAN v1.4 / CodeFormer) + verified model installer |
| `scripts/fake_comfyui.py` | a stand-in for ComfyUI, to test Cubiculum without a graphics card |
| `assets/onnx/` | the AI model, with its licence (`scripts/build_onnx_models.py` makes it) |
| `src/smooth.rs` | smoother motion: the pieces, resuming, and joining them for upscaling |
| `assets/comfy/` | the small ComfyUI node that makes the frames, streaming them through FFmpeg |
| `src/preview.rs` | thumbnails and the before/after frames |
| `src/estimate.rs` | output size and time, from the measurements above |
| `src/make.rs` | pictures that a phone asks for, made in the companion server |
| `src/upload.rs` | uploads from the phone that go on after a lost connection |
| `vendor/tiny_http/` | the web server library, with two fixes against crashes from the network |
| `src/tools.rs` | finding FFmpeg, yt-dlp, and what runs the AI method |
| `src/ffmpeg.rs` | downloading and verifying the pinned FFmpeg build (`curl` + `tar`) |
| `src/shell.rs` | handing files to Windows: opening, revealing in Explorer, and the Recycle Bin |
| `src/units.rs` | parsing and formatting human-readable timestamps, sizes, durations and frame rates |
| `src/comfy.rs` | finding ComfyUI, starting it, its progress |
| `src/handover.rs` | one window per app, and passing files to Cubiculum and back |
| `src/fetch.rs` | downloading from a link (FFmpeg for direct links to videos and pictures, yt-dlp for web pages) |
| `src/gallery_page.rs` | listing the pictures of a web page with gallery-dl |
| `src/library.rs` | what each phone sent and where the finished file is |
| `src/share.rs` | small copies: sizes, bitrates and the FFmpeg arguments |
| `src/notify.rs` | Windows notifications |
| `src/news.rs` | asking GitHub once a day whether there is a newer version |
| `src/wake.rs` | the address a phone needs to wake this PC, and staying awake for its items |
| `src/watch.rs` | detecting when a file in the watched folder has finished copying |

Cubiculum's own files are listed in [docs/cubiculum.md](docs/cubiculum.md), Archivum's in [docs/archivum.md](docs/archivum.md).

`cargo test` runs without a GPU or FFmpeg. `cargo test -- --ignored` also runs the AI model
on DirectML.

## Next steps

The plan is in [ROADMAP.md](ROADMAP.md), with a GitHub issue for each item. Done so far: the
test run on the RTX 5070 Ti, the before/after preview, the AI method in chunks, estimates,
remembered choices and the queue, the tuned quality presets, and SPAN on TensorRT-RTX in
place of Real-ESRGAN, pictures, Cubiculum for creating and editing, and downloadable releases.

## Licence

[MIT](LICENSE), for this project's own code. The AI models have their own licences, in
[assets/onnx/README.md](assets/onnx/README.md). Each download has those of the software built into
it, in `THIRD-PARTY-LICENCES.txt`. FFmpeg, ComfyUI and ComfyUI's models aren't part of this project
and have their own licences; Qwen-Image-2.1's allows research and evaluation only, nothing commercial.
