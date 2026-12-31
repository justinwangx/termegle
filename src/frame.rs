//! Packed RGB24 video frame, area-averaged resizing, and foreground-aware preprocessing.

use crate::config::preprocess as cfg;

/// Packed RGB24 frame (`data.len() == width * height * 3`).
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0; width * height * 3],
        }
    }

    pub fn ensure_size(&mut self, width: usize, height: usize) {
        self.width = width;
        self.height = height;
        let len = width * height * 3;
        if self.data.len() != len {
            self.data.resize(len, 0);
        }
    }

    #[inline]
    pub fn pixel(&self, x: usize, y: usize) -> (u8, u8, u8) {
        let i = (y * self.width + x) * 3;
        (self.data[i], self.data[i + 1], self.data[i + 2])
    }

    #[inline]
    pub fn luminance_at(&self, x: usize, y: usize) -> f32 {
        let (r, g, b) = self.pixel(x, y);
        (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0
    }

    /// Flips the frame horizontally in place (selfie mirror).
    pub fn mirror_horizontal(&mut self) {
        let row_bytes = self.width * 3;
        for y in 0..self.height {
            let row = &mut self.data[y * row_bytes..(y + 1) * row_bytes];
            let mut left = 0;
            let mut right = self.width.saturating_sub(1);
            while left < right {
                let li = left * 3;
                let ri = right * 3;
                row.swap(li, ri);
                row.swap(li + 1, ri + 1);
                row.swap(li + 2, ri + 2);
                left += 1;
                right -= 1;
            }
        }
    }

    /// Area-averaged box downscaler / resizer for crisp, anti-aliased sampling.
    pub fn resize_box_into(&self, dst: &mut Frame, dst_w: usize, dst_h: usize) {
        self.crop_resize_box_into(dst, 0, 0, self.width, self.height, dst_w, dst_h);
    }

    /// Crops `(x0, y0, crop_w, crop_h)` and area-averages into `dst (dst_w x dst_h)`.
    #[allow(clippy::too_many_arguments)]
    pub fn crop_resize_box_into(
        &self,
        dst: &mut Frame,
        x0: usize,
        y0: usize,
        crop_w: usize,
        crop_h: usize,
        dst_w: usize,
        dst_h: usize,
    ) {
        if dst_w == 0 || dst_h == 0 || self.width == 0 || self.height == 0 {
            return;
        }
        let sw = self.width;
        let sh = self.height;
        let cx0 = x0.min(sw - 1);
        let cy0 = y0.min(sh - 1);
        let cw = crop_w.max(1).min(sw - cx0);
        let ch = crop_h.max(1).min(sh - cy0);

        dst.ensure_size(dst_w, dst_h);
        let scale_x = cw as f32 / dst_w as f32;
        let scale_y = ch as f32 / dst_h as f32;

        for dy in 0..dst_h {
            let sy0 = (cy0 + (dy as f32 * scale_y) as usize).min(sh - 1);
            let sy1 = (cy0 + ((dy + 1) as f32 * scale_y) as usize)
                .max(sy0 + 1)
                .min(sh);
            for dx in 0..dst_w {
                let sx0 = (cx0 + (dx as f32 * scale_x) as usize).min(sw - 1);
                let sx1 = (cx0 + ((dx + 1) as f32 * scale_x) as usize)
                    .max(sx0 + 1)
                    .min(sw);

                let mut r_sum = 0u32;
                let mut g_sum = 0u32;
                let mut b_sum = 0u32;
                let mut count = 0u32;

                for sy in sy0..sy1 {
                    let row = sy * sw * 3;
                    for sx in sx0..sx1 {
                        let off = row + sx * 3;
                        r_sum += self.data[off] as u32;
                        g_sum += self.data[off + 1] as u32;
                        b_sum += self.data[off + 2] as u32;
                        count += 1;
                    }
                }

                let dst_off = (dy * dst_w + dx) * 3;
                dst.data[dst_off] = (r_sum / count) as u8;
                dst.data[dst_off + 1] = (g_sum / count) as u8;
                dst.data[dst_off + 2] = (b_sum / count) as u8;
            }
        }
    }
}

/// Real-time video preprocessor:
/// 1. Motion-adaptive temporal EMA (kills webcam sensor flicker without ghosting)
/// 2. Foreground-only smooth tone curve (keeps `#0a0c10` background dark & faces never black out)
/// 3. Lightweight 3x3 unsharp mask (crisps up eyes, glasses, and lips)
pub struct Preprocessor {
    prev: Vec<u8>,
    scratch: Vec<u8>,
    smooth_low: f32,
    smooth_high: f32,
    inited: bool,
}

impl Preprocessor {
    pub fn new() -> Self {
        Self {
            prev: Vec::new(),
            scratch: Vec::new(),
            smooth_low: 0.0,
            smooth_high: 255.0,
            inited: false,
        }
    }

    pub fn process(&mut self, frame: &mut Frame, temporal_denoise: bool) {
        let n = frame.data.len();
        if n == 0 {
            return;
        }

        // 1. Motion-adaptive temporal EMA
        if temporal_denoise {
            if self.prev.len() != n {
                self.prev.resize(n, 0);
                self.prev.copy_from_slice(&frame.data);
            } else {
                let retain = 256 - cfg::STILL_ALPHA_NUM;
                for (cur_px, prv_px) in frame.data.iter_mut().zip(self.prev.iter_mut()) {
                    let cur = *cur_px as i32;
                    let prv = *prv_px as i32;
                    let out = if (cur - prv).abs() > cfg::MOTION_THRESHOLD {
                        cur as u8
                    } else {
                        ((cur * cfg::STILL_ALPHA_NUM + prv * retain) >> 8) as u8
                    };
                    *cur_px = out;
                    *prv_px = out;
                }
            }
        } else if self.prev.len() == n {
            self.prev.copy_from_slice(&frame.data);
        }

        // 2. Foreground-only auto-exposure + non-crushing tone curve
        self.apply_tone_curve(frame);

        // 3. Lightweight 3x3 unsharp mask
        self.apply_sharpen(frame);
    }

