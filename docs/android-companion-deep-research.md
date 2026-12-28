# Android Companion & LAN Protocol — Technical Architecture & Deep Research Dossier (`v0.9.0`)

> **Purpose of this document:** Self-contained technical specification of the **Upscaler Android Companion App** (`android/`, **`v0.9.0`**, `versionCode = 10`, **`2.88 MB`** R8 release APK) and its **Windows 11 LAN HTTP/1.1 + Server-Sent Events (SSE) Ecosystem Bridge** (`src/server/`, `src/make.rs`, `src/upload.rs`, `src/library.rs`, `src/share.rs`, `src/wake.rs`, `src/queue.rs`, `src/bin/upscaler-daemon.rs`, `src/bin/upscaler-gui/companion.rs`) as of **December 2026**. Designed for ingestion by **Gemini Deep Research** with no access to the local filesystem: all architectural boundaries, Kotlin/Rust schemas, Room v8 SQLite tables and migrations, HTTP/1.1 + SSE wire contracts, touch-canvas algorithms, security threat mitigations, and open `v1.0+` research questions are documented inline.

---

## 1. Executive Summary & Product Role

Within the **Upscaler + Cubiculum** local-first media suite, heavy GPU workloads—`4K` TensorRT-RTX video super-resolution, `Qwen-Image-2.1` image synthesis/editing, `Wan 2.2 14B` video diffusion, `RIFE v4.26` `2×` frame interpolation, and `YuNet + GFPGAN v1.4 / CodeFormer` face restoration—execute exclusively on the user's Windows 11 desktop (`16 GB VRAM` reference target, **100% safe Rust** with `unsafe_code = "forbid"`). Yet day-to-day media discovery, photography, creative ideation, and casual playback happen on the user's smartphone.

Rather than introducing cloud relays, user accounts, or bloated cross-platform webviews, **Upscaler Companion (`com.upscaler.companion`, `v0.9.0`)** is a **`2.88 MB`** native Kotlin + Jetpack Compose app that pairs directly with the Windows workstation over private Wi-Fi LAN (or Tailscale `100.64.0.0/10`) and serves **three simultaneous product roles**:

1. **System-Wide Offline-Resilient Media Ingest Proxy:**
   - Integrates into Android's **Share Sheet** (`ShareActivity`: `ACTION_SEND` / `ACTION_SEND_MULTIPLE` for URLs, images, and videos), **Quick Settings Shade** (`SendTile` + isolated-task `BubbleActivity` for one-swipe clipboard link dispatch without leaving the active app), and **Main Command Deck** (`QuickIngestCommandStrip`).
   - Supports live `yt-dlp` link probing (`INFO`), interactive YouTube/TikTok/Twitch/Vimeo playlist & channel episode selection (`PlaylistDialog`), `gallery-dl` multi-picture page extraction, and automated 6-hour channel subscriptions (`Follow`).
   - Operates as an **offline store-and-forward queue** (`PendingIngestDb` Room v8 + `MediaStager` + `IngestWorker`): links shared on cellular data and `content://` media shared away from home are copied immediately into app-private storage (`filesDir/staged/`) before ephemeral URI grants expire, then automatically flushed via `64 MiB` server-offset resumable chunks (`POST /api/v1/ingest/piece`) upon joining unmetered Wi-Fi.
2. **Zero-Window Remote Cubiculum AI Studio (`CreateScreen` + `MaskBrushDialog.kt`):**
   - Drives the PC's headless ComfyUI + ONNX finishing engine (`src/make.rs` -> `studio::run`) even when `cubiculum.exe` and `upscaler-gui.exe` are closed and only the `0 MB` idle-VRAM tray daemon (`upscaler-daemon.exe`) is running.
   - Supports **`PICTURE`**, **`EDIT`** (with a fullscreen 1-finger Signal Red **touch inpaint mask brush** + 2-finger centroid-anchored pinch/pan zoom), **`ANIMATE`** (`Wan 2.2`, `2 s` / `3 s` / `5 s`), and **`CLIP`** (text-to-video), plus **`@1..@4` multi-reference conditioning**, **`WEB URL` PC-side source ingestion**, **contextual RAM-gated model overrides** (`GET /api/v1/cubiculum/models`), and **chained finishing** (`Raw | 2×/1080p AI | 4K AI`, `Smooth 2× FPS`, `Restore Faces`).
3. **High-Resolution Mobile Media & Dual-Lock Vault Viewer (`LibraryScreen`, `PlayerActivity`, `ZoomablePicture`):**
   - Unifies per-phone isolated upscale outputs (**`SENT BY PHONE`**, `phone-library.toml`) with the PC's full generative gallery (**`CUBICULUM`**, `gallery.json`).
   - Streams videos instantly via **Media3 ExoPlayer** over authenticated HTTP `Range` + `ETag` sockets (with 1-tap `For phone and TV` / `Under 25 MB` / `Under 10 MB` H.264 copies and graceful detection of desktop ProRes 422 HQ / DNxHR HQX `.mov` masters), renders **`16384×16384` (`268 MP`)** photos within a `48 MB` RAM ceiling via mutex-guarded `BitmapRegionDecoder` viewport tiling, saves atomically to Android's `MediaStore` (`SaveWorker` + `GallerySaver`), and enforces a **dual-gated `Private/` Cubiculum Vault** requiring both PC opt-in and Android `KeyguardManager` biometric/PIN unlock.

### Cross-Repository Module Map

