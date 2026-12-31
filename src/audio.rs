//! Full-duplex 16 kHz wideband voice engine (CPAL + IMA-ADPCM).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use tokio::sync::mpsc;

use crate::config::audio as cfg;

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Encodes mono 16-bit PCM into a self-contained IMA-ADPCM packet (`[pred_lo, pred_hi, step, nibbles...]`).
pub fn encode_adpcm(pcm: &[i16]) -> Vec<u8> {
    if pcm.is_empty() {
        return Vec::new();
    }
    let mut predictor = pcm[0] as i32;
    let init_delta = if pcm.len() > 1 {
        (pcm[1] as i32 - predictor).abs() / 2
    } else {
        0
    };
    let mut step_index = IMA_STEP_TABLE
        .iter()
        .position(|&s| s >= init_delta)
        .unwrap_or(88) as i32;

    let mut out = Vec::with_capacity(3 + pcm.len().div_ceil(2));
    out.extend_from_slice(&(predictor as i16).to_le_bytes());
    out.push(step_index as u8);

    let mut packed = 0u8;
    let mut high_nibble = false;
    for &sample in &pcm[1..] {
        let step = IMA_STEP_TABLE[step_index as usize];
        let mut diff = sample as i32 - predictor;
        let mut nibble = 0u8;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= (step >> 1) {
            nibble |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= (step >> 2) {
            nibble |= 1;
            delta += step >> 2;
        }

        if (nibble & 8) != 0 {
            predictor -= delta;
        } else {
            predictor += delta;
        }
        predictor = predictor.clamp(-32768, 32767);
        step_index = (step_index + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);

        if !high_nibble {
            packed = nibble;
            high_nibble = true;
        } else {
            out.push(packed | (nibble << 4));
            high_nibble = false;
        }
    }
    if high_nibble {
        out.push(packed);
    }
    out
}

/// Decodes a self-contained IMA-ADPCM packet back to normalized `[-1.0, 1.0]` f32 samples.
pub fn decode_adpcm(pkt: &[u8]) -> Vec<f32> {
    if pkt.len() < 3 {
        return Vec::new();
    }
    let mut predictor = i16::from_le_bytes([pkt[0], pkt[1]]) as i32;
    let mut step_index = (pkt[2] as i32).clamp(0, 88);

    let mut out = Vec::with_capacity(1 + (pkt.len() - 3) * 2);
    out.push(predictor as f32 / 32768.0);

    for &byte in &pkt[3..] {
        for nibble in [byte & 0x0F, (byte >> 4) & 0x0F] {
            let step = IMA_STEP_TABLE[step_index as usize];
            let mut delta = step >> 3;
            if (nibble & 4) != 0 {
                delta += step;
            }
            if (nibble & 2) != 0 {
                delta += step >> 1;
            }
            if (nibble & 1) != 0 {
                delta += step >> 2;
            }
            if (nibble & 8) != 0 {
                predictor -= delta;
            } else {
                predictor += delta;
            }
            predictor = predictor.clamp(-32768, 32767);
            step_index = (step_index + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);
            out.push(predictor as f32 / 32768.0);
        }
    }
    out
}

/// Jitter-buffered speaker queue with click-free underrun decay and far-end reference tap for software AEC.
struct PlaybackBuffer {
    samples: VecDeque<f32>,
    far_end: VecDeque<f32>,
    primed: bool,
    last: f32,
}

impl PlaybackBuffer {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(cfg::MAX_PLAYBACK_BUFFER_SAMPLES),
            far_end: VecDeque::with_capacity(cfg::MAX_PLAYBACK_BUFFER_SAMPLES),
            primed: false,
            last: 0.0,
        }
    }

    fn push(&mut self, decoded: &[f32]) {
        for &s in decoded {
            self.samples.push_back(s);
        }
        while self.samples.len() > cfg::MAX_PLAYBACK_BUFFER_SAMPLES {
            self.samples.pop_front();
        }
        if !self.primed && self.samples.len() >= cfg::JITTER_PREFILL_SAMPLES {
            self.primed = true;
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.far_end.clear();
        self.primed = false;
        self.last = 0.0;
    }

    fn next_sample(&mut self) -> f32 {
        let out = if !self.primed {
            self.last *= 0.85;
            self.last
        } else if let Some(s) = self.samples.pop_front() {
            self.last = s;
            s
        } else {
            self.primed = false;
            self.last *= 0.85;
            self.last
        };
        self.far_end.push_back(out);
        while self.far_end.len() > cfg::MAX_PLAYBACK_BUFFER_SAMPLES {
            self.far_end.pop_front();
        }
        out
    }

    fn drain_far_end(&mut self, dst: &mut Vec<f32>, max_samples: usize) {
        dst.clear();
        let n = self.far_end.len().min(max_samples);
        for _ in 0..n {
            if let Some(s) = self.far_end.pop_front() {
                dst.push(s);
            }
        }
    }
}

