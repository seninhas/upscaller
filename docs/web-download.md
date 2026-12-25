# Idea: download a video from the web and upscale it

Status: built (`src/fetch.rs`). December 2026. The plan below is as researched; what the
spike changed is in [What the spike found](#what-the-spike-found).

## In short

Paste a link (YouTube, Vimeo, a news site, …) into the window or give it to `upscaler run`.
The app downloads the best copy the site has with **yt-dlp**, then the video joins the queue
like any dropped file: thumbnail, options, preview, estimate, Start.

yt-dlp does all the site-specific work. The app only runs it, shows its progress, and hands
the finished file to the existing workflow, the same way it runs FFmpeg and Real-ESRGAN.

## Two routes, by link

1. **A direct link to a video file or stream** (ends in `.mp4`, `.mkv`, `.webm`, `.mov`,
   `.m3u8`, …): **FFmpeg** downloads it, copying the streams without re-encoding
   (`ffmpeg -i <url> -map 0 -c copy <file>.mkv`). No extra tool is needed, so this works for
   everyone.
2. **Anything else** (a page on YouTube, Vimeo, a news site): **yt-dlp**, with Deno for
   YouTube. When yt-dlp isn't installed, the window says so, and direct links still work.

## Alternatives considered

| Option | Verdict |
|---|---|
| yt-dlp | Chosen: thousands of sites, fixed within days when a site changes, public domain. |
| FFmpeg alone | Used for direct links only; it can't read site pages. |
| Rust crates (`rusty_ytdl`, `rustube`) | YouTube only, kept up by one or two people, break whenever YouTube changes. |
| youtube-dl | Barely maintained; replaced by yt-dlp. |
| Lux (Go) | Fewer sites, slower fixes. |
| Web services (cobalt and the like) | Every link goes to someone else's server; rate limits; may vanish. |
| A separate downloader app | No integration: the same as dragging a downloaded file in today. |

Any of these needs frequent updates, because sites change on purpose to stop downloaders.
yt-dlp's self-update makes that cheap.

## The downloader: yt-dlp

- **What it is:** the maintained fork of youtube-dl. It supports thousands of sites, is
  released every few weeks, and is public domain (the Unlicense), so the app may run it or
  ship it.
- **Windows:** one standalone `yt-dlp.exe` from
  <https://github.com/yt-dlp/yt-dlp/releases>, so no Python is needed. The newest release
  seen was 2026.08.19.
- **Since November 2025 YouTube needs a JavaScript runtime.** yt-dlp 2025.11.12 and later
  need one to solve YouTube's challenges; without it, some or all formats are missing.
  - **Deno** (2.3 or newer, MIT licence) is the default and the recommendation: one
    `deno.exe`.
  - Node 22+ also works, but only when asked for with `--js-runtimes node`. This PC has Node.
  - The official `yt-dlp.exe` already bundles the scripts that use the runtime (yt-dlp-ejs).
- **It breaks often.** Sites change, and yt-dlp fixes them within days, so an old copy is the
  usual cause of failure. Its own warning appears once a build is over 90 days old.
  `yt-dlp -U` updates the official exe in place.
- **FFmpeg:** it needs FFmpeg to merge the separate video and audio streams that YouTube
  serves. `--ffmpeg-location` points it at the app's own.

## How the app would run it

Two steps, both through `tools::command` (no console window), like FFmpeg today.

1. **Look first:** `yt-dlp -J --no-playlist <url>` prints JSON with the title, length,
   thumbnail, and the formats on offer. The window can show "Big Buck Bunny · 9:56 · best
   copy 1080p60" before anything is downloaded, and refuse early if there's no video.
2. **Download:**

   ```
   yt-dlp --no-playlist --newline --no-colors
          --ffmpeg-location <app's ffmpeg.exe>
          -f "bv*+ba/b" --merge-output-format mkv
          -P <download folder> -o "%(title).150B [%(id)s].%(ext)s"
          --progress-template "download:dl %(progress.downloaded_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s"
          --print after_move:filepath
          <url>
   ```

   - Each progress line is parsed like FFmpeg's `-progress` lines into a `Progress`, so the
     queue shows "Downloading: 41%, 12 MB/s".
   - The last line is the path of the finished file. That file goes to `Media::probe`, and
     from there everything is as it is today.
   - Cancel kills the process. yt-dlp keeps `.part` files and carries on from them when
     asked for the same link again, so resuming comes for free.

The option names are from yt-dlp's documentation as I know it. A short spike should confirm
them against the current release before building.

### Which copy to download

Always the best one the site has: **highest resolution first, then frame rate, then
bitrate.** A site's 1080p is a better start than any upscale of its 720p. yt-dlp's default
order already puts resolution first. Two things for the spike to test:

- YouTube's AV1 and VP9 at the same resolution differ in bitrate. Sorting by bitrate
  (`-S res,fps,br`) may pick the better copy.
- Some videos are already 4K. The app then offers nothing for them ("already as big as the
  largest size"), as for a local 4K file. The look step can say so before downloading.

Web video is heavily compressed, so the **AI method suits it**: SPAN 4x was chosen because
it is trained to clean up compression damage ("multijpg").

## Where it goes in the code

| Part | Change |
|---|---|
| `src/tools.rs` | find `yt-dlp.exe` and `deno.exe` (next to the app, then `PATH`; `ytdlp` and `deno` in `upscaler.toml`) |
| new `src/fetch.rs` | `look(url)` → title, length, best format; `download(url, folder, cancel, report)` → path. The argument builder and the progress-line parser are pure functions with unit tests. |
| `src/config.rs` | `download_dir` (default: the user's Videos folder, `Downloaded` subfolder) |
| GUI `main.rs` | `Status::Downloading(Progress)` before `Analysing`; `Msg::Downloaded(id, Result<PathBuf, String>)`. A queue item starts from a link instead of a path. |
| GUI `views.rs` | an **Add from link** button next to **Add videos**, and Ctrl+V of a link anywhere in the window. A pill in the header ("Downloads ready" / "yt-dlp not found"), plus **Update yt-dlp** when a download fails. |
| `src/main.rs` | `upscaler run <url>` and `upscaler info <url>`: input that starts with `http(s)://` is downloaded first |

Downloads run one at a time on their own thread, so the window never waits. Upscaling of the
previous video can run while the next one downloads, since one uses the network and the
other the graphics card.

Roughly 400 lines with tests. About the size of the preview feature.

## Choices to make

1. **Ship yt-dlp and Deno, or have the user add them?** Today FFmpeg is added by the user
   (README, Setup). Doing the same here is simplest. Shipping them belongs with roadmap item
   6 (downloadable releases), which would then also need yt-dlp's self-update.
2. **Playlists.** Start with single videos (`--no-playlist`). A playlist could later add one
   queue item per video.
3. **Sign-in.** Some videos need an account (age-restricted, members-only; on X, posts marked
   sensitive, which X answers with an empty post for guests). **Done:** "Use my sign-in
   from" (window; `sign_in_browser` in `upscaler.toml` for the command line) passes
   `--cookies-from-browser`, so yt-dlp reads that site's cookies from the browser's profile
   and sends them only to the site. Firefox works best. Edge and Chrome lock their cookies
   while open and encrypt them (app-bound encryption), so yt-dlp can fail to read them; the
   error then says so and suggests Firefox.
4. **Keep or delete the download** after upscaling? Keep it by default (it is the source);
   offer to delete it once the upscale is done.

## Rights

Most sites' terms (YouTube's included) allow viewing in their own player, not downloading,
except where they offer a download button or the uploader allows it. The video's copyright
is also unchanged by upscaling. The app should leave that responsibility with the user, and
say so once, next to the link box: "Only download videos you have the right to: your own,
Creative Commons, or public domain." It should add no tricks for paywalls or DRM. yt-dlp
refuses DRM-protected streams anyway.

## Next step: a spike

About an hour:

1. Get `yt-dlp.exe` and `deno.exe`.
2. Run the look and download commands above on a Creative Commons video on YouTube, and on
   one each from Vimeo and a plain MP4 link.
3. Check the progress lines, the final path line, cancel and resume, and the AV1-vs-VP9 choice.
4. Upscale the results with the AI method.

## What the spike found

Tested with yt-dlp 2026.12.12 and Deno 2.9.9 on Creative Commons videos.

- **YouTube serves its own AI-upscaled copies.** For a 720p original, the "best" formats
  were `399-sr` and `248-sr`, described as "1080p, AI-upscaled". yt-dlp picked them by
  default. The app skips them (`-f "bv*[format_id!$=-sr]+ba/b[format_id!$=-sr]"`), or it
  would be upscaling an upscale.
- **`-S res,fps,br` picks the copy with the most bits** at the top size. For the 720p video
  that was the HLS H.264 stream at 2.6 Mbit/s rather than AV1 at 0.5 Mbit/s. This wasn't
  scored against the master.
- **`yt-dlp.exe` is two processes.** It is a small launcher plus the real program. Killing
  the launcher left the download running, and that download even finished the job. Cancel
  therefore stops the whole process tree (`taskkill /T`).
- **Resuming works.** After a cancel, the next run picked up at fragment 28 of 117.
- **`--print` hides progress unless `--progress` is given.** The progress lines carry the
  exact size, or an estimate for HLS. Video and sound download one after the other.
- **The look step takes about 4 s.** It is folded into the download: a `before_dl` line
  gives the title and size. A video that is already 4K stops there, before downloading.
- **FFmpeg does direct links well.** A plain MP4 and an HLS stream both copied fine. With
  no `-map`, FFmpeg took the 1080p stream of the five quality levels on offer.
- **yt-dlp found Deno beside it on its own.** The app passes the path anyway
  (`--js-runtimes deno:<path>`).

Built as planned, with one change: links start downloading as soon as they are added, more
than one at a time, instead of one at a time.

## Pages with many pictures: gallery-dl

yt-dlp is for videos. For albums and galleries, `src/gallery_page.rs` runs
[gallery-dl](https://codeberg.org/mikf/gallery-dl) 1.32 (GPL-2.0, one `gallery-dl.exe`, added by
the user like yt-dlp). `gallery-dl -j` prints what is on a page without downloading.

- **Who takes a link.** Both programs can say whether they know an address without asking the site:
  `gallery-dl -E`, and yt-dlp's first line of output with its general reader turned off. Only
  what gallery-dl knows and yt-dlp doesn't is offered as a gallery. That takes 1 to 2.5 s, and is
  skipped for sites that only have videos.
- **The pictures are ordinary direct links** after that. What gallery-dl knows about each, its
  name and page, goes after a `#` that stays on the PC. Some sites give a picture only to those who
  come from its page, so FFmpeg sends that page as the referrer.
- **FFmpeg copies pictures as plain data** (`-f data`). Its picture reader got nothing from
  servers that don't say how long the file is: 20 of 23 pictures of one album failed. As data,
  all 23 arrived, and files from four servers were the same as with curl, byte for byte.