| Layer | Repository Files | Core Responsibility |
| :--- | :--- | :--- |
| **App Root & Vault State** | `android/app/src/main/kotlin/com/upscaler/companion/UpscalerApp.kt` | `Application` + Coil `ImageLoaderFactory`; owns singletons, Wi-Fi `NetworkCallback` sync trigger, and ref-counted `Private/` vault auto-lock across Activities. |
| **Wire Client & Security** | `data/{ApiClient,Models,TokenVault,AppPrefs}.kt` | Cancellable `OkHttpClient` REST/SSE client, `64 MiB` `uploadInPieces`, `If-Range` downloader, `LanGuard` private-IP filter, Keystore `AES-256-GCM` `TokenVault`, `org.json` parsers, capability flags. |
| **Discovery, Roaming & Wake** | `data/{Discovery,PcFinder,PcWaker,ReconnectPause}.kt` | Ref-counted `NsdManager` (`_upscaler._tcp.`), HMAC-SHA256 `/verify` DHCP IP healer (`IdentityProof`), UDP `:9` Wake-on-LAN broadcaster, `4 s -> 30 s` SSE backoff. |
| **Offline Queue & Workers** | `data/{PendingIngestDb,Arriving}.kt`, `work/{IngestWorker,FollowWorker,SaveWorker,GallerySaver,CancelReceiver}.kt` | Room v8 SQLite (`pending_ingest`, `sent_item`), `MediaStager`, 3-lane WorkManager sync (`LINKS`, `FILES`, `MAKE`), `dataSync` job tracker, `MediaStore` `IS_PENDING` publisher, disk-full-safe cancellation. |
| **Ingest & Deck UI** | `ui/{MainActivity,QuickIngestStrip,QueueCards,PcTelemetrySheet,ShareActivity,BubbleActivity,SendSheet,PlaylistDialog,PairScreen}.kt`, `bubble/SendTile.kt` | Live SSE Command Deck, Share Sheet & Quick Settings clipboard sheets, playlist/gallery-page picker, channel `Follow` UI, mDNS/manual LAN config sheet, CameraX + ZXing QR scanner. |
| **Studio, Viewer & Diagnostics** | `ui/{CreateScreen,MaskBrushDialog,LibraryScreen,PlayerActivity,ZoomablePicture,CheckScreen,Theme,Components}.kt`, `work/{PhoneCheck,ReportWorker}.kt`, `data/{DiagLog,PhoneReport}.kt` | 4-mode Cubiculum studio, touch `MaskBrushScreen`, dual-tab `LibraryScreen`, `KeyguardManager` vault unlock, `16K` tiled photo viewer, ExoPlayer `Range` player, cable-free self-diagnostics. |
| **Windows LAN Server & Bridge** | `src/server/{mod,routes,auth,qr,startup}.rs`, `vendor/tiny_http/`, `src/{upload,make,library,share,wake,queue}.rs`, `src/bin/upscaler-daemon.rs`, `src/bin/upscaler-gui/{companion,auto}.rs` | Hardened `tiny_http` (`Seats` + `skip_body_drain`), lazy `0..16` worker pool, dedicated SSE threads, constant-time Bearer auth, turn-fenced chunk uploads, headless `Makes`, `0 MB` VRAM tray daemon, GUI bridge. |

---

## 2. Toolchain, Binary Diet & Zero-Bloat Architecture

### 2.1 Build Baseline & Shared Industrial Design System (`android/app/build.gradle.kts`, `ui/Theme.kt`)

- **Toolchain & SDK Span:** AGP `8.7.3`, Kotlin `2.1.0` (`jvmTarget = "17"`), KSP `2.1.0-1.0.29`, Compose BOM `2025.01.00`, **`minSdk = 26` (Android 8.0)** -> **`compileSdk = 35` / `targetSdk = 35` (Android 15)**.
- **Resource & Native Pruning:** `resourceConfigurations += "en"` strips transitive AndroidX/Material3 locale tables; `abiFilters += listOf("arm64-v8a", "armeabi-v7a")` excludes emulator `x86`/`x86_64` `.so` libraries; `material-icons-core` + custom vector drawables avoid the `~30 MB` `material-icons-extended` artifact.
- **`M3 · Cold Steel + Signal Red` Parity (`ui/Theme.kt` <-> desktop `theme.rs`):** `#0F1012` `Bg` canvas, `#16181B` `Panel` cards/sheets, `#1E2125` `SurfaceAlt` controls, `#2A2E34` `Divider` / `#414750` `Border` `1 dp` steel hairlines, `#F0F2F5` `Text` / `#8E959F` monospace `Weak` telemetry, `#EF4444` Signal Red `Accent`, `#34D399` `Good` / `#F59E0B` `Warn` / `#FB7185` `Bad` status LEDs, and sharp `4.dp` (`InnerSegment = 3.dp`, `SheetTop = 6.dp`) industrial geometry.

### 2.2 The 4-Activity Architecture & Why `SYSTEM_ALERT_WINDOW` Overlays Were Retired

Persistent floating overlay bubbles (`SYSTEM_ALERT_WINDOW`) were deliberately retired in favor of Android's native **Share Sheet** + **Quick Settings `TileService`**:
1. **Android 10+ Background Clipboard Restriction:** Unfocused services and background overlays are denied `ClipboardManager.getPrimaryClip()` access by the OS; an always-on overlay still must acquire window focus to read a copied URL, wasting continuous RAM and displaying a permanent notification for zero background gain.
2. **Sideload & Restricted-Settings Friction:** Android 13–15 restricts `SYSTEM_ALERT_WINDOW` on sideloaded GitHub APKs and triggers tapjacking blocks over sensitive apps.
3. **Zero-Idle-Process OS Trampolines:** `AndroidManifest.xml` uses four focused Activities with zero idle footprint:
   - **`MainActivity` (`singleTop`, `exported="true"`):** Hosts internal routes (`Deck`, `Library`, `Create`, `Pair`, `Check`) via a lightweight `rememberSaveable` key list (avoiding `navigation-compose` graph bloat) and gates `upscaler://pair` deep links behind an explicit `PairDialog` confirmation.
   - **`ShareActivity` (`Translucent`, `excludeFromRecents="true"`, `exported="true"`):** Handles `ACTION_SEND` (`text/plain`, `image/*`, `video/*`) and `ACTION_SEND_MULTIPLE`, extracting URLs from noisy social-share prose (`ShareTextParser`), rendering `SendSheet` directly over the source app, and finishing immediately.
   - **`BubbleActivity` (`singleTask`, `taskAffinity=""`, `Translucent`, `excludeFromRecents="true"`, `exported="false"`):** Launched by **`SendTile` (`TileService`)** from Quick Settings (`startActivityAndCollapse(PendingIntent)` on API 34+, `Intent` on API 26–33; `TileRow` offers 1-tap `StatusBarManager.requestAddTileService` on Android 13+). Its empty `taskAffinity=""` keeps the underlying app (YouTube, X, browser) in place; it reads the clipboard once inside **`onWindowFocusChanged(hasFocus = true)`** (the exact instant Android 10–15 grants clipboard access) and calls `finish()` in `onStop()` (`!isChangingConfigurations`) so pressing Home never retains stale clipboard state.
   - **`PlayerActivity` (`configChanges="...|orientation|screenSize|..."`, `exported="false"`):** Fullscreen black viewer handling rotation itself so ExoPlayer streams and `16K` tile decoders never re-initialize on turn.

### 2.3 Zero Play Services, Zero Reflection & `2.88 MB` R8 Shrinkage

| Dependency (`libs.versions.toml`) | Version | Zero-Bloat Architectural Role |
| :--- | :--- | :--- |
| `okhttp` + `okhttp-sse` | `4.12.0` | Single connection pool shared across REST, `64 MiB` chunked uploads, SSE, Coil, and ExoPlayer. |
| `room-runtime` + `room-ktx` (`ksp`) | `2.6.1` | Compile-time KSP SQLite codegen; zero runtime annotation reflection. |
| `work-runtime-ktx` | `2.10.0` | Constraint-aware (`UNMETERED` / `CONNECTED`) persistent background execution. |
| `camerax-*` + `com.google.zxing:core` | `1.4.1` / `3.5.3` | **Zero Google Play Services QR scanner** (`PairScreen.kt`): feeds CameraX `YUV_420_888` Y-plane directly into ZXing `PlanarYUVLuminanceSource` + `HybridBinarizer`. Runs on AOSP / GrapheneOS / LineageOS. |
| `media3-{exoplayer,ui,datasource-okhttp}` & `coil-compose` | `1.5.1` / `2.7.0` | Authenticated HTTP `Range` video streaming and memory/disk-policy-controlled thumbnails. |
| Android SDK `org.json` | Built-in | **Zero JSON reflection library:** manual `JSONObject` readers/writers eliminate Gson/Moshi/Jackson/`kotlinx-serialization` runtime metadata and keep-rules. |

