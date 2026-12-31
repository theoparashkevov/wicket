//! Action registry: one list feeds the command palette, the help/actions
//! sheet, the side actions panel and the footer suggestions. Every entry
//! dispatches by re-sending its key equivalent, so guards and prompts stay
//! identical across entry points.
//!
//! Usage counts are persisted best-effort in the wicket state directory so
//! the footer can suggest actions the user actually performs.

use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum ActionId {
    Quit,
    HostBrowser,
    DropForward,
    AddLocal,
    AddReverse,
    AddDynamic,
    DisconnectHost,
    RetryAlt,
    RestartMaster,
    PauseHost,
    CopyCommand,
    OpenBrowser,
    ToggleIcons,
    ToggleFocus,
    CheckForUpdates,
    FilterForwards,
    FilterLog,
    SortNext,
    VerbosityUp,
    VerbosityDown,
    Help,
    Settings,
}

impl ActionId {
    pub fn id_str(self) -> &'static str {
        match self {
            ActionId::Quit => "quit",
            ActionId::HostBrowser => "host_browser",
            ActionId::DropForward => "drop_forward",
            ActionId::AddLocal => "add_local",
            ActionId::AddReverse => "add_reverse",
            ActionId::AddDynamic => "add_dynamic",
            ActionId::DisconnectHost => "disconnect_host",
            ActionId::RetryAlt => "retry_alt",
            ActionId::RestartMaster => "restart_master",
            ActionId::PauseHost => "pause_host",
            ActionId::CopyCommand => "copy_command",
            ActionId::OpenBrowser => "open_browser",
            ActionId::ToggleIcons => "toggle_icons",
            ActionId::ToggleFocus => "toggle_focus",
            ActionId::CheckForUpdates => "check_updates",
            ActionId::FilterForwards => "filter_forwards",
            ActionId::FilterLog => "filter_log",
            ActionId::SortNext => "sort_next",
            ActionId::VerbosityUp => "verbosity_up",
            ActionId::VerbosityDown => "verbosity_down",
            ActionId::Help => "help",
            ActionId::Settings => "settings",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        ACTIONS.iter().find(|a| a.id.id_str() == s).map(|a| a.id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    Forwards,
    Hosts,
    Log,
}

pub struct Action {
    pub name: &'static str,
    pub key: &'static str,
    pub id: ActionId,
    /// contexts where this action is most relevant; empty = everywhere
    pub contexts: &'static [Context],
}

const FWD: &[Context] = &[Context::Forwards];
const LOG: &[Context] = &[Context::Log];
const ANY: &[Context] = &[];

pub const ACTIONS: &[Action] = &[
    Action {
        name: "quit",
        key: "q",
        id: ActionId::Quit,
        contexts: ANY,
    },
    Action {
        name: "host browser (connect/disconnect)",
        key: "s",
        id: ActionId::HostBrowser,
        contexts: ANY,
    },
    Action {
        name: "add local forward (-L)",
        key: "A",
        id: ActionId::AddLocal,
        contexts: FWD,
    },
    Action {
        name: "add dynamic SOCKS proxy (-D)",
        key: "D",
        id: ActionId::AddDynamic,
        contexts: FWD,
    },
    Action {
        name: "add reverse forward (-R)",
        key: "R",
        id: ActionId::AddReverse,
        contexts: FWD,
    },
    Action {
        name: "drop selected forward",
        key: "d",
        id: ActionId::DropForward,
        contexts: FWD,
    },
    Action {
        name: "disconnect host",
        key: "x",
        id: ActionId::DisconnectHost,
        contexts: &[Context::Forwards, Context::Hosts],
    },
    Action {
        name: "retry conflicted forward on free port",
        key: "a",
        id: ActionId::RetryAlt,
        contexts: FWD,
    },
    Action {
        name: "restart master connection",
        key: "m",
        id: ActionId::RestartMaster,
        contexts: FWD,
    },
    Action {
        name: "pause / resume host",
        key: "p",
        id: ActionId::PauseHost,
        contexts: FWD,
    },
    Action {
        name: "copy ssh command / log line",
        key: "c",
        id: ActionId::CopyCommand,
        contexts: FWD,
    },
    Action {
        name: "open in browser",
        key: "o",
        id: ActionId::OpenBrowser,
        contexts: FWD,
    },
    Action {
        name: "toggle Nerd Font process icons",
        key: "I",
        id: ActionId::ToggleIcons,
        contexts: ANY,
    },
    Action {
        name: "switch focus hosts/forwards/log",
        key: "Tab",
        id: ActionId::ToggleFocus,
        contexts: ANY,
    },
    Action {
        name: "check for updates",
        key: "u",
        id: ActionId::CheckForUpdates,
        contexts: ANY,
    },
    Action {
        name: "filter forwards",
        key: "/",
        id: ActionId::FilterForwards,
        contexts: FWD,
    },
    Action {
        name: "filter log messages",
        key: "/ (log)",
        id: ActionId::FilterLog,
        contexts: LOG,
    },
    Action {
        name: "cycle sort order",
        key: "S",
        id: ActionId::SortNext,
        contexts: FWD,
    },
    Action {
        name: "raise log verbosity",
        key: "+",
        id: ActionId::VerbosityUp,
        contexts: LOG,
    },
    Action {
        name: "lower log verbosity",
        key: "-",
        id: ActionId::VerbosityDown,
        contexts: LOG,
    },
    Action {
        name: "action list / keybinds",
        key: "?",
        id: ActionId::Help,
        contexts: ANY,
    },
    Action {
        name: "settings panel",
        key: "F2",
        id: ActionId::Settings,
        contexts: ANY,
    },
];

pub fn matches(input: &str) -> Vec<usize> {
    let needle = input.to_lowercase();
    (0..ACTIONS.len())
        .filter(|&i| ACTIONS[i].name.to_lowercase().contains(&needle))
        .collect()
}

pub fn relevant(a: &Action, ctx: Context) -> bool {
    a.contexts.is_empty() || a.contexts.contains(&ctx)
}

/// indices of `ACTIONS` for a context, most-used first (ties keep table
/// order); global actions are included after context-specific ones
pub fn ranked(ctx: Context, usage: &BTreeMap<ActionId, u32>) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..ACTIONS.len()).collect();
    idx.sort_by(|&a, &b| {
        let aa = &ACTIONS[a];
        let bb = &ACTIONS[b];
        let ka = (
            !relevant(aa, ctx),
            aa.contexts.is_empty(),
            usage.get(&aa.id).copied().unwrap_or(0) == 0,
            std::cmp::Reverse(usage.get(&aa.id).copied().unwrap_or(0)),
            a,
        );
        let kb = (
            !relevant(bb, ctx),
            bb.contexts.is_empty(),
            usage.get(&bb.id).copied().unwrap_or(0) == 0,
            std::cmp::Reverse(usage.get(&bb.id).copied().unwrap_or(0)),
            b,
        );
        ka.cmp(&kb)
    });
    idx
}

