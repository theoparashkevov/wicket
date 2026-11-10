//! ratatui frontend: forwards list, log, footer status line.

use crate::watcher::{Command, Event, Forward, Health, Level};
use crossterm::event::{
    self, Event as TermEvent, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Terminal;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

const ACCENT: Color = Color::Rgb(94, 234, 212); // #5eead4
const MUTED: Color = Color::Rgb(120, 128, 138);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Compact,
    Normal,
    Detailed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    /// by host, then port (default)
    Port,
    /// by host, then age (oldest first)
    Age,
    /// by port across all hosts
    PortGlobal,
}

impl SortMode {
    fn next(self) -> Self {
        match self {
            SortMode::Port => SortMode::Age,
            SortMode::Age => SortMode::PortGlobal,
            SortMode::PortGlobal => SortMode::Port,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortMode::Port => "host/port",
            SortMode::Age => "age",
            SortMode::PortGlobal => "port",
        }
    }
}

impl ViewMode {
    fn next(self) -> Self {
        match self {
            ViewMode::Compact => ViewMode::Normal,
            ViewMode::Normal => ViewMode::Detailed,
            ViewMode::Detailed => ViewMode::Compact,
        }
    }

    fn prev(self) -> Self {
        match self {
            ViewMode::Compact => ViewMode::Detailed,
            ViewMode::Normal => ViewMode::Compact,
            ViewMode::Detailed => ViewMode::Normal,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ViewMode::Compact => "compact",
            ViewMode::Normal => "normal",
            ViewMode::Detailed => "detailed",
        }
    }

