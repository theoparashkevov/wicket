//! All drawing: list panel, log panel, footer, flash banner, and the
//! help / settings / askpass popups.

use super::actions::ACTIONS;
use super::app::{
    actions_resize_hover, effective_actions_height, effective_log_height, fmt_bytes, fmt_elapsed,
    fmt_total, palette_matches, resize_hover, valid_bind, valid_remote_host, App, Focus, FwdKind,
    Region, SortMode, Target, ACCENT, MUTED, PALETTE_COMMANDS, VIEWS,
};
use crate::explorer::{PortEntry, PortSource};
use crate::watcher::{Health, Level};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, List, ListItem, Paragraph, Row, Table, TableState};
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
    if Span::raw(s).width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = Span::raw(c.to_string()).width();
        if used + w + 1 > max {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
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
    app.regions.clear();
    app.term_height = f.area().height;
    app.term_width = f.area().width;
    let area = f.area();
    let small = area.width < 80 || area.height < 24;
    let show_log = !small;
    let log_height = if small { 3 } else { effective_log_height(app) };

    let header_h = if app.view_titles {
        if small || area.height < 32 {
            2
        } else {
            3
        }
    } else {
        0
    };
    let header_area = if header_h > 0 {
        Rect::new(area.x, area.y, area.width, header_h)
    } else {
        Rect::default()
    };
    let body = if header_h > 0 {
        Rect::new(
            area.x,
            area.y + header_h,
            area.width,
            area.height.saturating_sub(header_h),
        )
    } else {
        area
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
            Constraint::Length(log_height),
            Constraint::Length(1),
        ])
        .split(body);

    // dashboard layout: host rail | port table | inspector, log underneath
    let wide = area.width >= 110 && !app.showing_hosts() && !small;
    let mut hosts_chunk = Rect::default();
    let mut table_chunk = chunks[0];
    let mut card_chunk = None;
    let mut actions_chunk = None;
    app.actions_area = Rect::default();
    app.right_column_height = chunks[0].height;
    if !app.showing_hosts() {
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
            let actions_h = effective_actions_height(app, chunks[0].height);
            let right = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(10), Constraint::Length(actions_h)])
                .split(horiz[2]);
            card_chunk = Some(right[0]);
            actions_chunk = Some(right[1]);
            app.actions_area = right[1];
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
    let list_chunk = table_chunk;
    app.list_area = list_chunk;
    app.log_area = if show_log {
        chunks[1]
    } else {
        Default::default()
    };
    if !hosts_chunk.is_empty() {
        app.regions.push(Region {
            rect: hosts_chunk,
            target: Target::HostsArea,
        });
    }
    if !table_chunk.is_empty() {
        app.regions.push(Region {
            rect: table_chunk,
            target: Target::TableArea,
        });
    }
    if show_log {
        app.regions.push(Region {
            rect: chunks[1],
            target: Target::LogArea,
        });
    }

    if !header_area.is_empty() {
        let row_y = header_area.y + if header_h >= 3 { 1 } else { 0 };
        let mut spans: Vec<Span> = Vec::new();
        let mut x = header_area.x + 2usize as u16;
        spans.push(Span::raw("  "));
        let right = header_area.x + header_area.width;
        for (i, view) in VIEWS.iter().enumerate() {
            let active = app.view == *view;
            let hovered = app.hover == Some(Target::ViewTab(i));
            let style = if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else if hovered {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED)
            };
            let label = format!(" {} ", view.label());
            let w = Span::raw(&label).width() as u16;
            spans.push(Span::styled(label, style));
            if x < right {
                app.regions.push(Region {
                    rect: Rect::new(x, row_y, w.min(right - x), 1),
                    target: Target::ViewTab(i),
                });
            }
            x = x.saturating_add(w);
            if active {
                app.view_anchor = (x.saturating_sub(w), row_y + 1);
                let chev = "▾ ";
                let cw = Span::raw(chev).width() as u16;
                spans.push(Span::styled(chev, style));
                if x < right {
                    app.regions.push(Region {
                        rect: Rect::new(x, row_y, cw.min(right - x), 1),
                        target: Target::ViewChevron,
                    });
                }
                x = x.saturating_add(cw);
            }
            spans.push(Span::raw("  "));
            x = x.saturating_add(2);
        }
        spans.push(Span::styled("│ ", Style::default().fg(MUTED)));
        if app.showing_hosts() {
            spans.push(Span::styled(
                format!("~/.ssh/config · {} aliases   ", app.ssh_hosts.len()),
                Style::default().fg(Color::White),
            ));
            spans.push(Span::styled(
                "Enter connect · x disconnect",
                Style::default().fg(MUTED),
            ));
        } else {
            spans.push(Span::styled(
                format!("{}   ", app.host_filter.as_deref().unwrap_or("all hosts")),
                Style::default().fg(Color::White),
            ));
            spans.push(Span::styled("panes  ", Style::default().fg(MUTED)));
            let panes = [
                ("hosts", Focus::Hosts),
                ("forwards", Focus::Forwards),
                ("local", Focus::Local),
                ("remote", Focus::Remote),
                ("log", Focus::Log),
            ];
            for (i, (name, focus)) in panes.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::styled(" · ", Style::default().fg(MUTED)));
                }
                let active = app.focus == *focus && (*focus != Focus::Hosts || wide);
                let cursor =
                    header_area.x + spans.iter().map(|sp| sp.width()).sum::<usize>() as u16;
                let w = Span::raw(*name).width() as u16;
                spans.push(Span::styled(
                    *name,
                    if active {
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(MUTED)
                    },
                ));
                app.regions.push(Region {
                    rect: Rect::new(cursor, row_y, w, 1),
                    target: Target::Pane(*focus),
                });
            }
        }
        f.render_widget(
            Paragraph::new(truncate_line(Line::from(spans), header_area.width as usize)),
            Rect::new(header_area.x, row_y, header_area.width, 1),
        );
        if header_h >= 2 {
            let rule = "─".repeat(header_area.width as usize);
            f.render_widget(
                Paragraph::new(Span::styled(
                    rule,
                    Style::default().fg(Color::Rgb(30, 41, 59)),
                )),
                Rect::new(
                    header_area.x,
                    header_area.y + header_h - 1,
                    header_area.width,
                    1,
                ),
            );
        }
    }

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
            let label = app.host_label(h);
            let mut spans = vec![
                Span::styled(format!("{dot} "), Style::default().fg(color)),
                Span::styled(
                    format!("{:<13}", ellipsize(&label, 13)),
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
                    .title(" hosts · x disconnect ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border)),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        if app.hosts_state.selected().is_none() {
            app.hosts_state.select(Some(0));
        }
        f.render_stateful_widget(list, hosts_chunk, &mut app.hosts_state);
        let inner_w = hosts_chunk.width.saturating_sub(2);
        for i in 0..=hosts.len() {
            let y = hosts_chunk.y + 1 + i as u16;
            if y + 1 >= hosts_chunk.y + hosts_chunk.height {
                break;
            }
            app.regions.push(Region {
                rect: Rect::new(hosts_chunk.x + 1, y, inner_w, 1),
                target: Target::HostRail(i),
            });
        }
    }

    // --- port table / host browser / port explorers ---
    if !app.showing_hosts() && matches!(app.focus, Focus::Local | Focus::Remote) {
        render_explorer_table(f, list_chunk, app);
    } else if app.showing_hosts() {
        let items: Vec<ListItem> = app
            .ssh_hosts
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
                ListItem::new(truncate_line(
                    Line::from(spans),
                    (list_chunk.width as usize).saturating_sub(4),
                ))
            })
            .collect();
        let title = format!(
            " ssh hosts · {} in ~/.ssh/config · Enter connect · x disconnect · s back ",
            app.ssh_hosts.len()
        );
        let list = List::new(items)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(ACCENT)),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol("  ");
        f.render_stateful_widget(list, list_chunk, &mut app.list_state);
        let inner_h = list_chunk.height.saturating_sub(2) as usize;
        let start = app.list_state.offset().min(app.ssh_hosts.len());
        for r in 0..inner_h.min(app.ssh_hosts.len().saturating_sub(start)) {
            app.regions.push(Region {
                rect: Rect::new(
                    list_chunk.x + 1,
                    list_chunk.y + 1 + r as u16,
                    list_chunk.width.saturating_sub(2),
                    1,
                ),
                target: Target::ForwardRow(start + r),
            });
        }
    } else {
        let vis = app.visible();
        let selected = app.list_state.selected();
        let inner_h = list_chunk.height.saturating_sub(3) as usize; // borders + header
        let offset = if inner_h == 0 {
            0
        } else {
            let cur = app.table_offset.min(vis.len().saturating_sub(1));
            match selected {
                Some(sel) if sel >= cur + inner_h => sel + 1 - inner_h,
                Some(sel) if sel < cur => sel,
                _ => cur,
            }
        };
        app.table_offset = offset;
        let compact = list_chunk.width < 64;
        let very_compact = list_chunk.width < 52;
        let mut header_cells = vec![
            Cell::from("  "),
            Cell::from("APP"),
            Cell::from("LOCAL"),
            Cell::from("TARGET"),
        ];
        let mut widths = vec![
            Constraint::Length(2),
            Constraint::Length(16),
            Constraint::Length(8),
            Constraint::Min(12),
        ];
        if !very_compact {
            header_cells.push(Cell::from("CONN"));
            widths.push(Constraint::Length(5));
        }
        if !compact {
            header_cells.push(Cell::from("RATE"));
            header_cells.push(Cell::from("AGE"));
            widths.push(Constraint::Length(12));
            widths.push(Constraint::Length(6));
        }
        let head_style = Style::default().fg(MUTED).add_modifier(Modifier::BOLD);
        let header = Row::new(header_cells).style(head_style);

        let mut rows: Vec<Row> = Vec::new();
        let sel_color = Style::default().add_modifier(Modifier::REVERSED);
        for (r, &i) in vis.iter().enumerate().skip(offset).take(inner_h) {
            let e = &app.entries[i];
            let fwd = &e.fwd;
            let waiting = app.pending.contains(&(e.host.clone(), fwd.port));
            let (mark, mark_color) = if waiting {
                ("⏳", Color::Yellow)
            } else if fwd.error.is_some() {
                if fwd.conflict
                    || fwd.bind_failure == Some(crate::watcher::BindFailure::PermissionDenied)
                {
                    ("✖", Color::Red)
                } else {
                    ("⚠", Color::Yellow)
                }
            } else if fwd.reverse && fwd.owned {
                ("R", Color::LightBlue)
            } else if fwd.reverse {
                ("R", MUTED)
            } else if fwd.dynamic {
                ("D", Color::Magenta)
            } else if fwd.manual {
                ("M", ACCENT)
            } else {
                (" ", MUTED)
            };
            let app_name = process_cell(app, fwd);
            let target_text = if fwd.dynamic {
                format!("SOCKS5 :{}", fwd.local_port())
            } else if fwd.reverse {
                format!("{}:{}", e.host, fwd.port)
            } else {
                format!("{}:{}", e.host, fwd.remote)
            };
            let target_color = if fwd.dynamic {
                Color::Magenta
            } else if fwd.reverse {
                Color::LightBlue
            } else {
                MUTED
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
            let mut cells = vec![
                Cell::from(Span::styled(
                    format!("{mark} "),
                    Style::default().fg(mark_color),
                )),
                Cell::from(Span::styled(
                    ellipsize(&app_name, 16),
                    Style::default().fg(if app_name == "—" {
                        MUTED
                    } else {
                        Color::White
                    }),
                )),
                Cell::from(Span::styled(
                    format!(":{}", fwd.port),
                    Style::default().fg(ACCENT),
                )),
                Cell::from(Span::styled(
                    ellipsize(&target_text, 40),
                    Style::default().fg(target_color),
                )),
            ];
            if !very_compact {
                cells.push(Cell::from(conns));
            }
            if !compact {
                cells.push(Cell::from(ellipsize(&rate, 11)));
                cells.push(Cell::from(Span::styled(
                    fmt_elapsed(fwd.since.elapsed()),
                    Style::default().fg(MUTED),
                )));
            }
            let mut row = Row::new(cells);
            if selected == Some(i) {
                row = row.style(sel_color);
            }
            rows.push(row);
            // register the real entry index for mouse clicks
            let y = list_chunk.y + 2 + r as u16;
            if y + 1 < list_chunk.y + list_chunk.height {
                app.regions.push(Region {
                    rect: Rect::new(list_chunk.x + 1, y, list_chunk.width.saturating_sub(2), 1),
                    target: Target::ForwardRow(i),
                });
            }
        }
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
        let list_border =
            if (app.focus == Focus::Hosts && wide) || (app.focus == Focus::Log && show_log) {
                MUTED
            } else {
                ACCENT
            };
        let table = Table::new(rows, widths).header(header).block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(list_border)),
        );
        let mut tstate = TableState::default().with_selected(selected.map(|s| s - offset));
        f.render_stateful_widget(table, list_chunk, &mut tstate);

        if vis.is_empty() {
            let lines = if app.filter.is_some() || app.host_filter.is_some() {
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
                        "  start a listener on the remote host, or press A to add a forward",
                        Style::default().fg(MUTED),
                    )),
                ]
            };
            let inner = Rect {
                x: list_chunk.x + 1,
                y: list_chunk.y + 2,
                width: list_chunk.width.saturating_sub(2),
                height: list_chunk.height.saturating_sub(3),
            };
            f.render_widget(Paragraph::new(lines), inner);
        }
    }
    if let Some(card) = card_chunk {
        if matches!(app.focus, Focus::Local | Focus::Remote) {
            if let Some(entry) = app.selected_port_entry().cloned() {
                render_port_inspector(f, card, app, &entry);
            } else {
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        "  no process selected",
                        Style::default().fg(MUTED),
                    )))
                    .block(
                        Block::default()
                            .title(" process ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(MUTED)),
                    ),
                    card,
                );
            }
        } else {
            render_detail_card(f, card, app);
        }
    }
    if let Some(act) = actions_chunk {
        render_actions_panel(f, act, app);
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
        let border_color = if app.resize_drag == Some(super::app::ResizeDrag::Log) {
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

    // footer: compact host health + a few clickable suggested actions; the
    // full list lives behind `?` and Ctrl-K
    let mut spans: Vec<Span> = Vec::new();
    for host in app.polls.keys() {
        if !app.masters.contains_key(host) {
            spans.push(Span::styled(
                spinner_frame(),
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::raw(format!(" {host} ")));
        }
    }
    let width = f.area().width as usize;
    let host_budget = width.saturating_sub(30);
    for (i, (host, health)) in app.masters.iter().enumerate() {
        let used_now: usize = spans.iter().map(|s| s.width()).sum();
        if used_now > host_budget {
            let left = app.masters.len().saturating_sub(i);
            spans.push(Span::styled(
                format!("+{left} hosts "),
                Style::default().fg(MUTED),
            ));
            break;
        }
        let (dot, color) = if app.pending_master.contains(host) {
            (spinner_frame(), Color::Yellow)
        } else {
            match health {
                Health::Up => ("●", Color::Green),
                Health::Degraded => ("●", Color::Yellow),
                Health::Down => (spinner_frame(), Color::Red),
            }
        };
        spans.push(Span::styled(dot, Style::default().fg(color)));
        let paused = app.paused.get(host).copied().unwrap_or(false);
        spans.push(Span::raw(format!(
            " {host}{} ",
            if paused { "⏸" } else { "" }
        )));
    }
    spans.push(Span::styled("· ", Style::default().fg(MUTED)));
    if let Some(h) = &app.host_filter {
        spans.push(Span::raw(format!("host:{h} ")));
    }
    if let Some(f) = &app.filter {
        spans.push(Span::raw(format!("filter:\"{}\" ", ellipsize(f, 12))));
    }
    spans.push(Span::raw(format!(
        "[{}] ",
        format!("{:?}", app.log_level).to_lowercase()
    )));
    let mut used: usize = spans.iter().map(|s| s.width()).sum();
    if let Some(crate::update::UpdateStatus::Newer(release)) = &app.update_status {
        let banner = format!(" ⬆ v{} available ", release.tag.trim_start_matches('v'));
        let bw = Span::raw(&banner).width() as u16;
        if used + bw as usize + 12 < width {
            spans.push(Span::styled(
                banner,
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            ));
            app.regions.push(Region {
                rect: Rect::new(used as u16, chunks[2].y, bw, 1),
                target: Target::UpdateBanner,
            });
            used += bw as usize;
        }
    }
    let reserve = 11usize;
    let suggestions = app.footer_suggestions();
    for (i, &ai) in suggestions.iter().enumerate() {
        let a = &ACTIONS[ai];
        let label = ellipsize(a.name, 24);
        let chip = format!("{} {}", a.key, label);
        let w = Span::raw(&chip).width() + 2;
        if used + w + reserve > width {
            break;
        }
        let x = used as u16;
        let hovered = app.hover == Some(Target::FooterChip(i));
        let style = if hovered {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(ACCENT)
        };
        spans.push(Span::styled(chip, style));
        spans.push(Span::raw("  "));
        app.regions.push(Region {
            rect: Rect::new(x, chunks[2].y, w as u16, 1),
            target: Target::FooterChip(i),
        });
        used += w;
    }
    spans.push(Span::styled("? actions", Style::default().fg(MUTED)));
    f.render_widget(Paragraph::new(Line::from(spans)), chunks[2]);

    if let Some(menu) = app.context_menu.clone() {
        let (area, regs) = render_context_menu(f, &menu);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if let Some(sel) = app.view_menu {
        let (area, regs) = render_view_menu(f, app, sel);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if let Some(release) = app.update_modal.clone() {
        let (area, regs) = render_update_modal(f, &release, &app.update_status, app.hover);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if app.show_details {
        let (area, regs, max_scroll) = render_details_modal(f, app);
        app.modal_area = area;
        app.regions.extend(regs);
        app.detail_scroll = app.detail_scroll.min(max_scroll);
    }
    if let Some(form) = app.add_modal.clone() {
        let (area, regs) = render_add_modal(f, &form, app.hover);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if let Some((host, port, reverse)) = app.confirm_drop.clone() {
        let (area, regs) = render_confirm_drop(f, &host, port, reverse, app.hover);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if let Some(host) = app.confirm_stop.clone() {
        let n = app.entries.iter().filter(|e| e.host == host).count();
        let (area, regs) = render_confirm_stop(f, &host, n, app.hover);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if let Some(input) = app.filter_input.clone() {
        let (area, regs) = render_filter_modal(f, &input, app.filter_target);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if let Some((input, sel)) = app.palette.clone() {
        let (area, regs) = render_palette(f, &input, sel);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if app.show_help {
        let (area, regs) = render_help(f, app);
        app.modal_area = area;
        app.regions.extend(regs);
    }
    if app.show_settings {
        let (area, regs) = render_settings(f, app);
        app.modal_area = area;
        app.regions.extend(regs);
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

fn render_view_menu(f: &mut ratatui::Frame, app: &App, sel: usize) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let width = 34u16.min(f.area().width.saturating_sub(2)).max(18);
    let height = VIEWS.len() as u16 + 2;
    let x = app.view_anchor.0.min(f.area().width.saturating_sub(width));
    let y = app
        .view_anchor
        .1
        .min(f.area().height.saturating_sub(height));
    let area = Rect::new(x, y, width, height);
    let mut lines = Vec::new();
    let mut regs = Vec::new();
    for (i, view) in VIEWS.iter().enumerate() {
        let active = app.view == *view;
        let selected = i == sel;
        lines.push(
            Line::from(vec![
                Span::styled(
                    if selected { " › " } else { "   " },
                    Style::default().fg(ACCENT),
                ),
                Span::styled(
                    if active { "● " } else { "○ " },
                    Style::default().fg(if active { ACCENT } else { MUTED }),
                ),
                Span::styled(
                    format!("{:<10}", view.label()),
                    if selected {
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(format!("key: {}", view.key()), Style::default().fg(MUTED)),
            ])
            .style(if selected {
                Style::default().bg(Color::Rgb(30, 41, 59))
            } else {
                Style::default()
            }),
        );
        regs.push(Region {
            rect: Rect::new(
                area.x + 1,
                area.y + 1 + i as u16,
                area.width.saturating_sub(2),
                1,
            ),
            target: Target::ViewMenuItem(i),
        });
    }
    let block = Block::default()
        .title(" switch view ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    (area, regs)
}

fn render_context_menu(
    f: &mut ratatui::Frame,
    menu: &super::app::ContextMenu,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let max_label = menu
        .items
        .iter()
        .map(|i| Span::raw(i.label()).width())
        .max()
        .unwrap_or(10);
    let width = (max_label as u16 + 6).max(22);
    let height = (menu.items.len() as u16 + 2).max(3);
    let x = menu.x.min(f.area().width.saturating_sub(width));
    let y = menu.y.min(f.area().height.saturating_sub(height));
    let area = Rect::new(x, y, width, height);
    let mut lines = Vec::new();
    let mut regs = Vec::new();
    for (i, item) in menu.items.iter().enumerate() {
        let sel = i == menu.sel;
        lines.push(
            Line::from(vec![
                Span::styled(if sel { " › " } else { "   " }, Style::default().fg(ACCENT)),
                Span::styled(
                    item.label(),
                    if sel {
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
            ])
            .style(if sel {
                Style::default().bg(Color::Rgb(30, 41, 59))
            } else {
                Style::default()
            }),
        );
        regs.push(Region {
            rect: Rect::new(
                area.x + 1,
                area.y + 1 + i as u16,
                area.width.saturating_sub(2),
                1,
            ),
            target: Target::ContextRow(i),
        });
    }
    let block = Block::default()
        .title(" actions ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    (area, regs)
}

/// wrap text to `width` display cells on whitespace where possible
fn wrap_cells(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;
    for word in text.split_whitespace() {
        let w = Span::raw(word).width();
        if used > 0 && used + 1 + w > width {
            out.push(std::mem::take(&mut cur));
            used = 0;
        }
        if used > 0 {
            cur.push(' ');
            used += 1;
        }
        if w > width {
            for c in word.chars() {
                let cw = Span::raw(c.to_string()).width();
                if used + cw > width {
                    out.push(std::mem::take(&mut cur));
                    used = 0;
                }
                cur.push(c);
                used += cw;
            }
        } else {
            cur.push_str(word);
            used += w;
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn kv_line(label: &str, value: &str, width: usize) -> Line<'static> {
    let val_width = width.saturating_sub(14);
    Line::from(vec![
        Span::styled(format!("  {label:<10}"), Style::default().fg(MUTED)),
        Span::raw(ellipsize(value, val_width)),
    ])
}

fn kv_wrapped(label: &str, value: &str, width: usize) -> Vec<Line<'static>> {
    if value.trim().is_empty() {
        return Vec::new();
    }
    let val_width = width.saturating_sub(14);
    wrap_cells(value, val_width)
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| {
            Line::from(vec![
                Span::styled(
                    if i == 0 {
                        format!("  {label:<10}")
                    } else {
                        " ".repeat(12)
                    },
                    Style::default().fg(MUTED),
                ),
                Span::raw(chunk),
            ])
        })
        .collect()
}

fn section_line(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!(" {title}"),
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    ))
}

/// full port-details modal: process, clients, traffic, ssh command
fn render_details_modal(f: &mut ratatui::Frame, app: &App) -> (Rect, Vec<Region>, u16) {
    use ratatui::widgets::Clear;
    let width = 80u16.min(f.area().width.saturating_sub(4)).max(40);
    let max_inner = f.area().height.saturating_sub(6) as usize;
    let inner_w = width.saturating_sub(4) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut copy_line: Option<usize> = None;

    if let Some(e) = app.selected_entry() {
        let fwd = &e.fwd;
        let flag = if fwd.reverse {
            "-R"
        } else if fwd.dynamic {
            "-D SOCKS5"
        } else if fwd.manual {
            "-L manual"
        } else {
            "-L"
        };
        let (status, color) = if fwd.conflict {
            ("✖ port conflict", Color::Red)
        } else if fwd.error.is_some() {
            ("⚠ error", Color::Yellow)
        } else if fwd.dynamic {
            ("● SOCKS5 proxy", Color::Magenta)
        } else if fwd.reverse && fwd.owned {
            ("● reverse (wicket)", Color::LightBlue)
        } else if fwd.reverse {
            ("● reverse (external)", MUTED)
        } else {
            ("● healthy", Color::Green)
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {status} "),
                Style::default().fg(Color::Black).bg(color),
            ),
            Span::raw("  "),
            Span::styled(
                format!(" {flag} "),
                Style::default().fg(Color::Black).bg(ACCENT),
            ),
            Span::raw("  "),
            Span::styled(
                e.host.clone(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(""));
        lines.push(kv_line(
            "local",
            &format!("{}:{}", fwd.bind, fwd.local_port()),
            inner_w,
        ));
        lines.push(kv_line(
            "remote",
            &if fwd.dynamic {
                format!("socks5h://{}:{}", fwd.bind, fwd.local_port())
            } else {
                format!("{}:{}", e.host, fwd.remote)
            },
            inner_w,
        ));
        lines.push(Line::from(""));

        if let Some(err) = &fwd.error {
            lines.push(section_line("ERROR"));
            lines.extend(kv_wrapped("detail", err, inner_w));
            let hint = if fwd.conflict {
                "local port is held by another process · press a for a free local port >=1024, drop it with d, or set a map like 80=8080"
            } else if fwd.bind_failure == Some(crate::watcher::BindFailure::PermissionDenied) {
                "privileged/busy local port · press a to retry on an unprivileged port, add with a local port >=1024, or set map in config"
            } else if fwd.bind_failure == Some(crate::watcher::BindFailure::Remote) {
                "the remote sshd refused forwarding · check AllowTcpForwarding in the host's sshd_config"
            } else {
                "transient failure · wicket retries automatically every 30s"
            };
            lines.extend(kv_wrapped("fix", hint, inner_w));
            if let Some(p) = &fwd.remote_proc {
                lines.extend(kv_wrapped(
                    "remote",
                    &format!(
                        "listener is {}{}",
                        p.name,
                        p.pid.map(|i| format!(" (pid {i})")).unwrap_or_default()
                    ),
                    inner_w,
                ));
            }
            lines.push(Line::from(""));
        }

        lines.push(section_line("REMOTE LISTENER"));
        match &fwd.remote_proc {
            Some(p) => {
                let icon = if app.icons {
                    crate::process::icon_for(&p.name).unwrap_or("")
                } else {
                    ""
                };
                let icon = if icon.is_empty() {
                    String::new()
                } else {
                    format!("{icon} ")
                };
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(
                        format!("{icon}{}", p.name),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "  {}",
                            p.pid.map(|i| format!("pid {i}")).unwrap_or_default()
                        ),
                        Style::default().fg(MUTED),
                    ),
                ]));
                if let Some(d) = &fwd.remote_details {
                    let mut meta = Vec::new();
                    if !d.user.is_empty() {
                        meta.push(format!("user {}", d.user));
                    }
                    if let Some(ppid) = d.ppid {
                        meta.push(format!("ppid {ppid}"));
                    }
                    if d.started > 0 {
                        meta.push(format!("started {}", fmt_epoch(d.started)));
                    }
                    if !meta.is_empty() {
                        lines.push(kv_line("meta", &meta.join(" · "), inner_w));
                    }
                    if !d.exe.is_empty() {
                        lines.push(kv_line("exe", &d.exe, inner_w));
                    }
                    if !d.cwd.is_empty() {
                        lines.push(kv_line("cwd", &d.cwd, inner_w));
                    }
                    if let Some(c) = d.container() {
                        lines.push(kv_line("container", &c, inner_w));
                    }
                    lines.extend(kv_wrapped("cmd", &d.argv, inner_w));
                } else {
                    lines.push(kv_line(
                        "details",
                        "unavailable (process owned by another user or no /proc)",
                        inner_w,
                    ));
                }
            }
            None => lines.push(kv_line("listener", "—", inner_w)),
        }
        lines.push(Line::from(""));

        let n = fwd.client_procs.len();
        lines.push(section_line(&format!("LOCAL CLIENTS ({n})")));
        if n == 0 {
            lines.push(kv_line("clients", "none connected right now", inner_w));
        } else {
            for (idx, p) in fwd.client_procs.iter().take(5).enumerate() {
                let d = fwd.client_details.get(idx);
                let icon = if app.icons {
                    crate::process::icon_for(&p.name).unwrap_or("")
                } else {
                    ""
                };
                let icon = if icon.is_empty() {
                    String::new()
                } else {
                    format!("{icon} ")
                };
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(
                        format!("{icon}{}", p.name),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled(
                        format!(
                            "  {}",
                            p.pid.map(|i| format!("pid {i}")).unwrap_or_default()
                        ),
                        Style::default().fg(MUTED),
                    ),
                ]));
                if let Some(d) = d {
                    if !d.user.is_empty() {
                        lines.push(kv_line("user", &d.user, inner_w));
                    }
                    lines.extend(kv_wrapped("cmd", &d.argv, inner_w));
                }
            }
            if n > 5 {
                lines.push(kv_line("more", &format!("+{} more", n - 5), inner_w));
            }
        }
        lines.push(Line::from(""));

        lines.push(section_line("TRAFFIC"));
        lines.push(kv_line(
            "conns",
            &fwd.conns
                .map(|c| c.to_string())
                .unwrap_or_else(|| "—".into()),
            inner_w,
        ));
        if let (Some(s), Some(r)) = (fwd.rate_sent, fwd.rate_received) {
            lines.push(kv_line(
                "rate",
                &format!("↑ {}  ↓ {}", fmt_bytes(s), fmt_bytes(r)),
                inner_w,
            ));
        }
        lines.push(kv_line(
            "total",
            &format!(
                "↑ {}  ↓ {}",
                fmt_total(fwd.bytes_sent),
                fmt_total(fwd.bytes_received)
            ),
            inner_w,
        ));
        if let Some(hist) = app.rates.get(&(e.host.clone(), fwd.port)) {
            if hist.len() >= 2 {
                let w = inner_w.saturating_sub(14).clamp(10, 50);
                let rx: Vec<u64> = hist.iter().map(|&(_, r)| r).collect();
                let tx: Vec<u64> = hist.iter().map(|&(s, _)| s).collect();
                lines.push(kv_line("rx", &sparkline(&rx, w), inner_w));
                lines.push(kv_line("tx", &sparkline(&tx, w), inner_w));
            }
        }
        lines.push(Line::from(""));

        lines.push(section_line("SSH"));
        lines.extend(kv_wrapped("command", &fwd.ssh_command(&e.host), inner_w));
        copy_line = Some(lines.len());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                " c Copy ssh command ",
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            "  no forward selected",
            Style::default().fg(MUTED),
        )));
    }

    let inner_h = lines.len().min(max_inner).max(1);
    let height = (inner_h as u16 + 2).min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    };
    let scroll = app.detail_scroll as usize;
    let max_scroll = lines.len().saturating_sub(inner_h.saturating_sub(1));
    let visible: Vec<Line> = lines
        .iter()
        .skip(scroll)
        .take(height.saturating_sub(2) as usize)
        .cloned()
        .collect();
    let title = if max_scroll > 0 {
        format!(
            " port details — j/k scroll ({}/{}) · c copy · Esc close ",
            scroll + 1,
            lines.len()
        )
    } else {
        " port details — c copy · Esc close ".into()
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(visible).block(block), area);
    let mut regs = Vec::new();
    if let Some(ci) = copy_line {
        if ci >= scroll && ci < scroll + height.saturating_sub(2) as usize {
            regs.push(Region {
                rect: Rect::new(
                    area.x + 1,
                    area.y + 1 + (ci - scroll) as u16,
                    area.width.saturating_sub(2),
                    1,
                ),
                target: Target::ModalButton(2),
            });
        }
    }
    (area, regs, max_scroll as u16)
}

fn fmt_epoch(epoch: u64) -> String {
    if epoch == 0 {
        return "—".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if now > epoch {
        fmt_elapsed(Duration::from_secs(now - epoch)) + " ago"
    } else {
        format!("{epoch}")
    }
}

fn centered_modal(f: &ratatui::Frame, width: u16, height: u16) -> Rect {
    let width = width.min(f.area().width.saturating_sub(4));
    let height = height.min(f.area().height.saturating_sub(2));
    Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    }
}

fn button_spans(label: &str, hovered: bool) -> Span<'static> {
    let style = if hovered {
        Style::default()
            .fg(Color::Black)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ACCENT)
    };
    Span::styled(format!(" {label} "), style)
}

/// shared two-button modal footer (Cancel / Confirm) with clickable regions
fn render_confirm_buttons(
    f: &mut ratatui::Frame,
    area: Rect,
    cancel: &str,
    confirm: &str,
    hover: Option<Target>,
    regs: &mut Vec<Region>,
) {
    let y = area.y + area.height.saturating_sub(2);
    let cw = 14u16;
    let left = Rect::new(area.x + 2, y, cw, 1);
    let right = Rect::new(area.x + area.width.saturating_sub(cw + 2), y, cw, 1);
    // render each button at its registered column so clicks match
    let para = Paragraph::new(Line::from(vec![
        Span::raw(" ".repeat(2)),
        button_spans(cancel, hover == Some(Target::ModalButton(0))),
        Span::raw(" ".repeat(area.width.saturating_sub(2 * cw + 4) as usize)),
        button_spans(confirm, hover == Some(Target::ModalButton(1))),
    ]));
    f.render_widget(para, Rect::new(area.x, y, area.width, 1));
    regs.push(Region {
        rect: left,
        target: Target::ModalButton(0),
    });
    regs.push(Region {
        rect: right,
        target: Target::ModalButton(1),
    });
}

fn render_update_modal(
    f: &mut ratatui::Frame,
    release: &crate::update::Release,
    status: &Option<crate::update::UpdateStatus>,
    hover: Option<Target>,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let area = centered_modal(f, 58, 11);
    let mut regs = Vec::new();
    let installing = matches!(status, Some(crate::update::UpdateStatus::Installing(_)));
    let (title, body_style) = if installing {
        (" updating ", Color::Yellow)
    } else {
        (" update available ", Color::Green)
    };
    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  current ", Style::default().fg(MUTED)),
            Span::raw(crate::update::current_version().to_string()),
            Span::styled("  →  ", Style::default().fg(MUTED)),
            Span::styled("latest  ", Style::default().fg(MUTED)),
            Span::styled(
                release.tag.trim_start_matches('v'),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
        ]),
        kv_line(
            "asset",
            &release.asset_name,
            area.width.saturating_sub(4) as usize,
        ),
    ];
    let note_owned;
    let note = match status {
        Some(crate::update::UpdateStatus::Installing(rel)) => {
            note_owned = format!("downloading {} and verifying its checksum", rel.asset_name);
            note_owned.as_str()
        }
        Some(crate::update::UpdateStatus::Latest(v)) => {
            return render_plain_update_result(
                f,
                &format!("you are running the latest version (v{v})"),
                area,
            );
        }
        Some(crate::update::UpdateStatus::Unavailable(err)) => {
            return render_plain_update_result(
                f,
                &format!("update check unavailable: {err}"),
                area,
            );
        }
        Some(crate::update::UpdateStatus::Installed(v)) => {
            return render_plain_update_result(
                f,
                &format!("installed v{v} — restart wicket to use it"),
                area,
            );
        }
        Some(crate::update::UpdateStatus::Failed(err)) => {
            return render_plain_update_result(f, err, area);
        }
        _ => "downloaded archive is verified against its .sha256 asset before install",
    };
    lines.push(Line::from(Span::styled(
        format!("  {note}"),
        Style::default().fg(body_style),
    )));
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    let y = area.y + area.height.saturating_sub(2);
    let buttons: [(&str, Target); 3] = [
        ("Esc Later", Target::ModalButton(0)),
        ("Enter Update", Target::ModalButton(1)),
        ("s Skip", Target::ModalButton(2)),
    ];
    let mut spans = vec![Span::raw(" ".repeat(2))];
    let mut x = area.x + 2;
    for (label, target) in buttons {
        let hovered = hover == Some(target);
        let w = (Span::raw(label).width() + 2) as u16;
        spans.push(button_spans(label, hovered));
        spans.push(Span::raw("  "));
        regs.push(Region {
            rect: Rect::new(x, y, w, 1),
            target,
        });
        x += w + 2;
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect::new(area.x, y, area.width, 1),
    );
    (area, regs)
}

fn render_plain_update_result(
    f: &mut ratatui::Frame,
    message: &str,
    area: Rect,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  {message}"),
            Style::default().fg(ACCENT),
        )),
        Line::from(""),
        Line::from(Span::styled("  Esc closes", Style::default().fg(MUTED))),
    ];
    let block = Block::default()
        .title(" update ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    (area, Vec::new())
}

