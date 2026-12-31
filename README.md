# Termegle

ASCII & Braille video and voice chat in the terminal.

## Install & Update

```sh
curl -fsSL https://termegle.com/install.sh | sh && termegle
```

Update an existing installation in place:

```sh
termegle --update
```

Or build from source (offline preview, development, or self-hosting):

```sh
cargo build --release --bin termegle
./target/release/termegle --local        # offline camera preview
./target/release/termegle --local --demo # synthetic portrait preview
./target/release/termegle --audio-only   # join without a webcam
```

## Controls

| Key | Action |
|---|---|
| `1` | Join random room |
| `2` | Join X mutuals room |
| `3` | Join mutuals of mutuals (`mutuals²`) |
| `n` | Next match |
| `b` | Block peer (never match again) |
| `r` | Report peer (block + flag) |
| `l` | Leave room |
| `v` | Cycle view (`split` / `full` / `self`, defaults to `split`) |
| `s` | Toggle style (`braille` / `ascii`) |
| `c` | Toggle color (`color` / `b/w`) |
| `-` / `+` | Dial resolution (`xs` .. `3×` HD on Ghostty/Kitty/WezTerm) |
| `m` | Mute / unmute microphone |
| `f` | Flip selfie mirror |
| `?` | Controls overlay |
| `q` | Quit |

## Security & Privacy

- **Post-Quantum Hybrid End-to-End Encrypted media**: Zero elliptic curves — ephemeral **HQC-192** (code-based, NIST FIPS 207) + **ML-KEM-768** (lattice-based, NIST FIPS 203) key exchange combined via SHA-256 into directional **ChaCha20-Poly1305** AEAD keys with monotonic anti-replay counters on every video and voice packet. The relay server only forwards opaque ciphertext.
- **Zero IP leaks & no inbound ports**: Single outbound TLS WebSocket (`wss://`); no P2P UDP sockets or firewall prompts.
- **Mandatory X OAuth 2.0 PKCE**: One-time code exchange keeps session tokens out of browser history.
- **On-device safety**: Bundled MIT-licensed `nsfwjs` MobileNetV2 ONNX classifier scores decoded RGB frames locally on the receiver (~2.5 Hz) and veils explicit video without breaking E2EE.
- **Bounded decoding**: Incoming JPEGs are header-validated and capped at `384×216`.

## Architecture

```
src/
├── main.rs            # CLI parsing (clap) & benchmark entrypoint
├── config.rs          # Central named constants
├── frame.rs           # RGB24 Frame, area-averaged resize, hue-preserving Preprocessor
├── camera/            # Native macOS AVFoundation/Vision, Linux FFmpeg/V4L2, DemoSource
├── portrait.rs        # On-device dark-canvas segmentation & smooth auto-framing
├── safety.rs          # Background on-device NSFW classifier (tract-onnx)
├── render/
│   ├── mod.rs         # Plug-in VideoRenderer trait & registry
│   ├── braille.rs     # 2×4 sub-pixel Unicode Braille dots (default)
│   ├── ascii.rs       # 1× native text ASCII (delegates to ascii_hd at 2×/3×)
│   └── ascii_hd.rs    # 2×/3× high-density SF Mono ASCII via Kitty Graphics
├── audio.rs           # 16 kHz wideband voice (macOS CoreAudio VoiceProcessingIO / Linux CPAL + NLMS AEC)
├── audio_macos.m      # Native macOS CoreAudio AEC, noise suppression, AGC & headset hot-plug
├── auth.rs            # X OAuth 2.0 PKCE loopback & headless/SSH login
├── net.rs             # Outbound PQ-E2EE binary WSS transport, RoomDO media relay & matchmaking
├── ui/                # Monochrome ratatui console, intro, terms, modals
└── bin/server.rs      # Minimal self-hostable Axum matchmaking & relay server
worker/                # Cloudflare Worker + MatchmakerDO + per-call RoomDO media relay
web/                   # Minimal landing page & SHA-256 verified install.sh
docs/                  # Architecture summary & release/deployment guide
```

## License

MIT — see [LICENSE](LICENSE). 

The bundled ONNX model licenses are in `models/` and available via `termegle --model-license`.
