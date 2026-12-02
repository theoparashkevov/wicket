//! Keyboard and mouse handling: folds crossterm events into `App` state
//! and watcher `Command`s. Returns whether the UI loop should quit.

use super::app::{effective_log_height, in_resize_grab_zone, set_log_height_at, App, MUTED};
use super::render::SETTINGS_ROWS;
use crate::watcher::{Command, Level};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;
use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::time::Instant;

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
    if app.confirm_drop.is_some() {
        if matches!(m.kind, MouseEventKind::Down(_)) {
            app.confirm_drop = None;
        }
        return;
    }
    let in_rect = |r: ratatui::layout::Rect| m.row >= r.y && m.row < r.y + r.height;
    app.mouse = Some((m.column, m.row));
    if matches!(m.kind, MouseEventKind::Up(_)) {
        app.resize_drag = false;
    }
    match m.kind {
        // click to select in whichever list is showing
        MouseEventKind::Down(MouseButton::Left) if in_rect(app.list_area) => {
            let row = (m.row - app.list_area.y - 1) as usize; // border row
            let len = app.active_list_len();
            if row < len {
                app.list_state.select(Some(row));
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
            if let Some((host, prompt, mut input, reply)) = app.askpass.take() {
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
                        app.askpass = Some((host, prompt, input, reply));
                    }
                    KeyCode::Char(c) => {
                        input.push(c);
                        app.askpass = Some((host, prompt, input, reply));
                    }
                    _ => app.askpass = Some((host, prompt, input, reply)),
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
        KeyCode::Char('q') => {
            // cancel any pending prompts so ssh fails fast
            if let Some((_, _, _, reply)) = app.askpass.take() {
                let _ = reply.send(None);
            }
            for (_, _, _, reply) in app.askpass_queue.drain(..) {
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
        KeyCode::Char('/') if !app.show_hosts => app.filter_input = Some(String::new()),
        KeyCode::Char('f') if !app.show_hosts => {
            // quick re-open with the current filter for editing
            app.filter_input = Some(app.filter.clone().unwrap_or_default());
        }
        KeyCode::Enter if app.show_hosts => {
            if let Some(i) = app.list_state.selected() {
                if let Some(h) = app.ssh_hosts.get(i) {
                    let alias = h.alias.clone();
                    if !tx.contains_key(&alias) {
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
                    } else {
                        app.flash =
                            Some((format!("already watching {alias}"), MUTED, Instant::now()));
                    }
                }
            }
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
            if app.filter.is_some() || app.filter_input.is_some() {
                app.filter = None;
                app.filter_input = None;
            } else {
                app.log_height_override = None;
                app.confirm_drop = None;
                app.show_help = false;
            }
        }
        _ if app.confirm_drop.is_some() => {
            if key.code == KeyCode::Char('y') {
                if let Some((host, port)) = app.confirm_drop.take() {
                    let _ = tx
                        .get(&host)
                        .map(|s| s.send(Command::Drop(host.clone(), port)));
                }
            } else {
                app.confirm_drop = None;
            }
        }
        // filter prompt swallows keys until Enter/Esc
        _ if app.filter_input.is_some() => match key.code {
            KeyCode::Enter => {
                app.filter = app
                    .filter_input
                    .take()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                app.list_state.select(if app.active_list_len() == 0 {
                    None
                } else {
                    Some(0)
                });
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
        KeyCode::Down | KeyCode::Char('j') => {
            let len = app.active_list_len();
            if len > 0 {
                let i = app
                    .list_state
                    .selected()
                    .map_or(0, |i| (i + 1).min(len - 1));
                app.list_state.select(Some(i));
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            let len = app.active_list_len();
            if len > 0 {
                let i = app.list_state.selected().map_or(0, |i| i.saturating_sub(1));
                app.list_state.select(Some(i));
            }
        }
        KeyCode::Char('d') => {
            if let Some(e) = app.selected_entry() {
                if e.fwd.reverse {
                    app.flash = Some((
                        "reverse forwards are external — not owned by wicket".into(),
                        Color::Yellow,
                        Instant::now(),
                    ));
                } else {
                    app.confirm_drop = Some((e.host.clone(), e.fwd.port));
                }
            }
        }
        KeyCode::Char('c') | KeyCode::Char('y') => {
            if let Some(e) = app.selected_entry() {
                let flag = if e.fwd.reverse { "-R" } else { "-L" };
                let cmd = format!("ssh {flag} {} {}", e.fwd.spec(), e.host);
                match crate::ssh::copy_to_clipboard(&cmd) {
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
        KeyCode::Char('m') => {
            if let Some(e) = app.selected_entry() {
                let _ = tx
                    .get(&e.host)
                    .map(|s| s.send(Command::RestartMaster(e.host.clone())));
            }
        }
        KeyCode::Char('p') => {
            if let Some(host) = app.selected_entry().map(|e| e.host.clone()) {
                let paused = app.paused.entry(host.clone()).or_insert(false);
                *paused = !*paused;
                let _ = tx.get(&host).map(|s| s.send(Command::TogglePause(host)));
            }
        }
        KeyCode::Tab | KeyCode::Char('v') => {
            app.view = app.view.next();
        }
        KeyCode::BackTab | KeyCode::Char('V') => {
            app.view = app.view.prev();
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
        }
        KeyCode::Char('G') => {
            app.log_scroll = 0;
        }
        _ => {}
    }
    false
}

/// apply a ←/→ (or Enter) change to the selected settings row
fn change_setting(app: &mut App, tx: &BTreeMap<String, Sender<Command>>, dir: i8) {
    match app.settings_sel {
        0 => {
            app.view = if dir > 0 {
                app.view.next()
            } else {
                app.view.prev()
            };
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
