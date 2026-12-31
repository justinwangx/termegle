//! On-device portrait segmentation (Apple Vision -> MediaPipe ONNX fallback)
//! and smooth head-and-shoulders auto-framing.

use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result};
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::infer::Factoid;
use tract_onnx::tract_hir::internal::DimLike;

use crate::config::{portrait as cfg, render::CANVAS_BG};
use crate::frame::Frame;

const EMBEDDED_SELFIE_ONNX: &[u8] = include_bytes!("../models/selfie_segmentation.onnx");

/// Detected head center & height in normalized `[0..1]` image coordinates.
#[derive(Clone, Copy, Debug)]
pub struct Head {
    pub x: f32,
    pub y: f32,
    pub height: f32,
}

/// Smoothly tracks head position with deadzone & occlusion hold, then crops
/// and resizes into a consistent broadcast frame size.
pub struct AutoFramer {
    head: Option<Head>,
    missing: u32,
    scratch: Frame,
}

impl AutoFramer {
    pub fn new() -> Self {
        Self {
            head: None,
            missing: 0,
            scratch: Frame::new(0, 0),
        }
    }

    /// Updates head tracking with the latest measurement and applies gentle
    /// head-and-shoulders framing to `frame` in place.
    pub fn apply(&mut self, frame: &mut Frame, measurement: Option<Head>) {
        if let Some(new) = measurement {
            self.missing = 0;
            self.head = Some(match self.head {
                None => new,
                Some(old) => Head {
                    x: follow(old.x, new.x),
                    y: follow(old.y, new.y),
                    height: follow(old.height, new.height),
                },
            });
        } else {
            self.missing = self.missing.saturating_add(1);
            if self.missing > cfg::OCCLUSION_DROP_FRAMES {
                self.head = None;
            }
        }

        let Some(head) = self.head else { return };
        if frame.width < 16 || frame.height < 16 {
            return;
        }

        let release = (self.missing.saturating_sub(cfg::OCCLUSION_HOLD_FRAMES) as f32
            / cfg::OCCLUSION_RELEASE_FRAMES as f32)
            .min(1.0);
        let raw_scale = (head.height / cfg::TARGET_HEAD_FRACTION)
            .clamp(cfg::MIN_CROP_SCALE, cfg::MAX_CROP_SCALE);
        let scale = raw_scale + (1.0 - raw_scale) * release;
        if scale >= cfg::FULL_FRAME_SNAP {
            return;
        }

        let fw = frame.width as f32;
        let fh = frame.height as f32;
        let crop_w = ((fw * scale).round() as usize).clamp(32, frame.width);
        let crop_h = ((fh * scale).round() as usize).clamp(18, frame.height);

        let x0 = ((head.x * fw - 0.5 * crop_w as f32).max(0.0).round() as usize)
            .min(frame.width - crop_w);
        let head_top = (head.y - head.height * 0.5) * fh;
        let y0 = ((head_top - cfg::HEADROOM_FRACTION * crop_h as f32)
            .max(0.0)
            .round() as usize)
            .min(frame.height - crop_h);

        frame.crop_resize_box_into(
            &mut self.scratch,
            x0,
            y0,
            crop_w,
            crop_h,
            frame.width,
            frame.height,
        );
        frame.data.copy_from_slice(&self.scratch.data);
    }
}

#[inline]
fn follow(old: f32, new: f32) -> f32 {
    let delta = new - old;
    if delta.abs() < cfg::TRACK_DEADZONE {
        old
    } else if delta.abs() > cfg::TRACK_FAST_THRESH {
        old + delta * cfg::TRACK_FAST_GAIN
    } else {
        old + delta * cfg::TRACK_SMOOTH_GAIN
    }
}

/// Active portrait segmentation backend (Apple Vision on macOS, embedded ONNX fallback everywhere).
pub enum Segmenter {
    Onnx(Box<OnnxSegmenter>),
    #[cfg(target_os = "macos")]
    Vision(crate::camera::macos::Vision),
}