Because zero application models use reflection, `android/app/proguard-rules.pro` requires only two lines (`-dontwarn okhttp3.**` and `-dontwarn okio.**`), allowing `proguard-android-optimize.txt` R8 whole-program optimization and resource shrinking to produce a **`2.88 MB` release APK**.

---

## 3. End-to-End Topology & Lifecycle State Machine

### 3.1 Dual-Host Windows Server Architecture (`upscaler-daemon.exe` vs `upscaler-gui.exe`)

```mermaid
flowchart TB
    subgraph Phone["Android Companion v0.9.0 (2.88 MB APK)"]
        UI["ShareActivity · SendTile/BubbleActivity · MainActivity\nCreateScreen + MaskBrushScreen · LibraryScreen · PlayerActivity"]
        Store["PendingIngestDb (Room v8) + filesDir/staged/\nTokenVault (Keystore AES-256-GCM) + AppPrefs"]
        Work["WorkManager: IngestWorker (LINKS|FILES|MAKE)\nFollowWorker (SSE / 1-shot) · SaveWorker (MediaStore)"]
        Roam["ApiClient (OkHttp + SSE + LanGuard)\nLanDiscovery (NsdManager) + PcFinder (/verify) + PcWaker (WoL)"]
    end

    subgraph PC["Windows 11 Workstation (Port 7865 · companion.toml)"]
        Srv["Hardened tiny_http Server (src/server/)\nSeats (64/IP, 256 total, 60s silence) + skip_body_drain\n0..16 Lazy WorkerPool (30s idle exit) + 0..32 SSE Threads\nmdns_sd (_upscaler._tcp.local.) + KeepAwake (5m hold)"]
        Coord["upload::Uploads (64 MiB chunks, turn fencing)\nmake::Makes (ID >= 2^40, phone-pictures.json)"]
        Daemon["upscaler-daemon.exe\ndaemon.lock · 0 MB Idle VRAM · 32x32 Tray LED\nHKCU\\...\\Run\\Upscaler Companion"]
        Gui["upscaler-gui.exe\nGuiBridge (standalone) OR auto::watch_server\n(loopback SSE observer when daemon owns :7865)"]
        Core["studio::run (ComfyUI + RIFE + SPAN/x4plus + YuNet/GFPGAN)\nphone-library.toml · follows.toml · Cubiculum gallery.json"]
    end

    UI --> Store --> Work --> Roam
    UI --> Roam
    Roam <-->|"HTTP/1.1 + SSE (Bearer Auth)\nRFC-1918 LAN / Tailscale 100.64/10"| Srv
    Srv --> Coord & Daemon & Gui
    Gui -.->|"GET 127.0.0.1:7865/api/v1/events"| Srv
    Coord & Daemon & Gui --> Core
```

- **Seamless Daemon ↔ GUI Coexistence:** Both hosts read `%APPDATA%\Upscaler\companion.toml` (`MIN_TOKEN_LEN = 32`, default 64-hex CSPRNG token) and coordinate file mutations via OS file locks. `upscaler-daemon.exe` holds `%LOCALAPPDATA%\Upscaler\daemon.lock` and **`0 MB` idle VRAM** (lazy GPU init). When `upscaler-gui.exe` launches while the daemon owns port `7865`, `CompanionState::new` detects it via `probe_local(7865, &token)`, sets `external_daemon = true`, and runs `auto::watch_server` over `127.0.0.1:7865/api/v1/events` so daemon jobs appear live inside the GUI without port conflicts.
- **Zero-Idle-Thread Server Housekeeping (`src/server/mod.rs`, `src/wake.rs`):** `WorkerPool` spawns up to `MAX_HTTP_WORKERS = 16` threads on demand (`MAX_PENDING_REQUESTS = 64` -> `503`) and retires idle threads after `30 s`; SSE clients (`MAX_SSE_CLIENTS = 32`) run on dedicated threads so streams never starve REST/uploads. The accept loop checks `local_lan_ip()` every `30 s` (`ADDRESS_CHECK`) to re-announce `mdns_sd` on DHCP changes and shut down idle ComfyUI servers after `10 min` (`make::IDLE`), sweeps abandoned `.partial.bin` / staged `make` files older than `72 h` (`upload::KEPT`) every `6 h`, and holds Windows `KeepAwake` while phone jobs/copies run plus `5 min` after the last phone request (preventing Windows from re-sleeping ~2 minutes after Wake-on-LAN).

### 3.2 Pairing, Zero-Trust DHCP Self-Healing & Offline-to-Wi-Fi Lifecycle

```mermaid
sequenceDiagram
    autonumber
    participant Phone as Android Companion
    participant LAN as Wi-Fi mDNS / UDP :9
    participant PC as Windows Server (:7865)

    note over Phone,PC: 1. QR Pairing & Capability Snapshot
    Phone->>Phone: Scan upscaler://pair?v=1&name=PC&host=192.168.1.42&port=7865&token=<64-hex>
    Phone->>Phone: LanGuard check -> TokenVault (Keystore AES-256-GCM)
    Phone->>PC: GET /api/v1/health (Bearer <token>)
    PC-->>Phone: 200 OK { features: [...], wake: { mac, broadcast } }

    note over Phone,PC: 2. Offline Staging -> Home Wi-Fi Auto-Flush & DHCP Roaming
    Phone->>Phone: Cellular Share -> MediaStager copies content:// to filesDir/staged/ + Room v8
    Phone->>LAN: Joins Home Wi-Fi (ConnectivityManager NetworkCallback + WorkManager UNMETERED)
    Phone->>PC: GET 192.168.1.42:7865/api/v1/ping -> Timeout (PC asleep & moved to .88)
    Phone->>LAN: PcWaker broadcasts 102-byte WoL Magic Packet (45s budget, byUser=true only)
    LAN->>PC: NIC wakes PC -> mdns_sd announces _upscaler._tcp.local. at 192.168.1.88:7865
    Phone->>PC: GET 192.168.1.88:7865/api/v1/verify?nonce=<32-hex> (NO Bearer token, no redirects)
    PC-->>Phone: 200 OK { proof: HMAC_SHA256(token, "upscaler-pc-v1:" + nonce) }
    Phone->>Phone: PcFinder verifies HMAC -> TokenVault.updateHost("192.168.1.88")
    Phone->>PC: IngestWorker uploads 64 MiB chunks -> FollowWorker / Deck SSE tracks completion
```

