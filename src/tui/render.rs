//! All drawing: list panel, log panel, footer, flash banner, and the
//! help / settings / askpass popups.

use super::app::{
    effective_log_height, fmt_bytes, fmt_elapsed, fmt_total, palette_matches, resize_hover, App,
    Focus, SortMode, ACCENT, MUTED, PALETTE_COMMANDS,
};
use crate::watcher::{Health, Level};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph};
use std::time::Duration;

fn whoami() -> String {
    std::env::var("USER").unwrap_or_else(|_| "?".into())
}

/// animated spinner frame for in-flight states (connecting / restarting);
/// advances with wall-clock time, repaints driven by the fast heartbeat
fn spinner_frame() -> &'static str {
    const FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    FRAMES[(ms / 120) as usize % FRAMES.len()]
}

/// shorten `s` to at most `max` display chars, ending with … when cut
fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// cut a styled line to `width` cells, ending with … — terminal UIs
/// truncate, they never spill or wrap list rows
fn truncate_line(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let mut out: Vec<Span> = Vec::new();
    let mut used = 0usize;
    for span in line.spans {
        let w = span.width();
        if used + w <= width.saturating_sub(1) {
            used += w;
            out.push(span);
        } else {
            let room = width.saturating_sub(1 + used);
            let mut text: String = span.content.chars().take(room).collect();
            text.push('…');
            out.push(Span::styled(text, span.style));
            break;
        }
    }
    Line::from(out)
}

pub(super) fn level_color(level: Level) -> Color {
    match level {
        Level::Debug => MUTED,
        Level::Info => Color::White,
        Level::Warn => Color::Yellow,
    }
}