impl Segmenter {
    pub fn new(custom_onnx: Option<&Path>, force_onnx: bool) -> Result<Self> {
        if let Some(path) = custom_onnx {
            return Ok(Self::Onnx(Box::new(OnnxSegmenter::load_path(path)?)));
        }
        #[cfg(target_os = "macos")]
        if !force_onnx {
            if let Some(v) = crate::camera::macos::Vision::new() {
                return Ok(Self::Vision(v));
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = force_onnx;

        Ok(Self::Onnx(Box::new(OnnxSegmenter::load_embedded()?)))
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Onnx(_) => "ONNX",
            #[cfg(target_os = "macos")]
            Self::Vision(_) => "Vision",
        }
    }

    /// Segments `frame` onto the clean `#0a0c10` dark canvas and returns the detected head region.
    pub fn segment(&mut self, frame: &mut Frame) -> Result<Option<Head>> {
        #[cfg(target_os = "macos")]
        if let Self::Vision(vision) = self {
            if let Ok(head) = vision.update(frame) {
                composite_dark_canvas(frame, &vision.mask, vision.size[0], vision.size[1]);
                return Ok(head);
            }
            // Apple Vision failed — seamlessly fail over to embedded ONNX on this same frame.
            *self = Self::new(None, true)?;
        }

        match self {
            Self::Onnx(onnx) => onnx.segment(frame),
            #[cfg(target_os = "macos")]
            Self::Vision(_) => unreachable!(),
        }
    }
}

/// Pure-Rust MediaPipe Selfie Segmentation (letterbox + CC island removal + Guided Filter).
#[derive(Clone, Copy, PartialEq, Eq)]
enum TensorLayout {
    Nchw,
    Nhwc,
}

type RunnableModel = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

pub struct OnnxSegmenter {
    model: RunnableModel,
    layout: TensorLayout,
    in_w: usize,
    in_h: usize,
    resized: Frame,
    input_buf: Vec<f32>,
    smooth_mask: Vec<f32>,
    mask_w: usize,
    mask_h: usize,
    // Reusable scratch buffers
    cc_labels: Vec<i32>,
    cc_stack: Vec<usize>,
    cc_keep: Vec<u8>,
    cc_dilated: Vec<u8>,
    guide_luma: Vec<f32>,
    gf_tmp1: Vec<f32>,
    gf_tmp2: Vec<f32>,
    gf_mean_i: Vec<f32>,
    gf_mean_p: Vec<f32>,
    gf_mean_ip: Vec<f32>,
    gf_mean_ii: Vec<f32>,
    gf_a: Vec<f32>,
    gf_b: Vec<f32>,
}

impl OnnxSegmenter {
    pub fn load_embedded() -> Result<Self> {
        let model = tract_onnx::onnx()
            .with_ignore_output_shapes(true)
            .model_for_read(&mut Cursor::new(EMBEDDED_SELFIE_ONNX))
            .context("failed to load embedded selfie segmentation model")?;
        Self::from_model(model)
    }

    pub fn load_path(path: &Path) -> Result<Self> {
        let model = tract_onnx::onnx()
            .with_ignore_output_shapes(true)
            .model_for_path(path)
            .with_context(|| format!("failed to load ONNX model at {}", path.display()))?;
        Self::from_model(model)
    }