/// top suggestions for the footer: relevant actions, most-used first, then
/// the default primary actions. An action used at least once always beats
/// an unused default.
pub fn suggestions(ctx: Context, usage: &BTreeMap<ActionId, u32>, n: usize) -> Vec<usize> {
    ranked(ctx, usage)
        .into_iter()
        .filter(|&i| relevant(&ACTIONS[i], ctx))
        .take(n)
        .collect()
}

pub fn usage_path() -> PathBuf {
    crate::config::log_dir().join("actions")
}

pub fn load_usage() -> BTreeMap<ActionId, u32> {
    load_usage_from(&usage_path())
}

fn load_usage_from(path: &std::path::Path) -> BTreeMap<ActionId, u32> {
    let mut usage = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return usage;
    };
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(id), Some(count)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Some(id), Ok(count)) = (ActionId::from_str(id), count.parse::<u32>()) else {
            continue;
        };
        usage.insert(id, count);
    }
    usage
}

pub fn save_usage(usage: &BTreeMap<ActionId, u32>) {
    save_usage_to(&usage_path(), usage);
}

fn save_usage_to(path: &std::path::Path, usage: &BTreeMap<ActionId, u32>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut text = String::new();
    for (id, count) in usage {
        text.push_str(&format!("{} {count}\n", id.id_str()));
    }
    let _ = std::fs::write(path, text);
}

pub fn record_usage(usage: &mut BTreeMap<ActionId, u32>, id: ActionId) {
    let e = usage.entry(id).or_insert(0);
    *e = e.saturating_add(1);
    save_usage(usage);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_filters_by_substring_case_insensitively() {
        let m = matches("SOCKS");
        assert!(m.iter().any(|&i| ACTIONS[i].id == ActionId::AddDynamic));
        assert!(matches("zzzz").is_empty());
    }

    #[test]
    fn ranked_puts_context_and_usage_first() {
        let mut usage = BTreeMap::new();
        usage.insert(ActionId::AddDynamic, 5);
        let r = ranked(Context::Forwards, &usage);
        assert_eq!(ACTIONS[r[0]].id, ActionId::AddDynamic);
        let r = ranked(Context::Log, &usage);
        assert!(ACTIONS[r[0]].contexts.contains(&Context::Log));
        let last = *r.last().unwrap();
        assert!(!ACTIONS[last].contexts.contains(&Context::Log));
    }

    #[test]
    fn suggestions_are_relevant_and_limited() {
        let s = suggestions(Context::Hosts, &BTreeMap::new(), 3);
        assert_eq!(s.len(), 3);
        for i in s {
            assert!(relevant(&ACTIONS[i], Context::Hosts));
        }
    }

    #[test]
    fn usage_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("wicket-actions-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("actions");
        let mut usage = BTreeMap::new();
        usage.insert(ActionId::AddDynamic, 3);
        usage.insert(ActionId::Quit, 1);
        save_usage_to(&path, &usage);
        let mut loaded = load_usage_from(&path);
        assert_eq!(loaded.remove(&ActionId::AddDynamic), Some(3));
        assert_eq!(loaded.remove(&ActionId::Quit), Some(1));
        assert!(loaded.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_id_round_trip() {
        for a in ACTIONS {
            assert_eq!(ActionId::from_str(a.id.id_str()), Some(a.id));
        }
        assert_eq!(ActionId::from_str("nope"), None);
    }
}
