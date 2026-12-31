//! Keyboard and mouse handling: folds crossterm events into `App` state
//! and watcher `Command`s. Returns whether the UI loop should quit.

use super::actions::ACTIONS;
use super::app::{
    effective_log_height, in_actions_resize_grab_zone, in_resize_grab_zone, palette_matches,
    set_actions_height_at, set_log_height_at, AddForm, App, ContextItem, ContextMenu, FilterTarget,
    Focus, FwdKind, PaletteId, ResizeDrag, Target, MUTED, PALETTE_COMMANDS,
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

/// open the add-forward dialog prefilled from the selected explorer row
fn open_explorer_add(app: &mut App) {
    let Some(entry) = app.selected_port_entry().cloned() else {
        app.flash = Some(("select a port/process first".into(), MUTED, Instant::now()));
        return;
    };
    if entry.source == crate::explorer::PortSource::Remote {
        let mut form = AddForm::new(entry.host.clone(), FwdKind::Local);
        form.local = if entry.port < 1024 {
            "8080".to_string()
        } else {
            entry.port.to_string()
        };
        form.rhost = "127.0.0.1".into();
        form.rport = entry.port.to_string();
        app.add_modal = Some(form);
    } else {
        let target = app
            .host_filter
            .clone()
            .or_else(|| {
                if app.masters.len() == 1 {
                    app.masters.keys().next().cloned()
                } else {
                    None
                }
            })
            .or_else(|| app.target_host());
        match target {
            Some(host) => {
                let mut form = AddForm::new(host, FwdKind::Reverse);
                form.local = entry.port.to_string();
                form.rport = if entry.port < 1024 {
                    (18080 + entry.port as u32).to_string()
                } else {
                    entry.port.to_string()
                };
                app.add_modal = Some(form);
            }
            None => {
                app.flash = Some((
                    "select a watched host first — where should this local port be exposed?".into(),
                    MUTED,
                    Instant::now(),
                ))
            }
        }
    }
    app.hover = None;
}

/// open the add-forward modal on a host: the selected forward's host, the/// open the add-forward modal on a host: the selected forward's host, the
/// host-rail filter, or the only watched host
fn open_add_modal(app: &mut App, kind: FwdKind) {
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
        Some(h) => {
            let mut form = AddForm::new(h, kind);
            if kind == FwdKind::Local {
                if let Some(entry) = app.selected_port_entry() {
                    if entry.source == crate::explorer::PortSource::Remote {
                        form.local = if entry.port < 1024 {
                            "8080".to_string()
                        } else {
                            entry.port.to_string()
                        };
                        form.rhost = "127.0.0.1".into();
                        form.rport = entry.port.to_string();
                    }
                }
            }
            app.add_modal = Some(form);
            app.hover = None;
        }
        None => {
            app.flash = Some((
                "select a host first — which host gets the forward?".into(),
                MUTED,
                Instant::now(),
            ))
        }
    }
}

/// validate and submit the add-forward modal; errors stay inline
fn submit_add_form(app: &mut App, tx: &mut BTreeMap<String, Sender<Command>>) {
    let Some(mut form) = app.add_modal.take() else {
        return;
    };
    let host = form.host.clone();
    let local: Option<u16> = form.local.trim().parse().ok().filter(|p| *p > 0);
    let rport: Option<u16> = form.rport.trim().parse().ok().filter(|p| *p > 0);
    let ok_local = local.is_some();
    let ok_remote = rport.is_some();
    if form.kind == FwdKind::Local && !super::app::valid_bind(&form.bind) {
        form.error = Some("bind address is not a valid IPv4/hostname".into());
        app.add_modal = Some(form);
        return;
    }
    if form.kind == FwdKind::Local && !super::app::valid_remote_host(&form.rhost) {
        form.error = Some("remote host is not a valid IPv4/hostname".into());
        app.add_modal = Some(form);
        return;
    }
    if form.kind == FwdKind::Dynamic && !super::app::valid_bind(&form.bind) {
        form.error = Some("bind address is not a valid IPv4/hostname".into());
        app.add_modal = Some(form);
        return;
    }
    let cmd = match form.kind {
        FwdKind::Dynamic => {
            if !ok_local {
                form.error = Some("local port must be 1-65535".into());
                None
            } else {
                let spec = format!("{}:{}", form.bind.trim(), local.unwrap_or(0));
                Some((
                    Command::AddDynamic(host.clone(), spec),
                    format!("SOCKS5 on {}", form.bind.trim()),
                ))
            }
        }
        FwdKind::Reverse => {
            if !ok_local || !ok_remote {
                form.error = Some("local and remote ports must be 1-65535".into());
                None
            } else {
                Some((
                    Command::AddReverse(host.clone(), rport.unwrap_or(0), local.unwrap_or(0)),
                    format!(
                        "reverse :{} → local :{}",
                        rport.unwrap_or(0),
                        local.unwrap_or(0)
                    ),
                ))
            }
        }
        FwdKind::Local => {
            if !ok_local || !ok_remote || form.rhost.trim().is_empty() {
                form.error = Some("local port, remote host and remote port are required".into());
                None
            } else {
                let spec = format!(
                    "{}:{}:{}:{}",
                    form.bind.trim(),
                    local.unwrap_or(0),
                    form.rhost.trim(),
                    rport.unwrap_or(0)
                );
                Some((
                    Command::AddLocal(host.clone(), spec.clone()),
                    format!("local forward {spec}"),
                ))
            }
        }
    };
    match cmd {
        Some((cmd, what)) => {
            if tx.get(&host).map(|s| s.send(cmd).is_ok()).unwrap_or(false) {
                app.flash = Some((format!("+ {host}: {what}"), Color::Green, Instant::now()));
            } else {
                form.error = Some(format!("no watcher for {host}"));
                app.add_modal = Some(form);
            }
        }
        None => app.add_modal = Some(form),
    }
}

/// what a mouse event asks the UI loop to run (actions/keys go through the
/// same guarded paths as keyboard input)
pub(super) enum MouseOutcome {
    Action(PaletteId),
    Key(KeyCode),
}

fn region_at(app: &App, col: u16, row: u16) -> Option<Target> {
    app.regions
        .iter()
        .rev()
        .find(|r| {
            col >= r.rect.x
                && col < r.rect.x + r.rect.width
                && row >= r.rect.y
                && row < r.rect.y + r.rect.height
        })
        .map(|r| r.target)
}

fn in_rect(r: ratatui::layout::Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
}

