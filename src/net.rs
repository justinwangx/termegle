//! Outbound-only post-quantum E2EE binary WebSocket media transport & matchmaking client.
//!
//! Security properties:
//! - Single outbound TLS WebSocket (`wss://termegle.com/ws`): zero local UDP sockets, zero IP leaks
//! - Challenge-response client attestation (`HMAC-SHA256`) + mandatory X OAuth token
//! - Zero-ECC Post-Quantum Hybrid E2EE: **HQC-192** (code-based, NIST FIPS 207) + **ML-KEM-768**
//!   (lattice-based, NIST FIPS 203) combined via SHA-256 into directional **ChaCha20-Poly1305** AEAD keys
//! - Anti-replay monotonic packet counters; plaintext media frames are never sent or accepted
//! - Strict JPEG header dimension bounds (`<= 384x216`) to prevent decompression bombs

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use jpeg_encoder::{ColorType, Encoder};
use pqcrypto_hqc::hqc192;
use pqcrypto_mlkem::mlkem768;
use pqcrypto_traits::kem::{Ciphertext as _, PublicKey as _, SharedSecret as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::audio::{VoiceEngine, VoicePlayback};
use crate::auth::is_valid_handle;
use crate::config::net as cfg;
use crate::frame::Frame;

type HmacSha256 = Hmac<Sha256>;

/// Matchmaking room queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    /// Global random pool (X sign-in required).
    Global,
    /// 1st-degree X mutuals (`A <-> B`).
    Mutuals,
    /// 2nd-degree X mutuals-of-mutuals (`A <-> M <-> B`).
    Fof,
}

/// Client -> Server JSON signaling messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Join {
        protocol: u32,
        queue: QueueKind,
        token: Option<String>,
        proof: Option<String>,
    },
    KeyExchange {
        room_id: String,
        pub_key: String,
    },
    Skip,
    Block {
        room_id: Option<String>,
    },
    Report {
        reason: Option<String>,
        room_id: Option<String>,
    },
}

/// Server -> Client JSON signaling messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Challenge {
        nonce: String,
        #[allow(dead_code)]
        min_protocol: u32,
    },
    Waiting {
        online: usize,
        #[allow(dead_code)]
        waiting: usize,
    },
    Matched {
        room_id: String,
        role: String,
        peer_handle: Option<String>,
        #[serde(default)]
        is_mutual: bool,
        #[serde(default)]
        via_handle: Option<String>,
        #[serde(default)]
        media_token: Option<String>,
    },
    KeyExchange {
        room_id: String,
        pub_key: String,
    },
    PeerLeft {
        #[serde(default)]
        online: Option<usize>,
    },
    Error {
        message: String,
    },
}

/// Live connection state displayed by the TUI.
#[derive(Clone, Debug)]
pub enum SessionState {
    Connecting,
    Waiting {
        online: usize,
        #[allow(dead_code)]
        waiting: usize,
    },
    Connected {
        room_id: String,
        peer_handle: Option<String>,
        is_mutual: bool,
        via_handle: Option<String>,
    },
    Error(String),
}

/// Connection configuration.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub server_url: String,
    pub queue: QueueKind,
    pub token: Option<String>,
    pub enable_audio: bool,
    pub video_fps: u32,
}

enum Control {
    Skip,
    Block(String),
    Report { room_id: String, reason: String },
    Shutdown,
}

/// Pending post-quantum hybrid key exchange state (`HQC-192 + ML-KEM-768`).
enum PendingPqKex {
    /// Caller generated ephemeral HQC-192 + ML-KEM-768 keypairs and awaits callee's ciphertexts.
    Caller {
        room_id: String,
        hqc_sk: hqc192::SecretKey,
        mlkem_sk: mlkem768::SecretKey,
    },
    /// Callee awaits caller's concatenated `[hqc_pk | mlkem_pk]` to encapsulate both.
    Callee { room_id: String },
}

struct E2eeSession {
    send_cipher: ChaCha20Poly1305,
    recv_cipher: ChaCha20Poly1305,
    send_counter: u64,
    last_recv_counter: Option<u64>,
}

