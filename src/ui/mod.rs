//! Minimalist monochrome `btop`-style TUI built on `ratatui`.
//!
//! Includes:
//! - First-run 18+ legal acknowledgment & Kitty Graphics terminal tip
//! - In-TUI Home staging screen (preview camera, dial resolution, join Random or X Mutuals)
//! - Unified outer viewport frame, titled split panes, and `?` controls modal

pub mod app;

use std::fmt::Write as _;

use ratatui::Frame as UiFrame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap};

use crate::config::theme;
use crate::net::SessionState;
use crate::render::{RenderOptions, Resolution};

/// Active top-level screen inside the TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// Animated boot screen and optional Kitty Graphics notice.
    Intro,
    /// 18+ Terms of Service acknowledgment.
    Terms,
    /// Camera staging room: check framing/mode/resolution, then join a room.
    Home,
    /// Connected to matchmaking or in a live call.
    InCall,
}

/// In-call video layout (`v`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewLayout {
    Split,
    Full,
    SelfView,
}

impl ViewLayout {
    pub fn next(self) -> Self {
        match self {
            Self::Split => Self::Full,
            Self::Full => Self::SelfView,
            Self::SelfView => Self::Split,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::Full => "full",
            Self::SelfView => "self",
        }
    }
}

/// Inner video rectangles computed by `ratatui` layout.
#[derive(Clone, Copy, Debug, Default)]
pub struct VideoPanes {
    pub primary: Rect,
    pub secondary: Option<Rect>,
}

/// Active overlay modal inside the TUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveModal {
    None,
    Help,
    ConfirmBlock { peer: String, room_id: String },
    ConfirmReport { peer: String, room_id: String, reason: String },
}

/// Duration of the brief radio-tuning sweep when pressing `n` (Next) or locking onto a new match.
pub const TUNING_FRAMES: usize = 16;

/// Live UI state passed to the `ratatui` chrome renderer.
pub struct ChromeState<'a> {
    pub screen: Screen,
    pub local_only: bool,
    pub kitty_supported: bool,
    pub x_handle: Option<&'a str>,
    pub auth_in_progress: bool,
    pub peer_state: Option<&'a SessionState>,
    pub muted: Option<bool>,
    pub opts: RenderOptions,
    pub layout: ViewLayout,
    pub showing_remote: bool,
    pub nsfw_veiled: bool,
    pub modal: &'a ActiveModal,
    pub tuning_frame: Option<usize>,
    pub toast: Option<(&'a str, (u8, u8, u8))>,
    pub spin_tick: usize,
    pub intro_frame: usize,
}

fn rgb(c: (u8, u8, u8)) -> Color {
    if crate::render::supports_truecolor() {
        Color::Rgb(c.0, c.1, c.2)
    } else {
        Color::Indexed(crate::render::rgb_to_ansi256(c.0, c.1, c.2))
    }
}

/// Minimal step indicator for resolution (`▪▪▪▪▪▫`).
pub fn resolution_meter(res: Resolution) -> &'static str {
    match res {
        Resolution::Xs => "▪▫▫▫▫▫",
        Resolution::S => "▪▪▫▫▫▫",
        Resolution::M => "▪▪▪▫▫▫",
        Resolution::L => "▪▪▪▪▫▫",
        Resolution::Hd => "▪▪▪▪▪▫",
        Resolution::Ultra => "▪▪▪▪▪▪",
    }
}

/// Strips terminal escape/control characters from untrusted network text.
fn sanitize_terminal_text(s: &str, allow_newlines: bool) -> String {
    s.chars()
        .filter(|&c| !c.is_control() || (allow_newlines && c == '\n'))
        .collect()
}