    fn parse(s: &str) -> Option<Self> {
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
struct Entry {
    host: String,
    fwd: Forward,
}

/// a pending ssh password/passphrase request: host, prompt, typed input,
/// reply channel (Some(secret) submits, None cancels)
type AskPassReq = (String, String, String, Sender<Option<String>>);

struct App {
    entries: Vec<Entry>,
    /// per-host health state
    masters: BTreeMap<String, Health>,
    /// per-host pause state
    paused: BTreeMap<String, bool>,
    /// per-host previous snapshot ports (for flash detection)
    prev_ports: BTreeMap<String, Vec<u16>>,
    /// per-host startup SSH context
    contexts: BTreeMap<String, (Option<String>, String)>,
    /// per-host poll interval (from Event::Meta)
    polls: BTreeMap<String, u64>,
    log: Vec<(Level, String, String)>,
    list_state: ListState,
    view: ViewMode,
    log_level: Level,
    /// log scroll offset from the tail; 0 = follow new lines
    log_scroll: u16,
    /// pending drop confirmation: (host, port) awaiting a y/n answer
    confirm_drop: Option<(String, u16)>,
    /// transient banner: (text, color, when it was set); auto-clears
    flash: Option<(String, Color, Instant)>,
    /// user-resized log height; None = follow the view mode default
    log_height_override: Option<u16>,
    /// whether the keybind help popup is visible
    show_help: bool,
    /// settings panel (F2): editable runtime knobs
    show_settings: bool,
    /// selected row in the settings panel
    settings_sel: usize,
    /// desktop-notification switch (mirrored to all watchers via Command)
    notify: bool,
    /// ssh config host browser view (replaces the forwards list)
    show_hosts: bool,
    /// parsed ~/.ssh/config entries for the browser
    ssh_hosts: Vec<crate::sshconfig::HostEntry>,
    /// terminal height at last layout, for mouse-drag resize math
    term_height: u16,
    /// last known mouse position (column, row), for hover feedback
    mouse: Option<(u16, u16)>,
    /// true while the log-border resize drag is active
    resize_drag: bool,
    /// main list panel geometry at last render (for mouse hit-testing)
    list_area: ratatui::layout::Rect,
    /// log panel geometry at last render (for mouse hit-testing)
    log_area: ratatui::layout::Rect,
    /// forward list sort order
    sort: SortMode,
    /// substring filter on host/port/remote; None = show all
    filter: Option<String>,
    /// in-progress filter text being typed at the prompt
    filter_input: Option<String>,
    /// active ssh password/passphrase popup (swallows keys until answered)
    askpass: Option<AskPassReq>,
    /// further prompts queued behind the active one
    askpass_queue: VecDeque<AskPassReq>,
}

pub fn run(
    default_view: Option<String>,
    default_level: Option<String>,
    start_in_browser: bool,
    rx: Receiver<Event>,
    tx: Vec<(String, Sender<Command>)>,
    mut spawn_host: impl FnMut(String) -> Option<Sender<Command>>,
) -> io::Result<()> {
    let mut tx: BTreeMap<String, Sender<Command>> = tx.into_iter().collect();
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    if let Some(v) = &default_view {
        if ViewMode::parse(v).is_none() {
            eprintln!("wicket: unknown view mode `{v}` (compact|normal|detailed), using normal");
        }
    }
    if let Some(l) = &default_level {
        if parse_level(l).is_none() {
            eprintln!("wicket: unknown log level `{l}` (debug|info|warn), using info");
        }
    }

    let mut app = App {
        entries: Vec::new(),
        masters: BTreeMap::new(),
        paused: BTreeMap::new(),
        prev_ports: BTreeMap::new(),
        contexts: BTreeMap::new(),
        polls: BTreeMap::new(),
        log: Vec::new(),
        list_state: ListState::default(),
        view: default_view
            .as_deref()
            .and_then(ViewMode::parse)
            .unwrap_or(ViewMode::Normal),
        log_level: default_level
            .as_deref()
            .and_then(parse_level)
            .unwrap_or(Level::Info),
        log_scroll: 0,
        confirm_drop: None,
        flash: None,
        log_height_override: None,
        show_help: false,
        show_settings: false,
        settings_sel: 0,
        notify: crate::config::load().notify,
        show_hosts: start_in_browser,
        ssh_hosts: crate::sshconfig::parse(),
        term_height: 0,
        mouse: None,
        resize_drag: false,
        list_area: ratatui::layout::Rect::default(),
        log_area: ratatui::layout::Rect::default(),
        sort: SortMode::Port,
        filter: None,
        filter_input: None,
        askpass: None,
        askpass_queue: VecDeque::new(),
    };
    if start_in_browser && !app.ssh_hosts.is_empty() {
        app.flash = Some((
            format!(
                "no host given — pick one below · {} in ~/.ssh/config",
                app.ssh_hosts.len()
            ),
            ACCENT,
            Instant::now(),
        ));
    }

    // best-effort file logging: every log line is mirrored to a per-run
    // timestamped file in the state dir
    let mut log_file = crate::config::open_log_file();
    if let Some((path, f)) = log_file.as_mut() {
        use std::io::Write;
        let _ = writeln!(
            f,
            "[{}] [wicket] info: TUI started, logging to {}",
            fmt_time(),
            path.display()
        );
    }

    // set on draw failure; the loop breaks and the error is returned AFTER
    // the terminal has been restored
    let mut fatal = None;
    'ui: loop {
        // cap the drain: a logging storm must not starve keyboard/mouse
        // processing — leftovers wait for the next tick (~8fps)
        let mut drained = 0;
        loop {
            if drained >= 500 {
                break; // leftovers wait for the next tick
            }
            let Ok(ev) = rx.try_recv() else { break };
            drained += 1;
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
                        Some(i) if i >= n => {
                            app.list_state
                                .select(if n == 0 { None } else { Some(n - 1) })
                        }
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

        while event::poll(Duration::from_millis(0)).unwrap_or(false) {
            let term_ev = event::read();
            if let Ok(TermEvent::Mouse(m)) = term_ev {
                use crossterm::event::MouseButton;
                // askpass popup swallows all clicks
                if app.askpass.is_some() {
                    continue;
                }
                // settings panel swallows clicks
                if app.show_settings {
                    continue;
                }
                // popups swallow clicks: help closes, drop confirms
                if app.show_help {
                    if matches!(m.kind, MouseEventKind::Down(_)) {
                        app.show_help = false;
                    }
                    continue;
                }
                if app.confirm_drop.is_some() {
                    if matches!(m.kind, MouseEventKind::Down(_)) {
                        app.confirm_drop = None;
                    }
                    continue;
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
                        if !app.log_area.is_empty() && in_resize_grab_zone(&app, m.row) =>
                    {
                        app.resize_drag = true;
                        set_log_height_at(&mut app, m.row);
                    }
                    // once a resize drag is active, follow the cursor anywhere
                    // (it will be over the list panel when growing the log)
                    MouseEventKind::Drag(_) if app.resize_drag => {
                        set_log_height_at(&mut app, m.row);
                    }
                    _ => {}
                }
                continue;
            }
            if let Ok(TermEvent::Key(key)) = term_ev {
                if key.kind != KeyEventKind::Press {
                    continue;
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
                        KeyCode::Left => change_setting(&mut app, &tx, -1),
                        KeyCode::Right | KeyCode::Enter => change_setting(&mut app, &tx, 1),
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
                        break 'ui;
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
                                            fmt_time(),
                                            format!("could not start watcher for {alias}"),
                                        )),
                                    }
                                } else {
                                    app.flash = Some((
                                        format!("already watching {alias}"),
                                        MUTED,
                                        Instant::now(),
                                    ));
                                }
                            }
                        }
                    }
                    KeyCode::Char('[') => {
                        let cur = effective_log_height(&app);
                        if cur > 3 {
                            app.log_height_override = Some(cur - 1);
                        }
                    }
                    KeyCode::Char(']') => {
                        let cur = effective_log_height(&app);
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
                                    fmt_time(),
                                    format!("copied to clipboard: {cmd}"),
                                )),
                                Err(e) => app.log.push((
                                    Level::Warn,
                                    fmt_time(),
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
            }
        }

        if let Err(e) = terminal.draw(|f| ui(f, &mut app)) {
            // cancel pending prompts so blocked ssh processes fail fast;
            // unwind via break so the terminal is ALWAYS restored — a raw
            // alternate-screen shell looks exactly like a frozen app
            if let Some((_, _, _, reply)) = app.askpass.take() {
                let _ = reply.send(None);
            }
            for (_, _, _, reply) in app.askpass_queue.drain(..) {
                let _ = reply.send(None);
            }
            fatal = Some(e);
            break 'ui;
        }
        std::thread::sleep(Duration::from_millis(120)); // ~8fps so elapsed timers tick
    }

    // restore the terminal on every exit path (error included)
    let restore = disable_raw_mode().and_then(|()| {
        execute!(
            terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture
        )
    });
    let _ = terminal.show_cursor();
    restore?;
    if let Some(e) = fatal {
        return Err(e);
    }
    Ok(())
}

