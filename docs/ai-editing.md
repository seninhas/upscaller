# Research: AI editing of pictures by text prompt

**Short answer: it works on this PC today, with nothing to download.** ComfyUI (installed
through Comfy Desktop) already has Qwen-Image-2.1, an open-weight model that edits a picture
from an instruction such as "make the sky stormy" or "remove the tent". Run headless on the
RTX 5070 Ti, an edit took **5–9 s** at about 1 megapixel in the fast setting, and 39 s in the
full-quality one. The result is about 1 MP, so it chains naturally into the app's upscaler.
Roadmap item 13; measured in December 2026.

## What is on this PC

The plan assumed the Qwen-Image weights were in the Hugging Face cache. They aren't: the
cache holds only tokenizers and configs (5 and 16 MB). The real files are in Comfy Desktop's
shared models folder (`%LOCALAPPDATA%\Comfy-Desktop\ComfyUI-Shared\models`):

| File | Size | What it is |
|---|---|---|
| `diffusion_models/qwen_image_2.1_int8_convrot` | 7.3 GB | Qwen-Image-2.1, the 7B editing and generation model, in int8 |
| `text_encoders/qwen3vl_8b_int8_convrot` | 9.4 GB | Qwen3-VL-8B, its text and image encoder |
| `text_encoders/qwen3.5_9b_qwen_image_2.1_pe_i2i` | 9.5 GB | the official prompt rewriter for edits |
| `vae/qwen_image_2.1_vae_bf16` | 0.7 GB | its VAE |
| `text_encoders/qwen3vl_4b_fp8_scaled` | 5.2 GB | a 4B vision-language encoder used by other models |
| `diffusion_models/Krea2-Turbo-int8` + an identity-edit LoRA | 14 + 1.8 GB | Krea 2, a text-to-image model; editing only through a community LoRA |

ComfyUI is v0.38 with PyTorch 2.12 (CUDA 13), in its own `.venv`.

About "the Qwen 4B": the 4B Qwen models on this PC can't change pixels. `Qwen3-4B` and
`Qwen3.5-4B` are text models (configs only in the cache), and `qwen3vl_4b` is an encoder that
other image models read prompts with. Qwen-Image-2.1 needs the 8B encoder. The model that
plays the role of "a Qwen model that commands the edit" is the official 9B prompt rewriter,
which is already here. Ollama has an abliterated Qwen3 **8B** (not 4B), usable as a general
helper.

## The model: Qwen-Image-2.1

- **What**: released 20 September 2026 by Alibaba's Qwen team. A 7B single-stream diffusion
  transformer (32 layers) with Qwen3-VL-8B as the encoder, so the encoder sees the picture as
  well as the instruction. One checkpoint generates and edits. Native 2K output, up to 10
  reference pictures, and RGBA output.
- **Steps**: 40 at CFG 4 by default. A Turbo version (October 2026) does 8 steps at CFG 1.
  The int8 file here also gave a good edit at 8 steps and CFG 1 (below).
- **Licence**: the Qwen Research License, for research and evaluation, with a separate
  licence needed for commercial use. Earlier Qwen-Image releases were Apache 2.0. That is fine
  for using it on your own pictures. It also means the app must not ship the weights: it uses
  the copy the user has, as it does with FFmpeg.
- **Filters**: none are described in the model card, the official pipeline or ComfyUI's
  nodes. Krea 2, by contrast, has a licence that obliges deployers to filter content, another
  reason not to build on it.

## Measured

ComfyUI's own Python ran headless on 127.0.0.1, reading the shared models folder and writing
to a scratch folder. The workflow was built from ComfyUI's nodes: `UNETLoader`, `CLIPLoader`
(type `qwen_image`), `VAELoader`, `LoadImage`, `TextEncodeQwenImage21` (prompt plus the picture
as `images.image_1`, at a chosen resolution), `KSampler` (euler, simple), `VAEDecode`,
`SaveImage`. The picture was the Creative Commons harbour photo (1600 × 900) used elsewhere.

| Edit | Settings | Output | Time |
|---|---|---|---|
| "Make the sky dark and stormy…" | 40 steps, CFG 4, first run | 1376 × 768 | 49 s (38 s sampling at 1.05 step/s, the rest loading) |
| same | 8 steps, CFG 1 | 1376 × 768 | 5.1 s |
| "Remove the white tent with the yellow sign…" | 8 steps, CFG 1 | 1376 × 768 | 9.0 s |
| stormy sky | 8 steps, CFG 1, reference at 1536 | 2048 × 1152 | 24 s |