    fn from_model(mut model: InferenceModel) -> Result<Self> {
        let (layout, in_h, in_w) = {
            let fact = model.input_fact(0)?;
            let dims: Vec<Option<usize>> = fact
                .shape
                .dims()
                .map(|d| d.concretize().and_then(|v| v.to_usize().ok()))
                .collect();
            if dims.len() == 4 && dims[3] == Some(3) {
                (
                    TensorLayout::Nhwc,
                    dims[1].unwrap_or(256),
                    dims[2].unwrap_or(256),
                )
            } else {
                (
                    TensorLayout::Nchw,
                    dims.get(2).copied().flatten().unwrap_or(256),
                    dims.get(3).copied().flatten().unwrap_or(256),
                )
            }
        };

        let mut sv = SymbolValues::default();
        for name in ["batch_size", "batch", "N"] {
            if let Some(sym) = model.symbols.get(name) {
                sv = sv.with(&sym, 1);
            }
        }
        for node in &mut model.nodes {
            for out in &mut node.outputs {
                out.fact = InferenceFact::default();
            }
        }

        let shape: TVec<TDim> = match layout {
            TensorLayout::Nchw => tvec![1.into(), 3.into(), in_h.into(), in_w.into()],
            TensorLayout::Nhwc => tvec![1.into(), in_h.into(), in_w.into(), 3.into()],
        };
        model.set_input_fact(0, InferenceFact::dt_shape(f32::datum_type(), shape))?;

        let runnable = model
            .into_typed()?
            .concretize_dims(&sv)?
            .into_optimized()?
            .into_runnable()?;

        Ok(Self {
            model: runnable,
            layout,
            in_w,
            in_h,
            resized: Frame::new(in_w, in_h),
            input_buf: vec![0.0; 3 * in_w * in_h],
            smooth_mask: Vec::new(),
            mask_w: in_w,
            mask_h: in_h,
            cc_labels: Vec::new(),
            cc_stack: Vec::new(),
            cc_keep: Vec::new(),
            cc_dilated: Vec::new(),
            guide_luma: Vec::new(),
            gf_tmp1: Vec::new(),
            gf_tmp2: Vec::new(),
            gf_mean_i: Vec::new(),
            gf_mean_p: Vec::new(),
            gf_mean_ip: Vec::new(),
            gf_mean_ii: Vec::new(),
            gf_a: Vec::new(),
            gf_b: Vec::new(),
        })
    }