/// Draws the `btop`-style outer console frame, active modal, or video pane(s).
/// Returns the exact inner `Rect`(s) where video should be painted.
pub fn draw_chrome(f: &mut UiFrame, st: &ChromeState<'_>) -> VideoPanes {
    let area = f.area();
    let bg = Style::default().bg(rgb(theme::CANVAS_BG));
    f.render_widget(Block::default().style(bg), area);

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let key_style = Style::default().fg(rgb(theme::TEXT_PRIMARY));
    let muted_style = Style::default().fg(rgb(theme::TEXT_MUTED));

    let (status_color, status_text) = match st.screen {
        Screen::Intro => (theme::ACCENT_GREEN, "INIT".to_string()),
        Screen::Terms => (theme::TEXT_MUTED, "TERMS".to_string()),
        Screen::Home => {
            if st.auth_in_progress {
                let s = theme::SPINNER[st.spin_tick % theme::SPINNER.len()];
                (theme::ACCENT_GREEN, format!("{s} SIGNING IN WITH X"))
            } else if st.local_only {
                (theme::ACCENT_GREEN, "LOCAL".to_string())
            } else if let Some(h) = st.x_handle {
                (theme::ACCENT_GREEN, format!("@{h} · PRESS 1, 2, OR 3"))
            } else {
                (theme::ACCENT_GREEN, "PRESS 1, 2, OR 3".to_string())
            }
        }
        Screen::InCall => match st.peer_state {
            None | Some(SessionState::Connecting) => {
                let s = theme::SPINNER[st.spin_tick % theme::SPINNER.len()];
                (theme::TEXT_MUTED, format!("{s} CONNECTING"))
            }
            Some(SessionState::Waiting { online, .. }) => {
                let s = theme::SPINNER[st.spin_tick % theme::SPINNER.len()];
                (theme::ACCENT_GREEN, format!("{s} MATCHING · {online} ONLINE"))
            }
            Some(SessionState::Connected {
                peer_handle,
                is_mutual,
                via_handle,
                ..
            }) => {
                let who = peer_handle
                    .as_deref()
                    .map(|h| format!("@{h}"))
                    .unwrap_or_else(|| "STRANGER".to_string());
                let tag = if *is_mutual {
                    " · MUTUAL".to_string()
                } else if let Some(via) = via_handle {
                    format!(" · VIA @{via}")
                } else {
                    String::new()
                };
                (theme::ACCENT_GREEN, format!("LIVE {who}{tag}"))
            }
            Some(SessionState::Error(_)) => (theme::ACCENT_ALERT, "NOTICE".to_string()),
        },
    };

    let top_left = Line::from(vec![
        Span::styled("─┤ ", border_style),
        Span::styled(
            "T E R M E G L E",
            Style::default()
                .fg(rgb(theme::TEXT_PRIMARY))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ▪ ", Style::default().fg(rgb(status_color))),
        Span::styled(status_text, muted_style),
        Span::styled(" ├─", border_style),
    ]);

    let effective_res = if st.opts.mode == crate::render::RenderMode::Braille
        && st.opts.resolution.hd_density().is_some()
    {
        Resolution::L
    } else {
        st.opts.resolution
    };
    let res_tag = effective_res
        .short_label()
        .replace('x', "×")
        .to_uppercase();
    let top_right = if let Some((msg, color)) = st.toast {
        Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("▪ ", Style::default().fg(rgb(color))),
            Span::styled(sanitize_terminal_text(msg, false), key_style),
            Span::styled(" ├─", border_style),
        ])
    } else {
        let mut spans = vec![
            Span::styled("─┤ ", border_style),
            Span::styled(
                format!("{} {}", st.opts.mode.label().to_uppercase(), res_tag),
                muted_style,
            ),
        ];
        if let Some(muted) = st.muted {
            spans.push(Span::styled(
                if muted { " · MUTED" } else { " · MIC" },
                Style::default().fg(rgb(if muted {
                    theme::ACCENT_ALERT
                } else {
                    theme::ACCENT_GREEN
                })),
            ));
        }
        spans.push(Span::styled(" ├─", border_style));
        Line::from(spans)
    };

    let mut bottom_left_spans = vec![Span::styled("─┤ ", border_style)];
    let mut bottom_right_spans: Vec<Span<'static>> = Vec::new();
    let push_hint =
        |spans: &mut Vec<Span<'static>>, key: &'static str, label: String, sep: bool| {
            if sep {
                spans.push(Span::styled("  ", muted_style));
            }
            spans.push(Span::styled(key, key_style));
            spans.push(Span::styled(format!(" {label}"), muted_style));
        };

    match st.screen {
        Screen::Intro => {
            push_hint(&mut bottom_left_spans, "enter", "continue".into(), false);
            push_hint(&mut bottom_right_spans, "q", "quit".into(), false);
        }
        Screen::Terms => {
            push_hint(&mut bottom_left_spans, "y/enter", "18+ agree".into(), false);
            push_hint(&mut bottom_right_spans, "q", "quit".into(), false);
        }
        Screen::Home if !st.local_only => {
            let match_key_style = Style::default()
                .fg(rgb(theme::ACCENT_GREEN))
                .add_modifier(Modifier::BOLD);
            if area.width >= 98 {
                bottom_left_spans.push(Span::styled(
                    "PRESS ",
                    Style::default()
                        .fg(rgb(theme::TEXT_PRIMARY))
                        .add_modifier(Modifier::BOLD),
                ));
            }
            bottom_left_spans.push(Span::styled("1", match_key_style));
            bottom_left_spans.push(Span::styled(" anyone  ", key_style));
            bottom_left_spans.push(Span::styled("2", match_key_style));
            bottom_left_spans.push(Span::styled(" mutuals  ", key_style));
            bottom_left_spans.push(Span::styled("3", match_key_style));
            bottom_left_spans.push(Span::styled(" mutuals²", key_style));
            bottom_left_spans.push(Span::styled("  │", border_style));
            push_hint(&mut bottom_left_spans, "s", "style".into(), true);
            push_hint(&mut bottom_left_spans, "c", "color".into(), true);
            if area.width >= 90 {
                push_hint(&mut bottom_left_spans, "-/+", "res".into(), true);
            }
            push_hint(&mut bottom_right_spans, "?", "help".into(), false);
            push_hint(&mut bottom_right_spans, "q", "quit".into(), true);
        }
        Screen::Home => {
            push_hint(&mut bottom_left_spans, "s", "style".into(), false);
            push_hint(&mut bottom_left_spans, "c", "color".into(), true);
            push_hint(&mut bottom_left_spans, "-/+", "res".into(), true);
            push_hint(&mut bottom_right_spans, "?", "help".into(), false);
            push_hint(&mut bottom_right_spans, "q", "quit".into(), true);
        }
        Screen::InCall => {
            push_hint(&mut bottom_left_spans, "n", "next".into(), false);
            push_hint(&mut bottom_left_spans, "v", "view".into(), true);
            push_hint(&mut bottom_left_spans, "s", "style".into(), true);
            push_hint(&mut bottom_left_spans, "c", "color".into(), true);
            if area.width >= 88 {
                push_hint(&mut bottom_left_spans, "-/+", "res".into(), true);
            }
            push_hint(&mut bottom_left_spans, "m", "mute".into(), true);
            push_hint(&mut bottom_left_spans, "l", "leave".into(), true);
            if area.width >= 108 {
                push_hint(&mut bottom_right_spans, "b", "block".into(), false);
                push_hint(&mut bottom_right_spans, "r", "report".into(), true);
                push_hint(&mut bottom_right_spans, "?", "help".into(), true);
                push_hint(&mut bottom_right_spans, "q", "quit".into(), true);
            } else {
                push_hint(&mut bottom_right_spans, "?", "help".into(), false);
                push_hint(&mut bottom_right_spans, "q", "quit".into(), true);
            }
        }
    }
    bottom_left_spans.push(Span::styled(" ├─", border_style));

    let mut outer = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .style(bg)
        .title_top(top_left.alignment(Alignment::Left))
        .title_top(top_right.alignment(Alignment::Right))
        .title_bottom(Line::from(bottom_left_spans).alignment(Alignment::Left));
    if !bottom_right_spans.is_empty() {
        let mut right_bar = vec![Span::styled("─┤ ", border_style)];
        right_bar.extend(bottom_right_spans);
        right_bar.push(Span::styled(" ├─", border_style));
        outer = outer.title_bottom(Line::from(right_bar).alignment(Alignment::Right));
    }

    let inner = outer.inner(area);
    f.render_widget(outer, area);

    if st.screen == Screen::Intro {
        draw_intro_modal(f, inner, st.intro_frame, st.kitty_supported);
        return VideoPanes::default();
    }

    if st.screen == Screen::Terms {
        draw_terms_modal(f, inner);
        return VideoPanes::default();
    }

    match st.modal {
        ActiveModal::Help => {
            draw_help_modal(f, inner, st.screen, st.local_only);
            return VideoPanes::default();
        }
        ActiveModal::ConfirmBlock { peer, .. } => {
            draw_confirm_block_modal(f, inner, peer);
            return VideoPanes::default();
        }
        ActiveModal::ConfirmReport { peer, reason, .. } => {
            draw_confirm_report_modal(f, inner, peer, reason, st.spin_tick);
            return VideoPanes::default();
        }
        ActiveModal::None => {}
    }

    if let Some(tf) = st.tuning_frame {
        draw_tuning_modal(f, inner, tf);
        return VideoPanes::default();
    }

    if st.nsfw_veiled {
        draw_nsfw_veil(f, inner);
        return VideoPanes::default();
    }

    if st.screen == Screen::InCall {
        if let Some(SessionState::Error(msg)) = st.peer_state {
            draw_notice_modal(f, inner, msg);
            return VideoPanes::default();
        }
    }

    if st.screen == Screen::InCall
        && st.showing_remote
        && st.layout == ViewLayout::Split
        && inner.width >= 60
    {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(inner);

        // Symmetric labels flanking the center divider so `STRANGER` never crowds `TERMEGLE`.
        let left_block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .style(bg)
            .title_top(
                Line::from(vec![
                    Span::styled("─┤ ", border_style),
                    Span::styled("STRANGER", muted_style),
                    Span::styled(" ├─", border_style),
                ])
                .alignment(Alignment::Right),
            );
        let right_block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .style(bg)
            .title_top(
                Line::from(vec![
                    Span::styled("─┤ ", border_style),
                    Span::styled("YOU", muted_style),
                    Span::styled(" ├─", border_style),
                ])
                .alignment(Alignment::Left),
            );

        let primary = left_block.inner(cols[0]);
        let secondary = right_block.inner(cols[1]);
        f.render_widget(left_block, cols[0]);
        f.render_widget(right_block, cols[1]);
        VideoPanes {
            primary,
            secondary: Some(secondary),
        }
    } else {
        VideoPanes {
            primary: inner,
            secondary: None,
        }
    }
}

