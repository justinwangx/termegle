//! High-density (2x / 3x) ASCII plugin via Kitty Graphics Protocol (Ghostty, Kitty, WezTerm).
//!
//! Pre-rasterizes real anti-aliased `SF Mono` (with Linux & bitmap fallbacks) into a `6x12`
//! alpha atlas at startup, then composites 2x/3x-denser TrueColor ASCII directly inside the
//! `ratatui` video viewport so borders, titles, and modals stay at normal readable font size.

use std::fmt::Write as _;
use std::io::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use fontdue::{Font, FontSettings};

use crate::config::render as cfg;
use crate::frame::Frame;
use crate::render::{RenderContext, VideoRenderer, apply_palette};

/// Cell dimensions in pixels (exact 1:2 terminal aspect ratio).
const CELL_W: usize = 6;
const CELL_H: usize = 12;
const CELL_PIXELS: usize = CELL_W * CELL_H;
const CHUNK_SIZE: usize = 4096;

const FONT_CANDIDATES: &[&str] = &[
    "/System/Library/Fonts/SFNSMono.ttf",
    "/System/Library/Fonts/Supplemental/Andale Mono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
];

/// Fallback 4x8 bitmaps for ` .:-=+*#%@` if no system monospace font is found.
const FALLBACK_BITMAPS: [[u8; 8]; 10] = [
    [0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0], // ' '
    [0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x6, 0x6], // '.'
    [0x0, 0x0, 0x6, 0x6, 0x0, 0x6, 0x6, 0x0], // ':'
    [0x0, 0x0, 0x0, 0xF, 0xF, 0x0, 0x0, 0x0], // '-'
    [0x0, 0x0, 0xF, 0x0, 0x0, 0xF, 0x0, 0x0], // '='
    [0x0, 0x6, 0x6, 0xF, 0xF, 0x6, 0x6, 0x0], // '+'
    [0x0, 0x9, 0x6, 0xF, 0x6, 0x9, 0x0, 0x0], // '*'
    [0x5, 0xF, 0x5, 0x5, 0xF, 0x5, 0x0, 0x0], // '#'
    [0xD, 0xD, 0x2, 0x4, 0x8, 0xB, 0xB, 0x0], // '%'
    [0x6, 0x9, 0xB, 0xB, 0xB, 0x8, 0x6, 0x0], // '@'
];

/// Returns true if the current terminal supports Kitty Graphics Protocol.
pub fn supports_kitty_graphics() -> bool {
    // Multiplexers (tmux / GNU screen) swallow or garble raw Kitty APC sequences.
    if std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some() {
        return false;
    }
    let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
    let prog = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_lowercase();
    term.contains("kitty")
        || term.contains("ghostty")
        || prog.contains("ghostty")
        || prog.contains("kitty")
        || prog.contains("wezterm")
        || std::env::var("KITTY_WINDOW_ID").is_ok()
}

/// Emits the escape sequences that delete our Kitty graphics images (`id=1` and `id=2`).
pub fn delete_kitty_image(out: &mut String) {
    out.push_str("\x1b_Ga=d,d=i,i=1,q=2\x1b\\\x1b_Ga=d,d=i,i=2,q=2\x1b\\");
}

/// Pre-rasterizes `cfg::ASCII_RAMP` into `CELL_W x CELL_H` anti-aliased alpha masks using SF Mono.
fn build_glyph_atlas() -> Vec<[u8; CELL_PIXELS]> {
    let font = FONT_CANDIDATES.iter().find_map(|path| {
        let bytes = std::fs::read(path).ok()?;
        Font::from_bytes(bytes, FontSettings::default()).ok()
    });

    if let Some(font) = font {
        let px_size = CELL_H as f32 * 0.88;
        let baseline = (CELL_H as f32 * 0.78).round() as i32;
        return cfg::ASCII_RAMP
            .iter()
            .map(|&ch| {
                let mut cell = [0u8; CELL_PIXELS];
                if ch == b' ' {
                    return cell;
                }
                let (m, bmp) = font.rasterize(ch as char, px_size);
                let x_off = ((CELL_W as i32 - m.width as i32) / 2).max(0);
                let y_off = baseline - m.height as i32 - m.ymin;
                for gy in 0..m.height {
                    let dy = y_off + gy as i32;
                    if dy < 0 || dy >= CELL_H as i32 {
                        continue;
                    }
                    for gx in 0..m.width {
                        let dx = x_off + gx as i32;
                        if dx < 0 || dx >= CELL_W as i32 {
                            continue;
                        }
                        cell[dy as usize * CELL_W + dx as usize] = bmp[gy * m.width + gx];
                    }
                }
                cell
            })
            .collect();
    }

    // Fallback crisp bitmap atlas if no system monospace font exists
    FALLBACK_BITMAPS
        .iter()
        .map(|bits_rows| {
            let mut cell = [0u8; CELL_PIXELS];
            for (gy, &bits) in bits_rows.iter().enumerate() {
                for gx in 0..4 {
                    if (bits & (1 << (3 - gx))) != 0 {
                        cell[(gy + 2) * CELL_W + (gx + 1)] = 255;
                    }
                }
            }
            cell
        })
        .collect()
}

