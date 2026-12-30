//! Keyboard and mouse handling: folds crossterm events into `App` state
//! and watcher `Command`s. Returns whether the UI loop should quit.

use super::app::{
    effective_log_height, in_resize_grab_zone, palette_matches, set_log_height_at, App,
    FilterTarget, Focus, PaletteId, MUTED, PALETTE_COMMANDS,
};
use super::render::SETTINGS_ROWS;
use crate::watcher::{Command, Level};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;
use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// max delay between two clicks on the same row to count as a double-click
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// shared by the 'd' key and mouse double-click: ask to drop the selected
/// forward (external reverse forwards are display-only and get a flash;
/// wicket-owned -R forwards confirm like any other drop)
fn request_drop(app: &mut App) {
    if let Some(e) = app.selected_entry() {
        if e.fwd.reverse && !e.fwd.owned {
            app.flash = Some((
                "external reverse forward — not owned by wicket".into(),
                Color::Yellow,
                Instant::now(),
            ));
        } else {
            app.confirm_drop = Some((e.host.clone(), e.fwd.port, e.fwd.reverse));
        }
    }
}

/// parse the add-reverse prompt: `9090=3000` (remote=local, same syntax as
/// the config `remote` key), `9090:3000`, or a bare port meaning the same
/// port on both sides
fn parse_reverse_spec(s: &str) -> Option<(u16, u16)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((r, l)) = s.split_once(['=', ':']) {
        return Some((r.trim().parse().ok()?, l.trim().parse().ok()?));
    }
    let p: u16 = s.parse().ok()?;
    Some((p, p))
}

pub(super) fn handle_mouse(app: &mut App, m: MouseEvent) {
    // askpass popup swallows all clicks
    if app.askpass.is_some() {
        return;
    }
    // settings panel swallows clicks
    if app.show_settings {
        return;
    }
    // popups swallow clicks: help closes, drop confirms
    if app.show_help {
        if matches!(m.kind, MouseEventKind::Down(_)) {
            app.show_help = false;
        }
        return;
    }
    if app.confirm_drop.is_some() || app.confirm_stop.is_some() {
        if matches!(m.kind, MouseEventKind::Down(_)) {
            app.confirm_drop = None;
            app.confirm_stop = None;
        }
        return;
    }
    let in_rect = |r: ratatui::layout::Rect| m.row >= r.y && m.row < r.y + r.height;
    app.mouse = Some((m.column, m.row));
    if matches!(m.kind, MouseEventKind::Up(_)) {
        app.resize_drag = false;
    }
    match m.kind {
        // click to select in whichever list is showing; a double-click on
        // the same row asks to drop the forward (same flow as 'd')
        MouseEventKind::Down(MouseButton::Left) if in_rect(app.hosts_area) => {
            let row = (m.row - app.hosts_area.y - 1) as usize;
            if row <= app.hosts_list().len() {
                app.select_host_rail(row);
                app.focus = Focus::Forwards;
            }
        }
        MouseEventKind::Down(MouseButton::Left) if in_rect(app.list_area) => {
            let row = (m.row - app.list_area.y - 1) as usize; // border row
            let idx = row;
            let len = app.active_list_len();
            if idx < len {
                app.list_state.select(Some(idx));
                let now = Instant::now();
                let double = !app.show_hosts
                    && app
                        .last_click
                        .is_some_and(|(r, t)| r == idx && now.duration_since(t) < DOUBLE_CLICK);
                // a recognized double-click resets the timer so a third
                // click doesn't chain into another drop prompt
                app.last_click = if double { None } else { Some((idx, now)) };
                if double {
                    request_drop(app);
                }
            }
        }
        MouseEventKind::ScrollUp if in_rect(app.log_area) => {
            app.log_scroll = app.log_scroll.saturating_add(3);
        }
        MouseEventKind::ScrollDown if in_rect(app.log_area) => {
            app.log_scroll = app.log_scroll.saturating_sub(3);
        }
        MouseEventKind::ScrollUp if in_rect(app.list_area) => {
            let i = app.list_state.selected().unwrap_or(0).saturating_sub(1);
            app.list_state.select(Some(i));
        }
        MouseEventKind::ScrollDown if in_rect(app.list_area) => {
            let len = app.active_list_len();
            if len > 0 {
                let i = (app.list_state.selected().unwrap_or(0) + 1).min(len - 1);
                app.list_state.select(Some(i));
            }
        }
        // click on the border between list and log starts a resize;
        // only when the log panel is visible
        MouseEventKind::Down(MouseButton::Left)
            if !app.log_area.is_empty() && in_resize_grab_zone(app, m.row) =>
        {
            app.resize_drag = true;
            set_log_height_at(app, m.row);
        }
        // once a resize drag is active, follow the cursor anywhere
        // (it will be over the list panel when growing the log)
        MouseEventKind::Drag(_) if app.resize_drag => {
            set_log_height_at(app, m.row);
        }
        _ => {}
    }
}