/// Total intro animation frames (longer when showing the non-Kitty terminal notice first).
const NOTICE_FRAMES: usize = 120; // ~4.0s (3.0s hold + 1.0s fade into wave)
const WAVE_FRAMES: usize = 48;

pub fn intro_duration_frames(kitty_supported: bool) -> usize {
    if kitty_supported {
        WAVE_FRAMES
    } else {
        NOTICE_FRAMES + WAVE_FRAMES
    }
}

fn draw_intro_modal(f: &mut UiFrame, area: Rect, frame: usize, kitty_supported: bool) {
    // On terminals without Kitty Graphics, show a quiet centered notice that fades into the wave.
    if !kitty_supported && frame < NOTICE_FRAMES {
        let fade = if frame < 90 {
            1.0f32
        } else {
            (1.0 - (frame - 90) as f32 / (NOTICE_FRAMES - 90) as f32).clamp(0.0, 1.0)
        };
        let hi = (225.0 * fade) as u8;
        let lo = (125.0 * fade) as u8;
        let hi_style = Style::default().fg(rgb((hi, hi, hi)));
        let lo_style = Style::default().fg(rgb((lo, lo, lo)));

        let lines = vec![
            Line::from(Span::styled(
                "For higher resolution rendering, use a terminal that supports",
                lo_style,
            )),
            Line::from(vec![
                Span::styled("the Kitty graphics protocol (", lo_style),
                Span::styled("ghostty.org", hi_style),
                Span::styled(" · ", lo_style),
                Span::styled("sw.kovidgoyal.net/kitty", hi_style),
                Span::styled(")", lo_style),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("Tip: zoom out (", lo_style),
                Span::styled("⌘- / Ctrl-", hi_style),
                Span::styled(") for higher resolution in any terminal.", lo_style),
            ]),
        ];
        let h = 4u16.min(area.height);
        let rect = Rect {
            x: area.x,
            y: area.y + area.height.saturating_sub(h) / 2,
            width: area.width,
            height: h,
        };
        f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), rect);
        return;
    }

    let wave_frame = if kitty_supported {
        frame
    } else {
        frame.saturating_sub(NOTICE_FRAMES)
    };
    let wave_h = 5u16.min(area.height);
    let wave_w = (area.width.saturating_sub(12) as usize).clamp(16, 64);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(wave_w as u16) / 2,
        y: area.y + area.height.saturating_sub(wave_h) / 2,
        width: wave_w as u16,
        height: wave_h,
    };

    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));
    let green = Style::default().fg(rgb(theme::ACCENT_GREEN));

    let t = wave_frame as f32 * 0.24;
    let lock = (wave_frame as f32 / 24.0).clamp(0.0, 1.0);
    let mut rows = vec![String::with_capacity(wave_w); wave_h as usize];

    for x in 0..wave_w {
        let env = ((x as f32 / wave_w as f32) * std::f32::consts::PI).sin();
        let phase = x as f32 * 0.24 - t;
        let noise = ((x.wrapping_mul(37) ^ wave_frame.wrapping_mul(17)) & 7) as f32 / 7.0 - 0.5;
        let y = ((phase.sin() * lock + noise * (1.0 - lock) * 1.4) * env).clamp(-1.0, 1.0);
        let target_row = (((y + 1.0) * 0.5 * (wave_h.saturating_sub(1)) as f32).round() as usize)
            .min(wave_h.saturating_sub(1) as usize);
        let ch = if lock < 0.8 && (x + wave_frame) % 6 == 0 {
            '.'
        } else if y.abs() < 0.25 {
            '─'
        } else if y < 0.0 {
            '▀'
        } else {
            '▄'
        };
        for (r, row_str) in rows.iter_mut().enumerate() {
            row_str.push(if r == target_row { ch } else { ' ' });
        }
    }

    let style = if lock > 0.75 { green } else { muted };
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|s| Line::from(Span::styled(s, style)))
        .collect();
    f.render_widget(Paragraph::new(lines), rect);
}

