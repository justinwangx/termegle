//! Plug-in terminal video rendering system.
//!
//! To contribute a new renderer:
//! 1. Create `src/render/<name>.rs` implementing [`VideoRenderer`].
//! 2. Register it in [`Renderer::with_kitty`] below.

pub mod ascii;
pub mod ascii_hd;
pub mod braille;

use std::fmt::Write as _;
use std::sync::OnceLock;

use crate::config::render::CANVAS_BG;
use crate::frame::Frame;

/// Detects whether the current terminal supports 24-bit TrueColor (`\x1b[38;2;R;G;Bm`).
///
/// macOS `Terminal.app` (`Apple_Terminal`) does NOT support 24-bit SGR and misinterprets RGB
/// bytes as legacy ANSI background codes (41–47), causing rainbow horizontal banding.
pub fn supports_truecolor() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let term_prog = std::env::var("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if term_prog == "apple_terminal" {
            return false;
        }
        let colorterm = std::env::var("COLORTERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if colorterm.contains("truecolor") || colorterm.contains("24bit") {
            return true;
        }
        if std::env::var_os("KITTY_WINDOW_ID").is_some()
            || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
            || std::env::var_os("WT_SESSION").is_some()
        {
            return true;
        }
        matches!(
            term_prog.as_str(),
            "ghostty"
                | "iterm.app"
                | "wezterm"
                | "vscode"
                | "warpterminal"
                | "hyper"
                | "alacritty"
                | "rio"
                | "tabby"
        )
    })
}

/// Maps 24-bit RGB to the closest xterm 256-color palette index (pure black = 16, grayscale ramp = 232..=255).
#[inline]
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    if max - min < 10 {
        let gray = ((r as u16 + g as u16 + b as u16) / 3) as u8;
        if gray < 8 {
            return 16; // pure black
        }
        if gray > 243 {
            return 231; // pure white
        }
        return 232 + (((gray as u16 - 8) * 24) / 240).min(23) as u8;
    }
    let ri = ((r as u16 * 5 + 127) / 255) as u8;
    let gi = ((g as u16 * 5 + 127) / 255) as u8;
    let bi = ((b as u16 * 5 + 127) / 255) as u8;
    16 + 36 * ri + 6 * gi + bi
}

/// Context passed to every [`VideoRenderer`] plugin.
#[derive(Clone, Copy, Debug)]
pub struct RenderContext {
    pub cols: usize,
    pub rows: usize,
    pub off_col: usize,
    pub off_row: usize,
    pub resolution: Resolution,
    pub palette: ColorPalette,
    pub kitty_supported: bool,
    pub image_id: u32,
}

/// Plug-in trait for terminal video renderers.
pub trait VideoRenderer {
    /// Short lowercase ID used in CLI `--mode <id>` and the HUD.
    fn id(&self) -> &'static str;

    /// Whether this renderer outputs Kitty Graphics for the given context
    /// (ensures images are deleted cleanly when switching away).
    fn uses_kitty_graphics(&self, _ctx: RenderContext) -> bool {
        false
    }

    /// Renders `frame` into `out` and returns the effective drawn grid `(cols, rows)`.
    fn render(&mut self, frame: &Frame, ctx: RenderContext, out: &mut String) -> (usize, usize);
}

/// Built-in rendering styles (`s`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum RenderMode {
    /// TrueColor ASCII on a pure `#0a0c10` dark canvas (default; 2x/3x HD on Ghostty/Kitty).
    Ascii,
    /// High-detail 2x4 Unicode Braille dots on a pure `#0a0c10` dark canvas.
    Braille,
}

impl RenderMode {
    pub fn next(self) -> Self {
        match self {
            Self::Ascii => Self::Braille,
            Self::Braille => Self::Ascii,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ascii => "ascii",
            Self::Braille => "braille",
        }
    }
}

/// Live-dialable output resolution (`-`/`+` or `[`/`]`, or `--res`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Resolution {
    /// 35% — chunky retro
    Xs,
    /// 50% — lo-fi
    S,
    /// 70% — balanced
    M,
    /// 100% — 1x native terminal text
    L,
    /// 2x — High-Density ASCII (4x more characters, Ghostty/Kitty/WezTerm)
    Hd,
    /// 3x — Ultra-Density ASCII (9x more characters, Ghostty/Kitty/WezTerm)
    Ultra,
}

