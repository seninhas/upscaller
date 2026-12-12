# AI spike: ONNX Runtime in Rust, frames over pipes

December 2026. This tests the main recommendation of the Gemini research review: replace the
Real-ESRGAN-on-PNGs pipeline with ONNX Runtime (the `ort` crate) running a better model, with
frames passed between FFmpeg processes as raw bytes.

## Setup

- **Test:** the 15 s, 60 fps 720p clip from the README (903 frames) upscaled to 4K. Today's AI
  method takes **74 s** for it (about 12 fps end to end).
- **Pipeline:**
  1. `ffmpeg` decodes the video to rgb24 on a pipe.
  2. A Rust program runs each frame through ONNX Runtime.
  3. A second `ffmpeg` reads the frames as yuv444p from a pipe, converts them to P010 with
     `scale_cuda`, and encodes with `av1_nvenc` (High settings).

  A reader thread and a writer thread keep four frames in flight each way. No files are
  written between the steps.
- **The ONNX graph does all per-pixel work on the GPU:** uint8 → float, the model (4×), a
  resize to exactly 3840 × 2160, clamping, BT.709 RGB → YUV (a 1 × 1 convolution), and the
  cast back to uint8.
- **Runtime:**
  - `ort` 2.0.0-rc.15 with ONNX Runtime 1.31, pyke's prebuilt Windows binaries (with DirectML).
  - NVIDIA's TensorRT-RTX plugin, taken from the PyPI package
    `onnxruntime-ep-nv-tensorrt-rtx-cu13` 0.5.1. It bundles `tensorrt_rtx_1_8.dll` (207 MB) and
    its own `cudart64_13.dll`, so there's no CUDA install and no NVIDIA developer login. It is
    loaded with `Environment::register_ep_library`.
  - No `unsafe` in the spike's code.
- **Models (fp16):**
  - `realesr-general-x4v3`: Real-ESRGAN's official general model, BSD-3. Converted from the
    official `.pth` with a restricted unpickler.
  - `4xNomosUni_span_multijpg`: SPAN, by Phhofm, CC BY 4.0. Its released ONNX file is used.

## Speed

| Runtime | Model | 15 s clip | fps end to end | Model time per frame |
|---|---|---|---|---|
| Today: Real-ESRGAN ncnn on PNGs | `realesr-animevideov3` | 74 s | 12 | (limited by PNG I/O) |
| **TensorRT-RTX** | **SPAN 4×** | **22.5 s** | **40** | 24 ms |
| TensorRT-RTX | `realesr-general-x4v3` | 35.2 s | 26 | 38 ms |
| DirectML | SPAN 4× | 44.2 s | 20 | 48 ms |
| DirectML | `realesr-general-x4v3` | 63.8 s | 14 | 70 ms |

- **GPU use and memory:** the GPU was 85–90% busy, against about 60% today. Total memory in
  use, including the desktop, was 4.9–6.5 GB.
- **Start-up:** TensorRT-RTX built its engine in under 2 s, and the first frame took 0.1–0.7 s
  with the cache folder in place.
- **Scratch disk:** none.

## Look

One frame from the Rocket League clip at 4K, compared on the tyres, the grass and the menu text:

- **Lanczos (the Fast method):** keeps the grass texture but is soft and slightly blocky.
- **`realesr-animevideov3` (today's AI):** crisp edges, but the grass becomes a flat smear.
- **`realesr-general-x4v3`:** like today's model on this clip. Clean edges, but it also
  smooths the grass away. It denoises heavily, so it isn't the fix the review expected.
- **SPAN 4× (Nomos):** sharp tread and text, and it **keeps the grass texture**. It's the only
  AI result that looks like the source scene. There's slight overshoot on the edges of the
  red button text.

## Problems found and fixed during the spike

- **TensorRT rejects uint8 tensors inside its graph.** The fix: the input cast to float is the
  first node, so only that cast runs on the CPU.
- **DirectML can't do the cubic resize.** It falls back to the CPU at about 13 s a frame. A
  bilinear resize (with antialiasing) stays on the GPU. That's fine at a 0.75× downscale.

## Conclusions

1. **The approach works.** With TensorRT-RTX and SPAN, AI upscaling of 720p to 4K takes
   **a third of today's time**, with no scratch disk, and looks better. That's about
   1.5 hours per hour of video, against 5 hours today.
2. **SPAN 4× should be the realistic-video model.** `realesr-general-x4v3` is faster than
   today but doesn't fix the smearing. Today's anime model stays for animation.
3. **DirectML is a usable fallback** at about half the speed, for machines where
   TensorRT-RTX can't load.
4. **Distribution cost:** ONNX Runtime with DirectML is about 34 MB to download. TensorRT-RTX
   adds about 105 MB (207 MB unpacked). Both are redistributable under their licences;
   TensorRT-RTX needs NVIDIA's notice file.
5. **Still to measure before building it into the app:**
   - Temporal flicker on a longer clip.
   - More content: live action, film grain, animation.
   - Using ONNX Runtime's I/O binding to drop the extra host copy (the 24 ms per frame includes
     moving 25 MB per frame).
   - A 2× SPAN for sources at 1080p and above.

## Built into the app

SPAN 4x is now the AI method (`src/onnx.rs`, `job::ai_span`). The model builder is
`scripts/build_onnx_models.py`. In the app, 720p60 to 4K runs at 43 fps on TensorRT-RTX,
including the job's chunking and joining. The TensorRT-RTX plugin loads its DLLs from its own
folder, so nothing needs to be on `PATH`.