fn draw_terms_modal(f: &mut UiFrame, area: Rect) {
    let w = 68u16.min(area.width);
    let h = 19u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let white = Style::default().fg(rgb(theme::TEXT_PRIMARY));
    let bold = white.add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));

    let lines = vec![
        Line::from(Span::styled(
            "By pressing y or enter, you agree to the Termegle Terms:",
            white,
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("1. 18+ Only. ", bold),
            Span::styled("You confirm you are at least 18 years old.", muted),
        ]),
        Line::from(vec![
            Span::styled("2. Conduct. ", bold),
            Span::styled("No illegal, harassing, or sexually explicit", muted),
        ]),
        Line::from(Span::styled(
            "   content; no recording without consent.",
            muted,
        )),
        Line::from(vec![
            Span::styled("3. Privacy & Moderation. ", bold),
            Span::styled("Calls are E2EE and not recorded by", muted),
        ]),
        Line::from(Span::styled(
            "   us. We use your X handle/mutuals for matching and may",
            muted,
        )),
        Line::from(Span::styled(
            "   suspend accounts or discontinue the service at any time.",
            muted,
        )),
        Line::from(vec![
            Span::styled("4. Risk & Liability. ", bold),
            Span::styled("Calls are live, unmoderated, and AS IS", muted),
        ]),
        Line::from(Span::styled(
            "   without warranty. You use Termegle at your own risk and,",
            muted,
        )),
        Line::from(Span::styled(
            "   to the fullest extent permitted by law, release and",
            muted,
        )),
        Line::from(Span::styled(
            "   indemnify Termegle and its creators from any claims,",
            muted,
        )),
        Line::from(Span::styled(
            "   damages, or class actions arising from use.",
            muted,
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("Press ", muted),
            Span::styled("y", bold),
            Span::styled(" or ", muted),
            Span::styled("enter", bold),
            Span::styled(" to accept · ", muted),
            Span::styled("q", bold),
            Span::styled(" to decline", muted),
        ]),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .border_style(border_style)
        .style(Style::default().bg(rgb(theme::CANVAS_BG)))
        .title_top(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("T E R M S  O F  S E R V I C E", bold),
            Span::styled(" ├─", border_style),
        ]))
        .title_bottom(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("y/enter", bold),
            Span::styled(" 18+ accept  ", muted),
            Span::styled("q", bold),
            Span::styled(" decline ├─", muted),
        ]));

    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_help_modal(f: &mut UiFrame, area: Rect, screen: Screen, local_only: bool) {
    let mut rows: Vec<(&str, &str, &str)> = Vec::new();
    if !local_only && screen == Screen::InCall {
        rows.push(("n", "next match", ""));
        rows.push(("v", "view", "split / full / self"));
        rows.push(("s", "style", "braille / ascii"));
        rows.push(("c", "color", "color / b/w"));
        rows.push(("-/+", "resolution", "xs .. 3×"));
        rows.push(("m", "mute mic", ""));
        rows.push(("l", "leave room", ""));
        rows.push(("b", "block peer", "never match again"));
        rows.push(("r", "report peer", "block + flag"));
    } else {
        if !local_only {
            rows.push(("1", "match anyone", ""));
            rows.push(("2", "match x mutuals", ""));
            rows.push(("3", "match mutuals²", "mutuals of mutuals"));
        }
        rows.push(("s", "style", "braille / ascii"));
        rows.push(("c", "color", "color / b/w"));
        rows.push(("-/+", "resolution", "xs .. 3×"));
        if !local_only {
            rows.push(("m", "mute mic", ""));
        }
    }
    rows.push(("?", "help", ""));
    rows.push(("q", "quit", ""));

    let w = 56u16.min(area.width);
    let h = (rows.len() as u16 + 6).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));
    let mut lines: Vec<Line> = rows
        .iter()
        .map(|(key, label, options)| {
            Line::from(vec![
                Span::styled(
                    format!("{key:<6}"),
                    Style::default()
                        .fg(rgb(theme::TEXT_PRIMARY))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{label:<21}"), muted),
                Span::styled(*options, muted),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Tip: zoom out (⌘- / Ctrl-) for sharper video",
        muted,
    )));

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .border_style(border_style)
        .style(Style::default().bg(rgb(theme::CANVAS_BG)))
        .title_top(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled(
                "C O N T R O L S",
                Style::default()
                    .fg(rgb(theme::TEXT_PRIMARY))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ├─", border_style),
        ]))
        .title_bottom(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("?", Style::default().fg(rgb(theme::TEXT_PRIMARY))),
            Span::styled(" close ├─", Style::default().fg(rgb(theme::TEXT_MUTED))),
        ]));

    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_notice_modal(f: &mut UiFrame, area: Rect, message: &str) {
    let clean = sanitize_terminal_text(message, true);
    let w = 64u16.min(area.width);
    let inner_w = (w.saturating_sub(6)).max(1) as usize;
    let wrapped_lines = clean
        .lines()
        .map(|l| (l.chars().count().max(1) + inner_w - 1) / inner_w)
        .sum::<usize>()
        .max(1);
    let h = ((wrapped_lines as u16) + 6).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let white = Style::default().fg(rgb(theme::TEXT_PRIMARY));
    let bold = white.add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));

    let mut lines: Vec<Line> = clean
        .lines()
        .map(|l| Line::from(Span::styled(l.to_string(), white)))
        .collect();
    if lines.is_empty() {
        lines.push(Line::from(Span::styled("Connection closed.", white)));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .border_style(border_style)
        .style(Style::default().bg(rgb(theme::CANVAS_BG)))
        .title_top(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("N O T I C E", bold),
            Span::styled(" ├─", border_style),
        ]))
        .title_bottom(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("l", bold),
            Span::styled(" back  ", muted),
            Span::styled("q", bold),
            Span::styled(" quit ├─", muted),
        ]));

    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(block),
        rect,
    );
}