impl Resolution {
    pub fn default_for_terminal() -> Self {
        if ascii_hd::supports_kitty_graphics() {
            Self::Hd
        } else {
            Self::L
        }
    }

    /// Fraction of the terminal pane used (capped at 1.0 for HD/Ultra).
    pub fn scale(self) -> f32 {
        match self {
            Self::Xs => 0.35,
            Self::S => 0.50,
            Self::M => 0.70,
            Self::L | Self::Hd | Self::Ultra => 1.00,
        }
    }

    /// Sub-cell character density multiplier when using Kitty HD ASCII (`Some(2)` or `Some(3)`).
    pub fn hd_density(self) -> Option<usize> {
        match self {
            Self::Hd => Some(2),
            Self::Ultra => Some(3),
            _ => None,
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Xs => "XS",
            Self::S => "S",
            Self::M => "M",
            Self::L => "1x",
            Self::Hd => "2x",
            Self::Ultra => "3x",
        }
    }

    pub fn step_down(self) -> Self {
        match self {
            Self::Ultra => Self::Hd,
            Self::Hd => Self::L,
            Self::L => Self::M,
            Self::M => Self::S,
            Self::S => Self::Xs,
            Self::Xs => Self::Xs,
        }
    }

    pub fn step_up(self, allow_hd: bool) -> Self {
        match self {
            Self::Xs => Self::S,
            Self::S => Self::M,
            Self::M => Self::L,
            Self::L => {
                if allow_hd {
                    Self::Hd
                } else {
                    Self::L
                }
            }
            Self::Hd | Self::Ultra => {
                if allow_hd {
                    Self::Ultra
                } else {
                    Self::L
                }
            }
        }
    }
}

/// Color palette for rendered characters (`c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorPalette {
    Color,
    Bw,
}

impl ColorPalette {
    pub fn next(self) -> Self {
        match self {
            Self::Color => Self::Bw,
            Self::Bw => Self::Color,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Color => "on",
            Self::Bw => "b/w",
        }
    }
}

/// Live rendering options.
#[derive(Clone, Copy, Debug)]
pub struct RenderOptions {
    pub mode: RenderMode,
    pub resolution: Resolution,
    pub palette: ColorPalette,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            mode: RenderMode::Braille,
            resolution: Resolution::L,
            palette: ColorPalette::Color,
        }
    }
}

/// Aspect-ratio-preserving grid `(cols, rows, offset_col, offset_row)` scaled by `resolution`
/// and centered within `(avail_cols, avail_rows)`.
pub fn fit_grid(
    src_w: usize,
    src_h: usize,
    avail_cols: usize,
    avail_rows: usize,
    resolution: Resolution,
) -> (usize, usize, usize, usize) {
    if src_w == 0 || src_h == 0 || avail_cols == 0 || avail_rows == 0 {
        return (0, 0, 0, 0);
    }
    let scaled_cols = ((avail_cols as f32 * resolution.scale()).round() as usize)
        .clamp(16.min(avail_cols), avail_cols);
    let scaled_rows = ((avail_rows as f32 * resolution.scale()).round() as usize)
        .clamp(8.min(avail_rows), avail_rows);

    let img_aspect = src_w as f32 / src_h as f32;
    let term_aspect = (scaled_cols as f32 * 0.5) / scaled_rows as f32;

    let (cols, rows) = if img_aspect > term_aspect {
        let cols = scaled_cols;
        let rows = ((cols as f32 * 0.5) / img_aspect).round() as usize;
        (cols, rows.clamp(1, scaled_rows))
    } else {
        let rows = scaled_rows;
        let cols = (rows as f32 * 2.0 * img_aspect).round() as usize;
        (cols.clamp(1, scaled_cols), rows)
    };

    let off_col = avail_cols.saturating_sub(cols) / 2;
    let off_row = avail_rows.saturating_sub(rows) / 2;
    (cols, rows, off_col, off_row)
}