/// handle one key press; returns true when the UI should quit
pub(super) fn handle_key(
    app: &mut App,
    key: KeyEvent,
    tx: &mut BTreeMap<String, Sender<Command>>,
    spawn_host: &mut impl FnMut(String) -> Option<Sender<Command>>,
) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    match key.code {
        // askpass popup swallows all keys until answered
        _ if app.askpass.is_some() => {
            if let Some((host, prompt, mut input, reply, attempt)) = app.askpass.take() {
                match key.code {
                    KeyCode::Enter => {
                        let _ = reply.send(Some(input));
                        app.askpass = app.askpass_queue.pop_front();
                    }
                    KeyCode::Esc => {
                        let _ = reply.send(None);
                        app.askpass = app.askpass_queue.pop_front();
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        app.askpass = Some((host, prompt, input, reply, attempt));
                    }
                    KeyCode::Char(c) => {
                        input.push(c);
                        app.askpass = Some((host, prompt, input, reply, attempt));
                    }
                    _ => app.askpass = Some((host, prompt, input, reply, attempt)),
                }
            }
        }
        // settings panel swallows keys until closed
        _ if app.show_settings => match key.code {
            KeyCode::F(2) | KeyCode::Esc => app.show_settings = false,
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.show_settings = false
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.settings_sel = app.settings_sel.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.settings_sel = (app.settings_sel + 1).min(SETTINGS_ROWS - 1)
            }
            KeyCode::Left => change_setting(app, tx, -1),
            KeyCode::Right | KeyCode::Enter => change_setting(app, tx, 1),
            _ => {}
        },
        // help popup swallows all keys except its toggles
        _ if app.show_help => {
            if key.code == KeyCode::Char('?') || key.code == KeyCode::Esc {
                app.show_help = false;
            }
        }
        // the log-line detail overlay swallows keys until closed
        _ if app.show_log_detail => {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                app.show_log_detail = false;
            }
        }
        // filter prompt swallows keys until Enter/Esc — must come before
        // the plain single-key arms or typing q/s/v/... into a filter
        // would trigger those actions instead of entering text
        _ if app.filter_input.is_some() => match key.code {
            KeyCode::Enter => {
                let text = app
                    .filter_input
                    .take()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                match app.filter_target {
                    FilterTarget::Forwards => {
                        app.filter = text;
                        app.list_state.select(if app.active_list_len() == 0 {
                            None
                        } else {
                            Some(0)
                        });
                    }
                    FilterTarget::Log => {
                        app.log_filter = text;
                        app.log_cursor = None;
                        app.log_scroll = 0;
                    }
                }
            }
            KeyCode::Esc => {
                app.filter_input = None;
            }
            KeyCode::Backspace => {
                if let Some(s) = app.filter_input.as_mut() {
                    s.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some(s) = app.filter_input.as_mut() {
                    s.push(c);
                }
            }
            _ => {}
        },
        // add-reverse prompt swallows keys until Enter/Esc
        _ if app.rev_input.is_some() => match key.code {
            KeyCode::Enter => {
                if let Some((host, text)) = app.rev_input.take() {
                    match parse_reverse_spec(&text) {
                        Some((remote, local)) => {
                            if tx
                                .get(&host)
                                .map(|s| {
                                    s.send(Command::AddReverse(host.clone(), remote, local))
                                        .is_ok()
                                })
                                .unwrap_or(false)
                            {
                                app.flash = Some((
                                    format!("+ {host}: reverse :{remote} → local :{local}"),
                                    Color::Green,
                                    Instant::now(),
                                ));
                            }
                        }
                        None => {
                            app.flash = Some((
                                format!("`{text}` is not a remote=local port pair"),
                                Color::Yellow,
                                Instant::now(),
                            ))
                        }
                    }
                }
            }
            KeyCode::Esc => app.rev_input = None,
            KeyCode::Backspace => {
                if let Some((_, s)) = app.rev_input.as_mut() {
                    s.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some((_, s)) = app.rev_input.as_mut() {
                    s.push(c);
                }
            }
            _ => {}
        },
        // add-dynamic prompt (D): [bind:]port, default 1080
        _ if app.dyn_input.is_some() => match key.code {
            KeyCode::Enter => {
                if let Some((host, text)) = app.dyn_input.take() {
                    let spec = if text.trim().is_empty() {
                        "1080".to_string()
                    } else {
                        text
                    };
                    match crate::watcher::parse_dynamic_spec(&spec) {
                        Some((bind, port)) => {
                            if tx
                                .get(&host)
                                .map(|s| {
                                    s.send(Command::AddDynamic(
                                        host.clone(),
                                        format!("{bind}:{port}"),
                                    ))
                                    .is_ok()
                                })
                                .unwrap_or(false)
                            {
                                app.flash = Some((
                                    format!("+ {host}: SOCKS5 on {bind}:{port}"),
                                    Color::Green,
                                    Instant::now(),
                                ));
                            }
                        }
                        None => {
                            app.flash = Some((
                                format!("`{spec}` is not a [bind:]port spec"),
                                Color::Yellow,
                                Instant::now(),
                            ))
                        }
                    }
                }
            }
            KeyCode::Esc => app.dyn_input = None,
            KeyCode::Backspace => {
                if let Some((_, s)) = app.dyn_input.as_mut() {
                    s.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some((_, s)) = app.dyn_input.as_mut() {
                    s.push(c);
                }
            }
            _ => {}
        },
        // command palette swallows keys while open; Enter re-dispatches
        // the chosen command as its key equivalent
        _ if app.palette.is_some() => {
            let (input, sel) = app.palette.take().unwrap_or_default();
            let matches = palette_matches(&input);
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    if let Some(&ci) = matches.get(sel.min(matches.len().saturating_sub(1))) {
                        return execute_palette(app, tx, spawn_host, PALETTE_COMMANDS[ci].id);
                    }
                }
                KeyCode::Up => app.palette = Some((input, sel.saturating_sub(1))),
                KeyCode::Down => {
                    app.palette = Some((input, (sel + 1).min(matches.len().saturating_sub(1))));
                }
                KeyCode::Backspace => {
                    let mut input = input;
                    input.pop();
                    app.palette = Some((input, 0));
                }
                KeyCode::Char(c) => {
                    let mut input = input;
                    input.push(c);
                    app.palette = Some((input, 0));
                }
                _ => app.palette = Some((input, sel)),
            }
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.palette = Some((String::new(), 0));
        }
        KeyCode::Char(':') => {
            app.palette = Some((String::new(), 0));
        }
        KeyCode::Char('q') => {
            // cancel any pending prompts so ssh fails fast
            if let Some((_, _, _, reply, _)) = app.askpass.take() {
                let _ = reply.send(None);
            }
            for (_, _, _, reply, _) in app.askpass_queue.drain(..) {
                let _ = reply.send(None);
            }
            return true;
        }
        KeyCode::F(2) => app.show_settings = true,
        KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.show_settings = true;
        }
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Char('s') => app.show_hosts = !app.show_hosts,
        KeyCode::Char('S') => app.sort = app.sort.next(),
        KeyCode::Char('/') if !app.show_hosts => {
            app.filter_target = if app.focus == Focus::Log {
                FilterTarget::Log
            } else {
                FilterTarget::Forwards
            };
            app.filter_input = Some(String::new());
        }
        KeyCode::Char('f') if !app.show_hosts => {
            // quick re-open with the current filter for editing
            app.filter_target = if app.focus == Focus::Log {
                FilterTarget::Log
            } else {
                FilterTarget::Forwards
            };
            app.filter_input = Some(
                match app.filter_target {
                    FilterTarget::Forwards => app.filter.clone(),
                    FilterTarget::Log => app.log_filter.clone(),
                }
                .unwrap_or_default(),
            );
        }
        KeyCode::Enter if app.show_hosts => {
            if let Some(i) = app.list_state.selected() {
                if let Some(h) = app.ssh_hosts.get(i) {
                    let alias = h.alias.clone();
                    if tx.contains_key(&alias) {
                        // already watched → disconnect (asks about forwards)
                        app.confirm_stop = Some(alias);
                    } else {
                        match spawn_host(alias.clone()) {
                            Some(sender) => {
                                tx.insert(alias.clone(), sender);
                                app.flash = Some((
                                    format!("+ watching {alias}"),
                                    Color::Green,
                                    Instant::now(),
                                ));
                            }
                            None => app.log.push((
                                Level::Warn,
                                super::app::fmt_time(),
                                format!("could not start watcher for {alias}"),
                            )),
                        }
                    }
                }
            }
        }
        KeyCode::Enter if app.focus == Focus::Log && app.log_cursor.is_some() => {
            app.show_log_detail = true;
        }
        KeyCode::Char('[') => {
            let cur = effective_log_height(app);
            if cur > 3 {
                app.log_height_override = Some(cur - 1);
            }
        }
        KeyCode::Char(']') => {
            let cur = effective_log_height(app);
            let max = app.term_height.saturating_sub(8).max(3);
            if cur < max {
                app.log_height_override = Some(cur + 1);
            }
        }
        KeyCode::Esc => {
            if app.filter.is_some() || app.log_filter.is_some() || app.filter_input.is_some() {
                app.filter = None;
                app.log_filter = None;
                app.filter_input = None;
            } else {
                app.log_height_override = None;
                app.log_cursor = None;
                app.confirm_drop = None;
                app.confirm_stop = None;
                app.show_help = false;
            }
        }
        _ if app.confirm_stop.is_some() => {
            // y = drop forwards and disconnect; n/Enter = disconnect and
            // keep them; anything else cancels
            match key.code {
                KeyCode::Char('y') => stop_host(app, tx, true),
                KeyCode::Char('n') | KeyCode::Enter => stop_host(app, tx, false),
                _ => app.confirm_stop = None,
            }
        }
        _ if app.confirm_drop.is_some() => {
            if key.code == KeyCode::Char('y') {
                if let Some((host, port, reverse)) = app.confirm_drop.take() {
                    let dynamic = app
                        .entries
                        .iter()
                        .any(|e| e.host == host && e.fwd.port == port && e.fwd.dynamic);
                    let cmd = if reverse {
                        Command::DropReverse(host.clone(), port)
                    } else if dynamic {
                        Command::DropDynamic(host.clone(), port)
                    } else {
                        Command::Drop(host.clone(), port)
                    };
                    if tx.get(&host).map(|s| s.send(cmd).is_ok()).unwrap_or(false) {
                        app.pending.insert((host, port));
                    }
                }
            } else {
                app.confirm_drop = None;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.focus == Focus::Hosts {
                let n = app.hosts_list().len();
                let cur = app.hosts_state.selected().unwrap_or(0);
                app.select_host_rail((cur + 1).min(n));
            } else if app.focus == Focus::Log {
                let n = app.visible_log().len();
                if n > 0 {
                    let c = app.log_cursor.unwrap_or(n - 1);
                    app.log_cursor = Some((c + 1).min(n - 1));
                }
            } else {
                let len = app.active_list_len();
                if len > 0 {
                    let i = app
                        .list_state
                        .selected()
                        .map_or(0, |i| (i + 1).min(len - 1));
                    app.list_state.select(Some(i));
                }
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if app.focus == Focus::Hosts {
                let cur = app.hosts_state.selected().unwrap_or(0);
                app.select_host_rail(cur.saturating_sub(1));
            } else if app.focus == Focus::Log {
                let n = app.visible_log().len();
                if n > 0 {
                    let c = app.log_cursor.unwrap_or(n - 1);
                    app.log_cursor = Some(c.saturating_sub(1));
                }
            } else {
                let len = app.active_list_len();
                if len > 0 {
                    let i = app.list_state.selected().map_or(0, |i| i.saturating_sub(1));
                    app.list_state.select(Some(i));
                }
            }
        }
        KeyCode::Char('d') => request_drop(app),
        KeyCode::Char('R') if !app.show_hosts => {
            // add a reverse forward; the host comes from the selected
            // forward, or the only watched host when nothing is selected
            let host = app.selected_entry().map(|e| e.host.clone()).or_else(|| {
                if app.masters.len() == 1 {
                    app.masters.keys().next().cloned()
                } else {
                    None
                }
            });
            match host {
                Some(h) => app.rev_input = Some((h, String::new())),
                None => {
                    app.flash = Some((
                        "select a forward first — which host gets the -R?".into(),
                        MUTED,
                        Instant::now(),
                    ))
                }
            }
        }
        KeyCode::Char('D') if !app.show_hosts => {
            let host = app
                .host_filter
                .clone()
                .or_else(|| app.selected_entry().map(|e| e.host.clone()))
                .or_else(|| {
                    if app.masters.len() == 1 {
                        app.masters.keys().next().cloned()
                    } else {
                        None
                    }
                });
            match host {
                Some(h) => app.dyn_input = Some((h, String::new())),
                None => {
                    app.flash = Some((
                        "select a host first — which host gets the SOCKS proxy?".into(),
                        MUTED,
                        Instant::now(),
                    ))
                }
            }
        }
        KeyCode::Char('c') | KeyCode::Char('y') => {
            if app.focus == Focus::Log {
                let text = app
                    .log_cursor
                    .and_then(|c| app.visible_log().get(c).map(|&i| app.log[i].2.clone()));
                if let Some(text) = text {
                    match crate::clipboard::copy_to_clipboard(&text) {
                        Ok(()) => app.log.push((
                            Level::Info,
                            super::app::fmt_time(),
                            "copied log line to clipboard".into(),
                        )),
                        Err(e) => app.log.push((
                            Level::Warn,
                            super::app::fmt_time(),
                            format!("clipboard: {e}"),
                        )),
                    }
                }
            } else if let Some(e) = app.selected_entry() {
                let cmd = e.fwd.ssh_command(&e.host);
                match crate::clipboard::copy_to_clipboard(&cmd) {
                    Ok(()) => app.log.push((
                        Level::Info,
                        super::app::fmt_time(),
                        format!("copied to clipboard: {cmd}"),
                    )),
                    Err(e) => app.log.push((
                        Level::Warn,
                        super::app::fmt_time(),
                        format!("clipboard: {e}"),
                    )),
                }
            }
        }
        KeyCode::Char('o') => {
            if let Some(e) = app.selected_entry() {
                let url = format!("http://localhost:{}", e.fwd.local_port());
                match open_in_browser(&url) {
                    Ok(()) => app.log.push((
                        Level::Info,
                        super::app::fmt_time(),
                        format!("opened {url} in browser"),
                    )),
                    Err(e) => app.log.push((
                        Level::Warn,
                        super::app::fmt_time(),
                        format!("open browser: {e}"),
                    )),
                }
            }
        }
        KeyCode::Char('a') => {
            if let Some(e) = app.selected_entry() {
                if e.fwd.conflict {
                    let (host, port) = (e.host.clone(), e.fwd.port);
                    if tx
                        .get(&host)
                        .map(|s| s.send(Command::RetryAlt(host.clone(), port)).is_ok())
                        .unwrap_or(false)
                    {
                        app.pending.insert((host, port));
                    }
                } else {
                    app.flash = Some((
                        "no port conflict on the selected forward".into(),
                        MUTED,
                        Instant::now(),
                    ));
                }
            }
        }
        KeyCode::Char('x') => {
            if let Some(host) = app.selected_entry().map(|e| e.host.clone()) {
                if tx.contains_key(&host) {
                    app.confirm_stop = Some(host);
                }
            }
        }
        KeyCode::Char('m') => {
            if let Some(host) = app.selected_entry().map(|e| e.host.clone()) {
                if tx
                    .get(&host)
                    .map(|s| s.send(Command::RestartMaster(host.clone())).is_ok())
                    .unwrap_or(false)
                {
                    app.pending_master.insert(host);
                }
            }
        }
        KeyCode::Char('p') => {
            if let Some(host) = app.selected_entry().map(|e| e.host.clone()) {
                let paused = app.paused.entry(host.clone()).or_insert(false);
                *paused = !*paused;
                let _ = tx.get(&host).map(|s| s.send(Command::TogglePause(host)));
            }
        }
        KeyCode::Tab | KeyCode::BackTab => {
            let wide = app.term_width >= 110;
            app.focus = match app.focus {
                Focus::Forwards if wide => Focus::Hosts,
                Focus::Forwards => Focus::Log,
                Focus::Hosts => Focus::Log,
                Focus::Log => Focus::Forwards,
            };
            if !app.log_visible() && app.focus == Focus::Log {
                app.focus = Focus::Forwards;
            }
            if app.focus != Focus::Log {
                app.log_cursor = None;
            }
        }
        KeyCode::Char('I') => {
            app.icons = !app.icons;
            app.flash = Some((
                format!("process icons {}", if app.icons { "on" } else { "off" }),
                MUTED,
                Instant::now(),
            ));
        }
        KeyCode::Char('i') if !app.show_hosts => {
            app.inspect_overlay = !app.inspect_overlay;
        }
        KeyCode::Char('+') | KeyCode::Char('=') => {
            app.log_level = match app.log_level {
                Level::Debug => Level::Debug,
                Level::Info => Level::Debug,
                Level::Warn => Level::Info,
            };
        }
        KeyCode::Char('-') => {
            app.log_level = match app.log_level {
                Level::Debug => Level::Info,
                Level::Info => Level::Warn,
                Level::Warn => Level::Warn,
            };
        }
        KeyCode::PageUp => {
            app.log_scroll = app.log_scroll.saturating_add(5);
        }
        KeyCode::PageDown => {
            app.log_scroll = app.log_scroll.saturating_sub(5);
        }
        KeyCode::Char('g') => {
            app.log_scroll = u16::MAX / 2;
            if app.focus == Focus::Log {
                app.log_cursor = Some(0);
            }
        }
        KeyCode::Char('G') => {
            app.log_scroll = 0;
            app.log_cursor = None; // back to following the tail
        }
        _ => {}
    }
    false
}

