//! Main interactive application loop connecting Camera -> Portrait -> Preprocessor -> Net -> ratatui TUI.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::{cursor, execute, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::auth::{self, XSession};
use crate::camera::FrameSource;
use crate::config::{capture, theme};
use crate::frame::{Frame, Preprocessor};
use crate::net::{PeerSession, QueueKind, SessionConfig, SessionState};
use crate::portrait::{AutoFramer, Segmenter};
use crate::render::{ColorPalette, RenderMode, RenderOptions, Renderer, Resolution, ascii_hd};
use crate::safety::SafetyGuard;
use crate::ui::{
    ActiveModal, ChromeState, Screen, TUNING_FRAMES, VideoPanes, ViewLayout, draw_chrome,
    resolution_meter, shift_ansi_into,
};

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, terminal::EnterAlternateScreen, cursor::Hide)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        if ascii_hd::supports_kitty_graphics() {
            let mut clean = String::new();
            ascii_hd::delete_kitty_image(&mut clean);
            let _ = stdout.write_all(clean.as_bytes());
        }
        let _ = write!(stdout, "\x1b[0m\x1b[?2026l");
        let _ = execute!(stdout, cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
        let _ = stdout.flush();
    }
}

pub struct AppConfig {
    pub mode: RenderMode,
    pub resolution: Resolution,
    pub palette: ColorPalette,
    pub mirror: bool,
    pub fps: u32,
    pub net: Option<SessionConfig>,
}

struct Toast {
    text: String,
    accent: (u8, u8, u8),
    expires: Instant,
}