    pub fn segment(&mut self, frame: &mut Frame) -> Result<Option<Head>> {
        if frame.width == 0 || frame.height == 0 {
            return Ok(None);
        }

        // 1. Aspect-preserving edge-clamped letterbox into model input
        let scale =
            (self.in_w as f32 / frame.width as f32).min(self.in_h as f32 / frame.height as f32);
        let fit_w = ((frame.width as f32 * scale).round() as usize).clamp(1, self.in_w);
        let fit_h = ((frame.height as f32 * scale).round() as usize).clamp(1, self.in_h);
        let pad_x = (self.in_w - fit_w) / 2;
        let pad_y = (self.in_h - fit_h) / 2;

        frame.resize_box_into(&mut self.resized, fit_w, fit_h);

        let hw = self.in_w * self.in_h;
        let tensor = match self.layout {
            TensorLayout::Nchw => {
                for y in 0..self.in_h {
                    let sy = y.saturating_sub(pad_y).min(fit_h - 1);
                    let dst_row = y * self.in_w;
                    let src_row = sy * fit_w * 3;
                    for x in 0..self.in_w {
                        let sx = x.saturating_sub(pad_x).min(fit_w - 1);
                        let off = src_row + sx * 3;
                        let idx = dst_row + x;
                        self.input_buf[idx] = self.resized.data[off] as f32 / 255.0;
                        self.input_buf[hw + idx] = self.resized.data[off + 1] as f32 / 255.0;
                        self.input_buf[2 * hw + idx] = self.resized.data[off + 2] as f32 / 255.0;
                    }
                }
                Tensor::from_shape(&[1, 3, self.in_h, self.in_w], &self.input_buf)?
            }
            TensorLayout::Nhwc => {
                for y in 0..self.in_h {
                    let sy = y.saturating_sub(pad_y).min(fit_h - 1);
                    let dst_row = y * self.in_w * 3;
                    let src_row = sy * fit_w * 3;
                    for x in 0..self.in_w {
                        let sx = x.saturating_sub(pad_x).min(fit_w - 1);
                        let soff = src_row + sx * 3;
                        let doff = dst_row + x * 3;
                        self.input_buf[doff] = self.resized.data[soff] as f32 / 255.0;
                        self.input_buf[doff + 1] = self.resized.data[soff + 1] as f32 / 255.0;
                        self.input_buf[doff + 2] = self.resized.data[soff + 2] as f32 / 255.0;
                    }
                }
                Tensor::from_shape(&[1, self.in_h, self.in_w, 3], &self.input_buf)?
            }
        };

        let outputs = self.model.run(tvec!(tensor.into()))?;
        let out_arr = outputs[0].to_array_view::<f32>()?;
        let slice = out_arr
            .as_slice()
            .context("non-contiguous segmentation output")?;
        let (full_w, full_h, full_mask) = extract_mask(slice, out_arr.shape(), self.in_w, self.in_h);

        // 2. Un-letterbox back to camera aspect ratio
        let crop_x = (pad_x * full_w) / self.in_w;
        let crop_y = (pad_y * full_h) / self.in_h;
        let crop_w = ((fit_w * full_w) / self.in_w).clamp(1, full_w.saturating_sub(crop_x));
        let crop_h = ((fit_h * full_h) / self.in_h).clamp(1, full_h.saturating_sub(crop_y));

        let mut raw_mask = Vec::with_capacity(crop_w * crop_h);
        for y in crop_y..(crop_y + crop_h) {
            let row = y * full_w;
            raw_mask.extend_from_slice(&full_mask[row + crop_x..row + crop_x + crop_w]);
        }
        self.mask_w = crop_w;
        self.mask_h = crop_h;

        // 3. Remove disconnected background islands + edge-aware Guided Filter
        self.suppress_background_islands(&mut raw_mask, crop_w, crop_h);
        if crop_w == fit_w && crop_h == fit_h {
            self.guided_filter(&mut raw_mask, crop_w, crop_h);
        }

        // 4. Motion-adaptive temporal smoothing
        if self.smooth_mask.len() != raw_mask.len() {
            self.smooth_mask = raw_mask;
        } else {
            for (sm, &cur) in self.smooth_mask.iter_mut().zip(raw_mask.iter()) {
                let alpha = if (cur - *sm).abs() > cfg::MASK_MOTION_THRESH {
                    cfg::MASK_FAST_ALPHA
                } else {
                    cfg::MASK_STILL_ALPHA
                };
                *sm = cur * alpha + *sm * (1.0 - alpha);
            }
        }

        // 5. Composite onto `#0a0c10` dark canvas and estimate head from silhouette
        composite_dark_canvas(frame, &self.smooth_mask, self.mask_w, self.mask_h);
        Ok(estimate_head(&self.smooth_mask, self.mask_w, self.mask_h))
    }

