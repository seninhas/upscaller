# Cubiculum

A Windows app for making and editing pictures, animations, and short films by saying what you want.
It runs on the AI models in your own ComfyUI. Nothing leaves the PC, and your own files are never
changed.

It belongs to the **Cubiculum · Officina · Nuntius (`v1.0.0`)** ecosystem alongside
[Officina](../README.md) (formerly *Upscaler*): Cubiculum works at about 1 to 4 megapixels and 480p
to 720p, and Officina makes the results larger. **Upscale** here and **Edit in Cubiculum**
in Officina pass files between them.

## Setup

1. Unpack `cubiculum-…-win64.zip`, into the same folder as Officina (`officina-…-win64.zip`) if you
   have it. The buttons between the two look for the other app there.
2. It needs FFmpeg. If it isn't next to the app or on `PATH`, **Download FFmpeg** gets it, once for
   both apps when they share a folder.
3. Install [ComfyUI](https://www.comfy.org/download) and, from its templates, the models for
   what you want to do. `cubiculum-cli check` shows what was found:

| To | Models |
|---|---|
| create and edit pictures | Qwen-Image-2.1 (its licence allows research and evaluation only, nothing commercial) |
| turn a picture into a clip | Wan 2.2 image to video |
| create clips from text, and edit video | Wan 2.2 Fun VACE |
| have short requests written out (optional) | `qwen3.5_9b_qwen_image_2.1_pe_i2i`, 9.5 GB, from the Qwen Image 2.1 edit template |
| make pictures from text in 4 s instead of 10 (optional) | [`qwen_image_2.1_turbo_int8_convrot`](https://huggingface.co/Comfy-Org/Qwen-Image-2.1/tree/main/diffusion_models), 7.3 GB, in `diffusion_models` (same licence) |
| let a painted place follow the subject of a video (optional) | [`sam3.1_multiplex_fp16`](https://huggingface.co/Comfy-Org/sam3.1/tree/main/checkpoints), 1.7 GB, in `checkpoints` (Meta's SAM License) |

The app finds what Comfy Desktop installed. For another place, set `comfyui` and
`comfyui_models` in `officina.toml` (or legacy `upscaler.toml`) next to the app; Officina uses the
same file.

## What it does

- **Universal Ingest (`Ctrl+V`, Drag-and-Drop, URLs):** Paste screenshots/images from the clipboard, drop `.heic`/`.heif` phone photos, Windows `.jxr` HDR captures, `PQ`/`HLG` HDR videos, or `https://` links directly into the window or CLI. Cubiculum normalizes them into SDR `sRGB`/`BT.709` inside `%LOCALAPPDATA%\Cubiculum\scratch\ingest` (`<= 10 GB` / `48 h` LRU) while marking them `imported = true` for safety provenance.
- **Unified Studio (`STUDIO | FILM ROOM | GALLERY`):** One intent-driven workspace adapts to your Stage target (Empty → `Image | Video | Storyboard`; Image → `Edit Image | Animate` with mask brush, box fill, and 2D Camera Motion presets; Video → `Edit Video | Extend` with SAM 3.1 tracking and `EXTRACT FRAME`), paired with an `@1..@9` Reference Tray (`Swap with Stage`), `Spacebar`/right-click Hold-to-Compare, clickable Lineage breadcrumbs, and a contextual **Models & Updates…** drawer (`Qwen-Image-2.1` Turbo/Base with `QwenImage21Cache` GPU prefix caching, optional `FLUX.2 [klein]` 4B/9B, `Wan 2.2`, optional `LTX-2.3`, and Fast `Qwen3-4B` vs Deep `Qwen3.5-9B` prompt rewriting).
- **Create** a picture or a clip from a description, in five shapes.
- **Edit** a picture: "make the sky stormy", "remove the tent". **Paint** where it may change,
  and everything outside the paint stays as it was, to the pixel. **Fill a box** removes what
  is in it. **More pictures** lets the edit take clothes, an object or a style from up to 9 others.
- **Write it out** turns a few words into a detailed request, for an edit or for a clip. You read it
  and can change it before you start, or undo it. For edits it helps with text in a picture, with
  "only one of these" and with new colours; for clips, with getting everything you asked for to
  happen. It may add things you didn't ask for, such as a shop sign in a street.
- **Animate** a picture, with an end picture if you like.
- **Extend & Storyboard:** Chain Wan 2.2 shots seamlessly while keeping the model warm in VRAM. Click **EXTEND** on any finished clip (or run `cubiculum-cli extend`) to continue smoothly from its final frame, or build multi-shot **STORYBOARD** sequences (`cubiculum-cli storyboard`) with per-shot prompts, durations, and optional end frames joined cleanly with FFmpeg.
- **Film:** plan a film shot by shot, make each shot on its own, and cut them together. See
  [Films](#films).
- **Chained AI Finishing:** Attach optional post-generation finishing directly to any picture, edit, animation, clip, extension, or storyboard: AI upscale (`--finish hd` / `--finish 4k`), 2× RIFE motion smoothing for clips (`--smooth`), and ONNX face restoration (`--faces` or `--faces=0.8`; install the face models with `cubiculum-cli install-face-models`). ComfyUI automatically releases VRAM before Upscaler's ONNX/NVENC finishing pass runs, and the finished result lands straight in the gallery.
- **Edit video**: up to 5 seconds at a time, all of it or a painted place, and put back into
  the whole video if you want. With **follow it**, the painted place goes with the person, animal
  or thing under it. Paint all of it on the first frame of the piece; **TRY IT** shows where the
  place goes before anything is edited. If it loses sight of the subject, it says when, and
  doesn't edit.
- **Takes**: 2 to 4 versions side by side. Keep the ones you like.
- **LoRAs** from ComfyUI's `loras` folder, with the ones made for other models greyed out.

## Films

Under **FILM** you go from left to right: plan, pictures, clips, cut, export.

- **A shot starts in one of three ways:** from a **picture** of its own (a cut), from the **shot
  before** (it goes on where that one ends), or it is **my clip**: a video of yours or a clip from
  the gallery.
- **Pictures first.** Say what each shot shows and make all pictures at once, in seconds each. Take
  another, or **CHANGE IT** under EDIT. Clips, which take a minute or more, are only made from
  pictures you **APPROVE**.
- **Redo one shot.** Every picture and clip is its own job, and earlier takes stay to choose from. If a
  shot no longer starts where the one before ends, or its picture changed, it says **OUT OF DATE**.
  Nothing is made again until you ask.
- **Cut.** Drag shots along the strip to move them, and their edges to trim them. **PLAY** makes a
  small, quick version and opens it in your video player, with pictures in place of missing clips.
- **Colours.** Let the other shots follow the light and colours of one, and add a look or a `.cube`
  file of your own over all of them. The clips themselves aren't changed.
- **Cast & Locations:** Define reusable Character, Location, and Prop sheets (`1..=3` reference stills + wardrobe/lighting notes) in the Film Room. Mentioning `@Name` in a shot or toggling its chip automatically injects those references into `Start::Picture` stills (hitting `QwenImage21Cache` across consecutive shots), marks shots `CHANGED` if a cast ref is updated, and enforces transitive safety rules across cast references.
- **EXPORT** cuts the clips in full quality and puts the film in the gallery, upscaled or smoothed
  if you choose that under FINISH. Clips of yours keep their sound; the others are silent. Next to
  it you choose **MP4**, or **PRORES** or **DNXHR** for an editing program: a much larger `.mov` with
  uncompressed sound, which a video player may not show. Set FRAMES A SECOND to 24, 25 or 30 for
  those, as editing programs don't expect the 16 that most clips have.

**OPEN AS A FILM** on a storyboard turns its shots into a film. Each film is one small file in
`%APPDATA%\Cubiculum\films` that points to works in the gallery, so deleting a film keeps what was
made for it. HDR clips have to be turned into SDR in Upscaler first.

A film is checked as a whole by the rules for [adult content](#adult-content): private shots and
imported clips can't be cut together. The picture model, Qwen-Image-2.1, is for research and
evaluation only, so films made with it are for yourself.

**The queue** does one thing after another, and jobs that use the same model together, since
loading a model takes longer than most jobs. **↑** moves a job forward. What wasn't finished is
still there after a restart, paused.

**From the phone (Nuntius).** The **Nuntius** Android companion app has **CREATE**: generate pictures from text, edit photos
with a **touch mask brush**, **animate** photos, or create **clips from text**, with optional
chained AI finishing (HD/4K upscale, 2× motion smoothing, and ONNX face restoration). Officina's
window or its background daemon (`officina-daemon.exe`) runs the job so Cubiculum can stay closed,
and the result lands in Cubiculum's gallery too. Phones can also browse, favourite, stream, and save
the PC's **Cubiculum Gallery** over Wi-Fi; works in the `Private` vault stay omitted and blocked
(HTTP 403) unless the PC's Adult setting is on **and** the phone unlocks them behind device lock.
ComfyUI closes when nothing has used it for 10 minutes.

**The gallery** has everything made here, with its description, settings, seed and what it was
made from. Do it again, go on from any version, compare two, or search. The files are ordinary
files in `Pictures\Cubiculum`. **Delete** uses the Recycle Bin.

Only one program uses the graphics card at a time. When Officina is working, Cubiculum shows
"Waiting for the other job", and the other way round.

When programs outside these two have filled the card's memory, a line above the start button
says so. On a 16 GB card, an edit took as long as ever with 8 GB free, a quarter longer with
4.4 GB and twice as long with 1.1 GB; a clip took twice as long with 2.4 GB. The line appears
below 5 GB.

## Measured

On an RTX 5070 Ti with 16 GB:

| | Time |
|---|---|
| Picture from text, about 1 MP, Fast, starting ComfyUI | about 45 s |
| Each further picture | about 9 s |
| Clip from text, 3 s at 480p, Fast, starting ComfyUI | 83 s |
| Clip from text, 2 s at 480p, Best | about 4 minutes |
| Edit with 1, 4 or 9 more pictures, starting ComfyUI | 27 s, 62 s, 135 s |

Fast takes 25 steps for a picture from text (8 with the Turbo model) and 8 for an edit. With 8, a picture from text showed a
fine grid; edits didn't, and more steps didn't change them.

**Turbo**, compared on 8 pictures from text with the same seed: 3.7 s each, against 9.7 s for Fast
without it and 27 s for Best. Lettering came out clean where Fast smeared a title, and a doubled
raincoat and a blurred knitting pattern were gone. An old town from the air was a little softer. So
Fast uses it when it is there. With a LoRA, Fast stays with the usual model, which LoRAs are made
for. The same as a small LoRA file (0.9 GB) was no good: a fine mesh showed in dark places, and the
roofs of the town came out doubled. For edits it changed neither the pictures nor the time.

**Write it out** took 13 to 53 s for 12 everyday requests, on top of the edit. With it, a film poster
had a readable title and "only one boat" left one boat; without it, neither worked with any of
three seeds. A boat painted yellow kept its worn paint. Eight of the others came out about as good
without it, and "more dramatic" came out tamer. The details are in
[ai-editing.md](ai-editing.md#the-prompt-rewriter).

For clips it was compared on 12 short requests, 7 from text and 5 from a picture, 3 s each with the
same seed. Five came out clearly better: a balloon that takes off instead of hanging in the air, snow
that falls, steam with a slow zoom, a cat that jumps down, a candle that somebody blows out. Six were
about as good without it. In one the camera panned as asked, but the tram hardly drove. Writing took
15 to 90 s. **Best** didn't help with this: at 5 to 6 minutes a clip instead of about 45 s, it left
out the same take-off, snow, steam and zoom as Fast. So if a clip leaves something out, write the
request out before trying Best.

**Follow it** was tried on three clips of 3 s: a ball crossing a busy background, a tram coming
closer until it fills the picture, and a cat that turns, jumps down and walks off, the last two
from a rough box instead of careful painting. It stayed on all three to the end. Outside the place,
the video put back together differs from the original no more than any saved again. Following adds
about 8 s to the edit of a 3 s clip. What the edit makes there is up to the video model: the cat became a
tabby as asked, but "a dark blue tram" became a truck.

The noise an edit starts from depends on the file as well as the seed. Editing a picture with the
seed it was made with otherwise ruins it: the result is harsh and ignores the request.

A painted edit works on the part of the picture around the paint, so a small place gets the
model's full detail. The model starts from the picture itself and is only allowed to change what
is under the paint; then that part is laid over the original with a soft edge of a few pixels.

A painted place in a video works the same way: the rest of the clip stays as it was, and only the
place itself is put back at the video's full size. Without **follow it**, the place stays where it
is on the picture. If the model leaves out what you asked for, paint a larger place or lower the strength.

## Adult content

Off when you install it: requests for it are refused. You can turn it on in **Settings** after
confirming that you are 18 or older. Even then:

- It is only for made-up adults: things created from text in Cubiculum, and edits and clips
  made from those.
- **Never with an imported photo or video**, as the source, as a reference or some steps back.
  The app can't tell whether the person in it agreed.
- **Never for requests from the phone**, whatever the setting here.
- **Never anything sexual involving minors.**

What is made this way goes in a `Private` folder and a private part of the gallery, blurred
until you click, and its name and picture stay out of notifications.

The app decides by the words of the request, the LoRA's name and its training tags. A list of
words can be worded around, works best in English, and sometimes refuses something harmless; the
message then says so. The rules are in `src/studio/content.rs`, checked in the one place where
every job starts.

## Command line

```
cubiculum-cli check                                      # which models were found
cubiculum-cli models list                                # contextual slots, RAM gating and status
cubiculum-cli models scan                                # scan local checkpoints and LoRA fit
cubiculum-cli models pull flux2-klein-4b --keep-backup   # resumable SHA-256 verified model download
cubiculum-cli install-face-models                        # download and verify ONNX face restoration models
cubiculum-cli create "a lighthouse at dusk" --shape wide --takes 3 --finish 4k --faces --model qwen-2.1-turbo
cubiculum-cli create-clip "waves on a rocky beach" --duration 3 --write-out --rewrite-fast --finish hd --smooth
cubiculum-cli edit https://example.com/photo.heic "make the sky stormy"
cubiculum-cli edit photo.jxr "a red hot air balloon" --mask mask.png    # only where the mask is white
cubiculum-cli edit photo.jpg "" --area 812,632,276,86                   # fill in a place
cubiculum-cli edit photo.jpg "wearing the coat from picture 2" --ref coat.jpg
cubiculum-cli create "the lamp from picture 1 on a ship's table" --ref lamp.png --shape wide
cubiculum-cli edit photo.jpg "only one boat" --write-out                # first in detail, by the rewriter
cubiculum-cli animate photo.jpg "the clouds drift by"
cubiculum-cli extend clip.mp4 "the camera pulls back over the harbour" --duration 3
cubiculum-cli storyboard "sunrise over misty hills" "a train crosses a stone bridge" --finish hd --smooth
cubiculum-cli film list                                  # your films, and how far each shot is
cubiculum-cli film make "The lighthouse"                 # missing pictures, then clips of approved ones
cubiculum-cli film make "The lighthouse" --shot 3        # another take of one clip
cubiculum-cli film export "The lighthouse" --finish hd --faces -o lighthouse.mp4
cubiculum-cli film export "The lighthouse" --format prores -o lighthouse.mov   # for an editing program
cubiculum-cli edit-video clip.mp4 "make it snow" --start 0:03 --splice
cubiculum-cli edit-video clip.mp4 "a red coat" --mask first-frame.png --follow
cubiculum-cli loras                                      # the LoRAs, and which fit
```

Results are in the gallery like the window's; `-o` also copies them somewhere.

## How it is organised

| File | Role |
|---|---|
| `src/bin/cubiculum/` | the window: `panels.rs` (prompt deck & controls), `canvas.rs` (stage, `@1..@9` ref tray & hold-to-compare), `models_drawer.rs` (contextual model drawer), `works.rs` (strip and gallery), `film.rs` (Film Room & Cast sheets) |
| `src/bin/cubiculum-cli.rs` | the command line |
| `src/ingest.rs` | universal ingest (`Ctrl+V` clipboard, `.heic`, `.jxr`, HDR video tone-mapping, web URLs, LRU scratch cache) |
| `src/models.rs` | contextual model registry, `>= 18 GB` RAM gating, resumable verified downloader, and local scanner |
| `src/studio/mod.rs` | what a job is, and the one place where jobs run |
| `src/studio/finish.rs` | chained post-generation AI finishing (upscale, 2× motion smoothing, face restoration) |
| `src/studio/storyboard.rs` | seamless clip extension and multi-shot Wan 2.2 storyboards |
| `src/studio/film.rs`, `cut.rs` | a film and what still fits in it, and cutting its shots together |
| `src/look.rs` | matching the colours of shots, looks and `.cube` files |
| `src/studio/content.rs` | the rules for adult content |
| `src/studio/queue.rs`, `gallery.rs`, `store.rs` | the queue, the gallery, and saving both safely |
| `src/studio/brush.rs` | painting masks, with undo |
| `src/create.rs` | pictures and clips from text |
| `src/edit.rs` | editing pictures |
| `src/animate.rs`, `src/video_edit.rs` | clips from pictures, and editing video |
| `src/track.rs` | a painted place that follows the subject of a video |
| `src/rewrite.rs` | writing out short requests |
| `src/make.rs` | pictures asked for from the phone |
| `src/comfy.rs` | finding, starting and talking to ComfyUI (also used by Upscaler) |
| `src/handover.rs` | one window per app, and passing files between them |

How the picture model was chosen is in [ai-editing.md](ai-editing.md).

Cubiculum is under the [MIT licence](../LICENSE), like Officina. The models have their own.
