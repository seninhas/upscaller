# Upscaling pictures

**Status: built** (roadmap item 12). Pictures go through the same queue, preview, estimates,
web links and command line as videos. This page records how it works and what was measured
on this PC (RTX 5070 Ti 16 GB, FFmpeg 9.1, ONNX Runtime with TensorRT-RTX or DirectML) in
December 2026. An earlier version of this page researched the idea with Real-ESRGAN's own
program. The AI now runs in ONNX Runtime, like the video AI.

## What the app offers for a picture

`src/picture.rs` decides it, in pure functions with tests, as `src/options.rs` does for video.

- **Size**: 2×, 3× and 4×, plus 4K and 8K on the long side. Duplicates are dropped (for a
  720 × 1280 picture, 3× is already 4K), and so are sizes over 16384 pixels a side. The
  recommendation is 4× up to about 1 megapixel and 2× above, kept within 8192 pixels.
- **Method**: Fast (Lanczos in FFmpeg) or AI. AI is not offered for HDR or more than 8 bits,
  nor when the long side is over 4096 pixels, where the 4× picture in between would be
  larger than 16384.
- **AI style**: Natural (SPAN) or Sharp (Real-ESRGAN x4plus), as for video. Sharp is
  recommended: a picture takes seconds either way. Its **strength** goes from 0 to 100.
- **Format**: PNG, JPEG, WebP or AVIF, the original's by default (BMP, TIFF and GIF come out
  as PNG). JPEG and AVIF are greyed out for pictures with transparency, WebP above 16383
  pixels.
- **Output name**: `name (upscaled 3200x1800).jpg`, next to the original.

## How a picture is upscaled

1. FFmpeg decodes it to 8-bit RGB, turned upright from its EXIF orientation.
2. The AI runs on it in tiles (below), or nothing runs for Fast.
3. FFmpeg scales the result to the chosen size with Lanczos and writes it. Transparency is
   scaled separately with Lanczos and put back exactly.
4. The file is written as `….partial` and renamed when complete.

For Sharp with `ai_engine = "realesrgan"` in `upscaler.toml`, Real-ESRGAN's own program runs
on a PNG in a scratch folder instead (it tiles by itself).

### The strength of Sharp

SPAN and x4plus are too different to mix inside, so between 0 and 100 both run and their results
are mixed pixel by pixel. 0 is exactly Natural and 100 exactly Sharp (the same checksum), and at
those only one of them runs. On a 640 × 640 photo to 4×, 50 lies halfway (35.9 dB from Sharp, where
Natural is at 29.7), without double edges. Times, on DirectML and with the start of the program:

| Picture | Sharp | Strength 50 |
|---|---|---|
| 640 × 640 to 4× | 3.6 s | 3.6 s |
| 2400 × 1600 to 2× | 6.5 s | 7.2 s |

For pictures up to about 4 megapixels the preview keeps both results in memory. The first look
took 2 s, and each change of the strength after that under 0.4 s, with the file written for Start.

For video there is no such slider. It would cost little time, as Natural takes a small part of
what Sharp does, but both models would have to be in graphics memory at once: at 720p, Sharp alone
takes about 14 GB on DirectML.

### Why the AI gives RGB for pictures

The video models return BT.709 limited-range YUV, which the encoder wants. For a picture that
round trip costs precision: in a test, greys kept 220 of 256 levels and a blue ramp 158 of 256,
with errors of up to 2 levels. So the models also have an `rgb24` output:

- `realesrgan-x4plus.onnx` has both outputs. Asking for one with
  `OutputSelector` costs the video path nothing measurable (50.5 s vs 50.9 s on the test clip).
- SPAN got a separate `span4x-rgb.onnx` (no resize inside, RGB out). Adding the RGB output to
  the video SPAN models made video about 15% slower (5.1 s to 5.9 s), even unused.

The RGB branch rounds and clips to 0–255 before turning to bytes. Without that, TensorRT
wrapped values just above 255 to 0, and white turned black.

### Tiles

