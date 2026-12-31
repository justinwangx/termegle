//! Camera capture abstraction, platform dispatch, and synthetic demo generator.

#[cfg(not(target_os = "macos"))]
pub mod ffmpeg;
#[cfg(target_os = "macos")]
pub mod macos;

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::config::capture as cfg;
use crate::frame::Frame;

/// Source of live RGB24 video frames.
pub trait FrameSource: Send {
    fn next_frame(&mut self, dst: &mut Frame) -> Result<()>;

    /// Returns true when this source is a synthetic audio-only placeholder (no webcam).
    fn is_audio_only(&self) -> bool {
        false
    }
}

/// Camera configuration.
#[derive(Clone, Debug)]
pub struct CameraConfig {
    pub device: Option<String>,
    pub width: usize,
    pub height: usize,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fps: u32,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            device: None,
            width: cfg::WIDTH,
            height: cfg::HEIGHT,
            fps: cfg::DEFAULT_FPS,
        }
    }
}

/// Opens the platform-native webcam (AVFoundation on macOS, FFmpeg/V4L2 on Linux).
pub fn open_camera(config: CameraConfig) -> Result<Box<dyn FrameSource>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::Camera::open(config)?))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(Box::new(ffmpeg::FfmpegCamera::open(config)?))
    }
}

/// Lists available camera devices on the current OS.
pub fn list_devices() -> Result<String> {
    #[cfg(target_os = "macos")]
    {
        macos::list_devices()
    }
    #[cfg(not(target_os = "macos"))]
    {
        ffmpeg::list_devices()
    }
}

/// Animated synthetic portrait for offline demos, CI tests, and `--bench`.
pub struct DemoSource {
    width: usize,
    height: usize,
    frame_interval: Duration,
    start: Instant,
    next_tick: Instant,
}

impl DemoSource {
    pub fn new(width: usize, height: usize, fps: u32) -> Self {
        let now = Instant::now();
        Self {
            width,
            height,
            frame_interval: Duration::from_secs_f64(1.0 / fps.max(1) as f64),
            start: now,
            next_tick: now,
        }
    }

    pub fn render_at(&self, dst: &mut Frame, t: f32) {
        dst.ensure_size(self.width, self.height);
        let w = self.width as f32;
        let h = self.height as f32;

        let cx = 0.5 + (t * 0.65).sin() * 0.04;
        let cy = 0.45 + (t * 1.1).cos() * 0.015;
        let lx = (t * 0.9).cos() * 0.45;
        let ly = -0.35 + (t * 0.5).sin() * 0.1;
        let blink = if ((t * 0.35) % 1.0) > 0.94 { 0.2 } else { 1.0 };

        for y in 0..self.height {
            let ny = y as f32 / h;
            let row = y * self.width * 3;
            for x in 0..self.width {
                let nx = x as f32 / w;

                let mut r = 10.0f32;
                let mut g = 12.0f32;
                let mut b = 16.0f32;

                // Shoulders
                let sx = (nx - cx) / 0.30;
                let sy = (ny - (cy + 0.42)) / 0.28;
                if sx * sx + sy * sy < 1.0 && ny > cy + 0.16 {
                    let shade = (0.55 + 0.45 * (-(nx - cx) * lx * 2.0 + 0.4)).clamp(0.25, 1.0);
                    r = 68.0 * shade;
                    g = 112.0 * shade;
                    b = 178.0 * shade;
                }

                // Head
                let hx = (nx - cx) / 0.135;
                let hy = (ny - cy) / 0.25;
                let h_d2 = hx * hx + hy * hy;
                if h_d2 < 1.0 {
                    let nz = (1.0 - h_d2).sqrt();
                    let diff = (hx * lx + hy * ly + nz * 0.85).clamp(0.18, 1.0);
                    let spec = diff.powf(8.0) * 0.28;
                    r = (232.0 * diff + 255.0 * spec).min(255.0);
                    g = (182.0 * diff + 235.0 * spec).min(255.0);
                    b = (152.0 * diff + 215.0 * spec).min(255.0);

                    // Hair
                    if hy < -0.45 + (hx * 3.0).sin() * 0.06 {
                        r = 46.0 + 38.0 * diff;
                        g = 34.0 + 26.0 * diff;
                        b = 28.0 + 20.0 * diff;
                    }

                    // Eyes (white sclera + dark iris/pupil)
                    for ex_off in [-0.36f32, 0.36f32] {
                        let ex = (hx - ex_off) / 0.18;
                        let ey = (hy + 0.10) / (0.10 * blink);
                        if ex * ex + ey * ey < 1.0 {
                            r = 244.0;
                            g = 244.0;
                            b = 248.0;
                            let px = (hx - ex_off - lx * 0.05) / 0.075;
                            let py = (hy + 0.10) / (0.07 * blink);
                            if px * px + py * py < 1.0 {
                                r = 24.0;
                                g = 34.0;
                                b = 52.0;
                            }
                        }
                    }

                    // Smile
                    let mx = hx / 0.36;
                    let smile_y = 0.42 - (1.0 - mx * mx).max(0.0) * 0.06;
                    if mx.abs() < 1.0 && (hy - smile_y).abs() < 0.055 {
                        r = 185.0;
                        g = 72.0;
                        b = 76.0;
                    }
                }

                let off = row + x * 3;
                dst.data[off] = r.clamp(0.0, 255.0) as u8;
                dst.data[off + 1] = g.clamp(0.0, 255.0) as u8;
                dst.data[off + 2] = b.clamp(0.0, 255.0) as u8;
            }
        }
    }
}

