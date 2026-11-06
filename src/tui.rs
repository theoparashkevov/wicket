//! ratatui frontend: forwards list, log, footer status line.

use crate::watcher::{Command, Event, Forward};
use crossterm::event::{self, Event as TermEvent, KeyCode, KeyEventKind};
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
use std::io;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

const ACCENT: Color = Color::Rgb(94, 234, 212); // #5eead4
const MUTED: Color = Color::Rgb(120, 128, 138);

struct App {
    host: String,
    forwards: Vec<Forward>,
    log: Vec<String>,
    list_state: ListState,
    paused: bool,
    master: bool,
}

pub fn run(host: String, rx: Receiver<Event>, tx: Sender<Command>) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let mut app = App {
        host,
        forwards: Vec::new(),
        log: Vec::new(),
        list_state: ListState::default(),
        paused: false,
        master: false,
    };

    'ui: loop {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::Log(m) => {
                    app.log.push(m);
                    if app.log.len() > 200 {
                        app.log.remove(0);
                    }
                }
                Event::Snapshot(fs) => {
                    app.forwards = fs;
                    let n = app.forwards.len();
                    match app.list_state.selected() {
                        Some(i) if i >= n => {
                            app.list_state
                                .select(if n == 0 { None } else { Some(n - 1) })
                        }
                        None if n > 0 => app.list_state.select(Some(0)),
                        _ => {}
                    }
                }
                Event::Master(up) => app.master = up,
            }
        }

        while event::poll(Duration::from_millis(0)).unwrap_or(false) {
            if let Ok(TermEvent::Key(key)) = event::read() {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') => break 'ui,
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !app.forwards.is_empty() {
                            let i = app
                                .list_state
                                .selected()
                                .map_or(0, |i| (i + 1).min(app.forwards.len() - 1));
                            app.list_state.select(Some(i));
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if !app.forwards.is_empty() {
                            let i = app.list_state.selected().map_or(0, |i| i.saturating_sub(1));
                            app.list_state.select(Some(i));
                        }
                    }
                    KeyCode::Char('d') => {
                        if let Some(f) = app.list_state.selected().and_then(|i| app.forwards.get(i))
                        {
                            let _ = tx.send(Command::Drop(f.port));
                        }
                    }
                    KeyCode::Char('m') => {
                        let _ = tx.send(Command::RestartMaster);
                    }
                    KeyCode::Char('p') => {
                        app.paused = !app.paused;
                        let _ = tx.send(Command::TogglePause);
                    }
                    _ => {}
                }
            }
        }

        terminal.draw(|f| ui(f, &mut app))?;
        std::thread::sleep(Duration::from_millis(120)); // ~8fps so elapsed timers tick
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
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

fn ui(f: &mut ratatui::Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
            Constraint::Length(8),
            Constraint::Length(1),
        ])
        .split(f.area());

    let items: Vec<ListItem> = app
        .forwards
        .iter()
        .map(|fwd| {
            ListItem::new(Line::from(vec![
                Span::styled(format!(" :{:<5}", fwd.port), Style::default().fg(ACCENT)),
                Span::raw(format!("localhost:{} ", fwd.port)),
                Span::styled("->", Style::default().fg(MUTED)),
                Span::raw(format!(" {}:{}  ", app.host, fwd.port)),
                Span::styled(fmt_elapsed(fwd.since.elapsed()), Style::default().fg(MUTED)),
            ]))
        })
        .collect();

    let title = if app.forwards.is_empty() {
        " forwards · none yet — start an app on the remote ".to_string()
    } else {
        format!(" forwards · {} active ", app.forwards.len())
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

    let log = Paragraph::new(app.log.join("\n")).block(
        Block::default()
            .title(" log ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(MUTED)),
    );
    f.render_widget(log, chunks[1]);

    let dot = if app.master {
        Span::styled("●", Style::default().fg(Color::Green))
    } else {
        Span::styled("●", Style::default().fg(Color::Red))
    };
    let footer = Line::from(vec![
        dot,
        Span::raw(format!(" {} ", app.host)),
        if app.paused {
            Span::styled("⏸ paused ", Style::default().fg(Color::Yellow))
        } else {
            Span::raw("")
        },
        Span::styled(" q ", Style::default().fg(ACCENT)),
        Span::raw("quit · "),
        Span::styled("↑↓/jk", Style::default().fg(ACCENT)),
        Span::raw(" select · "),
        Span::styled(" d ", Style::default().fg(ACCENT)),
        Span::raw("drop · "),
        Span::styled(" m ", Style::default().fg(ACCENT)),
        Span::raw("restart master · "),
        Span::styled(" p ", Style::default().fg(ACCENT)),
        Span::raw("pause"),
    ]);
    f.render_widget(Paragraph::new(footer), chunks[2]);
}