pub(super) fn ui(f: &mut ratatui::Frame, app: &mut App) {
    app.term_height = f.area().height;
    app.term_width = f.area().width;
    let area = f.area();
    let small = area.width < 80 || area.height < 24;
    let show_log = !small;
    let log_height = if small { 3 } else { effective_log_height(app) };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
            Constraint::Length(log_height),
            Constraint::Length(1),
        ])
        .split(area);

    // dashboard layout: host rail | port table | inspector, log underneath
    let wide = area.width >= 110 && !app.show_hosts && !small;
    let mut hosts_chunk = ratatui::layout::Rect::default();
    let mut table_chunk = chunks[0];
    let mut card_chunk = None;
    if !app.show_hosts {
        if wide {
            let horiz = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(22),
                    Constraint::Min(34),
                    Constraint::Length(42),
                ])
                .split(chunks[0]);
            hosts_chunk = horiz[0];
            table_chunk = horiz[1];
            card_chunk = Some(horiz[2]);
        } else if !small && app.inspect_overlay && area.width >= 72 {
            let horiz = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(30), Constraint::Length(40)])
                .split(chunks[0]);
            table_chunk = horiz[0];
            card_chunk = Some(horiz[1]);
        }
    }
    app.hosts_area = hosts_chunk;
    let (head_chunk, list_chunk) = if app.show_hosts || small {
        (ratatui::layout::Rect::default(), table_chunk)
    } else {
        let v = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(3)])
            .split(table_chunk);
        (v[0], v[1])
    };
    app.list_area = list_chunk;
    let row_width = (list_chunk.width as usize).saturating_sub(4);
    app.log_area = if show_log {
        chunks[1]
    } else {
        Default::default()
    };

    // --- host rail ---
    if wide {
        let hosts = app.hosts_list();
        let mut items: Vec<ListItem> = Vec::new();
        let all_active = app.host_filter.is_none();
        items.push(ListItem::new(Line::from(vec![
            Span::styled(
                if all_active { "● " } else { "○ " },
                Style::default().fg(if all_active { ACCENT } else { MUTED }),
            ),
            Span::styled(
                format!("all hosts · {}", app.entries.len()),
                Style::default().fg(if all_active { ACCENT } else { Color::White }),
            ),
        ])));
        for h in &hosts {
            let health = app.masters.get(h).copied().unwrap_or(Health::Down);
            let (dot, color) = if app.pending_master.contains(h) {
                (spinner_frame(), Color::Yellow)
            } else {
                match health {
                    Health::Up => ("●", Color::Green),
                    Health::Degraded => ("●", Color::Yellow),
                    Health::Down => ("○", Color::Red),
                }
            };
            let count = app.entries.iter().filter(|e| e.host == *h).count();
            let paused = app.paused.get(h).copied().unwrap_or(false);
            let active = app.host_filter.as_deref() == Some(h.as_str());
            let mut spans = vec![
                Span::styled(format!("{dot} "), Style::default().fg(color)),
                Span::styled(
                    format!("{:<13}", ellipsize(h, 13)),
                    Style::default().fg(if active { ACCENT } else { Color::White }),
                ),
                Span::styled(format!(" {count:>2}"), Style::default().fg(MUTED)),
            ];
            if paused {
                spans.push(Span::styled(" ⏸", Style::default().fg(Color::Yellow)));
            }
            items.push(ListItem::new(Line::from(spans)));
        }
        let border = if app.focus == Focus::Hosts {
            ACCENT
        } else {
            MUTED
        };
        let list = List::new(items)
            .block(
                Block::default()
                    .title(" hosts ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border)),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        if app.hosts_state.selected().is_none() {
            app.hosts_state.select(Some(0));
        }
        f.render_stateful_widget(list, hosts_chunk, &mut app.hosts_state);
    }

    // --- port table ---
    if !head_chunk.is_empty() {
        let header = Line::from(vec![
            Span::styled(
                format!(" {:<15}", "APP"),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<9}", "LOCAL"),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<26}", "TARGET"),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<5}", "CONN"),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<11}", "RATE"),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "AGE",
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
        ]);
        f.render_widget(
            Paragraph::new(truncate_line(header, table_chunk.width as usize)),
            head_chunk,
        );
    }

    let items: Vec<ListItem> = if app.show_hosts {
        app.ssh_hosts
            .iter()
            .map(|h| {
                let watched = app.masters.contains_key(&h.alias);
                let dot = if watched {
                    Span::styled("● ", Style::default().fg(Color::Green))
                } else {
                    Span::styled("○ ", Style::default().fg(MUTED))
                };
                let target = h.hostname.clone().unwrap_or_else(|| "(no HostName)".into());
                let user = h.user.clone().unwrap_or_else(whoami);
                let mut spans = vec![
                    dot,
                    Span::styled(format!("{:<20} ", h.alias), Style::default().fg(ACCENT)),
                    Span::raw(format!("{user}@{target} ")),
                ];
                if let Some(p) = h.port {
                    spans.push(Span::styled(format!(":{p} "), Style::default().fg(MUTED)));
                }
                let multiplexed = matches!(h.control_master.as_deref(), Some("auto") | Some("yes"))
                    && h.control_path.is_some();
                if multiplexed {
                    spans.push(Span::styled("⚡ ", Style::default().fg(Color::Green)));
                }
                if let Some(persist) = &h.control_persist {
                    spans.push(Span::styled(
                        format!("∞ {persist} "),
                        Style::default().fg(MUTED),
                    ));
                }
                for w in h.wicket_warnings() {
                    spans.push(Span::styled(
                        format!("⚠ {w} "),
                        Style::default().fg(Color::Yellow),
                    ));
                }
                ListItem::new(truncate_line(Line::from(spans), row_width))
            })
            .collect()
    } else {
        let vis = app.visible();
        vis.iter()
            .map(|&i| {
                let e = &app.entries[i];
                let host = &e.host;
                let fwd = &e.fwd;
                let waiting = app
                    .pending
                    .contains(&(e.host.clone(), fwd.port))
                    .then(|| Span::styled("⏳ ", Style::default().fg(Color::Yellow)));
                let warn = fwd.error.as_ref().map(|_| {
                    if fwd.conflict {
                        Span::styled("✖ ", Style::default().fg(Color::Red))
                    } else {
                        Span::styled("⚠ ", Style::default().fg(Color::Yellow))
                    }
                });
                let rev = fwd.reverse.then(|| {
                    if fwd.owned {
                        Span::styled("⇤R ", Style::default().fg(Color::LightBlue))
                    } else {
                        Span::styled("⇤R ", Style::default().fg(MUTED))
                    }
                });
                let dyn_tag = fwd
                    .dynamic
                    .then(|| Span::styled("D ", Style::default().fg(Color::Magenta)));
                let app_name = process_cell(app, fwd);
                let arrow = if fwd.dynamic {
                    format!("SOCKS5 {}:{}", fwd.bind, fwd.local_port())
                } else if fwd.reverse {
                    format!("⇤R {host}:{}", fwd.port)
                } else {
                    format!("→ {host}:{}", fwd.remote)
                };
                let conns = fwd
                    .conns
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into());
                let rate = match (fwd.rate_sent, fwd.rate_received) {
                    (Some(s), Some(r)) if s > 0 || r > 0 => {
                        format!("↑{} ↓{}", fmt_bytes(s), fmt_bytes(r))
                    }
                    _ => "—".into(),
                };
                let mut line = Line::from(vec![
                    Span::styled(
                        format!("{:<15}", ellipsize(&app_name, 15)),
                        Style::default().fg(if app_name == "—" {
                            MUTED
                        } else {
                            Color::White
                        }),
                    ),
                    Span::styled(format!(":{:<7}", fwd.port), Style::default().fg(ACCENT)),
                    Span::styled(
                        format!("{:<26}", ellipsize(&arrow, 26)),
                        Style::default().fg(MUTED),
                    ),
                    Span::raw(format!("{:<5}", ellipsize(&conns, 5))),
                    Span::raw(format!("{:<11}", ellipsize(&rate, 11))),
                    Span::styled(fmt_elapsed(fwd.since.elapsed()), Style::default().fg(MUTED)),
                ]);
                if let Some(w) = warn {
                    line.spans.insert(0, w);
                }
                if let Some(w) = waiting {
                    line.spans.insert(0, w);
                }
                if let Some(r) = rev {
                    line.spans.insert(0, r);
                }
                if let Some(d) = dyn_tag {
                    line.spans.insert(0, d);
                }
                truncate_line(line, row_width)
            })
            .map(ListItem::new)
            .collect()
    };

    let title = if app.show_hosts {
        format!(
            " ssh hosts · {} in ~/.ssh/config · Enter connect/disconnect · s back ",
            app.ssh_hosts.len()
        )
    } else {
        let mut title = format!(
            " forwards · {} active across {} host(s) ",
            app.entries.len(),
            app.masters.len(),
        );
        if let Some(h) = &app.host_filter {
            title.push_str(&format!("· host:{} ", ellipsize(h, 16)));
        }
        if app.sort != SortMode::Port {
            title.push_str(&format!("⇅:{} ", app.sort.label()));
        }
        if let Some(f) = &app.filter {
            title.push_str(&format!("⌕\"{}\" ", ellipsize(f, 16)));
        }
        if app.filter.is_some() || app.sort != SortMode::Port || app.host_filter.is_some() {
            title.push_str("(Esc clear) ");
        }
        title
    };

    let list_border =
        if (app.focus == Focus::Hosts && wide) || (app.focus == Focus::Log && show_log) {
            MUTED
        } else {
            ACCENT
        };
    let empty_hint: Option<Vec<Line>> = if items.is_empty() {
        let lines = if app.show_hosts {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  no Host entries found in ~/.ssh/config",
                    Style::default().fg(MUTED),
                )),
                Line::from(Span::styled(
                    "  add one, or pass a host on the command line",
                    Style::default().fg(MUTED),
                )),
            ]
        } else if app.filter.is_some() || app.host_filter.is_some() {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  no forwards match the filter",
                    Style::default().fg(MUTED),
                )),
                Line::from(Span::styled("  Esc clears it", Style::default().fg(MUTED))),
            ]
        } else if app.masters.is_empty() && app.polls.is_empty() {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  nothing watched yet",
                    Style::default().fg(MUTED),
                )),
                Line::from(Span::styled(
                    "  press s to pick a host from ~/.ssh/config",
                    Style::default().fg(ACCENT),
                )),
            ]
        } else {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  no forwards yet",
                    Style::default().fg(MUTED),
                )),
                Line::from(Span::styled(
                    "  start a listener on the remote host, or press D for a SOCKS proxy",
                    Style::default().fg(MUTED),
                )),
            ]
        };
        Some(lines)
    } else {
        None
    };
    let list = List::new(items)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(list_border)),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("  ");
    f.render_stateful_widget(list, list_chunk, &mut app.list_state);
    if let Some(lines) = empty_hint {
        let inner = ratatui::layout::Rect {
            x: list_chunk.x + 1,
            y: list_chunk.y + 1,
            width: list_chunk.width.saturating_sub(2),
            height: list_chunk.height.saturating_sub(2),
        };
        f.render_widget(Paragraph::new(lines), inner);
    }
    if let Some(card) = card_chunk {
        render_detail_card(f, card, app);
    }

    // transient event banner; auto-clears after 3s
    if let Some((msg, color, since)) = &app.flash {
        if since.elapsed() > Duration::from_secs(3) {
            app.flash = None;
        } else {
            use ratatui::layout::{Alignment, Rect};
            let area = Rect {
                x: f.area().width.saturating_sub(msg.len() as u16 + 6) / 2,
                y: 0,
                width: (msg.len() as u16 + 6).min(f.area().width),
                height: 1,
            };
            let banner = Paragraph::new(format!("  {msg}  "))
                .style(
                    Style::default()
                        .fg(Color::Black)
                        .bg(*color)
                        .add_modifier(Modifier::BOLD),
                )
                .alignment(Alignment::Center);
            f.render_widget(ratatui::widgets::Clear, area);
            f.render_widget(banner, area);
        }
    }

    if show_log {
        let vis_idx = app.visible_log();
        let cursor = if app.focus == Focus::Log {
            app.log_cursor
                .map(|c| c.min(vis_idx.len().saturating_sub(1)))
        } else {
            None
        };
        let visible: Vec<Line> = vis_idx
            .iter()
            .enumerate()
            .map(|(row, &i)| {
                let (l, t, m) = &app.log[i];
                let line = Line::from(vec![
                    Span::styled(
                        format!("{t} {:<5} ", format!("{l:?}").to_lowercase()),
                        Style::default().fg(level_color(*l)),
                    ),
                    Span::raw(m.clone()),
                ]);
                if cursor == Some(row) {
                    line.style(Style::default().add_modifier(Modifier::REVERSED))
                } else {
                    line
                }
            })
            .collect();
        let log_width = (chunks[1].width as usize).saturating_sub(2);
        let visible: Vec<Line> = visible
            .into_iter()
            .map(|line| truncate_line(line, log_width))
            .collect();
        let inner_height = chunks[1].height.saturating_sub(2) as usize;
        let max_scroll = visible.len().saturating_sub(inner_height) as u16;
        app.log_scroll = app.log_scroll.min(max_scroll);
        // keep the cursor line inside the viewport
        if let Some(c) = cursor {
            let h = inner_height.max(1);
            let top = (max_scroll - app.log_scroll) as usize;
            if c < top {
                app.log_scroll = max_scroll.saturating_sub(c as u16);
            } else if c >= top + h {
                app.log_scroll = max_scroll.saturating_sub((c + 1 - h) as u16);
            }
        }
        let scrolled = app.log_scroll > 0;
        let mut title = format!(
            " log [{}]{} ",
            format!("{:?}", app.log_level).to_lowercase(),
            if scrolled { " · scrolled" } else { "" }
        );
        if let Some(c) = cursor {
            title.push_str(&format!("· line {}/{} ", c + 1, visible.len()));
        }
        if let Some(flt) = &app.log_filter {
            title.push_str(&format!("⌕\"{}\" ", ellipsize(flt, 16)));
        }
        let border_color = if app.resize_drag {
            title.push_str("⇕ resize ");
            Color::Green
        } else if resize_hover(app) {
            title.push_str("⇕ drag ");
            Color::Yellow
        } else if app.focus == Focus::Log {
            ACCENT
        } else {
            MUTED
        };
        let visible = if visible.is_empty() {
            vec![Line::from(Span::styled(
                " log is empty",
                Style::default().fg(MUTED),
            ))]
        } else {
            visible
        };
        let log = Paragraph::new(visible)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border_color)),
            )
            .scroll((max_scroll - app.log_scroll, 0));
        f.render_widget(log, chunks[1]);
    }

    if let Some(host) = &app.confirm_stop {
        let n = app.entries.iter().filter(|e| e.host == *host).count();
        let prompt = Line::from(vec![
            Span::styled(
                " disconnect ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            ),
            Span::raw(format!(" {host} ?  ")),
            Span::styled(" y ", Style::default().fg(ACCENT)),
            Span::raw(format!("drop {n} forward(s) · ")),
            Span::styled(" n ", Style::default().fg(ACCENT)),
            Span::raw("keep them · "),
            Span::styled(" Esc ", Style::default().fg(ACCENT)),
            Span::raw("cancel"),
        ]);
        f.render_widget(Paragraph::new(prompt), chunks[2]);
        return;
    }

    if let Some((host, port, reverse)) = &app.confirm_drop {
        let what = if *reverse {
            format!("reverse :{port}")
        } else {
            format!(":{port}")
        };
        let prompt = Line::from(vec![
            Span::styled(
                " drop ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            ),
            Span::raw(format!(" {host} {what} ?  ")),
            Span::styled(" y ", Style::default().fg(ACCENT)),
            Span::raw("confirm · "),
            Span::styled(" any other key ", Style::default().fg(ACCENT)),
            Span::raw("cancel"),
        ]);
        f.render_widget(Paragraph::new(prompt), chunks[2]);
        return;
    }

    if let Some((host, input)) = &app.rev_input {
        let prompt = Line::from(vec![
            Span::styled(" reverse -R ", Style::default().fg(Color::Black).bg(ACCENT)),
            Span::raw(format!(" {host}  ")),
            Span::raw(input.clone()),
            Span::styled("▏", Style::default().fg(ACCENT)),
            Span::raw("  remote=local · "),
            Span::styled(" Enter ", Style::default().fg(ACCENT)),
            Span::raw("add · "),
            Span::styled(" Esc ", Style::default().fg(ACCENT)),
            Span::raw("cancel"),
        ]);
        f.render_widget(Paragraph::new(prompt), chunks[2]);
        return;
    }

    if let Some((host, input)) = &app.dyn_input {
        let prompt = Line::from(vec![
            Span::styled(" dynamic -D ", Style::default().fg(Color::Black).bg(ACCENT)),
            Span::raw(format!(" {host}  ")),
            Span::raw(input.clone()),
            Span::styled("▏", Style::default().fg(ACCENT)),
            Span::raw("  [bind:]port (empty = 1080) · "),
            Span::styled(" Enter ", Style::default().fg(ACCENT)),
            Span::raw("add · "),
            Span::styled(" Esc ", Style::default().fg(ACCENT)),
            Span::raw("cancel"),
        ]);
        f.render_widget(Paragraph::new(prompt), chunks[2]);
        return;
    }

    if let Some(input) = &app.filter_input {
        let prompt = Line::from(vec![
            Span::styled(" filter ", Style::default().fg(Color::Black).bg(ACCENT)),
            Span::raw(format!(" {input}")),
            Span::styled("▏", Style::default().fg(ACCENT)),
            Span::raw("  "),
            Span::styled(" Enter ", Style::default().fg(ACCENT)),
            Span::raw("apply · "),
            Span::styled(" Esc ", Style::default().fg(ACCENT)),
            Span::raw("cancel"),
        ]);
        f.render_widget(Paragraph::new(prompt), chunks[2]);
        return;
    }

    // footer: one dot + label per host (with poll interval), then global state
    // (view/verbosity/filter), then keybinds
    let mut spans: Vec<Span> = Vec::new();
    // hosts that reported metadata but no health yet are still connecting
    for host in app.polls.keys() {
        if !app.masters.contains_key(host) {
            spans.push(Span::styled(
                spinner_frame(),
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::raw(format!(" {host} connecting ")));
        }
    }
    for (host, health) in &app.masters {
        let (dot, color) = if app.pending_master.contains(host) {
            (spinner_frame(), Color::Yellow) // restart in flight
        } else {
            match health {
                Health::Up => ("●", Color::Green),
                Health::Degraded => ("●", Color::Yellow),
                // down = master restart loop with backoff: show activity
                Health::Down => (spinner_frame(), Color::Red),
            }
        };
        spans.push(Span::styled(dot, Style::default().fg(color)));
        let poll = app
            .polls
            .get(host)
            .map(|s| format!(" {s}s"))
            .unwrap_or_default();
        let mut label = format!(" {host}{poll} ");
        if app.paused.get(host).copied().unwrap_or(false) {
            label = format!("{label}⏸ ");
        }
        spans.push(Span::raw(label));
    }
    spans.extend([
        Span::styled(" · ", Style::default().fg(MUTED)),
        Span::raw(format!(
            "[{}]",
            format!("{:?}", app.log_level).to_lowercase()
        )),
    ]);
    if let Some(f) = &app.filter {
        spans.extend([
            Span::raw(" filter:"),
            Span::styled(
                format!("\"{}\"", ellipsize(f, 16)),
                Style::default().fg(ACCENT),
            ),
        ]);
    }
    // keybind hints for the CURRENT context (browser / log focus /
    // forwards list), in priority order; on narrow terminals the tail is
    // dropped (never clipped mid-word) and the help hint closes the line
    const HINTS_BROWSER: &[(&str, &str)] = &[
        ("Enter ", "connect/disconnect"),
        (" s ", "back"),
        ("↑↓/jk", "select"),
        (" ? ", "help"),
        (" q ", "quit"),
    ];
    const HINTS_LOG: &[(&str, &str)] = &[
        ("j/k ", "line"),
        ("Enter ", "open"),
        (" y ", "copy"),
        (" / ", "filter"),
        (" G ", "follow"),
        (" Tab ", "focus"),
        (" ? ", "help"),
        (" q ", "quit"),
    ];
    const HINTS_FORWARDS: &[(&str, &str)] = &[
        (" q ", "quit"),
        (" s ", "hosts"),
        ("↑↓/jk", "select"),
        (" Tab ", "focus"),
        (" d ", "drop"),
        (" D ", "SOCKS"),
        (" R ", "add -R"),
        (" i ", "inspector"),
        (" x ", "disconnect"),
        (" c ", "copy"),
        (" I ", "icons"),
        (" m ", "master"),
        (" p ", "pause"),
        (" / ", "filter"),
        (" S ", "sort"),
        (" +/- ", "verbosity"),
        (" ? ", "help"),
    ];
    let hints = if app.show_hosts {
        HINTS_BROWSER
    } else if app.focus == Focus::Log && show_log {
        HINTS_LOG
    } else {
        HINTS_FORWARDS
    };
    spans.push(Span::raw(" · "));
    let mut used: usize = spans.iter().map(|s| s.width()).sum();
    let width = f.area().width as usize;
    // reserve room for the closing "… · ? help" fallback
    let reserve = 11;
    let mut shown = 0;
    for (key, desc) in hints {
        // display width, not byte length (↑↓ are multibyte)
        let w = Span::raw(*key).width() + desc.len() + 3; // "key desc · "
        if used + w + reserve > width {
            break;
        }
        spans.push(Span::styled(key.to_string(), Style::default().fg(ACCENT)));
        spans.push(Span::raw(format!("{desc} · ")));
        used += w;
        shown += 1;
    }
    if shown < hints.len() {
        spans.push(Span::styled("… · ", Style::default().fg(MUTED)));
        spans.push(Span::styled(" ? ", Style::default().fg(ACCENT)));
        spans.push(Span::raw("help"));
    } else if let Some(last) = spans.last_mut() {
        // drop the trailing separator after the final hint
        *last = Span::raw(last.content.trim_end_matches(" · ").to_string());
    }
    f.render_widget(Paragraph::new(Line::from(spans)), chunks[2]);

    if let Some((input, sel)) = &app.palette {
        render_palette(f, input, *sel);
    }
    if app.show_help {
        render_help(f);
    }
    if app.show_settings {
        render_settings(f, app);
    }
    if app.show_log_detail {
        if let Some(c) = app.log_cursor {
            let vis = app.visible_log();
            if let Some(&i) = vis.get(c) {
                let (l, t, m) = app.log[i].clone();
                render_log_detail(f, l, &t, &m);
            }
        }
    }
    if let Some((host, prompt, input, _, attempt)) = &app.askpass {
        render_askpass(
            f,
            host,
            prompt,
            input,
            !app.askpass_queue.is_empty(),
            *attempt,
            app.askpass_max,
        );
    }
}

#[allow(clippy::too_many_arguments)]
/// fuzzy command palette (Ctrl-K / `:`): filter input + matching commands
fn render_palette(f: &mut ratatui::Frame, input: &str, sel: usize) {
    use ratatui::layout::{Alignment, Rect};
    use ratatui::widgets::Clear;

    let matches = palette_matches(input);
    let sel = sel.min(matches.len().saturating_sub(1));
    let visible = 8usize;
    let width = 60u16.min(f.area().width.saturating_sub(4));
    let height = (visible as u16 + 4).min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: 2,
        width,
        height,
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("> ", Style::default().fg(ACCENT)),
            Span::raw(input.to_string()),
            Span::styled("▏", Style::default().fg(ACCENT)),
        ]),
        Line::from(""),
    ];
    // scroll the match window so the selection stays visible
    let top = sel.saturating_sub(visible - 1);
    for (row, &ci) in matches.iter().enumerate().skip(top).take(visible) {
        let cmd = &PALETTE_COMMANDS[ci];
        let selected = row == sel;
        lines.push(Line::from(vec![
            Span::styled(
                if selected { " › " } else { "   " },
                Style::default().fg(ACCENT),
            ),
            Span::styled(
                format!("{:<40}", ellipsize(cmd.name, 38)),
                if selected {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ),
            Span::styled(cmd.key, Style::default().fg(MUTED)),
        ]));
    }
    if matches.is_empty() {
        lines.push(Line::from(Span::styled(
            "   no matching command",
            Style::default().fg(MUTED),
        )));
    }
    let block = Block::default()
        .title(" command palette — Enter runs · Esc closes ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left);
    f.render_widget(Clear, area);
    f.render_widget(para, area);
}

const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// unicode sparkline scaled to the window's max; keeps the newest `width`
/// samples, one cell each (all-zero history renders as a flat baseline)
fn sparkline(samples: &[u64], width: usize) -> String {
    let max = samples.iter().max().copied().unwrap_or(0);
    samples[samples.len().saturating_sub(width)..]
        .iter()
        .map(|&v| {
            let idx = if max == 0 {
                0
            } else {
                ((v as f64 / max as f64) * 7.0).round() as usize
            };
            SPARK[idx.min(7)]
        })
        .collect()
}

/// labeled detail card for the selected forward (detailed view)
fn proc_display(app: &App, p: &crate::process::ProcInfo) -> String {
    match (app.icons, crate::process::icon_for(&p.name)) {
        (true, Some(icon)) => format!("{icon} {}", p.name),
        _ => p.name.clone(),
    }
}

/// the APP column: remote listener first, then whoever is using the tunnel
fn process_cell(app: &App, fwd: &crate::watcher::Forward) -> String {
    if let Some(p) = &fwd.remote_proc {
        return proc_display(app, p);
    }
    if let Some(p) = fwd.client_procs.first() {
        return proc_display(app, p);
    }
    if fwd.dynamic {
        "socks5".into()
    } else {
        "—".into()
    }
}

fn render_detail_card(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    use ratatui::widgets::Wrap;

    fn field(name: &str, spans: Vec<Span<'static>>) -> Line<'static> {
        let mut v = vec![Span::styled(
            format!(" {name:<9}"),
            Style::default().fg(MUTED),
        )];
        v.extend(spans);
        Line::from(v)
    }
    let lines: Vec<Line> = match app.selected_entry() {
        None => vec![
            Line::from(""),
            Line::from(Span::styled(
                "  no forward selected",
                Style::default().fg(MUTED),
            )),
        ],
        Some(e) => {
            let fwd = &e.fwd;
            let mut lines = vec![
                field(
                    "host",
                    vec![Span::styled(e.host.clone(), Style::default().fg(ACCENT))],
                ),
                field(
                    "status",
                    vec![if fwd.conflict {
                        Span::styled("✖ port conflict", Style::default().fg(Color::Red))
                    } else if fwd.error.is_some() {
                        Span::styled("⚠ error", Style::default().fg(Color::Yellow))
                    } else if fwd.dynamic {
                        Span::styled("● SOCKS5 proxy", Style::default().fg(Color::Magenta))
                    } else if fwd.reverse && fwd.owned {
                        Span::styled("⇤R reverse (wicket)", Style::default().fg(Color::LightBlue))
                    } else if fwd.reverse {
                        Span::styled("⇤R reverse (external)", Style::default().fg(MUTED))
                    } else {
                        Span::styled("● healthy", Style::default().fg(Color::Green))
                    }],
                ),
                field(
                    "local",
                    vec![Span::raw(format!("{}:{}", fwd.bind, fwd.local_port()))],
                ),
                field(
                    "remote",
                    vec![if fwd.dynamic {
                        Span::raw(format!("socks5h://{}:{}", fwd.bind, fwd.local_port()))
                    } else {
                        Span::raw(format!("{}:{}", e.host, fwd.remote))
                    }],
                ),
                field(
                    "command",
                    vec![Span::styled(
                        fwd.ssh_command(&e.host),
                        Style::default().fg(MUTED),
                    )],
                ),
                field("uptime", vec![Span::raw(fmt_elapsed(fwd.since.elapsed()))]),
            ];
            if let Some(p) = &fwd.remote_proc {
                lines.push(field(
                    "process",
                    vec![Span::raw(
                        format!(
                            "{} {}",
                            proc_display(app, p),
                            p.pid.map(|i| format!("(pid {i})")).unwrap_or_default()
                        )
                        .trim()
                        .to_string(),
                    )],
                ));
            }
            if !fwd.client_procs.is_empty() {
                let names: Vec<String> = fwd
                    .client_procs
                    .iter()
                    .map(|p| proc_display(app, p))
                    .collect();
                lines.push(field("clients", vec![Span::raw(names.join(", "))]));
            }
            if fwd.dynamic {
                lines.push(Line::from(Span::styled(
                    " use: curl --socks5-hostname 127.0.0.1:<port> …",
                    Style::default().fg(MUTED),
                )));
            }
            if fwd.attempts > 1 {
                lines.push(field("attempts", vec![Span::raw(fwd.attempts.to_string())]));
            }
            if let Some(n) = fwd.conns {
                lines.push(field("conns", vec![Span::raw(n.to_string())]));
            }
            if let (Some(s), Some(r)) = (fwd.rate_sent, fwd.rate_received) {
                lines.push(field(
                    "throughput",
                    vec![Span::raw(format!("↑ {} ↓ {}", fmt_bytes(s), fmt_bytes(r)))],
                ));
            }
            if fwd.bytes_sent > 0 || fwd.bytes_received > 0 {
                lines.push(field(
                    "total",
                    vec![Span::raw(format!(
                        "↑ {} ↓ {}",
                        fmt_total(fwd.bytes_sent),
                        fmt_total(fwd.bytes_received)
                    ))],
                ));
            }
            // rate history as sparklines: received on top, sent below
            if let Some(hist) = app.rates.get(&(e.host.clone(), fwd.port)) {
                if hist.len() >= 2 {
                    let w = (area.width as usize).saturating_sub(13).clamp(10, 40);
                    let rx: Vec<u64> = hist.iter().map(|&(_, r)| r).collect();
                    let tx: Vec<u64> = hist.iter().map(|&(s, _)| s).collect();
                    lines.push(field(
                        "rx",
                        vec![Span::styled(sparkline(&rx, w), Style::default().fg(ACCENT))],
                    ));
                    lines.push(field(
                        "tx",
                        vec![Span::styled(
                            sparkline(&tx, w),
                            Style::default().fg(Color::LightBlue),
                        )],
                    ));
                }
            }
            if let Some(d) = fwd.last_error {
                lines.push(field(
                    "last error",
                    vec![Span::styled(
                        format!("lasted {}", fmt_elapsed(d)),
                        Style::default().fg(Color::Yellow),
                    )],
                ));
            }
            if fwd.conflict {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    " press a to retry on a free local port",
                    Style::default().fg(Color::Red),
                )));
            }
            lines
        }
    };
    let card = Paragraph::new(lines)
        .block(
            Block::default()
                .title(" detail ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(card, area);
}

/// full-text view of one log line: timestamp, level, wrapped message
fn render_log_detail(f: &mut ratatui::Frame, level: Level, time: &str, msg: &str) {
    use ratatui::layout::{Alignment, Rect};
    use ratatui::widgets::{Clear, Wrap};

    let width = 70u16.min(f.area().width.saturating_sub(4));
    let height = 12u16.min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    };
    let lines = vec![
        Line::from(vec![
            Span::styled(" time  ", Style::default().fg(Color::Black).bg(ACCENT)),
            Span::raw(format!(" {time}")),
        ]),
        Line::from(vec![
            Span::styled(" level ", Style::default().fg(Color::Black).bg(ACCENT)),
            Span::styled(
                format!(" {}", level.label()),
                Style::default().fg(level_color(level)),
            ),
        ]),
        Line::from(""),
        Line::from(msg.to_string()),
    ];
    let block = Block::default()
        .title(" log line — Esc closes ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left)
        .wrap(Wrap { trim: false });
    f.render_widget(Clear, area);
    f.render_widget(para, area);
}

fn render_askpass(
    f: &mut ratatui::Frame,
    host: &str,
    prompt: &str,
    input: &str,
    queued: bool,
    attempt: u32,
    max: u32,
) {
    use ratatui::layout::{Alignment, Rect};
    use ratatui::widgets::Clear;

    let width = 54u16.min(f.area().width.saturating_sub(4));
    let height = 8u16.min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    };
    let masked: String = input.chars().map(|_| '●').collect();
    let lines = vec![
        Line::from(vec![
            Span::styled(" host ", Style::default().fg(Color::Black).bg(ACCENT)),
            Span::raw(format!(" {host}")),
            Span::styled(
                format!("  attempt {attempt}/{max}"),
                if attempt >= max {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default().fg(MUTED)
                },
            ),
        ]),
        Line::from(prompt.to_string()),
        Line::from(""),
        Line::from(vec![
            Span::raw(" "),
            Span::styled(&masked, Style::default().fg(ACCENT)),
            Span::styled("▏", Style::default().fg(ACCENT)),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(" Enter ", Style::default().fg(ACCENT)),
            Span::raw("submit · "),
            Span::styled(" Esc ", Style::default().fg(ACCENT)),
            Span::raw("cancel"),
            if queued {
                Span::styled(" · +1 more queued", Style::default().fg(Color::Yellow))
            } else {
                Span::raw("")
            },
        ]),
    ];
    let block = Block::default()
        .title(" ssh — password / passphrase ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left);
    f.render_widget(Clear, area);
    f.render_widget(para, area);
}

const HELP_ROWS: &[(&str, &str)] = &[
    ("↑/↓ or j/k", "select a forward"),
    (
        "F2 / Ctrl-s",
        "settings panel (icons, log level, notifications, pause all)",
    ),
    ("d", "drop selected forward (asks y/n)"),
    (
        "R",
        "add a reverse forward (-R remote=local) on the selected host",
    ),
    (
        "x",
        "disconnect the selected forward's host (y drops its forwards, n keeps them)",
    ),
    ("a", "retry a port-conflicted forward on a free local port"),
    ("c or y", "copy selected forward's ssh -L/-R command"),
    ("o", "open selected forward in browser"),
    ("m", "restart selected host's master connection"),
    ("p", "pause/resume polling the selected host"),
    (
        "Tab / Shift-Tab",
        "switch focus between hosts, the forward list and the log",
    ),
    ("j/k (log focused)", "move the log cursor"),
    (
        "Enter (log focused)",
        "open the full log line in an overlay",
    ),
    ("y (log focused)", "copy the selected log line"),
    ("/ (log focused)", "filter log messages"),
    ("+ / -", "raise/lower log verbosity (debug/info/warn)"),
    ("PgUp/PgDown", "scroll the log"),
    ("g / G", "jump to oldest/newest log line"),
    ("[ / ]", "shrink/grow the log panel"),
    (
        "drag (mouse)",
        "resize the log panel (border glows yellow, green while dragging)",
    ),
    ("click / wheel", "select + scroll the list and log"),
    ("double-click", "drop the clicked forward (asks y/n)"),
    ("s", "toggle the ~/.ssh/config host browser"),
    ("S", "cycle sort order (host/port → age → port)"),
    ("/ or f", "filter forwards (host/port/substring)"),
    ("Esc (with filter)", "clear the active filter"),
    (
        "Enter (in browser)",
        "connect / disconnect the selected host",
    ),
    ("Esc", "reset panel size, cancel prompts, close help"),
    ("Ctrl-K or :", "command palette (search + run any action)"),
    ("?", "toggle this help"),
    ("q", "quit (forwards survive via ControlPersist)"),
];

/// number of editable rows in the settings panel
pub(super) const SETTINGS_ROWS: usize = 4;

fn render_settings(f: &mut ratatui::Frame, app: &App) {
    use ratatui::layout::{Alignment, Rect};
    use ratatui::widgets::Clear;

    let width = 46u16.min(f.area().width.saturating_sub(4));
    let height = (SETTINGS_ROWS as u16 + 5).min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    };
    let all_paused = !app.masters.is_empty()
        && app
            .masters
            .keys()
            .all(|h| app.paused.get(h).copied().unwrap_or(false));
    let rows: [(&str, String); SETTINGS_ROWS] = [
        (
            "process icons",
            format!("‹ {} ›", if app.icons { "on" } else { "off" }),
        ),
        ("log level", format!("‹ {} ›", app.log_level.label())),
        (
            "notifications",
            format!("‹ {} ›", if app.notify { "on" } else { "off" }),
        ),
        (
            "all hosts",
            if all_paused {
                "‹ resume all ›".into()
            } else {
                "‹ pause all ›".into()
            },
        ),
    ];
    let mut lines = Vec::new();
    for (i, (name, value)) in rows.iter().enumerate() {
        let sel = i == app.settings_sel;
        lines.push(Line::from(vec![
            Span::styled(if sel { " › " } else { "   " }, Style::default().fg(ACCENT)),
            Span::styled(format!("{name:<14}"), Style::default().fg(MUTED)),
            Span::styled(
                value.clone(),
                if sel {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(" ↑↓ ", Style::default().fg(ACCENT)),
        Span::raw("select · "),
        Span::styled(" ←→ ", Style::default().fg(ACCENT)),
        Span::raw("change · "),
        Span::styled(" F2 ", Style::default().fg(ACCENT)),
        Span::raw("/"),
        Span::styled(" Ctrl-s ", Style::default().fg(ACCENT)),
        Span::raw("close"),
    ]));
    let block = Block::default()
        .title(" settings ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left);
    f.render_widget(Clear, area);
    f.render_widget(para, area);
}

fn render_help(f: &mut ratatui::Frame) {
    use ratatui::layout::{Alignment, Rect};
    use ratatui::widgets::{Clear, Wrap};

    let width = 56u16.min(f.area().width.saturating_sub(4));
    let height = (HELP_ROWS.len() as u16 + 4).min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    };

    let lines: Vec<Line> = HELP_ROWS
        .iter()
        .map(|(k, desc)| {
            Line::from(vec![
                Span::styled(format!(" {k:<16} "), Style::default().fg(ACCENT)),
                Span::raw(*desc),
            ])
        })
        .collect();

    let block = Block::default()
        .title(" keybinds — ? or Esc to close ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left)
        .wrap(Wrap { trim: false });
    f.render_widget(Clear, area);
    f.render_widget(para, area);
}

#[cfg(test)]
mod tests {
    use super::super::app::{test_app, test_entry, App};
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// render the whole UI at `w`x`h` and return the screen as text
    fn draw(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn normal_view_lists_forwards_and_footer() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080), test_entry("dev-b", 3000)];
        app.masters.insert("dev-a".into(), Health::Up);
        app.masters.insert("dev-b".into(), Health::Degraded);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("forwards · 2 active across 2 host(s)"));
        assert!(s.contains("dev-a"));
        assert!(s.contains(":8080"));
        assert!(s.contains("→"));
        assert!(s.contains(" q quit"));
        assert!(s.contains("log [info]"));
    }

    #[test]
    fn conflicted_forward_shows_marker_and_hint_in_detailed_view() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 8080);
        e.fwd.conflict = true;
        e.fwd.error = Some("local port already in use".into());
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(s.contains('✖'));
        assert!(s.contains("✖ port conflict"));
        assert!(s.contains("press a to retry on a free local port"));
    }

    #[test]
    fn detailed_view_shows_the_detail_card_for_the_selection() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(s.contains(" detail "));
        assert!(s.contains("● healthy"));
        assert!(s.contains("127.0.0.1:8080"));
        assert!(s.contains("dev-a:8080"));
        // the command wraps inside the card at word boundaries
        assert!(s.contains("ssh -L"));
        assert!(s.contains("127.0.0.1:8080:127.0.0.1:8080 dev-a"));
        assert!(s.contains("uptime"));
        // no selection → placeholder instead of stale fields
        app.list_state.select(None);
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("no forward selected"));
    }

    #[test]
    fn sparkline_scales_to_the_window_max() {
        assert_eq!(sparkline(&[], 10), "");
        assert_eq!(sparkline(&[0, 0, 0], 10), "▁▁▁");
        assert_eq!(sparkline(&[0, 7, 14], 10), "▁▅█");
        // only the newest `width` samples are drawn
        assert_eq!(sparkline(&[14, 0, 0, 14], 2), "▁█");
    }

    #[test]
    fn detail_card_shows_rate_sparklines_and_totals() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 8080);
        e.fwd.rate_sent = Some(1024);
        e.fwd.rate_received = Some(2048);
        e.fwd.bytes_sent = 1024 * 1024;
        e.fwd.bytes_received = 5 * 1024 * 1024;
        app.entries = vec![e];
        app.list_state.select(Some(0));
        app.rates.insert(
            ("dev-a".into(), 8080),
            [(512, 1024), (1024, 2048)].into_iter().collect(),
        );
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("↑ 1.0M ↓ 5.0M"));
        assert!(s.contains("rx"));
        assert!(s.contains("tx"));
        assert!(s.contains("▅█")); // samples scaled to the window max
                                   // without history the card renders no sparkline rows
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(!s.contains(" rx "));
    }

    #[test]
    fn narrow_layout_has_no_detail_card() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 100, 30);
        assert!(!s.contains(" detail "));
    }

    #[test]
    fn reverse_forward_is_tagged() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 9090);
        e.fwd.reverse = true;
        app.entries = vec![e];
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("⇤R"));
        assert!(s.contains("dev-a:9090"));
    }

    #[test]
    fn detail_card_distinguishes_owned_and_external_reverse() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 9090);
        e.fwd.reverse = true; // owned (test_entry default)
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("⇤R reverse (wicket)"));
        app.entries[0].fwd.owned = false;
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("⇤R reverse (external)"));
    }

    #[test]
    fn reverse_prompt_and_reverse_drop_confirmation_render() {
        let mut app = test_app();
        app.rev_input = Some(("dev-a".into(), "9090=30".into()));
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("reverse -R"));
        assert!(s.contains("dev-a  9090=30"));
        assert!(s.contains("remote=local"));
        // dropping a reverse forward says so in the confirmation
        let mut app = test_app();
        app.confirm_drop = Some(("dev-a".into(), 9090, true));
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("dev-a reverse :9090 ?"));
    }

    #[test]
    fn drop_confirmation_replaces_footer() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.confirm_drop = Some(("dev-a".into(), 8080, false));
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("drop"));
        assert!(s.contains("dev-a :8080 ?"));
        assert!(s.contains("confirm"));
        assert!(!s.contains(" q quit")); // footer swapped for the prompt
    }

    #[test]
    fn disconnect_prompt_shows_forward_count() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 80), test_entry("dev-a", 443)];
        app.confirm_stop = Some("dev-a".into());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("disconnect"));
        assert!(s.contains("drop 2 forward(s)"));
        assert!(s.contains("keep them"));
    }

    #[test]
    fn filter_prompt_shows_typed_text() {
        let mut app = test_app();
        app.filter_input = Some("we".into());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("filter"));
        assert!(s.contains(" we"));
    }

    #[test]
    fn askpass_popup_masks_input_and_shows_attempt() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = test_app();
        app.askpass = Some(("dev-a".into(), "Password:".into(), "secret".into(), tx, 2));
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("ssh — password / passphrase"));
        assert!(s.contains("attempt 2/3"));
        assert!(s.contains("●●●●●●"));
        assert!(!s.contains("secret"));
    }

    #[test]
    fn help_popup_lists_keybinds() {
        let mut app = test_app();
        app.show_help = true;
        let s = draw(&mut app, 100, 40);
        assert!(s.contains("keybinds — ? or Esc to close"));
        assert!(s.contains("drop selected forward"));
    }

    #[test]
    fn settings_panel_shows_rows_and_values() {
        let mut app = test_app();
        app.show_settings = true;
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("settings"));
        assert!(s.contains("‹ off ›"));
        assert!(s.contains("‹ info ›"));
        assert!(s.contains("notifications"));
    }

    #[test]
    fn host_browser_lists_aliases_and_mux_state() {
        let mut app = test_app();
        app.show_hosts = true;
        app.ssh_hosts = vec![crate::sshconfig::HostEntry {
            alias: "dev-a".into(),
            hostname: Some("10.0.0.5".into()),
            user: Some("teo".into()),
            port: Some(2222),
            control_master: Some("auto".into()),
            control_path: Some("/tmp/cm-%r@%h:%p".into()),
            control_persist: Some("10m".into()),
        }];
        app.masters.insert("dev-a".into(), Health::Up);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("ssh hosts · 1 in ~/.ssh/config · Enter connect/disconnect"));
        assert!(s.contains("dev-a"));
        assert!(s.contains("teo@10.0.0.5"));
        assert!(s.contains(":2222"));
        assert!(s.contains('⚡')); // multiplexed
        assert!(s.contains("∞ 10m"));
    }

    #[test]
    fn small_terminal_degrades_to_minimal_layout() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        let s = draw(&mut app, 60, 20);
        // compact rows only, no log panel even in normal view
        assert!(s.contains("dev-a"));
        assert!(!s.contains("log [info]"));
    }

    #[test]
    fn flash_banner_renders_over_the_list() {
        let mut app = test_app();
        app.flash = Some((
            "+ dev-a:8080 forwarded".into(),
            ratatui::style::Color::Green,
            std::time::Instant::now(),
        ));
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("+ dev-a:8080 forwarded"));
        // an expired flash is cleared instead of drawn
        let mut app = test_app();
        app.flash = Some((
            "old news".into(),
            ratatui::style::Color::Green,
            std::time::Instant::now() - Duration::from_secs(10),
        ));
        let s = draw(&mut app, 100, 30);
        assert!(!s.contains("old news"));
        assert!(app.flash.is_none());
    }

    #[test]
    fn focused_log_shows_cursor_position_and_detail_overlay() {
        use super::super::app::Focus;
        let mut app = test_app();
        app.term_width = 100;
        app.term_height = 30;
        app.log = vec![
            (Level::Info, "10:00:00".into(), "first".into()),
            (Level::Warn, "10:00:01".into(), "second".into()),
        ];
        app.focus = Focus::Log;
        app.log_cursor = Some(1);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("· line 2/2"));
        // detail overlay shows the full line
        app.show_log_detail = true;
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("log line — Esc closes"));
        assert!(s.contains("10:00:01"));
        assert!(s.contains("second"));
    }

    #[test]
    fn footer_drops_hints_on_narrow_terminals_but_keeps_help() {
        let mut app = test_app();
        let wide = draw(&mut app, 300, 30);
        assert!(wide.contains("verbosity"));
        assert!(!wide.contains("… ·"));
        let narrow = draw(&mut app, 70, 30);
        assert!(!narrow.contains("verbosity"));
        assert!(narrow.contains("… ·"));
        assert!(narrow.contains("?  help") || narrow.contains(" ? help"));
    }

    #[test]
    fn long_filter_strings_are_ellipsized_in_titles() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.filter = Some("a-very-long-filter-string-that-would-overflow".into());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("⌕\"a-very-long-fil…\""));
        assert!(!s.contains("a-very-long-filter-string-that-would-overflow"));
    }

    #[test]
    fn long_rows_and_log_lines_truncate_with_ellipsis() {
        let mut app = test_app();
        let mut e = test_entry("a-very-long-hostname-that-keeps-going-and-going", 8080);
        e.fwd.bind = "10.20.30.40".into();
        app.entries = vec![e];
        app.log = vec![(
            Level::Info,
            "t".into(),
            "x".repeat(300), // far wider than any test terminal
        )];
        let s = draw(&mut app, 90, 30);
        assert!(s.contains('…'));
        // no line in the buffer exceeds the terminal width
        for row in s.lines() {
            assert!(row.chars().count() <= 90);
        }
    }

    #[test]
    fn pending_actions_show_hourglass_and_pending_master_dot() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.masters.insert("dev-a".into(), Health::Up);
        app.pending.insert(("dev-a".into(), 8080));
        app.pending_master.insert("dev-a".into());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains('⏳'));
        // the restarting master's dot is now an animated spinner frame
        assert!(s.chars().any(|c| "◐◓◑◒".contains(c)));
    }

    #[test]
    fn connecting_and_restarting_hosts_show_spinners() {
        // metadata seen, no health yet → "connecting" with a spinner
        let mut app = test_app();
        app.polls.insert("dev-a".into(), 5);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("dev-a connecting"));
        // a down host spins instead of a static red dot
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Down);
        app.polls.insert("dev-a".into(), 5);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("dev-a 5s"));
        assert!(!s.contains("dev-a connecting"));
    }

    #[test]
    fn footer_hints_follow_the_focused_context() {
        // host browser: connect/disconnect front and center
        let mut app = test_app();
        app.show_hosts = true;
        app.ssh_hosts = vec![crate::sshconfig::HostEntry {
            alias: "dev-a".into(),
            hostname: None,
            user: None,
            port: None,
            control_master: None,
            control_path: None,
            control_persist: None,
        }];
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("Enter connect/disconnect"));
        assert!(!s.contains("verbosity"));
        // log focused: line-level actions
        let mut app = test_app();
        app.term_width = 120;
        app.term_height = 30;
        app.focus = super::super::app::Focus::Log;
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("Enter open"));
        assert!(s.contains("G follow"));
        assert!(!s.contains("disconnect"));
    }

    #[test]
    fn command_palette_renders_matches_and_key_hints() {
        let mut app = test_app();
        app.palette = Some(("socks".into(), 0));
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("command palette"));
        assert!(s.contains("add dynamic SOCKS proxy"));
        assert!(!s.contains("disconnect host")); // filtered out
    }

    #[test]
    fn empty_states_guide_the_user() {
        // nothing watched: point at the host browser
        let mut app = test_app();
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("nothing watched yet"));
        assert!(s.contains("press s to pick a host"));
        // watching but no listeners: explain what appears here
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("no forwards yet"));
        // filter with no matches: point at Esc
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        app.filter = Some("nope".into());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("no forwards match the filter"));
        // empty log
        let mut app = test_app();
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("log is empty"));
    }

    #[test]
    fn footer_marks_paused_hosts() {
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        app.paused.insert("dev-a".into(), true);
        app.polls.insert("dev-a".into(), 5);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("dev-a 5s ⏸"));
    }

    #[test]
    fn dashboard_shows_host_rail_table_and_process_columns() {
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        let mut e = test_entry("dev-a", 8080);
        e.fwd.remote = 3000;
        e.fwd.remote_proc = Some(crate::process::ProcInfo {
            name: "node".into(),
            pid: Some(42),
        });
        e.fwd.client_procs = vec![crate::process::ProcInfo {
            name: "firefox".into(),
            pid: Some(7),
        }];
        e.fwd.conns = Some(2);
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(s.contains(" hosts "));
        assert!(s.contains("APP"));
        assert!(s.contains("node"));
        assert!(s.contains("SOCKS") || s.contains("→ dev-a:3000"));
        assert!(s.contains("process"));
        assert!(s.contains("firefox"));
        assert!(s.contains("node (pid 42)"));
        // opt-in icons replace the leading text with a Nerd Font glyph
        app.icons = true;
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("\u{e718} node"));
    }

    #[test]
    fn dynamic_forward_renders_socks_row_and_inspector() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 1080);
        e.fwd.dynamic = true;
        e.fwd.remote = 0;
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("SOCKS5 127.0.0.1:1080"));
        assert!(s.contains("ssh -D 127.0.0.1:1080 dev-a"));
        assert!(s.contains("socks5h://127.0.0.1:1080"));
    }
}