pub(super) fn handle_mouse(app: &mut App, m: MouseEvent) -> Option<MouseOutcome> {
    // askpass popup swallows all clicks
    if app.askpass.is_some() {
        return None;
    }
    let under = region_at(app, m.column, m.row);
    app.hover = under;
    app.mouse = Some((m.column, m.row));
    if matches!(m.kind, MouseEventKind::Up(_)) {
        app.resize_drag = None;
    }

    if app.view_menu.is_some() {
        if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            match under {
                Some(Target::ViewMenuItem(i)) => {
                    if let Some(view) = super::app::VIEWS.get(i) {
                        app.set_view(*view);
                    } else {
                        app.view_menu = None;
                    }
                }
                Some(Target::ViewTab(i)) => {
                    // clicking a tab while the menu is open switches
                    if let Some(view) = super::app::VIEWS.get(i) {
                        app.set_view(*view);
                    }
                }
                Some(Target::ViewChevron) => app.view_menu = None,
                _ => app.view_menu = None,
            }
        }
        return None;
    }
    let modal = app.add_modal.is_some()
        || app.confirm_drop.is_some()
        || app.confirm_stop.is_some()
        || app.filter_input.is_some()
        || app.show_settings
        || app.palette.is_some()
        || app.show_help
        || app.show_log_detail
        || app.show_details
        || app.context_menu.is_some()
        || app.view_menu.is_some()
        || app.update_modal.is_some();

    if modal {
        if app.show_details
            && matches!(
                m.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            let up = matches!(m.kind, MouseEventKind::ScrollUp);
            app.detail_scroll = if up {
                app.detail_scroll.saturating_sub(3)
            } else {
                app.detail_scroll.saturating_add(3)
            };
            return None;
        }
        if !matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            return None;
        }
        if app.show_log_detail {
            app.show_log_detail = false;
            return None;
        }
        if let Some(t) = under {
            match t {
                Target::ModalField(i) => {
                    if let Some(f) = app.add_modal.as_mut() {
                        if f.fields().contains(&i) {
                            f.field = i;
                        }
                    }
                    return None;
                }
                Target::ModalButton(0) => return Some(MouseOutcome::Key(KeyCode::Esc)),
                Target::ModalButton(2) => {
                    let key = if app.update_modal.is_some() {
                        KeyCode::Char('s')
                    } else {
                        KeyCode::Char('c')
                    };
                    return Some(MouseOutcome::Key(key));
                }
                Target::ModalButton(1) => {
                    let key = if app.confirm_drop.is_some() || app.confirm_stop.is_some() {
                        KeyCode::Char('y')
                    } else {
                        KeyCode::Enter
                    };
                    return Some(MouseOutcome::Key(key));
                }
                Target::SettingsRow(i) => {
                    app.settings_sel = i;
                    return Some(MouseOutcome::Key(KeyCode::Right));
                }
                Target::PaletteRow(i) => {
                    if let Some((_, sel)) = app.palette.as_mut() {
                        *sel = i;
                    }
                    return Some(MouseOutcome::Key(KeyCode::Enter));
                }
                Target::HelpRow(i) => {
                    app.help_sel = i;
                    return Some(MouseOutcome::Key(KeyCode::Enter));
                }
                Target::ContextRow(i) => {
                    if let Some(m) = app.context_menu.as_mut() {
                        m.sel = i;
                    }
                    return Some(MouseOutcome::Key(KeyCode::Enter));
                }
                _ => {}
            }
        }
        if !in_rect(app.modal_area, m.column, m.row) {
            return Some(MouseOutcome::Key(KeyCode::Esc));
        }
        return None;
    }

    match m.kind {
        MouseEventKind::Down(MouseButton::Left)
            if matches!(under, Some(Target::ActionsPrev) | Some(Target::ActionsNext)) =>
        {
            let page = app.actions_area.height.saturating_sub(3).max(1) as usize;
            if under == Some(Target::ActionsNext) {
                let len = app.action_panel().len();
                let max_scroll = len.saturating_sub(page);
                app.actions_scroll = (app.actions_scroll + page).min(max_scroll);
            } else {
                app.actions_scroll = app.actions_scroll.saturating_sub(page);
            }
            None
        }
        MouseEventKind::Down(MouseButton::Left)
            if !app.log_area.is_empty() && in_resize_grab_zone(app, m.row) =>
        {
            app.resize_drag = Some(ResizeDrag::Log);
            set_log_height_at(app, m.row);
            None
        }
        MouseEventKind::Down(MouseButton::Left)
            if in_actions_resize_grab_zone(app, m.column, m.row) =>
        {
            app.resize_drag = Some(ResizeDrag::Actions);
            set_actions_height_at(app, m.row);
            None
        }
        MouseEventKind::Drag(_) if app.resize_drag == Some(ResizeDrag::Log) => {
            set_log_height_at(app, m.row);
            None
        }
        MouseEventKind::Drag(_) if app.resize_drag == Some(ResizeDrag::Actions) => {
            set_actions_height_at(app, m.row);
            None
        }
        MouseEventKind::Down(MouseButton::Left) => {
            match under {
                Some(Target::HostRail(i)) => {
                    app.select_host_rail(i);
                    app.focus = Focus::Forwards;
                }
                Some(Target::PortRow(idx)) => {
                    let len = app.active_list_len();
                    if idx < len {
                        app.list_state.select(Some(idx));
                    }
                }
                Some(Target::Pane(focus)) => {
                    app.focus = focus;
                    if focus != Focus::Log {
                        app.log_cursor = None;
                    }
                    let n = app.active_list_len();
                    match app.list_state.selected() {
                        Some(i) if i >= n => {
                            app.list_state
                                .select(if n == 0 { None } else { Some(n - 1) })
                        }
                        None if n > 0 => app.list_state.select(Some(0)),
                        _ => {}
                    }
                }
                Some(Target::ForwardRow(idx)) => {
                    let len = app.active_list_len();
                    if idx < len {
                        app.list_state.select(Some(idx));
                        if app.showing_hosts() {
                            return None;
                        }
                        app.focus = Focus::Forwards;
                        let now = Instant::now();
                        let double = app
                            .last_click
                            .is_some_and(|(r, t)| r == idx && now.duration_since(t) < DOUBLE_CLICK);
                        app.last_click = if double { None } else { Some((idx, now)) };
                        if double {
                            request_drop(app);
                        }
                    }
                }
                Some(Target::ActionEntry(i)) => {
                    if let Some(&ai) = app.action_panel().get(i) {
                        return Some(MouseOutcome::Action(ACTIONS[ai].id));
                    }
                }
                Some(Target::FooterChip(i)) => {
                    if let Some(&ai) = app.footer_suggestions().get(i) {
                        return Some(MouseOutcome::Action(ACTIONS[ai].id));
                    }
                }
                Some(Target::LogArea) => {
                    app.focus = Focus::Log;
                }
                Some(Target::UpdateBanner) => {
                    if let Some(crate::update::UpdateStatus::Newer(release)) = &app.update_status {
                        app.update_modal = Some(release.clone());
                    }
                }
                Some(Target::ViewTab(i)) => {
                    if let Some(&view) = super::app::VIEWS.get(i) {
                        if view != app.view {
                            app.set_view(view);
                        } else {
                            app.view_menu = Some(i);
                        }
                    }
                }
                Some(Target::ViewChevron) => {
                    app.view_menu = Some(app.view.index());
                }
                _ => {}
            }
            None
        }
        MouseEventKind::Down(MouseButton::Right) => {
            match under {
                Some(Target::PortRow(idx)) => {
                    let len = app.active_list_len();
                    if idx < len {
                        app.list_state.select(Some(idx));
                        if let Some(entry) = app.selected_port_entry() {
                            let host = if entry.source == crate::explorer::PortSource::Remote {
                                entry.host.clone()
                            } else {
                                app.host_filter.clone().unwrap_or_else(|| "local".into())
                            };
                            app.context_menu = Some(ContextMenu {
                                host,
                                items: vec![ContextItem::ForwardPort],
                                x: m.column,
                                y: m.row,
                                sel: 0,
                            });
                        }
                    }
                }
                Some(Target::Pane(focus)) => {
                    app.focus = focus;
                    if focus != Focus::Log {
                        app.log_cursor = None;
                    }
                    let n = app.active_list_len();
                    match app.list_state.selected() {
                        Some(i) if i >= n => {
                            app.list_state
                                .select(if n == 0 { None } else { Some(n - 1) })
                        }
                        None if n > 0 => app.list_state.select(Some(0)),
                        _ => {}
                    }
                }
                Some(Target::ForwardRow(idx)) => {
                    let vis = app.visible();
                    if let Some(&ei) = vis.get(idx) {
                        app.list_state.select(Some(idx));
                        let e = &app.entries[ei];
                        let host = e.host.clone();
                        let items = vec![
                            ContextItem::Details,
                            ContextItem::Copy,
                            ContextItem::Open,
                            ContextItem::Add(FwdKind::Dynamic),
                            ContextItem::Add(FwdKind::Reverse),
                            ContextItem::Add(FwdKind::Local),
                            ContextItem::Drop,
                            ContextItem::Disconnect,
                        ];
                        app.context_menu = Some(ContextMenu {
                            host,
                            items,
                            x: m.column,
                            y: m.row,
                            sel: 0,
                        });
                    }
                }
                Some(Target::HostRail(i)) if i > 0 => {
                    let hosts = app.hosts_list();
                    if let Some(host) = hosts.get(i - 1).cloned() {
                        let items = vec![
                            ContextItem::Add(FwdKind::Dynamic),
                            ContextItem::Add(FwdKind::Reverse),
                            ContextItem::Add(FwdKind::Local),
                            ContextItem::Disconnect,
                        ];
                        app.context_menu = Some(ContextMenu {
                            host,
                            items,
                            x: m.column,
                            y: m.row,
                            sel: 0,
                        });
                    }
                }
                _ => {}
            }
            None
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let up = matches!(m.kind, MouseEventKind::ScrollUp);
            match under {
                Some(Target::LogArea) => {
                    if up {
                        app.log_scroll = app.log_scroll.saturating_add(3);
                    } else {
                        app.log_scroll = app.log_scroll.saturating_sub(3);
                    }
                }
                Some(Target::TableArea) => {
                    let len = app.active_list_len();
                    if len > 0 {
                        let cur = app.list_state.selected().unwrap_or(0);
                        let next = if up {
                            cur.saturating_sub(1)
                        } else {
                            (cur + 1).min(len - 1)
                        };
                        app.list_state.select(Some(next));
                    }
                }
                Some(Target::ActionsArea) => {
                    let len = app.action_panel().len();
                    let max = len.saturating_sub(1);
                    app.actions_scroll = if up {
                        app.actions_scroll.saturating_sub(1)
                    } else {
                        (app.actions_scroll + 1).min(max)
                    };
                }
                Some(Target::HostsArea) => {
                    let n = app.hosts_list().len();
                    let cur = app.hosts_state.selected().unwrap_or(0);
                    let next = if up {
                        cur.saturating_sub(1)
                    } else {
                        (cur + 1).min(n)
                    };
                    app.select_host_rail(next);
                }
                _ => {}
            }
            None
        }
        _ => None,
    }
}