    fn apply_tone_curve(&mut self, frame: &mut Frame) {
        let mut hist = [0u32; 256];
        let mut samples = 0u32;

        for chunk in frame.data.chunks_exact(6) {
            let lum =
                ((77 * chunk[0] as u32 + 150 * chunk[1] as u32 + 29 * chunk[2] as u32) >> 8)
                    as usize;
            if lum > cfg::BG_LUMA_CUTOFF {
                hist[lum] += 1;
                samples += 1;
            }
        }
        if samples < cfg::MIN_FG_SAMPLES {
            return;
        }

        let low_target = (samples * cfg::LOW_PERCENTILE) / 100;
        let high_target = (samples * cfg::HIGH_PERCENTILE) / 100;
        let mut acc = 0u32;
        let mut low = cfg::BG_LUMA_CUTOFF as f32;
        let mut high = 255.0f32;
        let mut found_low = false;

        for (i, &c) in hist.iter().enumerate() {
            acc += c;
            if !found_low && acc >= low_target {
                low = i as f32;
                found_low = true;
            }
            if acc >= high_target {
                high = i as f32;
                break;
            }
        }

        low = low.min(cfg::MAX_SHADOW_ANCHOR);
        if high - low < cfg::MIN_TONE_SPAN {
            high = (low + cfg::MIN_TONE_SPAN).min(255.0);
        }

        if !self.inited {
            self.smooth_low = low;
            self.smooth_high = high;
            self.inited = true;
        } else {
            self.smooth_low = self.smooth_low * cfg::SMOOTH_DECAY + low * cfg::SMOOTH_GAIN;
            self.smooth_high = self.smooth_high * cfg::SMOOTH_DECAY + high * cfg::SMOOTH_GAIN;
        }

        let span = (self.smooth_high - self.smooth_low).max(1.0);
        // Apply a smooth, hue-preserving luminance scale per pixel (never per-channel LUT,
        // which causes color shifts and neon fringes near dark shadows).
        for px in frame.data.chunks_exact_mut(3) {
            let (r, g, b) = (px[0] as f32, px[1] as f32, px[2] as f32);
            let lum = 0.299 * r + 0.587 * g + 0.114 * b;
            if lum <= cfg::LUT_BG_PRESERVE as f32 {
                continue;
            }
            let v = ((lum - self.smooth_low) / span).clamp(0.0, 1.0);
            let target_lum = (v.powf(cfg::TONE_GAMMA) * 245.0).max(lum);
            // Smoothly ramp gain in just above the `#0a0c10` background so there is zero edge fringe
            let fg_blend = ((lum - cfg::LUT_BG_PRESERVE as f32) / 16.0).clamp(0.0, 1.0);
            let raw_gain = (target_lum / lum).clamp(1.0, cfg::MAX_LUMA_GAIN);
            // Cap gain so the brightest channel never clips & shifts hue
            let max_ch = r.max(g).max(b).max(1.0);
            let safe_gain = raw_gain.min(252.0 / max_ch);
            let gain = 1.0 + (safe_gain - 1.0) * fg_blend;
            px[0] = (r * gain).round().min(255.0) as u8;
            px[1] = (g * gain).round().min(255.0) as u8;
            px[2] = (b * gain).round().min(255.0) as u8;
        }
    }

    fn apply_sharpen(&mut self, frame: &mut Frame) {
        if frame.width < 3 || frame.height < 3 {
            return;
        }
        let n = frame.data.len();
        self.scratch.resize(n, 0);
        self.scratch.copy_from_slice(&frame.data);

        let stride = frame.width * 3;
        for y in 1..frame.height - 1 {
            let row = y * stride;
            for x in 1..frame.width - 1 {
                let i = row + x * 3;
                for c in 0..3 {
                    let center = self.scratch[i + c] as i32;
                    let blur = (self.scratch[i - stride + c] as i32
                        + self.scratch[i + stride + c] as i32
                        + self.scratch[i - 3 + c] as i32
                        + self.scratch[i + 3 + c] as i32)
                        >> 2;
                    let sharp = center + (((center - blur) * cfg::SHARPEN_NUM) >> 8);
                    frame.data[i + c] = sharp.clamp(0, 255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_tone_curve_preserves_dark_bg_and_lifts_shadows() {
        let mut frame = Frame::new(100, 10);
        for (i, px) in frame.data.chunks_exact_mut(3).enumerate() {
            px.copy_from_slice(match i % 100 {
                0..=69 => &[10, 12, 16],
                70..=84 => &[40, 34, 30],
                _ => &[185, 140, 115],
            });
        }
        Preprocessor::new().process(&mut frame, true);
        assert!(frame.luminance_at(30, 5) < 0.06, "background stays dark");
        assert!(frame.luminance_at(75, 5) > 0.14, "shadows never black out");
        assert!(frame.luminance_at(92, 5) > 0.65, "highlights stay crisp");
    }
}