impl E2eeSession {
    fn derive(room_id: &str, is_caller: bool, ss_hqc: &[u8], ss_mlkem: &[u8]) -> Self {
        let mut h_caller = Sha256::new();
        h_caller.update(b"termegle-pq-e2ee-v3:caller:");
        h_caller.update(room_id.as_bytes());
        h_caller.update(ss_hqc);
        h_caller.update(ss_mlkem);
        let k_caller: [u8; 32] = h_caller.finalize().into();

        let mut h_callee = Sha256::new();
        h_callee.update(b"termegle-pq-e2ee-v3:callee:");
        h_callee.update(room_id.as_bytes());
        h_callee.update(ss_hqc);
        h_callee.update(ss_mlkem);
        let k_callee: [u8; 32] = h_callee.finalize().into();

        let (send_key, recv_key) = if is_caller {
            (k_caller, k_callee)
        } else {
            (k_callee, k_caller)
        };

        Self {
            send_cipher: ChaCha20Poly1305::new(&send_key.into()),
            recv_cipher: ChaCha20Poly1305::new(&recv_key.into()),
            send_counter: 0,
            last_recv_counter: None,
        }
    }

    fn encrypt(&mut self, plaintext: &[u8]) -> Option<Vec<u8>> {
        let ctr = self.send_counter;
        self.send_counter = self.send_counter.checked_add(1)?;
        let nonce_bytes = make_nonce(ctr);
        let ct = self
            .send_cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
            .ok()?;
        let mut out = Vec::with_capacity(1 + 8 + ct.len());
        out.push(cfg::FRAME_TYPE_ENCRYPTED);
        out.extend_from_slice(&ctr.to_be_bytes());
        out.extend_from_slice(&ct);
        Some(out)
    }

    fn decrypt(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 1 + 8 + 16 || packet[0] != cfg::FRAME_TYPE_ENCRYPTED {
            return None;
        }
        let ctr = u64::from_be_bytes(packet[1..9].try_into().ok()?);
        if let Some(prev) = self.last_recv_counter {
            if ctr <= prev {
                return None; // Reject replayed or out-of-order packets.
            }
        }
        let nonce_bytes = make_nonce(ctr);
        let pt = self
            .recv_cipher
            .decrypt(Nonce::from_slice(&nonce_bytes), &packet[9..])
            .ok()?;
        self.last_recv_counter = Some(ctr);
        Some(pt)
    }
}

fn make_nonce(counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..12].copy_from_slice(&counter.to_be_bytes());
    n
}

fn pq_caller_init(room_id: String) -> (PendingPqKex, String) {
    let (hqc_pk, hqc_sk) = hqc192::keypair();
    let (mlkem_pk, mlkem_sk) = mlkem768::keypair();
    let mut combined = Vec::with_capacity(hqc192::public_key_bytes() + mlkem768::public_key_bytes());
    combined.extend_from_slice(hqc_pk.as_bytes());
    combined.extend_from_slice(mlkem_pk.as_bytes());
    (
        PendingPqKex::Caller {
            room_id,
            hqc_sk,
            mlkem_sk,
        },
        B64_STD.encode(&combined),
    )
}

fn pq_callee_encapsulate(room_id: &str, payload_b64: &str) -> Option<(E2eeSession, String)> {
    let raw = B64_STD.decode(payload_b64.as_bytes()).ok()?;
    let hqc_len = hqc192::public_key_bytes();
    let mlkem_len = mlkem768::public_key_bytes();
    if raw.len() != hqc_len + mlkem_len {
        return None;
    }
    let hqc_pk = hqc192::PublicKey::from_bytes(&raw[..hqc_len]).ok()?;
    let mlkem_pk = mlkem768::PublicKey::from_bytes(&raw[hqc_len..]).ok()?;
    let (ss_hqc, ct_hqc) = hqc192::encapsulate(&hqc_pk);
    let (ss_mlkem, ct_mlkem) = mlkem768::encapsulate(&mlkem_pk);

    let mut ct_combined =
        Vec::with_capacity(hqc192::ciphertext_bytes() + mlkem768::ciphertext_bytes());
    ct_combined.extend_from_slice(ct_hqc.as_bytes());
    ct_combined.extend_from_slice(ct_mlkem.as_bytes());

    let session = E2eeSession::derive(room_id, false, ss_hqc.as_bytes(), ss_mlkem.as_bytes());
    Some((session, B64_STD.encode(&ct_combined)))
}

