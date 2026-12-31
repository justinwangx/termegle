//! Termegle — face-to-face ASCII & Braille video and voice chat in the terminal.

mod audio;
mod auth;
mod camera;
mod config;
mod frame;
mod net;
mod portrait;
mod render;
mod safety;
mod ui;

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use clap::Parser;

use crate::auth::XSession;
use crate::camera::{CameraConfig, DemoSource, FrameSource, NoCameraSource};
use crate::config::{capture, net as net_cfg};
use crate::frame::{Frame, Preprocessor};
use crate::net::{QueueKind, SessionConfig};
use crate::portrait::Segmenter;
use crate::render::{ColorPalette, RenderMode, RenderOptions, Renderer, Resolution};
use crate::ui::app::AppConfig;

/// Random face-to-face ASCII & Braille video and voice chat in the terminal.
#[derive(Parser, Debug)]
#[command(name = "termegle", version, about)]
struct Cli {
    /// Preview your camera offline without connecting to termegle.com
    #[arg(long)]
    local: bool,

    /// Matchmaking & relay server WebSocket URL
    #[arg(long, default_value = net_cfg::DEFAULT_SERVER_URL)]
    server: String,

    /// Only match with mutual followers
    #[arg(long)]
    mutuals: bool,

    /// Disable microphone & speaker audio
    #[arg(long)]
    no_audio: bool,

    /// Initial rendering style (`braille` or `ascii`, toggle live with `s`)
    #[arg(short, long, value_enum, default_value_t = RenderMode::Braille)]
    mode: RenderMode,

    /// Initial output resolution (`xs`, `s`, `m`, `l`, `hd`, `ultra`, dial live with `-`/`+`)
    #[arg(short, long, value_enum)]
    res: Option<Resolution>,

    /// Initial color palette (`color` or `bw`, toggle live with `c`)
    #[arg(short, long, value_enum, default_value_t = ColorPalette::Color)]
    palette: ColorPalette,

    /// Target frames per second
    #[arg(long, default_value_t = capture::DEFAULT_FPS, value_parser = clap::value_parser!(u32).range(5..=60))]
    fps: u32,

    /// Camera device index or path (see `--list-cameras`)
    #[arg(short, long)]
    device: Option<String>,

    /// List available cameras and exit
    #[arg(long)]
    list_cameras: bool,

    /// Use synthetic animated portrait instead of a webcam
    #[arg(long)]
    demo: bool,

    /// Join in audio-only mode without opening a camera
    #[arg(long)]
    audio_only: bool,

    /// Sign in with X (supports headless/SSH terminals by printing a URL and code prompt)
    #[arg(long)]
    login: bool,

    /// Sign out of X on this machine and exit
    #[arg(long)]
    logout: bool,

    /// Download and install the latest Termegle release in place
    #[arg(long)]
    update: bool,

    /// Disable horizontal selfie mirror flip
    #[arg(long)]
    no_mirror: bool,

    /// Override the bundled segmentation model with a custom ONNX file
    #[arg(long)]
    portrait_model: Option<PathBuf>,

    /// Force the embedded MediaPipe ONNX model instead of Apple Vision on macOS
    #[arg(long)]
    portable: bool,

    /// Print third-party model license and exit
    #[arg(long)]
    model_license: bool,

    /// Run a headless performance benchmark and exit
    #[arg(long)]
    bench: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.update {
        return run_self_update(&cli.server);
    }
    if cli.logout {
        XSession::clear();
        println!("Signed out of X.");
        return Ok(());
    }
    if cli.login {
        let sess = auth::login_headless_or_browser(&cli.server)?;
        println!("Signed in as @{} ({} mutuals).", sess.handle, sess.mutuals);
        return Ok(());
    }
    if cli.model_license {
        print!("{}", include_str!("../models/selfie-license.txt"));
        println!("\n---\n");
        print!("{}", include_str!("../models/nsfw-license.txt"));
        return Ok(());
    }
    if cli.list_cameras {
        println!("{}", camera::list_devices()?);
        return Ok(());
    }

    let segmenter = Segmenter::new(cli.portrait_model.as_deref(), cli.portable)?;

    if cli.bench {
        return run_benchmark(segmenter);
    }

    let source: Box<dyn FrameSource> = if cli.demo {
        Box::new(DemoSource::new(capture::WIDTH, capture::HEIGHT, cli.fps))
    } else if cli.audio_only {
        Box::new(NoCameraSource::new(capture::WIDTH, capture::HEIGHT))
    } else {
        let explicit_device = cli.device.is_some();
        match camera::open_camera(CameraConfig {
            device: cli.device,
            width: capture::WIDTH,
            height: capture::HEIGHT,
            fps: cli.fps,
        }) {
            Ok(cam) => cam,
            Err(e) if explicit_device => return Err(e),
            Err(_) => Box::new(NoCameraSource::new(capture::WIDTH, capture::HEIGHT)),
        }
    };

    let net = if !cli.local {
        Some(SessionConfig {
            server_url: cli.server,
            queue: if cli.mutuals {
                QueueKind::Mutuals
            } else {
                QueueKind::Global
            },
            token: None,
            enable_audio: !cli.no_audio,
            video_fps: cli.fps.min(net_cfg::MAX_VIDEO_FPS),
        })
    } else {
        None
    };

