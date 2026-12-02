//! TUI application state: the `App` struct, view/sort modes, layout math,
//! and the handler that folds watcher `Event`s into state.

use crate::watcher::{Event, Forward, Health, Level};
use ratatui::style::Color;
use ratatui::widgets::ListState;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

pub(super) const ACCENT: Color = Color::Rgb(94, 234, 212); // #5eead4
pub(super) const MUTED: Color = Color::Rgb(120, 128, 138);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewMode {
    Compact,
    Normal,
    Detailed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SortMode {
    /// by host, then port (default)
    Port,
    /// by host, then age (oldest first)
    Age,
    /// by port across all hosts
    PortGlobal,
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

impl ViewMode {
    pub(super) fn next(self) -> Self {
        match self {
            ViewMode::Compact => ViewMode::Normal,
            ViewMode::Normal => ViewMode::Detailed,
            ViewMode::Detailed => ViewMode::Compact,
        }
    }

    pub(super) fn prev(self) -> Self {
        match self {
            ViewMode::Compact => ViewMode::Detailed,
            ViewMode::Normal => ViewMode::Compact,
            ViewMode::Detailed => ViewMode::Normal,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            ViewMode::Compact => "compact",
            ViewMode::Normal => "normal",
            ViewMode::Detailed => "detailed",
        }
    }

    pub(super) fn parse(s: &str) -> Option<Self> {
        match s {
            "compact" => Some(ViewMode::Compact),
            "normal" | "" => Some(ViewMode::Normal),
            "detailed" => Some(ViewMode::Detailed),
            _ => None,
        }
    }
}

/// A forward bound to the host it was discovered on.
#[derive(Clone)]
pub(super) struct Entry {
    pub(super) host: String,
    pub(super) fwd: Forward,
}

/// a pending ssh password/passphrase request: host, prompt, typed input,
/// reply channel (Some(secret) submits, None cancels)
pub(super) type AskPassReq = (String, String, String, Sender<Option<String>>);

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
    pub(super) view: ViewMode,
    pub(super) log_level: Level,
    /// log scroll offset from the tail; 0 = follow new lines
    pub(super) log_scroll: u16,
    /// pending drop confirmation: (host, port) awaiting a y/n answer
    pub(super) confirm_drop: Option<(String, u16)>,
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
    /// ssh config host browser view (replaces the forwards list)
    pub(super) show_hosts: bool,
    /// parsed ~/.ssh/config entries for the browser
    pub(super) ssh_hosts: Vec<crate::sshconfig::HostEntry>,
    /// terminal height at last layout, for mouse-drag resize math
    pub(super) term_height: u16,
    /// last known mouse position (column, row), for hover feedback
    pub(super) mouse: Option<(u16, u16)>,
    /// true while the log-border resize drag is active
    pub(super) resize_drag: bool,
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
    /// active ssh password/passphrase popup (swallows keys until answered)
    pub(super) askpass: Option<AskPassReq>,
    /// further prompts queued behind the active one
    pub(super) askpass_queue: VecDeque<AskPassReq>,
}

pub(super) fn effective_log_height(app: &App) -> u16 {
    app.log_height_override.unwrap_or(match app.view {
        ViewMode::Compact => 0,
        ViewMode::Normal => 8,
        ViewMode::Detailed => 16,
    })
}

/// row of the draggable border between list and log panels, if any
fn resize_border_row(app: &App) -> Option<u16> {
    if app.log_area.is_empty() {
        return None;
    }
    let log_bottom = app.term_height.saturating_sub(1); // footer row
    Some(log_bottom.saturating_sub(effective_log_height(app)))
}

/// is `row` within the ±1 grab zone of the resize border?
pub(super) fn in_resize_grab_zone(app: &App, row: u16) -> bool {
    resize_border_row(app).is_some_and(|r| row.abs_diff(r) <= 1)
}

/// mouse is hovering the resize grab zone (and not currently dragging)
pub(super) fn resize_hover(app: &App) -> bool {
    if app.resize_drag {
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

    /// length of whichever list the main panel is showing
    pub(super) fn active_list_len(&self) -> usize {
        if self.show_hosts {
            self.ssh_hosts.len()
        } else {
            self.visible().len()
        }
    }

    /// the forward entry currently selected in the (possibly filtered) list
    pub(super) fn selected_entry(&self) -> Option<&Entry> {
        if self.show_hosts {
            return None;
        }
        let vis = self.visible();
        self.list_state
            .selected()
            .and_then(|i| vis.get(i))
            .map(|&i| &self.entries[i])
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

            let n = if app.show_hosts {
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
        }
        Event::Master(host, health) => {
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
        }
        Event::Context(host, inbound, role) => {
            app.contexts.insert(host, (inbound, role));
        }
        Event::Meta(host, secs) => {
            app.polls.insert(host, secs);
        }
        Event::Config(view, level) => {
            if let Some(v) = view {
                if let Some(mode) = ViewMode::parse(&v) {
                    app.view = mode;
                }
            }
            if let Some(l) = level {
                if let Some(level) = parse_level(&l) {
                    app.log_level = level;
                }
            }
        }
        Event::AskPass(host, prompt, reply) => {
            let req = (host, prompt, String::new(), reply);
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
