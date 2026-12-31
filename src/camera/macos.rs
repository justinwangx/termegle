//! Native macOS AVFoundation camera + Apple Vision segmentation/face bindings.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;

use anyhow::{Context, Result, ensure};

use crate::camera::{CameraConfig, FrameSource};
use crate::frame::Frame;
use crate::portrait::Head;

const MAX_MASK_PIXELS: usize = 1024 * 1024;
const MAX_CAPTURE_DIM: usize = 8192;

unsafe extern "C" {
    fn tg_vision_create() -> *mut c_void;
    fn tg_release(handle: *mut c_void);
    fn tg_vision_run(
        handle: *mut c_void,
        pixels: *const u8,
        w: usize,
        h: usize,
        mask: *mut f32,
        capacity: usize,
        size: *mut usize,
        face: *mut f32,
    ) -> bool;
    fn tg_camera_open(index: usize) -> *mut c_void;
    fn tg_camera_name(index: usize, name: *mut c_char, capacity: usize) -> bool;
    fn tg_camera_read(handle: *mut c_void, pixels: *mut u8, w: usize, h: usize) -> bool;
    fn tg_camera_close(handle: *mut c_void);
}

/// Hardware-accelerated Apple Vision person segmenter + face detector (macOS 12+).
pub struct Vision {
    handle: NonNull<c_void>,
    pub mask: Vec<f32>,
    pub size: [usize; 2],
}

impl Vision {
    pub fn new() -> Option<Self> {
        let handle = NonNull::new(unsafe { tg_vision_create() })?;
        Some(Self {
            handle,
            mask: vec![0.0; MAX_MASK_PIXELS],
            size: [0; 2],
        })
    }

    pub fn update(&mut self, frame: &Frame) -> Result<Option<Head>> {
        let mut face = [0.0f32; 3];
        ensure!(
            frame
                .width
                .checked_mul(frame.height)
                .and_then(|n| n.checked_mul(3))
                == Some(frame.data.len())
                && !frame.data.is_empty(),
            "invalid camera frame dimensions"
        );
        let ok = unsafe {
            tg_vision_run(
                self.handle.as_ptr(),
                frame.data.as_ptr(),
                frame.width,
                frame.height,
                self.mask.as_mut_ptr(),
                self.mask.len(),
                self.size.as_mut_ptr(),
                face.as_mut_ptr(),
            )
        };
        ensure!(ok, "Apple Vision segmentation unavailable");
        Ok((face[2] > 0.0).then_some(Head {
            x: face[0],
            y: face[1],
            height: face[2],
        }))
    }
}

impl Drop for Vision {
    fn drop(&mut self) {
        unsafe { tg_release(self.handle.as_ptr()) }
    }
}

pub fn list_devices() -> Result<String> {
    let mut devices = String::new();
    for i in 0.. {
        let mut name = [0 as c_char; 1024];
        if !unsafe { tg_camera_name(i, name.as_mut_ptr(), name.len()) } {
            break;
        }
        let label = unsafe { CStr::from_ptr(name.as_ptr()) }.to_string_lossy();
        devices.push_str(&format!("{i}: {label}\n"));
    }
    Ok(devices)
}

/// Native AVFoundation webcam source (zero external `ffmpeg` dependency on macOS).
pub struct Camera {
    handle: NonNull<c_void>,
    cfg: CameraConfig,
}

unsafe impl Send for Camera {}

impl Camera {
    pub fn open(cfg: CameraConfig) -> Result<Self> {
        let index: usize = cfg
            .device
            .as_deref()
            .unwrap_or("0")
            .parse()
            .context("use a numeric camera index from --list-cameras")?;
        ensure!(
            cfg.width > 0
                && cfg.height > 0
                && cfg.width <= MAX_CAPTURE_DIM
                && cfg.height <= MAX_CAPTURE_DIM,
            "invalid capture dimensions"
        );
        let handle = NonNull::new(unsafe { tg_camera_open(index) }).context(
            "cannot open camera — check --list-cameras and grant camera access to your terminal in System Settings",
        )?;
        Ok(Self { handle, cfg })
    }
}

impl FrameSource for Camera {
    fn next_frame(&mut self, dst: &mut Frame) -> Result<()> {
        dst.ensure_size(self.cfg.width, self.cfg.height);
        let ok = unsafe {
            tg_camera_read(
                self.handle.as_ptr(),
                dst.data.as_mut_ptr(),
                dst.width,
                dst.height,
            )
        };
        ensure!(ok, "camera stopped delivering frames");
        Ok(())
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        unsafe { tg_camera_close(self.handle.as_ptr()) }
    }
}
