# Research: upscaling images too

**Short answer: yes, and cheaply.** Everything an image needs is already in the app:
Real-ESRGAN upscales single images natively, FFmpeg reads and writes every common image
format, and the queue, preview and estimates in the window work the same way for a picture as
for a video. What's needed is a second kind of item in the queue and a model choice that
suits photos and game screenshots. HDR screenshots (`.jxr`) are the one awkward part.

Measured on this PC (RTX 5070 Ti, Real-ESRGAN ncnn-vulkan v0.2.5.0), December 2026.

## What was tried

A 2560 × 1440 Red Dead Redemption 2 screenshot (PNG, from Game Bar) was shrunk to
1280 × 720, upscaled back with each installed model, and compared with the original.

| Method | Time for one 720p image | SSIM vs the original | How it looks |
|---|---|---|---|
| Lanczos (FFmpeg, the Fast method) | instant | 0.971 | soft, no new detail |
| `realesrgan-x4plus` (4×, then scaled to 1440p) | 9.0 s | 0.954 | sharp grass, bark and leaves; closest to the original by eye |
| `realesrgan-x4plus-anime` (4×) | 4.9 s | 0.948 | flat, cartoon-like |
| `realesr-animevideov3` (2×), the app's video model | 1.4 s | 0.957 | smeared, painted look on grass and trees |

SSIM scores the GAN models lower than Lanczos because they invent plausible texture rather
than reproduce the original pixels. That is the trade-off of this kind of upscaler, and why
SSIM and VMAF are poor judges of it: side by side, `realesrgan-x4plus` looks the most like
the real 1440p screenshot. (Each time includes about 1.1 s of Real-ESRGAN starting up.)

**For images, `realesrgan-x4plus` is the right default.** Its 9 s per image is fine for
pictures, but at around 8 s per frame it is far too slow for video.

**This also says something about the video AI method.** `realesr-animevideov3` is the only
model fast enough for video (about 14 fps at 720p → 4K), but it is trained on animation and
paints over realistic texture. For live-action and realistic games, AI upscaling of video
needs a better model. That is the case for NVIDIA RTX Video Super Resolution (roadmap item 3),
which runs on the Tensor cores and is made for real-world video.

## Formats

| Format | Read | Write | Notes |
|---|---|---|---|
| PNG, JPEG, WebP, BMP, TIFF | FFmpeg | FFmpeg | all in the gyan.dev full build |
| AVIF | FFmpeg (libdav1d) | FFmpeg (`libaom-av1` / `libsvtav1`, or `av1_nvenc` as a still) | smallest files |
| HEIC (phone photos) | not in FFmpeg 9.1 | — | Windows can read it with the HEIF extension (WIC) |
| JPEG XR (`.jxr`, Game Bar HDR screenshots) | **no**: FFmpeg reports "Invalid data" | — | see below |

Real-ESRGAN itself reads and writes PNG, JPEG and WebP, and works on 8-bit RGB(A). Transparent
PNGs keep their alpha channel (it is upscaled separately).

### HDR screenshots (`.jxr`)

Game Bar saves every HDR screenshot twice: a `.jxr` with the HDR picture and a `.png` that is
already tone-mapped to SDR. Both pairs in `Videos\Captures` are like that. So the simple,
complete answer is to upscale the `.png`. Reading `.jxr` directly would need Windows' own
image decoder (WIC, which has a JPEG XR codec) or a separate tool such as DirectXTex's
`texconv` or `hdrfix`. And since Real-ESRGAN works on 8-bit pictures, the result could not
stay HDR anyway. Not worth doing until there's an HDR-capable upscaler.

## Other models worth knowing about

Real-ESRGAN ncnn-vulkan loads any model in NCNN form (`.param` + `.bin` in its `models`
folder, chosen with `-n`). The Upscayl project keeps it alive as `upscayl-ncnn` and publishes
community models, among them **4x-UltraSharp**, which is popular for game screenshots and
photos and is available as NCNN (fp16 and fp32). Supporting extra models would be a config
setting (`realesrgan_model` already exists) plus a list in the window. They'd need the same
side-by-side check as above before being offered.

## How it would fit the app

- **Queue items become "video or image".** `Media::probe` already reads images (ffprobe sees a
  one-frame stream). Add `Media::is_image()` (one frame, image codec or image container), and
  have `Offer::new` offer image choices for it:
  - **Size**: the same standard sizes, plus 2× and 4× (images aren't tied to video sizes).
  - **Method**: Fast (Lanczos) or AI (`realesrgan-x4plus` by default; 4× then Lanczos to size).
  - **Format**: same as the source, PNG, JPEG (quality 92) or AVIF; WebP if asked.
- **The job** is two commands, not a pipeline: Real-ESRGAN on the file (or FFmpeg's Lanczos for
  Fast), then FFmpeg to the final size and format, keeping EXIF orientation and the colour
  profile. Write to `….partial.png` and rename, like videos.
- **The preview** is the job itself: run it, and show the result in the before/after viewer.
- **Folders of images** go through the queue one by one; Real-ESRGAN also takes a whole folder
  in one run, which saves its 1.1 s start-up per image. That's worth it for big batches.
- **Estimates**: about 1.1 s + 8 s per 720p image at 4× with `x4plus`, scaling with the pixel
  count; size from the format's typical bytes per pixel.

**Effort.** About a day: `is_image` and the image offer in `options.rs` (with tests like the
video ones), a short `job::image`, extension lists and labels in the window. No new
dependencies, nothing that needs `unsafe`.

## Recommendation

1. Build image support as above, with `realesrgan-x4plus` as the AI model, PNG/JPEG/AVIF
   output, and `.jxr` left to its `.png` twin.
2. For video, the AI method's real limit is the model, not the speed: research and try RTX
   Video Super Resolution (roadmap item 3) next.

## Sources

- Upscayl custom models: <https://github.com/upscayl/custom-models>, and the Upscayl guide
  on loading NCNN models: <https://github.com/upscayl/upscayl/wiki/Guide>
- 4x-UltraSharp in NCNN form: <https://huggingface.co/Kim2091/UltraSharp/tree/main/NCNN>
- Windows' JPEG XR codec (WIC): <https://learn.microsoft.com/en-ie/Windows/Win32/wic/jpeg-xr-codec>
- `texconv` (reads `.jxr` through WIC): <https://github.com/microsoft/DirectXTex/wiki/texconv>
- `hdrfix` (`.jxr` to SDR JPEG): <https://github.com/brion/hdrfix>
