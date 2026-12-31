//! Central configuration constants for Termegle.
//!
//! Every tunable threshold, resolution, codec parameter, and UI color lives here
//! so the rest of the codebase reads cleanly without scattered magic numbers.

/// Camera capture defaults.
pub mod capture {
    pub const WIDTH: usize = 640;
    pub const HEIGHT: usize = 360;
    pub const DEFAULT_FPS: u32 = 30;
    pub const MIN_FPS: u32 = 5;
    pub const MAX_FPS: u32 = 60;
}

/// Frame preprocessing (temporal denoise, foreground tone curve, unsharp mask).
pub mod preprocess {
    /// Per-channel delta above which temporal EMA snaps immediately (avoids motion ghosting).
    pub const MOTION_THRESHOLD: i32 = 22;
    /// Blend weight (out of 256) for new frame when pixel is stationary (`166/256 ≈ 65%`).
    pub const STILL_ALPHA_NUM: i32 = 166;
    /// Luminance below this value is treated as `#0a0c10` segmented background.
    pub const BG_LUMA_CUTOFF: usize = 18;
    /// Output value below which the LUT preserves pure segmented background.
    pub const LUT_BG_PRESERVE: usize = 16;
    /// Foreground histogram percentiles for smooth auto-exposure.
    pub const LOW_PERCENTILE: u32 = 5;
    pub const HIGH_PERCENTILE: u32 = 98;
    pub const MIN_FG_SAMPLES: u32 = 32;
    /// Soft floor & minimum dynamic span for foreground tone mapping.
    pub const MAX_SHADOW_ANCHOR: f32 = 16.0;
    pub const MIN_TONE_SPAN: f32 = 64.0;
    pub const SMOOTH_DECAY: f32 = 0.85;
    pub const SMOOTH_GAIN: f32 = 0.15;
    /// Gentle hue-preserving foreground tone curve (natural exposure, zero channel-clipping).
    pub const TONE_GAMMA: f32 = 0.90;
    pub const MAX_LUMA_GAIN: f32 = 1.65;
    /// 3x3 unsharp mask strength numerator (out of 256; `64/256 = 0.25`).
    pub const SHARPEN_NUM: i32 = 64;
}

/// Portrait segmentation & gentle head-and-shoulders auto-framing.
pub mod portrait {
    /// Matte alpha ramp bounds: crushes background bleed while keeping soft silhouette edges.
    pub const MATTE_LO: f32 = 0.46;
    pub const MATTE_HI: f32 = 0.84;
    pub const ALPHA_ZERO_FLOOR: f32 = 0.03;
    pub const ALPHA_OPAQUE_CEIL: f32 = 0.985;

    /// ONNX fallback post-processing (connected-component filter + Guided Filter).
    pub const CC_FG_THRESH: f32 = 0.52;
    pub const CC_DILATE_RADIUS: usize = 3;
    pub const GUIDED_RADIUS: usize = 4;
    pub const GUIDED_EPS: f32 = 0.0025;
    pub const MASK_MOTION_THRESH: f32 = 0.25;
    pub const MASK_FAST_ALPHA: f32 = 0.88;
    pub const MASK_STILL_ALPHA: f32 = 0.56;

    /// Smooth head-and-shoulders auto-framing.
    pub const TARGET_HEAD_FRACTION: f32 = 0.42;
    pub const MIN_CROP_SCALE: f32 = 0.58;
    pub const MAX_CROP_SCALE: f32 = 0.94;
    pub const FULL_FRAME_SNAP: f32 = 0.96;
    pub const HEADROOM_FRACTION: f32 = 0.10;
    pub const TRACK_DEADZONE: f32 = 0.012;
    pub const TRACK_FAST_THRESH: f32 = 0.10;
    pub const TRACK_FAST_GAIN: f32 = 0.40;
    pub const TRACK_SMOOTH_GAIN: f32 = 0.16;
    pub const OCCLUSION_HOLD_FRAMES: u32 = 12;
    pub const OCCLUSION_RELEASE_FRAMES: u32 = 20;
    pub const OCCLUSION_DROP_FRAMES: u32 = 32;
}