/// the action a direct key press performs (for usage-based suggestions)
fn key_action(app: &App, key: KeyEvent) -> Option<PaletteId> {
    use PaletteId as A;
    match key.code {
        KeyCode::Char('q') => Some(A::Quit),
        KeyCode::Char('s') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            Some(A::HostBrowser)
        }
        KeyCode::Char('A') => Some(A::AddLocal),
        KeyCode::Char('D') => Some(A::AddDynamic),
        KeyCode::Char('R') => Some(A::AddReverse),
        KeyCode::Char('d') => Some(A::DropForward),
        KeyCode::Char('x') => Some(A::DisconnectHost),
        KeyCode::Char('a') => Some(A::RetryAlt),
        KeyCode::Char('m') => Some(A::RestartMaster),
        KeyCode::Char('p') => Some(A::PauseHost),
        KeyCode::Char('c') | KeyCode::Char('y') => Some(A::CopyCommand),
        KeyCode::Char('o') => Some(A::OpenBrowser),
        KeyCode::Char('u') => Some(A::CheckForUpdates),
        KeyCode::Char('I') => Some(A::ToggleIcons),
        KeyCode::Tab | KeyCode::BackTab => Some(A::ToggleFocus),
        KeyCode::Char('/') | KeyCode::Char('f') => Some(if app.focus == Focus::Log {
            A::FilterLog
        } else {
            A::FilterForwards
        }),
        KeyCode::Char('S') => Some(A::SortNext),
        KeyCode::Char('+') | KeyCode::Char('=') => Some(A::VerbosityUp),
        KeyCode::Char('-') => Some(A::VerbosityDown),
        KeyCode::Char('?') => Some(A::Help),
        KeyCode::F(2) => Some(A::Settings),
        _ => None,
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
    let typing = app.askpass.is_some()
        || app.show_settings
        || app.show_help
        || app.show_log_detail
        || app.filter_input.is_some()
        || app.palette.is_some()
        || app.context_menu.is_some()
        || app.view_menu.is_some()
        || app.update_modal.is_some()
        || app.show_details
        || app.add_modal.is_some()
        || app.confirm_drop.is_some()
        || app.confirm_stop.is_some();
    if !typing {
        if let Some(id) = key_action(app, key) {
            super::actions::record_usage(&mut app.usage, id);
        }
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
                        if app.pending_connect.as_deref() == Some(host.as_str()) {
                            app.pending_connect = None;
                        }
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
        // actions sheet (`?`): navigate, Enter runs the action, ?/Esc closes
        _ if app.show_help => match key.code {
            KeyCode::Char('?') | KeyCode::Esc => app.show_help = false,
            KeyCode::Up | KeyCode::Char('k') => {
                app.help_sel = app.help_sel.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let n = app.help_actions().len();
                app.help_sel = (app.help_sel + 1).min(n.saturating_sub(1));
            }
            KeyCode::Enter => {
                if let Some(&ai) = app.help_actions().get(app.help_sel) {
                    let id = ACTIONS[ai].id;
                    app.show_help = false;
                    return execute_palette(app, tx, spawn_host, id);
                }
            }
            _ => {}
        },
        // the log-line detail overlay swallows keys until closed
        _ if app.show_log_detail => {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                app.show_log_detail = false;
            }
        }
        // full port-details modal: scroll, copy ssh command, close
        _ if app.show_details => match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => app.show_details = false,
            KeyCode::Up | KeyCode::Char('k') => {
                app.detail_scroll = app.detail_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.detail_scroll = app.detail_scroll.saturating_add(1);
            }
            KeyCode::PageUp => {
                app.detail_scroll = app.detail_scroll.saturating_sub(8);
            }
            KeyCode::PageDown => {
                app.detail_scroll = app.detail_scroll.saturating_add(8);
            }
            KeyCode::Char('c') | KeyCode::Char('y') => {
                if let Some(e) = app.selected_entry() {
                    let cmd = e.fwd.ssh_command(&e.host);
                    match crate::clipboard::copy_to_clipboard(&cmd) {
                        Ok(()) => app.log.push((
                            Level::Info,
                            super::app::fmt_time(),
                            format!("copied to clipboard: {cmd}"),
                        )),
                        Err(err) => app.log.push((
                            Level::Warn,
                            super::app::fmt_time(),
                            format!("clipboard: {err}"),
                        )),
                    }
                }
            }
            _ => {}
        },
        // view dropdown (`v` or clicking the active header tab)
        _ if app.view_menu.is_some() => {
            let n = super::app::VIEWS.len();
            match key.code {
                KeyCode::Esc | KeyCode::Char('v') => app.view_menu = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(sel) = app.view_menu.as_mut() {
                        *sel = sel.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(sel) = app.view_menu.as_mut() {
                        *sel = (*sel + 1).min(n.saturating_sub(1));
                    }
                }
                KeyCode::Enter => {
                    if let Some(sel) = app.view_menu.take() {
                        if let Some(view) = super::app::VIEWS.get(sel) {
                            app.set_view(*view);
                        }
                    }
                }
                _ => {}
            }
        }
        // update prompt: Esc/Later closes, Enter installs, s skips the version
        _ if app.update_modal.is_some() => match key.code {
            KeyCode::Esc => app.update_modal = None,
            KeyCode::Enter => {
                if let Some(release) = app.update_modal.as_ref() {
                    let installing = matches!(
                        app.update_status,
                        Some(crate::update::UpdateStatus::Installing(_))
                    );
                    if !installing {
                        app.pending_install = Some(release.clone());
                    }
                }
            }
            KeyCode::Char('s') => {
                if let Some(release) = app.update_modal.take() {
                    app.update_skipped = Some(release.tag.clone());
                    crate::update::save_skipped(&release.tag);
                    app.flash = Some((format!("skipped {}", release.tag), MUTED, Instant::now()));
                }
            }
            _ => {}
        },
        // right-click context menu: navigate, Enter runs, Esc closes
        _ if app.context_menu.is_some() => {
            let n = app
                .context_menu
                .as_ref()
                .map(|m| m.items.len())
                .unwrap_or(0);
            match key.code {
                KeyCode::Esc => app.context_menu = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(m) = app.context_menu.as_mut() {
                        m.sel = m.sel.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(m) = app.context_menu.as_mut() {
                        m.sel = (m.sel + 1).min(n.saturating_sub(1));
                    }
                }
                KeyCode::Enter => {
                    if let Some(m) = app.context_menu.take() {
                        if let Some(item) = m.items.get(m.sel).copied() {
                            return execute_context_item(app, m.host, item, tx);
                        }
                    }
                }
                _ => {}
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
        // add-forward modal (A / D / R) swallows keys until Enter/Esc
        _ if app.add_modal.is_some() => {
            let hosts = app.hosts_list();
            let hosts_len = hosts.len();
            let mut submit = false;
            if let Some(form) = app.add_modal.as_mut() {
                match key.code {
                    KeyCode::Esc => app.add_modal = None,
                    KeyCode::Tab => form.next_field(),
                    KeyCode::BackTab => form.prev_field(),
                    KeyCode::Up | KeyCode::Left => {
                        if form.field == 0 {
                            form.kind = form.kind.prev();
                        } else if form.field == 1 && hosts_len > 0 {
                            let pos = hosts.iter().position(|h| *h == form.host).unwrap_or(0);
                            form.host = hosts[(pos + hosts_len - 1) % hosts_len].clone();
                        }
                    }
                    KeyCode::Down | KeyCode::Right => {
                        if form.field == 0 {
                            form.kind = form.kind.next();
                        } else if form.field == 1 && hosts_len > 0 {
                            let pos = hosts.iter().position(|h| *h == form.host).unwrap_or(0);
                            form.host = hosts[(pos + 1) % hosts_len].clone();
                        }
                    }
                    KeyCode::Enter => submit = true,
                    KeyCode::Backspace => match form.field {
                        2 => {
                            form.bind.pop();
                        }
                        3 => {
                            form.local.pop();
                        }
                        4 => {
                            form.rhost.pop();
                        }
                        5 => {
                            form.rport.pop();
                        }
                        _ => {}
                    },
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        match form.field {
                            2 => form.bind.push(c),
                            3 => form.local.push(c),
                            4 => form.rhost.push(c),
                            5 => form.rport.push(c),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            if submit {
                submit_add_form(app, tx);
            }
        }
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
        KeyCode::Char('s') => app.toggle_view(),
        KeyCode::Char('v') => {
            if app.view_titles {
                app.view_menu = Some(app.view.index());
            } else {
                app.flash = Some((
                    "enable view titles to use the view switcher".into(),
                    MUTED,
                    Instant::now(),
                ));
            }
        }
        KeyCode::Char('S') => {
            if app.focus == Focus::Local || app.focus == Focus::Remote {
                app.explorer_sort = app.explorer_sort.next();
            } else {
                app.sort = app.sort.next();
            }
        }
        KeyCode::Char('/') if !app.showing_hosts() => {
            app.filter_target = if app.focus == Focus::Log {
                FilterTarget::Log
            } else {
                FilterTarget::Forwards
            };
            app.filter_input = Some(String::new());
        }
        KeyCode::Char('f') if !app.showing_hosts() => {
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
        KeyCode::Enter if app.showing_hosts() => {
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
                                // stay in the browser until the connection is
                                // actually up; then redirect to the ports view
                                app.pending_connect = Some(alias.clone());
                                app.flash = Some((
                                    format!("connecting to {alias}…"),
                                    Color::Yellow,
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
        KeyCode::Enter
            if !app.showing_hosts() && matches!(app.focus, Focus::Local | Focus::Remote) =>
        {
            open_explorer_add(app);
        }
        KeyCode::Enter
            if !app.showing_hosts()
                && app.focus == Focus::Forwards
                && app.selected_entry().is_some() =>
        {
            app.show_details = true;
            app.detail_scroll = 0;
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
                app.actions_height_override = None;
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
        KeyCode::Char('R') if !app.showing_hosts() => open_add_modal(app, FwdKind::Reverse),
        KeyCode::Char('A') if !app.showing_hosts() => {
            if app.focus == Focus::Local || app.focus == Focus::Remote {
                open_explorer_add(app);
            } else {
                open_add_modal(app, FwdKind::Local);
            }
        }
        KeyCode::Char('D') if !app.showing_hosts() => open_add_modal(app, FwdKind::Dynamic),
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
            } else if let Some(entry) = app.selected_port_entry() {
                let cmd = entry
                    .primary()
                    .map(|p| p.details.argv.clone())
                    .unwrap_or_default();
                match crate::clipboard::copy_to_clipboard(&cmd) {
                    Ok(()) => app.log.push((
                        Level::Info,
                        super::app::fmt_time(),
                        format!("copied process command to clipboard: {cmd}"),
                    )),
                    Err(e) => app.log.push((
                        Level::Warn,
                        super::app::fmt_time(),
                        format!("clipboard: {e}"),
                    )),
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
        KeyCode::Char('u') => {
            app.pending_update_check = true;
        }
        KeyCode::Char('o') => {
            if let Some(entry) = app.selected_port_entry() {
                let url = format!("http://localhost:{}", entry.port);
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
            } else if let Some(e) = app.selected_entry() {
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
        KeyCode::Char('x') => match app.target_host() {
            Some(host) if tx.contains_key(&host) => app.confirm_stop = Some(host),
            Some(host) => {
                app.flash = Some((
                    format!("{host} is not watched by wicket"),
                    MUTED,
                    Instant::now(),
                ));
            }
            None => {
                app.flash = Some((
                    "select a watched host first — which one should disconnect?".into(),
                    MUTED,
                    Instant::now(),
                ));
            }
        },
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
            let mut order = vec![Focus::Forwards];
            if wide {
                order.push(Focus::Hosts);
            }
            order.push(Focus::Local);
            order.push(Focus::Remote);
            if app.log_visible() {
                order.push(Focus::Log);
            }
            let pos = order.iter().position(|f| *f == app.focus).unwrap_or(0);
            let next = if key.code == KeyCode::BackTab {
                (pos + order.len() - 1) % order.len()
            } else {
                (pos + 1) % order.len()
            };
            app.focus = order[next];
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
        KeyCode::Char('i') if !app.showing_hosts() => {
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
/// run a context-menu item; returns true if it was a quit action
fn execute_context_item(
    app: &mut App,
    host: String,
    item: ContextItem,
    tx: &mut BTreeMap<String, Sender<Command>>,
) -> bool {
    match item {
        ContextItem::Details => {
            app.show_details = true;
            app.detail_scroll = 0;
        }
        ContextItem::Copy => {
            if let Some(e) = app.selected_entry() {
                let cmd = e.fwd.ssh_command(&e.host);
                let _ = crate::clipboard::copy_to_clipboard(&cmd);
                app.log.push((
                    Level::Info,
                    super::app::fmt_time(),
                    format!("copied to clipboard: {cmd}"),
                ));
            }
        }
        ContextItem::Open => {
            if let Some(e) = app.selected_entry() {
                let url = format!("http://localhost:{}", e.fwd.local_port());
                let _ = open_in_browser(&url);
            }
        }
        ContextItem::Add(kind) => {
            app.host_filter = Some(host.clone());
            app.add_modal = Some(AddForm::new(host, kind));
        }
        ContextItem::ForwardPort => open_explorer_add(app),
        ContextItem::Drop => request_drop(app),
        ContextItem::Disconnect => {
            if tx.contains_key(&host) {
                app.confirm_stop = Some(host);
            }
        }
    }
    false
}

pub(super) fn execute_palette(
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
        PaletteId::AddLocal => KeyCode::Char('A'),
        PaletteId::ToggleIcons => KeyCode::Char('I'),
        PaletteId::ToggleFocus => KeyCode::Tab,
        PaletteId::CheckForUpdates => KeyCode::Char('u'),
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
            app.auto_update = !app.auto_update;
            if app.auto_update {
                app.pending_update_check = true;
                app.update_skipped = None;
                crate::update::clear_skipped();
            }
            app.flash = Some((
                format!("auto-update {}", if app.auto_update { "on" } else { "off" }),
                MUTED,
                Instant::now(),
            ));
        }
        3 => {
            app.view_titles = !app.view_titles;
            app.flash = Some((
                format!("view titles {}", if app.view_titles { "on" } else { "off" }),
                MUTED,
                Instant::now(),
            ));
        }
        4 => {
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
    use super::super::app::{test_app, test_entry, Focus, Region, Target, View};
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
        assert_eq!(app.focus, Focus::Local);
        key(&mut app, KeyCode::BackTab);
        assert_eq!(app.focus, Focus::Forwards);
        // a tiny terminal hides the log → cycle skips it
        app.term_height = 10;
        app.focus = Focus::Remote;
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Forwards);
        // on a wide terminal the host rail joins the focus cycle
        app.term_height = 30;
        app.term_width = 120;
        app.focus = Focus::Forwards;
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Hosts);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Local);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Remote);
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
        app.focus = Focus::Log;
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
    fn capital_r_opens_the_modal_and_enter_sends_a_reverse_forward() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('R'));
        let form = app.add_modal.as_mut().expect("modal opened");
        assert_eq!(form.host, "a");
        assert_eq!(form.kind, FwdKind::Reverse);
        form.field = 3;
        form.local = "3000".into();
        form.field = 5;
        form.rport = "9090".into();
        let (quit, sent) = key(&mut app, KeyCode::Enter);
        assert!(!quit);
        assert!(app.add_modal.is_none());
        assert!(
            matches!(sent.as_slice(), [Command::AddReverse(h, 9090, 3000)] if h == "a"),
            "sent: {sent:?}"
        );
    }

    #[test]
    fn add_modal_esc_cancels_and_invalid_input_stays_inline() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('R'));
        key(&mut app, KeyCode::Esc);
        assert!(app.add_modal.is_none());
        key(&mut app, KeyCode::Char('R'));
        app.add_modal.as_mut().unwrap().field = 3;
        app.add_modal.as_mut().unwrap().local = "abc".into();
        let (_, sent) = key(&mut app, KeyCode::Enter);
        assert!(sent.is_empty());
        assert!(app.add_modal.as_ref().is_some_and(|f| f.error.is_some()));
        key(&mut app, KeyCode::Esc);
    }

    #[test]
    fn capital_r_without_selection_uses_the_only_watched_host() {
        let mut app = test_app();
        app.masters.insert("solo".into(), Health::Up);
        key(&mut app, KeyCode::Char('R'));
        assert_eq!(
            app.add_modal.as_ref().map(|f| f.host.as_str()),
            Some("solo")
        );
        // two hosts and no selection → ambiguous, flash instead
        let mut app = test_app();
        app.masters.insert("a".into(), Health::Up);
        app.masters.insert("b".into(), Health::Up);
        key(&mut app, KeyCode::Char('R'));
        assert!(app.add_modal.is_none());
        assert!(app.flash.is_some());
    }

    #[test]
    fn capital_d_opens_the_modal_prefilled_with_1080() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 3000)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('D'));
        let form = app.add_modal.clone().expect("modal opened");
        assert_eq!(form.kind, FwdKind::Dynamic);
        assert_eq!(form.local, "1080");
        let (_, cmds) = key(&mut app, KeyCode::Enter);
        assert!(app.add_modal.is_none());
        assert!(matches!(
            cmds.as_slice(),
            [Command::AddDynamic(h, s)] if h == "a" && s == "127.0.0.1:1080"
        ));
    }

    #[test]
    fn capital_a_adds_a_manual_local_forward() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 3000)];
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('A'));
        let form = app.add_modal.as_mut().expect("modal opened");
        assert_eq!(form.kind, FwdKind::Local);
        form.local = "9000".into();
        form.rhost = "127.0.0.1".into();
        form.rport = "8080".into();
        let (_, cmds) = key(&mut app, KeyCode::Enter);
        assert!(matches!(
            cmds.as_slice(),
            [Command::AddLocal(h, s)] if h == "a" && s == "127.0.0.1:9000:127.0.0.1:8080"
        ));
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
        app.settings_sel = 4;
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
        app.settings_sel = 5;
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
        app.regions = vec![Region {
            rect: ratatui::layout::Rect::new(0, 2, 80, 1),
            target: Target::ForwardRow(1),
        }];
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, click(3)); // no region there → out of range
        assert_eq!(app.list_state.selected(), None);
        handle_mouse(&mut app, click(2)); // index 1
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn double_click_on_row_asks_to_drop() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("a", 443)];
        app.regions = vec![Region {
            rect: ratatui::layout::Rect::new(0, 2, 80, 1),
            target: Target::ForwardRow(1),
        }];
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
        app.regions = vec![Region {
            rect: ratatui::layout::Rect::new(0, 1, 80, 1),
            target: Target::ForwardRow(0),
        }];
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
        app.set_view(View::Hosts);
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
        app.set_view(View::Hosts);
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
        app.set_view(View::Hosts);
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
        app.set_view(View::Hosts);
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
        // wait for the connection to succeed before leaving the browser
        assert!(app.showing_hosts());
        assert_eq!(app.pending_connect.as_deref(), Some("new"));
        // a failed/down master must not switch views
        super::super::app::handle_event(
            &mut app,
            crate::watcher::Event::Master("new".into(), Health::Down),
            &mut None,
        );
        assert!(app.showing_hosts());
        assert_eq!(app.pending_connect.as_deref(), Some("new"));
        // once the master is up, redirect to the host's ports view
        super::super::app::handle_event(
            &mut app,
            crate::watcher::Event::Master("new".into(), Health::Up),
            &mut None,
        );
        assert_eq!(app.view, View::Ports);
        assert_eq!(app.host_filter.as_deref(), Some("new"));
        assert_eq!(app.focus, Focus::Forwards);
        assert!(app.pending_connect.is_none());
    }

    #[test]
    fn x_disconnects_the_selected_host_from_the_host_rail() {
        let mut app = test_app();
        app.masters.insert("a".into(), Health::Up);
        app.masters.insert("b".into(), Health::Up);
        app.focus = Focus::Hosts;
        app.hosts_state.select(Some(2)); // hosts sorted: a, b -> b
        app.host_filter = Some("b".into());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut map = BTreeMap::new();
        map.insert("b".to_string(), tx);
        handle_key(&mut app, press(KeyCode::Char('x')), &mut map, &mut |_| None);
        assert_eq!(app.confirm_stop.as_deref(), Some("b"));
        assert!(rx.try_recv().is_err());
        // no watched host target flashes a hint instead of doing nothing
        let mut app = test_app();
        key(&mut app, KeyCode::Char('x'));
        assert!(app.flash.is_some());
    }

    #[test]
    fn settings_view_titles_row_toggles_header() {
        let mut app = test_app();
        app.show_settings = true;
        app.settings_sel = 3;
        key(&mut app, KeyCode::Right);
        assert!(!app.view_titles);
        key(&mut app, KeyCode::Left);
        assert!(app.view_titles);
    }

    #[test]
    fn mouse_click_on_host_rail_selects_and_filters() {
        let mut app = test_app();
        app.masters.insert("a".into(), Health::Up);
        app.masters.insert("b".into(), Health::Up);
        app.entries = vec![test_entry("a", 8000), test_entry("b", 9000)];
        app.regions = vec![
            Region {
                rect: ratatui::layout::Rect::new(0, 1, 22, 1),
                target: Target::HostRail(0),
            },
            Region {
                rect: ratatui::layout::Rect::new(0, 2, 22, 1),
                target: Target::HostRail(1),
            },
        ];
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
        assert!(!app.showing_hosts());
    }

    #[test]
    fn mouse_wheel_scrolls_log_and_list() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("a", 443)];
        app.regions = vec![
            Region {
                rect: ratatui::layout::Rect::new(0, 0, 80, 10),
                target: Target::TableArea,
            },
            Region {
                rect: ratatui::layout::Rect::new(0, 10, 80, 8),
                target: Target::LogArea,
            },
        ];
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
        assert!(app.resize_drag.is_some());
        assert_eq!(app.log_height_override, Some(7)); // 23-15-1
                                                      // drag follows the cursor even outside the log panel
        handle_mouse(&mut app, ev(MouseEventKind::Drag(MouseButton::Left), 10));
        assert_eq!(app.log_height_override, Some(12));
        handle_mouse(&mut app, ev(MouseEventKind::Up(MouseButton::Left), 10));
        assert!(app.resize_drag.is_none());
    }

    #[test]
    fn askpass_popup_swallows_keys_and_queues() {
        let mut app = test_app();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        app.askpass = Some(("h".into(), "pw?".into(), String::new(), reply_tx, 1));
        key(&mut app, KeyCode::Char('s')); // must not toggle host browser
        assert!(!app.showing_hosts());
        key(&mut app, KeyCode::Char('e'));
        key(&mut app, KeyCode::Char('c'));
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.askpass.as_ref().map(|r| r.2.as_str()), Some("se"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(reply_rx.try_recv(), Ok(Some("se".to_string())));
        assert!(app.askpass.is_none());
    }

    #[test]
    fn modal_click_routes_fields_and_buttons() {
        let mut app = test_app();
        app.add_modal = Some(AddForm::new("a".into(), FwdKind::Local));
        app.modal_area = ratatui::layout::Rect::new(10, 5, 60, 15);
        app.regions = vec![
            Region {
                rect: ratatui::layout::Rect::new(11, 6, 58, 1),
                target: Target::ModalField(3),
            },
            Region {
                rect: ratatui::layout::Rect::new(55, 18, 14, 1),
                target: Target::ModalButton(1),
            },
        ];
        let click = |app: &mut App, col, row| {
            handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            )
        };
        assert!(click(&mut app, 20, 6).is_none());
        assert_eq!(app.add_modal.as_ref().unwrap().field, 3);
        assert!(matches!(
            click(&mut app, 60, 18),
            Some(MouseOutcome::Key(KeyCode::Enter))
        ));
        // click outside the dialog cancels with Esc
        assert!(matches!(
            click(&mut app, 0, 0),
            Some(MouseOutcome::Key(KeyCode::Esc))
        ));
    }

    #[test]
    fn clicking_actions_and_footer_chips_runs_the_action() {
        let mut app = test_app();
        app.regions = vec![
            Region {
                rect: ratatui::layout::Rect::new(1, 1, 10, 1),
                target: Target::ActionEntry(0),
            },
            Region {
                rect: ratatui::layout::Rect::new(1, 20, 10, 1),
                target: Target::FooterChip(0),
            },
        ];
        let click = |app: &mut App, row| {
            handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 2,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            )
        };
        assert!(matches!(
            click(&mut app, 1),
            Some(MouseOutcome::Action(PaletteId::AddLocal))
        ));
        assert!(matches!(
            click(&mut app, 20),
            Some(MouseOutcome::Action(PaletteId::AddLocal))
        ));
    }

    #[test]
    fn right_click_opens_context_menu_and_enter_runs_it() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 8080)];
        app.list_state.select(Some(0));
        app.regions = vec![Region {
            rect: ratatui::layout::Rect::new(0, 2, 80, 1),
            target: Target::ForwardRow(0),
        }];
        let outcome = handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: 5,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(outcome.is_none());
        let menu = app.context_menu.clone().expect("menu opened");
        assert_eq!(menu.host, "a");
        assert!(menu.items.contains(&ContextItem::Details));
        // Enter on the first item opens the details modal
        key(&mut app, KeyCode::Enter);
        assert!(app.context_menu.is_none());
        assert!(app.show_details);
        // Esc closes the details modal
        key(&mut app, KeyCode::Esc);
        assert!(!app.show_details);
    }

    #[test]
    fn context_menu_add_item_opens_the_prefilled_modal() {
        let mut app = test_app();
        app.context_menu = Some(ContextMenu {
            host: "a".into(),
            items: vec![ContextItem::Add(FwdKind::Dynamic)],
            x: 0,
            y: 0,
            sel: 0,
        });
        key(&mut app, KeyCode::Enter);
        assert!(app.context_menu.is_none());
        let form = app.add_modal.expect("add modal opened");
        assert_eq!(form.host, "a");
        assert_eq!(form.kind, FwdKind::Dynamic);
    }

    #[test]
    fn u_requests_a_manual_update_check() {
        let mut app = test_app();
        key(&mut app, KeyCode::Char('u'));
        assert!(app.pending_update_check);
    }

    #[test]
    fn update_modal_enter_queues_install_and_esc_closes() {
        let mut app = test_app();
        let release = crate::update::Release {
            tag: "v0.4.0".into(),
            version: crate::update::Version::parse("v0.4.0").unwrap(),
            asset_name: "wicket-v0.4.0-linux-x86_64.tar.gz".into(),
            asset_url: "https://github.com/x".into(),
            checksum_url: "https://github.com/x.sha256".into(),
        };
        app.update_modal = Some(release.clone());
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.pending_install.as_ref().map(|r| r.tag.as_str()),
            Some("v0.4.0")
        );
        key(&mut app, KeyCode::Esc);
        assert!(app.update_modal.is_none());
        // the install request stays queued for the UI loop to spawn
        assert_eq!(
            app.pending_install.as_ref().map(|r| r.tag.as_str()),
            Some("v0.4.0")
        );
    }

    #[test]
    fn header_tabs_and_dropdown_switch_views_by_mouse_and_keyboard() {
        let mut app = test_app();
        app.masters.insert("a".into(), Health::Up);
        app.regions = vec![
            Region {
                rect: ratatui::layout::Rect::new(2, 1, 7, 1),
                target: Target::ViewTab(0),
            },
            Region {
                rect: ratatui::layout::Rect::new(11, 1, 7, 1),
                target: Target::ViewTab(1),
            },
        ];
        let click = |app: &mut App, col, row| {
            handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        // clicking the inactive HOSTS tab switches immediately
        click(&mut app, 12, 1);
        assert_eq!(app.view, View::Hosts);
        // clicking the active tab opens the dropdown
        click(&mut app, 12, 1);
        assert_eq!(app.view_menu, Some(1));
        // selecting PORTS from the menu switches and closes it
        app.regions.push(Region {
            rect: ratatui::layout::Rect::new(2, 4, 20, 1),
            target: Target::ViewMenuItem(0),
        });
        click(&mut app, 3, 4);
        assert_eq!(app.view, View::Ports);
        assert!(app.view_menu.is_none());
        // clicking outside closes the menu without switching
        app.view_menu = Some(0);
        click(&mut app, 60, 20);
        assert!(app.view_menu.is_none());
        // keyboard: v opens, arrows move, Enter switches
        key(&mut app, KeyCode::Char('v'));
        assert_eq!(app.view_menu, Some(0));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.view, View::Hosts);
        assert!(app.view_menu.is_none());
    }

    #[test]
    fn actions_pager_arrows_and_border_drag() {
        let mut app = test_app();
        app.actions_area = ratatui::layout::Rect::new(80, 10, 42, 6);
        app.right_column_height = 20;
        let total = app.action_panel().len();
        assert!(total > 4);
        app.regions = vec![
            Region {
                rect: ratatui::layout::Rect::new(90, 11, 8, 1),
                target: Target::ActionsNext,
            },
            Region {
                rect: ratatui::layout::Rect::new(81, 11, 8, 1),
                target: Target::ActionsPrev,
            },
        ];
        let click = |app: &mut App, col, row| {
            handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        click(&mut app, 92, 11);
        assert_eq!(app.actions_scroll, 3);
        click(&mut app, 90, 11);
        assert_eq!(app.actions_scroll, 6.min(total.saturating_sub(3)));
        click(&mut app, 83, 11);
        assert_eq!(app.actions_scroll, 3.min(total.saturating_sub(3)));

        // dragging the border above the actions panel resizes it
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 85,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, down);
        assert_eq!(app.resize_drag, Some(ResizeDrag::Actions));
        assert_eq!(app.actions_height_override, Some(6));
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 85,
            row: 8,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, drag);
        assert_eq!(app.actions_height_override, Some(8));
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 85,
            row: 8,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, up);
        assert!(app.resize_drag.is_none());

        // pager arrows sit just above the log border but must not start a
        // log resize drag when clicked
        let mut app = test_app();
        app.actions_area = ratatui::layout::Rect::new(80, 6, 42, 6);
        app.log_area = ratatui::layout::Rect::new(0, 12, 120, 8);
        app.regions = vec![Region {
            rect: ratatui::layout::Rect::new(90, 7, 8, 1),
            target: Target::ActionsNext,
        }];
        let m = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 92,
            row: 7,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut app, m);
        assert!(app.resize_drag.is_none());
        assert_eq!(app.actions_scroll, 3);
    }

    #[test]
    fn explorer_panes_switch_filter_sort_and_prefill() {
        let mut app = test_app();
        app.masters.insert("dev-box".into(), Health::Up);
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
        // pane click switches focus
        app.regions = vec![Region {
            rect: ratatui::layout::Rect::new(30, 1, 5, 1),
            target: Target::Pane(Focus::Remote),
        }];
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 31,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.focus, Focus::Remote);
        assert_eq!(app.active_list_len(), 1);
        // sort cycles in explorer mode only
        key(&mut app, KeyCode::Char('S'));
        assert_eq!(app.explorer_sort, super::super::app::ExplorerSort::App);
        // remote entry prefills add-forward
        key(&mut app, KeyCode::Char('A'));
        let form = app.add_modal.as_ref().unwrap();
        assert_eq!(form.host, "dev-box");
        assert_eq!(form.rport, "3000");
    }

    #[test]
    fn enter_and_a_open_forward_dialog_from_explorer_rows() {
        let mut app = test_app();
        app.masters.insert("dev-box".into(), Health::Up);
        let remote = crate::explorer::PortEntry {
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
                details: Default::default(),
            }],
        };
        app.port_entries.insert("dev-box".into(), vec![remote]);
        app.focus = Focus::Remote;
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Enter);
        let form = app.add_modal.as_ref().unwrap();
        assert_eq!(form.kind, FwdKind::Local);
        assert_eq!(form.host, "dev-box");
        assert_eq!(form.local, "3000");
        assert_eq!(form.rport, "3000");
        app.add_modal = None;

        // local row -> reverse -R to the selected/single host
        let local = crate::explorer::PortEntry {
            source: crate::explorer::PortSource::Local,
            host: "local".into(),
            port: 9000,
            proto: "tcp".into(),
            bind: "127.0.0.1".into(),
            state: "LISTEN".into(),
            owners: vec![],
        };
        app.port_entries.insert("local".into(), vec![local]);
        app.focus = Focus::Local;
        app.list_state.select(Some(0));
        key(&mut app, KeyCode::Char('A'));
        let form = app.add_modal.as_ref().unwrap();
        assert_eq!(form.kind, FwdKind::Reverse);
        assert_eq!(form.host, "dev-box");
        assert_eq!(form.local, "9000");
        assert_eq!(form.rport, "9000");
    }

    #[test]
    fn explorer_forward_without_selection_flashes() {
        let mut app = test_app();
        app.focus = Focus::Remote;
        key(&mut app, KeyCode::Enter);
        assert!(app.add_modal.is_none());
        assert!(app.flash.is_some());
    }
}
