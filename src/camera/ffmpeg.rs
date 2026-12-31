//! Linux V4L2 camera capture via FFmpeg subprocess.

use std::io::Read;
use std::process::{Child, ChildStdout, Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::camera::{CameraConfig, FrameSource};
use crate::frame::Frame;

pub fn list_devices() -> Result<String> {
    let out = Command::new("sh")
        .args([
            "-c",
            "ls -1 /dev/video* 2>/dev/null || echo 'No /dev/video* devices found'",
        ])
        .output()
        .context("failed to list /dev/video* devices")?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub struct FfmpegCamera {
    child: Child,
    stdout: ChildStdout,
    width: usize,
    height: usize,
}

impl FfmpegCamera {
    pub fn open(cfg: CameraConfig) -> Result<Self> {
        let width = cfg.width.max(160);
        let height = cfg.height.max(90);
        let fps = cfg.fps.clamp(5, 60);
        let dev = cfg.device.unwrap_or_else(|| "/dev/video0".to_string());
        if !std::path::Path::new(&dev).exists() {
            bail!("camera device {dev} not found");
        }

        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "v4l2",
                "-framerate",
                &fps.to_string(),
                "-i",
                &dev,
                "-vf",
                &format!(
                    "scale={width}:{height}:force_original_aspect_ratio=increase:flags=fast_bilinear,crop={width}:{height}"
                ),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-fflags",
                "nobuffer",
                "-flags",
                "low_delay",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("install ffmpeg with your Linux package manager for camera capture")?;

        let stdout = child
            .stdout
            .take()
            .context("failed to attach ffmpeg stdout")?;

        Ok(Self {
            child,
            stdout,
            width,
            height,
        })
    }
}

impl FrameSource for FfmpegCamera {
    fn next_frame(&mut self, dst: &mut Frame) -> Result<()> {
        dst.ensure_size(self.width, self.height);
        if let Err(e) = self.stdout.read_exact(&mut dst.data) {
            bail!("camera stream ended ({e}) — check --list-cameras or --demo");
        }
        Ok(())
    }
}

impl Drop for FfmpegCamera {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