/// run a palette command by re-dispatching its key equivalent, so every
/// guard, prompt and pending-state path behaves exactly like the keypress;
/// returns true when the command was quit
fn execute_palette(
    app: &mut App,
    tx: &mut BTreeMap<String, Sender<Command>>,
    spawn_host: &mut impl FnMut(String) -> Option<Sender<Command>>,
    id: PaletteId,
) -> bool {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let code = match id {
        PaletteId::Quit => KeyCode::Char('q'),
        PaletteId::HostBrowser => KeyCode::Char('s'),
        PaletteId::DropForward => KeyCode::Char('d'),
        PaletteId::AddReverse => KeyCode::Char('R'),
        PaletteId::DisconnectHost => KeyCode::Char('x'),
        PaletteId::RetryAlt => KeyCode::Char('a'),
        PaletteId::RestartMaster => KeyCode::Char('m'),
        PaletteId::PauseHost => KeyCode::Char('p'),
        PaletteId::CopyCommand => KeyCode::Char('c'),
        PaletteId::OpenBrowser => KeyCode::Char('o'),
        PaletteId::AddDynamic => KeyCode::Char('D'),
        PaletteId::ToggleIcons => KeyCode::Char('I'),
        PaletteId::ToggleFocus => KeyCode::Tab,
        PaletteId::FilterForwards => KeyCode::Char('/'),
        PaletteId::FilterLog => {
            if app.log_visible() {
                app.focus = Focus::Log;
            }
            KeyCode::Char('/')
        }
        PaletteId::SortNext => KeyCode::Char('S'),
        PaletteId::VerbosityUp => KeyCode::Char('+'),
        PaletteId::VerbosityDown => KeyCode::Char('-'),
        PaletteId::Help => KeyCode::Char('?'),
        PaletteId::Settings => KeyCode::F(2),
    };
    handle_key(app, press(code), tx, spawn_host)
}