#[inline]
pub fn push_fg(out: &mut String, rgb: (u8, u8, u8)) {
    if supports_truecolor() {
        let _ = write!(out, "\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2);
    } else {
        let _ = write!(out, "\x1b[38;5;{}m", rgb_to_ansi256(rgb.0, rgb.1, rgb.2));
    }
}

#[inline]
pub fn push_bg(out: &mut String, rgb: (u8, u8, u8)) {
    if supports_truecolor() {
        let _ = write!(out, "\x1b[48;2;{};{};{}m", rgb.0, rgb.1, rgb.2);
    } else {
        let _ = write!(out, "\x1b[48;5;{}m", rgb_to_ansi256(rgb.0, rgb.1, rgb.2));
    }
}

#[inline]
pub fn apply_palette(r: u8, g: u8, b: u8, palette: ColorPalette) -> (u8, u8, u8) {
    match palette {
        ColorPalette::Color => (r, g, b),
        ColorPalette::Bw => {
            let lum = ((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8;
            (lum, lum, lum)
        }
    }
}

/// Plugin registry & dispatcher managing all registered [`VideoRenderer`] implementations.
pub struct Renderer {
    plugins: Vec<Box<dyn VideoRenderer>>,
    kitty_supported: bool,
    image_id: u32,
    was_kitty: bool,
    last_grid: (usize, usize, &'static str, Resolution),
}

impl Renderer {
    pub fn new() -> Self {
        Self::with_kitty(ascii_hd::supports_kitty_graphics())
    }

    pub fn with_kitty(kitty_supported: bool) -> Self {
        // Register renderer plugins here — adding a new renderer takes one line.
        let plugins: Vec<Box<dyn VideoRenderer>> = vec![
            Box::new(ascii::AsciiRenderer::new()),
            Box::new(braille::BrailleRenderer::new()),
        ];
        Self {
            plugins,
            kitty_supported,
            image_id: 1,
            was_kitty: false,
            last_grid: (0, 0, "", Resolution::L),
        }
    }

    pub fn set_image_id(&mut self, id: u32) {
        self.image_id = id;
    }

    pub fn kitty_supported(&self) -> bool {
        self.kitty_supported
    }

    /// Renders `frame` using the active plugin and returns the effective drawn grid `(cols, rows)`.
    pub fn render(
        &mut self,
        frame: &Frame,
        avail_cols: usize,
        avail_rows: usize,
        opts: RenderOptions,
        out: &mut String,
    ) -> (usize, usize) {
        out.clear();
        let (cols, rows, off_col, off_row) =
            fit_grid(frame.width, frame.height, avail_cols, avail_rows, opts.resolution);
        if cols == 0 || rows == 0 {
            return (0, 0);
        }

        let target_id = opts.mode.label();
        let Some(plugin) = self.plugins.iter_mut().find(|p| p.id() == target_id) else {
            return (0, 0);
        };

        let ctx = RenderContext {
            cols,
            rows,
            off_col,
            off_row,
            resolution: opts.resolution,
            palette: opts.palette,
            kitty_supported: self.kitty_supported,
            image_id: self.image_id,
        };
        let uses_kitty = plugin.uses_kitty_graphics(ctx);

        let grid_key = (cols, rows, target_id, opts.resolution);
        if self.last_grid != grid_key {
            if self.was_kitty && !uses_kitty {
                ascii_hd::delete_kitty_image(out);
            }
            push_bg(out, CANVAS_BG);
            out.push_str("\x1b[2J");
            self.last_grid = grid_key;
        }
        self.was_kitty = uses_kitty;

        plugin.render(frame, ctx, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_render_plugins_and_hd_resolutions_emit_clean_output() {
        let demo = crate::camera::DemoSource::new(320, 180, 30);
        let mut frame = Frame::new(320, 180);
        demo.render_at(&mut frame, 1.0);

        let mut renderer = Renderer::with_kitty(true);
        let mut out = String::new();
        for mode in [RenderMode::Ascii, RenderMode::Braille] {
            for resolution in [
                Resolution::Xs,
                Resolution::M,
                Resolution::L,
                Resolution::Hd,
                Resolution::Ultra,
            ] {
                let (c, r) = renderer.render(
                    &frame,
                    100,
                    36,
                    RenderOptions {
                        mode,
                        resolution,
                        palette: ColorPalette::Color,
                    },
                    &mut out,
                );
                assert!(c > 0 && r > 0 && !out.is_empty());
            }
        }
    }
}
