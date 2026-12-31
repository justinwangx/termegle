//! Crisp 2x4 sub-pixel Unicode Braille (`⠀`..`⣿`) plugin on pure dark `#0a0c10` canvas
//! with local-contrast midpoint thresholding so facial features pop.

use std::fmt::Write as _;

use crate::config::render as cfg;
use crate::frame::Frame;
use crate::render::{RenderContext, VideoRenderer, apply_palette, push_bg, push_fg};

const BRAILLE_BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];

pub struct BrailleRenderer {
    scaled: Frame,
}

impl BrailleRenderer {
    pub fn new() -> Self {
        Self {
            scaled: Frame::new(0, 0),
        }
    }
}

impl VideoRenderer for BrailleRenderer {
    fn id(&self) -> &'static str {
        "braille"
    }

    fn render(&mut self, frame: &Frame, ctx: RenderContext, out: &mut String) -> (usize, usize) {
        let (cols, rows) = (ctx.cols, ctx.rows);
        frame.resize_box_into(&mut self.scaled, cols * 2, rows * 4);

        let mut last_fg: Option<(u8, u8, u8)> = None;

        for r in 0..rows {
            let _ = write!(out, "\x1b[{};{}H", ctx.off_row + r + 1, ctx.off_col + 1);
            push_bg(out, cfg::CANVAS_BG);
            let sy = r * 4;

            for c in 0..cols {
                let sx = c * 2;
                let mut lums = [0.0f32; 8];
                let mut lum_sum = 0.0f32;
                let mut lum_min = 1.0f32;
                let mut lum_max = 0.0f32;
                let (mut r_sum, mut g_sum, mut b_sum) = (0u32, 0u32, 0u32);

                let mut k = 0;
                for dy in 0..4 {
                    for dx in 0..2 {
                        let (pr, pg, pb) = self.scaled.pixel(sx + dx, sy + dy);
                        let lum =
                            (0.299 * pr as f32 + 0.587 * pg as f32 + 0.114 * pb as f32) / 255.0;
                        lums[k] = lum;
                        lum_sum += lum;
                        lum_min = lum_min.min(lum);
                        lum_max = lum_max.max(lum);
                        r_sum += pr as u32;
                        g_sum += pg as u32;
                        b_sum += pb as u32;
                        k += 1;
                    }
                }

                let contrast = lum_max - lum_min;
                let local_mid = (lum_min + lum_max) * 0.5;

                let mut mask = 0u8;
                let mut k = 0;
                for dy in 0..4 {
                    for dx in 0..2 {
                        let lum = lums[k];
                        let on = if contrast > cfg::BRAILLE_CONTRAST_THRESH {
                            lum >= local_mid
                        } else {
                            let dither =
                                (((dy * 2 + dx) * 3) % 8) as f32 / 8.0 * cfg::BRAILLE_DITHER_SCALE;
                            lum > cfg::BRAILLE_GLOBAL_THRESH + dither
                        };
                        if on {
                            mask |= BRAILLE_BITS[dy][dx];
                        }
                        k += 1;
                    }
                }

                if mask == 0 || lum_sum < cfg::BRAILLE_MIN_CELL_LUMA {
                    out.push(' ');
                } else {
                    let ch = char::from_u32(0x2800 + mask as u32).unwrap_or(' ');
                    let fg = apply_palette(
                        (r_sum / 8) as u8,
                        (g_sum / 8) as u8,
                        (b_sum / 8) as u8,
                        ctx.palette,
                    );
                    if last_fg != Some(fg) {
                        push_fg(out, fg);
                        last_fg = Some(fg);
                    }
                    out.push(ch);
                }
            }
            out.push_str("\x1b[0m");
            last_fg = None;
        }
        (cols, rows)
    }
}