/// disconnect a host after the confirm prompt: send Stop (the watcher
/// exits after handling it), drop the command channel, and scrub all
/// per-host TUI state
fn stop_host(app: &mut App, tx: &mut BTreeMap<String, Sender<Command>>, drop_forwards: bool) {
    let Some(host) = app.confirm_stop.take() else {
        return;
    };
    if let Some(sender) = tx.remove(&host) {
        let _ = sender.send(Command::Stop(host.clone(), drop_forwards));
        // sender dropped here → the watcher's channel disconnects and its
        // loop returns even if the Stop send raced a dead receiver
    }
    app.masters.remove(&host);
    app.paused.remove(&host);
    app.polls.remove(&host);
    app.prev_ports.remove(&host);
    app.contexts.remove(&host);
    app.entries.retain(|e| e.host != host);
    app.pending.retain(|(h, _)| h != &host);
    app.pending_master.remove(&host);
    app.rates.retain(|(h, _), _| h != &host);
    let n = app.active_list_len();
    match app.list_state.selected() {
        Some(i) if i >= n => app
            .list_state
            .select(if n == 0 { None } else { Some(n - 1) }),
        None if n > 0 => app.list_state.select(Some(0)),
        _ => {}
    }
    app.flash = Some((format!("− disconnected {host}"), MUTED, Instant::now()));
}

/// apply a ←/→ (or Enter) change to the selected settings row
fn change_setting(app: &mut App, tx: &BTreeMap<String, Sender<Command>>, dir: i8) {
    match app.settings_sel {
        0 => {
            app.icons = !app.icons;
            app.flash = Some((
                format!("process icons {}", if app.icons { "on" } else { "off" }),
                MUTED,
                Instant::now(),
            ));
        }
        1 => {
            app.log_level = if dir > 0 {
                app.log_level.next()
            } else {
                app.log_level.prev()
            };
        }
        2 => {
            app.notify = !app.notify;
            for ch in tx.values() {
                let _ = ch.send(Command::SetNotify(app.notify));
            }
            app.flash = Some((
                format!("notifications {}", if app.notify { "on" } else { "off" }),
                MUTED,
                Instant::now(),
            ));
        }
        _ => {
            // pause/resume every watched host deterministically: send a
            // TogglePause only to hosts whose state should flip
            let all_paused = !app.masters.is_empty()
                && app
                    .masters
                    .keys()
                    .all(|h| app.paused.get(h).copied().unwrap_or(false));
            for (host, ch) in tx {
                let paused = app.paused.get(host).copied().unwrap_or(false);
                if paused == all_paused {
                    let _ = ch.send(Command::TogglePause(host.clone()));
                }
            }
            app.flash = Some((
                if all_paused {
                    "resuming all hosts".into()
                } else {
                    "pausing all hosts".into()
                },
                MUTED,
                Instant::now(),
            ));
        }
    }
}

/// Open a URL in the desktop browser. Tries xdg-open (Linux),
/// open (macOS), then wslview (WSL). Best-effort.
fn open_in_browser(url: &str) -> Result<(), String> {
    for cmd in ["xdg-open", "open", "wslview"] {
        let result = std::process::Command::new(cmd)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match result {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{cmd}: {e}")),
        }
    }
    Err("no browser opener found (tried xdg-open, open, wslview)".into())
}