/// Terminal video rendering (ASCII & Braille on pure black canvas).
pub mod render {
    /// Explicit pure-black canvas so Ghostty (dark) and iTerm2 (light) look identical.
    pub const CANVAS_BG: (u8, u8, u8) = (0, 0, 0);

    /// Crisp 10-step monotonic ASCII ramp (avoids the dark punctuation dead-zone).
    pub const ASCII_RAMP: &[u8] = b" .:-=+*#%@";
    /// Luminance below this renders as clean empty canvas space.
    pub const ASCII_BG_THRESH: f32 = 0.06;
    /// 5x5 local mean radius & gain to keep eyes/brows/lips crisp with natural skin tones.
    pub const ASCII_LOCAL_RADIUS: usize = 2;
    pub const ASCII_LOCAL_GAIN: f32 = 0.22;
    /// Gentle hue-preserving foreground lift (avoids radioactive saturation & channel clipping).
    pub const ASCII_FG_LIFT_FLOOR: f32 = 0.22;
    pub const ASCII_FG_MAX_GAIN: f32 = 1.35;

    /// Braille 2x4 sub-pixel adaptive thresholding.
    pub const BRAILLE_CONTRAST_THRESH: f32 = 0.14;
    pub const BRAILLE_GLOBAL_THRESH: f32 = 0.22;
    pub const BRAILLE_DITHER_SCALE: f32 = 0.34;
    pub const BRAILLE_MIN_CELL_LUMA: f32 = 0.08;
}

/// Network transport & matchmaking defaults.
pub mod net {
    pub const DEFAULT_SERVER_URL: &str = "wss://termegle.com/ws";
    pub const PROTOCOL_VERSION: u32 = 3;
    pub const SEND_WIDTH: usize = 384;
    pub const SEND_HEIGHT: usize = 216;
    pub const MAX_RECV_WIDTH: usize = 384;
    pub const MAX_RECV_HEIGHT: usize = 216;
    pub const JPEG_QUALITY: u8 = 62;
    pub const MAX_VIDEO_FPS: u32 = 20;
    pub const FRAME_TYPE_VIDEO: u8 = 0x01;
    pub const FRAME_TYPE_AUDIO: u8 = 0x02;
    pub const FRAME_TYPE_ENCRYPTED: u8 = 0x03;
}

/// Full-duplex wideband voice audio (16 kHz mono IMA-ADPCM).
pub mod audio {
    pub const SAMPLE_RATE: u32 = 16_000;
    pub const FRAME_SAMPLES: usize = 320; // 20 ms
    pub const JITTER_PREFILL_SAMPLES: usize = 640; // 40 ms jitter buffer prefill
    pub const MAX_PLAYBACK_BUFFER_SAMPLES: usize = 3_200; // 200 ms jitter cap
}

/// On-device receiver NSFW safety classifier (`nsfwjs` MobileNetV2).
pub mod safety {
    pub const INPUT_SIZE: usize = 224;
    pub const CHECK_INTERVAL_MS: u64 = 400;
    /// Explicit (`porn + hentai`) threshold requiring `CONFIRM_HITS` consecutive frames.
    pub const CONFIRM_THRESHOLD: f32 = 0.78;
    pub const CONFIRM_HITS: u8 = 2;
    /// Single-frame explicit threshold for immediate veiling.
    pub const INSTANT_THRESHOLD: f32 = 0.94;
}

/// Minimalist monochrome TUI theme with a single digital-green accent.
pub mod theme {
    pub const CANVAS_BG: (u8, u8, u8) = (0, 0, 0);
    pub const BORDER_FG: (u8, u8, u8) = (46, 46, 46);
    pub const TEXT_PRIMARY: (u8, u8, u8) = (255, 255, 255);
    pub const TEXT_MUTED: (u8, u8, u8) = (115, 115, 115);
    pub const ACCENT_GREEN: (u8, u8, u8) = (0, 225, 0);
    pub const ACCENT_ALERT: (u8, u8, u8) = (255, 59, 48);

    pub const SPINNER: &[char] = &['|', '/', '-', '\\'];
    pub const TOAST_DURATION_MS: u64 = 1_400;
}