/// Pure-Rust Normalized Least Mean Squares (NLMS) Acoustic Echo Canceller for Linux / `cpal` fallback.
/// Uses a 512-tap (32 ms at 16 kHz) adaptive FIR filter with double-talk guard and residual echo suppression.
struct NlmsEchoCanceller {
    weights: [f32; Self::TAPS],
    history: [f32; Self::TAPS],
    pos: usize,
    far_env: f32,
    err_env: f32,
}

impl NlmsEchoCanceller {
    const TAPS: usize = 512; // 32 ms at 16 kHz
    const MU: f32 = 0.28;
    const EPS: f32 = 1e-3;

    fn new() -> Self {
        Self {
            weights: [0.0; Self::TAPS],
            history: [0.0; Self::TAPS],
            pos: 0,
            far_env: 0.0,
            err_env: 0.0,
        }
    }

    fn process_sample(&mut self, mic: f32, far: f32) -> f32 {
        self.history[self.pos] = far;

        let mut y = 0.0f32;
        let mut power = 0.0f32;
        let mut idx = self.pos;
        for k in 0..Self::TAPS {
            let x = self.history[idx];
            y += self.weights[k] * x;
            power += x * x;
            idx = (idx + Self::TAPS - 1) & (Self::TAPS - 1);
        }

        let err = mic - y;
        self.far_env = 0.995 * self.far_env + 0.005 * (far * far);
        self.err_env = 0.995 * self.err_env + 0.005 * (err * err);

        // Adapt weights when far-end speaker is active and near-end isn't dominating (double-talk guard).
        if power > 1e-5 && err.abs() <= mic.abs() * 1.15 + 0.015 {
            let step = Self::MU * err / (power + Self::EPS);
            let mut idx = self.pos;
            for k in 0..Self::TAPS {
                let x = self.history[idx];
                self.weights[k] = (self.weights[k] + step * x).clamp(-2.0, 2.0);
                idx = (idx + Self::TAPS - 1) & (Self::TAPS - 1);
            }
        }

        self.pos = (self.pos + 1) & (Self::TAPS - 1);

        // Gentle residual echo suppression when far-end is loud and residual is mostly echo tail.
        if self.far_env > 2e-4 && self.err_env < self.far_env * 0.35 {
            err * 0.35
        } else {
            err
        }
    }
}

/// Returns true if the OS explicitly denied microphone permission to this terminal.
pub fn mic_access_denied() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_vpio::mic_denied()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// `Send + Sync` handle for feeding decoded remote audio into the speaker queue.
#[derive(Clone)]
pub struct VoicePlayback {
    queue: Arc<Mutex<PlaybackBuffer>>,
}