pub fn run(
    mut source: Box<dyn FrameSource>,
    mut segmenter: Segmenter,
    cfg: AppConfig,
) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;

    // Dedicated capture thread keeping only the latest frame (zero latency buildup).
    let latest_local: Arc<Mutex<Option<Frame>>> = Arc::new(Mutex::new(None));
    let capture_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let running = Arc::new(AtomicBool::new(true));
    let audio_only = Arc::new(AtomicBool::new(source.is_audio_only()));

    let slot_bg = Arc::clone(&latest_local);
    let err_bg = Arc::clone(&capture_err);
    let running_bg = Arc::clone(&running);
    let audio_only_bg = Arc::clone(&audio_only);
    let cap_thread = std::thread::spawn(move || {
        let mut buf = Frame::new(capture::WIDTH, capture::HEIGHT);
        while running_bg.load(Ordering::Relaxed) {
            match source.next_frame(&mut buf) {
                Ok(()) => {
                    if let Ok(mut guard) = slot_bg.lock() {
                        match guard.as_mut() {
                            Some(dst) => {
                                dst.ensure_size(buf.width, buf.height);
                                dst.data.copy_from_slice(&buf.data);
                            }
                            None => *guard = Some(buf.clone()),
                        }
                    }
                }
                Err(_) if !source.is_audio_only() => {
                    // Camera disconnected mid-session: gracefully degrade to audio-only.
                    source = Box::new(crate::camera::NoCameraSource::new(
                        capture::WIDTH,
                        capture::HEIGHT,
                    ));
                    audio_only_bg.store(true, Ordering::Relaxed);
                }
                Err(e) => {
                    if let Ok(mut eg) = err_bg.lock() {
                        *eg = Some(e.to_string());
                    }
                    running_bg.store(false, Ordering::Relaxed);
                    break;
                }
            }
        }
    });

    let local_only = cfg.net.is_none();
    let mut screen = if local_only {
        Screen::Home
    } else {
        Screen::Intro
    };
    let mut intro_frame = 0usize;
    let mut peer: Option<PeerSession> = None;
    let mut safety = (!local_only).then(SafetyGuard::start);
    let mut nsfw_unhidden = false;
    let mut x_session: Option<XSession> = XSession::load();
    let mut auth_rx: Option<(Option<QueueKind>, std::sync::mpsc::Receiver<Result<XSession>>)> = None;

    let mut framer = AutoFramer::new();
    let mut preproc_local = Preprocessor::new();
    let mut preproc_remote = Preprocessor::new();
    let mut main_renderer = Renderer::new();
    let mut self_renderer = Renderer::new();
    self_renderer.set_image_id(2);

    let mut opts = RenderOptions {
        mode: cfg.mode,
        resolution: cfg.resolution,
        palette: cfg.palette,
    };
    let mut mirror = cfg.mirror;
    let mut pre_muted = false;
    let mut modal = ActiveModal::None;
    let mut tuning_frame: Option<usize> = None;
    let mut was_connected = false;
    let mut user_initiated_leave = false;
    let mut layout = ViewLayout::Split;
    let mut last_audio_only = audio_only.load(Ordering::Relaxed);
    let mut toast: Option<Toast> = if last_audio_only {
        Some(make_toast("NO CAMERA · AUDIO ONLY".into(), theme::TEXT_PRIMARY))
    } else {
        None
    };

    let mut local_frame = Frame::new(0, 0);
    let mut has_local = false;
    let mut remote_frame = Frame::new(0, 0);
    let mut has_remote = false;

    let mut video_out = String::with_capacity(128 * 1024);
    let mut left_buf = String::with_capacity(64 * 1024);
    let mut right_buf = String::with_capacity(64 * 1024);

    let frame_budget =
        Duration::from_secs_f64(1.0 / cfg.fps.clamp(capture::MIN_FPS, capture::MAX_FPS) as f64);

    let mut panes = VideoPanes::default();
    let mut chrome_dirty = true;
    let mut clear_video_pane = false;
    let mut last_state_tag = String::new();
    let mut ui_tick = 0usize;

    while running.load(Ordering::Relaxed) {
        let tick_start = Instant::now();
        ui_tick = ui_tick.wrapping_add(1);

        if let Some(t) = &toast {
            if Instant::now() >= t.expires {
                toast = None;
                chrome_dirty = true;
            }
        }

        if let Some((pending_queue, rx)) = &auth_rx {
            if let Ok(res) = rx.try_recv() {
                let q = *pending_queue;
                auth_rx = None;
                match res {
                    Ok(sess) => {
                        let msg = format!("SIGNED IN · @{}", sess.handle.to_uppercase());
                        x_session = Some(sess.clone());
                        toast = Some(make_toast(msg, theme::ACCENT_GREEN));
                        if let (Some(q), Some(mut net_cfg)) = (q, cfg.net.clone()) {
                            net_cfg.queue = q;
                            net_cfg.token = Some(sess.token);
                            if let Ok(s) = PeerSession::start(net_cfg) {
                                if pre_muted {
                                    s.toggle_mute();
                                }
                                peer = Some(s);
                                has_remote = false;
                                screen = Screen::InCall;
                                clear_video_pane = true;
                            }
                        }
                    }
                    Err(e) => {
                        toast = Some(make_toast(
                            format!("X AUTH · {e}").to_uppercase(),
                            theme::ACCENT_ALERT,
                        ));
                    }
                }
                chrome_dirty = true;
            } else if ui_tick % 6 == 0 {
                chrome_dirty = true;
            }
        }

        // Drain keyboard & resize events non-blockingly.
        while event::poll(Duration::from_millis(0))? {
            match event::read()? {
                Event::Key(k) => {
                    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
                        running.store(false, Ordering::Relaxed);
                        break;
                    }
                    if screen == Screen::Intro {
                        match k.code {
                            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                                running.store(false, Ordering::Relaxed);
                                break;
                            }
                            _ => {
                                screen = Screen::Terms;
                                chrome_dirty = true;
                            }
                        }
                        continue;
                    }
                    if screen == Screen::Terms {
                        match k.code {
                            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                                screen = Screen::Home;
                                if x_session.is_none() && auth_rx.is_none() {
                                    if let Some(net_cfg) = &cfg.net {
                                        let server = net_cfg.server_url.clone();
                                        let (tx, rx) = std::sync::mpsc::channel();
                                        std::thread::spawn(move || {
                                            let _ = tx.send(auth::login_with_x(&server));
                                        });
                                        auth_rx = Some((None, rx));
                                        toast = Some(make_toast(
                                            "OPENED X SIGN-IN IN BROWSER".into(),
                                            theme::ACCENT_GREEN,
                                        ));
                                    }
                                }
                                chrome_dirty = true;
                                clear_video_pane = true;
                            }
                            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                                running.store(false, Ordering::Relaxed);
                                break;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match &mut modal {
                        ActiveModal::Help => {
                            match k.code {
                                KeyCode::Char('?') | KeyCode::Esc => {
                                    modal = ActiveModal::None;
                                    chrome_dirty = true;
                                    clear_video_pane = true;
                                }
                                KeyCode::Char('q') | KeyCode::Char('Q') => {
                                    running.store(false, Ordering::Relaxed);
                                    break;
                                }
                                _ => {}
                            }
                            continue;
                        }
                        ActiveModal::ConfirmBlock { room_id, .. } => {
                            let target_room = room_id.clone();
                            match k.code {
                                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                                    modal = ActiveModal::None;
                                    if let Some(p) = peer.as_ref() {
                                        let in_same_room = matches!(
                                            p.state(),
                                            SessionState::Connected { ref room_id, .. }
                                                if room_id == &target_room
                                        );
                                        p.block(target_room);
                                        if in_same_room {
                                            user_initiated_leave = true;
                                            has_remote = false;
                                            nsfw_unhidden = false;
                                            if let Some(s) = safety.as_mut() {
                                                s.reset();
                                            }
                                            tuning_frame = Some(0);
                                        }
                                        toast = Some(make_toast(
                                            if in_same_room {
                                                "BLOCKED · NEXT"
                                            } else {
                                                "BLOCKED"
                                            }
                                            .into(),
                                            theme::ACCENT_ALERT,
                                        ));
                                    }
                                    chrome_dirty = true;
                                    clear_video_pane = true;
                                }
                                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                                    modal = ActiveModal::None;
                                    chrome_dirty = true;
                                    clear_video_pane = true;
                                }
                                _ => {}
                            }
                            continue;
                        }
                        ActiveModal::ConfirmReport {
                            room_id, reason, ..
                        } => {
                            let target_room = room_id.clone();
                            match k.code {
                                KeyCode::Enter => {
                                    let reason_text = reason.trim().to_string();
                                    modal = ActiveModal::None;
                                    if let Some(p) = peer.as_ref() {
                                        let in_same_room = matches!(
                                            p.state(),
                                            SessionState::Connected { ref room_id, .. }
                                                if room_id == &target_room
                                        );
                                        p.report(target_room, reason_text);
                                        if in_same_room {
                                            user_initiated_leave = true;
                                            has_remote = false;
                                            nsfw_unhidden = false;
                                            if let Some(s) = safety.as_mut() {
                                                s.reset();
                                            }
                                            tuning_frame = Some(0);
                                        }
                                        toast = Some(make_toast(
                                            "REPORTED & BLOCKED".into(),
                                            theme::ACCENT_ALERT,
                                        ));
                                    }
                                    chrome_dirty = true;
                                    clear_video_pane = true;
                                }
                                KeyCode::Esc => {
                                    modal = ActiveModal::None;
                                    chrome_dirty = true;
                                    clear_video_pane = true;
                                }
                                KeyCode::Backspace => {
                                    reason.pop();
                                    chrome_dirty = true;
                                }
                                KeyCode::Char(ch)
                                    if !k.modifiers.contains(KeyModifiers::CONTROL)
                                        && !ch.is_control()
                                        && reason.chars().count() < 160 =>
                                {
                                    reason.push(ch);
                                    chrome_dirty = true;
                                }
                                _ => {}
                            }
                            continue;
                        }
                        ActiveModal::None => {}
                    }
                    match k.code {
                        KeyCode::Char('q') | KeyCode::Char('Q') => {
                            running.store(false, Ordering::Relaxed);
                            break;
                        }
                        KeyCode::Char('?') => {
                            modal = ActiveModal::Help;
                            chrome_dirty = true;
                            clear_video_pane = true;
                        }
                        KeyCode::Esc => {
                            if screen == Screen::Home {
                                running.store(false, Ordering::Relaxed);
                                break;
                            }
                        }
                        KeyCode::Enter | KeyCode::Char('1') | KeyCode::Char('2') | KeyCode::Char('3') => {
                            if screen == Screen::Home {
                                let target_q = match k.code {
                                    KeyCode::Char('1') => QueueKind::Global,
                                    KeyCode::Char('2') => QueueKind::Mutuals,
                                    KeyCode::Char('3') => QueueKind::Fof,
                                    _ => cfg
                                        .net
                                        .as_ref()
                                        .map(|n| n.queue)
                                        .unwrap_or(QueueKind::Global),
                                };
                                if let Some(mut net_cfg) = cfg.net.clone() {
                                    if let Some(sess) = &x_session {
                                        net_cfg.queue = target_q;
                                        net_cfg.token = Some(sess.token.clone());
                                        match PeerSession::start(net_cfg) {
                                            Ok(s) => {
                                                if pre_muted {
                                                    s.toggle_mute();
                                                }
                                                peer = Some(s);
                                                has_remote = false;
                                                screen = Screen::InCall;
                                                if crate::audio::mic_access_denied() {
                                                    toast = Some(make_toast(
                                                        "MIC DENIED · CHECK SYSTEM SETTINGS".into(),
                                                        theme::ACCENT_ALERT,
                                                    ));
                                                }
                                                chrome_dirty = true;
                                                clear_video_pane = true;
                                            }
                                            Err(e) => {
                                                toast = Some(make_toast(
                                                    format!("CONNECT ERR · {e}"),
                                                    theme::ACCENT_ALERT,
                                                ));
                                                chrome_dirty = true;
                                            }
                                        }
                                    } else if let Some((pending_q, _)) = &mut auth_rx {
                                        *pending_q = Some(target_q);
                                        toast = Some(make_toast(
                                            "FINISH X SIGN-IN IN BROWSER".into(),
                                            theme::ACCENT_GREEN,
                                        ));
                                        chrome_dirty = true;
                                    } else {
                                        let server = net_cfg.server_url.clone();
                                        let (tx, rx) = std::sync::mpsc::channel();
                                        std::thread::spawn(move || {
                                            let _ = tx.send(auth::login_with_x(&server));
                                        });
                                        auth_rx = Some((Some(target_q), rx));
                                        toast = Some(make_toast(
                                            "OPENED X SIGN-IN IN BROWSER".into(),
                                            theme::ACCENT_GREEN,
                                        ));
                                        chrome_dirty = true;
                                    }
                                }
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Char('L') => {
                            if screen == Screen::InCall {
                                user_initiated_leave = true;
                                peer = None;
                                has_remote = false;
                                nsfw_unhidden = false;
                                if let Some(s) = safety.as_mut() {
                                    s.reset();
                                }
                                screen = Screen::Home;
                                toast = Some(make_toast("LEFT ROOM".into(), theme::TEXT_PRIMARY));
                                chrome_dirty = true;
                                clear_video_pane = true;
                            }
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') => {
                            if let Some(p) = peer.as_ref() {
                                user_initiated_leave = true;
                                p.skip();
                                has_remote = false;
                                nsfw_unhidden = false;
                                if let Some(s) = safety.as_mut() {
                                    s.reset();
                                }
                                tuning_frame = Some(0);
                                chrome_dirty = true;
                                clear_video_pane = true;
                            }
                        }
                        KeyCode::Char('b') | KeyCode::Char('B') => {
                            if screen == Screen::InCall {
                                if let Some(p) = peer.as_ref() {
                                    if let SessionState::Connected {
                                        room_id,
                                        peer_handle,
                                        ..
                                    } = p.state()
                                    {
                                        let who = peer_handle
                                            .map(|h| format!("@{h}"))
                                            .unwrap_or_else(|| "this user".into());
                                        modal = ActiveModal::ConfirmBlock { peer: who, room_id };
                                        chrome_dirty = true;
                                        clear_video_pane = true;
                                    }
                                }
                            }
                        }
                        KeyCode::Char('r') | KeyCode::Char('R') => {
                            if screen == Screen::InCall {
                                if let Some(p) = peer.as_ref() {
                                    if let SessionState::Connected {
                                        room_id,
                                        peer_handle,
                                        ..
                                    } = p.state()
                                    {
                                        let who = peer_handle
                                            .map(|h| format!("@{h}"))
                                            .unwrap_or_else(|| "this user".into());
                                        modal = ActiveModal::ConfirmReport {
                                            peer: who,
                                            room_id,
                                            reason: String::new(),
                                        };
                                        chrome_dirty = true;
                                        clear_video_pane = true;
                                    }
                                }
                            }
                        }
                        KeyCode::Char('u') | KeyCode::Char('U') => {
                            if screen == Screen::InCall
                                && !nsfw_unhidden
                                && safety.as_ref().is_some_and(|s| s.is_flagged())
                            {
                                nsfw_unhidden = true;
                                chrome_dirty = true;
                                clear_video_pane = true;
                            }
                        }
                        KeyCode::Char('s') | KeyCode::Char('S') => {
                            opts.mode = opts.mode.next();
                            toast = Some(make_toast(
                                format!("STYLE {}", opts.mode.label().to_uppercase()),
                                theme::ACCENT_GREEN,
                            ));
                            chrome_dirty = true;
                            clear_video_pane = true;
                        }
                        KeyCode::Char('-') | KeyCode::Char('_') => {
                            let cur = if opts.mode == RenderMode::Braille
                                && opts.resolution.hd_density().is_some()
                            {
                                Resolution::L
                            } else {
                                opts.resolution
                            };
                            opts.resolution = cur.step_down();
                            toast = Some(make_toast(
                                format!(
                                    "RES {} {}",
                                    opts.resolution.short_label().replace('x', "×"),
                                    resolution_meter(opts.resolution)
                                ),
                                theme::ACCENT_GREEN,
                            ));
                            chrome_dirty = true;
                            clear_video_pane = true;
                        }
                        KeyCode::Char('+') | KeyCode::Char('=') => {
                            let allow_hd =
                                main_renderer.kitty_supported() && opts.mode == RenderMode::Ascii;
                            let prev = if !allow_hd && opts.resolution.hd_density().is_some() {
                                Resolution::L
                            } else {
                                opts.resolution
                            };
                            let next = prev.step_up(allow_hd);
                            if next != prev {
                                opts.resolution = next;
                            }
                            if next == prev && !allow_hd {
                                #[cfg(target_os = "macos")]
                                const ZOOM_KEY: &str = "⌘-";
                                #[cfg(not(target_os = "macos"))]
                                const ZOOM_KEY: &str = "CTRL-";

                                toast = Some(make_toast_ms(
                                    format!("MAX 1× · ZOOM OUT ({ZOOM_KEY}) FOR HIGHER RES"),
                                    theme::TEXT_PRIMARY,
                                    3_200,
                                ));
                            } else {
                                toast = Some(make_toast(
                                    format!(
                                        "RES {} {}",
                                        next.short_label().replace('x', "×"),
                                        resolution_meter(next)
                                    ),
                                    theme::ACCENT_GREEN,
                                ));
                            }
                            chrome_dirty = true;
                            clear_video_pane = true;
                        }
                        KeyCode::Char('c') | KeyCode::Char('C') => {
                            opts.palette = opts.palette.next();
                            toast = Some(make_toast(
                                format!("COLOR {}", opts.palette.label().to_uppercase()),
                                theme::TEXT_PRIMARY,
                            ));
                            chrome_dirty = true;
                        }
                        KeyCode::Char('m') | KeyCode::Char('M') => {
                            if let Some(p) = peer.as_ref() {
                                p.toggle_mute();
                                let muted = p.is_muted();
                                pre_muted = muted;
                                toast = Some(make_toast(
                                    if muted { "MUTED" } else { "MIC LIVE" }.into(),
                                    if muted {
                                        theme::ACCENT_ALERT
                                    } else {
                                        theme::ACCENT_GREEN
                                    },
                                ));
                                chrome_dirty = true;
                            } else if !local_only {
                                pre_muted = !pre_muted;
                                toast = Some(make_toast(
                                    if pre_muted { "MUTED" } else { "MIC LIVE" }.into(),
                                    if pre_muted {
                                        theme::ACCENT_ALERT
                                    } else {
                                        theme::ACCENT_GREEN
                                    },
                                ));
                                chrome_dirty = true;
                            }
                        }
                        KeyCode::Char('f') | KeyCode::Char('F') => {
                            mirror = !mirror;
                            toast = Some(make_toast(
                                if mirror { "MIRROR ON" } else { "MIRROR OFF" }.into(),
                                theme::TEXT_PRIMARY,
                            ));
                            chrome_dirty = true;
                        }
                        KeyCode::Char('v') | KeyCode::Char('V') => {
                            if screen == Screen::InCall {
                                layout = layout.next();
                                toast = Some(make_toast(
                                    format!("VIEW {}", layout.label().to_uppercase()),
                                    theme::TEXT_PRIMARY,
                                ));
                                chrome_dirty = true;
                                clear_video_pane = true;
                            }
                        }
                        _ => {}
                    }
                }
                Event::Resize(_, _) => {
                    terminal.clear()?;
                    chrome_dirty = true;
                    clear_video_pane = true;
                }
                _ => {}
            }
        }

        if !running.load(Ordering::Relaxed) {
            break;
        }

        // 1. Capture -> segment -> auto-frame -> publish -> preprocess (skip while on Intro/Terms).
        let mut got_local = false;
        if !matches!(screen, Screen::Intro | Screen::Terms) {
            if let Ok(mut guard) = latest_local.lock() {
                if let Some(f) = guard.take() {
                    local_frame = f;
                    got_local = true;
                    has_local = true;
                }
            }
        }
        let is_audio_only = audio_only.load(Ordering::Relaxed);
        if is_audio_only && !last_audio_only {
            last_audio_only = true;
            toast = Some(make_toast("CAMERA LOST · AUDIO ONLY".into(), theme::ACCENT_ALERT));
            chrome_dirty = true;
        }
        if got_local {
            if !is_audio_only {
                if mirror {
                    local_frame.mirror_horizontal();
                }
                let head = segmenter.segment(&mut local_frame)?;
                framer.apply(&mut local_frame, head);
            }
            if let Some(p) = peer.as_mut() {
                p.publish_frame(&local_frame, opts.resolution.scale());
            }
            if !is_audio_only {
                preproc_local.process(&mut local_frame, true);
            }
        }

        // 2. Receive remote stranger frame if connected (and handle audio hot-plugging).
        if let Some(p) = peer.as_ref() {
            p.poll_audio();
        }
        let peer_state = peer.as_ref().map(|p| p.state());
        if let Some(SessionState::Error(msg)) = &peer_state {
            if msg.contains("Sign in with X") {
                XSession::clear();
                x_session = None;
                peer = None;
                has_remote = false;
                screen = Screen::Home;
                if auth_rx.is_none() {
                    if let Some(net_cfg) = &cfg.net {
                        let server = net_cfg.server_url.clone();
                        let (tx, rx) = std::sync::mpsc::channel();
                        std::thread::spawn(move || {
                            let _ = tx.send(auth::login_with_x(&server));
                        });
                        auth_rx = Some((None, rx));
                        toast = Some(make_toast(
                            "SESSION EXPIRED · RE-OPENING X SIGN-IN".into(),
                            theme::ACCENT_ALERT,
                        ));
                    }
                }
                chrome_dirty = true;
                clear_video_pane = true;
            }
        }
        let mut got_remote = false;
        if let Some(p) = peer.as_ref() {
            if let Some(rf) = p.take_remote_frame() {
                // Score the real RGB24 video frame on the background safety thread before rendering.
                if let Some(s) = safety.as_mut() {
                    s.submit(&rf);
                }
                remote_frame = rf;
                preproc_remote.process(&mut remote_frame, true);
                got_remote = true;
                has_remote = true;
            }
            if !matches!(peer_state, Some(SessionState::Connected { .. })) {
                if has_remote {
                    has_remote = false;
                    nsfw_unhidden = false;
                    if let Some(s) = safety.as_mut() {
                        s.reset();
                    }
                }
            }
        }

        let is_connected = matches!(peer_state, Some(SessionState::Connected { .. }));
        if is_connected && !was_connected && tuning_frame.is_none() {
            // Brief fun tuning sweep when locking onto a newly matched peer.
            tuning_frame = Some(TUNING_FRAMES / 2);
            clear_video_pane = true;
        } else if !is_connected && was_connected {
            if !user_initiated_leave
                && screen == Screen::InCall
                && matches!(peer_state, Some(SessionState::Waiting { .. }))
            {
                toast = Some(make_toast_ms(
                    "STRANGER LEFT · MATCHING".into(),
                    theme::TEXT_PRIMARY,
                    2_200,
                ));
                if tuning_frame.is_none() {
                    tuning_frame = Some(TUNING_FRAMES / 2);
                }
                clear_video_pane = true;
                chrome_dirty = true;
            }
            user_initiated_leave = false;
        }
        was_connected = is_connected;

        if let Some(tf) = tuning_frame {
            if tf + 1 >= TUNING_FRAMES {
                tuning_frame = None;
                clear_video_pane = true;
            } else {
                tuning_frame = Some(tf + 1);
            }
            chrome_dirty = true;
        }

        let showing_remote = screen == Screen::InCall && is_connected && has_remote;
        let nsfw_veiled = showing_remote
            && !nsfw_unhidden
            && safety.as_ref().is_some_and(|s| s.is_flagged());
        let state_tag = format!("{screen:?}:{peer_state:?}:{showing_remote}:{nsfw_veiled}");
        if state_tag != last_state_tag {
            last_state_tag = state_tag;
            chrome_dirty = true;
            clear_video_pane = true;
        }
        if screen == Screen::Intro {
            intro_frame = intro_frame.saturating_add(1);
            if intro_frame >= crate::ui::intro_duration_frames(main_renderer.kitty_supported()) {
                screen = Screen::Terms;
            }
            chrome_dirty = true;
        }
        if (screen == Screen::InCall
            && matches!(
                peer_state,
                Some(SessionState::Connecting | SessionState::Waiting { .. })
            )
            || matches!(modal, ActiveModal::ConfirmReport { .. }))
            && ui_tick % 6 == 0
        {
            chrome_dirty = true;
        }

        // 3. Redraw ratatui outer frame / modals whenever chrome state changes.
        let modal_open = !matches!(modal, ActiveModal::None);
        if chrome_dirty {
            if matches!(screen, Screen::Intro | Screen::Terms)
                || modal_open
                || tuning_frame.is_some()
                || clear_video_pane
            {
                if main_renderer.kitty_supported() {
                    let mut stdout = io::stdout().lock();
                    let mut clean = String::new();
                    ascii_hd::delete_kitty_image(&mut clean);
                    let _ = stdout.write_all(clean.as_bytes());
                    let _ = stdout.flush();
                }
                if clear_video_pane {
                    terminal.clear()?;
                }
                clear_video_pane = false;
            }

            let toast_ref = toast.as_ref().map(|t| (t.text.as_str(), t.accent));
            let chrome = ChromeState {
                screen,
                local_only,
                kitty_supported: main_renderer.kitty_supported(),
                x_handle: x_session.as_ref().map(|s| s.handle.as_str()),
                auth_in_progress: auth_rx.is_some(),
                peer_state: peer_state.as_ref(),
                muted: peer
                    .as_ref()
                    .map(|p| p.is_muted())
                    .or_else(|| (!local_only && pre_muted).then_some(true)),
                opts,
                layout,
                showing_remote,
                nsfw_veiled,
                modal: &modal,
                tuning_frame,
                toast: toast_ref,
                spin_tick: ui_tick / 6,
                intro_frame,
            };
            terminal.draw(|f| {
                panes = draw_chrome(f, &chrome);
            })?;
            chrome_dirty = false;
        }

        // 4. Paint video strictly inside the ratatui inner pane rect(s).
        let got_new = if showing_remote {
            got_remote || got_local
        } else {
            got_local
        };
        if !matches!(screen, Screen::Intro | Screen::Terms)
            && !modal_open
            && tuning_frame.is_none()
            && (has_local || showing_remote)
            && got_new
            && panes.primary.width > 0
        {
            video_out.clear();
            video_out.push_str("\x1b[?2026h");

            if let Some(sec) = panes.secondary {
                main_renderer.render(
                    &remote_frame,
                    panes.primary.width as usize,
                    panes.primary.height as usize,
                    opts,
                    &mut left_buf,
                );
                shift_ansi_into(
                    &left_buf,
                    panes.primary.x as usize,
                    panes.primary.y as usize,
                    &mut video_out,
                );

                self_renderer.render(
                    &local_frame,
                    sec.width as usize,
                    sec.height as usize,
                    opts,
                    &mut right_buf,
                );
                shift_ansi_into(&right_buf, sec.x as usize, sec.y as usize, &mut video_out);
            } else {
                let show_self = !showing_remote || layout == ViewLayout::SelfView;
                let active = if show_self { &local_frame } else { &remote_frame };
                main_renderer.render(
                    active,
                    panes.primary.width as usize,
                    panes.primary.height as usize,
                    opts,
                    &mut left_buf,
                );
                shift_ansi_into(
                    &left_buf,
                    panes.primary.x as usize,
                    panes.primary.y as usize,
                    &mut video_out,
                );
            }

            video_out.push_str("\x1b[?2026l");
            let mut stdout = io::stdout().lock();
            stdout.write_all(video_out.as_bytes())?;
            stdout.flush()?;
        } else if !got_new {
            std::thread::sleep(Duration::from_millis(8));
        }

        let elapsed = tick_start.elapsed();
        if elapsed < frame_budget {
            std::thread::sleep(frame_budget - elapsed);
        }
    }

    if main_renderer.kitty_supported() {
        let mut clean = String::new();
        ascii_hd::delete_kitty_image(&mut clean);
        let _ = io::stdout().write_all(clean.as_bytes());
    }

    running.store(false, Ordering::Relaxed);
    drop(peer);
    drop(_guard);
    let _ = cap_thread.join();

    if let Ok(eg) = capture_err.lock() {
        if let Some(msg) = eg.as_ref() {
            anyhow::bail!("{msg}");
        }
    }
    Ok(())
}

fn make_toast(text: String, accent: (u8, u8, u8)) -> Toast {
    make_toast_ms(text, accent, theme::TOAST_DURATION_MS)
}

fn make_toast_ms(text: String, accent: (u8, u8, u8), duration_ms: u64) -> Toast {
    Toast {
        text,
        accent,
        expires: Instant::now() + Duration::from_millis(duration_ms),
    }
}