fn draw_nsfw_veil(f: &mut UiFrame, area: Rect) {
    let w = 54u16.min(area.width);
    let h = 7u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let bold = Style::default()
        .fg(rgb(theme::TEXT_PRIMARY))
        .add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));

    let lines = vec![
        Line::from(Span::styled(
            "Potential explicit content detected.",
            muted,
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("u", bold),
            Span::styled(" unhide   ", muted),
            Span::styled("n", bold),
            Span::styled(" next   ", muted),
            Span::styled("b", bold),
            Span::styled(" block   ", muted),
            Span::styled("r", bold),
            Span::styled(" report", muted),
        ]),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .border_style(border_style)
        .style(Style::default().bg(rgb(theme::CANVAS_BG)))
        .title_top(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("V I D E O  H I D D E N", bold),
            Span::styled(" ├─", border_style),
        ]));

    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_confirm_block_modal(f: &mut UiFrame, area: Rect, peer: &str) {
    let w = 52u16.min(area.width);
    let h = 8u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let bold = Style::default()
        .fg(rgb(theme::TEXT_PRIMARY))
        .add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));
    let alert = Style::default()
        .fg(rgb(theme::ACCENT_ALERT))
        .add_modifier(Modifier::BOLD);

    let lines = vec![
        Line::from(vec![
            Span::styled("Block ", muted),
            Span::styled(peer.to_string(), bold),
            Span::styled("?", muted),
        ]),
        Line::from(Span::styled("You will never match with them again.", muted)),
        Line::from(""),
        Line::from(vec![
            Span::styled("y / enter", alert),
            Span::styled(" block   ", muted),
            Span::styled("esc", bold),
            Span::styled(" cancel", muted),
        ]),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .border_style(border_style)
        .style(Style::default().bg(rgb(theme::CANVAS_BG)))
        .title_top(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("B L O C K  P E E R", bold),
            Span::styled(" ├─", border_style),
        ]));

    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_confirm_report_modal(
    f: &mut UiFrame,
    area: Rect,
    peer: &str,
    reason: &str,
    spin_tick: usize,
) {
    let w = 60u16.min(area.width);
    let h = 11u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let border_style = Style::default().fg(rgb(theme::BORDER_FG));
    let white = Style::default().fg(rgb(theme::TEXT_PRIMARY));
    let bold = white.add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));
    let alert = Style::default()
        .fg(rgb(theme::ACCENT_ALERT))
        .add_modifier(Modifier::BOLD);

    let max_vis = (w.saturating_sub(10)) as usize;
    let shown: String = if reason.chars().count() > max_vis {
        reason
            .chars()
            .rev()
            .take(max_vis)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    } else {
        reason.to_string()
    };
    let cursor = if spin_tick % 2 == 0 { "█" } else { " " };

    let lines = vec![
        Line::from(vec![
            Span::styled("Report & block ", muted),
            Span::styled(peer.to_string(), bold),
            Span::styled("?", muted),
        ]),
        Line::from(""),
        Line::from(Span::styled("Reason (optional):", muted)),
        Line::from(vec![
            Span::styled("> ", bold),
            Span::styled(shown, white),
            Span::styled(cursor, bold),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("enter", alert),
            Span::styled(" submit   ", muted),
            Span::styled("esc", bold),
            Span::styled(" cancel", muted),
        ]),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .border_style(border_style)
        .style(Style::default().bg(rgb(theme::CANVAS_BG)))
        .title_top(Line::from(vec![
            Span::styled("─┤ ", border_style),
            Span::styled("R E P O R T  P E E R", bold),
            Span::styled(" ├─", border_style),
        ]));

    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

/// Short retro oscilloscope static-to-signal sweep shown when skipping (`n`) or locking onto a new peer.
fn draw_tuning_modal(f: &mut UiFrame, area: Rect, frame: usize) {
    let wave_h = 5u16.min(area.height);
    let wave_w = (area.width.saturating_sub(12) as usize).clamp(16, 64);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(wave_w as u16) / 2,
        y: area.y + area.height.saturating_sub(wave_h) / 2,
        width: wave_w as u16,
        height: wave_h,
    };

    let muted = Style::default().fg(rgb(theme::TEXT_MUTED));
    let green = Style::default().fg(rgb(theme::ACCENT_GREEN));

    let lock = (frame as f32 / (TUNING_FRAMES.saturating_sub(4).max(1)) as f32).clamp(0.0, 1.0);
    let t = frame as f32 * 0.42;
    let mut rows = vec![String::with_capacity(wave_w); wave_h as usize];

    for x in 0..wave_w {
        let env = ((x as f32 / wave_w as f32) * std::f32::consts::PI).sin();
        let phase = x as f32 * 0.28 - t;
        let noise = ((x.wrapping_mul(53) ^ frame.wrapping_mul(29)) & 7) as f32 / 7.0 - 0.5;
        let y = ((phase.sin() * lock + noise * (1.0 - lock) * 1.6) * env).clamp(-1.0, 1.0);
        let target_row = (((y + 1.0) * 0.5 * (wave_h.saturating_sub(1)) as f32).round() as usize)
            .min(wave_h.saturating_sub(1) as usize);
        let ch = if lock < 0.7 && (x + frame) % 4 == 0 {
            '·'
        } else if y.abs() < 0.22 {
            '─'
        } else if y < 0.0 {
            '▀'
        } else {
            '▄'
        };
        for (r, row_str) in rows.iter_mut().enumerate() {
            row_str.push(if r == target_row { ch } else { ' ' });
        }
    }

    let style = if lock > 0.75 { green } else { muted };
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|s| Line::from(Span::styled(s, style)))
        .collect();
    f.render_widget(Paragraph::new(lines), rect);
}

/// Shifts ANSI cursor positioning (`\x1b[row;colH`) by `(col_offset, row_offset)`
/// so rendered video paints strictly inside a `ratatui` pane's `inner` rect.
pub fn shift_ansi_into(src: &str, col_offset: usize, row_offset: usize, dst: &mut String) {
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let start = i;
            i += 2;
            while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if i < bytes.len() {
                let cmd = bytes[i];
                let params = &src[start + 2..i];
                i += 1;
                if cmd == b'J' {
                    continue;
                }
                if cmd == b'H' {
                    let mut parts = params.split(';');
                    let r: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
                    let c: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
                    let _ = write!(dst, "\x1b[{};{}H", r + row_offset, c + col_offset);
                    continue;
                }
                dst.push_str(&src[start..i]);
                continue;
            }
        }
        if let Some(ch) = src[i..].chars().next() {
            dst.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
}