fn field_help(form: &super::app::AddForm, fi: usize) -> &'static str {
    match fi {
        0 => "local -L exposes a remote port here; reverse -R exposes a local port there; dynamic -D is a SOCKS5 proxy",
        1 => "which watched ssh host carries the tunnel",
        2 => "local address to bind (127.0.0.1 = this machine only, 0.0.0.0 = LAN)",
        3 => {
            if form.kind == FwdKind::Reverse {
                "local port on this machine that receives the remote traffic"
            } else {
                "port opened on this machine (below 1024 needs root)"
            }
        }
        4 => "host the ssh side connects to (127.0.0.1 = the remote host itself)",
        5 => {
            if form.kind == FwdKind::Reverse {
                "port exposed on the remote host"
            } else {
                "port the app listens on remotely"
            }
        }
        _ => "",
    }
}

fn add_example_lines(form: &super::app::AddForm, width: usize) -> Vec<Line<'static>> {
    let host = if form.host.is_empty() {
        "dev-teo"
    } else {
        &form.host
    };
    let bind = if form.bind.trim().is_empty() {
        "127.0.0.1"
    } else {
        form.bind.trim()
    };
    let local = if form.local.trim().is_empty() {
        match form.kind {
            FwdKind::Local => "8080".to_string(),
            FwdKind::Reverse => "3000".to_string(),
            FwdKind::Dynamic => "1080".to_string(),
        }
    } else {
        form.local.trim().to_string()
    };
    let rhost = if form.rhost.trim().is_empty() {
        "127.0.0.1"
    } else {
        form.rhost.trim()
    };
    let rport = if form.rport.trim().is_empty() {
        match form.kind {
            FwdKind::Local => "3000".to_string(),
            FwdKind::Reverse => "9090".to_string(),
            FwdKind::Dynamic => "8080".to_string(),
        }
    } else {
        form.rport.trim().to_string()
    };
    let (title, flow, steps): (&str, String, [&str; 3]) = match form.kind {
        FwdKind::Local => (
            "browse a remote dev server",
            format!("{bind}:{local} (this machine)  ──ssh──▶  {host} {rhost}:{rport}",),
            [
                "you open http://localhost in a browser or curl",
                "wicket listens locally and tunnels through the ssh master",
                "the remote app on {rhost}:{rport} answers over the tunnel",
            ],
        ),
        FwdKind::Reverse => (
            "let the remote side reach your app",
            format!("{host}:{rport} (remote)  ──ssh──▶  {bind}:{local} (this machine)",),
            [
                "a process on the remote host connects to its localhost:{rport}",
                "wicket forwards that connection back over ssh",
                "your app listening on this machine at {bind}:{local} answers",
            ],
        ),
        FwdKind::Dynamic => (
            "SOCKS5 proxy through the remote host",
            format!("app ──socks5://{bind}:{local}──▶  {host}  ──▶  internal:5432 / web",),
            [
                "configure curl, a browser or a DB tool to use SOCKS5 {bind}:{local}",
                "the proxy resolves targets from the remote host's network",
                "any address {host} can reach works (e.g. {rhost}:{rport})",
            ],
        ),
    };
    let mut lines = vec![
        Line::from(Span::styled(
            title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for chunk in wrap_cells(&flow, width.saturating_sub(2).max(12)) {
        lines.push(Line::from(Span::styled(chunk, Style::default().fg(ACCENT))));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "what happens",
        Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
    )));
    for (i, step) in steps.iter().enumerate() {
        let text = step
            .replace("{bind}", bind)
            .replace("{local}", &local)
            .replace("{host}", host)
            .replace("{rhost}", rhost)
            .replace("{rport}", &rport);
        for (j, chunk) in wrap_cells(
            &format!("{}. {text}", i + 1),
            width.saturating_sub(2).max(12),
        )
        .into_iter()
        .enumerate()
        {
            lines.push(Line::from(vec![
                Span::styled(if j == 0 { " " } else { "   " }, Style::default()),
                Span::raw(chunk),
            ]));
        }
    }
    lines.push(Line::from(""));
    if form.kind != FwdKind::Reverse {
        for chunk in wrap_cells(
            "tip: local ports below 1024 need root; use 8080+ or map an unprivileged local port",
            width.saturating_sub(2).max(12),
        ) {
            lines.push(Line::from(Span::styled(
                format!(" {chunk}"),
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    lines
}

fn render_add_modal(
    f: &mut ratatui::Frame,
    form: &super::app::AddForm,
    hover: Option<Target>,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let wide = f.area().width >= 100 && f.area().height >= 22;
    let area = if wide {
        centered_modal(f, 104, 24)
    } else {
        centered_modal(f, 66, 24)
    };
    let mut regs = Vec::new();
    let inner = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    let label = |i: usize| -> &'static str {
        match i {
            0 => "type",
            1 => "host",
            2 => {
                if form.kind == FwdKind::Reverse {
                    "remote bind"
                } else {
                    "bind"
                }
            }
            3 => "local port",
            4 => "remote host",
            5 => "remote port",
            _ => "",
        }
    };
    let left_w = if wide {
        42
    } else {
        inner.width.saturating_sub(2)
    };
    let mut lines: Vec<Line> = Vec::new();
    let fields = form.fields();
    for (row, &fi) in fields.iter().enumerate() {
        let focused = form.field == fi;
        let (value, editable): (String, bool) = match fi {
            0 => (format!("‹ {} ›", form.kind.label()), false),
            1 => (format!("‹ {} ›", form.host), false),
            2 => (form.bind.clone(), true),
            3 => (form.local.clone(), true),
            4 => (form.rhost.clone(), true),
            5 => (form.rport.clone(), true),
            _ => (String::new(), false),
        };
        let mut spans = vec![Span::styled(
            if focused { " › " } else { "   " },
            Style::default().fg(ACCENT),
        )];
        spans.push(Span::styled(
            format!("{:<12}", label(fi)),
            Style::default().fg(MUTED),
        ));
        let invalid = !value.trim().is_empty()
            && match fi {
                2 if form.kind != FwdKind::Reverse => !valid_bind(&value),
                4 if form.kind == FwdKind::Local => !valid_remote_host(&value),
                _ => false,
            };
        let value_style = if invalid {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else if focused {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        spans.push(Span::styled(ellipsize(&value, 24), value_style));
        if focused && editable {
            spans.push(Span::styled("▏", Style::default().fg(ACCENT)));
        }
        lines.push(Line::from(spans));
        if invalid {
            lines.push(Line::from(Span::styled(
                "      ⚠ not a valid address",
                Style::default().fg(Color::Red),
            )));
        }
        regs.push(Region {
            rect: Rect::new(inner.x, inner.y + row as u16, left_w, 1),
            target: Target::ModalField(fi),
        });
    }
    lines.push(Line::from(""));
    let help = field_help(form, form.field);
    for chunk in wrap_cells(&format!(" {help}"), left_w as usize) {
        lines.push(Line::from(Span::styled(chunk, Style::default().fg(MUTED))));
    }
    lines.push(Line::from(""));
    let summary = match form.kind {
        FwdKind::Local => "LOCAL -L: remote app → this machine",
        FwdKind::Reverse => "REVERSE -R: this machine's app → remote host",
        FwdKind::Dynamic => "DYNAMIC -D: SOCKS5 proxy via remote host",
    };
    lines.push(Line::from(Span::styled(
        format!(" {summary}"),
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    if let Some(err) = &form.error {
        for chunk in wrap_cells(&format!(" ⚠ {err}"), left_w as usize) {
            lines.push(Line::from(Span::styled(
                chunk,
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    let block = Block::default()
        .title(" add forward — Tab fields · ↑↓ change · Enter add · Esc cancel ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let left = Rect::new(inner.x, inner.y, left_w, inner.height);
    f.render_widget(Paragraph::new(lines), left);
    if wide {
        let right_x = inner.x + left_w + 1;
        let right = Rect::new(
            right_x,
            inner.y,
            inner.width.saturating_sub(left_w + 1),
            inner.height,
        );
        let right_block = Block::default()
            .title(" EXAMPLE ")
            .borders(Borders::LEFT)
            .border_style(Style::default().fg(MUTED));
        let ex = add_example_lines(form, right.width.saturating_sub(1) as usize);
        f.render_widget(Paragraph::new(ex).block(right_block), right);
    } else {
        // narrow fallback: example text below the form
        let mut ex = vec![Line::from("")];
        ex.extend(add_example_lines(form, inner.width as usize));
        let start_y = inner.y + lines_len(form, left_w);
        let ex_area = Rect::new(
            inner.x,
            start_y.min(inner.y + inner.height.saturating_sub(1)),
            inner.width,
            inner.height.saturating_sub(start_y.saturating_sub(inner.y)),
        );
        f.render_widget(Paragraph::new(ex), ex_area);
    }
    render_confirm_buttons(f, area, "Esc Cancel", "Enter Add", hover, &mut regs);
    (area, regs)
}

/// rough line count of the left form column (for narrow fallback positioning)
fn lines_len(form: &super::app::AddForm, width: u16) -> u16 {
    let fields = form.fields().len() as u16;
    let help = wrap_cells(
        &format!(" {}", field_help(form, form.field)),
        width as usize,
    )
    .len() as u16;
    fields + 2 + help + 2
}

fn render_confirm_drop(
    f: &mut ratatui::Frame,
    host: &str,
    port: u16,
    reverse: bool,
    hover: Option<Target>,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let area = centered_modal(f, 52, 8);
    let mut regs = Vec::new();
    let what = if reverse {
        format!("reverse :{port}")
    } else {
        format!(":{port}")
    };
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  drop {host} {what} ?"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "  the forward stops immediately",
            Style::default().fg(MUTED),
        )),
    ];
    let block = Block::default()
        .title(" confirm drop ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    render_confirm_buttons(f, area, "Esc Cancel", "y Drop", hover, &mut regs);
    (area, regs)
}

fn render_confirm_stop(
    f: &mut ratatui::Frame,
    host: &str,
    n: usize,
    hover: Option<Target>,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let area = centered_modal(f, 56, 8);
    let mut regs = Vec::new();
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  disconnect {host} ?"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            format!("  y drops {n} forward(s) · n keeps them via ControlPersist"),
            Style::default().fg(MUTED),
        )),
    ];
    let block = Block::default()
        .title(" confirm disconnect ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    render_confirm_buttons(f, area, "Esc Cancel", "y Disconnect", hover, &mut regs);
    (area, regs)
}

fn render_filter_modal(
    f: &mut ratatui::Frame,
    input: &str,
    target: super::app::FilterTarget,
) -> (Rect, Vec<Region>) {
    use ratatui::widgets::Clear;
    let area = centered_modal(f, 56, 7);
    let title = match target {
        super::app::FilterTarget::Forwards => " filter forwards — Enter apply · Esc cancel ",
        super::app::FilterTarget::Log => " filter log — Enter apply · Esc cancel ",
    };
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  ⌕ ", Style::default().fg(ACCENT)),
            Span::raw(input.to_string()),
            Span::styled("▏", Style::default().fg(ACCENT)),
        ]),
        Line::from(Span::styled(
            "  substring match; leave empty to clear",
            Style::default().fg(MUTED),
        )),
    ];
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    (area, Vec::new())
}

#[allow(clippy::too_many_arguments)]
/// fuzzy command palette (Ctrl-K / `:`): filter input + matching commands
fn render_palette(f: &mut ratatui::Frame, input: &str, sel: usize) -> (Rect, Vec<Region>) {
    use ratatui::layout::Alignment;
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
    let mut regs = Vec::new();
    for (j, row) in (top..matches.len().min(top + visible)).enumerate() {
        regs.push(Region {
            rect: Rect::new(
                area.x + 1,
                area.y + 3 + j as u16,
                area.width.saturating_sub(2),
                1,
            ),
            target: Target::PaletteRow(row),
        });
    }
    (area, regs)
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

/// side actions panel: context actions, most-used first, clickable rows
fn render_actions_panel(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let items = app.action_panel();
    let inner_h = area.height.saturating_sub(2) as usize;
    let page_rows = inner_h.saturating_sub(1).max(1);
    let max_scroll = items.len().saturating_sub(page_rows);
    app.actions_scroll = app.actions_scroll.min(max_scroll);
    let mut lines: Vec<Line> = Vec::new();
    for (r, &ai) in items
        .iter()
        .enumerate()
        .skip(app.actions_scroll)
        .take(page_rows)
    {
        let a = &ACTIONS[ai];
        let hovered = app.hover == Some(Target::ActionEntry(r));
        let style = if hovered {
            Style::default().fg(Color::Black).bg(ACCENT)
        } else {
            Style::default()
        };
        lines.push(
            Line::from(vec![
                Span::styled(format!(" {:<4}", a.key), Style::default().fg(ACCENT)),
                Span::raw(ellipsize(a.name, area.width.saturating_sub(8) as usize)),
            ])
            .style(style),
        );
        app.regions.push(Region {
            rect: Rect::new(
                area.x + 1,
                area.y + 2 + (r - app.actions_scroll) as u16,
                area.width.saturating_sub(2),
                1,
            ),
            target: Target::ActionEntry(r),
        });
    }
    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            " no actions",
            Style::default().fg(MUTED),
        )));
    }
    let scroll_mark = if max_scroll > 0 {
        format!(
            " actions {}-{}/{} ",
            app.actions_scroll + 1,
            (app.actions_scroll + page_rows).min(items.len()),
            items.len()
        )
    } else {
        " actions ".into()
    };
    let border_color = if app.resize_drag == Some(super::app::ResizeDrag::Actions) {
        Color::Green
    } else if actions_resize_hover(app) {
        Color::Yellow
    } else {
        MUTED
    };
    let mut title = scroll_mark;
    if app.resize_drag == Some(super::app::ResizeDrag::Actions) {
        title.push_str("⇕ resize ");
    } else if actions_resize_hover(app) {
        title.push_str("⇕ drag ");
    }
    let pages = items.len().div_ceil(page_rows).max(1);
    let page = (app.actions_scroll / page_rows + 1).min(pages);
    let at_start = app.actions_scroll == 0;
    let at_end = app.actions_scroll >= max_scroll;
    let prev_hover = app.hover == Some(Target::ActionsPrev);
    let next_hover = app.hover == Some(Target::ActionsNext);
    let style_for = |enabled: bool, hovered: bool| {
        if !enabled {
            Style::default().fg(Color::Rgb(52, 64, 84))
        } else if hovered {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(ACCENT)
        }
    };
    let page_text = format!(" page {page}/{pages} ");
    let page_w = Span::raw(&page_text).width() as u16;
    let pager = Line::from(vec![
        Span::styled(" ▲ prev ", style_for(!at_start, prev_hover)),
        Span::styled(page_text, Style::default().fg(MUTED)),
        Span::styled(" next ▼ ", style_for(!at_end, next_hover)),
    ]);
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let pager_y = area.y + 1;
    let prev_x = area.x + 1;
    let next_x = area.x + 1 + 8 + page_w;
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(pager),
        Rect::new(area.x + 1, pager_y, area.width.saturating_sub(2), 1),
    );
    f.render_widget(
        Paragraph::new(lines),
        Rect::new(
            area.x + 1,
            area.y + 2,
            area.width.saturating_sub(2),
            inner_h.saturating_sub(1) as u16,
        ),
    );
    app.regions.push(Region {
        rect: area,
        target: Target::ActionsArea,
    });
    app.regions.push(Region {
        rect: Rect::new(prev_x, pager_y, 8, 1),
        target: Target::ActionsPrev,
    });
    app.regions.push(Region {
        rect: Rect::new(next_x, pager_y, 8, 1),
        target: Target::ActionsNext,
    });
}

fn render_explorer_table(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let vis = app.visible_ports();
    let selected = app.list_state.selected();
    let inner_h = area.height.saturating_sub(3) as usize;
    let offset = if inner_h == 0 {
        0
    } else {
        let cur = app.table_offset.min(vis.len().saturating_sub(1));
        match selected {
            Some(sel) if sel >= cur + inner_h => sel + 1 - inner_h,
            Some(sel) if sel < cur => sel,
            _ => cur,
        }
    };
    app.table_offset = offset;
    let rows = app.explorer_rows();
    let title_host = match app.focus {
        Focus::Local => "local".to_string(),
        _ => app
            .host_filter
            .clone()
            .unwrap_or_else(|| "all hosts".into()),
    };
    let header = Row::new(vec![
        Cell::from("  "),
        Cell::from("APP"),
        Cell::from("PORT"),
        Cell::from("USER"),
        Cell::from("BIND/PROTO"),
        Cell::from("CMD"),
    ])
    .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(2),
        Constraint::Length(16),
        Constraint::Length(7),
        Constraint::Length(9),
        Constraint::Length(13),
        Constraint::Min(12),
    ];
    let mut table_rows: Vec<Row> = Vec::new();
    let mut click_rows: Vec<(u16, usize)> = Vec::new();
    let sel_color = Style::default().add_modifier(Modifier::REVERSED);
    for (r, &i) in vis.iter().enumerate().skip(offset).take(inner_h) {
        let e = &rows[i];
        let p = e.primary();
        let name = p
            .map(|k| proc_display(app, &k.info))
            .unwrap_or_else(|| "—".into());
        let user = p.map(|k| k.details.user.clone()).unwrap_or_default();
        let cmd = p.map(|k| k.details.argv.clone()).unwrap_or_default();
        let badge = if e.source == PortSource::Remote {
            if app.entries.iter().any(|fe| {
                fe.host == e.host && !fe.fwd.reverse && !fe.fwd.dynamic && fe.fwd.remote == e.port
            }) {
                "→"
            } else if app
                .entries
                .iter()
                .any(|fe| fe.host == e.host && fe.fwd.reverse && fe.fwd.port == e.port)
            {
                "R"
            } else if app
                .entries
                .iter()
                .any(|fe| fe.host == e.host && fe.fwd.dynamic && fe.fwd.port == e.port)
            {
                "D"
            } else {
                " "
            }
        } else {
            " "
        };
        let mark_color = match badge {
            "→" => Color::Green,
            "R" => Color::LightBlue,
            "D" => Color::Magenta,
            _ => MUTED,
        };
        let bind_proto = format!("{} {}", e.bind, e.proto);
        let row = Row::new(vec![
            Cell::from(Span::styled(
                format!("{badge} "),
                Style::default().fg(mark_color),
            )),
            Cell::from(Span::styled(
                ellipsize(&name, 16),
                Style::default().fg(if name == "—" { MUTED } else { Color::White }),
            )),
            Cell::from(Span::styled(
                format!(":{}", e.port),
                Style::default().fg(ACCENT),
            )),
            Cell::from(ellipsize(&user, 9)),
            Cell::from(ellipsize(&bind_proto, 13)),
            Cell::from(Span::styled(
                ellipsize(&cmd, 40),
                Style::default().fg(MUTED),
            )),
        ]);
        let styled = if selected == Some(i) {
            row.style(sel_color)
        } else {
            row
        };
        table_rows.push(styled);
        let y = area.y + 2 + r as u16;
        if y + 1 < area.y + area.height {
            click_rows.push((y, i));
        }
    }
    for (y, i) in click_rows {
        app.regions.push(Region {
            rect: Rect::new(area.x + 1, y, area.width.saturating_sub(2), 1),
            target: Target::PortRow(i),
        });
    }
    let mut title = format!(
        " {} ports · {} ",
        if app.focus == Focus::Local {
            "local"
        } else {
            "remote"
        },
        title_host
    );
    if app.explorer_sort != super::app::ExplorerSort::Port {
        title.push_str(&format!("⇅:{} ", app.explorer_sort.label()));
    }
    if let Some(f) = &app.filter {
        title.push_str(&format!("⌕\"{}\" ", ellipsize(f, 12)));
    }
    if app.filter.is_some() || app.explorer_sort != super::app::ExplorerSort::Port {
        title.push_str("(Esc clear) ");
    }
    let table = Table::new(table_rows, widths).header(header).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
    );
    let mut tstate = TableState::default().with_selected(selected.map(|s| s - offset));
    f.render_stateful_widget(table, area, &mut tstate);
    if vis.is_empty() {
        let msg = if app.focus == Focus::Local {
            "  no local listeners found"
        } else {
            "  no remote listeners found"
        };
        f.render_widget(
            Paragraph::new(Span::styled(msg, Style::default().fg(MUTED))),
            Rect::new(area.x + 1, area.y + 2, area.width.saturating_sub(2), 1),
        );
    }
}

fn render_port_inspector(f: &mut ratatui::Frame, area: Rect, app: &App, entry: &PortEntry) {
    let p = entry.primary();
    let mut lines = vec![
        section_line("PROCESS"),
        kv_line(
            "host",
            &if entry.source == PortSource::Local {
                "local machine".to_string()
            } else {
                entry.host.clone()
            },
            area.width.saturating_sub(4) as usize,
        ),
        kv_line(
            "port",
            &entry.port.to_string(),
            area.width.saturating_sub(4) as usize,
        ),
    ];
    if let Some(p) = p {
        let name = proc_display(app, &p.info);
        lines.push(kv_line(
            "process",
            &format!(
                "{} pid {}",
                name,
                p.info
                    .pid
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "?".into())
            ),
            area.width.saturating_sub(4) as usize,
        ));
        let d = &p.details;
        if !d.user.is_empty() {
            lines.push(kv_line(
                "user",
                &d.user,
                area.width.saturating_sub(4) as usize,
            ));
        }
        if let Some(ppid) = d.ppid {
            lines.push(kv_line(
                "ppid",
                &ppid.to_string(),
                area.width.saturating_sub(4) as usize,
            ));
        }
        if !d.exe.is_empty() {
            lines.push(kv_line(
                "exe",
                &d.exe,
                area.width.saturating_sub(4) as usize,
            ));
        }
        if !d.cwd.is_empty() {
            lines.push(kv_line(
                "cwd",
                &d.cwd,
                area.width.saturating_sub(4) as usize,
            ));
        }
        if !d.cgroup.is_empty() {
            lines.push(kv_line(
                "container",
                &d.cgroup,
                area.width.saturating_sub(4) as usize,
            ));
        }
        lines.extend(kv_wrapped(
            "cmd",
            &d.argv,
            area.width.saturating_sub(4) as usize,
        ));
        if entry.owners.len() > 1 {
            lines.push(kv_line(
                "owners",
                &format!("+{} more", entry.owners.len() - 1),
                area.width.saturating_sub(4) as usize,
            ));
        }
    } else {
        lines.push(kv_line(
            "process",
            "not visible to your user",
            area.width.saturating_sub(4) as usize,
        ));
    }
    lines.push(Line::from(Span::styled(
        if entry.source == PortSource::Remote {
            " Enter/A forward this port"
        } else {
            " Enter/A expose this port on the remote host"
        },
        Style::default().fg(MUTED),
    )));
    let para = Paragraph::new(lines).block(
        Block::default()
            .title(" process ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(MUTED)),
    );
    f.render_widget(para, area);
}

fn render_detail_card(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    use ratatui::widgets::Wrap;

    fn field(name: &str, spans: Vec<Span<'static>>) -> Line<'static> {
        let mut v = vec![Span::styled(
            format!(" {name:<12}"),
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
                section_line("PORT"),
                field(
                    "host",
                    vec![Span::styled(
                        app.host_label(&e.host),
                        Style::default().fg(ACCENT),
                    )],
                ),
                field(
                    "status",
                    vec![if fwd.conflict {
                        Span::styled("✖ port conflict", Style::default().fg(Color::Red))
                    } else if fwd.bind_failure
                        == Some(crate::watcher::BindFailure::PermissionDenied)
                    {
                        Span::styled("✖ cannot bind local port", Style::default().fg(Color::Red))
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
            if let Some(err) = &fwd.error {
                lines.push(field(
                    "error",
                    vec![Span::styled(
                        ellipsize(err, 26),
                        Style::default().fg(Color::Yellow),
                    )],
                ));
            }
            if fwd.conflict {
                lines.push(Line::from(Span::styled(
                    " press a to retry on a free local port",
                    Style::default().fg(Color::Red),
                )));
            } else if fwd.bind_failure == Some(crate::watcher::BindFailure::PermissionDenied) {
                lines.push(Line::from(Span::styled(
                    " press a for a free local port >=1024",
                    Style::default().fg(Color::Red),
                )));
                lines.push(Line::from(Span::styled(
                    " or map it in config (e.g. 80=8080)",
                    Style::default().fg(MUTED),
                )));
            }
            if fwd.remote_proc.is_some() || !fwd.client_procs.is_empty() {
                lines.push(section_line("PROCESS"));
            }
            if let Some(p) = &fwd.remote_proc {
                lines.push(field(
                    "process",
                    vec![Span::raw(
                        format!(
                            "{} {}",
                            proc_display(app, p),
                            p.pid.map(|i| format!("pid {i}")).unwrap_or_default()
                        )
                        .trim()
                        .to_string(),
                    )],
                ));
                if let Some(d) = &fwd.remote_details {
                    if !d.user.is_empty() {
                        lines.push(field("user", vec![Span::raw(d.user.clone())]));
                    }
                    if !d.exe.is_empty() {
                        lines.push(field(
                            "exe",
                            vec![Span::styled(
                                ellipsize(&d.exe, 28),
                                Style::default().fg(MUTED),
                            )],
                        ));
                    }
                    if !d.argv.is_empty() {
                        lines.push(field(
                            "cmd",
                            vec![Span::styled(
                                ellipsize(&d.argv, 28),
                                Style::default().fg(MUTED),
                            )],
                        ));
                    }
                }
            }
            if !fwd.client_procs.is_empty() {
                let names: Vec<String> = fwd
                    .client_procs
                    .iter()
                    .map(|p| {
                        let mut s = proc_display(app, p);
                        if let Some(pid) = p.pid {
                            s.push_str(&format!(" ({pid})"));
                        }
                        s
                    })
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
            lines.push(section_line("TRAFFIC"));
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

pub(super) const SETTINGS_ROWS: usize = 6;

fn render_settings(f: &mut ratatui::Frame, app: &App) -> (Rect, Vec<Region>) {
    use ratatui::layout::Alignment;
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
            "auto-update",
            format!("‹ {} ›", if app.auto_update { "on" } else { "off" }),
        ),
        (
            "view titles",
            format!("‹ {} ›", if app.view_titles { "on" } else { "off" }),
        ),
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
    let mut regs = Vec::new();
    for i in 0..SETTINGS_ROWS {
        regs.push(Region {
            rect: Rect::new(
                area.x + 1,
                area.y + 1 + i as u16,
                area.width.saturating_sub(2),
                1,
            ),
            target: Target::SettingsRow(i),
        });
    }
    (area, regs)
}

/// centered action sheet (`?`): the full action list, context + usage ordered
fn render_help(f: &mut ratatui::Frame, app: &App) -> (Rect, Vec<Region>) {
    use ratatui::layout::Alignment;
    use ratatui::widgets::Clear;

    let items = app.help_actions();
    let visible = items.len().min(14);
    let width = 66u16.min(f.area().width.saturating_sub(4));
    let height = (visible as u16 + 4).min(f.area().height.saturating_sub(2));
    let area = Rect {
        x: f.area().width.saturating_sub(width) / 2,
        y: f.area().height.saturating_sub(height) / 2,
        width,
        height,
    };
    let sel = app.help_sel.min(items.len().saturating_sub(1));
    let top = sel.saturating_sub(visible.saturating_sub(1));
    let mut lines = Vec::new();
    let mut regs = Vec::new();
    for (j, &ai) in items.iter().enumerate().skip(top).take(visible) {
        let a = &ACTIONS[ai];
        let selected = j == sel;
        lines.push(
            Line::from(vec![
                Span::styled(
                    if selected { " › " } else { "   " },
                    Style::default().fg(ACCENT),
                ),
                Span::styled(format!("{:<5}", a.key), Style::default().fg(ACCENT)),
                Span::raw(ellipsize(a.name, width.saturating_sub(12) as usize)),
            ])
            .style(if selected {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            }),
        );
        regs.push(Region {
            rect: Rect::new(
                area.x + 1,
                area.y + 1 + (j - top) as u16,
                area.width.saturating_sub(2),
                1,
            ),
            target: Target::HelpRow(j),
        });
    }
    let block = Block::default()
        .title(" actions — Enter runs · ? or Esc closes ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT));
    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left);
    f.render_widget(Clear, area);
    f.render_widget(para, area);
    (area, regs)
}

#[cfg(test)]
mod tests {
    use super::super::app::{test_app, test_entry, App, View};
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// render the whole UI at `w`x`h` and return the screen as text
    fn xml(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    fn color_hex(c: &Color, default: &str) -> String {
        match c {
            Color::Reset => default.to_string(),
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            Color::Indexed(i) => match i {
                0 => "#000000".into(),
                15 => "#ffffff".into(),
                16..=231 => {
                    let n = i - 16;
                    let (r, g, b) = (n / 36, (n % 36) / 6, n % 6);
                    let v = |x: u8| if x == 0 { 0 } else { 55 + x * 40 };
                    format!("#{:02x}{:02x}{:02x}", v(r), v(g), v(b))
                }
                _ => default.to_string(),
            },
            _ => default.to_string(),
        }
    }

    fn screenshot_svg(app: &mut App, path: &std::path::Path, w: u16, h: u16) {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let default_bg = "#070d19".to_string();
        let default_fg = "#e2e8f0".to_string();
        let cw = 8.4f32;
        let ch = 18f32;
        let width = 4.0 + w as f32 * cw + 6.0;
        let height = 42.0 + h as f32 * ch + 10.0;
        let mut out = String::new();
        out.push_str(&format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">
"##
        ));
        out.push_str(&format!(
            r##"<rect x="2" y="2" width="{}" height="{}" rx="14" fill="#0f172a" stroke="#1e293b" stroke-width="2"/>
"##,
            width - 4.0,
            height - 4.0
        ));
        out.push_str(
            r##"<circle cx="20" cy="22" r="6" fill="#ff5f57"/>
"##,
        );
        out.push_str(
            r##"<circle cx="38" cy="22" r="6" fill="#febc2e"/>
"##,
        );
        out.push_str(
            r##"<circle cx="56" cy="22" r="6" fill="#28c840"/>
"##,
        );
        out.push_str(&format!(
            r##"<text x="72" y="28" fill="#94a3b8" font-family="ui-monospace, Menlo, monospace" font-size="13">{}</text>
"##,
            xml(app.view.label())
        ));
        for y in 0..h {
            for x in 0..w {
                let cell = &buf[(x, y)];
                let mut fg = cell.fg;
                let mut bg = cell.bg;
                if cell.modifier.contains(Modifier::REVERSED) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let sx = 4.0 + x as f32 * cw;
                let sy = 40.0 + y as f32 * ch;
                let bgc = color_hex(&bg, &default_bg);
                if bgc != default_bg {
                    out.push_str(&format!(
                        r##"<rect x="{:.1}" y="{:.1}" width="{cw}" height="{ch}" fill="{bgc}"/>
"##,
                        sx, sy
                    ));
                }
                let symbol = cell.symbol();
                if symbol != " " {
                    let fgc = color_hex(&fg, &default_fg);
                    let bold = if cell.modifier.contains(Modifier::BOLD) {
                        r##" font-weight="700""##
                    } else {
                        ""
                    };
                    out.push_str(&format!(
                        r##"<text x="{:.1}" y="{:.1}" fill="{fgc}" font-family="ui-monospace, Menlo, monospace" font-size="13"{bold}>{}</text>
"##,
                        sx + 0.6,
                        sy + 13.5,
                        xml(symbol)
                    ));
                }
            }
        }
        out.push_str(
            "</svg>
",
        );
        std::fs::write(path, out).unwrap();
    }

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
        assert!(s.contains("dev-a:8080"));
        assert!(s.contains("APP"));
        assert!(s.contains("? actions"));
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
        app.list_state.select(Some(0));
        let s = draw(&mut app, 120, 30);
        assert!(s.contains(" R "));
        assert!(s.contains("⇤R reverse (wicket)"));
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
    fn add_modal_and_reverse_drop_confirmation_render() {
        let mut app = test_app();
        let mut form = super::super::app::AddForm::new("dev-a".into(), FwdKind::Reverse);
        form.local = "3000".into();
        form.rport = "9090".into();
        app.add_modal = Some(form);
        let s = draw(&mut app, 110, 30);
        assert!(s.contains("add forward"));
        assert!(s.contains("reverse (-R)"));
        assert!(s.contains("dev-a"));
        assert!(s.contains("3000"));
        assert!(s.contains("9090"));
        assert!(s.contains("Esc Cancel"));
        assert!(s.contains("Enter Add"));
        // dropping a reverse forward says so in the confirmation dialog
        let mut app = test_app();
        app.confirm_drop = Some(("dev-a".into(), 9090, true));
        let s = draw(&mut app, 110, 30);
        assert!(s.contains("confirm drop"));
        assert!(s.contains("dev-a reverse :9090 ?"));
        assert!(s.contains("y Drop"));
    }

    #[test]
    fn drop_confirmation_is_a_modal_over_the_dashboard() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.confirm_drop = Some(("dev-a".into(), 8080, false));
        let s = draw(&mut app, 110, 30);
        assert!(s.contains("confirm drop"));
        assert!(s.contains("drop dev-a :8080 ?"));
        assert!(s.contains("y Drop"));
        assert!(s.contains("forwards ·")); // dashboard still visible behind it
    }

    #[test]
    fn disconnect_prompt_shows_forward_count() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 80), test_entry("dev-a", 443)];
        app.confirm_stop = Some("dev-a".into());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("disconnect"));
        assert!(s.contains("y drops 2 forward(s)"));
        assert!(s.contains("keeps them"));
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
        assert!(s.contains("actions — Enter runs"));
        assert!(s.contains("add local forward"));
    }

    #[test]
    fn settings_panel_shows_rows_and_values() {
        let mut app = test_app();
        app.show_settings = true;
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("settings"));
        assert!(s.contains("‹ off ›"));
        assert!(s.contains("‹ info ›"));
        assert!(s.contains("auto-update"));
        assert!(s.contains("notifications"));
    }

    #[test]
    fn host_browser_lists_aliases_and_mux_state() {
        let mut app = test_app();
        app.set_view(View::Hosts);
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
        assert!(s.contains("ssh hosts · 1 in ~/.ssh/config · Enter connect · x disconnect"));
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
    fn footer_shows_status_and_clickable_suggestions_without_overflow() {
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        let wide = draw(&mut app, 200, 30);
        assert!(wide.contains("? actions"));
        assert!(wide.contains("add local forward"));
        for row in wide.lines() {
            assert!(row.chars().count() <= 200);
        }
        let narrow = draw(&mut app, 70, 30);
        assert!(narrow.contains("? actions"));
        // suggestion chips carry click regions on the wide footer
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::FooterChip(0))));
        // a used action outranks the defaults
        app.usage
            .insert(super::super::actions::ActionId::AddDynamic, 9);
        let s = draw(&mut app, 200, 30);
        assert!(s.contains("D add dynamic SOCKS proxy"));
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
        assert!(s.contains("dev-a"));
        assert!(s.chars().any(|c| "◐◓◑◒".contains(c)));
        // a down host spins instead of a static red dot
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Down);
        app.polls.insert("dev-a".into(), 5);
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("dev-a"));
        assert!(s.chars().any(|c| "◐◓◑◒".contains(c)));
    }

    #[test]
    fn footer_suggestions_follow_the_focused_context() {
        let mut app = test_app();
        let s = draw(&mut app, 200, 30);
        assert!(s.contains("add local forward"));
        let mut app = test_app();
        app.term_width = 200;
        app.term_height = 30;
        app.focus = super::super::app::Focus::Log;
        let s = draw(&mut app, 200, 30);
        assert!(s.contains("filter log messages"));
        assert!(s.contains("raise log verbosity"));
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
        assert!(s.contains("dev-a⏸"));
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
        assert!(s.contains("node pid 42"));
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
        assert!(s.contains("SOCKS5 :1080"));
        assert!(s.contains("ssh -D 127.0.0.1:1080 dev-a"));
        assert!(s.contains("socks5h://127.0.0.1:1080"));
    }

    #[test]
    fn table_columns_align_across_rows_and_markers() {
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        let mut a = test_entry("dev-a", 8080);
        a.fwd.remote_proc = Some(crate::process::ProcInfo {
            name: "node".into(),
            pid: Some(1),
        });
        let mut b = test_entry("dev-b", 9090);
        b.fwd.dynamic = true;
        b.fwd.remote = 0;
        let mut c = test_entry("dev-c", 3000);
        c.fwd.reverse = true;
        app.entries = vec![a, b, c];
        app.list_state.select(Some(1));
        let s = draw(&mut app, 130, 30);
        let char_col = |l: &str, needle: &str| {
            let byte = l.find(needle).unwrap();
            l[..byte].chars().count()
        };
        let header = s.lines().find(|l| l.contains("APP")).expect("header");
        let app_col = char_col(header, "APP");
        let local_col = char_col(header, "LOCAL");
        let target_col = char_col(header, "TARGET");
        let lines: Vec<&str> = s
            .lines()
            .filter(|l| {
                l.contains("dev-a:8080") || l.contains("SOCKS5 :9090") || l.contains("dev-c:3000")
            })
            .collect();
        assert_eq!(lines.len(), 3, "rows: {lines:#?}");
        for l in &lines {
            // every row's LOCAL cell starts at the same column as the header
            assert_eq!(
                l.chars().position(|ch| ch == ':'),
                Some(local_col),
                "row: {l}"
            );
        }
        assert!(app_col < local_col && local_col < target_col);
    }

    #[test]
    fn narrow_table_drops_trailing_columns_cleanly() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.list_state.select(Some(0));
        let wide = draw(&mut app, 120, 30);
        assert!(wide.contains("CONN") || wide.contains("RATE"));
        app.inspect_overlay = true;
        let narrow = draw(&mut app, 100, 30);
        assert!(narrow.contains("APP"));
        assert!(narrow.contains("TARGET"));
        assert!(!narrow.contains("RATE"));
        for row in narrow.lines() {
            assert!(row.chars().count() <= 100);
        }
    }

    #[test]
    fn details_modal_lists_process_sections_and_full_command() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 8080);
        e.fwd.remote_proc = Some(crate::process::ProcInfo {
            name: "node".into(),
            pid: Some(42),
        });
        e.fwd.remote_details = Some(crate::process::ProcDetails {
            user: "teo".into(),
            ppid: Some(1),
            exe: "/usr/bin/node".into(),
            cwd: "/home/teo/app".into(),
            argv: "node server.js --port 8080 --watch".into(),
            started: 0,
            cgroup: "0::/system.slice/app.service".into(),
        });
        e.fwd.client_procs = vec![crate::process::ProcInfo {
            name: "firefox".into(),
            pid: Some(7),
        }];
        e.fwd.client_details = vec![crate::process::ProcDetails {
            user: "teo".into(),
            argv: "/usr/lib/firefox/firefox https://localhost:8080".into(),
            ..Default::default()
        }];
        app.entries = vec![e];
        app.list_state.select(Some(0));
        app.show_details = true;
        let s = draw(&mut app, 120, 34);
        assert!(s.contains("REMOTE LISTENER"));
        assert!(s.contains("LOCAL CLIENTS (1)"));
        assert!(s.contains("TRAFFIC"));
        assert!(s.contains("SSH"));
        assert!(s.contains("user teo") || s.contains("meta"));
        assert!(s.contains("/usr/bin/node"));
        assert!(s.contains("node server.js --port 8080"));
        assert!(s.contains("firefox"));
        assert!(s.contains("Copy ssh command"));
    }

    #[test]
    fn inspector_shows_listener_details_when_available() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 8080);
        e.fwd.remote_proc = Some(crate::process::ProcInfo {
            name: "python3".into(),
            pid: Some(9),
        });
        e.fwd.remote_details = Some(crate::process::ProcDetails {
            user: "teo".into(),
            exe: "/usr/bin/python3".into(),
            argv: "python3 -m http.server 8080".into(),
            ..Default::default()
        });
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 130, 34);
        assert!(s.contains("PROCESS"));
        assert!(s.contains("pid 9"));
        assert!(s.contains("user"));
        assert!(s.contains("teo"));
        assert!(s.contains("/usr/bin/python3"));
    }

    #[test]
    fn context_menu_renders_items() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        app.list_state.select(Some(0));
        app.context_menu = Some(super::super::app::ContextMenu {
            host: "dev-a".into(),
            items: vec![
                super::super::app::ContextItem::Details,
                super::super::app::ContextItem::Drop,
            ],
            x: 5,
            y: 5,
            sel: 0,
        });
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("Port details"));
        assert!(s.contains("Drop forward"));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ContextRow(0))));
    }

    #[test]
    fn update_modal_shows_versions_and_banner() {
        let mut app = test_app();
        let release = crate::update::Release {
            tag: "v0.4.0".into(),
            version: crate::update::Version::parse("v0.4.0").unwrap(),
            asset_name: "wicket-v0.4.0-linux-x86_64.tar.gz".into(),
            asset_url: "https://github.com/theoparashkevov/wicket/releases/download/v0.4.0/wicket-v0.4.0-linux-x86_64.tar.gz".into(),
            checksum_url: "https://github.com/theoparashkevov/wicket/releases/download/v0.4.0/wicket-v0.4.0-linux-x86_64.tar.gz.sha256".into(),
        };
        app.update_modal = Some(release.clone());
        let s = draw(&mut app, 100, 30);
        assert!(s.contains("update available"));
        assert!(s.contains("0.4.0"));
        assert!(s.contains("Enter Update"));
        assert!(s.contains("s Skip"));
        // footer advertises the update and is clickable
        let mut app = test_app();
        app.update_status = Some(crate::update::UpdateStatus::Newer(release));
        let s = draw(&mut app, 140, 30);
        assert!(s.contains("v0.4.0 available"));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::UpdateBanner)));
    }

    #[test]
    fn add_modal_explains_each_forward_type() {
        let mut app = test_app();
        app.masters.insert("dev-teo".into(), Health::Up);
        for (kind, needle) in [
            (FwdKind::Local, "browse a remote dev server"),
            (FwdKind::Reverse, "let the remote side reach your app"),
            (FwdKind::Dynamic, "SOCKS5 proxy through the remote host"),
        ] {
            app.add_modal = Some(super::super::app::AddForm::new("dev-teo".into(), kind));
            let s = draw(&mut app, 130, 34);
            assert!(s.contains("EXAMPLE"));
            assert!(s.contains(needle), "missing example for {kind:?}");
            assert!(s.contains("what happens"));
            assert!(s.contains("ports below 1024") || kind == FwdKind::Reverse);
        }
        // narrow fallback still shows the explanation
        app.add_modal = Some(super::super::app::AddForm::new(
            "dev-teo".into(),
            FwdKind::Local,
        ));
        let s = draw(&mut app, 84, 28);
        assert!(s.contains("LOCAL -L"));
        assert!(s.contains("browse a remote dev server"));
    }

    #[test]
    fn permission_error_shows_actionable_hint() {
        let mut app = test_app();
        let mut e = test_entry("dev-a", 80);
        e.fwd.error =
            Some("cannot bind 127.0.0.1:80: Permission denied (privileged port <1024)".into());
        e.fwd.bind_failure = Some(crate::watcher::BindFailure::PermissionDenied);
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let s = draw(&mut app, 130, 34);
        assert!(s.contains("cannot bind local port"));
        assert!(s.contains("free local port >=1024"));
        app.show_details = true;
        let s = draw(&mut app, 130, 34);
        assert!(s.contains("ERROR"));
        assert!(s.contains("Permission denied"));
        assert!(s.contains("press a"));
    }

    #[test]
    fn top_titles_show_current_view_and_toggle_off() {
        let mut app = test_app();
        app.masters.insert("dev-a".into(), Health::Up);
        app.entries = vec![test_entry("dev-a", 8080)];
        app.host_filter = Some("dev-a".into());
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("PORTS"));
        assert!(s.contains("dev-a"));
        assert!(s.contains("forwards"));
        app.set_view(View::Hosts);
        let s = draw(&mut app, 120, 30);
        assert!(s.contains("HOSTS"));
        assert!(s.contains("x disconnect"));
        // turning the setting off removes the header row entirely
        app.set_view(View::Ports);
        app.view_titles = false;
        let s = draw(&mut app, 120, 30);
        assert!(!s.contains("PORTS"));
        // narrow terminals truncate instead of overflowing
        app.view_titles = true;
        let s = draw(&mut app, 80, 26);
        for row in s.lines() {
            assert!(row.chars().count() <= 80);
        }
    }

    #[test]
    fn header_tabs_are_clickable_and_view_dropdown_renders() {
        let mut app = test_app();
        let s = draw(&mut app, 120, 32);
        assert!(s.contains("PORTS"));
        assert!(s.contains("HOSTS"));
        assert!(s.contains("▾"));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ViewTab(0))));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ViewChevron)));
        app.view_menu = Some(0);
        let s = draw(&mut app, 120, 32);
        assert!(s.contains("switch view"));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ViewMenuItem(0))));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ViewMenuItem(1))));
    }

    #[test]
    fn actions_panel_shows_pager_and_grows_with_height() {
        let mut app = test_app();
        app.entries = vec![test_entry("dev-a", 8080)];
        let short = draw(&mut app, 130, 32);
        let short_h = app.actions_area.height;
        let _ = draw(&mut app, 130, 46);
        let tall_h = app.actions_area.height;
        assert!(tall_h > short_h, "{tall_h} > {short_h}");
        assert!(short.contains("page 1/"));
        assert!(short.contains("▲ prev"));
        assert!(short.contains("next ▼"));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ActionsNext)));
        assert!(app
            .regions
            .iter()
            .any(|r| matches!(r.target, Target::ActionsPrev)));
        // resizing the panel larger shows more actions and clamps scroll
        app.actions_height_override = Some(12);
        let s = draw(&mut app, 130, 46);
        assert_eq!(app.actions_area.height, 12);
        assert!(s.contains("page 1/"));
    }

    #[test]
    #[ignore = "generates docs/assets/screenshots/*.svg on demand"]
    fn generate_screenshot_svgs() {
        let dir = std::path::Path::new("docs/assets/screenshots");
        std::fs::create_dir_all(dir).unwrap();
        let hosts = [
            (
                "dev-box".to_string(),
                Health::Up,
                vec![
                    (3000u16, "node".to_string(), 4211u32),
                    (5432, "postgres".into(), 188),
                    (9000, "uvicorn".into(), 3011),
                ],
            ),
            (
                "prod-api".to_string(),
                Health::Up,
                vec![
                    (3000u16, "node".into(), 4212u32),
                    (5432, "postgres".into(), 189),
                    (9000, "uvicorn".into(), 3012),
                ],
            ),
        ];
        let mut app = test_app();
        app.view_titles = true;
        app.icons = true;
        for (host, health, ports) in &hosts {
            app.masters.insert(host.clone(), *health);
            app.polls.insert(host.clone(), 2);
            for (port, name, pid) in ports {
                let mut e = test_entry(host, *port);
                e.fwd.remote = *port;
                e.fwd.conns = Some(1);
                e.fwd.remote_proc = Some(crate::process::ProcInfo {
                    name: name.clone(),
                    pid: Some(*pid),
                });
                e.fwd.remote_details = Some(crate::process::ProcDetails {
                    user: "demo".into(),
                    ppid: Some(1),
                    exe: format!("/usr/bin/{name}"),
                    cwd: format!("/srv/{name}"),
                    argv: format!("{name} --port {port}"),
                    started: 0,
                    cgroup: format!("0::/system.slice/{name}.service"),
                });
                app.entries.push(e);
            }
        }
        app.entries
            .sort_by(|a, b| a.host.cmp(&b.host).then(a.fwd.port.cmp(&b.fwd.port)));
        app.list_state.select(Some(1));
        screenshot_svg(&mut app, &dir.join("dashboard.svg"), 150, 40);

        // host browser
        app.set_view(View::Hosts);
        app.ssh_hosts = vec![
            crate::sshconfig::HostEntry {
                alias: "dev-box".into(),
                hostname: Some("demo.internal".into()),
                user: Some("demo".into()),
                port: Some(22),
                control_master: Some("auto".into()),
                control_path: Some("/tmp/wicket-screens/control-%r@%h:%p".into()),
                control_persist: Some("30m".into()),
            },
            crate::sshconfig::HostEntry {
                alias: "prod-api".into(),
                hostname: Some("api.internal".into()),
                user: Some("demo".into()),
                port: Some(22),
                control_master: Some("auto".into()),
                control_path: Some("/tmp/wicket-screens/control-%r@%h:%p".into()),
                control_persist: Some("30m".into()),
            },
        ];
        app.list_state.select(Some(0));
        screenshot_svg(&mut app, &dir.join("hosts.svg"), 150, 40);

        // port details modal
        app.set_view(View::Ports);
        app.list_state.select(Some(1));
        app.show_details = true;
        screenshot_svg(&mut app, &dir.join("details.svg"), 150, 42);

        // add-forward modal (local -L)
        app.show_details = false;
        let mut form = super::super::app::AddForm::new("dev-box".into(), FwdKind::Local);
        form.local = "8080".into();
        form.rhost = "127.0.0.1".into();
        form.rport = "3000".into();
        app.add_modal = Some(form);
        screenshot_svg(&mut app, &dir.join("add-forward.svg"), 150, 42);
    }

    #[test]
    fn explorer_table_and_inspector_render_local_and_remote() {
        let mut app = test_app();
        app.masters.insert("dev-box".into(), Health::Up);
        app.host_filter = Some("dev-box".into());
        let entry = crate::explorer::PortEntry {
            source: crate::explorer::PortSource::Remote,
            host: "dev-box".into(),
            port: 3000,
            proto: "tcp".into(),
            bind: "127.0.0.1".into(),
            state: "LISTEN".into(),
            owners: vec![crate::process::KnownProc {
                info: crate::process::ProcInfo {
                    name: "node".into(),
                    pid: Some(42),
                },
                details: crate::process::ProcDetails {
                    user: "demo".into(),
                    argv: "node server.js --port 3000".into(),
                    ..Default::default()
                },
            }],
        };
        app.port_entries.insert("dev-box".into(), vec![entry]);
        app.focus = Focus::Remote;
        app.list_state.select(Some(0));
        let s = draw(&mut app, 130, 32);
        assert!(s.contains("remote ports · dev-box"));
        assert!(s.contains("node"));
        assert!(s.contains(":3000"));
        assert!(s.contains("node server.js"));
        assert!(s.contains("PROCESS"));
        assert!(s.contains("demo"));
    }

    #[test]
    fn invalid_address_in_add_modal_renders_red_hint() {
        let mut app = test_app();
        let mut form = super::super::app::AddForm::new("dev-box".into(), FwdKind::Local);
        form.bind = "999.1.1.1".into();
        form.local = "8080".into();
        form.rhost = "bad host".into();
        form.rport = "3000".into();
        app.add_modal = Some(form);
        let s = draw(&mut app, 130, 34);
        assert!(s.contains("not a valid address"));
    }

    #[test]
    fn host_labels_include_ssh_config_details() {
        let mut app = test_app();
        app.ssh_hosts = vec![crate::sshconfig::HostEntry {
            alias: "dev-box".into(),
            hostname: Some("demo.internal".into()),
            user: Some("demo".into()),
            port: Some(22),
            control_master: None,
            control_path: None,
            control_persist: None,
        }];
        app.masters.insert("dev-box".into(), Health::Up);
        assert_eq!(app.host_label("dev-box"), "dev-box (demo@demo.internal)");
        let s = draw(&mut app, 130, 34);
        assert!(s.contains("dev-box"));
    }

    #[test]
    fn inspector_hints_forward_direction_for_explorer_rows() {
        let mut app = test_app();
        app.masters.insert("dev-box".into(), Health::Up);
        app.host_filter = Some("dev-box".into());
        app.focus = Focus::Remote;
        app.port_entries.insert(
            "dev-box".into(),
            vec![crate::explorer::PortEntry {
                source: crate::explorer::PortSource::Remote,
                host: "dev-box".into(),
                port: 3000,
                proto: "tcp".into(),
                bind: "127.0.0.1".into(),
                state: "LISTEN".into(),
                owners: vec![crate::process::KnownProc {
                    info: crate::process::ProcInfo {
                        name: "node".into(),
                        pid: Some(42),
                    },
                    details: crate::process::ProcDetails {
                        user: "demo".into(),
                        ..Default::default()
                    },
                }],
            }],
        );
        app.list_state.select(Some(0));
        let s = draw(&mut app, 130, 32);
        assert!(s.contains("Enter/A forward this port"));
    }
}
