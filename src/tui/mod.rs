//! ratatui frontend: forwards list, log, footer status line.
//!
//! Split into submodules: `app` (state + watcher-event handling),
//! `input` (keyboard/mouse), `render` (all drawing). This file owns the
//! terminal lifecycle and the main UI loop only.

mod app;
mod input;
mod render;

pub(crate) use app::fmt_time;

use crate::watcher::{Command, Event, Level};
use app::{parse_level, App, SortMode, ViewMode, ACCENT};
use crossterm::event::{self, Event as TermEvent};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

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

    let cfg = crate::config::load();
    let mut app = App {
        entries: Vec::new(),
        masters: BTreeMap::new(),
        paused: BTreeMap::new(),
        prev_ports: BTreeMap::new(),
        contexts: BTreeMap::new(),
        polls: BTreeMap::new(),
        log: Vec::new(),
        list_state: Default::default(),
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
        confirm_stop: None,
        flash: None,
        log_height_override: None,
        show_help: false,
        show_settings: false,
        settings_sel: 0,
        notify: cfg.notify,
        askpass_max: crate::config::askpass_max(&cfg),
        askpass_counts: BTreeMap::new(),
        show_hosts: start_in_browser,
        ssh_hosts: crate::sshconfig::parse(),
        term_height: 0,
        term_width: 0,
        compact_cols: 0,
        compact_col_w: 0,
        mouse: None,
        resize_drag: false,
        last_click: None,
        list_area: ratatui::layout::Rect::default(),
        log_area: ratatui::layout::Rect::default(),
        sort: SortMode::Port,
        filter: None,
        filter_input: None,
        filter_target: app::FilterTarget::Forwards,
        log_filter: None,
        focus: app::Focus::Forwards,
        log_cursor: None,
        show_log_detail: false,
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
            app::handle_event(&mut app, ev, &mut log_file);
        }

        while event::poll(Duration::from_millis(0)).unwrap_or(false) {
            match event::read() {
                Ok(TermEvent::Mouse(m)) => input::handle_mouse(&mut app, m),
                Ok(TermEvent::Key(key))
                    if input::handle_key(&mut app, key, &mut tx, &mut spawn_host) =>
                {
                    break 'ui;
                }
                _ => {}
            }
        }

        if let Err(e) = terminal.draw(|f| render::ui(f, &mut app)) {
            // cancel pending prompts so blocked ssh processes fail fast;
            // unwind via break so the terminal is ALWAYS restored — a raw
            // alternate-screen shell looks exactly like a frozen app
            if let Some((_, _, _, reply, _)) = app.askpass.take() {
                let _ = reply.send(None);
            }
            for (_, _, _, reply, _) in app.askpass_queue.drain(..) {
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
