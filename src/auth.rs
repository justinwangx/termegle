//! X (Twitter) OAuth 2.0 PKCE loopback login & local session storage (`~/.config/termegle/x_session.json`).
//!
//! Security properties:
//! - Browser loopback redirect carries only a short-lived (60s) one-time code, never the 30-day session token.
//! - The CLI exchanges that code over HTTPS (`POST /auth/x/exchange`) directly with `termegle.com`.
//! - Stored session file is restricted to `0600` permissions on Unix.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const AUTH_TIMEOUT_SECS: u64 = 120;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct XSession {
    pub handle: String,
    pub token: String,
    #[serde(default)]
    pub mutuals: usize,
}

#[derive(Deserialize)]
struct ExchangeResponse {
    token: String,
    handle: String,
    #[serde(default)]
    mutuals: usize,
}

impl XSession {
    pub fn load() -> Option<Self> {
        let path = session_path()?;
        let data = fs::read_to_string(path).ok()?;
        let sess: Self = serde_json::from_str(&data).ok()?;
        if !is_valid_handle(&sess.handle) || sess.token.is_empty() {
            return None;
        }
        Some(sess)
    }

    pub fn save(&self) -> Result<()> {
        let path = session_path().context("HOME directory not set")?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        file.write_all(json.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn clear() {
        if let Some(path) = session_path() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Validates an X handle (`1..=15` ASCII `[A-Za-z0-9_]`) to prevent terminal or HTML injection.
pub fn is_valid_handle(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 15
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Derives the HTTPS origin (`https://termegle.com`) from a WebSocket server URL (`wss://termegle.com/ws`).
pub fn auth_origin_from_ws(ws_url: &str) -> String {
    let http = if let Some(rest) = ws_url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = ws_url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        ws_url.to_string()
    };
    if let Some(idx) = http.find("://") {
        let after = &http[idx + 3..];
        if let Some(slash) = after.find('/') {
            return http[..idx + 3 + slash].to_string();
        }
    }
    http
}

/// Signs in with X using a local browser when available, or falls back to a headless/SSH
/// paste-code flow (`port=0`) when running over SSH or without a desktop browser.
pub fn login_headless_or_browser(ws_server_url: &str) -> Result<XSession> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let is_headless = {
        #[cfg(target_os = "macos")]
        {
            std::env::var_os("SSH_CONNECTION").is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            std::env::var_os("DISPLAY").is_none()
                && std::env::var_os("WAYLAND_DISPLAY").is_none()
        }
    };

    if !is_headless {
        if let Ok(sess) = login_with_x(ws_server_url) {
            return Ok(sess);
        }
    }

    let nonce = Uuid::new_v4().simple().to_string();
    let origin = auth_origin_from_ws(ws_server_url);
    let url = format!("{origin}/auth/x?port=0&state={nonce}");
    println!("Open this URL in any browser to sign in with X:\n\n  {url}\n");
    print!("Paste the one-time code shown in your browser: ");
    let _ = std::io::stdout().flush();

    let mut code = String::new();
    std::io::stdin()
        .read_line(&mut code)
        .context("failed to read code from stdin")?;
    let code = code.trim();
    if code.is_empty() {
        bail!("no code entered");
    }

    let exchanged = exchange_code(&origin, code)?;
    if !is_valid_handle(&exchanged.handle) {
        bail!("invalid handle returned by server");
    }
    let session = XSession {
        handle: exchanged.handle,
        token: exchanged.token,
        mutuals: exchanged.mutuals,
    };
    session.save()?;
    Ok(session)
}

/// Opens the browser to `{origin}/auth/x`, receives a one-time code on loopback,
/// exchanges it over HTTPS for a signed session token, persists it, and returns it.
pub fn login_with_x(ws_server_url: &str) -> Result<XSession> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let listener = TcpListener::bind("127.0.0.1:0").context("failed to bind local OAuth port")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    let nonce = Uuid::new_v4().simple().to_string();
    let origin = auth_origin_from_ws(ws_server_url);
    let url = format!("{origin}/auth/x?port={port}&state={nonce}");
    open_browser(&url)?;

    let deadline = Instant::now() + Duration::from_secs(AUTH_TIMEOUT_SECS);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let Some(path) = req.lines().next().and_then(|l| l.split_whitespace().nth(1))
                else {
                    continue;
                };
                if !path.starts_with("/callback") {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    continue;
                }

                let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
                let mut code = None;
                let mut state = None;
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        let val = pct_decode(v);
                        match k {
                            "code" => code = Some(val),
                            "state" => state = Some(val),
                            _ => {}
                        }
                    }
                }

                if state.as_deref() != Some(nonce.as_str()) {
                    let _ = write_html(&mut stream, "400 Bad Request", "Invalid OAuth state.");
                    continue;
                }
                let Some(code) = code else {
                    let _ = write_html(&mut stream, "400 Bad Request", "Missing OAuth code.");
                    continue;
                };

                let exchanged = exchange_code(&origin, &code)?;
                if !is_valid_handle(&exchanged.handle) {
                    let _ = write_html(&mut stream, "502 Bad Gateway", "Invalid handle from server.");
                    bail!("invalid handle returned by server");
                }

                let body = format!(
                    "Signed in as @{} ({} mutuals). You can close this tab and return to Termegle.",
                    escape_html(&exchanged.handle),
                    exchanged.mutuals
                );
                let _ = write_html(&mut stream, "200 OK", &body);

                let session = XSession {
                    handle: exchanged.handle,
                    token: exchanged.token,
                    mutuals: exchanged.mutuals,
                };
                session.save()?;
                return Ok(session);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => bail!("OAuth listener error: {e}"),
        }
    }
    bail!("X sign-in timed out")
}

fn exchange_code(origin: &str, code: &str) -> Result<ExchangeResponse> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let res = client
        .post(format!("{origin}/auth/x/exchange"))
        .json(&serde_json::json!({ "code": code }))
        .send()
        .context("failed to exchange OAuth code")?;
    if !res.status().is_success() {
        bail!("OAuth code exchange failed ({})", res.status());
    }
    res.json::<ExchangeResponse>()
        .context("invalid OAuth exchange response")
}

fn open_browser(url: &str) -> Result<()> {
    if !(url.starts_with("https://") || url.starts_with("http://127.0.0.1")) {
        bail!("refusing to open non-HTTPS auth URL");
    }
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(url).status();
    #[cfg(not(target_os = "macos"))]
    let status = Command::new("xdg-open").arg(url).status();

    match status {
        Ok(s) if s.success() => Ok(()),
        _ => bail!("could not open browser — visit {url}"),
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn write_html(stream: &mut impl Write, status: &str, message: &str) -> std::io::Result<()> {
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>Termegle</title>\
         <body style=\"font-family:ui-monospace,Menlo,monospace;max-width:560px;margin:4rem auto;padding:0 1.5rem\">\
         <h1 style=\"font-size:1.1rem;text-transform:uppercase;border-bottom:1px solid #000;padding-bottom:.5rem\">TERMEGLE</h1>\
         <p>{message}</p></body>"
    );
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn session_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/termegle/x_session.json"))
}
