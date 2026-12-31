//! ratatui frontend: forwards list, log, footer status line.
//!
//! Split into submodules: `app` (state + watcher-event handling),
//! `input` (keyboard/mouse), `render` (all drawing). This file owns the
//! terminal lifecycle and the main UI loop only.

mod actions;
mod app;
mod input;
mod render;

pub(crate) use app::fmt_time;

use crate::watcher::{Command, Event, Level};
use app::{parse_level, App, SortMode, ACCENT};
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
    _default_view: Option<String>,
    default_level: Option<String>,
    start_in_browser: bool,
    rx: Receiver<Event>,
    tx: Vec<(String, Sender<Command>)>,
    mut spawn_host: impl FnMut(String) -> Option<Sender<Command>>,
    mut spawn_update: impl FnMut(Option<crate::update::Release>),
) -> io::Result<()> {
    let mut tx: BTreeMap<String, Sender<Command>> = tx.into_iter().collect();
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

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
        table_offset: 0,
        usage: actions::load_usage(),
        regions: Vec::new(),
        hover: None,
        help_sel: 0,
        auto_update: cfg.auto_update,
        view_titles: cfg.view_titles,
        update_status: None,
        update_modal: None,
        update_skipped: crate::update::load_skipped(),
        pending_install: None,
        pending_update_check: false,
        context_menu: None,
        show_details: false,
        detail_scroll: 0,
        modal_area: Default::default(),
        actions_scroll: 0,
        actions_height_override: None,
        actions_area: ratatui::layout::Rect::default(),
        right_column_height: 0,
        hosts_state: Default::default(),
        host_filter: None,
        hosts_area: ratatui::layout::Rect::default(),
        icons: cfg.icons,
        inspect_overlay: false,
        log_level: default_level
            .as_deref()
            .and_then(parse_level)
            .unwrap_or(Level::Info),
        log_scroll: 0,
        confirm_drop: None,
        add_modal: None,
        confirm_stop: None,
        flash: None,
        log_height_override: None,
        show_help: false,
        show_settings: false,
        settings_sel: 0,
        notify: cfg.notify,
        askpass_max: crate::config::askpass_max(&cfg),
        askpass_counts: BTreeMap::new(),
        view: if start_in_browser {
            app::View::Hosts
        } else {
            app::View::Ports
        },
        view_menu: None,
        view_anchor: (0, 0),
        pending_connect: None,
        port_entries: BTreeMap::new(),
        explorer_sort: app::ExplorerSort::Port,
        ssh_hosts: crate::sshconfig::parse(),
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
        filter_target: app::FilterTarget::Forwards,
        log_filter: None,
        focus: app::Focus::Forwards,
        log_cursor: None,
        show_log_detail: false,
        palette: None,
        askpass: None,
        askpass_queue: VecDeque::new(),
        rates: BTreeMap::new(),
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
    // event-driven rendering: draw immediately when input or watcher events
    // arrive; otherwise redraw on a slow heartbeat for the uptime/flash
    // timers. `dirty` marks "something changed since the last draw".
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    'ui: loop {
        // block briefly for terminal input: keystrokes are handled (and
        // drawn) the moment they arrive instead of after a fixed sleep;
        // watcher events are picked up on the next wake at the latest
        let got_input = event::poll(Duration::from_millis(30)).unwrap_or(false);

        let mut dirty = false;

        // cap the drain: a logging storm must not starve keyboard/mouse
        // processing — leftovers wait for the next wake
        let mut drained = 0;
        loop {
            if drained >= 500 {
                break; // leftovers wait for the next wake
            }
            let Ok(ev) = rx.try_recv() else { break };
            drained += 1;
            app::handle_event(&mut app, ev, &mut log_file);
            dirty = true;
        }

        if got_input {
            dirty = true;
            while event::poll(Duration::from_millis(0)).unwrap_or(false) {
                match event::read() {
                    Ok(TermEvent::Mouse(m)) => match input::handle_mouse(&mut app, m) {
                        Some(input::MouseOutcome::Action(id)) => {
                            if input::execute_palette(&mut app, &mut tx, &mut spawn_host, id) {
                                break 'ui;
                            }
                        }
                        Some(input::MouseOutcome::Key(code)) => {
                            let key = crossterm::event::KeyEvent::new(
                                code,
                                crossterm::event::KeyModifiers::NONE,
                            );
                            if input::handle_key(&mut app, key, &mut tx, &mut spawn_host) {
                                break 'ui;
                            }
                        }
                        None => {}
                    },
                    Ok(TermEvent::Key(key))
                        if input::handle_key(&mut app, key, &mut tx, &mut spawn_host) =>
                    {
                        break 'ui;
                    }
                    _ => {}
                }
            }
        }

        if app.pending_update_check {
            app.pending_update_check = false;
            spawn_update(None);
        }
        if let Some(release) = app.pending_install.take() {
            spawn_update(Some(release));
        }

        // heartbeat: uptime counters, flash expiry and spinners still need
        // periodic repaints even when nothing happens
        let heartbeat = if app.needs_animation() {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(500)
        };
        if !dirty && last_draw.elapsed() < heartbeat {
            continue;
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
        last_draw = Instant::now();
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