    ui::app::run(
        source,
        segmenter,
        AppConfig {
            mode: cli.mode,
            resolution: cli.res.unwrap_or_else(Resolution::default_for_terminal),
            palette: cli.palette,
            mirror: !cli.no_mirror,
            fps: cli.fps,
            net,
        },
    )
}

fn run_benchmark(mut seg: Segmenter) -> Result<()> {
    let demo = DemoSource::new(capture::WIDTH, capture::HEIGHT, capture::DEFAULT_FPS);
    let frames: Vec<Frame> = (0..30)
        .map(|i| {
            let mut f = Frame::new(capture::WIDTH, capture::HEIGHT);
            demo.render_at(&mut f, i as f32 * 0.033);
            f
        })
        .collect();

    let (cols, rows) = (120, 40);
    println!(
        "Benchmarking {}x{} -> {cols}x{rows} terminal ({} frames/mode):",
        capture::WIDTH,
        capture::HEIGHT,
        frames.len()
    );

    for (label, mode, resolution) in [
        ("ascii (1x)", RenderMode::Ascii, Resolution::L),
        ("ascii (2x)", RenderMode::Ascii, Resolution::Hd),
        ("ascii (3x)", RenderMode::Ascii, Resolution::Ultra),
        ("braille", RenderMode::Braille, Resolution::L),
    ] {
        let mut renderer = Renderer::with_kitty(true);
        let mut preproc = Preprocessor::new();
        let mut out = String::with_capacity(128 * 1024);
        let opts = RenderOptions {
            mode,
            resolution,
            ..RenderOptions::default()
        };

        let start = Instant::now();
        let mut total_bytes = 0usize;
        for f in &frames {
            let mut work = f.clone();
            preproc.process(&mut work, true);
            renderer.render(&work, cols, rows, opts, &mut out);
            total_bytes += out.len();
        }
        let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / frames.len() as f64;
        println!(
            "  {:12} avg {:5.2} ms/frame ({:6.1} fps max) | {:5.1} KB/frame",
            label,
            avg_ms,
            1000.0 / avg_ms,
            total_bytes as f64 / frames.len() as f64 / 1024.0
        );
    }

    let mut warm = frames[0].clone();
    seg.segment(&mut warm)?;
    let n = 15;
    let start = Instant::now();
    for f in frames.iter().take(n) {
        let mut work = f.clone();
        seg.segment(&mut work)?;
    }
    let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / n as f64;
    println!(
        "  {:12} avg {:5.2} ms/frame ({:6.1} fps max) | {} segmentation",
        "portrait",
        avg_ms,
        1000.0 / avg_ms,
        seg.backend_name()
    );
    Ok(())
}

fn platform_asset_name() -> Result<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok("termegle-macos-arm64")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Ok("termegle-macos-x86_64")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok("termegle-linux-x86_64")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Ok("termegle-linux-arm64")
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        anyhow::bail!("unsupported platform for self-update")
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn run_self_update(ws_server_url: &str) -> Result<()> {
    use anyhow::{Context, bail};
    use std::fs::{self, OpenOptions};
    use std::io::Write as _;
    use std::process::Command;

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let asset = platform_asset_name()?;
    let origin = auth::auth_origin_from_ws(ws_server_url);
    if !origin.starts_with("https://") {
        bail!("self-update requires an https:// origin");
    }
    let exe_path = std::env::current_exe().context("cannot determine current executable path")?;

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;

    let sum_url = format!("{origin}/dl/{asset}.sha256");
    let sum_text = client
        .get(&sum_url)
        .send()
        .context("failed to check latest release")?
        .error_for_status()
        .context("release checksum not available yet")?
        .text()?;
    let expected = sum_text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid checksum returned by server");
    }

    if let Ok(cur_bytes) = fs::read(&exe_path) {
        if sha256_hex(&cur_bytes) == expected {
            println!("Already up to date (termegle {}).", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
    }

    println!("Downloading {asset}...");
    let bin_url = format!("{origin}/dl/{asset}");
    let bytes = client
        .get(&bin_url)
        .send()
        .context("failed to download update")?
        .error_for_status()
        .context("release binary not found")?
        .bytes()?;

    let actual = sha256_hex(&bytes);
    if actual != expected {
        bail!("checksum mismatch — existing installation left untouched");
    }

    let parent = exe_path
        .parent()
        .context("executable has no parent directory")?;
    let tmp_path = parent.join(format!(".termegle-update-{}.tmp", uuid::Uuid::new_v4().simple()));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o700);
        }
        let mut file = opts
            .open(&tmp_path)
            .context("failed to create update staging file")?;
        file.write_all(&bytes)
            .context("failed to write update file")?;
        file.sync_all().ok();
    }

    let check = Command::new(&tmp_path).arg("--version").output();
    match check {
        Ok(out) if out.status.success() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))?;
            }
            let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
            fs::rename(&tmp_path, &exe_path).with_context(|| {
                let _ = fs::remove_file(&tmp_path);
                format!("failed to replace {}", exe_path.display())
            })?;
            println!("Updated to {ver} ({}).", exe_path.display());
            Ok(())
        }
        _ => {
            let _ = fs::remove_file(&tmp_path);
            bail!("downloaded binary failed verification — existing installation left untouched");
        }
    }
}
