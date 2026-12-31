//! TUI application state: the `App` struct, view/sort modes, layout math,
//! and the handler that folds watcher `Event`s into state.

use super::actions::ActionId;
use crate::explorer::PortEntry;
use crate::update::{Release, UpdateStatus};
use crate::watcher::{Event, Forward, Health, Level};
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::widgets::ListState;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

pub(super) const ACCENT: Color = Color::Rgb(94, 234, 212); // #5eead4
pub(super) const MUTED: Color = Color::Rgb(120, 128, 138);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SortMode {
    /// by host, then port (default)
    Port,
    /// by host, then age (oldest first)
    Age,
    /// by port across all hosts
    PortGlobal,
}

/// top-level views shown as clickable tabs in the header
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum View {
    Ports,
    Hosts,
}

pub(super) const VIEWS: &[View] = &[View::Ports, View::Hosts];

impl View {
    pub(super) fn label(self) -> &'static str {
        match self {
            View::Ports => "PORTS",
            View::Hosts => "HOSTS",
        }
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            View::Ports => "s",
            View::Hosts => "s",
        }
    }

    pub(super) fn index(self) -> usize {
        VIEWS.iter().position(|v| *v == self).unwrap_or(0)
    }
}

/// which panel owns j/k and friends
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Focus {
    Forwards,
    Hosts,
    Local,
    Remote,
    Log,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExplorerSort {
    Port,
    App,
    Pid,
}

impl ExplorerSort {
    pub(super) fn next(self) -> Self {
        match self {
            ExplorerSort::Port => ExplorerSort::App,
            ExplorerSort::App => ExplorerSort::Pid,
            ExplorerSort::Pid => ExplorerSort::Port,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            ExplorerSort::Port => "port",
            ExplorerSort::App => "app",
            ExplorerSort::Pid => "pid",
        }
    }
}

pub(super) use super::actions::{
    matches as palette_matches, ActionId as PaletteId, ACTIONS as PALETTE_COMMANDS,
};

/// which list the filter prompt (`/` / `f`) applies to
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FilterTarget {
    Forwards,
    Log,
}

impl SortMode {
    pub(super) fn next(self) -> Self {
        match self {
            SortMode::Port => SortMode::Age,
            SortMode::Age => SortMode::PortGlobal,
            SortMode::PortGlobal => SortMode::Port,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            SortMode::Port => "host/port",
            SortMode::Age => "age",
            SortMode::PortGlobal => "port",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum FwdKind {
    Local,
    Reverse,
    Dynamic,
}

impl FwdKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            FwdKind::Local => "local (-L)",
            FwdKind::Reverse => "reverse (-R)",
            FwdKind::Dynamic => "dynamic (-D SOCKS5)",
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            FwdKind::Local => FwdKind::Reverse,
            FwdKind::Reverse => FwdKind::Dynamic,
            FwdKind::Dynamic => FwdKind::Local,
        }
    }

    pub(super) fn prev(self) -> Self {
        match self {
            FwdKind::Local => FwdKind::Dynamic,
            FwdKind::Reverse => FwdKind::Local,
            FwdKind::Dynamic => FwdKind::Reverse,
        }
    }
}

/// Add-forward dialog state (A / D / R).
#[derive(Clone, Debug)]
pub(super) struct AddForm {
    pub host: String,
    pub kind: FwdKind,
    /// 0 type, 1 host, 2 bind, 3 local, 4 remote host, 5 remote port
    pub field: usize,
    pub bind: String,
    pub local: String,
    pub rhost: String,
    pub rport: String,
    pub error: Option<String>,
}

impl AddForm {
    pub(super) fn new(host: String, kind: FwdKind) -> Self {
        AddForm {
            host,
            kind,
            field: 0,
            bind: "127.0.0.1".into(),
            local: if kind == FwdKind::Dynamic {
                "1080".into()
            } else {
                String::new()
            },
            rhost: "127.0.0.1".into(),
            rport: String::new(),
            error: None,
        }
    }

    /// fields visible for the current kind, in tab order
    pub(super) fn fields(&self) -> Vec<usize> {
        if self.kind == FwdKind::Dynamic {
            vec![0, 1, 2, 3]
        } else {
            vec![0, 1, 2, 3, 4, 5]
        }
    }

    pub(super) fn next_field(&mut self) {
        let f = self.fields();
        let pos = f.iter().position(|&x| x == self.field).unwrap_or(0);
        self.field = f[(pos + 1) % f.len()];
    }

    pub(super) fn prev_field(&mut self) {
        let f = self.fields();
        let pos = f.iter().position(|&x| x == self.field).unwrap_or(0);
        self.field = f[(pos + f.len() - 1) % f.len()];
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ResizeDrag {
    Log,
    Actions,
}

/// a clickable screen region recorded during render
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Target {
    HostsArea,
    HostRail(usize),
    TableArea,
    ForwardRow(usize),
    ActionsArea,
    ActionEntry(usize),
    FooterChip(usize),
    LogArea,
    ModalField(usize),
    ModalButton(usize),
    SettingsRow(usize),
    PaletteRow(usize),
    HelpRow(usize),
    ContextRow(usize),
    UpdateBanner,
    ViewTab(usize),
    ViewChevron,
    ViewMenuItem(usize),
    ActionsPrev,
    ActionsNext,
    PortRow(usize),
    Pane(Focus),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ContextItem {
    Details,
    Copy,
    Open,
    Add(FwdKind),
    ForwardPort,
    Drop,
    Disconnect,
}

impl ContextItem {
    pub(super) fn label(self) -> &'static str {
        match self {
            ContextItem::Details => "Port details",
            ContextItem::Copy => "Copy ssh command",
            ContextItem::Open => "Open in browser",
            ContextItem::Add(FwdKind::Local) => "Add local forward (-L)",
            ContextItem::Add(FwdKind::Dynamic) => "Add SOCKS proxy (-D)",
            ContextItem::Add(FwdKind::Reverse) => "Add reverse forward (-R)",
            ContextItem::ForwardPort => "Forward this port",
            ContextItem::Drop => "Drop forward",
            ContextItem::Disconnect => "Disconnect host",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ContextMenu {
    pub host: String,
    pub items: Vec<ContextItem>,
    pub x: u16,
    pub y: u16,
    pub sel: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Region {
    pub rect: Rect,
    pub target: Target,
}

/// A forward bound to the host it was discovered on.
#[derive(Clone)]
pub(super) struct Entry {
    pub(super) host: String,
    pub(super) fwd: Forward,
}

/// a pending ssh password/passphrase request: host, prompt, typed input,
/// reply channel (Some(secret) submits, None cancels), attempt number
/// (1-based, per host, capped by `App::askpass_max`)
pub(super) type AskPassReq = (String, String, String, Sender<Option<String>>, u32);

pub(super) struct App {
    pub(super) entries: Vec<Entry>,
    /// per-host health state
    pub(super) masters: BTreeMap<String, Health>,
    /// per-host pause state
    pub(super) paused: BTreeMap<String, bool>,
    /// per-host previous snapshot ports (for flash detection)
    pub(super) prev_ports: BTreeMap<String, Vec<u16>>,
    /// per-host startup SSH context
    pub(super) contexts: BTreeMap<String, (Option<String>, String)>,
    /// per-host poll interval (from Event::Meta)
    pub(super) polls: BTreeMap<String, u64>,
    pub(super) log: Vec<(Level, String, String)>,
    pub(super) list_state: ListState,
    /// first visible row of the port table
    pub(super) table_offset: usize,
    /// action usage counts (persisted best-effort)
    pub(super) usage: BTreeMap<ActionId, u32>,
    /// clickable regions from the last frame
    pub(super) regions: Vec<Region>,
    /// target under the mouse (hover highlight)
    pub(super) hover: Option<Target>,
    /// selected row in the actions sheet (`?`)
    pub(super) help_sel: usize,
    /// self-update: auto-check toggle (config `auto_update`)
    pub(super) auto_update: bool,
    /// show top view/pane title bar (config `view_titles`, default on)
    pub(super) view_titles: bool,
    /// last update status reported by the checker thread
    pub(super) update_status: Option<UpdateStatus>,
    /// update prompt modal content (None = closed)
    pub(super) update_modal: Option<Release>,
    /// version the user skipped this session/run
    pub(super) update_skipped: Option<String>,
    /// install request picked up by the UI loop (thread spawn lives in main)
    pub(super) pending_install: Option<Release>,
    /// manual update-check request picked up by the UI loop
    pub(super) pending_update_check: bool,
    /// right-click context menu
    pub(super) context_menu: Option<ContextMenu>,
    /// full port-details modal (Enter on a forward)
    pub(super) show_details: bool,
    pub(super) detail_scroll: u16,
    /// geometry of the active modal dialog (click-outside cancels)
    pub(super) modal_area: Rect,
    /// scroll offset of the side actions panel
    pub(super) actions_scroll: usize,
    /// user-resized actions panel height; None = responsive default
    pub(super) actions_height_override: Option<u16>,
    /// geometry of the actions panel at last render
    pub(super) actions_area: ratatui::layout::Rect,
    /// height of the whole right column (inspector + actions) at last render
    pub(super) right_column_height: u16,
    /// host rail selection: 0 = all hosts, n = hosts[n-1]
    pub(super) hosts_state: ListState,
    /// host rail filter (None = all hosts)
    pub(super) host_filter: Option<String>,
    /// port explorer rows by host (`local` key = this machine)
    pub(super) port_entries: BTreeMap<String, Vec<PortEntry>>,
    /// sort order for the local/remote explorer tables
    pub(super) explorer_sort: ExplorerSort,
    /// geometry of the host rail at last render
    pub(super) hosts_area: ratatui::layout::Rect,
    /// Nerd Font process icons (config `icons`)
    pub(super) icons: bool,
    /// narrow-layout inspector toggle (`i`)
    pub(super) inspect_overlay: bool,
    pub(super) log_level: Level,
    /// log scroll offset from the tail; 0 = follow new lines
    pub(super) log_scroll: u16,
    /// pending drop confirmation: (host, port, is-reverse) awaiting a y/n
    pub(super) confirm_drop: Option<(String, u16, bool)>,
    /// add-forward modal (A/D/R)
    pub(super) add_modal: Option<AddForm>,
    /// pending disconnect confirmation: host awaiting y (drop) / n (keep)
    pub(super) confirm_stop: Option<String>,
    /// transient banner: (text, color, when it was set); auto-clears
    pub(super) flash: Option<(String, Color, Instant)>,
    /// user-resized log height; None = follow the view mode default
    pub(super) log_height_override: Option<u16>,
    /// whether the keybind help popup is visible
    pub(super) show_help: bool,
    /// settings panel (F2): editable runtime knobs
    pub(super) show_settings: bool,
    /// selected row in the settings panel
    pub(super) settings_sel: usize,
    /// desktop-notification switch (mirrored to all watchers via Command)
    pub(super) notify: bool,
    /// active top-level view (ports dashboard or ssh config host browser)
    pub(super) view: View,
    /// open view dropdown: selected index in VIEWS (None = closed)
    pub(super) view_menu: Option<usize>,
    /// row/column anchor of the active view tab (dropdown placement)
    pub(super) view_anchor: (u16, u16),
    /// host initiated from the browser; redirect to PORTS once it connects
    pub(super) pending_connect: Option<String>,
    /// parsed ~/.ssh/config entries for the browser
    pub(super) ssh_hosts: Vec<crate::sshconfig::HostEntry>,
    /// terminal height at last layout, for mouse-drag resize math
    pub(super) term_height: u16,
    /// last known mouse position (column, row), for hover feedback
    pub(super) mouse: Option<(u16, u16)>,
    /// which border is being dragged, if any
    pub(super) resize_drag: Option<ResizeDrag>,
    /// last left-click on a list row (index, when) — double-click drops
    pub(super) last_click: Option<(usize, Instant)>,
    /// main list panel geometry at last render (for mouse hit-testing)
    pub(super) list_area: ratatui::layout::Rect,
    /// log panel geometry at last render (for mouse hit-testing)
    pub(super) log_area: ratatui::layout::Rect,
    /// forward list sort order
    pub(super) sort: SortMode,
    /// substring filter on host/port/remote; None = show all
    pub(super) filter: Option<String>,
    /// in-progress filter text being typed at the prompt
    pub(super) filter_input: Option<String>,
    /// which list the filter prompt applies to
    pub(super) filter_target: FilterTarget,
    /// substring filter on log messages; None = show all
    pub(super) log_filter: Option<String>,
    /// which panel owns j/k: the forwards list or the log
    pub(super) focus: Focus,
    /// selected line in the (filtered) log while the log is focused;
    /// None = follow the tail
    pub(super) log_cursor: Option<usize>,
    /// full-text overlay for the selected log line
    pub(super) show_log_detail: bool,
    /// command palette: (typed input, selected match); None = closed
    pub(super) palette: Option<(String, usize)>,
    /// terminal width at last layout (with term_height, gates focus)
    pub(super) term_width: u16,
    /// (host, port) pairs with an in-flight drop/retry command; rows show
    /// ⏳ until the host's next snapshot confirms the change
    pub(super) pending: std::collections::BTreeSet<(String, u16)>,
    /// hosts with an in-flight master restart; the footer dot shows a
    /// pending marker until the next Master event arrives
    pub(super) pending_master: std::collections::BTreeSet<String>,
    /// active ssh password/passphrase popup (swallows keys until answered)
    pub(super) askpass: Option<AskPassReq>,
    /// further prompts queued behind the active one
    pub(super) askpass_queue: VecDeque<AskPassReq>,
    /// max popup attempts per host before prompts are auto-cancelled
    pub(super) askpass_max: u32,
    /// per-host prompt counter: (attempts so far, when the last arrived);
    /// resets after a quiet spell so a later session starts at 1 again
    pub(super) askpass_counts: BTreeMap<String, (u32, Instant)>,
    /// throughput history per (host, port): (sent, received) bytes/sec
    /// samples, newest last — feeds the detailed view's sparklines
    pub(super) rates: BTreeMap<(String, u16), VecDeque<(u64, u64)>>,
}

/// cap on per-forward throughput samples (~4 min at the 2s sample cadence)
pub(super) const RATE_HISTORY_CAP: usize = 120;

pub(super) fn effective_log_height(app: &App) -> u16 {
    app.log_height_override.unwrap_or(8)
}

/// row of the draggable border between list and log panels, if any
fn resize_border_row(app: &App) -> Option<u16> {
    if app.log_area.is_empty() {
        return None;
    }
    let log_bottom = app.term_height.saturating_sub(1); // footer row
    Some(log_bottom.saturating_sub(effective_log_height(app)))
}

/// responsive default actions height for a right column of `right_h` rows
pub(super) fn default_actions_height(right_h: u16) -> u16 {
    let max = right_h.saturating_sub(10).max(4).min(right_h.max(4));
    ((right_h / 4).clamp(4, 14)).min(max).max(4)
}

pub(super) fn effective_actions_height(app: &App, right_h: u16) -> u16 {
    let max = right_h.saturating_sub(10).max(4).min(right_h.max(4));
    app.actions_height_override
        .unwrap_or_else(|| default_actions_height(right_h))
        .clamp(4, max)
}

/// the actions panel's top border row, if it is on screen
fn actions_border_row(app: &App) -> Option<u16> {
    (!app.actions_area.is_empty()).then_some(app.actions_area.y)
}

/// is `row` within the ±1 grab zone of the inspector/actions border?
pub(super) fn in_actions_resize_grab_zone(app: &App, col: u16, row: u16) -> bool {
    actions_border_row(app).is_some_and(|r| {
        row.abs_diff(r) <= 1
            && col >= app.actions_area.x
            && col < app.actions_area.x + app.actions_area.width
    })
}

/// mouse is hovering the actions border (and not currently dragging)
pub(super) fn actions_resize_hover(app: &App) -> bool {
    if app.resize_drag.is_some() {
        return false;
    }
    match app.mouse {
        Some((col, row)) => in_actions_resize_grab_zone(app, col, row),
        None => false,
    }
}

/// set the actions height so its top border lands on `row`
pub(super) fn set_actions_height_at(app: &mut App, row: u16) {
    if app.actions_area.is_empty() {
        return;
    }
    let bottom = app.actions_area.y + app.actions_area.height;
    let max = app
        .right_column_height
        .saturating_sub(10)
        .max(4)
        .min(app.right_column_height.max(4));
    app.actions_height_override = Some(bottom.saturating_sub(row).clamp(4, max));
}

/// is `row` within the ±1 grab zone of the resize border?
pub(super) fn in_resize_grab_zone(app: &App, row: u16) -> bool {
    resize_border_row(app).is_some_and(|r| row.abs_diff(r) <= 1)
}

/// mouse is hovering the resize grab zone (and not currently dragging)
pub(super) fn resize_hover(app: &App) -> bool {
    if app.resize_drag.is_some() {
        return false;
    }
    match (app.mouse, resize_border_row(app)) {
        (Some((col, row)), Some(border)) => {
            row.abs_diff(border) <= 1
                && col >= app.log_area.x
                && col < app.log_area.x + app.log_area.width
        }
        _ => false,
    }
}

/// set the log height so its top border lands on `row` (footer stays put),
/// clamped to a sane range
pub(super) fn set_log_height_at(app: &mut App, row: u16) {
    let log_bottom = app.term_height.saturating_sub(1); // footer row
    if row + 1 >= log_bottom {
        return;
    }
    let max = app.term_height.saturating_sub(8).max(3);
    app.log_height_override = Some((log_bottom - row - 1).clamp(3, max));
}

impl App {
    /// indices into `entries` that pass the filter, in display order
    pub(super) fn visible(&self) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                if self.host_filter.as_deref().is_some_and(|h| e.host != h) {
                    return false;
                }
                match &self.filter {
                    None => true,
                    Some(f) => {
                        let f = f.to_lowercase();
                        e.host.to_lowercase().contains(&f)
                            || e.fwd
                                .raw_spec
                                .as_deref()
                                .unwrap_or("")
                                .to_lowercase()
                                .contains(&f)
                            || e.fwd.port.to_string().contains(&f)
                            || e.fwd.remote.to_string().contains(&f)
                    }
                }
            })
            .collect();
        match self.sort {
            SortMode::Port => idx.sort_by(|&a, &b| {
                self.entries[a]
                    .host
                    .cmp(&self.entries[b].host)
                    .then(self.entries[a].fwd.port.cmp(&self.entries[b].fwd.port))
            }),
            SortMode::Age => idx.sort_by(|&a, &b| {
                self.entries[a]
                    .host
                    .cmp(&self.entries[b].host)
                    .then(self.entries[a].fwd.since.cmp(&self.entries[b].fwd.since))
            }),
            SortMode::PortGlobal => {
                idx.sort_by(|&a, &b| self.entries[a].fwd.port.cmp(&self.entries[b].fwd.port))
            }
        }
        idx
    }

    pub(super) fn showing_hosts(&self) -> bool {
        self.view == View::Hosts
    }

    /// switch top-level views, resetting focus/selection like the old `s` toggle
    pub(super) fn set_view(&mut self, view: View) {
        if self.view == view {
            self.view_menu = None;
            return;
        }
        self.view = view;
        self.view_menu = None;
        self.pending_connect = None;
        self.focus = Focus::Forwards;
        self.log_cursor = None;
        self.list_state.select(if self.active_list_len() == 0 {
            None
        } else {
            Some(0)
        });
    }

    /// toggle between the two views (legacy `s` key)
    pub(super) fn toggle_view(&mut self) {
        let next = if self.showing_hosts() {
            View::Ports
        } else {
            View::Hosts
        };
        self.set_view(next);
    }

    /// the host most relevant to a host-wide action (`x` disconnect): host
    /// browser selection → host rail → selected forward → filter → only host
    pub(super) fn target_host(&self) -> Option<String> {
        if self.showing_hosts() {
            if let Some(i) = self.list_state.selected() {
                if let Some(h) = self.ssh_hosts.get(i) {
                    return Some(h.alias.clone());
                }
            }
        }
        if self.focus == Focus::Hosts || self.hosts_state.selected().is_some_and(|i| i > 0) {
            if let Some(h) = self.host_filter.clone() {
                return Some(h);
            }
            if let Some(i) = self.hosts_state.selected() {
                if i > 0 {
                    if let Some(h) = self.hosts_list().get(i - 1) {
                        return Some(h.clone());
                    }
                }
            }
        }
        if let Some(e) = self.selected_entry() {
            return Some(e.host.clone());
        }
        if let Some(h) = &self.host_filter {
            return Some(h.clone());
        }
        if self.masters.len() == 1 {
            self.masters.keys().next().cloned()
        } else {
            None
        }
    }

    /// descriptive `alias (user@hostname)` label from parsed ~/.ssh/config
    pub(super) fn host_label(&self, alias: &str) -> String {
        let Some(entry) = self.ssh_hosts.iter().find(|h| h.alias == alias) else {
            return alias.to_string();
        };
        match (&entry.user, &entry.hostname) {
            (Some(user), Some(host)) => format!("{alias} ({user}@{host})"),
            (Some(user), None) => format!("{alias} ({user})"),
            (None, Some(host)) => format!("{alias} ({host})"),
            (None, None) => alias.to_string(),
        }
    }

    /// action context for the focused panel
    pub(super) fn action_context(&self) -> super::actions::Context {
        if self.showing_hosts() {
            return super::actions::Context::Hosts;
        }
        match self.focus {
            Focus::Forwards | Focus::Local | Focus::Remote => super::actions::Context::Forwards,
            Focus::Hosts => super::actions::Context::Hosts,
            Focus::Log => super::actions::Context::Log,
        }
    }

    /// action indices shown in the side actions panel (context + usage)
    pub(super) fn action_panel(&self) -> Vec<usize> {
        let ctx = self.action_context();
        super::actions::ranked(ctx, &self.usage)
            .into_iter()
            .filter(|&i| super::actions::relevant(&super::actions::ACTIONS[i], ctx))
            .collect()
    }

    /// full action list for the `?` sheet (context + usage ordered)
    pub(super) fn help_actions(&self) -> Vec<usize> {
        super::actions::ranked(self.action_context(), &self.usage)
    }

    /// action indices suggested in the footer
    pub(super) fn footer_suggestions(&self) -> Vec<usize> {
        super::actions::suggestions(self.action_context(), &self.usage, 3)
    }

    /// watched hosts for the host rail, sorted by alias
    pub(super) fn hosts_list(&self) -> Vec<String> {
        let mut hosts: Vec<String> = self.masters.keys().cloned().collect();
        for e in &self.entries {
            if !hosts.contains(&e.host) {
                hosts.push(e.host.clone());
            }
        }
        hosts.sort();
        hosts
    }

    /// set the host filter from the rail selection (index 0 = all hosts)
    pub(super) fn select_host_rail(&mut self, idx: usize) {
        let hosts = self.hosts_list();
        if idx == 0 || idx > hosts.len() {
            self.host_filter = None;
            self.hosts_state.select(Some(0));
        } else {
            self.host_filter = Some(hosts[idx - 1].clone());
            self.hosts_state.select(Some(idx));
        }
        // keep the forward selection valid after the filter changes
        let n = self.visible().len();
        match self.list_state.selected() {
            Some(i) if i >= n => self
                .list_state
                .select(if n == 0 { None } else { Some(n - 1) }),
            None if n > 0 => self.list_state.select(Some(0)),
            _ => {}
        }
    }

    /// length of whichever list the main panel is showing
    pub(super) fn active_list_len(&self) -> usize {
        if self.showing_hosts() {
            self.ssh_hosts.len()
        } else if self.focus == Focus::Local || self.focus == Focus::Remote {
            self.visible_ports().len()
        } else {
            self.visible().len()
        }
    }

    /// the forward entry currently selected in the (possibly filtered) list
    pub(super) fn selected_entry(&self) -> Option<&Entry> {
        if self.showing_hosts() {
            return None;
        }
        let vis = self.visible();
        self.list_state
            .selected()
            .and_then(|i| vis.get(i))
            .map(|&i| &self.entries[i])
    }

    /// explorer rows for the current scope: local listeners, or the selected
    /// host's remote listeners (all hosts when none is selected)
    pub(super) fn explorer_rows(&self) -> Vec<&PortEntry> {
        if self.focus == Focus::Local {
            return self
                .port_entries
                .get("local")
                .map(|v| v.iter().collect())
                .unwrap_or_default();
        }
        match &self.host_filter {
            Some(host) => self
                .port_entries
                .get(host)
                .map(|v| v.iter().collect())
                .unwrap_or_default(),
            None => self
                .port_entries
                .iter()
                .filter(|(k, _)| k.as_str() != "local")
                .flat_map(|(_, v)| v.iter())
                .collect(),
        }
    }

    /// indices into `explorer_rows` passing the current filter, sorted
    pub(super) fn visible_ports(&self) -> Vec<usize> {
        let rows = self.explorer_rows();
        let mut idx: Vec<usize> = (0..rows.len())
            .filter(|&i| {
                self.filter.as_deref().is_none_or(|f| {
                    crate::explorer::search_terms(rows[i])
                        .to_lowercase()
                        .contains(&f.to_lowercase())
                })
            })
            .collect();
        match self.explorer_sort {
            ExplorerSort::Port => idx.sort_by(|&a, &b| {
                rows[a]
                    .port
                    .cmp(&rows[b].port)
                    .then(rows[a].host.cmp(&rows[b].host))
            }),
            ExplorerSort::App => idx.sort_by(|&a, &b| {
                rows[a]
                    .label()
                    .cmp(&rows[b].label())
                    .then(rows[a].port.cmp(&rows[b].port))
            }),
            ExplorerSort::Pid => idx.sort_by(|&a, &b| {
                rows[a]
                    .primary()
                    .and_then(|p| p.info.pid)
                    .cmp(&rows[b].primary().and_then(|p| p.info.pid))
                    .then(rows[a].port.cmp(&rows[b].port))
            }),
        }
        idx
    }

    pub(super) fn selected_port_entry(&self) -> Option<&PortEntry> {
        if self.focus != Focus::Local && self.focus != Focus::Remote {
            return None;
        }
        let rows = self.explorer_rows();
        let vis = self.visible_ports();
        let i = self.list_state.selected()?;
        vis.get(i).and_then(|&idx| rows.get(idx)).copied()
    }

    /// indices into `log` passing the level and log filters, oldest first
    pub(super) fn visible_log(&self) -> Vec<usize> {
        (0..self.log.len())
            .filter(|&i| {
                let (l, _, m) = &self.log[i];
                *l >= self.log_level
                    && match &self.log_filter {
                        None => true,
                        Some(f) => m.to_lowercase().contains(&f.to_lowercase()),
                    }
            })
            .collect()
    }

    /// is the log panel on screen (and therefore focusable)?
    pub(super) fn log_visible(&self) -> bool {
        self.term_width >= 80 && self.term_height >= 24 && effective_log_height(self) > 0
    }

    /// does anything on screen animate or expire (spinner, flash banner)?
    /// the UI loop repaints faster while this holds
    pub(super) fn needs_animation(&self) -> bool {
        self.flash.is_some()
            || !self.pending.is_empty()
            || !self.pending_master.is_empty()
            || self.masters.values().any(|h| *h == Health::Down)
            // a host with metadata but no health state yet is connecting
            || self.polls.keys().any(|h| !self.masters.contains_key(h))
    }
}

/// local time as HH:MM:SS for log prefixes
pub(crate) fn fmt_time() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = t.as_secs() as libc::time_t;
    // SAFETY: localtime_r writes to the provided tm and returns either
    // null or a pointer to it; no other thread state is touched.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    } else {
        // fall back to UTC arithmetic if localtime_r fails
        let s = t.as_secs() % 86_400;
        format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    }
}

pub(super) fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// human-readable magnitude: 512B, 1.2K, 3.4M, 1.1G
fn fmt_mag(b: u64) -> String {
    if b < 1024 {
        format!("{b}B")
    } else if b < 1024 * 1024 {
        format!("{:.1}K", b as f64 / 1024.0)
    } else if b < 1024 * 1024 * 1024 {
        format!("{:.1}M", b as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1}G", b as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// human-readable bytes/sec: 1.2K/s, 3.4M/s, 1.1G/s
pub(super) fn fmt_bytes(bps: u64) -> String {
    format!("{}/s", fmt_mag(bps))
}

/// human-readable cumulative byte count: 1.2K, 3.4M, 1.1G
pub(super) fn fmt_total(b: u64) -> String {
    fmt_mag(b)
}

pub(super) fn valid_ipv4(s: &str) -> bool {
    let mut parts = s.split('.');
    let mut count = 0u8;
    for part in parts.by_ref() {
        if part.is_empty() {
            return false;
        }
        if !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        match part.parse::<u8>() {
            Ok(_) => count += 1,
            Err(_) => return false,
        }
        if count > 4 {
            return false;
        }
    }
    count == 4
}

pub(super) fn valid_hostname(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 {
        return false;
    }
    let mut labels = 0usize;
    for label in s.split('.') {
        if label.is_empty()
            || label.len() > 63
            || !label
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || !label
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return false;
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return false;
        }
        labels += 1;
    }
    labels > 0
}

pub(super) fn valid_ipv6_bracket(s: &str) -> bool {
    if !(s.starts_with('[') && s.ends_with(']')) {
        return false;
    }
    let inner = &s[1..s.len() - 1];
    inner == "::" || inner == "::1" || inner.contains(':')
}

pub(super) fn valid_bind(s: &str) -> bool {
    let s = s.trim();
    if s.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return valid_ipv4(s);
    }
    s == "0.0.0.0" || valid_ipv6_bracket(s) || valid_hostname(s)
}

pub(super) fn valid_remote_host(s: &str) -> bool {
    let s = s.trim();
    if s.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return valid_ipv4(s);
    }
    valid_ipv6_bracket(s) || valid_hostname(s)
}

pub(super) fn parse_level(s: &str) -> Option<Level> {
    match s {
        "debug" => Some(Level::Debug),
        "info" | "" => Some(Level::Info),
        "warn" => Some(Level::Warn),
        _ => None,
    }
}

/// fold one watcher event into the app state (and mirror logs to file)
pub(super) fn handle_event(
    app: &mut App,
    ev: Event,
    log_file: &mut Option<(PathBuf, std::fs::File)>,
) {
    match ev {
        Event::Log(_host, level, m) => {
            if let Some((_, f)) = log_file.as_mut() {
                use std::io::Write;
                let _ = writeln!(f, "[{}] [{_host}] {}: {m}", fmt_time(), level.label());
            }
            app.log.push((level, fmt_time(), m));
            if app.log.len() > 500 {
                app.log.remove(0);
            }
        }
        Event::Snapshot(host, fs) => {
            let new_ports: Vec<u16> = fs.iter().map(|f| f.port).collect();
            let prev = app.prev_ports.entry(host.clone()).or_default();
            let added: Vec<u16> = new_ports
                .iter()
                .copied()
                .filter(|p| !prev.contains(p))
                .collect();
            let removed: Vec<u16> = prev
                .iter()
                .copied()
                .filter(|p| !new_ports.contains(p))
                .collect();
            if added.len() == 1 && removed.is_empty() {
                app.flash = Some((
                    format!("+ {host}:{} forwarded", added[0]),
                    Color::Green,
                    Instant::now(),
                ));
            } else if removed.len() == 1 && added.is_empty() {
                app.flash = Some((
                    format!("− {host}:{} dropped", removed[0]),
                    Color::Red,
                    Instant::now(),
                ));
            }
            *prev = new_ports;

            // replace this host's entries, keep others' order stable
            app.entries.retain(|e| e.host != host);
            for fwd in fs {
                app.entries.push(Entry {
                    host: host.clone(),
                    fwd,
                });
            }
            app.entries.sort_by(|a, b| {
                a.host
                    .cmp(&b.host)
                    .then(a.fwd.port.cmp(&b.fwd.port))
                    .then(a.fwd.reverse.cmp(&b.fwd.reverse))
            });

            let n = if app.showing_hosts() {
                app.ssh_hosts.len()
            } else {
                app.visible().len()
            };
            match app.list_state.selected() {
                Some(i) if i >= n => app
                    .list_state
                    .select(if n == 0 { None } else { Some(n - 1) }),
                None if n > 0 => app.list_state.select(Some(0)),
                _ => {}
            }
            // a snapshot is the confirmation for drop/retry commands
            app.pending.retain(|(h, _)| h != &host);

            // throughput history: one (sent, recv) sample per snapshot
            // carrying rates; forwards gone from the snapshot are pruned
            let mut seen = std::collections::BTreeSet::new();
            for e in app.entries.iter().filter(|e| e.host == host) {
                let f = &e.fwd;
                if f.reverse {
                    continue;
                }
                seen.insert(f.port);
                if let (Some(s), Some(r)) = (f.rate_sent, f.rate_received) {
                    let hist = app.rates.entry((host.clone(), f.port)).or_default();
                    hist.push_back((s, r));
                    while hist.len() > RATE_HISTORY_CAP {
                        hist.pop_front();
                    }
                }
            }
            app.rates.retain(|(h, p), _| h != &host || seen.contains(p));
        }
        Event::Master(host, health) => {
            app.pending_master.remove(&host);
            let prev = app.masters.insert(host.clone(), health);
            if prev != Some(health) {
                let (word, color) = match health {
                    Health::Up => ("up", Color::Green),
                    Health::Degraded => ("degraded", Color::Yellow),
                    Health::Down => ("down", Color::Red),
                };
                app.flash = Some((
                    format!("{host}: master connection {word}"),
                    color,
                    Instant::now(),
                ));
            }
            if health == Health::Up && app.pending_connect.as_deref() == Some(host.as_str()) {
                app.pending_connect = None;
                app.set_view(View::Ports);
                app.focus = Focus::Forwards;
                app.host_filter = Some(host.clone());
                if let Some(pos) = app.hosts_list().iter().position(|h| *h == host) {
                    app.hosts_state.select(Some(pos + 1));
                }
                app.list_state.select(Some(0));
                app.flash = Some((
                    format!("connected {host} — showing ports"),
                    Color::Green,
                    Instant::now(),
                ));
            }
        }
        Event::Context(host, inbound, role) => {
            app.contexts.insert(host, (inbound, role));
        }
        Event::Meta(host, secs) => {
            app.polls.insert(host, secs);
        }
        Event::Ports(host, entries) => {
            app.port_entries.insert(host, entries);
            if app.focus == Focus::Local || app.focus == Focus::Remote {
                let n = app.visible_ports().len();
                match app.list_state.selected() {
                    Some(i) if i >= n => {
                        app.list_state
                            .select(if n == 0 { None } else { Some(n - 1) })
                    }
                    None if n > 0 => app.list_state.select(Some(0)),
                    _ => {}
                }
            }
        }
        Event::Update(status) => {
            let newer = matches!(&status, UpdateStatus::Newer(_));
            if let UpdateStatus::Newer(release) = &status {
                if app.update_skipped.as_deref() != Some(release.tag.as_str()) {
                    app.update_modal = Some(release.clone());
                }
            }
            if matches!(
                &status,
                UpdateStatus::Installed(_) | UpdateStatus::Failed(_)
            ) {
                app.update_modal = None;
            }
            if newer || matches!(&status, UpdateStatus::Checking) {
                app.flash = None;
            }
            app.update_status = Some(status);
        }
        Event::Config(update) => {
            if let Some(i) = update.icons {
                app.icons = i;
            }
            if let Some(au) = update.auto_update {
                app.auto_update = au;
            }
            if let Some(vt) = update.view_titles {
                app.view_titles = vt;
            }
            if let Some(l) = update.log_level {
                if let Some(level) = parse_level(&l) {
                    app.log_level = level;
                }
            }
            if let Some(n) = update.notify {
                app.notify = n;
            }
            if let Some(m) = update.askpass_max {
                app.askpass_max = m;
            }
        }
        Event::AskPass(host, prompt, reply) => {
            // count consecutive prompts per host; a quiet spell of two
            // minutes means a new login, so the count starts over
            let attempt = {
                let e = app
                    .askpass_counts
                    .entry(host.clone())
                    .or_insert((0, Instant::now()));
                if e.1.elapsed() > Duration::from_secs(120) {
                    e.0 = 0;
                }
                e.0 += 1;
                e.1 = Instant::now();
                e.0
            };
            if attempt > app.askpass_max {
                // over the attempt limit — fail fast instead of popping up
                // again (ssh gives up once its prompt is cancelled)
                let _ = reply.send(None);
                app.log.push((
                    Level::Warn,
                    fmt_time(),
                    format!(
                        "{host}: password prompt #{attempt} auto-cancelled (limit {})",
                        app.askpass_max
                    ),
                ));
                return;
            }
            let req = (host, prompt, String::new(), reply, attempt);
            if app.askpass.is_none() {
                app.askpass = Some(req);
            } else if app.askpass_queue.len() < 8 {
                app.askpass_queue.push_back(req);
            } else {
                // queue full (unanswered storm) — fail this attempt
                // fast rather than stacking popups forever
                let _ = req.3.send(None);
            }
        }
    }
}

/// bare App for unit tests (no terminal, no watcher threads)
#[cfg(test)]
pub(super) fn test_app() -> App {
    App {
        entries: Vec::new(),
        masters: BTreeMap::new(),
        paused: BTreeMap::new(),
        prev_ports: BTreeMap::new(),
        contexts: BTreeMap::new(),
        polls: BTreeMap::new(),
        log: Vec::new(),
        list_state: ListState::default(),
        table_offset: 0,
        usage: BTreeMap::new(),
        regions: Vec::new(),
        hover: None,
        help_sel: 0,
        auto_update: true,
        view_titles: true,
        update_status: None,
        update_modal: None,
        update_skipped: None,
        pending_install: None,
        pending_update_check: false,
        context_menu: None,
        show_details: false,
        detail_scroll: 0,
        modal_area: Rect::default(),
        actions_scroll: 0,
        actions_height_override: None,
        actions_area: ratatui::layout::Rect::default(),
        right_column_height: 0,
        hosts_state: ListState::default(),
        host_filter: None,
        hosts_area: ratatui::layout::Rect::default(),
        icons: false,
        inspect_overlay: false,
        log_level: Level::Info,
        log_scroll: 0,
        confirm_drop: None,
        add_modal: None,
        confirm_stop: None,
        flash: None,
        log_height_override: None,
        show_help: false,
        show_settings: false,
        settings_sel: 0,
        notify: false,
        view: View::Ports,
        view_menu: None,
        view_anchor: (0, 0),
        pending_connect: None,
        port_entries: BTreeMap::new(),
        explorer_sort: ExplorerSort::Port,
        ssh_hosts: Vec::new(),
        term_height: 0,
        term_width: 0,
        pending: std::collections::BTreeSet::new(),
        pending_master: std::collections::BTreeSet::new(),
        mouse: None,
        resize_drag: None,
        last_click: None,
        list_area: ratatui::layout::Rect::default(),
        log_area: ratatui::layout::Rect::default(),
        sort: SortMode::Port,
        filter: None,
        filter_input: None,
        filter_target: FilterTarget::Forwards,
        log_filter: None,
        focus: Focus::Forwards,
        log_cursor: None,
        show_log_detail: false,
        palette: None,
        askpass: None,
        askpass_queue: VecDeque::new(),
        askpass_max: crate::config::ASKPASS_MAX_DEFAULT,
        askpass_counts: BTreeMap::new(),
        rates: BTreeMap::new(),
    }
}

#[cfg(test)]
pub(super) fn test_entry(host: &str, port: u16) -> Entry {
    Entry {
        host: host.to_string(),
        fwd: Forward {
            port,
            remote: port,
            bind: "127.0.0.1".to_string(),
            since: Instant::now(),
            error: None,
            conflict: false,
            bind_failure: None,
            alt_local: None,
            attempts: 1,
            error_since: None,
            last_error: None,
            reverse: false,
            dynamic: false,
            manual: false,
            remote_proc: None,
            client_procs: Vec::new(),
            remote_details: None,
            client_details: Vec::new(),
            owned: true,
            conns: None,
            bytes_sent: 0,
            bytes_received: 0,
            rate_sent: None,
            rate_received: None,
            raw_spec: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_mode_cycles() {
        assert_eq!(SortMode::Port.next(), SortMode::Age);
        assert_eq!(SortMode::Age.next(), SortMode::PortGlobal);
        assert_eq!(SortMode::PortGlobal.next(), SortMode::Port);
        assert_eq!(
            SortMode::PortGlobal.next().next().next(),
            SortMode::PortGlobal
        );
    }

    #[test]
    fn parse_level_values() {
        assert_eq!(parse_level("debug"), Some(Level::Debug));
        assert_eq!(parse_level("info"), Some(Level::Info));
        assert_eq!(parse_level(""), Some(Level::Info));
        assert_eq!(parse_level("warn"), Some(Level::Warn));
        assert_eq!(parse_level("trace"), None);
    }

    #[test]
    fn fmt_elapsed_units() {
        assert_eq!(fmt_elapsed(Duration::from_secs(5)), "5s");
        assert_eq!(fmt_elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(fmt_elapsed(Duration::from_secs(60)), "1m00s");
        assert_eq!(fmt_elapsed(Duration::from_secs(3599)), "59m59s");
        assert_eq!(fmt_elapsed(Duration::from_secs(3600)), "1h00m");
        assert_eq!(fmt_elapsed(Duration::from_secs(3661)), "1h01m");
    }

    #[test]
    fn fmt_bytes_units() {
        assert_eq!(fmt_bytes(0), "0B/s");
        assert_eq!(fmt_bytes(512), "512B/s");
        assert_eq!(fmt_bytes(1024), "1.0K/s");
        assert_eq!(fmt_bytes(1536), "1.5K/s");
        assert_eq!(fmt_bytes(1024 * 1024), "1.0M/s");
        assert_eq!(fmt_bytes(1024 * 1024 * 1024), "1.0G/s");
    }

    #[test]
    fn fmt_total_drops_the_per_second_suffix() {
        assert_eq!(fmt_total(0), "0B");
        assert_eq!(fmt_total(1536), "1.5K");
        assert_eq!(fmt_total(5 * 1024 * 1024), "5.0M");
    }

    #[test]
    fn snapshots_accumulate_rate_history_and_prune_vanished_forwards() {
        let mut app = test_app();
        let mut f1 = test_entry("a", 8080).fwd;
        f1.rate_sent = Some(100);
        f1.rate_received = Some(200);
        handle_event(
            &mut app,
            Event::Snapshot("a".into(), vec![f1.clone()]),
            &mut None,
        );
        handle_event(
            &mut app,
            Event::Snapshot("a".into(), vec![f1.clone()]),
            &mut None,
        );
        assert_eq!(app.rates[&("a".to_string(), 8080)].len(), 2);
        assert_eq!(app.rates[&("a".to_string(), 8080)][0], (100, 200));
        // a forward without rates yet (first sample) adds no history
        let f2 = test_entry("a", 9090).fwd;
        handle_event(
            &mut app,
            Event::Snapshot("a".into(), vec![f1.clone(), f2]),
            &mut None,
        );
        assert!(!app.rates.contains_key(&("a".to_string(), 9090)));
        // forwards gone from the snapshot lose their history
        handle_event(&mut app, Event::Snapshot("a".into(), vec![]), &mut None);
        assert!(app.rates.is_empty());
    }

    #[test]
    fn rate_history_is_capped() {
        let mut app = test_app();
        let mut f = test_entry("a", 80).fwd;
        f.rate_sent = Some(1);
        f.rate_received = Some(1);
        for _ in 0..RATE_HISTORY_CAP + 10 {
            handle_event(
                &mut app,
                Event::Snapshot("a".into(), vec![f.clone()]),
                &mut None,
            );
        }
        assert_eq!(app.rates[&("a".to_string(), 80)].len(), RATE_HISTORY_CAP);
    }

    #[test]
    fn visible_default_sort_is_host_then_port() {
        let mut app = test_app();
        app.entries = vec![
            test_entry("b", 3000),
            test_entry("a", 8080),
            test_entry("a", 80),
        ];
        assert_eq!(app.visible(), vec![2, 1, 0]);
    }

    #[test]
    fn visible_age_sort_oldest_first_within_host() {
        let mut app = test_app();
        let mut older = test_entry("a", 9000);
        older.fwd.since = Instant::now() - Duration::from_secs(60);
        app.entries = vec![test_entry("a", 1000), older];
        app.sort = SortMode::Age;
        assert_eq!(app.visible(), vec![1, 0]);
    }

    #[test]
    fn visible_port_global_sort_ignores_host() {
        let mut app = test_app();
        app.entries = vec![
            test_entry("a", 9000),
            test_entry("b", 80),
            test_entry("a", 3000),
        ];
        app.sort = SortMode::PortGlobal;
        assert_eq!(app.visible(), vec![1, 2, 0]);
    }

    #[test]
    fn visible_filter_matches_host_port_remote_case_insensitive() {
        let mut app = test_app();
        app.entries = vec![
            test_entry("Web-1", 8080),
            test_entry("db", 5432),
            test_entry("cache", 6379),
        ];
        app.filter = Some("WEB".into());
        assert_eq!(app.visible(), vec![0]);
        app.filter = Some("5432".into());
        assert_eq!(app.visible(), vec![1]);
        app.filter = Some("6".into()); // matches 6379 only
        assert_eq!(app.visible(), vec![2]);
        app.filter = Some("nope".into());
        assert!(app.visible().is_empty());
        app.filter = None;
        assert_eq!(app.visible().len(), 3);
    }

    #[test]
    fn selected_entry_respects_filter_and_host_browser() {
        let mut app = test_app();
        app.entries = vec![test_entry("a", 80), test_entry("b", 443)];
        app.list_state.select(Some(1));
        assert_eq!(app.selected_entry().map(|e| e.fwd.port), Some(443));
        app.filter = Some("443".into());
        app.list_state.select(Some(0));
        assert_eq!(app.selected_entry().map(|e| e.host.as_str()), Some("b"));
        app.set_view(View::Hosts);
        assert!(app.selected_entry().is_none());
    }

    #[test]
    fn effective_log_height_is_the_default_then_override() {
        let mut app = test_app();
        assert_eq!(effective_log_height(&app), 8);
        app.log_height_override = Some(5);
        assert_eq!(effective_log_height(&app), 5);
    }

    #[test]
    fn set_log_height_at_clamps_and_ignores_footer_rows() {
        let mut app = test_app();
        app.term_height = 24;
        // log_bottom = 23; row 10 → height 23-10-1 = 12
        set_log_height_at(&mut app, 10);
        assert_eq!(app.log_height_override, Some(12));
        // too small → clamped to 3
        set_log_height_at(&mut app, 21);
        assert_eq!(app.log_height_override, Some(3));
        // too big → clamped to term_height - 8 = 16
        set_log_height_at(&mut app, 1);
        assert_eq!(app.log_height_override, Some(16));
        // on/below the footer: no change
        app.log_height_override = None;
        set_log_height_at(&mut app, 22);
        assert_eq!(app.log_height_override, None);
    }

    #[test]
    fn resize_grab_zone_is_border_plus_minus_one() {
        let mut app = test_app();
        app.term_height = 24;
        app.log_area = ratatui::layout::Rect::new(0, 15, 80, 8);
        assert!(in_resize_grab_zone(&app, 14));
        assert!(in_resize_grab_zone(&app, 15));
        assert!(in_resize_grab_zone(&app, 16));
        assert!(!in_resize_grab_zone(&app, 17));
        // hover requires the mouse inside the log's columns and no active drag
        app.mouse = Some((5, 15));
        assert!(resize_hover(&app));
        app.mouse = Some((200, 15));
        assert!(!resize_hover(&app));
        app.mouse = Some((5, 15));
        app.resize_drag = Some(ResizeDrag::Log);
        assert!(!resize_hover(&app));
        // no log panel → no border at all
        app.resize_drag = None;
        app.log_area = ratatui::layout::Rect::default();
        assert!(!in_resize_grab_zone(&app, 15));
    }

    #[test]
    fn snapshot_replaces_host_entries_and_clamps_selection() {
        let mut app = test_app();
        handle_event(
            &mut app,
            Event::Snapshot(
                "a".into(),
                vec![test_entry("a", 80).fwd, test_entry("a", 443).fwd],
            ),
            &mut None,
        );
        handle_event(
            &mut app,
            Event::Snapshot("b".into(), vec![test_entry("b", 22).fwd]),
            &mut None,
        );
        assert_eq!(app.entries.len(), 3);
        assert_eq!(app.list_state.selected(), Some(0));
        app.list_state.select(Some(2));
        // a's snapshot shrinks to one forward → selection clamps to the new len
        handle_event(
            &mut app,
            Event::Snapshot("a".into(), vec![test_entry("a", 80).fwd]),
            &mut None,
        );
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.list_state.selected(), Some(1));
        // empty snapshot everywhere → selection cleared
        handle_event(&mut app, Event::Snapshot("a".into(), vec![]), &mut None);
        handle_event(&mut app, Event::Snapshot("b".into(), vec![]), &mut None);
        assert_eq!(app.list_state.selected(), None);
    }

    #[test]
    fn visible_log_filters_by_level_and_substring() {
        let mut app = test_app();
        app.log = vec![
            (Level::Info, "t".into(), "forwarded :8080".into()),
            (Level::Debug, "t".into(), "poll ok".into()),
            (Level::Warn, "t".into(), "forward failed".into()),
        ];
        assert_eq!(app.visible_log(), vec![0, 2]); // debug hidden at info level
        app.log_level = Level::Debug;
        assert_eq!(app.visible_log(), vec![0, 1, 2]);
        app.log_filter = Some("FORWARD".into()); // case-insensitive
        assert_eq!(app.visible_log(), vec![0, 2]);
        app.log_level = Level::Info;
        assert_eq!(app.visible_log(), vec![0, 2]);
    }

    #[test]
    fn log_is_capped_at_500_lines() {
        let mut app = test_app();
        for i in 0..505 {
            handle_event(
                &mut app,
                Event::Log("h".into(), Level::Info, format!("line {i}")),
                &mut None,
            );
        }
        assert_eq!(app.log.len(), 500);
        assert_eq!(app.log[0].2, "line 5");
    }

    #[test]
    fn askpass_queue_caps_at_eight_and_cancels_the_rest() {
        let mut app = test_app();
        app.askpass_max = 10; // out of the way; this tests the queue cap
        let mut cancels = Vec::new();
        for _ in 0..10 {
            let (tx, rx) = std::sync::mpsc::channel();
            handle_event(
                &mut app,
                Event::AskPass("h".into(), "pw?".into(), tx),
                &mut None,
            );
            cancels.push(rx);
        }
        assert!(app.askpass.is_some());
        assert_eq!(app.askpass_queue.len(), 8);
        // the 10th prompt found the queue full and was cancelled
        assert_eq!(cancels[9].try_recv(), Ok(None));
        assert!(cancels[8].try_recv().is_err()); // still pending
    }

    #[test]
    fn askpass_attempts_beyond_limit_are_auto_cancelled() {
        let mut app = test_app(); // default limit 3
        let mut replies = Vec::new();
        for _ in 0..5 {
            let (tx, rx) = std::sync::mpsc::channel();
            handle_event(
                &mut app,
                Event::AskPass("h".into(), "pw?".into(), tx),
                &mut None,
            );
            replies.push(rx);
        }
        // attempts 1..=3 accepted with increasing attempt numbers
        assert_eq!(app.askpass.as_ref().map(|r| r.4), Some(1));
        let attempts: Vec<u32> = app.askpass_queue.iter().map(|r| r.4).collect();
        assert_eq!(attempts, vec![2, 3]);
        // attempts 4 and 5 auto-cancelled, with a warn log line
        assert_eq!(replies[3].try_recv(), Ok(None));
        assert_eq!(replies[4].try_recv(), Ok(None));
        assert!(app
            .log
            .iter()
            .any(|(_, _, m)| m.contains("auto-cancelled (limit 3)")));
    }

    #[test]
    fn askpass_attempt_count_is_per_host() {
        let mut app = test_app();
        for host in ["a", "a", "b"] {
            let (tx, _rx) = std::sync::mpsc::channel();
            handle_event(
                &mut app,
                Event::AskPass(host.into(), "pw?".into(), tx),
                &mut None,
            );
        }
        assert_eq!(
            app.askpass.as_ref().map(|r| (r.0.as_str(), r.4)),
            Some(("a", 1))
        );
        let queued: Vec<(&str, u32)> = app
            .askpass_queue
            .iter()
            .map(|r| (r.0.as_str(), r.4))
            .collect();
        assert_eq!(queued, vec![("a", 2), ("b", 1)]);
    }

    #[test]
    fn config_event_updates_icons_level_notify_and_askpass_max() {
        let mut app = test_app();
        handle_event(
            &mut app,
            Event::Config(crate::watcher::ConfigUpdate {
                icons: Some(true),
                log_level: Some("debug".into()),
                notify: Some(true),
                askpass_max: Some(7),
                ..Default::default()
            }),
            &mut None,
        );
        assert!(app.icons);
        assert_eq!(app.log_level, Level::Debug);
        assert!(app.notify);
        assert_eq!(app.askpass_max, 7);
        // invalid values are ignored; None fields leave state alone
        handle_event(
            &mut app,
            Event::Config(crate::watcher::ConfigUpdate {
                log_level: Some("trace".into()),
                ..Default::default()
            }),
            &mut None,
        );
        assert_eq!(app.log_level, Level::Debug);
        assert!(app.notify);
        assert_eq!(app.askpass_max, 7);
    }

    #[test]
    fn actions_height_defaults_scale_and_drag_clamps() {
        assert_eq!(default_actions_height(12), 4);
        assert_eq!(default_actions_height(20), 5);
        assert_eq!(default_actions_height(40), 10);
        let mut app = test_app();
        app.right_column_height = 30;
        app.actions_area = ratatui::layout::Rect::new(80, 0, 42, 8);
        // top border at row 0, bottom at row 8 -> drag to row - impossible;
        // move panel to y=10 for realistic math
        app.actions_area = ratatui::layout::Rect::new(80, 10, 42, 8);
        set_actions_height_at(&mut app, 8);
        assert_eq!(app.actions_height_override, Some(10));
        set_actions_height_at(&mut app, 17);
        assert_eq!(app.actions_height_override, Some(4)); // min clamp
        set_actions_height_at(&mut app, 1);
        assert_eq!(app.actions_height_override, Some(17)); // max leaves inspector >=10
        app.actions_area = ratatui::layout::Rect::new(80, 17, 42, 4);
        app.mouse = Some((85, 17));
        assert!(in_actions_resize_grab_zone(&app, 85, 17));
        assert!(!in_actions_resize_grab_zone(&app, 10, 17));
    }

    #[test]
    fn endpoint_validation_helpers() {
        assert!(valid_ipv4("127.0.0.1"));
        assert!(valid_ipv4("0.0.0.0"));
        assert!(!valid_ipv4("999.1.1.1"));
        assert!(!valid_ipv4("1.2.3"));
        assert!(valid_hostname("localhost"));
        assert!(valid_hostname("dev-box.internal"));
        assert!(!valid_hostname("-bad.example"));
        assert!(valid_bind("0.0.0.0"));
        assert!(valid_bind("127.0.0.1"));
        assert!(valid_bind("[::1]"));
        assert!(!valid_bind("999.1.1.1"));
        assert!(valid_remote_host("localhost"));
        assert!(!valid_remote_host("999.1.1.1"));
    }
}