#[cfg(test)]
mod tests {
    use super::super::app::{test_app, test_entry, Focus};
    use super::*;
    use crate::watcher::Health;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// run one key press against a fresh command map; returns (quit, sent commands)
    fn key(app: &mut App, code: KeyCode) -> (bool, Vec<Command>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), tx);
        let quit = handle_key(app, press(code), &mut map, &mut |_| None);
        (quit, rx.try_iter().collect())
    }

    #[test]
    fn q_quits_when_no_popup_is_open() {
        let mut app = test_app();
        let (quit, _) = key(&mut app, KeyCode::Char('q'));
        assert!(quit);
    }

    #[test]
    fn q_is_swallowed_by_the_askpass_popup() {
        // the popup arm comes first: while it is open every key (including
        // q) edits the prompt input instead of quitting
        let mut app = test_app();
        let (reply_tx, _reply_rx) = std::sync::mpsc::channel();
        app.askpass = Some(("h".into(), "pw?".into(), String::new(), reply_tx, 1));
        let (quit, _) = key(&mut app, KeyCode::Char('q'));
        assert!(!quit);
        assert_eq!(app.askpass.as_ref().map(|r| r.2.as_str()), Some("q"));
    }

    #[test]
    fn non_press_events_are_ignored() {
        let mut app = test_app();
        let mut key_ev = press(KeyCode::Char('q'));
        key_ev.kind = KeyEventKind::Release;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), tx);
        assert!(!handle_key(&mut app, key_ev, &mut map, &mut |_| None));
    }

    #[test]
    fn tab_toggles_focus_only_while_the_log_is_visible() {
        let mut app = test_app();
        app.term_width = 100;
        app.term_height = 30;
        assert_eq!(app.focus, Focus::Forwards);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Log);
        key(&mut app, KeyCode::BackTab);
        assert_eq!(app.focus, Focus::Forwards);
        // a tiny terminal hides the log → Tab falls back to the list
        app.term_height = 10;
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Forwards);
        // on a wide terminal the host rail joins the focus cycle
        app.term_height = 30;
        app.term_width = 120;
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Hosts);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Log);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Forwards);
    }

    #[test]
    fn jk_moves_the_log_cursor_when_the_log_is_focused() {
        let mut app = test_app();
        app.term_width = 100;
        app.term_height = 30;
        for i in 0..3 {
            app.log.push((Level::Info, "t".into(), format!("line {i}")));
        }
        app.entries = vec![test_entry("a", 80)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Tab); // focus log
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(app.log_cursor, Some(2)); // starts at the tail
        key(&mut app, KeyCode::Char('k'));
        key(&mut app, KeyCode::Char('k'));
        assert_eq!(app.log_cursor, Some(0));
        key(&mut app, KeyCode::Char('k'));
        assert_eq!(app.log_cursor, Some(0)); // clamped
                                             // the forwards selection is untouched while the log is focused
        assert_eq!(app.list_state.selected(), Some(0));
        key(&mut app, KeyCode::Char('g'));
        assert_eq!(app.log_cursor, Some(0));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('G'));
        assert_eq!(app.log_cursor, None); // G re-follows the tail
    }

    #[test]
    fn enter_opens_log_detail_and_the_overlay_swallows_keys() {
        let mut app = test_app();
        app.term_width = 100;
        app.term_height = 30;
        app.log.push((Level::Warn, "t".into(), "boom".into()));
        app.focus = Focus::Log;
        app.log_cursor = Some(0);
        let (quit, _) = key(&mut app, KeyCode::Enter);
        assert!(!quit);
        assert!(app.show_log_detail);
        // q closes the overlay instead of quitting
        let (quit, _) = key(&mut app, KeyCode::Char('q'));
        assert!(!quit);
        assert!(!app.show_log_detail);
    }

    #[test]
    fn slash_filters_the_log_when_the_log_is_focused() {
        let mut app = test_app();
        app.term_width = 100;
        app.term_height = 30;
        app.focus = Focus::Log;
        key(&mut app, KeyCode::Char('/'));
        for c in ['e', 'r', 'r'] {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.log_filter.as_deref(), Some("err"));
        assert_eq!(app.filter, None); // the forwards filter is untouched
                                      // Esc clears it again
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.log_filter, None);
    }

    #[test]
    fn verbosity_keys_step_and_saturate() {
        let mut app = test_app();
        assert_eq!(app.log_level, Level::Info);
        key(&mut app, KeyCode::Char('+'));
        assert_eq!(app.log_level, Level::Debug);
        key(&mut app, KeyCode::Char('+'));
        assert_eq!(app.log_level, Level::Debug); // saturated
        key(&mut app, KeyCode::Char('-'));
        assert_eq!(app.log_level, Level::Info);
        key(&mut app, KeyCode::Char('-'));
        assert_eq!(app.log_level, Level::Warn);
        key(&mut app, KeyCode::Char('-'));
        assert_eq!(app.log_level, Level::Warn); // saturated
    }

    #[test]
    fn log_scroll_keys() {
        let mut app = test_app();
        key(&mut app, KeyCode::PageUp);
        assert_eq!(app.log_scroll, 5);
        key(&mut app, KeyCode::PageUp);
        assert_eq!(app.log_scroll, 10);
        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.log_scroll, 5);
        key(&mut app, KeyCode::Char('G'));
        assert_eq!(app.log_scroll, 0);
        key(&mut app, KeyCode::PageDown); // saturates at 0
        assert_eq!(app.log_scroll, 0);
        key(&mut app, KeyCode::Char('g'));
        assert_eq!(app.log_scroll, u16::MAX / 2);
    }

    #[test]
    fn jk_selection_clamps_to_list_bounds() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("a", 443)];
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(app.list_state.selected(), Some(0));
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(app.list_state.selected(), Some(1));
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(app.list_state.selected(), Some(1)); // clamped
        key(&mut app, KeyCode::Char('k'));
        assert_eq!(app.list_state.selected(), Some(0));
        key(&mut app, KeyCode::Char('k'));
        assert_eq!(app.list_state.selected(), Some(0)); // clamped
    }

    #[test]
    fn d_asks_confirmation_and_y_sends_drop() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        let (quit, sent) = key(&mut app, KeyCode::Char('d'));
        assert!(!quit);
        assert_eq!(app.confirm_drop, Some(("a".into(), 8080, false)));
        assert!(sent.is_empty()); // nothing sent before confirmation
        let (_, sent) = key(&mut app, KeyCode::Char('y'));
        assert!(matches!(sent.as_slice(), [Command::Drop(h, 8080)] if h == "a"));
        assert!(app.confirm_drop.is_none());
    }

    #[test]
    fn drop_confirmation_cancels_on_any_other_key() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('d'));
        let (_, sent) = key(&mut app, KeyCode::Char('n'));
        assert!(sent.is_empty());
        assert!(app.confirm_drop.is_none());
    }

    #[test]
    fn d_on_external_reverse_forward_flashes_instead_of_confirming() {
        let mut app = test_app();
        let mut e = test_entry("a", 8080);
        e.fwd.reverse = true;
        e.fwd.owned = false; // external, display-only
        app.entries = vec![e];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('d'));
        assert!(app.confirm_drop.is_none());
        assert!(app.flash.is_some());
    }

    #[test]
    fn d_on_owned_reverse_forward_confirms_and_sends_drop_reverse() {
        let mut app = test_app();
        let mut e = test_entry("a", 9090);
        e.fwd.reverse = true; // wicket-owned (test_entry default)
        app.entries = vec![e];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('d'));
        assert_eq!(app.confirm_drop, Some(("a".into(), 9090, true)));
        let (_, sent) = key(&mut app, KeyCode::Char('y'));
        assert!(matches!(sent.as_slice(), [Command::DropReverse(h, 9090)] if h == "a"));
        assert!(app.pending.contains(&("a".to_string(), 9090)));
    }

    #[test]
    fn capital_r_prompts_for_a_reverse_spec_and_enter_sends_it() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('R'));
        assert_eq!(app.rev_input.as_ref().map(|(h, _)| h.as_str()), Some("a"));
        for c in ['9', '0', '9', '0', '=', '3', '0', '0', '0'] {
            key(&mut app, KeyCode::Char(c));
        }
        let (quit, sent) = key(&mut app, KeyCode::Enter);
        assert!(!quit);
        assert!(app.rev_input.is_none());
        assert!(
            matches!(sent.as_slice(), [Command::AddReverse(h, 9090, 3000)] if h == "a"),
            "sent: {sent:?}"
        );
    }

    #[test]
    fn reverse_prompt_esc_cancels_and_garbage_flashes() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('R'));
        key(&mut app, KeyCode::Char('x'));
        key(&mut app, KeyCode::Esc);
        assert!(app.rev_input.is_none());
        // garbage input closes the prompt with a flash, sends nothing
        key(&mut app, KeyCode::Char('R'));
        for c in ['b', 'o', 'g', 'u', 's'] {
            key(&mut app, KeyCode::Char(c));
        }
        let (_, sent) = key(&mut app, KeyCode::Enter);
        assert!(sent.is_empty());
        assert!(app.rev_input.is_none());
        assert!(app.flash.is_some());
    }

    #[test]
    fn capital_r_without_selection_uses_the_only_watched_host() {
        let mut app = test_app();
        app.masters.insert("solo".into(), Health::Up);
        key(&mut app, KeyCode::Char('R'));
        assert_eq!(
            app.rev_input.as_ref().map(|(h, _)| h.as_str()),
            Some("solo")
        );
        // two hosts and no selection → ambiguous, flash instead
        let mut app = test_app();
        app.masters.insert("a".into(), Health::Up);
        app.masters.insert("b".into(), Health::Up);
        key(&mut app, KeyCode::Char('R'));
        assert!(app.rev_input.is_none());
        assert!(app.flash.is_some());
    }

    #[test]
    fn capital_d_prompts_for_a_dynamic_spec_and_sends_it() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 3000)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('D'));
        let (host, _) = app.dyn_input.clone().expect("prompt opened");
        assert_eq!(host, "a");
        app.dyn_input.as_mut().unwrap().1 = "127.0.0.1:1081".into();
        let (_, cmds) = key(&mut app, KeyCode::Enter);
        assert!(app.dyn_input.is_none());
        assert!(matches!(
            cmds.as_slice(),
            [Command::AddDynamic(h, s)] if h == "a" && s == "127.0.0.1:1081"
        ));
        // empty input defaults to 1080, garbage flashes without sending
        key(&mut app, KeyCode::Char('D'));
        let (_, cmds) = key(&mut app, KeyCode::Enter);
        assert!(matches!(
            cmds.as_slice(),
            [Command::AddDynamic(_, s)] if s == "127.0.0.1:1080"
        ));
        key(&mut app, KeyCode::Char('D'));
        app.dyn_input.as_mut().unwrap().1 = "nope".into();
        let (_, cmds) = key(&mut app, KeyCode::Enter);
        assert!(cmds.is_empty());
        assert!(app.flash.is_some());
    }

    #[test]
    fn drop_on_a_dynamic_forward_sends_drop_dynamic() {
        let mut app = test_app();
        let mut e = test_entry("a", 1080);
        e.fwd.dynamic = true;
        app.entries = vec![e];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('d'));
        assert!(app.confirm_drop.is_some());
        let (_, cmds) = key(&mut app, KeyCode::Char('y'));
        assert!(matches!(
            cmds.as_slice(),
            [Command::DropDynamic(h, 1080)] if h == "a"
        ));
    }

    #[test]
    fn parse_reverse_spec_variants() {
        assert_eq!(super::parse_reverse_spec("9090=3000"), Some((9090, 3000)));
        assert_eq!(super::parse_reverse_spec("9090:3000"), Some((9090, 3000)));
        assert_eq!(
            super::parse_reverse_spec(" 9090 = 3000 "),
            Some((9090, 3000))
        );
        assert_eq!(super::parse_reverse_spec("9090"), Some((9090, 9090)));
        assert_eq!(super::parse_reverse_spec(""), None);
        assert_eq!(super::parse_reverse_spec("abc"), None);
        assert_eq!(super::parse_reverse_spec("9090="), None);
        assert_eq!(super::parse_reverse_spec("=3000"), None);
        assert_eq!(super::parse_reverse_spec("70000=1"), None);
    }

    #[test]
    fn p_toggles_pause_and_sends_command() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80)];
        app.list_state.select(Some(0));
        let (_, sent) = key(&mut app, KeyCode::Char('p'));
        assert_eq!(app.paused.get("a"), Some(&true));
        assert!(matches!(sent.as_slice(), [Command::TogglePause(h)] if h == "a"));
        let (_, _) = key(&mut app, KeyCode::Char('p'));
        assert_eq!(app.paused.get("a"), Some(&false));
    }

    #[test]
    fn a_retries_conflicted_forward_on_alt_port() {
        let mut app = test_app();
        let mut e = test_entry("a", 8080);
        e.fwd.conflict = true;
        e.fwd.error = Some("local port already in use".into());
        app.entries = vec![e];
        app.list_state.select(Some(0));
        let (_, sent) = key(&mut app, KeyCode::Char('a'));
        assert!(matches!(sent.as_slice(), [Command::RetryAlt(h, 8080)] if h == "a"));
    }

    #[test]
    fn a_without_conflict_flashes_and_sends_nothing() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80)];
        app.list_state.select(Some(0));
        let (_, sent) = key(&mut app, KeyCode::Char('a'));
        assert!(sent.is_empty());
        assert!(app.flash.is_some());
    }

    #[test]
    fn drop_and_restart_mark_pending_until_confirmed() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.masters.insert("a".into(), Health::Up);
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Char('y'));
        assert!(app.pending.contains(&("a".to_string(), 8080)));
        key(&mut app, KeyCode::Char('m'));
        assert!(app.pending_master.contains("a"));
        // confirmations arrive as events and clear the pending state
        super::super::app::handle_event(
            &mut app,
            crate::watcher::Event::Snapshot("a".into(), vec![]),
            &mut None,
        );
        assert!(app.pending.is_empty());
        super::super::app::handle_event(
            &mut app,
            crate::watcher::Event::Master("a".into(), Health::Up),
            &mut None,
        );
        assert!(app.pending_master.is_empty());
    }

    #[test]
    fn m_sends_restart_master_for_selected_host() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80)];
        app.list_state.select(Some(0));
        let (_, sent) = key(&mut app, KeyCode::Char('m'));
        assert!(matches!(sent.as_slice(), [Command::RestartMaster(h)] if h == "a"));
    }

    #[test]
    fn filter_prompt_editing_and_apply() {
        let mut app = test_app();
        app.entries = vec![test_entry("web", 80), test_entry("db", 5432)];
        key(&mut app, KeyCode::Char('/'));
        assert_eq!(app.filter_input.as_deref(), Some(""));
        for c in ['d', 'b'] {
            key(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.filter_input.as_deref(), Some("db"));
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.filter_input.as_deref(), Some("d"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.filter.as_deref(), Some("d"));
        assert_eq!(app.filter_input, None);
        assert_eq!(app.list_state.selected(), Some(0));
        // Esc clears the active filter before touching anything else
        app.log_height_override = Some(5);
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.filter, None);
        assert_eq!(app.log_height_override, Some(5));
        // with no filter, Esc resets the panel size
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.log_height_override, None);
    }

    #[test]
    fn empty_filter_input_applies_as_no_filter() {
        let mut app = test_app();
        key(&mut app, KeyCode::Char('/'));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.filter, None);
    }

    #[test]
    fn bracket_keys_resize_log_panel_within_bounds() {
        let mut app = test_app();
        app.term_height = 24;
        key(&mut app, KeyCode::Char(']'));
        assert_eq!(app.log_height_override, Some(9));
        key(&mut app, KeyCode::Char('['));
        key(&mut app, KeyCode::Char('['));
        assert_eq!(app.log_height_override, Some(7));
        // lower bound: never below 3
        for _ in 0..10 {
            key(&mut app, KeyCode::Char('['));
        }
        assert_eq!(app.log_height_override, Some(3));
        // upper bound: term_height - 8 = 16
        for _ in 0..30 {
            key(&mut app, KeyCode::Char(']'));
        }
        assert_eq!(app.log_height_override, Some(16));
    }

    #[test]
    fn help_popup_swallows_keys_until_closed() {
        let mut app = test_app();
        key(&mut app, KeyCode::Char('?'));
        assert!(app.show_help);
        key(&mut app, KeyCode::Char('q')); // swallowed, does not quit
        assert!(app.show_help);
        key(&mut app, KeyCode::Esc);
        assert!(!app.show_help);
    }

    #[test]
    fn settings_panel_navigation_and_close() {
        let mut app = test_app();
        key(&mut app, KeyCode::F(2));
        assert!(app.show_settings);
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(app.settings_sel, 2);
        for _ in 0..10 {
            key(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(app.settings_sel, SETTINGS_ROWS - 1); // clamped
        key(&mut app, KeyCode::Esc);
        assert!(!app.show_settings);
    }

    #[test]
    fn settings_icons_row_toggles_icons() {
        let mut app = test_app();
        app.show_settings = true;
        app.settings_sel = 0;
        key(&mut app, KeyCode::Right);
        assert!(app.icons);
        key(&mut app, KeyCode::Left);
        assert!(!app.icons);
    }

    #[test]
    fn settings_notify_row_broadcasts_to_all_watchers() {
        let mut app = test_app();
        app.show_settings = true;
        app.settings_sel = 2;
        let (tx_a, rx_a) = std::sync::mpsc::channel();
        let (tx_b, rx_b) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), tx_a);
        map.insert("b".to_string(), tx_b);
        handle_key(&mut app, press(KeyCode::Right), &mut map, &mut |_| None);
        assert!(app.notify);
        assert!(matches!(rx_a.try_recv(), Ok(Command::SetNotify(true))));
        assert!(matches!(rx_b.try_recv(), Ok(Command::SetNotify(true))));
    }

    #[test]
    fn settings_pause_all_only_flips_hosts_that_need_it() {
        let mut app = test_app();
        app.show_settings = true;
        app.settings_sel = 3;
        app.masters.insert("a".into(), Health::Up);
        app.masters.insert("b".into(), Health::Up);
        app.paused.insert("a".into(), true); // a already paused, b not
        let (tx_a, rx_a) = std::sync::mpsc::channel();
        let (tx_b, rx_b) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), tx_a);
        map.insert("b".to_string(), tx_b);
        handle_key(&mut app, press(KeyCode::Right), &mut map, &mut |_| None);
        assert!(rx_a.try_recv().is_err()); // a stays as-is
        assert!(matches!(rx_b.try_recv(), Ok(Command::TogglePause(_)))); // b flips
    }

    #[test]
    fn mouse_click_selects_list_row() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("a", 443)];
        app.list_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, click(3)); // row 3 - border = index 2 → out of range
        assert_eq!(app.list_state.selected(), None);
        handle_mouse(&mut app, click(2)); // index 1
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn double_click_on_row_asks_to_drop() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("a", 443)];
        app.list_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        let click = |app: &mut App, row| {
            handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 5,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        click(&mut app, 2); // single click: select only
        assert_eq!(app.list_state.selected(), Some(1));
        assert!(app.confirm_drop.is_none());
        click(&mut app, 2); // quick second click on the same row
        assert_eq!(app.confirm_drop, Some(("a".into(), 443, false)));
        // a third click must not chain into another prompt
        app.confirm_drop = None;
        click(&mut app, 2);
        assert!(app.confirm_drop.is_none());
    }

    #[test]
    fn slow_second_click_is_not_a_double_click() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80)];
        app.list_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        app.last_click = Some((0, Instant::now() - DOUBLE_CLICK * 2));
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(app.confirm_drop.is_none());
        assert!(app.last_click.is_some()); // re-armed as a fresh single click
    }

    #[test]
    fn double_click_in_host_browser_does_not_drop() {
        let mut app = test_app();
        app.show_hosts = true;
        app.ssh_hosts = vec![crate::sshconfig::HostEntry {
            alias: "dev".into(),
            hostname: None,
            user: None,
            port: None,
            control_master: None,
            control_path: None,
            control_persist: None,
        }];
        app.list_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        for _ in 0..2 {
            handle_mouse(
                &mut app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 5,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                },
            );
        }
        assert!(app.confirm_drop.is_none());
    }

    fn host_entry(alias: &str) -> crate::sshconfig::HostEntry {
        crate::sshconfig::HostEntry {
            alias: alias.into(),
            hostname: None,
            user: None,
            port: None,
            control_master: None,
            control_path: None,
            control_persist: None,
        }
    }

    #[test]
    fn x_disconnects_the_selected_forwards_host_from_the_main_screen() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.masters.insert("a".into(), Health::Up);
        app.list_state.select(Some(0));
        let (_, sent) = key(&mut app, KeyCode::Char('x'));
        assert_eq!(app.confirm_stop.as_deref(), Some("a"));
        assert!(sent.is_empty()); // prompt first, nothing sent yet
        let (_, sent) = key(&mut app, KeyCode::Char('n'));
        assert!(matches!(sent.as_slice(), [Command::Stop(h, false)] if h == "a"));
        // unknown host (no watcher) → no prompt
        let mut app = test_app();
        app.entries = vec![test_entry("ghost", 80)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('x'));
        assert!(app.confirm_stop.is_none());
    }

    #[test]
    fn enter_on_watched_host_prompts_disconnect_and_y_drops_forwards() {
        let mut app = test_app();
        app.show_hosts = true;
        app.ssh_hosts = vec![host_entry("a")];
        app.masters.insert("a".into(), Health::Up);
        app.polls.insert("a".into(), 5);
        app.entries = vec![test_entry("a", 80)];
        app.list_state.select(Some(0));
        let (_, sent) = key(&mut app, KeyCode::Enter);
        assert_eq!(app.confirm_stop.as_deref(), Some("a"));
        assert!(sent.is_empty()); // nothing until the prompt is answered
        let (_, sent) = key(&mut app, KeyCode::Char('y'));
        assert!(matches!(sent.as_slice(), [Command::Stop(h, true)] if h == "a"));
        assert!(app.confirm_stop.is_none());
        // all per-host state scrubbed
        assert!(!app.masters.contains_key("a"));
        assert!(!app.polls.contains_key("a"));
        assert!(app.entries.is_empty());
    }

    #[test]
    fn disconnect_prompt_n_keeps_forwards_esc_cancels() {
        let mut app = test_app();
        app.show_hosts = true;
        app.ssh_hosts = vec![host_entry("a")];
        app.masters.insert("a".into(), Health::Up);
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Enter);
        let (_, sent) = key(&mut app, KeyCode::Esc);
        assert!(app.confirm_stop.is_none());
        assert!(sent.is_empty());
        assert!(app.masters.contains_key("a")); // still connected
        key(&mut app, KeyCode::Enter);
        let (_, sent) = key(&mut app, KeyCode::Char('n'));
        assert!(matches!(sent.as_slice(), [Command::Stop(h, false)] if h == "a"));
    }

    #[test]
    fn enter_on_unwatched_host_spawns_watcher() {
        let mut app = test_app();
        app.show_hosts = true;
        app.ssh_hosts = vec![host_entry("new")];
        app.list_state.select(Some(0));
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("other".to_string(), tx);
        let spawned = std::cell::Cell::new(false);
        handle_key(&mut app, press(KeyCode::Enter), &mut map, &mut |alias| {
            assert_eq!(alias, "new");
            spawned.set(true);
            let (tx, _rx) = std::sync::mpsc::channel();
            Some(tx)
        });
        assert!(spawned.get());
        assert!(map.contains_key("new"));
        assert!(app.confirm_stop.is_none());
    }

    #[test]
    fn mouse_click_on_host_rail_selects_and_filters() {
        let mut app = test_app();
        app.masters.insert("a".into(), Health::Up);
        app.masters.insert("b".into(), Health::Up);
        app.entries = vec![test_entry("a", 8000), test_entry("b", 9000)];
        app.hosts_area = ratatui::layout::Rect::new(0, 0, 22, 10);
        let click = |app: &mut App, row| {
            handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 2,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        click(&mut app, 2); // row 1 = host "a"
        assert_eq!(app.host_filter.as_deref(), Some("a"));
        assert_eq!(app.visible().len(), 1);
        click(&mut app, 1); // row 0 = all hosts
        assert_eq!(app.host_filter, None);
        assert_eq!(app.visible().len(), 2);
    }

    #[test]
    fn palette_opens_filters_and_executes() {
        let mut app = test_app();
        // Ctrl-K opens; typing filters; Enter re-dispatches the command
        key(&mut app, KeyCode::Char(':'));
        assert!(app.palette.is_some());
        for c in ['i', 'c', 'o', 'n', 's'] {
            key(&mut app, KeyCode::Char(c));
        }
        let (quit, _) = key(&mut app, KeyCode::Enter);
        assert!(!quit);
        assert!(app.palette.is_none());
        assert!(app.icons); // "toggle icons" ran
                            // Ctrl-K also opens; Esc closes without running anything
        let ctrl_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), tx);
        handle_key(&mut app, ctrl_k, &mut map, &mut |_| None);
        assert!(app.palette.is_some());
        key(&mut app, KeyCode::Esc);
        assert!(app.palette.is_none());
    }

    #[test]
    fn palette_quit_command_propagates() {
        let mut app = test_app();
        app.palette = Some(("quit".into(), 0));
        let (quit, _) = key(&mut app, KeyCode::Enter);
        assert!(quit);
    }

    #[test]
    fn filter_prompt_accepts_letters_that_are_also_keybinds() {
        // regression: the filter prompt used to sit AFTER the unguarded
        // single-key arms, so typing "q" quit the app and "s" toggled the
        // host browser instead of entering text
        let mut app = test_app();
        key(&mut app, KeyCode::Char('/'));
        for c in ['q', 's', 'v', 'd'] {
            let (quit, _) = key(&mut app, KeyCode::Char(c));
            assert!(!quit);
        }
        assert_eq!(app.filter_input.as_deref(), Some("qsvd"));
        assert!(!app.show_hosts);
    }

    #[test]
    fn mouse_wheel_scrolls_log_and_list() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("a", 443)];
        app.list_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        app.log_area = ratatui::layout::Rect::new(0, 10, 80, 8);
        let wheel = |kind, row| MouseEvent {
            kind,
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollUp, 12));
        assert_eq!(app.log_scroll, 3);
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollDown, 12));
        assert_eq!(app.log_scroll, 0);
        app.list_state.select(Some(1));
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollUp, 5));
        assert_eq!(app.list_state.selected(), Some(0));
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollDown, 5));
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn mouse_drag_resizes_log_panel() {
        let mut app = test_app();
        app.term_height = 24;
        app.log_area = ratatui::layout::Rect::new(0, 15, 80, 8);
        let ev = |kind, row| MouseEvent {
            kind,
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, ev(MouseEventKind::Down(MouseButton::Left), 15));
        assert!(app.resize_drag);
        assert_eq!(app.log_height_override, Some(7)); // 23-15-1
                                                      // drag follows the cursor even outside the log panel
        handle_mouse(&mut app, ev(MouseEventKind::Drag(MouseButton::Left), 10));
        assert_eq!(app.log_height_override, Some(12));
        handle_mouse(&mut app, ev(MouseEventKind::Up(MouseButton::Left), 10));
        assert!(!app.resize_drag);
    }

    #[test]
    fn askpass_popup_swallows_keys_and_queues() {
        let mut app = test_app();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        app.askpass = Some(("h".into(), "pw?".into(), String::new(), reply_tx, 1));
        key(&mut app, KeyCode::Char('s')); // must not toggle host browser
        assert!(!app.show_hosts);
        key(&mut app, KeyCode::Char('e'));
        key(&mut app, KeyCode::Char('c'));
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.askpass.as_ref().map(|r| r.2.as_str()), Some("se"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(reply_rx.try_recv(), Ok(Some("se".to_string())));
        assert!(app.askpass.is_none());
    }
}