fn pq_caller_decapsulate(
    room_id: &str,
    hqc_sk: &hqc192::SecretKey,
    mlkem_sk: &mlkem768::SecretKey,
    payload_b64: &str,
) -> Option<E2eeSession> {
    let raw = B64_STD.decode(payload_b64.as_bytes()).ok()?;
    let hqc_len = hqc192::ciphertext_bytes();
    let mlkem_len = mlkem768::ciphertext_bytes();
    if raw.len() != hqc_len + mlkem_len {
        return None;
    }
    let ct_hqc = hqc192::Ciphertext::from_bytes(&raw[..hqc_len]).ok()?;
    let ct_mlkem = mlkem768::Ciphertext::from_bytes(&raw[hqc_len..]).ok()?;
    let ss_hqc = hqc192::decapsulate(&ct_hqc, hqc_sk);
    let ss_mlkem = mlkem768::decapsulate(&ct_mlkem, mlkem_sk);
    Some(E2eeSession::derive(
        room_id,
        true,
        ss_hqc.as_bytes(),
        ss_mlkem.as_bytes(),
    ))
}

fn compute_client_proof(nonce: &str, token: &str) -> Option<String> {
    let key = option_env!("TERMEGLE_CLIENT_KEY")?;
    if key.is_empty() {
        return None;
    }
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key.as_bytes()).ok()?;
    let msg = format!("termegle-v{}:{nonce}:{token}", cfg::PROTOCOL_VERSION);
    mac.update(msg.as_bytes());
    Some(B64_URL.encode(mac.finalize().into_bytes()))
}

fn sanitize_handle(h: Option<String>) -> Option<String> {
    h.filter(|s| is_valid_handle(s))
}

/// Handle to the background network + voice session.
pub struct PeerSession {
    state: Arc<Mutex<SessionState>>,
    remote_frame: Arc<Mutex<Option<Frame>>>,
    local_slot: Arc<Mutex<Option<Vec<u8>>>>,
    ctrl_tx: mpsc::UnboundedSender<Control>,
    muted: Arc<AtomicBool>,
    audio_enabled: bool,
    _voice: Option<VoiceEngine>,
    send_scratch: Frame,
    last_sent: Instant,
    send_interval: Duration,
}

impl PeerSession {
    pub fn start(cfg_in: SessionConfig) -> Result<Self> {
        let state = Arc::new(Mutex::new(SessionState::Connecting));
        let remote_frame = Arc::new(Mutex::new(None));
        let local_slot = Arc::new(Mutex::new(None));
        let muted = Arc::new(AtomicBool::new(false));
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(32);

        let audio_enabled = cfg_in.enable_audio;
        let (voice, playback) = if audio_enabled {
            match VoiceEngine::start(audio_tx, Arc::clone(&muted)) {
                Ok((engine, pb)) => (Some(engine), Some(pb)),
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };

        let st = Arc::clone(&state);
        let rf = Arc::clone(&remote_frame);
        let ls = Arc::clone(&local_slot);
        let fps = cfg_in.video_fps.clamp(5, cfg::MAX_VIDEO_FPS);

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
                .expect("tokio runtime");
            rt.block_on(run_network_loop(
                cfg_in, st, rf, ls, ctrl_rx, audio_rx, playback,
            ));
        });