pub struct AsciiHdRenderer {
    atlas: Vec<[u8; CELL_PIXELS]>,
    scaled: Frame,
    luma: Vec<f32>,
    tmp: Vec<f32>,
    local_mean: Vec<f32>,
    pixels: Vec<u8>,
    compressed: Vec<u8>,
    b64: String,
}

impl AsciiHdRenderer {
    pub fn new() -> Self {
        Self {
            atlas: build_glyph_atlas(),
            scaled: Frame::new(0, 0),
            luma: Vec::new(),
            tmp: Vec::new(),
            local_mean: Vec::new(),
            pixels: Vec::new(),
            compressed: Vec::new(),
            b64: String::new(),
        }
    }
}

impl VideoRenderer for AsciiHdRenderer {
    fn id(&self) -> &'static str {
        "ascii_hd"
    }

    fn uses_kitty_graphics(&self, _ctx: RenderContext) -> bool {
        true
    }

    fn render(&mut self, frame: &Frame, ctx: RenderContext, out: &mut String) -> (usize, usize) {
        let density = ctx.resolution.hd_density().unwrap_or(2);
        let cols = (ctx.cols * density).min(360);
        let rows = (ctx.rows * density).min(120);
        if cols == 0 || rows == 0 {
            return (0, 0);
        }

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
            cfg::ASCII_LOCAL_RADIUS * density,
        );

        let img_w = cols * CELL_W;
        let img_h = rows * CELL_H;
        self.pixels.resize(img_w * img_h * 3, 0);
        self.pixels.fill(0); // Pure `#000000` canvas

        let max_idx = self.atlas.len() - 1;
        for r in 0..rows {
            let row = r * cols;
            let py_base = r * CELL_H;
            for c in 0..cols {
                let idx = row + c;
                let lum = self.luma[idx];
                if lum < cfg::ASCII_BG_THRESH {
                    continue;
                }

                let detail = lum - self.local_mean[idx];
                let eff_lum = (lum + detail * cfg::ASCII_LOCAL_GAIN).clamp(0.0, 1.0);
                let glyph_idx =
                    (1 + ((eff_lum * (max_idx - 1) as f32).round() as usize)).min(max_idx);

                let (pr, pg, pb) = self.scaled.pixel(c, r);
                let target_lum = (cfg::ASCII_FG_LIFT_FLOOR
                    + (1.0 - cfg::ASCII_FG_LIFT_FLOOR) * eff_lum)
                    .clamp(cfg::ASCII_FG_LIFT_FLOOR, 1.0);
                let max_ch = pr.max(pg).max(pb).max(1) as f32;
                let gain = (target_lum / lum.max(cfg::ASCII_BG_THRESH))
                    .clamp(1.0, cfg::ASCII_FG_MAX_GAIN)
                    .min(252.0 / max_ch);
                let (fr, fg, fb) = apply_palette(
                    (pr as f32 * gain).round().min(255.0) as u8,
                    (pg as f32 * gain).round().min(255.0) as u8,
                    (pb as f32 * gain).round().min(255.0) as u8,
                    ctx.palette,
                );

                let glyph = &self.atlas[glyph_idx];
                let px_base = c * CELL_W;
                for gy in 0..CELL_H {
                    let g_row = gy * CELL_W;
                    let dst_row = (py_base + gy) * img_w * 3;
                    for gx in 0..CELL_W {
                        let a = glyph[g_row + gx] as u16;
                        if a == 0 {
                            continue;
                        }
                        let off = dst_row + (px_base + gx) * 3;
                        self.pixels[off] = ((fr as u16 * a) >> 8) as u8;
                        self.pixels[off + 1] = ((fg as u16 * a) >> 8) as u8;
                        self.pixels[off + 2] = ((fb as u16 * a) >> 8) as u8;
                    }
                }
            }
        }

        self.compressed.clear();
        let mut encoder = ZlibEncoder::new(&mut self.compressed, Compression::fast());
        let _ = encoder.write_all(&self.pixels);
        let _ = encoder.finish();

        self.b64.clear();
        B64.encode_string(&self.compressed, &mut self.b64);

        let _ = write!(out, "\x1b[{};{}H", ctx.off_row + 1, ctx.off_col + 1);

        let bytes = self.b64.as_bytes();
        let mut offset = 0;
        let mut first = true;
        while offset < bytes.len() {
            let end = (offset + CHUNK_SIZE).min(bytes.len());
            let more = if end < bytes.len() { 1 } else { 0 };
            let chunk = &self.b64[offset..end];
            if first {
                let _ = write!(
                    out,
                    "\x1b_Ga=T,i={},f=24,o=z,z=-1,s={img_w},v={img_h},c={},r={},C=1,q=2,m={more};{chunk}\x1b\\",
                    ctx.image_id, ctx.cols, ctx.rows
                );
                first = false;
            } else {
                let _ = write!(out, "\x1b_Gm={more},q=2;{chunk}\x1b\\");
            }
            offset = end;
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