fn effective_log_height(app: &App) -> u16 {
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
fn in_resize_grab_zone(app: &App, row: u16) -> bool {
    resize_border_row(app).is_some_and(|r| row.abs_diff(r) <= 1)
}

/// mouse is hovering the resize grab zone (and not currently dragging)
fn resize_hover(app: &App) -> bool {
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
fn set_log_height_at(app: &mut App, row: u16) {
    let log_bottom = app.term_height.saturating_sub(1); // footer row
    if row + 1 >= log_bottom {
        return;
    }
    let max = app.term_height.saturating_sub(8).max(3);
    app.log_height_override = Some((log_bottom - row - 1).clamp(3, max));
}

impl App {
    /// indices into `entries` that pass the filter, in display order
    fn visible(&self) -> Vec<usize> {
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
    fn active_list_len(&self) -> usize {
        if self.show_hosts {
            self.ssh_hosts.len()
        } else {
            self.visible().len()
        }
    }

    /// the forward entry currently selected in the (possibly filtered) list
    fn selected_entry(&self) -> Option<&Entry> {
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

fn whoami() -> String {
    std::env::var("USER").unwrap_or_else(|_| "?".into())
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

fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn parse_level(s: &str) -> Option<Level> {
    match s {
        "debug" => Some(Level::Debug),
        "info" | "" => Some(Level::Info),
        "warn" => Some(Level::Warn),
        _ => None,
    }
}

fn level_color(level: Level) -> Color {
    match level {
        Level::Debug => MUTED,
        Level::Info => Color::White,
        Level::Warn => Color::Yellow,
    }
}

fn ui(f: &mut ratatui::Frame, app: &mut App) {
    app.term_height = f.area().height;
    let area = f.area();
    // small-terminal degradation: below ~80x24 drop to a minimal layout —
    // full-width list, tiny log, no side-by-side anything
    let small = area.width < 80 || area.height < 24;
    let show_log = !small && app.view != ViewMode::Compact;
    let log_height = if small { 3 } else { effective_log_height(app) };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
            Constraint::Length(log_height),
            Constraint::Length(1),
        ])
        .split(area);
    app.list_area = chunks[0];
    app.log_area = if show_log {
        chunks[1]
    } else {
        Default::default()
    };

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
                ListItem::new(Line::from(spans))
            })
            .collect()
    } else {
        let vis = app.visible();
        let view = if small { ViewMode::Compact } else { app.view };
        vis.iter()
            .map(|&i| {
                let e = &app.entries[i];
                let host = &e.host;
                let fwd = &e.fwd;
                let warn = fwd
                    .error
                    .as_ref()
                    .map(|_| Span::styled("⚠ ", Style::default().fg(Color::Yellow)));
                let rev = fwd
                    .reverse
                    .then(|| Span::styled("⇤R ", Style::default().fg(Color::LightBlue)));
                let local = format!("{}:{}", fwd.bind, fwd.port);
                let remote = format!("{host}:{}", fwd.remote);
                let arrow = if fwd.reverse { "<-" } else { "->" };
                let mut line = match view {
                    ViewMode::Compact => Line::from(vec![
                        Span::styled(format!("{host} "), Style::default().fg(MUTED)),
                        Span::styled(format!(":{:<5}", fwd.port), Style::default().fg(ACCENT)),
                        Span::styled(fmt_elapsed(fwd.since.elapsed()), Style::default().fg(MUTED)),
                    ]),
                    ViewMode::Normal => Line::from(vec![
                        Span::styled(format!("{host} "), Style::default().fg(MUTED)),
                        Span::styled(format!(":{:<5}", fwd.port), Style::default().fg(ACCENT)),
                        Span::raw(format!("{local} ")),
                        Span::styled(arrow, Style::default().fg(MUTED)),
                        Span::raw(format!(" {remote}  ")),
                        Span::styled(fmt_elapsed(fwd.since.elapsed()), Style::default().fg(MUTED)),
                    ]),
                    ViewMode::Detailed => {
                        let mut spans = vec![
                            Span::styled(format!("{host} "), Style::default().fg(MUTED)),
                            Span::styled(format!(":{:<5}", fwd.port), Style::default().fg(ACCENT)),
                            Span::raw(format!("{local} ")),
                            Span::styled(arrow, Style::default().fg(MUTED)),
                            Span::raw(format!(" {remote}  ")),
                            Span::styled(
                                format!("⏱ {}  ", fmt_elapsed(fwd.since.elapsed())),
                                Style::default().fg(MUTED),
                            ),
                        ];
                        if fwd.attempts > 1 {
                            spans.push(Span::raw(format!("↻ {} attempts  ", fwd.attempts)));
                        }
                        if let Some(n) = fwd.conns {
                            spans.push(Span::raw(format!("⧉ {n} conn  ")));
                        }
                        if let Some(d) = fwd.last_error {
                            spans.push(Span::styled(
                                format!("last error {}  ", fmt_elapsed(d)),
                                Style::default().fg(Color::Yellow),
                            ));
                        }
                        spans.push(Span::styled(fwd.spec(), Style::default().fg(MUTED)));
                        Line::from(spans)
                    }
                };
                if let Some(w) = warn {
                    line.spans.insert(0, w);
                }
                if let Some(r) = rev {
                    line.spans.insert(0, r);
                }
                ListItem::new(line)
            })
            .collect()
    };

    let title = if app.show_hosts {
        format!(
            " ssh hosts · {} in ~/.ssh/config · Enter watch · s back ",
            app.ssh_hosts.len()
        )
    } else {
        let mut title = format!(
            " forwards · {} active across {} host(s) [{}] ",
            app.entries.len(),
            app.masters.len(),
            app.view.label()
        );
        if app.sort != SortMode::Port {
            title.push_str(&format!("⇅:{} ", app.sort.label()));
        }
        if let Some(f) = &app.filter {
            title.push_str(&format!("⌕\"{f}\" "));
        }
        if app.filter.is_some() || app.sort != SortMode::Port {
            title.push_str("(Esc clear) ");
        }
        title
    };

    let list = List::new(items)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT)),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("  ");
    f.render_stateful_widget(list, chunks[0], &mut app.list_state);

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
        let visible: Vec<Line> = app
            .log
            .iter()
            .filter(|(l, _, _)| *l >= app.log_level)
            .map(|(l, t, m)| {
                Line::from(vec![
                    Span::styled(
                        format!("{t} {:<5} ", format!("{l:?}").to_lowercase()),
                        Style::default().fg(level_color(*l)),
                    ),
                    Span::raw(m),
                ])
            })
            .collect();
        let inner_height = chunks[1].height.saturating_sub(2) as usize;
        let max_scroll = visible.len().saturating_sub(inner_height) as u16;
        app.log_scroll = app.log_scroll.min(max_scroll);
        let scrolled = app.log_scroll > 0;
        let mut title = format!(
            " log [{}]{} ",
            format!("{:?}", app.log_level).to_lowercase(),
            if scrolled { " · scrolled" } else { "" }
        );
        let border_color = if app.resize_drag {
            title.push_str("⇕ resize ");
            Color::Green
        } else if resize_hover(app) {
            title.push_str("⇕ drag ");
            Color::Yellow
        } else {
            MUTED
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

    if let Some((host, port)) = &app.confirm_drop {
        let prompt = Line::from(vec![
            Span::styled(
                " drop ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            ),
            Span::raw(format!(" {host}:{port} ?  ")),
            Span::styled(" y ", Style::default().fg(ACCENT)),
            Span::raw("confirm · "),
            Span::styled(" any other key ", Style::default().fg(ACCENT)),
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
    for (host, health) in &app.masters {
        let (dot, color) = match health {
            Health::Up => ("●", Color::Green),
            Health::Degraded => ("●", Color::Yellow),
            Health::Down => ("●", Color::Red),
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
        Span::raw(format!("[{}] ", app.view.label())),
        Span::raw(format!(
            "[{}]",
            format!("{:?}", app.log_level).to_lowercase()
        )),
    ]);
    if let Some(f) = &app.filter {
        spans.extend([
            Span::raw(" filter:"),
            Span::styled(format!("\"{f}\""), Style::default().fg(ACCENT)),
        ]);
    }
    spans.extend([
        Span::raw(" · "),
        Span::styled(" q ", Style::default().fg(ACCENT)),
        Span::raw("quit · "),
        Span::styled("↑↓/jk", Style::default().fg(ACCENT)),
        Span::raw(" select · "),
        Span::styled(" d ", Style::default().fg(ACCENT)),
        Span::raw("drop · "),
        Span::styled(" c ", Style::default().fg(ACCENT)),
        Span::raw("copy · "),
        Span::styled(" m ", Style::default().fg(ACCENT)),
        Span::raw("master · "),
        Span::styled(" p ", Style::default().fg(ACCENT)),
        Span::raw("pause · "),
        Span::styled(" v ", Style::default().fg(ACCENT)),
        Span::raw("view · "),
        Span::styled(" / ", Style::default().fg(ACCENT)),
        Span::raw("filter · "),
        Span::styled(" S ", Style::default().fg(ACCENT)),
        Span::raw("sort · "),
        Span::styled(" +/- ", Style::default().fg(ACCENT)),
        Span::raw("verbosity · "),
        Span::styled(" ? ", Style::default().fg(ACCENT)),
        Span::raw("help"),
    ]);
    f.render_widget(Paragraph::new(Line::from(spans)), chunks[2]);

    if app.show_help {
        render_help(f);
    }
    if app.show_settings {
        render_settings(f, app);
    }
    if let Some((host, prompt, input, _)) = &app.askpass {
        render_askpass(f, host, prompt, input, !app.askpass_queue.is_empty());
    }
}

fn render_askpass(f: &mut ratatui::Frame, host: &str, prompt: &str, input: &str, queued: bool) {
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
        "settings panel (view, log level, notifications, pause all)",
    ),
    ("d", "drop selected forward (asks y/n)"),
    ("c or y", "copy selected forward's ssh -L/-R command"),
    ("m", "restart selected host's master connection"),
    ("p", "pause/resume polling the selected host"),
    ("v / Tab", "next view mode (compact → normal → detailed)"),
    ("V / Shift-Tab", "previous view mode"),
    ("+ / -", "raise/lower log verbosity (debug/info/warn)"),
    ("PgUp/PgDown", "scroll the log"),
    ("g / G", "jump to oldest/newest log line"),
    ("[ / ]", "shrink/grow the log panel"),
    (
        "drag (mouse)",
        "resize the log panel (border glows yellow, green while dragging)",
    ),
    ("click / wheel", "select + scroll the list and log"),
    ("s", "toggle the ~/.ssh/config host browser"),
    ("S", "cycle sort order (host/port → age → port)"),
    ("/ or f", "filter forwards (host/port/substring)"),
    ("Esc (with filter)", "clear the active filter"),
    ("Enter (in browser)", "start watching the selected host"),
    ("Esc", "reset panel size, cancel prompts, close help"),
    ("?", "toggle this help"),
    ("q", "quit (forwards survive via ControlPersist)"),
];

/// number of editable rows in the settings panel
const SETTINGS_ROWS: usize = 4;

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
        ("view", format!("‹ {} ›", app.view.label())),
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