        Ok(Self {
            state,
            remote_frame,
            local_slot,
            ctrl_tx,
            muted,
            audio_enabled,
            _voice: voice,
            send_scratch: Frame::new(cfg::SEND_WIDTH, cfg::SEND_HEIGHT),
            last_sent: Instant::now() - Duration::from_secs(1),
            send_interval: Duration::from_secs_f64(1.0 / fps as f64),
        })
    }

    pub fn state(&self) -> SessionState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or(SessionState::Connecting)
    }

    pub fn take_remote_frame(&self) -> Option<Frame> {
        self.remote_frame.lock().ok().and_then(|mut g| g.take())
    }

    pub fn skip(&self) {
        let _ = self.ctrl_tx.send(Control::Skip);
    }

    pub fn block(&self, room_id: String) {
        let _ = self.ctrl_tx.send(Control::Block(room_id));
    }

    pub fn report(&self, room_id: String, reason: String) {
        let _ = self.ctrl_tx.send(Control::Report { room_id, reason });
    }

    pub fn toggle_mute(&self) {
        if self.audio_enabled {
            let prev = self.muted.load(Ordering::Relaxed);
            self.muted.store(!prev, Ordering::Relaxed);
        }
    }

    pub fn is_muted(&self) -> bool {
        !self.audio_enabled || self.muted.load(Ordering::Relaxed)
    }

    pub fn poll_audio(&self) {
        if let Some(v) = &self._voice {
            v.poll_device_change();
        }
    }

    /// Compresses and queues a local frame at the user's chosen resolution scale.
    pub fn publish_frame(&mut self, frame: &Frame, res_scale: f32) {
        if self.last_sent.elapsed() < self.send_interval
            || frame.width == 0
            || frame.height == 0
        {
            return;
        }
        self.last_sent = Instant::now();

        let send_w = ((cfg::SEND_WIDTH as f32 * res_scale).round() as usize)
            .clamp(96, cfg::SEND_WIDTH)
            & !1;
        let send_h = ((cfg::SEND_HEIGHT as f32 * res_scale).round() as usize)
            .clamp(54, cfg::SEND_HEIGHT)
            & !1;
        frame.resize_box_into(&mut self.send_scratch, send_w, send_h);

        let mut packet = Vec::with_capacity(12 * 1024);
        packet.push(cfg::FRAME_TYPE_VIDEO);
        let encoder = Encoder::new(&mut packet, cfg::JPEG_QUALITY);
        if encoder
            .encode(
                &self.send_scratch.data,
                send_w as u16,
                send_h as u16,
                ColorType::Rgb,
            )
            .is_ok()
        {
            if let Ok(mut slot) = self.local_slot.lock() {
                *slot = Some(packet);
            }
        }
    }
}