The models run on tiles that overlap by 32 pixels (`src/image.rs`): 768 × 768 for Natural and
256 × 256 for Sharp. Sharp's were 768 too, but took 8.7 GB of graphics memory on DirectML and
3.3 GB on TensorRT-RTX, against 1 GB now. With 12 GB of a 16 GB card taken by another program, a
1 MP picture took 47 s; now it takes 5 s, as on a free card. The results differ by 53 dB, which
can't be seen. Tiles are
spread evenly over each side; past the edges the picture is mirrored. Where tiles overlap,
they are blended with a linear ramp (in corners, the product of both ramps). A test that runs a
stand-in model whole and tiled gets identical pictures, and the GPU test checks for seams.

A fixed tile shape matters. TensorRT builds one engine for it and caches it, and DirectML runs
much faster on a fixed shape. Sharp on DirectML at 768 took 18 s per megapixel with a dynamic
shape and 1.24 s with a fixed one. The model stays loaded across a run of pictures.

| Per source megapixel | Tile | Natural | Sharp |
|---|---|---|---|
| TensorRT-RTX | 768 | **0.09 s** | 0.77 s |
| TensorRT-RTX | 512 | 0.16 s | 1.13 s |
| TensorRT-RTX | 256 | | **0.57 s** |
| DirectML | 768 | **0.12 s** | 1.10 s |
| DirectML | 512 | 0.19 s | 1.55 s |
| DirectML | 256 | | **0.85 s** |

These are for a 1000 × 700 picture, where 512 fits badly; the tiles in use are in bold.

Real-ESRGAN's own program (ncnn): 4.5 s for 0.9 MP and 5.3 s for 1.4 MP, start-up included.

## Measured end to end

| Picture | Settings | Time | Result |
|---|---|---|---|
| 720 × 1280 PNG with transparency and a colour profile | Sharp 4× → PNG | 6.9 s (first run, engine built) | 2880 × 5120, transparency identical to a Lanczos scale of the original, profile kept |
| 360 × 640 JPEG, EXIF rotated, Display P3 profile | 2× → AVIF | 5.2 s (engine built) | upright |
| 1600 × 900 JPEG | Natural 2× | 1.8 s | 3200 × 1800 |
| 1600 × 900 JPEG | Fast 3× → WebP | 0.6 s | |
| 4000 × 3000 JPEG | Natural 2× → 8000 × 6000 | 3.4 s (3.3 s estimated) | |
| 4000 × 3000 JPEG | Sharp 2× | 14.6 s (14.3 s estimated) | |

Writing a 4K picture: JPEG 0.2 s, WebP 0.48 s, AVIF 0.88 s (libaom, `-cpu-used 6`, 2 × 2
tiles; 133 KB).

## What FFmpeg 9.1 does with pictures

- **Orientation**: decoding applies the EXIF rotation, even to raw output, and the EXIF it
  writes back has no orientation tag. ffprobe shows the rotation only in frame side data, so
  `Media::probe` reads the first frame for it to report the upright size.
- **Colour profiles**: kept in PNG and JPEG output. WebP and AVIF output lose them. AVIF is
  written with sRGB tags (BT.709 primaries, sRGB transfer, full range).
- **Telling pictures from videos**: ffprobe names picture formats `*_pipe` or `image2`. AVIF
  and GIF come through containers, so a single frame with no audio also counts as a picture.
  An animated GIF is a video.
- **Direct links**: `-c copy` with `-f image2` (or `avif`) and `-update 1` copies a picture
  byte for byte. PNG, JPEG, WebP, AVIF and GIF were checked.

## Formats left out

| Format | Why |
|---|---|
| HEIC (phone photos) | FFmpeg 9.1 can't read it; Windows can with its HEIF extension (WIC) |
| JPEG XR (`.jxr`, Game Bar HDR screenshots) | FFmpeg can't read it. Game Bar also saves a tone-mapped `.png`, which can be upscaled |
| 16-bit and HDR | Fast only: the AI works on 8 bits |

## Still open

- Gallery pages (many pictures behind one link) through `gallery-dl`.
- A quick crop preview for very large pictures; today the preview is the whole job.
- More models for pictures, such as 4x-UltraSharp, after a side-by-side check.
- AI editing by text prompt: researched separately (roadmap item 13).