- **Reference-Counted `NsdManager` & Rogue-mDNS Immunity:** `LanDiscovery.acquire` runs DNS-SD discovery **only** while `MainActivity` is `STARTED` or during an `8 s` `PcFinder.find()` window (retrying `FAILURE_ALREADY_ACTIVE` after `300 ms`), and never switches away from a still-answering IP (multi-NIC stability). Because any LAN peer can spoof an mDNS hostname, `PcFinder` proves token possession via unauthenticated challenge-response (`/api/v1/verify?nonce=...`) before updating the saved IP or sending `Authorization: Bearer`.
- **Foreground-Only SSE & Android 14/15 Quota Compliance:** `MainActivity` holds `/api/v1/events` strictly inside `repeatOnLifecycle(Lifecycle.State.STARTED)` (`ReconnectPause`: `4 s` -> `30 s` at `1.5×`) and sets `foregroundDeckActive = true`. On `onStop()`, the socket closes immediately and hands off to `FollowWorker` (only if `sent_item` is non-empty). If Android grants `FOREGROUND_SERVICE_TYPE_DATA_SYNC` promotion, `FollowWorker` watches SSE (throttling notifications to `1/s`, exiting on `ALL_DONE`, `NOTHING_MOVES`, or `5 min` disconnect); if background FGS start is denied by Android 14/15, it performs a `< 200 ms` one-shot `GET /api/v1/items` check (`checkOnce()`) and re-enqueues with a `15 min` delay—keeping idle battery drain near zero.

---

## 4. Complete LAN HTTP/1.1 + SSE Wire Protocol Specification

All routes listen on `http://<host>:<port>` (default `0.0.0.0:7865`, `max_upload_bytes = 20 GiB`). Responses use `application/json; charset=utf-8` unless returning binary media, `image/png`, or `text/event-stream`. Errors return `{"error": "..."}`; statuses `400`, `401`, `413`, and `503` attach `Connection: close` and call `req.skip_body_drain()`.

### 4.1 Wire Headers & Endpoint Reference Table (`src/server/routes.rs`)

- **Auth & Identity Headers:** `Authorization: Bearer <token>` (all routes except `/ping` and `/verify`), `X-Phone-Id: <uuid>` (install UUID; public queue cards expose only `phone_tag = hex(SHA256(phone_id)[0..8])`), `X-Item-Key: <uuid>` (idempotency & chunk resume key), `X-Cubiculum-Private: 1` (device-credential vault unlock), `Expect: 100-continue` (pre-body rejection on uploads), and `ETag: "{len:x}-{mtime_ns:x}"` + `Range` / `If-Range`.