impl Drop for PeerSession {
    fn drop(&mut self) {
        let _ = self.ctrl_tx.send(Control::Shutdown);
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

fn media_ws_url(server_ws_url: &str, room_id: &str, token: &str) -> String {
    let base = if let Some(idx) = server_ws_url.find("://") {
        let after = &server_ws_url[idx + 3..];
        if let Some(slash) = after.find('/') {
            &server_ws_url[..idx + 3 + slash]
        } else {
            server_ws_url
        }
    } else {
        server_ws_url
    };
    format!("{base}/room/{room_id}?token={token}")
}

fn handle_encrypted_binary(
    data: &[u8],
    e2ee: &mut Option<E2eeSession>,
    remote_frame: &Arc<Mutex<Option<Frame>>>,
    playback: &Option<VoicePlayback>,
) {
    if let Some(sec) = e2ee.as_mut() {
        if let Some(pt) = sec.decrypt(data) {
            if pt.len() > 1 {
                match pt[0] {
                    cfg::FRAME_TYPE_VIDEO => {
                        if let Some(frame) = decode_jpeg(&pt[1..]) {
                            if let Ok(mut slot) = remote_frame.lock() {
                                *slot = Some(frame);
                            }
                        }
                    }
                    cfg::FRAME_TYPE_AUDIO => {
                        if let Some(pb) = playback {
                            pb.push_packet(&pt[1..]);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn run_network_loop(
    cfg_in: SessionConfig,
    state: Arc<Mutex<SessionState>>,
    remote_frame: Arc<Mutex<Option<Frame>>>,
    local_slot: Arc<Mutex<Option<Vec<u8>>>>,
    mut ctrl_rx: mpsc::UnboundedReceiver<Control>,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
    playback: Option<VoicePlayback>,
) {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ws = match tokio_tungstenite::connect_async(&cfg_in.server_url).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            set_state(&state, SessionState::Error(format!("connect failed: {e}")));
            return;
        }
    };
    let (mut ws_tx, mut ws_rx) = ws.split();

    let mut pending_kex: Option<PendingPqKex> = None;
    let mut e2ee: Option<E2eeSession> = None;
    let mut media_tx: Option<futures_util::stream::SplitSink<WsStream, Message>> = None;
    let mut media_rx: Option<futures_util::stream::SplitStream<WsStream>> = None;
    let mut pending_media: Option<(String, tokio::sync::oneshot::Receiver<Option<WsStream>>)> =
        None;
    let mut active_room_id: Option<String> = None;
    let mut use_media_socket = false;
    let mut last_online: usize = 1;

    let mut video_tick = tokio::time::interval(Duration::from_millis(25));
    video_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = video_tick.tick(), if e2ee.is_some() => {
                let pkt = local_slot.lock().ok().and_then(|mut g| g.take());
                if let (Some(pkt), Some(sec)) = (pkt, e2ee.as_mut()) {
                    if let Some(enc) = sec.encrypt(&pkt) {
                        if use_media_socket {
                            if let Some(mtx) = media_tx.as_mut() {
                                if mtx.send(Message::Binary(enc.into())).await.is_err() {
                                    media_tx = None;
                                    media_rx = None;
                                }
                            }
                        } else if ws_tx.send(Message::Binary(enc.into())).await.is_err() {
                            set_state(&state, SessionState::Error("connection lost".into()));
                            break;
                        }
                    }
                }
            }

            Some(adpcm) = audio_rx.recv() => {
                if let Some(sec) = e2ee.as_mut() {
                    let mut pkt = Vec::with_capacity(1 + adpcm.len());
                    pkt.push(cfg::FRAME_TYPE_AUDIO);
                    pkt.extend_from_slice(&adpcm);
                    if let Some(enc) = sec.encrypt(&pkt) {
                        if use_media_socket {
                            if let Some(mtx) = media_tx.as_mut() {
                                let _ = mtx.send(Message::Binary(enc.into())).await;
                            }
                        } else {
                            let _ = ws_tx.send(Message::Binary(enc.into())).await;
                        }
                    }
                }
            }

            res = async {
                (&mut pending_media.as_mut().unwrap().1).await
            }, if pending_media.is_some() => {
                let expected_room = pending_media.take().map(|(r, _)| r);
                if expected_room == active_room_id {
                    if let Ok(Some(mws)) = res {
                        let (mtx, mrx) = mws.split();
                        media_tx = Some(mtx);
                        media_rx = Some(mrx);
                    } else {
                        // Fall back to signaling WS if dedicated RoomDO socket could not connect.
                        use_media_socket = false;
                    }
                }
            }

            mmsg = async {
                media_rx.as_mut().unwrap().next().await
            }, if media_rx.is_some() => {
                match mmsg {
                    Some(Ok(Message::Binary(data))) if data.len() > 25 => {
                        handle_encrypted_binary(&data, &mut e2ee, &remote_frame, &playback);
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if let Some(mtx) = media_tx.as_mut() {
                            let _ = mtx.send(Message::Pong(p)).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        media_tx = None;
                        media_rx = None;
                    }
                    _ => {}
                }
            }

            Some(ctrl) = ctrl_rx.recv() => {
                match ctrl {
                    Control::Skip => {
                        pending_kex = None;
                        e2ee = None;
                        active_room_id = None;
                        use_media_socket = false;
                        pending_media = None;
                        if let Some(mut mtx) = media_tx.take() {
                            let _ = mtx.close().await;
                        }
                        media_rx = None;
                        if let Some(pb) = &playback {
                            pb.clear();
                        }
                        if let Ok(txt) = serde_json::to_string(&ClientMsg::Skip) {
                            let _ = ws_tx.send(Message::Text(txt.into())).await;
                        }
                    }
                    Control::Block(target_room) => {
                        let leaving_current = active_room_id.as_deref() == Some(target_room.as_str());
                        if leaving_current {
                            pending_kex = None;
                            e2ee = None;
                            active_room_id = None;
                            use_media_socket = false;
                            pending_media = None;
                            if let Some(mut mtx) = media_tx.take() {
                                let _ = mtx.close().await;
                            }
                            media_rx = None;
                            if let Some(pb) = &playback {
                                pb.clear();
                            }
                        }
                        let msg = ClientMsg::Block {
                            room_id: Some(target_room),
                        };
                        if let Ok(txt) = serde_json::to_string(&msg) {
                            let _ = ws_tx.send(Message::Text(txt.into())).await;
                        }
                    }
                    Control::Report { room_id: target_room, reason } => {
                        let leaving_current = active_room_id.as_deref() == Some(target_room.as_str());
                        if leaving_current {
                            pending_kex = None;
                            e2ee = None;
                            active_room_id = None;
                            use_media_socket = false;
                            pending_media = None;
                            if let Some(mut mtx) = media_tx.take() {
                                let _ = mtx.close().await;
                            }
                            media_rx = None;
                            if let Some(pb) = &playback {
                                pb.clear();
                            }
                        }
                        let msg = ClientMsg::Report {
                            reason: (!reason.trim().is_empty()).then_some(reason),
                            room_id: Some(target_room),
                        };
                        if let Ok(txt) = serde_json::to_string(&msg) {
                            let _ = ws_tx.send(Message::Text(txt.into())).await;
                        }
                    }
                    Control::Shutdown => {
                        if let Some(mut mtx) = media_tx.take() {
                            let _ = mtx.close().await;
                        }
                        let _ = ws_tx.close().await;
                        break;
                    }
                }
            }

            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(srv) = serde_json::from_str::<ServerMsg>(&txt) {
                            match srv {
                                ServerMsg::Challenge { nonce, .. } => {
                                    let proof = cfg_in
                                        .token
                                        .as_deref()
                                        .and_then(|t| compute_client_proof(&nonce, t));
                                    let join = ClientMsg::Join {
                                        protocol: cfg::PROTOCOL_VERSION,
                                        queue: cfg_in.queue,
                                        token: cfg_in.token.clone(),
                                        proof,
                                    };
                                    if let Ok(jtxt) = serde_json::to_string(&join) {
                                        let _ = ws_tx.send(Message::Text(jtxt.into())).await;
                                    }
                                }
                                ServerMsg::Waiting { online, waiting } => {
                                    last_online = online.max(1);
                                    pending_kex = None;
                                    e2ee = None;
                                    active_room_id = None;
                                    use_media_socket = false;
                                    pending_media = None;
                                    if let Some(mut mtx) = media_tx.take() {
                                        let _ = mtx.close().await;
                                    }
                                    media_rx = None;
                                    if let Some(pb) = &playback {
                                        pb.clear();
                                    }
                                    set_state(&state, SessionState::Waiting { online, waiting });
                                }
                                ServerMsg::Matched {
                                    room_id,
                                    role,
                                    peer_handle,
                                    is_mutual,
                                    via_handle,
                                    media_token,
                                } => {
                                    e2ee = None;
                                    if let Some(mut mtx) = media_tx.take() {
                                        let _ = mtx.close().await;
                                    }
                                    media_rx = None;
                                    pending_media = None;
                                    active_room_id = Some(room_id.clone());

                                    if let Some(tok) = media_token {
                                        use_media_socket = true;
                                        let url = media_ws_url(&cfg_in.server_url, &room_id, &tok);
                                        let (tx, rx) = tokio::sync::oneshot::channel();
                                        tokio::spawn(async move {
                                            let conn = tokio_tungstenite::connect_async(&url)
                                                .await
                                                .ok()
                                                .map(|(s, _)| s);
                                            let _ = tx.send(conn);
                                        });
                                        pending_media = Some((room_id.clone(), rx));
                                    } else {
                                        use_media_socket = false;
                                    }

                                    if role == "caller" {
                                        let (kex_state, pk_b64) = pq_caller_init(room_id.clone());
                                        pending_kex = Some(kex_state);
                                        let kex = ClientMsg::KeyExchange {
                                            room_id: room_id.clone(),
                                            pub_key: pk_b64,
                                        };
                                        if let Ok(ktxt) = serde_json::to_string(&kex) {
                                            let _ = ws_tx.send(Message::Text(ktxt.into())).await;
                                        }
                                    } else {
                                        pending_kex = Some(PendingPqKex::Callee {
                                            room_id: room_id.clone(),
                                        });
                                    }
                                    set_state(
                                        &state,
                                        SessionState::Connected {
                                            room_id,
                                            peer_handle: sanitize_handle(peer_handle),
                                            is_mutual,
                                            via_handle: sanitize_handle(via_handle),
                                        },
                                    );
                                }
                                ServerMsg::KeyExchange { room_id, pub_key } => {
                                    match pending_kex.take() {
                                        Some(PendingPqKex::Callee { room_id: expected })
                                            if expected == room_id =>
                                        {
                                            if let Some((sec, ct_b64)) =
                                                pq_callee_encapsulate(&room_id, &pub_key)
                                            {
                                                e2ee = Some(sec);
                                                let reply = ClientMsg::KeyExchange {
                                                    room_id,
                                                    pub_key: ct_b64,
                                                };
                                                if let Ok(rtxt) = serde_json::to_string(&reply) {
                                                    let _ =
                                                        ws_tx.send(Message::Text(rtxt.into())).await;
                                                }
                                            }
                                        }
                                        Some(PendingPqKex::Caller {
                                            room_id: expected,
                                            hqc_sk,
                                            mlkem_sk,
                                        }) if expected == room_id => {
                                            e2ee = pq_caller_decapsulate(
                                                &room_id, &hqc_sk, &mlkem_sk, &pub_key,
                                            );
                                        }
                                        other => {
                                            pending_kex = other;
                                        }
                                    }
                                }
                                ServerMsg::PeerLeft { online } => {
                                    if let Some(n) = online {
                                        last_online = n.max(1);
                                    }
                                    pending_kex = None;
                                    e2ee = None;
                                    active_room_id = None;
                                    use_media_socket = false;
                                    pending_media = None;
                                    if let Some(mut mtx) = media_tx.take() {
                                        let _ = mtx.close().await;
                                    }
                                    media_rx = None;
                                    if let Some(pb) = &playback {
                                        pb.clear();
                                    }
                                    set_state(
                                        &state,
                                        SessionState::Waiting {
                                            online: last_online,
                                            waiting: 1,
                                        },
                                    );
                                }
                                ServerMsg::Error { message } => {
                                    set_state(&state, SessionState::Error(message));
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Binary(data))) if data.len() > 25 => {
                        handle_encrypted_binary(&data, &mut e2ee, &remote_frame, &playback);
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = ws_tx.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        set_state(&state, SessionState::Error("server disconnected".into()));
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn decode_jpeg(bytes: &[u8]) -> Option<Frame> {
    let opts = DecoderOptions::default()
        .set_max_width(cfg::MAX_RECV_WIDTH)
        .set_max_height(cfg::MAX_RECV_HEIGHT);
    let mut decoder = JpegDecoder::new_with_options(bytes, opts);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let (w, h) = (info.width as usize, info.height as usize);
    if w == 0 || h == 0 || w > cfg::MAX_RECV_WIDTH || h > cfg::MAX_RECV_HEIGHT {
        return None;
    }
    let pixels = decoder.decode().ok()?;
    if pixels.len() != w * h * 3 {
        return None;
    }
    Some(Frame {
        width: w,
        height: h,
        data: pixels,
    })
}

fn set_state(state: &Arc<Mutex<SessionState>>, next: SessionState) {
    if let Ok(mut g) = state.lock() {
        *g = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_hybrid_hqc192_mlkem768_e2ee_roundtrip_and_replay_protection() {
        let (pending, pk_b64) = pq_caller_init("room-pq-1".into());
        let (mut callee, ct_b64) =
            pq_callee_encapsulate("room-pq-1", &pk_b64).expect("callee encapsulate");

        let mut caller = match pending {
            PendingPqKex::Caller {
                hqc_sk, mlkem_sk, ..
            } => pq_caller_decapsulate("room-pq-1", &hqc_sk, &mlkem_sk, &ct_b64)
                .expect("caller decapsulate"),
            _ => unreachable!(),
        };

        let wire = caller.encrypt(b"\x01hello-pq-frame").unwrap();
        assert_eq!(wire[0], cfg::FRAME_TYPE_ENCRYPTED);
        assert_eq!(callee.decrypt(&wire).unwrap(), b"\x01hello-pq-frame");
        // Replay must be rejected.
        assert!(callee.decrypt(&wire).is_none());
        // Reverse direction uses independent directional key.
        let reply = callee.encrypt(b"\x02hello-pq-voice").unwrap();
        assert_eq!(caller.decrypt(&reply).unwrap(), b"\x02hello-pq-voice");
        // Tampered ciphertext must be rejected.
        let mut wire2 = caller.encrypt(b"\x01frame-2").unwrap();
        let last = wire2.len() - 1;
        wire2[last] ^= 0xff;
        assert!(callee.decrypt(&wire2).is_none());
    }
}