    fn suppress_background_islands(&mut self, mask: &mut [f32], w: usize, h: usize) {
        let n = w * h;
        if n == 0 {
            return;
        }
        self.cc_labels.clear();
        self.cc_labels.resize(n, -1);
        self.cc_stack.clear();

        let mut areas = Vec::new();
        let mut next_label = 0i32;

        for start in 0..n {
            if mask[start] < cfg::CC_FG_THRESH || self.cc_labels[start] != -1 {
                continue;
            }
            let label = next_label;
            next_label += 1;
            let mut area = 0usize;
            self.cc_labels[start] = label;
            self.cc_stack.push(start);

            while let Some(idx) = self.cc_stack.pop() {
                area += 1;
                let x = idx % w;
                let y = idx / w;
                for nb in [
                    (x > 0).then(|| idx - 1),
                    (x + 1 < w).then(|| idx + 1),
                    (y > 0).then(|| idx - w),
                    (y + 1 < h).then(|| idx + w),
                ]
                .into_iter()
                .flatten()
                {
                    if mask[nb] >= cfg::CC_FG_THRESH && self.cc_labels[nb] == -1 {
                        self.cc_labels[nb] = label;
                        self.cc_stack.push(nb);
                    }
                }
            }
            areas.push(area);
        }

        let max_area = areas.iter().copied().max().unwrap_or(0);
        if max_area < (n / 50).max(16) {
            return;
        }
        let min_keep = (max_area * 3) / 10;

        self.cc_keep.clear();
        self.cc_keep.resize(n, 0);
        for i in 0..n {
            let lbl = self.cc_labels[i];
            if lbl >= 0 && areas[lbl as usize] >= min_keep {
                self.cc_keep[i] = 1;
            }
        }

        // Separable dilation keeps soft boundary pixels around the person intact
        self.cc_dilated.clear();
        self.cc_dilated.resize(n, 0);
        let r = cfg::CC_DILATE_RADIUS;
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let any = (x.saturating_sub(r)..=(x + r).min(w - 1))
                    .any(|xx| self.cc_keep[row + xx] != 0);
                self.cc_dilated[row + x] = any as u8;
            }
        }
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let any = (y.saturating_sub(r)..=(y + r).min(h - 1))
                    .any(|yy| self.cc_dilated[yy * w + x] != 0);
                if !any {
                    mask[row + x] = 0.0;
                }
            }
        }
    }

    fn guided_filter(&mut self, mask: &mut [f32], w: usize, h: usize) {
        let n = w * h;
        if n == 0 || self.resized.data.len() < n * 3 {
            return;
        }
        self.guide_luma.resize(n, 0.0);
        for i in 0..n {
            let o = i * 3;
            self.guide_luma[i] = (0.299 * self.resized.data[o] as f32
                + 0.587 * self.resized.data[o + 1] as f32
                + 0.114 * self.resized.data[o + 2] as f32)
                / 255.0;
        }

        self.gf_tmp1.resize(n, 0.0);
        self.gf_tmp2.resize(n, 0.0);
        self.gf_mean_i.resize(n, 0.0);
        self.gf_mean_p.resize(n, 0.0);
        self.gf_mean_ip.resize(n, 0.0);
        self.gf_mean_ii.resize(n, 0.0);
        self.gf_a.resize(n, 0.0);
        self.gf_b.resize(n, 0.0);

        let r = cfg::GUIDED_RADIUS;
        box_mean(&self.guide_luma, &mut self.gf_mean_i, &mut self.gf_tmp1, w, h, r);
        box_mean(mask, &mut self.gf_mean_p, &mut self.gf_tmp1, w, h, r);

        for i in 0..n {
            self.gf_tmp2[i] = self.guide_luma[i] * mask[i];
        }
        box_mean(&self.gf_tmp2, &mut self.gf_mean_ip, &mut self.gf_tmp1, w, h, r);

        for i in 0..n {
            let l = self.guide_luma[i];
            self.gf_tmp2[i] = l * l;
        }
        box_mean(&self.gf_tmp2, &mut self.gf_mean_ii, &mut self.gf_tmp1, w, h, r);

        for i in 0..n {
            let mi = self.gf_mean_i[i];
            let mp = self.gf_mean_p[i];
            let cov = self.gf_mean_ip[i] - mi * mp;
            let var = (self.gf_mean_ii[i] - mi * mi).max(0.0);
            let a = cov / (var + cfg::GUIDED_EPS);
            self.gf_a[i] = a;
            self.gf_b[i] = mp - a * mi;
        }

        box_mean(&self.gf_a, &mut self.gf_mean_ip, &mut self.gf_tmp1, w, h, r);
        box_mean(&self.gf_b, &mut self.gf_mean_ii, &mut self.gf_tmp1, w, h, r);

        for i in 0..n {
            if mask[i] > 0.001 {
                mask[i] = (self.gf_mean_ip[i] * self.guide_luma[i] + self.gf_mean_ii[i])
                    .clamp(0.0, 1.0);
            }
        }
    }
}