impl FrameSource for DemoSource {
    fn next_frame(&mut self, dst: &mut Frame) -> Result<()> {
        let now = Instant::now();
        if self.next_tick > now {
            std::thread::sleep(self.next_tick - now);
        }
        self.next_tick = Instant::now() + self.frame_interval;
        self.render_at(dst, self.start.elapsed().as_secs_f32());
        Ok(())
    }
}

/// Minimal monochrome audio-only frame source used when no webcam is available (e.g. Linux VM).
pub struct NoCameraSource {
    width: usize,
    height: usize,
    start: Instant,
    next_tick: Instant,
}

impl NoCameraSource {
    pub fn new(width: usize, height: usize) -> Self {
        let now = Instant::now();
        Self {
            width,
            height,
            start: now,
            next_tick: now,
        }
    }

    pub fn render_at(&self, dst: &mut Frame, t: f32) {
        dst.ensure_size(self.width, self.height);
        dst.data.fill(0);
        let w = self.width as f32;
        let h = self.height as f32;
        let cx = w * 0.5;
        let cy = h * 0.5;
        let min_dim = w.min(h);
        let pulse = (t * 2.2).sin() * 0.5 + 0.5;
        let r_inner = min_dim * (0.10 + 0.03 * pulse);
        let r_outer = min_dim * (0.22 + 0.05 * pulse);
        let stroke = (min_dim * 0.018).max(1.5);

        for y in 0..self.height {
            let dy = y as f32 - cy;
            let row = y * self.width * 3;
            for x in 0..self.width {
                let dx = x as f32 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let mut v = 0.0f32;
                if dist < min_dim * 0.04 {
                    v = 0.85;
                } else if (dist - r_inner).abs() < stroke {
                    v = 0.65;
                } else if (dist - r_outer).abs() < stroke * 0.8 {
                    v = 0.35 + 0.25 * (1.0 - pulse);
                }
                if v > 0.0 {
                    let c = (v * 220.0) as u8;
                    let off = row + x * 3;
                    dst.data[off] = c;
                    dst.data[off + 1] = c;
                    dst.data[off + 2] = c;
                }
            }
        }
    }
}

impl FrameSource for NoCameraSource {
    fn next_frame(&mut self, dst: &mut Frame) -> Result<()> {
        let now = Instant::now();
        if self.next_tick > now {
            std::thread::sleep(self.next_tick - now);
        }
        self.next_tick = Instant::now() + Duration::from_millis(160);
        self.render_at(dst, self.start.elapsed().as_secs_f32());
        Ok(())
    }

    fn is_audio_only(&self) -> bool {
        true
    }
}
