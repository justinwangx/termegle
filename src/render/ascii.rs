//! Pure black-canvas TrueColor ASCII plugin with gentle local-contrast eye clarity,
//! foreground luminance normalization, and automatic 2x/3x HD delegation via [`AsciiHdRenderer`].

use std::fmt::Write as _;

use crate::config::render as cfg;
use crate::frame::Frame;
use crate::render::ascii_hd::AsciiHdRenderer;
use crate::render::{RenderContext, VideoRenderer, apply_palette, push_bg, push_fg};

pub struct AsciiRenderer {
    scaled: Frame,
    luma: Vec<f32>,
    tmp: Vec<f32>,
    local_mean: Vec<f32>,
    hd: AsciiHdRenderer,
}

impl AsciiRenderer {
    pub fn new() -> Self {
        Self {
            scaled: Frame::new(0, 0),
            luma: Vec::new(),
            tmp: Vec::new(),
            local_mean: Vec::new(),
            hd: AsciiHdRenderer::new(),
        }
    }
}

impl VideoRenderer for AsciiRenderer {
    fn id(&self) -> &'static str {
        "ascii"
    }

    fn uses_kitty_graphics(&self, ctx: RenderContext) -> bool {
        ctx.kitty_supported && ctx.resolution.hd_density().is_some()
    }

    fn render(&mut self, frame: &Frame, ctx: RenderContext, out: &mut String) -> (usize, usize) {
        if self.uses_kitty_graphics(ctx) {
            return self.hd.render(frame, ctx, out);
        }

        let (cols, rows) = (ctx.cols, ctx.rows);
        frame.resize_box_into(&mut self.scaled, cols, rows);

        let n = cols * rows;
        self.luma.resize(n, 0.0);
        self.tmp.resize(n, 0.0);
        self.local_mean.resize(n, 0.0);

        for r in 0..rows {
            let row = r * cols;
            for c in 0..cols {
                self.luma[row + c] = self.scaled.luminance_at(c, r);
            }
        }

        box_mean(
            &self.luma,
            &mut self.local_mean,
            &mut self.tmp,
            cols,
            rows,
            cfg::ASCII_LOCAL_RADIUS,
        );

        let mut last_fg: Option<(u8, u8, u8)> = None;
        let max_idx = cfg::ASCII_RAMP.len() - 1;

        for r in 0..rows {
            let _ = write!(out, "\x1b[{};{}H", ctx.off_row + r + 1, ctx.off_col + 1);
            push_bg(out, cfg::CANVAS_BG);
            let row = r * cols;

            for c in 0..cols {
                let idx = row + c;
                let lum = self.luma[idx];
                if lum < cfg::ASCII_BG_THRESH {
                    out.push(' ');
                    continue;
                }

                let detail = lum - self.local_mean[idx];
                let eff_lum = (lum + detail * cfg::ASCII_LOCAL_GAIN).clamp(0.0, 1.0);
                let ramp_idx =
                    (1 + ((eff_lum * (max_idx - 1) as f32).round() as usize)).min(max_idx);
                let ch = cfg::ASCII_RAMP[ramp_idx] as char;

                let (pr, pg, pb) = self.scaled.pixel(c, r);
                let target_lum = (cfg::ASCII_FG_LIFT_FLOOR
                    + (1.0 - cfg::ASCII_FG_LIFT_FLOOR) * eff_lum)
                    .clamp(cfg::ASCII_FG_LIFT_FLOOR, 1.0);
                let max_ch = pr.max(pg).max(pb).max(1) as f32;
                let gain = (target_lum / lum.max(cfg::ASCII_BG_THRESH))
                    .clamp(1.0, cfg::ASCII_FG_MAX_GAIN)
                    .min(252.0 / max_ch);
                let fg = apply_palette(
                    (pr as f32 * gain).round().min(255.0) as u8,
                    (pg as f32 * gain).round().min(255.0) as u8,
                    (pb as f32 * gain).round().min(255.0) as u8,
                    ctx.palette,
                );

                if last_fg != Some(fg) {
                    push_fg(out, fg);
                    last_fg = Some(fg);
                }
                out.push(ch);
            }
            out.push_str("\x1b[0m");
            last_fg = None;
        }
        (cols, rows)
    }
}

fn box_mean(src: &[f32], dst: &mut [f32], tmp: &mut [f32], w: usize, h: usize, r: usize) {
    for y in 0..h {
        let row = y * w;
        let init_end = r.min(w - 1);
        let mut sum: f32 = (0..=init_end).map(|x| src[row + x]).sum();
        let mut count = (init_end + 1) as f32;
        tmp[row] = sum / count;
        for x in 1..w {
            if x + r < w {
                sum += src[row + x + r];
                count += 1.0;
            }
            if x > r {
                sum -= src[row + x - r - 1];
                count -= 1.0;
            }
            tmp[row + x] = sum / count;
        }
    }
    for x in 0..w {
        let init_end = r.min(h - 1);
        let mut sum: f32 = (0..=init_end).map(|y| tmp[y * w + x]).sum();
        let mut count = (init_end + 1) as f32;
        dst[x] = sum / count;
        for y in 1..h {
            if y + r < h {
                sum += tmp[(y + r) * w + x];
                count += 1.0;
            }
            if y > r {
                sum -= tmp[(y - r - 1) * w + x];
                count -= 1.0;
            }
            dst[y * w + x] = sum / count;
        }
    }
}