/// Bilinearly upsamples `mask` and blends `frame` onto the pure `#0a0c10` dark canvas.
fn composite_dark_canvas(frame: &mut Frame, mask: &[f32], mw: usize, mh: usize) {
    if mw == 0 || mh == 0 || mask.len() < mw * mh || frame.width == 0 || frame.height == 0 {
        return;
    }
    let fw = frame.width;
    let fh = frame.height;
    let sx = mw as f32 / fw as f32;
    let sy = mh as f32 / fh as f32;
    let (bg_r, bg_g, bg_b) = (CANVAS_BG.0 as f32, CANVAS_BG.1 as f32, CANVAS_BG.2 as f32);

    for y in 0..fh {
        let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (mh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(mh - 1);
        let wy = fy - y0 as f32;
        let row0 = y0 * mw;
        let row1 = y1 * mw;
        let f_row = y * fw * 3;

        for x in 0..fw {
            let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (mw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(mw - 1);
            let wx = fx - x0 as f32;

            let p = (mask[row0 + x0] * (1.0 - wx) + mask[row0 + x1] * wx) * (1.0 - wy)
                + (mask[row1 + x0] * (1.0 - wx) + mask[row1 + x1] * wx) * wy;

            let mut a = smoothstep(cfg::MATTE_LO, cfg::MATTE_HI, p);
            if a < cfg::ALPHA_ZERO_FLOOR {
                a = 0.0;
            } else if a >= cfg::ALPHA_OPAQUE_CEIL {
                continue;
            }

            let off = f_row + x * 3;
            let ia = 1.0 - a;
            frame.data[off] = (frame.data[off] as f32 * a + bg_r * ia).clamp(0.0, 255.0) as u8;
            frame.data[off + 1] =
                (frame.data[off + 1] as f32 * a + bg_g * ia).clamp(0.0, 255.0) as u8;
            frame.data[off + 2] =
                (frame.data[off + 2] as f32 * a + bg_b * ia).clamp(0.0, 255.0) as u8;
        }
    }
}

/// Estimates head center & height from a cleaned person silhouette (used on the ONNX fallback path).
fn estimate_head(mask: &[f32], mw: usize, mh: usize) -> Option<Head> {
    if mw == 0 || mh == 0 || mask.len() < mw * mh {
        return None;
    }
    let min_fg = (mw / 28).max(4);
    let mut y_top = mh;
    let mut y_bot = 0usize;
    for y in 0..mh {
        let count = mask[y * mw..(y + 1) * mw]
            .iter()
            .filter(|&&v| v > 0.58)
            .count();
        if count >= min_fg {
            if y_top == mh {
                y_top = y;
            }
            y_bot = y;
        }
    }
    if y_top >= y_bot || (y_bot - y_top) < mh / 10 {
        return None;
    }

    let person_h = (y_bot - y_top) as f32;
    let mut head_w_max = 0usize;
    for y in (y_top + (person_h * 0.08) as usize).min(y_bot)
        ..=(y_top + (person_h * 0.24) as usize).min(y_bot)
    {
        let w = mask[y * mw..(y + 1) * mw]
            .iter()
            .filter(|&&v| v > 0.58)
            .count();
        head_w_max = head_w_max.max(w);
    }

    let mut head_h = (person_h * 0.42).clamp(mh as f32 * 0.16, mh as f32 * 0.48);
    if head_w_max >= min_fg {
        let shoulder_w = (head_w_max as f32 * 1.48) as usize;
        for y in (y_top + (person_h * 0.20) as usize).min(y_bot)
            ..=(y_top + (person_h * 0.58) as usize).min(y_bot)
        {
            let w = mask[y * mw..(y + 1) * mw]
                .iter()
                .filter(|&&v| v > 0.58)
                .count();
            if w >= shoulder_w {
                head_h = ((y - y_top) as f32).clamp(mh as f32 * 0.16, mh as f32 * 0.48);
                break;
            }
        }
    }

    let head_y1 = ((y_top as f32 + head_h) as usize).min(mh - 1);
    let (mut x_sum, mut w_sum) = (0.0f32, 0.0f32);
    for y in y_top..=head_y1 {
        for (x, &v) in mask[y * mw..(y + 1) * mw].iter().enumerate() {
            if v > 0.58 {
                x_sum += x as f32;
                w_sum += 1.0;
            }
        }
    }
    if w_sum < 16.0 {
        return None;
    }

    Some(Head {
        x: (x_sum / w_sum) / mw as f32,
        y: (y_top as f32 + head_h * 0.5) / mh as f32,
        height: (head_h / mh as f32).clamp(0.16, 0.52),
    })
}

fn extract_mask(
    slice: &[f32],
    shape: &[usize],
    fallback_w: usize,
    fallback_h: usize,
) -> (usize, usize, Vec<f32>) {
    match shape {
        [1, 1, h, w] | [1, h, w, 1] => {
            let n = h * w;
            let needs_sigmoid = slice
                .iter()
                .take(n.min(256))
                .any(|&v| !(-0.01..=1.01).contains(&v));
            let out = if needs_sigmoid {
                slice.iter().take(n).map(|&v| 1.0 / (1.0 + (-v).exp())).collect()
            } else {
                slice.iter().take(n).map(|&v| v.clamp(0.0, 1.0)).collect()
            };
            (*w, *h, out)
        }
        [1, 2, h, w] => {
            let n = h * w;
            let out = (0..n)
                .map(|i| {
                    let (bg, fg) = (slice[i], slice[n + i]);
                    let m = bg.max(fg);
                    let efg = (fg - m).exp();
                    efg / ((bg - m).exp() + efg)
                })
                .collect();
            (*w, *h, out)
        }
        [1, h, w, 2] => {
            let n = h * w;
            let out = (0..n)
                .map(|i| {
                    let (bg, fg) = (slice[i * 2], slice[i * 2 + 1]);
                    let m = bg.max(fg);
                    let efg = (fg - m).exp();
                    efg / ((bg - m).exp() + efg)
                })
                .collect();
            (*w, *h, out)
        }
        [1, h, w] => (*w, *h, slice.iter().take(h * w).map(|&v| v.clamp(0.0, 1.0)).collect()),
        _ => {
            let n = (fallback_w * fallback_h).min(slice.len());
            (fallback_w, fallback_h, slice.iter().take(n).map(|&v| v.clamp(0.0, 1.0)).collect())
        }
    }
}

fn box_mean(src: &[f32], dst: &mut [f32], tmp: &mut [f32], w: usize, h: usize, r: usize) {
    if w == 0 || h == 0 {
        return;
    }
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

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onnx_segmenter_runs_cleanly_on_demo_frame() {
        let mut seg = OnnxSegmenter::load_embedded().expect("embedded ONNX loads");
        let demo = crate::camera::DemoSource::new(320, 180, 30);
        let mut frame = Frame::new(320, 180);
        demo.render_at(&mut frame, 0.5);
        seg.segment(&mut frame).expect("segmentation succeeds");
    }

    #[test]
    fn auto_framer_holds_during_brief_occlusion_then_releases() {
        let mut framer = AutoFramer::new();
        let mut frame = Frame::new(640, 360);
        framer.apply(
            &mut frame,
            Some(Head {
                x: 0.5,
                y: 0.35,
                height: 0.30,
            }),
        );
        assert!(framer.head.is_some());
        for _ in 0..cfg::OCCLUSION_HOLD_FRAMES {
            framer.apply(&mut frame, None);
            assert!(framer.head.is_some());
        }
        for _ in 0..(cfg::OCCLUSION_DROP_FRAMES + 2) {
            framer.apply(&mut frame, None);
        }
        assert!(framer.head.is_none());
    }
}