Graphics memory peaked at about 11 GB of 16. Both edits did what was asked and left the rest
alone: the stormy sky darkened the scene consistently, and the removed tent was filled with
matching chairs and ground. 40 steps gave a little more contrast than 8.

## The prompt rewriter

`qwen3.5_9b_qwen_image_2.1_pe_i2i` runs through ComfyUI's `TextGenerate` node. It gets the picture,
the request and the official instructions (`assets/rewriter/edit.txt`), thinks, and answers with one
paragraph. Compared on three generated pictures, with Fast edits at about 1 MP:

| Request | With the rewriter |
|---|---|
| a poster for a film called Red Winter | much better: a readable title and layout, three seeds of three. Without it, the letters were nonsense |
| only one boat | much better: one boat left, three of three. Without it, all of them stayed. The boat was redrawn, though |
| change the front boat to yellow | better, three of three: the worn paint and the light stayed |
| bigger waves | no clear difference over four seeds |
| summer, a hat, watercolour, a city street at night, night, fog, remove the boat | about the same |
| more dramatic | tamer: it held on to too much |

Writing took 13 to 53 s, the edit itself 7.5 s. It invents details for an open request: the city street
got a café sign and a fire hydrant, the poster a director's name. So the app has it as a button whose
text the user reads and can change, and not as a step of every edit. The content rules are checked
before it runs and again on what it wrote.

One trap in comparing: an edit that uses the seed its picture was made with is ruined, whatever the
request says. The app avoids that; a script has to as well.

## How to run it from the app

The app's rule is that heavy tools live outside it and are found beside it (FFmpeg, yt-dlp,
TensorRT-RTX). Three ways fit:

1. **ComfyUI's HTTP API (recommended first).** The app starts the user's ComfyUI headless on
   a free localhost port, with input and output in its scratch folder, posts a workflow
   (`POST /prompt`), follows progress over its WebSocket, and reads the picture back. It works
   today with the files above. It is also how a newer model gets used later: change the
   workflow, not the app. Costs: a Python install of several GB that the app doesn't control,
   a server start before the first edit (not timed here), and a JSON workflow tied to ComfyUI's node names.
2. **stable-diffusion.cpp.** One exe, MIT licence, CUDA and Vulkan, GGUF files, a CLI
   (`sd-cli -r picture.png -p "…"`) and a server with HTTP APIs. It edits with Qwen-Image-Edit
   (2509/2511) and FLUX.1 Kontext, and has generated with Qwen-Image-2.1 since day 0, but 2.1
   isn't in its list of editing models yet. This is the closest match to the app's shape, and
   the way to go once it edits with 2.1, or if ComfyUI isn't installed (with Qwen-Image-Edit-2511
   in GGUF, which would be a download).
3. **A diffusers sidecar** (`QwenImage21Pipeline`): a small Python script. It brings the same
   Python weight as ComfyUI, without a ready install, so it's the least attractive.

## How it fits the app

> Editing has since moved to its own app: [cubiculum.md](cubiculum.md). It adds painting where an
> edit may change things, more pictures to take from, and rules for adult content.

Built as described below (`src/edit.rs`, the "Edit with AI" card, `upscaler edit`). What the
build added or changed from the plan:

- **Starting ComfyUI**: `.venv\Scripts\python.exe -s main.py` from the install, on a port the
  app picks by binding `127.0.0.1:0`, with `--extra-model-paths-config` pointing at the models
  folder and its input, output, user and temp folders in `upscaler-comfy-<pid>` in the scratch
  folder (removed when it stops). `PYTHONUTF8=1` is needed: without it a custom node's emoji
  stops the server on Windows. It counts as started when `/system_stats` answers.
- **The first edit takes 21–24 s** (start, then load the model); later ones 5–9 s, since the
  server is kept between edits. Closing the window stops it and frees the graphics memory.
- **Progress** is read from the step bar ComfyUI prints (`3/8 [`), split on `\r` as well as
  `\n`. The time left is estimated from the steps done.
