# Termegle — Product Goals, Architecture & Handoff Summary

**Live site:** [https://termegle.com](https://termegle.com)  
**Install:** `curl -fsSL https://termegle.com/install.sh | sh && termegle`  
**Self-update:** `termegle --update`  
**Current version:** `v0.1.0` (`PROTOCOL_VERSION = 3`)  
**Stack:** Rust, `ratatui`, Pure-Rust ONNX (`tract-onnx`), CoreAudio/AVFoundation/Vision (macOS), FFmpeg/CPAL (Linux), Cloudflare Workers + Durable Objects + R2

---

## 1. Product Goals & Design Principles

Termegle is instant, face-to-face ASCII & Braille video and voice chat in the terminal — built to feel like a late-night ham radio / internet campfire rather than a noisy social app.

Core principles and product decisions to preserve:
1. **Top-tier retro TUI craft.** Monochrome `btop`-style frame (`ratatui`), pure `#000000` canvas, minimalist copy (no AI slop, no cluttered chrome). Calls default to **Split View** (`STRANGER │ YOU`). Bottom bar puts everyday controls on the left (`n`, `v`, `s`, `c`, `-/+`, `m`, `l`) and utility/safety/exit on the right (`b`, `r`, `?`, `q`), with context-sensitive `? help` matching the exact same order.
2. **Recognizable terminal video everywhere.** Default **Unicode Braille** (`2×4` sub-pixels) + **10-step ASCII** + **2×/3× Kitty Graphics HD SF Mono ASCII** (on Ghostty/Kitty/WezTerm, including both panes in Split View via dual image IDs `i=1, 2`). Automatically falls back to **xterm 256-color** on macOS `Terminal.app` (which breaks on 24-bit TrueColor), disables Kitty APC inside `tmux`/`screen`, and compacts the bottom bar on narrow 80-col windows.
3. **Reciprocity & privacy by default.** Always-on portrait segmentation (no room background) + dialable resolution (`xs`..`3×`) as the privacy valve. No prominent cam-off toggle (to avoid lurker asymmetry); automatic **audio-only mode** (`NoCameraSource`, or `--audio-only`) only when no webcam is available or a camera disconnects.
4. **Zero-ECC post-quantum E2EE & no IP leaks.** Single outbound TLS WebSocket (`wss://termegle.com/ws`) — no direct P2P, no IP exposure to peers, no macOS firewall prompts. Every call negotiates ephemeral **HQC-192** (code-based) + **ML-KEM-768** (lattice-based) keys and encrypts all video & audio with **ChaCha20-Poly1305** and monotonic anti-replay counters.
5. **Fastest possible social-graph matchmaking.** Users choose who they can match with (`1` anyone, `2` X mutuals, `3` mutuals²). All waiting users share one FIFO queue and match across rooms whenever **both** sides' filters are satisfied (prioritizing stricter filters and closer social ties first).
6. **Safety without auto-ban abuse.** Mandatory X OAuth 2.0 PKCE for all rooms, client attestation (`CLIENT_KEY`), on-device receiver-side NSFW veil (`nsfwjs` MobileNetV2 on real decoded RGB frames, preserving E2EE), permanent two-way `b` block (with confirmation modal), and `r` report (confirmation modal + optional text reason stored for manual review — **no auto-ban**).
7. **Simple, readable codebase.** Constants centralized in `src/config.rs`, plug-in `VideoRenderer` trait in `src/render/`, minimal magic numbers, zero compiler warnings.

---

## 2. Client Architecture (`src/`)

```
Camera (AVFoundation on macOS / FFmpeg V4L2 on Linux / NoCameraSource audio-only / DemoSource)
  → Portrait Segmentation (Apple Vision on macOS / embedded 452 KB MediaPipe ONNX + Guided Filter on Linux)
  → Smooth Auto-Framing (occlusion-holding head-and-shoulders tracker)
  → E2EE Transport (≤384×216 JPEG + 16 kHz IMA-ADPCM encrypted with ChaCha20-Poly1305)
  → On-Device Receiver Safety (embedded 8 MB FP16 nsfwjs MobileNetV2 ONNX on decoded RGB24 at ~2.5 Hz)
  → Foreground-Only Hue-Preserving Preprocessor (EMA + luminance curve + 3×3 unsharp)
  → Plug-in VideoRenderer (Braille / 1× ASCII / 2×–3× Kitty HD SF Mono ASCII; 256-color fallback)
  → ratatui Monochrome Console (synchronized output \x1b[?2026h/\x1b[?2026l)
```

### Key Modules
- **`src/main.rs`** — CLI (`--local`, `--audio-only`, `--demo`, `--login`, `--logout`, `--update`, `--list-cameras`, `--bench`, `--model-license`). Built-in `--update` verifies SHA-256 and atomically replaces the running executable.
- **`src/camera/macos.m`** — Native AVFoundation capture + Apple Vision segmentation. Prioritizes macOS default camera → Built-In → External → Continuity Camera, wraps setup in `beginConfiguration`/`commitConfiguration`, uses 10s first-frame timeout for macOS Tahoe spin-up, and uses `NSProcessInfo` (no `@available` / `___isPlatformVersionAtLeast` linker issues when targeting `MACOSX_DEPLOYMENT_TARGET=12.0`).
- **`src/camera/ffmpeg.rs`** — Linux V4L2 capture via `ffmpeg` (checks `/dev/video*` first, silences stderr so it never corrupts the TUI).
- **`src/audio.rs` + `src/audio_macos.m`** — Full-duplex 16 kHz mono IMA-ADPCM voice with a 40 ms jitter buffer (`PlaybackBuffer`).
  - **macOS:** Native CoreAudio `kAudioUnitSubType_VoiceProcessingIO` (`AudioToolbox`) for hardware AEC, noise suppression, AGC, 16 kHz SRC, live AirPods/headset hot-plugging (`AudioObjectAddPropertyListener`), and mic-denied detection.
  - **Linux / fallback:** `cpal` with boxcar anti-aliased downsampling, linear-interpolated upsampling, and a pure-Rust 512-tap **NLMS Acoustic Echo Canceller** with double-talk guard and residual echo suppression (>15 dB ERLE in unit tests).
- **`src/auth.rs`** — X OAuth 2.0 PKCE login (`~/.config/termegle/x_session.json`, `0600`). Supports browser loopback (`127.0.0.1`) with 60s single-use code exchange (`POST /auth/x/exchange`) AND headless/SSH paste-code flow (`port=0` via `termegle --login`). Auto-recovers if a 30-day session token expires.
- **`src/net.rs`** — WebSocket client, HMAC client attestation, **HQC-192 + ML-KEM-768** hybrid KEM, ChaCha20-Poly1305 AEAD, bounded JPEG decode (`≤ 384×216`), and report reasons.
- **`src/safety.rs`** — Background-thread `nsfwjs` MobileNetV2 ONNX classifier on real decoded RGB frames (`u` unhide, `n` next, `b` block, `r` report).
- **`src/render/`** — Plug-in `VideoRenderer`s (`braille.rs`, `ascii.rs`, `ascii_hd.rs`), `supports_truecolor()` + `rgb_to_ansi256()` for `Terminal.app`, dual Kitty image IDs (`i=1, 2`) for Split View HD, and `1×` cap on Braille display.
- **`src/ui/`** — Intro wave + non-Kitty terminal tip, every-launch 18+ clickwrap Terms (immediately opens X sign-in on accept), lobby (`PRESS 1 anyone  2 mutuals  3 mutuals²`), symmetric split-view titles (`STRANGER │ YOU`), `ConfirmBlock` / `ConfirmReport` (with text reason input) modals, and radio-tuning sweep animation on `n` / new match.

---

## 3. Server & Distribution (`worker/` + `web/`)

- **Cloudflare Worker (`worker/src/index.ts`):** Serves `/` (`web/index.html`), `/install.sh` (`web/install.sh`), `/dl/:asset` (R2 `termegle-releases`), `/health`, `/stats`, `/auth/x/*`, `/ws`, `/room/:room_id`, and `ADMIN_KEY`-gated `/admin/metrics` (all-time + daily downloads, unique users, peak online, matches, skips, blocks, reports), `/admin/reports`, and `/admin/ban`. Supports an instant server-side `SHUTDOWN_MESSAGE` kill switch that cleanly pauses or sunsets all endpoints and displays the notice inside existing CLI clients.
- **Durable Objects (`MatchmakerDO` + `RoomDO`):**
  - **Horizontal media scaling (`RoomDO`):** `MatchmakerDO("global-v1")` handles lightweight JSON signaling/matchmaking only; when two peers match, it mints short-lived HMAC `media_token`s and routes all `0x03` E2EE video/audio frames to an isolated per-call `RoomDO` (`ROOM.idFromName(roomId)`), scaling cleanly to thousands of concurrent calls. Older clients and standalone `termegle-server` fall back to `/ws` automatically.
  - **Unified cross-room matchmaking:** Single FIFO `waitingQueue`; matches any two peers whose filters (`mutuals`, `fof`, `global`) both accept the pair's relationship, prioritizing stricter waiting peers and closer ties.
  - **Scale hardening:** Scalar-only `PeerMeta` (<400 B, well under DO's 2,048 B `serializeAttachment` limit); LRU-bounded (`≤1,500`) in-memory `Map<userId, PeerGraph>` of `Set<string>`s for O(1) mutual/block checks and O(min(|A|,|B|)) mutual² checks, re-hydrated via `ctx.blockConcurrencyWhile` on hibernation wake-up and evicted on disconnect; split `graph:f:${userId}` / `graph:m:${userId}` DO storage keys (≤3,000 handles / <54 KB each, well under DO's 128 KB limit); `broadcastStats()` throttled to 2s; bounded `authHits` pruning; `setWebSocketAutoResponse("ping" → "pong")`; stale waiting-socket pruning.
  - **X OAuth 2.0:** Requests `tweet.read users.read follows.read`, trims credentials, supports both Confidential (Basic auth) and Native (PKCE-only) X apps, and supports headless `port=0` code display.
- **Installer (`web/install.sh`):** Downloads binary + `.sha256` from R2, verifies checksum, runs `--version` check, installs to `~/.local/bin/termegle`, and automatically symlinks into `/opt/homebrew/bin` or `/usr/local/bin` (or adds `~/.local/bin` to `~/.zshrc`/`~/.bashrc`) when not in `$PATH`.
- **CI Releases (`.github/workflows/release.yml`):** Builds `macos-arm64`, `macos-x86_64`, `linux-x86_64`, and `linux-arm64` with `Swatinem/rust-cache@v2` and `TERMEGLE_CLIENT_KEY`, tests via `scripts/package.sh`, uploads to R2, and updates `latest`.

---

## 4. Verification & Operational Notes

- **Unit tests:** 11 tests (`cargo test --offline`) covering PQ hybrid E2EE roundtrip & replay/tamper protection, ADPCM codec, jitter buffer prefill/decay, NLMS AEC (>15 dB ERLE), all renderers & HD resolutions, foreground tone curve, occlusion-holding auto-framer, ONNX portrait segmentation, ONNX NSFW classifier, and standalone server queues.
- **Worker secrets:** Always preserve `secret_text` bindings (`X_CLIENT_ID`, `X_CLIENT_SECRET`, `AUTH_SECRET`, `CLIENT_KEY`) on every Worker deploy. Never commit `.env.client` or account/zone IDs.

---

## 5. Next / Future Roadmap

1. **X API rate-limit resilience:** Monitor X Developer Portal read quota for `/following` & `/followers` under launch spikes (returning users' cached graphs are already protected against `429` overwrites).
2. **Optional zero-download web client:** A browser client on `termegle.com` using `getUserMedia()` + terminal-styled ASCII/Braille canvas could match directly with native CLI users in the same rooms.
3. **Sender-enforced resolution privacy:** Currently `publish_frame` already scales outgoing JPEGs by `res_scale` (`96×54`..`384×216`); adding a 1-byte resolution hint header would let the receiver match the sender's exact render granularity too.