| Method & Endpoint | Auth | Status | Request Headers / Body -> Response Summary |
| :--- | :---: | :---: | :--- |
| `GET /api/v1/ping` | None | `200` | `-> {"app": "Upscaler", "v": 1}` |
| `GET /api/v1/verify?nonce=<hex>` | None | `200`/`400` | `nonce` (`32..=128` hex) `-> {"proof": "<hmac_sha256_hex>"}` |
| `GET /api/v1/health` | Bearer | `200` | `->` Hardware/tool status, queue counts, `wake: {mac, broadcast}`, `features: [...]` |
| `GET /api/v1/events` | Bearer | `200` | `Accept: text/event-stream ->` `snapshot`, `updated`, `removed` JSON frames + 15 s `: keepalive` |
| `GET /api/v1/items` | Bearer | `200` | `-> {"items": [<ItemSnapshot>, ...], "receiving": <active_uploads>}` |
| `POST /api/v1/items/start-all` | Bearer | `200` | `{}` `-> {"started": <usize>}` |
| `POST /api/v1/items/{id}/{start,cancel,retry}` | Bearer | `200`/`404` | Routes `id < 2^40` to `Queue`/`GuiBridge`, `id >= 2^40` to `Makes`; `start -> ItemSnapshot`, others `{"ok": true}` |
| `DELETE /api/v1/items/{id}` | Bearer | `200`/`404` | Removes item from `Queue` or `Makes` (cleaning temp `make` inputs) `-> {"ok": true}` |
| `GET /api/v1/items/{id}/thumbnail` | Bearer | `200`/`404` | `-> image/png` (`320×180` preview) |
| `GET /api/v1/items/{id}/output` | Bearer | `200`/`206` | `Range` + `If-Range` stream of finished output (`Accept-Ranges: bytes`, `ETag`) |
| `GET /api/v1/items/{id}/path` | Bearer + Loopback | `200`/`404` | **Loopback `127.0.0.1`/`::1` only** (`404` over LAN) `-> {"path": "C:\\..."}` |
| `POST /api/v1/info` | Bearer | `200`/`422` | `{"url"}` (SSRF-checked) `-> {site, title, seconds, width, height, fps, video_codec, audio_codec, size}` |
| `POST /api/v1/ingest/link` | Bearer | `202`/`422` | Opt `X-Phone-Id`, `X-Item-Key`; `{"url", "mode"?, "style"?, "size"?} -> ItemSnapshot` |
| `POST /api/v1/gallery` | Bearer | `200`/`422` | `{"url"}` `-> {"gallery": <bool>}` (`true` if `gallery-dl` recognizes multi-image page) |
| `POST /api/v1/playlist` | Bearer | `200`/`422` | `{"url"}` `-> {"title": "...", "entries": [{"url", "title", "seconds", "live"}]}` (`<= 200`, channels `<= 30`) |
| `GET \| POST /api/v1/follows` | Bearer | `200`/`422` | `GET -> {"follows": [...]}`; `POST {"url", "mode"?, "style"?, "size"?} -> Follow` |
| `POST /api/v1/follows/check` | Bearer | `200` | `{}` `-> {"added": <usize>}` (immediate poll of all followed channels) |
| `DELETE /api/v1/follows/{id}` | Bearer | `200` | Unsubscribes channel `id` `-> {"ok": <bool>}` |
| `POST /api/v1/ytdlp/update` | Bearer | `200`/`500` | `{}` `-> {"message": "..."}` |
| `POST /api/v1/ingest/upload` | Bearer | `202`/`413` | Legacy single-shot binary stream (`X-Filename`, `X-Mode`, `X-Style`, `X-Size`) `-> ItemSnapshot` |
| `GET /api/v1/ingest/piece` | Bearer | `200`/`400` | `X-Phone-Id`, `X-Item-Key -> {"offset": <u64>}` (fences stale writers) |
| `POST /api/v1/ingest/piece` | Bearer | `200`/`202`/`409` | `X-Phone-Id`, `X-Item-Key`, `X-Offset`, `X-File-Size`, `X-Filename`, `X-Mode` `-> {"offset": N}` or `202 ItemSnapshot` |
| `DELETE /api/v1/ingest/piece` | Bearer | `200` | `X-Phone-Id`, `X-Item-Key -> {"ok": true}` (deletes `.partial.bin` + tombstones staged `make` files) |
| `POST /api/v1/make/photo` | Bearer | `200`/`202`/`409` | Same chunked protocol as `POST /ingest/piece`; stages source photo in `Makes` |
| `POST /api/v1/make/mask` | Bearer | `200`/`400`/`413` | `X-Phone-Id`, `X-Item-Key`, `image/png` (`<= 20 MiB`, 8-byte `PNG_SIG` verified) `-> {"ok": true}` |
| `POST /api/v1/make/ref` | Bearer | `200`/`400`/`413` | `X-Phone-Id`, `X-Item-Key`, `X-Ref-Index: 0..3` (`<= 25 MiB`, magic-byte sniffed) `-> {"ok": true, "index": i}` |
| `POST /api/v1/make` | Bearer | `202`/`422` | `X-Phone-Id`, `X-Item-Key`, `<Wanted JSON> -> ItemSnapshot` (`id >= 2^40`) |
| `GET /api/v1/cubiculum/models` | Bearer | `200` | `-> {"slots": {"picture": [...], "edit": [...], "animate": [...], "clip": [...]}}` |
| `GET /api/v1/cubiculum/works` | Bearer (+ Vault) | `200` | Opt `X-Cubiculum-Private: 1 -> {"items": [<cub:id>], "private_locked_count": <usize>}` |
| `GET /api/v1/cubiculum/works/{id}/{thumbnail,file}` | Bearer (+ Vault) | `200`/`206`/`403` | Exact `Work.id` lookup; `Cache-Control: no-store` when `adult == true`; `403` if vault locked |
| `POST /api/v1/cubiculum/works/{id}/favourite` | Bearer (+ Vault) | `200`/`403` | Toggles `Work.favourite` in `gallery.json` `-> {"favourite": <bool>}` |
| `GET /api/v1/library` | Bearer + `X-Phone-Id` | `200` | `-> {"items": [<Making copies...>, <Ready records...>]}` isolated to `X-Phone-Id` |
| `GET /api/v1/library/{key}/{thumbnail,file}` | Bearer + `X-Phone-Id` | `200`/`206` | Cached PNG thumb or `Range`-streamable finished output |
| `POST /api/v1/library/{key}/copy` | Bearer + `X-Phone-Id` | `200`/`202`/`422` | `{"preset": "phone" \| "25mb" \| "10mb"} -> LibraryItem` (`200` if cached, `202` `"making"` if started) |
| `DELETE /api/v1/library/{key}` | Bearer + `X-Phone-Id` | `200` | Removes entry from `phone-library.toml` (leaving PC file intact) `-> {"ok": true}` |
| `POST /api/v1/diagnostics` | Bearer | `200`/`413` | `<PhoneReport JSON> -> {"ok": true}` (saved in `%APPDATA%\Upscaler\reports\` & pushed to GUI) |

### 4.2 Core JSON Schemas (`GET /health`, `SSE / ItemSnapshot`, `POST /make`, `GET /cubiculum/models`)

#### Capability Negotiation (`GET /api/v1/health`)
`AppPrefs.remember()` persists `features` and `wake` locally so offline screens (`SendSheet`, `CreateScreen`, `LibraryScreen`) adapt cleanly to the paired PC's version and installed tools (`"gallery"` requires `gallery-dl.exe`; `"faces"` requires ONNX `YuNet` + `GFPGAN`/`CodeFormer`):

```json
{
  "app": "Upscaler",
  "host_name": "WORKSTATION-9800X3D",
  "gpu": "NVIDIA GeForce RTX 5070 Ti (16 GB)",
  "has_nvenc": true,
  "ai_engine": "SPAN on TensorRT-RTX",
  "ytdlp_ready": true,
  "deno_ready": true,
  "comfy_ready": true,
  "free_download_bytes": 842918453248,
  "active_downloads": 1,
  "active_upscale": true,
  "queued_count": 2,
  "default_mode": "queue",
  "wake": { "mac": "D8:43:AE:01:02:0F", "broadcast": "192.168.1.255" },
  "features": [
    "library", "copy", "playlist", "follow", "resume", "wishes",
    "make", "make_clip", "make_mask", "make_refs", "make_url",
    "finish", "cubiculum_gallery", "cubiculum_models", "gallery", "faces"
  ]
}
```

#### Queue & SSE Wire Payload (`ItemSnapshot` / `PcQueueItem`)
`GET /api/v1/events` emits `{"type": "snapshot", "items": [...]}`, `{"type": "updated", "item": {...}}`, and `{"type": "removed", "id": 42}` (merging `Queue` IDs `1..` with `Makes` IDs `>= 1,099,511,627,776`; `ItemSnapshot.path` is `#[serde(skip)]` so Windows paths never cross the wire):

```json
{
  "id": 1099511627776,
  "name": "Replace the jacket with the red leather coat from @1",
  "kind": "image",
  "link": null,
  "mode": "download_only",
  "state": "working",
  "stage": "Finishing 4K (SPAN)",
  "fraction": 0.75,
  "fps": null,
  "speed": null,
  "eta_secs": 4,
  "width": 3840,
  "height": 3840,
  "out_width": 3840,
  "out_height": 3840,
  "file_bytes": 14829104,
  "out_bytes": 14829104,
  "summary": "Changed photo · 4K · Faces",
  "error": null,
  "has_thumbnail": true,
  "has_output": false,
  "output_name": null,
  "created_unix_ms": 1798478120000,
  "key": "4b8e19d0-7a1c-4d8e-9b2f-1029384756ab",
  "phone": "c812e1edb64417d6"
}
```

#### Remote Cubiculum Creation & Contextual Models (`POST /api/v1/make`, `GET /api/v1/cubiculum/models`)
```json
// GET /api/v1/cubiculum/models
{
  "slots": {
    "picture": [{ "id": "qwen-image-2.1-turbo", "label": "Qwen-Image 2.1 Turbo", "installed": true, "ram_ok": true, "default": true, "blurb": "8-step INT8" }],
    "edit":    [{ "id": "qwen-image-2.1", "label": "Qwen-Image 2.1", "installed": true, "ram_ok": true, "default": true, "blurb": "Masked + @1..@4 refs" }],
    "animate": [{ "id": "wan2.2-i2v-14b", "label": "Wan 2.2 I2V 14B FP8", "installed": true, "ram_ok": true, "default": true, "blurb": "4-step Lightning" }],
    "clip":    [{ "id": "wan2.2-vace-14b", "label": "Wan 2.2 Fun VACE 14B", "installed": true, "ram_ok": true, "default": true, "blurb": "Text-to-video" }]
  }
}

// POST /api/v1/make (committed after optional /make/photo, /make/mask, and 0..3 /make/ref uploads under same X-Item-Key)
{
  "kind": "edit",
  "prompt": "Replace the jacket with the red leather coat from @1",
  "shape": "portrait",
  "quality": "fast",
  "duration": 3,
  "photo": true,
  "mask": true,
  "finish_scale": "uhd4k",
  "finish_smooth": false,
  "finish_faces": true,
  "source_url": null,
  "ref_count": 1,
  "model_override": "qwen-image-2.1"
}
```
- **Valid Wire Enums (`MakeRequest` / `Wanted`):** `kind` $\in$ `{"picture", "edit", "animate", "clip"}`; `shape` $\in$ `{"square", "portrait", "tall", "landscape", "wide"}`; `quality` $\in$ `{"fast", "best"}`; `duration` $\in$ `{2, 3, 5}`; `finish_scale` $\in$ `{"off", "hd", "uhd4k"}` (server also accepts `"2x"`, `"1080p"`, `"4k"`).

---

## 5. Deep Dive: Key Mobile Subsystems

### 5.1 Dual/Triple Offline Store-and-Forward Queue (`PendingIngestDb` Room v8 + `MediaStager` + `IngestWorker` + `upload.rs`)

- **Ephemeral `content://` URI Staging (`MediaStager`):** Android `ACTION_SEND` and Photo Picker URI grants expire as soon as `ShareActivity` finishes or the device reboots. `MediaStager.stageUri` and `stageRefUri` immediately stream incoming URIs (`64 KiB` buffer, zero-byte rejection, `OpenableColumns.DISPLAY_NAME` resolution with MIME fallback) into `filesDir/staged/<uuid>.<ext>`, deleting partial files on any exception.
- **Room v8 Schema & Migration History (`PendingIngestDb.kt`):**
  ```kotlin
  @Entity(tableName = "pending_ingest", indices = [Index(value = ["kind", "url"])])
  data class PendingIngestEntity(
      @PrimaryKey(autoGenerate = true) val id: Long = 0,
      val kind: String,                                              // "link" | "media" | "make"
      val url: String? = null,                                       // Web URL ("link") or photo display name ("make")
      val stagedPath: String? = null,                                // filesDir/staged/<uuid>.<ext>
      val displayName: String,
      val mimeType: String? = null,
      val sizeBytes: Long = 0,
      val modeWire: String = IngestMode.QUEUE.wire,                  // "queue" | "upscale" | "download_only"
      val createdAtMs: Long = System.currentTimeMillis(),
      val attempts: Int = 0,
      val lastError: String? = null,
      @ColumnInfo(defaultValue = "0") val refused: Boolean = false,  // v2: 1 on final HTTP 400/413/415/422
      @ColumnInfo(defaultValue = "") val itemKey: String = UUID.randomUUID().toString(), // v3: X-Item-Key
      val wishStyle: String? = null,                                 // v4: "natural" | "sharp"
      val wishSize: String? = null,                                  // v4: "2x" | "4k"
      val request: String? = null,                                   // v5: MakeRequest JSON
      val maskPath: String? = null,                                  // v7: filesDir/staged/mask-<uuid>.png
      val refPathsJson: String? = null,                              // v8: JSON array of 0..4 ref-<uuid> paths
      val sourceUrl: String? = null,                                 // v8: Remote http(s):// Edit/Animate source
      val modelOverride: String? = null,                             // v8: Contextual ComfyUI model ID
  )

  @Entity(tableName = "sent_item") // Added in MIGRATION_2_3; MIGRATION_5_6 added index_pending_ingest_kind_url
  data class SentItemEntity(@PrimaryKey val itemKey: String, val name: String, val sentAtMs: Long)
  ```
- **3-Lane WorkManager Isolation:** `IngestWorker` runs three independent `UniqueWork` queues (`upscaler_wifi_link_sync`, `upscaler_wifi_ingest_sync`, `upscaler_wifi_make_sync`) constrained to `NetworkType.UNMETERED` with `15 s` `BackoffPolicy.LINEAR` (avoiding multi-hour exponential stalls). Sending a link never waits behind a 10 GB video upload; active workers use `APPEND_OR_REPLACE` while backoff-waiting workers use `REPLACE`. `LINKS` wraps `ingestLink + deleteById + follow` in `withContext(NonCancellable)` so an accepted link can never be re-sent.
- **Monotonic-Turn Resumable Uploads (`ApiClient.uploadInPieces` <-> `src/upload.rs`):**
  - Partial uploads live on the PC as `phone-upload-<hex(SHA256(phone/key)[0..16])>.partial.bin` (preventing client-controlled temp paths) under an OS file lock (`file.try_lock()`).
  - Each `Upload` slot maintains a monotonic `turn: u64`. Calling `GET /ingest/piece`, `POST /ingest/piece`, or `DELETE /ingest/piece` increments `turn`, fencing off any half-dead TCP socket from an earlier Wi-Fi drop before it can append stale bytes. Each chunk flushes via `file.sync_data()`; if `X-Offset` mismatches the server's file length, the PC returns `409 {"offset": have}` and Android self-corrects up to `3` times. Completed `ItemSnapshot`s stay cached in `Upload.done` for `10 min` (`REMEMBERED`) in case the final `202` ACK drops.
- **Disk-Full Cancellation & Orphan Sweeping (`CancelReceiver.kt`):** If a staged 4K video fills phone storage to `0 B` free, SQLite cannot allocate journal space to `DELETE` the row until the file is gone. `CancelReceiver` signals `IngestWorker.stopped` (cancelling the active OkHttp socket via `unlessRemoved`), deletes the staged file on disk **first**, retries `dao.deleteById()` every `250 ms` on `SQLiteException`, and sends `DELETE /api/v1/ingest/piece` (which also records a `10 min` `CANCELLED_REMEMBERED` tombstone in `Makes::cancel_staged` so racing mask/ref uploads are discarded). `sweepOrphanedStaged` cleans unreferenced `filesDir/staged/` files older than `5 min`.

### 5.2 Touch Mask Brush (`MaskBrushDialog.kt`) & Remote Cubiculum Studio (`CreateScreen.kt`, `src/make.rs`)

- **Fullscreen Inline Swap & EXIF-Aware OOM Safety:** Tapping `PAINT MASK` swaps `CreateScreen` inline for `MaskBrushScreen` (preventing dialog button clipping under Android 15 gesture bars). `decodePhotoBounds` uses `inJustDecodeBounds = true` + `ExifInterface.TAG_ORIENTATION` (swapping width/height when `orientation >= ORIENTATION_TRANSPOSE`) so `48 MP` / `200 MP` camera JPEGs require `0 MB` of full-bitmap RAM to set up the aspect-fitted canvas.
- **1-Finger Paint / 2-Finger Centroid Zoom & Offscreen Layer:**
  - Strokes (`MaskStroke(points, radius, erase)`) live in normalized `[0f..1f]²` photo coordinates (`radius` $\in [0.01, 0.12]$ of long side). Touch input (`awaitEachGesture`) distinguishes 1-finger strokes (`> 4 px` slop, `> 0.002` normalized spacing, or 1-tap circle dab) from 2-finger pinch/pan (`1×..5×` zoom, discarding `< 6`-point accidental multi-touch lead-ins while committing `>= 6`-point strokes).
  - The stroke `Canvas` uses `graphicsLayer(alpha = 0x88 / 255f, compositingStrategy = CompositingStrategy.Offscreen)` so overlapping Signal Red strokes never double-darken and `ERASE` cuts clean holes via `BlendMode.Clear`.
- **20,000-Point Binder-Safe Saver & `1024 px` PNG Rasterizer:**
  - `packStrokes` serializes strokes into `ArrayList<FloatArray>` for `rememberSaveable` and downsamples total points above `MAX_PACKED_POINTS = 20,000` (`~160 KB`, safely under Android's `1 MB` Binder `TransactionTooLargeException` limit) while preserving stroke endpoints.
  - `renderMaskPng` rasterizes quadratic-Bézier paths (`#FFFFFF` edit on `#000000` preserve) onto an aspect-matched `<= 1024 px` `ARGB_8888` bitmap (`<= 4 MB`, immediately `recycle()`d) saved to `filesDir/staged/mask-<uuid>.png`.
- **Headless PC Execution (`src/make.rs`):** `Makes` persists unfinished jobs and staged assets in `%APPDATA%\Upscaler\phone-pictures.json` (`Store` file-locked), downloads any `source_url` via `ingest::prepare`, acquires the cross-process GPU file lock (`vram::alone` on `%LOCALAPPDATA%\Upscaler\graphics-card.lock`), runs `studio::run` (generation + optional `RIFE 2×` -> ComfyUI `POST /free` VRAM handoff -> `SPAN`/`x4plus` `4K` + `YuNet`/`GFPGAN` faces + metadata-stripped save), and registers the finished work **simultaneously** in Cubiculum's `gallery.json` and the requesting phone's `phone-library.toml`.

### 5.3 Dual Library, `16K` Tiled Photo Viewer, ExoPlayer Streaming & MediaStore Saver

- **Dual Library & `If-Range` Shared Cache (`LibraryScreen.kt`, `Arriving.kt`):** Switches between `SENT BY PHONE` and `CUBICULUM` (`cub:<work_id>`), with multi-word search across `name`, `prompt`, and `model` (`LibraryView`), `★ FAVS` filtering, single-flow O(1) `SaveWorker.TAG` state mapping, and `fetchFinished` resumable caching (`<file>.version` `ETag` + `If-Range`, `250 MiB` / `30 min` LRU sweep in `cacheDir/shared/`).
- **`16384×16384` Tiled Photo Viewer (`ZoomablePicture.kt`):** Renders arbitrary-megapixel images within **`MAX_PIXELS = 12,000,000` (`48 MB`)** and **`MAX_SIDE = 4096 px`**: displays an upright screen-sized `whole` overview immediately via Coil, then (`120 ms` after pan/zoom gestures settle) decodes only `fit.visible(zoom)` through a `Mutex`-guarded `BitmapRegionDecoder` at the sharpest power-of-two `inSampleSize` within `[12 MP, 4096 px]` (falling back gracefully to downsampled whole-image decode for EXIF-rotated images or non-tileable formats).
- **ExoPlayer `Range` Streaming & ProRes/DNxHR Guard (`PlayerActivity.kt`):** Streams video directly from PC via Media3 `OkHttpDataSource`. In `onTracksChanged`, if video tracks exist (`C.TRACK_TYPE_VIDEO`) but `video.none { it.isSupported }` (e.g., 10-bit `yuv422p10le` ProRes 422 HQ / DNxHR HQX `.mov`), halts instead of playing black-screen audio—offering 1-tap **`Make a small copy`** (`share::plan` H.264/AAC transcode with live progress) on `SENT BY PHONE` items and clear format messaging on `CUBICULUM` masters.
- **Atomic `MediaStore` Saver & Tailscale Guard (`GallerySaver.kt`, `SaveWorker.kt`):** Bounds concurrent saves via `Semaphore(2)`. On **Android 10+ (API 29–35)**, `PendingEntry` inserts into `Pictures/Upscaler` or `Movies/Upscaler` with `IS_PENDING = 1` and stores `<uri>\n<ETag>` in `filesDir/saving/<safeId>`, resuming interrupted downloads via `If-Range` + `openOutputStream(uri, "wa")` before publishing `IS_PENDING = 0`. On **Android 8/9 (API 26–28)**, requests `WRITE_EXTERNAL_STORAGE`, streams into `PartFile`, renames to `freeName` (`stem (N).ext`), and triggers `MediaScannerConnection.scanFile`. Manual user taps (`byUser = true`) use `NetworkType.CONNECTED` (supporting Tailscale VPNs), while background `autoSave` enforces `NetworkType.UNMETERED`.

---

## 6. Security, Threat Model & Dual-Lock `Private/` Vault

### 6.1 Defense-in-Depth Security Controls

1. **Client-Side Credential Containment (`LanGuard` + `TokenVault`):**
   - Because user-paired LAN IPs cannot be hardcoded at compile time, `network_security_config.xml` enables `cleartextTrafficPermitted="true"`, while **`LanGuard.isPrivateLanHost`** enforces in Kotlin (across `PairingUri.parse`, `ApiClient`, Coil's `ImageLoader` interceptor, and `PcWaker`) that requests and Bearer tokens are **only** transmitted to `localhost`, `*.local`, `127.0.0.0/8`, RFC-1918 (`10/8`, `172.16/12`, `192.168/16`), link-local `169.254/16`, or Tailscale CGNAT `100.64.0.0/10`—never to public WAN hosts.
   - `TokenVault` encrypts the Bearer token with a hardware-backed `AndroidKeyStore` `AES/GCM/NoPadding` 256-bit key (`128-bit` tag), paired with `android:allowBackup="false"` and link-redacted diagnostics (`DiagLog.hideLinks` replaces all `https?://\S+` with `[link]`).
2. **Server-Side Auth, DoS & SSRF Hardening (`src/server/`, `vendor/tiny_http/`, `src/fetch.rs`):**
   - **Constant-Time 256-Bit Auth:** `resolve_token` enforces `>= 32`-char tokens (auto-generating 32 CSPRNG bytes); `token_matches` uses constant-time XOR comparison.
   - **Vendored `tiny_http` DoS Hardening:** `Seats` caps concurrent TCP sockets at `64` per IP / `256` total with a `60 s` silence timeout; `error_response(400|401|413|503)` sends `Connection: close` and `Request::skip_body_drain()`, defeating unauthenticated `Content-Length: 1 TB` keep-alive body-drain attacks in `< 1 ms`.
   - **SSRF & Filename Sanitization:** `check_companion_url` blocks `localhost`, `*.localhost`, IPv4/IPv6 loopback, `0.0.0.0`, link-local `169.254.0.0/16` (cloud/router metadata), IPv4-mapped IPv6, **non-standard octal/hex/dword IPv4** (`127.1`, `0x7f000001`, `2130706433`), and the host PC's own `local_lan_ip()`, while stripping untrusted `#upscaler-name=...&on=...` referer targets. `sanitize_upload_name` neutralizes path traversal and Windows DOS device names (`CON.png` -> `file_CON.png`, `NUL.tar.gz` -> `file_NUL.tar.gz`). `/api/v1/items/{id}/path` checks `ip().is_loopback()`.
   - **Remote Content Safety Boundary:** `make.rs` hardcodes **`adult = false`** on all phone creation endpoints regardless of desktop Cubiculum settings, verifies magic headers on masks (`PNG_SIG`) and references (`sniff_media_magic`), and matches Cubiculum `Work.id`s by exact string equality against `gallery.json`.

### 6.2 Dual-Lock `Private/` Cubiculum Vault

Works with `Work.adult == true` (`Pictures\Cubiculum\Private\`) are invisible and return `HTTP 403 Forbidden` on `/thumbnail`, `/file`, and `/favourite` unless **both** locks are open simultaneously:
1. **Desktop Gate:** `%APPDATA%\Cubiculum\settings.json` currently has `adult == true` (checked live per request; turning Adult Content off on the PC immediately drops `private_locked_count` to `0` and `403`-blocks even an unlocked phone).
2. **Phone Biometric/Credential Gate:** The phone user taps `🔒 PRIVATE [N]` in `LibraryScreen` and passes Android's `KeyguardManager.createConfirmDeviceCredentialIntent` (PIN, pattern, or biometric), setting `privateGalleryUnlocked = true` and attaching `X-Cubiculum-Private: 1`.
3. **Zero-Trace Ephemeral Viewing:** Private HTTP responses emit `Cache-Control: no-store`; Coil disables disk caching (`CachePolicy.DISABLED`) and tags memory keys with `"cub:private:"`; full-res views/shares live under `cacheDir/shared/private/`; `PlayerActivity` sets `WindowManager.LayoutParams.FLAG_SECURE` (blocking screenshots and Recents thumbnails); and `UpscalerApp`'s ref-counted activity tracker (`startedActivities` + `suppressNextStopLock` for `LibraryScreen` <-> `PlayerActivity` / Share chooser handoffs) immediately calls `lockPrivateGallery()`—purging Coil memory entries, recursively deleting `cacheDir/shared/private/`, stripping `adult` items from UI state, and finishing `PlayerActivity`—the instant the app leaves the foreground.

---

## 7. Open Technical Frontiers & Research Questions for Gemini Deep Research (`v1.0+`)

1. **Zero-Friction LAN Transport Encryption (TOFU TLS 1.3 vs Mutual TLS Without CA Friction):**
   - *Problem:* Cleartext LAN HTTP/1.1 (`LanGuard`-bounded) is vulnerable to passive Wi-Fi sniffing or L2 ARP spoofing on shared multi-tenant Wi-Fi when not routed over Tailscale. Standard WebPKI TLS fails on bare RFC-1918 IPs, and manual root-CA installation breaks UX.
   - *Research Anchor:* Evaluate **Trust-On-First-Use (TOFU) TLS 1.3 with SPKI SHA-256 Pinning**—generating a persistent Ed25519/ECDSA P-256 server cert on Windows (`rcgen` + `rustls`), embedding `&cert=<sha256_spki>` in `upscaler://pair?v=2`, and wiring a custom `X509TrustManager` + `HostnameVerifier` into `ApiClient.httpClient` (covering REST, SSE, Coil, and ExoPlayer across DHCP IP changes)—versus **Android Keystore mTLS client certificates** replacing Bearer tokens altogether.
2. **Desktop ↔ Mobile Creative Continuity: Named `Presets` & Remote Cubiculum `Film` Cut Approval:**
   - *Problem:* Mobile users cannot yet pick custom desktop Upscaler `Presets` (`%APPDATA%\Upscaler\presets.json` with LUTs, codecs, and grading) or supervise multi-shot Cubiculum **`Film`** projects (`films\*.json`, 1–100 shots).
   - *Research Anchor:* Design offline-cached `presets.json` synchronization for `SendSheet`, plus a lightweight mobile **`Film` Review & Approval Deck** enabling remote **`APPROVE` / `RE-ROLL`** gating on generated stills (before expensive `Wan 2.2` video diffusion), `REMAKE N OUT OF DATE` triggers, and low-latency H.264 draft-cut scrubbing.
3. **Android 14–16 Background Execution Quotas (`UIDT`), Push-Free Wakeups & Modern Standby (`S0ix`) WoL:**
   - *Problem:* Android 14–16 restricts `FOREGROUND_SERVICE_TYPE_DATA_SYNC` to `6 hours / 24 h`, while Windows 11 Modern Standby (`S0 Low Power Idle`) and router ARP-table expiry (`> 15–30 min` sleep) degrade UDP `:9` magic-packet reliability.
   - *Research Anchor:* Evaluate migrating `IngestWorker` / `SaveWorker` to Android **`User-Initiated Data Transfer` (`UIDT`)** jobs (`WorkRequest.Builder.setExpedited` / `setUserInitiated`), optional zero-GMS local/Tailscale **UnifiedPush (`ntfy`)** completion wakeups, and Windows NIC power-management introspection (`NetAdapterPowerManagement` / WoWLAN pattern offload diagnostics) in `src/wake.rs`.
4. **End-to-End HDR10 / Dolby Vision & ISO 21496-1 `UltraHDR` Gain-Map Preservation:**
   - *Problem:* Android 14/15 `UltraHDR` (ISO 21496-1 gain-map JPEG/HEIC) photos currently render as SDR in `ZoomablePicture` (`BitmapRegionDecoder` drops wide-gamut/gain-map presentation without `COLOR_MODE_HDR`), and Windows FFmpeg lacks native `.heic` gain-map decoding.
   - *Research Anchor:* Determine best practices for `ActivityInfo.COLOR_MODE_HDR` + API 34+ `Gainmap` preservation during tiled `BitmapRegionDecoder` rendering on OLED phones, alongside dual-plane (SDR base + HDR gain-map) `4×` `SPAN` super-resolution and ISO 21496-1 re-encoding on Windows.
5. **Zero-Config Cross-Subnet & Dual-Path LAN + Tailscale Peer Switching:**
   - *Problem:* `LanGuard` allows Tailscale `100.64.0.0/10`, but QR pairing encodes only the primary RFC-1918 LAN IP, multicast mDNS cannot cross Layer-3 Tailscale TUNs or VLANs, and `IngestWorker`'s `NetworkType.UNMETERED` constraint can block sync when Android flags a VPN interface as metered even over home Wi-Fi.
   - *Research Anchor:* Design automatic Windows Tailscale IP discovery (embedding both `host=<lan_ip>` and `tailscale=<100.x.y.z>` in `upscaler://pair` and `/api/v1/health`), latency-raced LAN-first / Tailscale-fallback routing in `ApiClient`, and underlying-transport unmetered Wi-Fi detection beneath VPN tunnels.
6. **ART Baseline Profiles, R8 Full Mode & $O(1)$ Incremental Mask-Canvas Baking:**
   - *Problem:* First-launch JIT compilation adds cold-start frame latency to translucent `ShareActivity` / `BubbleActivity` sheets, and `MaskBrushScreen` redraws all $N$ vector strokes per frame ($O(N)$) during dense touch-up sessions.
   - *Research Anchor:* Benchmark **ART Baseline Profiles** (`androidx.profileinstaller` + `Macrobenchmark`) and **R8 Full Mode** within the `< 3.0 MB` APK budget, and design an $O(1)$ persistent backing-bitmap + live-active-stroke compositing architecture (with checkpointed undo snapshots) for 120 Hz touch painting.
