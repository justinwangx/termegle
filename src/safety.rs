//! On-device NSFW video safety classifier (`nsfwjs` MobileNetV2, MIT license).
//!
//! Runs asynchronously on a background thread against the **real decoded RGB24 video frames**
//! before ASCII/Braille rendering, keeping E2EE intact and adding zero latency to the render loop.

use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use flate2::read::GzDecoder;
use tract_onnx::prelude::*;

use crate::config::safety as cfg;
use crate::frame::Frame;

const EMBEDDED_MODEL_GZ: &[u8] = include_bytes!("../models/nsfw_mobilenetv2.onnx.gz");

type NsfwPlan = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

/// Raw class probabilities from `nsfwjs` MobileNetV2 (`[drawings, hentai, neutral, porn, sexy]`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SafetyScores {
    #[allow(dead_code)]
    pub drawings: f32,
    pub hentai: f32,
    #[allow(dead_code)]
    pub neutral: f32,
    pub porn: f32,
    #[allow(dead_code)]
    pub sexy: f32,
}

impl SafetyScores {
    /// Combined explicit probability (`porn + hentai`). Ignores `sexy` alone to reduce false positives.
    pub fn explicit(&self) -> f32 {
        (self.porn + self.hentai).clamp(0.0, 1.0)
    }
}

struct Shared {
    pending: Mutex<Option<Frame>>,
    cv: Condvar,
    flagged: AtomicBool,
    consecutive_hits: AtomicU8,
    shutdown: AtomicBool,
}

/// Non-blocking background NSFW safety guard for incoming remote video.
pub struct SafetyGuard {
    shared: Arc<Shared>,
    last_submitted: Instant,
    interval: Duration,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl SafetyGuard {
    /// Spawns a background thread that loads the bundled ONNX classifier and scores submitted frames.
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            pending: Mutex::new(None),
            cv: Condvar::new(),
            flagged: AtomicBool::new(false),
            consecutive_hits: AtomicU8::new(0),
            shutdown: AtomicBool::new(false),
        });

        let bg = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            let Ok(mut clf) = NsfwClassifier::load_embedded() else {
                return;
            };
            let mut resized = Frame::new(cfg::INPUT_SIZE, cfg::INPUT_SIZE);
            loop {
                let frame = {
                    let mut guard = match bg.pending.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    while guard.is_none() && !bg.shutdown.load(Ordering::Relaxed) {
                        guard = match bg.cv.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if bg.shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    guard.take()
                };

                if let Some(f) = frame {
                    if let Ok(scores) = clf.classify(&f, &mut resized) {
                        let exp = scores.explicit();
                        if exp >= cfg::INSTANT_THRESHOLD {
                            bg.flagged.store(true, Ordering::Relaxed);
                        } else if exp >= cfg::CONFIRM_THRESHOLD {
                            let hits = bg.consecutive_hits.fetch_add(1, Ordering::Relaxed) + 1;
                            if hits >= cfg::CONFIRM_HITS {
                                bg.flagged.store(true, Ordering::Relaxed);
                            }
                        } else {
                            bg.consecutive_hits.store(0, Ordering::Relaxed);
                        }
                    }
                }
            }
        });

        Self {
            shared,
            last_submitted: Instant::now() - Duration::from_secs(1),
            interval: Duration::from_millis(cfg::CHECK_INTERVAL_MS),
            worker: Some(worker),
        }
    }

    /// Submits a real RGB24 frame for async classification (throttled to `CHECK_INTERVAL_MS`).
    pub fn submit(&mut self, frame: &Frame) {
        if self.is_flagged()
            || frame.width == 0
            || frame.height == 0
            || self.last_submitted.elapsed() < self.interval
        {
            return;
        }
        self.last_submitted = Instant::now();
        if let Ok(mut slot) = self.shared.pending.lock() {
            *slot = Some(frame.clone());
            self.shared.cv.notify_one();
        }
    }

    /// Returns true once explicit content has been detected for the current peer.
    pub fn is_flagged(&self) -> bool {
        self.shared.flagged.load(Ordering::Relaxed)
    }

    /// Resets state when switching to a new peer or leaving a room.
    pub fn reset(&mut self) {
        self.shared.flagged.store(false, Ordering::Relaxed);
        self.shared.consecutive_hits.store(0, Ordering::Relaxed);
        if let Ok(mut slot) = self.shared.pending.lock() {
            *slot = None;
        }
        self.last_submitted = Instant::now() - Duration::from_secs(1);
    }
}

impl Drop for SafetyGuard {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        self.shared.cv.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Synchronous `tract-onnx` runner for `nsfwjs` MobileNetV2 (`[1, 224, 224, 3]` RGB `[0..1]`).
pub struct NsfwClassifier {
    plan: NsfwPlan,
    tensor_buf: Vec<f32>,
}

impl NsfwClassifier {
    pub fn load_embedded() -> Result<Self> {
        let mut gz = GzDecoder::new(EMBEDDED_MODEL_GZ);
        let mut bytes = Vec::with_capacity(9 * 1024 * 1024);
        gz.read_to_end(&mut bytes)?;
        let mut cursor = std::io::Cursor::new(bytes);
        let plan = tract_onnx::onnx()
            .model_for_read(&mut cursor)?
            .with_input_fact(
                0,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec!(1, cfg::INPUT_SIZE, cfg::INPUT_SIZE, 3),
                ),
            )?
            .into_optimized()?
            .into_runnable()?;
        Ok(Self {
            plan,
            tensor_buf: vec![0.0; cfg::INPUT_SIZE * cfg::INPUT_SIZE * 3],
        })
    }

    pub fn classify(&mut self, frame: &Frame, scratch: &mut Frame) -> Result<SafetyScores> {
        frame.resize_box_into(scratch, cfg::INPUT_SIZE, cfg::INPUT_SIZE);
        for (dst, &src) in self.tensor_buf.iter_mut().zip(scratch.data.iter()) {
            *dst = src as f32 * (1.0 / 255.0);
        }
        let input = tract_ndarray::Array4::from_shape_vec(
            (1, cfg::INPUT_SIZE, cfg::INPUT_SIZE, 3),
            self.tensor_buf.clone(),
        )?
        .into_tensor();
        let outputs = self.plan.run(tvec!(input.into()))?;
        let probs = outputs[0].to_array_view::<f32>()?;
        let s = probs.as_slice().unwrap_or(&[]);
        if s.len() < 5 {
            return Ok(SafetyScores::default());
        }
        Ok(SafetyScores {
            drawings: s[0],
            hentai: s[1],
            neutral: s[2],
            porn: s[3],
            sexy: s[4],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::{DemoSource, FrameSource};

    #[test]
    fn nsfw_mobilenetv2_loads_and_scores_demo_frame_safe() {
        let mut clf = NsfwClassifier::load_embedded().expect("load embedded nsfw model");
        let mut demo = DemoSource::new(384, 216, 30);
        let mut frame = Frame::new(384, 216);
        demo.next_frame(&mut frame).unwrap();
        let mut scratch = Frame::new(cfg::INPUT_SIZE, cfg::INPUT_SIZE);

        let t0 = Instant::now();
        let scores = clf.classify(&frame, &mut scratch).expect("classify demo frame");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let sum = scores.drawings + scores.hentai + scores.neutral + scores.porn + scores.sexy;

        assert!((sum - 1.0).abs() < 1e-3, "probabilities must sum to 1, got {sum}");
        assert!(
            scores.explicit() < cfg::CONFIRM_THRESHOLD,
            "demo portrait should not be flagged explicit: {scores:?} ({ms:.1} ms)"
        );
    }
}