impl VoicePlayback {
    pub fn push_packet(&self, pkt: &[u8]) {
        // Normal 20 ms IMA-ADPCM frames are 163 bytes; cap to prevent allocation spam from malformed peers.
        if pkt.len() > 512 {
            return;
        }
        let samples = decode_adpcm(pkt);
        if samples.is_empty() {
            return;
        }
        if let Ok(mut q) = self.queue.lock() {
            q.push(&samples);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_vpio {
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use tokio::sync::mpsc;

    use super::{PlaybackBuffer, encode_adpcm};
    use crate::config::audio as cfg;

    type CaptureCb = extern "C" fn(*mut c_void, *const f32, u32);
    type RenderCb = extern "C" fn(*mut c_void, *mut f32, u32);

    unsafe extern "C" {
        fn tg_mic_denied() -> bool;
        fn tg_vpio_start(
            sample_rate: f64,
            capture_cb: CaptureCb,
            render_cb: RenderCb,
            user_ctx: *mut c_void,
        ) -> *mut c_void;
        fn tg_vpio_poll_device_change(handle: *mut c_void);
        fn tg_vpio_stop(handle: *mut c_void);
    }

    pub fn mic_denied() -> bool {
        unsafe { tg_mic_denied() }
    }

    struct VpioContext {
        tx: mpsc::Sender<Vec<u8>>,
        muted: Arc<AtomicBool>,
        capture_buf: Mutex<Vec<i16>>,
        playback: Arc<Mutex<PlaybackBuffer>>,
    }

    extern "C" fn on_capture(ctx: *mut c_void, samples: *const f32, count: u32) {
        if ctx.is_null() || samples.is_null() || count == 0 {
            return;
        }
        let ctx = unsafe { &*(ctx as *const VpioContext) };
        if ctx.muted.load(Ordering::Relaxed) {
            if let Ok(mut buf) = ctx.capture_buf.try_lock() {
                buf.clear();
            }
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts(samples, count as usize) };
        if let Ok(mut buf) = ctx.capture_buf.try_lock() {
            for &s in slice {
                buf.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
                if buf.len() >= cfg::FRAME_SAMPLES {
                    let _ = ctx.tx.try_send(encode_adpcm(&buf[..cfg::FRAME_SAMPLES]));
                    buf.drain(..cfg::FRAME_SAMPLES);
                }
            }
        }
    }

    extern "C" fn on_render(ctx: *mut c_void, samples: *mut f32, count: u32) {
        if ctx.is_null() || samples.is_null() || count == 0 {
            return;
        }
        let ctx = unsafe { &*(ctx as *const VpioContext) };
        let out = unsafe { std::slice::from_raw_parts_mut(samples, count as usize) };
        if let Ok(mut q) = ctx.playback.try_lock() {
            for slot in out.iter_mut() {
                *slot = q.next_sample();
            }
        } else {
            out.fill(0.0);
        }
    }

    pub struct MacOsVpio {
        handle: NonNull<c_void>,
        ctx: *mut VpioContext,
    }

    impl MacOsVpio {
        pub fn start(
            tx: mpsc::Sender<Vec<u8>>,
            muted: Arc<AtomicBool>,
            playback: Arc<Mutex<PlaybackBuffer>>,
        ) -> Option<Self> {
            let ctx = Box::into_raw(Box::new(VpioContext {
                tx,
                muted,
                capture_buf: Mutex::new(Vec::with_capacity(cfg::FRAME_SAMPLES * 2)),
                playback,
            }));
            let raw = unsafe {
                tg_vpio_start(
                    cfg::SAMPLE_RATE as f64,
                    on_capture,
                    on_render,
                    ctx as *mut c_void,
                )
            };
            match NonNull::new(raw) {
                Some(handle) => Some(Self { handle, ctx }),
                None => {
                    unsafe { drop(Box::from_raw(ctx)) };
                    None
                }
            }
        }
        pub fn poll_device_change(&self) {
            unsafe { tg_vpio_poll_device_change(self.handle.as_ptr()) }
        }
    }

    impl Drop for MacOsVpio {
        fn drop(&mut self) {
            // Synchronously stops & disposes the AudioUnit before freeing callback context.
            unsafe {
                tg_vpio_stop(self.handle.as_ptr());
                drop(Box::from_raw(self.ctx));
            }
        }
    }
}

/// Keeps native OS audio streams alive on the caller thread (`cpal::Stream` is `!Send` on macOS).
pub struct VoiceEngine {
    #[cfg(target_os = "macos")]
    _vpio: Option<macos_vpio::MacOsVpio>,
    _in_stream: Option<Stream>,
    _out_stream: Option<Stream>,
}

impl VoiceEngine {
    pub fn start(
        tx_audio: mpsc::Sender<Vec<u8>>,
        muted: Arc<AtomicBool>,
    ) -> Result<(Self, VoicePlayback)> {
        let queue = Arc::new(Mutex::new(PlaybackBuffer::new()));

        // On macOS, prefer native CoreAudio VoiceProcessingIO for hardware AEC, noise suppression, and AGC.
        #[cfg(target_os = "macos")]
        if let Some(vpio) =
            macos_vpio::MacOsVpio::start(tx_audio.clone(), Arc::clone(&muted), Arc::clone(&queue))
        {
            return Ok((
                Self {
                    _vpio: Some(vpio),
                    _in_stream: None,
                    _out_stream: None,
                },
                VoicePlayback { queue },
            ));
        }

        let host = cpal::default_host();
        let in_stream = host
            .default_input_device()
            .and_then(|dev| build_input_stream(&dev, tx_audio, muted, Arc::clone(&queue)).ok());
        let out_stream = host
            .default_output_device()
            .and_then(|dev| build_output_stream(&dev, Arc::clone(&queue)).ok());

        if let Some(s) = &in_stream {
            let _ = s.play();
        }
        if let Some(s) = &out_stream {
            let _ = s.play();
        }

        Ok((
            Self {
                #[cfg(target_os = "macos")]
                _vpio: None,
                _in_stream: in_stream,
                _out_stream: out_stream,
            },
            VoicePlayback { queue },
        ))
    }

    /// Re-binds macOS CoreAudio VoiceProcessingIO if the user plugged/unplugged AirPods or a headset.
    pub fn poll_device_change(&self) {
        #[cfg(target_os = "macos")]
        if let Some(vpio) = &self._vpio {
            vpio.poll_device_change();
        }
    }
}

fn build_input_stream(
    dev: &cpal::Device,
    tx: mpsc::Sender<Vec<u8>>,
    muted: Arc<AtomicBool>,
    playback_ref: Arc<Mutex<PlaybackBuffer>>,
) -> Result<Stream> {
    let default_cfg = dev.default_input_config().context("no default mic config")?;
    let sample_rate = default_cfg.sample_rate().0;
    let channels = default_cfg.channels() as usize;
    let stream_cfg: StreamConfig = default_cfg.clone().into();

    // Boxcar anti-aliasing downsampler + pure-Rust NLMS Acoustic Echo Canceller (Linux / fallback).
    let mut resamp_phase = 0.0f64;
    let mut accum = 0.0f32;
    let mut accum_n = 0u32;
    let step = sample_rate as f64 / cfg::SAMPLE_RATE as f64;
    let mut mic_frame = Vec::<f32>::with_capacity(cfg::FRAME_SAMPLES);
    let mut far_frame = Vec::<f32>::with_capacity(cfg::FRAME_SAMPLES);
    let mut pcm_out = Vec::<i16>::with_capacity(cfg::FRAME_SAMPLES);
    let mut aec = NlmsEchoCanceller::new();

    let mut push_mono = move |mono: f32| {
        if muted.load(Ordering::Relaxed) {
            accum = 0.0;
            accum_n = 0;
            mic_frame.clear();
            return;
        }
        accum += mono;
        accum_n += 1;
        resamp_phase += 1.0;
        if resamp_phase >= step {
            resamp_phase -= step;
            let avg = accum / accum_n.max(1) as f32;
            accum = 0.0;
            accum_n = 0;
            mic_frame.push(avg);
            if mic_frame.len() >= cfg::FRAME_SAMPLES {
                far_frame.clear();
                if let Ok(mut pb) = playback_ref.try_lock() {
                    pb.drain_far_end(&mut far_frame, cfg::FRAME_SAMPLES);
                }
                pcm_out.clear();
                for (i, &m) in mic_frame.iter().enumerate() {
                    let far = far_frame.get(i).copied().unwrap_or(0.0);
                    let clean = aec.process_sample(m, far);
                    pcm_out.push((clean.clamp(-1.0, 1.0) * 32767.0) as i16);
                }
                let _ = tx.try_send(encode_adpcm(&pcm_out));
                mic_frame.clear();
            }
        }
    };

    let err_fn = |_| {};
    let stream = match default_cfg.sample_format() {
        SampleFormat::F32 => dev.build_input_stream(
            &stream_cfg,
            move |data: &[f32], _| {
                for ch in data.chunks(channels) {
                    push_mono(ch[0]);
                }
            },
            err_fn,
            None,
        )?,
        SampleFormat::I16 => dev.build_input_stream(
            &stream_cfg,
            move |data: &[i16], _| {
                for ch in data.chunks(channels) {
                    push_mono(ch[0] as f32 / 32768.0);
                }
            },
            err_fn,
            None,
        )?,
        _ => anyhow::bail!("unsupported mic sample format"),
    };
    Ok(stream)
}

fn build_output_stream(
    dev: &cpal::Device,
    queue: Arc<Mutex<PlaybackBuffer>>,
) -> Result<Stream> {
    let default_cfg = dev
        .default_output_config()
        .context("no default speaker config")?;
    let sample_rate = default_cfg.sample_rate().0;
    let channels = default_cfg.channels() as usize;
    let stream_cfg: StreamConfig = default_cfg.clone().into();

    // Linearly interpolated upsampler from 16 kHz voice to hardware sample rate.
    let step = cfg::SAMPLE_RATE as f64 / sample_rate as f64;
    let mut phase = 0.0f64;
    let mut prev = 0.0f32;
    let mut curr = 0.0f32;

    let mut next_sample = move || -> f32 {
        phase += step;
        while phase >= 1.0 {
            phase -= 1.0;
            prev = curr;
            if let Ok(mut q) = queue.try_lock() {
                curr = q.next_sample();
            } else {
                curr *= 0.85;
            }
        }
        prev + (curr - prev) * phase as f32
    };

    let err_fn = |_| {};
    let stream = match default_cfg.sample_format() {
        SampleFormat::F32 => dev.build_output_stream(
            &stream_cfg,
            move |data: &mut [f32], _| {
                for ch in data.chunks_mut(channels) {
                    let s = next_sample();
                    ch.fill(s);
                }
            },
            err_fn,
            None,
        )?,
        SampleFormat::I16 => dev.build_output_stream(
            &stream_cfg,
            move |data: &mut [i16], _| {
                for ch in data.chunks_mut(channels) {
                    let s = (next_sample().clamp(-1.0, 1.0) * 32767.0) as i16;
                    ch.fill(s);
                }
            },
            err_fn,
            None,
        )?,
        _ => anyhow::bail!("unsupported speaker sample format"),
    };
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_codec_roundtrips_cleanly() {
        let pcm: Vec<i16> = (0..cfg::FRAME_SAMPLES)
            .map(|i| ((i as f32 * 0.17).sin() * 14000.0) as i16)
            .collect();
        let encoded = encode_adpcm(&pcm);
        let decoded = decode_adpcm(&encoded);
        assert!(decoded.len() >= pcm.len());
        let mse: f32 = pcm
            .iter()
            .zip(decoded.iter())
            .map(|(&a, &b)| {
                let d = a as f32 - b * 32768.0;
                d * d
            })
            .sum::<f32>()
            / pcm.len() as f32;
        assert!(mse.sqrt() < 900.0, "ADPCM RMS too high: {}", mse.sqrt());
    }

    #[test]
    fn playback_buffer_prefills_and_decays_smoothly() {
        let mut pb = PlaybackBuffer::new();
        // Below jitter prefill threshold -> stays silent.
        pb.push(&vec![0.5; cfg::JITTER_PREFILL_SAMPLES / 2]);
        assert_eq!(pb.next_sample(), 0.0);
        // Reaching prefill threshold -> starts delivering samples.
        pb.push(&vec![0.5; cfg::JITTER_PREFILL_SAMPLES / 2]);
        assert!((pb.next_sample() - 0.5).abs() < 1e-6);
        // Draining all remaining samples -> decays smoothly without jumping straight to 0.
        for _ in 1..cfg::JITTER_PREFILL_SAMPLES {
            let _ = pb.next_sample();
        }
        let decay1 = pb.next_sample();
        let decay2 = pb.next_sample();
        assert!(decay1 > 0.3 && decay1 < 0.5);
        assert!(decay2 > 0.0 && decay2 < decay1);
    }

    #[test]
    fn nlms_aec_attenuates_delayed_speaker_echo() {
        let mut aec = NlmsEchoCanceller::new();
        let delay = 64usize;
        let total = 16_000usize; // 1.0 s at 16 kHz
        let mut far = vec![0.0f32; total];
        // Broadband pseudo-noise + speech-band tones for fast NLMS convergence.
        let mut lcg = 0x1234_5678u32;
        for (i, slot) in far.iter_mut().enumerate() {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = ((lcg >> 16) as f32 / 32768.0 - 1.0) * 0.25;
            let tone = (i as f32 * 0.13).sin() * 0.2;
            *slot = noise + tone;
        }

        let mut in_energy = 0.0f64;
        let mut out_energy = 0.0f64;
        for i in 0..total {
            let echo = if i >= delay { far[i - delay] * 0.55 } else { 0.0 };
            let out = aec.process_sample(echo, far[i]);
            if i >= total / 2 {
                in_energy += (echo as f64) * (echo as f64);
                out_energy += (out as f64) * (out as f64);
            }
        }
        let erle_db = 10.0 * (in_energy / out_energy.max(1e-12)).log10();
        assert!(erle_db > 15.0, "NLMS ERLE too low: {erle_db:.1} dB");
    }
}