- **Alpha**: Qwen-Image saves RGBA, and on an opaque JPEG the alpha came out 243–255, not 255.
  For pictures without transparency the app saves the edit as RGB; ones with transparency keep
  the model's alpha.
- **Settings**: `comfyui` and `comfyui_models` in `upscaler.toml`; empty means Comfy Desktop's
  install (`installations.json`) and shared models folder (`settings.json`).
- **LoRAs**: a `LoraLoaderModelOnly` node between the model and the sampler, from ComfyUI's
  `loras` folder (added to the model paths it is given). The app checks each LoRA by its
  `.safetensors` header: a layer fits when the model has a `<layer>.weight` of the shape
  `lora_B` × `lora_A` give. Qwen-Image-2.1 fuses the MLP's `gate_layer` and `proj` into one
  `gate_up` at load, and LoRAs trained on the diffusers layout address the halves; ComfyUI
  splits them, so the check counts each half against half of `gate_up`. On this PC five
  LoRAs fit fully and one (for another model) fits none and is refused. ComfyUI's own
  `lora key not loaded` lines are counted during an edit and shown as a warning.
  Measured with a fully fitting LoRA on the int8 model: strength 1 changed the result
  (PSNR 27.8 dB against no LoRA, same seed), strength 0 gave the same picture as no LoRA.
- **No HTTP crate**: the client is about 40 lines over `TcpStream`, since it only ever talks to
  `127.0.0.1`.

The plan, as written before the build:

- **"Edit…" on a picture** opens a prompt box (and later a brush for a mask). The edit runs on
  a named thread reporting through `Msg`, with progress from ComfyUI's step count, and Cancel
  (`POST /interrupt`).
- **The result** goes through the before/after viewer, is saved as `name (edited).png` (the
  original is never touched), and can be upscaled next: an edit comes out at about 1 MP, so
  "Edit, then Upscale 4×" is the natural pair.
- **Settings**: Fast (8 steps, CFG 1, about 5–9 s) or Best (40 steps, CFG 4, about 40 s).
  Size: about 1 MP by default, up to 2K.
- **Finding it**: a `comfyui_dir` setting in `upscaler.toml`, defaulting to Comfy Desktop's
  install and shared models folder. `upscaler check` reports whether the Qwen-Image-2.1 files
  are there.
- **Pure parts to test**: building the workflow JSON from the choices, reading progress
  messages, the output name. The ComfyUI run itself is an ignored test, like the GPU ones.
- **Prompt rewriter**: a button, not a default. (Done; see [above](#the-prompt-rewriter).)
- **Content**: no filter added by the app at first; Cubiculum's rules are in
  [cubiculum.md](cubiculum.md#adult-content). The app won't have features aimed at sexual edits of real, identifiable people or anything
  involving minors.

## Recommendation

1. Build "Edit…" on ComfyUI's HTTP API with Qwen-Image-2.1, Fast by default, since it works
   with what is installed. Keep the workflow in one function so the runtime can change.
   (Done.)
2. Watch stable-diffusion.cpp: when it edits with Qwen-Image-2.1, try it as a one-exe runtime.
3. Measure the prompt rewriter and a mask brush before adding either. (Both done, and LoRAs.)

## Sources

- Qwen-Image-2.1: <https://github.com/QwenLM/Qwen-Image-2.1>
- ComfyUI's announcement: <https://blog.comfy.org/p/qwen-image-21-in-comfyui-open-weight>
- ComfyUI Wiki on Qwen-Image-2.1: <https://comfyui-wiki.com/en/models/qwen-image/qwen-image-2.1>
- Licence coverage: <https://aiweekly.co/alerts/alibaba-ships-qwen-image-21-7b-dit-with-native-2048x2048-and-rgba-drops-apache>,
  <https://www.eesel.ai/blog/qwen-image-2-1>
- stable-diffusion.cpp: <https://github.com/leejet/stable-diffusion.cpp>, its Qwen Image Edit
  guide <https://github.com/leejet/stable-diffusion.cpp/blob/master/docs/models/qwen_image_edit.md>
  and server <https://github.com/leejet/stable-diffusion.cpp/blob/master/examples/server/README.md>
- Krea 2 licence: <https://venturebeat.com/ai/enterprise-grade-ai-image-generation-in-2-seconds-is-here-krea-2-raw-and-turbo-available-as-open-weights-under-custom-license>
