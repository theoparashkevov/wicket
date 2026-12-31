//! Minimal config file loading: `$XDG_CONFIG_HOME/wicket/config.toml`,
//! falling back to `~/.config/wicket/config.toml`.
//!
//! Deliberately dependency-free. The format is a tiny subset of TOML:
//! one `key = value` per line, `#` comments, optional quotes. Unknown keys
//! and malformed lines are ignored with a warning on stderr so a typo never
//! prevents startup.

use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug)]
pub struct Config {
    pub host: Option<String>,
    /// multiple hosts to watch at once (overrides `host` when non-empty)
    pub hosts: Vec<String>,
    pub poll_secs: Option<u64>,
    /// per-host overrides, e.g. `dev-teo.poll = 3`
    pub host_poll: BTreeMap<String, u64>,
    /// per-host local bind address for forwards
    pub host_bind: BTreeMap<String, String>,
    /// per-host local:remote port maps, e.g. `dev-teo.map = "8080=80"`
    pub host_map: BTreeMap<String, Vec<(u16, u16)>>,
    /// per-host reverse forward allowlist: `dev-teo.remote = "9090=3000"`
    /// means "expose remote port 9090 to local port 3000" (-R)
    pub host_remote: BTreeMap<String, Vec<(u16, u16)>>,
    /// per-host dynamic SOCKS forwards: `dev-teo.dynamic = "1080"` (-D)
    pub host_dynamic: BTreeMap<String, Vec<String>>,
    /// compact | normal | detailed
    pub view: Option<String>,
    /// debug | info | warn
    pub log_level: Option<String>,
    /// only forward these ports (empty = all except excludes)
    pub include: Vec<u16>,
    /// never forward these ports (defaults to [22] when include is empty)
    pub exclude: Vec<u16>,
    /// ports to forward even when no remote listener is present (pinned)
    pub forward_always: Vec<u16>,
    /// send desktop notifications on forward add/drop (default false)
    pub notify: bool,
    /// render Nerd Font icons for process names (default true; `icons = false` = text)
    pub icons: bool,
    /// check GitHub releases for a newer version on startup / demand
    pub auto_update: bool,
    /// show top view/pane title bar
    pub view_titles: bool,
    /// glob of ~/.ssh/config Host aliases to also watch at startup
    /// (e.g. "dev-*"); composable with explicit hosts
    pub import: Option<String>,
    /// max password/passphrase popup attempts per host before further
    /// prompts are auto-cancelled (default 3, clamped to 1..=10)
    pub askpass_max: Option<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            host: None,
            hosts: Vec::new(),
            poll_secs: None,
            host_poll: BTreeMap::new(),
            host_bind: BTreeMap::new(),
            host_map: BTreeMap::new(),
            host_remote: BTreeMap::new(),
            host_dynamic: BTreeMap::new(),
            view: None,
            log_level: None,
            include: Vec::new(),
            exclude: Vec::new(),
            forward_always: Vec::new(),
            notify: false,
            icons: true,
            auto_update: true,
            view_titles: true,
            import: None,
            askpass_max: None,
        }
    }
}

/// default popup attempt limit when the config doesn't set one
pub const ASKPASS_MAX_DEFAULT: u32 = 3;
/// hard ceiling for the popup attempt limit
pub const ASKPASS_MAX_CEILING: u32 = 10;

/// effective popup attempt limit: config value clamped to 1..=10
pub fn askpass_max(cfg: &Config) -> u32 {
    cfg.askpass_max
        .unwrap_or(ASKPASS_MAX_DEFAULT)
        .clamp(1, ASKPASS_MAX_CEILING)
}

pub fn path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("wicket/config.toml");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config/wicket/config.toml");
    }
    PathBuf::from("wicket/config.toml")
}

/// Directory that holds the log files: `$XDG_STATE_HOME/wicket`, falling
/// back to `~/.local/state/wicket` (macOS included — XDG-less but harmless).
pub fn log_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("wicket");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/state/wicket");
    }
    PathBuf::from("wicket")
}

/// `YYYYMMDDHHMMSS` in local time — log filenames must agree with the
/// local-time line prefixes, and the day-based session rollover must
/// happen at local midnight, not UTC midnight.
fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let t = secs as libc::time_t;
    // SAFETY: localtime_r writes to the provided tm and returns either
    // null or a pointer to it; no other thread state is touched.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { !libc::localtime_r(&t, &mut tm).is_null() } {
        return format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        );
    }
    // fall back to hand-rolled UTC (Howard Hinnant's civil-from-days)
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}{mo:02}{d:02}{h:02}{m:02}{s:02}")
}

/// Per-run log file: `<log_dir>/wicket-YYYYMMDDHHMMSS.log` — one file per
/// start, so runs never interleave.
pub fn log_path() -> PathBuf {
    log_dir().join(format!("wicket-{}.log", timestamp()))
}

/// Open the session log file, returning its path (for display) and handle.
/// Session = calendar day: if a `wicket-*.log` from today already exists it
/// is resumed (restarts continue the same session), otherwise a new
/// timestamped file starts. None (silent) when the location isn't writable —
/// file logging is best-effort.
pub fn open_log_file() -> Option<(PathBuf, std::fs::File)> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let today_prefix = format!("wicket-{}", &timestamp()[..8]);
    let todays = std::fs::read_dir(&dir).ok().map(|rd| {
        rd.filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&today_prefix) && n.ends_with(".log"))
            .max()
    });
    let path = match todays {
        Some(Some(name)) => dir.join(name),
        _ => log_path(),
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    Some((path, file))
}

/// Load the config file; a missing file yields an empty Config.
/// Parse problems are reported on stderr and skipped.
pub fn load() -> Config {
    let path = path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Config::default(),
        Err(e) => {
            eprintln!("wicket: cannot read {}: {e}", path.display());
            return Config::default();
        }
    };
    load_from_str(&text, &path.display().to_string())
}

/// Parse config text (extracted from `load` so tests can drive it directly).
pub fn load_from_str(text: &str, src: &str) -> Config {
    let mut cfg = Config::default();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            eprintln!(
                "wicket: {}:{}: expected `key = value`, got `{line}` — skipping",
                src,
                lineno + 1
            );
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        // per-host override: "<host>.poll = 3", "<host>.bind = ...", "<host>.map = ..."
        if let Some((h, k)) = key.split_once('.') {
            let h = h.trim().to_string();
            match k.trim() {
                "poll" | "poll_secs" => match value.parse::<u64>() {
                    Ok(v) => {
                        cfg.host_poll.insert(h, v);
                    }
                    Err(_) => eprintln!(
                        "wicket: {}:{}: poll must be an integer, skipping",
                        src,
                        lineno + 1
                    ),
                },
                "bind" => {
                    cfg.host_bind.insert(h, value.to_string());
                }
                "map" => match parse_port_map(value) {
                    Ok(m) => {
                        cfg.host_map.insert(h, m);
                    }
                    Err(msg) => {
                        eprintln!("wicket: {}:{}: {msg}, skipping", src, lineno + 1)
                    }
                },
                "remote" => match parse_port_map(value) {
                    Ok(m) => {
                        cfg.host_remote.insert(h, m);
                    }
                    Err(msg) => {
                        eprintln!("wicket: {}:{}: {msg}, skipping", src, lineno + 1)
                    }
                },
                "dynamic" => match parse_string_list(value) {
                    Ok(m) => {
                        cfg.host_dynamic.insert(h, m);
                    }
                    Err(msg) => {
                        eprintln!("wicket: {}:{}: {msg}, skipping", src, lineno + 1)
                    }
                },
                other => eprintln!(
                    "wicket: {}:{}: unknown per-host key `{other}` (expected poll, bind, map, remote, or dynamic) — skipping",
                    src,
                    lineno + 1
                ),
            }
            continue;
        }
        match key {
            "host" => cfg.host = Some(value.to_string()),
            "hosts" => match parse_string_list(value) {
                Ok(hosts) => cfg.hosts = hosts,
                Err(msg) => eprintln!("wicket: {}:{}: {msg}, skipping", src, lineno + 1),
            },
            "poll" | "poll_secs" => match value.parse::<u64>() {
                Ok(v) => cfg.poll_secs = Some(v),
                Err(_) => eprintln!(
                    "wicket: {}:{}: poll must be an integer, skipping",
                    src,
                    lineno + 1
                ),
            },
            "view" => cfg.view = Some(value.to_string()),
            "log_level" => cfg.log_level = Some(value.to_string()),
            "notify" => cfg.notify = matches!(value, "true" | "yes" | "1" | "on"),
            "icons" => cfg.icons = matches!(value, "true" | "yes" | "1" | "on"),
            "auto_update" => cfg.auto_update = matches!(value, "true" | "yes" | "1" | "on"),
            "view_titles" => cfg.view_titles = matches!(value, "true" | "yes" | "1" | "on"),
            "import" => cfg.import = Some(value.to_string()),
            "askpass_max" => match value.parse::<u32>() {
                Ok(n) => cfg.askpass_max = Some(n),
                Err(_) => eprintln!(
                    "wicket: {}:{}: askpass_max expects a number, got `{value}` — skipping",
                    src,
                    lineno + 1
                ),
            },
            "include" | "exclude" => match parse_port_list(value) {
                Ok(ports) => {
                    if key == "include" {
                        cfg.include = ports;
                    } else {
                        cfg.exclude = ports;
                    }
                }
                Err(msg) => eprintln!("wicket: {}:{}: {msg}, skipping", src, lineno + 1),
            },
            "forward_always" => match parse_port_list(value) {
                Ok(ports) => {
                    cfg.forward_always = ports;
                }
                Err(msg) => eprintln!("wicket: {}:{}: {msg}, skipping", src, lineno + 1),
            },
            other => eprintln!(
                "wicket: {}:{}: unknown key `{other}` (known: host, hosts, poll, view, log_level, include, exclude, forward_always, notify, icons, auto_update, view_titles, import, askpass_max) — skipping",
                src,
                lineno + 1
            ),
        }
    }
    cfg
}

/// Parse `[80, 443]`-style port lists (brackets optional, whitespace fine).
fn parse_port_list(value: &str) -> Result<Vec<u16>, String> {
    let inner = value.trim().trim_start_matches('[').trim_end_matches(']');
    let mut ports = Vec::new();
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        ports.push(
            part.parse::<u16>()
                .map_err(|_| format!("`{part}` is not a port number"))?,
        );
    }
    Ok(ports)
}

/// Parse `["a", "b"]`-style string lists (brackets optional, quotes optional).
/// Parse `"8080=80, 9090=9091"`-style local=remote port maps.
fn parse_port_map(value: &str) -> Result<Vec<(u16, u16)>, String> {
    let inner = value.trim().trim_start_matches('[').trim_end_matches(']');
    let mut pairs = Vec::new();
    for part in inner.split(',') {
        let part = part.trim().trim_matches('"').trim_matches('\'');
        if part.is_empty() {
            continue;
        }
        let Some((l, r)) = part.split_once('=') else {
            return Err(format!("`{part}` is not a local=remote pair"));
        };
        let l = l
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("`{}` is not a port number", l.trim()))?;
        let r = r
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("`{}` is not a port number", r.trim()))?;
        pairs.push((l, r));
    }
    Ok(pairs)
}

fn parse_string_list(value: &str) -> Result<Vec<String>, String> {
    let inner = value.trim().trim_start_matches('[').trim_end_matches(']');
    let mut items = Vec::new();
    for part in inner.split(',') {
        let part = part.trim().trim_matches('"').trim_matches('\'');
        if part.is_empty() {
            continue;
        }
        items.push(part.to_string());
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::{load_from_str, log_path, open_log_file, parse_port_list, parse_string_list};

    /// tests that mutate XDG_STATE_HOME must not race each other
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn askpass_max_parses_defaults_and_clamps() {
        let cfg = load_from_str("askpass_max = 5\n", "test");
        assert_eq!(super::askpass_max(&cfg), 5);
        let cfg = load_from_str("askpass_max = 99\n", "test");
        assert_eq!(super::askpass_max(&cfg), 10); // ceiling
        let cfg = load_from_str("askpass_max = 0\n", "test");
        assert_eq!(super::askpass_max(&cfg), 1); // floor
        let cfg = load_from_str("", "test");
        assert_eq!(super::askpass_max(&cfg), 3); // default
    }

    #[test]
    fn timestamp_is_local_time_not_utc() {
        // regression: the log filename used to be UTC while line prefixes
        // were local; pin the local-time contract via an independent
        // localtime_r reading (allow a second of skew)
        let stamp = super::timestamp();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t;
        let mut expected = String::new();
        for t in [now, now + 1] {
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            assert!(!unsafe { libc::localtime_r(&t, &mut tm) }.is_null());
            expected = format!(
                "{:04}{:02}{:02}{:02}{:02}{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
            if stamp == expected {
                return;
            }
        }
        panic!("timestamp {stamp} is not local time (expected {expected})");
    }

    #[test]
    fn log_path_lives_under_xdg_state_home_with_timestamp() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var("XDG_STATE_HOME").ok();
        std::env::set_var("XDG_STATE_HOME", "/tmp/wicket-test-state");
        let path = log_path();
        assert_eq!(
            path.parent().unwrap(),
            std::path::Path::new("/tmp/wicket-test-state/wicket")
        );
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("wicket-") && name.ends_with(".log"),
            "unexpected log file name: {name}"
        );
        let stamp = &name["wicket-".len()..name.len() - ".log".len()];
        assert_eq!(stamp.len(), 14, "YYYYMMDDHHMMSS expected: {name}");
        assert!(stamp.chars().all(|c| c.is_ascii_digit()));
        match old {
            Some(v) => std::env::set_var("XDG_STATE_HOME", v),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
    }

    #[test]
    fn open_log_file_resumes_todays_session() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var("XDG_STATE_HOME").ok();
        let dir = std::env::temp_dir().join(format!("wicket-logtest-{}", std::process::id()));
        std::env::set_var("XDG_STATE_HOME", &dir);
        std::fs::create_dir_all(dir.join("wicket")).unwrap();

        // no file yet → new session with full timestamp
        let (p1, _f1) = open_log_file().unwrap();
        let name1 = p1.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name1.starts_with("wicket-20") && name1.ends_with(".log"));

        // second open resumes the same file (same day) instead of creating
        // another one
        let (p2, _f2) = open_log_file().unwrap();
        assert_eq!(p1, p2);

        // a file from another day is left alone; today's session wins
        std::fs::write(dir.join("wicket/wicket-19990101000000.log"), b"old\n").unwrap();
        let (p3, _f3) = open_log_file().unwrap();
        assert_eq!(p3, p1);

        if let Some(v) = old {
            std::env::set_var("XDG_STATE_HOME", v);
        } else {
            std::env::remove_var("XDG_STATE_HOME");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_bracketed_list() {
        assert_eq!(parse_port_list("[80, 443]").unwrap(), vec![80, 443]);
    }

    #[test]
    fn parses_bare_and_empty() {
        assert_eq!(parse_port_list("22").unwrap(), vec![22]);
        assert!(parse_port_list("[]").unwrap().is_empty());
    }

    #[test]
    fn rejects_junk() {
        assert!(parse_port_list("[abc]").is_err());
        assert!(parse_port_list("[70000]").is_err());
    }

    #[test]
    fn parses_quoted_list() {
        assert_eq!(
            parse_string_list(r#"["dev-teo", "prod"]"#).unwrap(),
            vec!["dev-teo".to_string(), "prod".to_string()]
        );
    }

    #[test]
    fn parses_bare_single() {
        assert_eq!(parse_string_list("dev-teo").unwrap(), vec!["dev-teo"]);
        assert!(parse_string_list("[]").unwrap().is_empty());
    }

    #[test]
    fn load_full_config() {
        let cfg = load_from_str(
            r#"
# comment
host = "dev-teo"
hosts = ["a", "b"]
poll = 3
view = "detailed"
log_level = "debug"
include = [3000]
exclude = [5432, 6379]
notify = true
import = "dev-*"
a.poll = 2
a.bind = "0.0.0.0"
a.map = "8080=80, 9090=9091"
a.remote = "9090=3000"
"#,
            "test",
        );
        assert_eq!(cfg.host.as_deref(), Some("dev-teo"));
        assert_eq!(cfg.hosts, vec!["a", "b"]);
        assert_eq!(cfg.poll_secs, Some(3));
        assert_eq!(cfg.view.as_deref(), Some("detailed"));
        assert_eq!(cfg.log_level.as_deref(), Some("debug"));
        assert_eq!(cfg.include, vec![3000]);
        assert_eq!(cfg.exclude, vec![5432, 6379]);
        assert!(cfg.notify);
        assert_eq!(cfg.import.as_deref(), Some("dev-*"));
        assert_eq!(cfg.host_poll.get("a"), Some(&2));
        assert_eq!(cfg.host_bind.get("a").map(String::as_str), Some("0.0.0.0"));
        assert_eq!(cfg.host_map.get("a"), Some(&vec![(8080, 80), (9090, 9091)]));
        assert_eq!(cfg.host_remote.get("a"), Some(&vec![(9090, 3000)]));
    }

    #[test]
    fn load_survives_garbage() {
        // malformed lines must never panic and must not disturb other keys
        let cfg = load_from_str(
            "not a kv line\npoll = abc\nweird.key = 1\npoll = 7\n=novalue\n",
            "test",
        );
        assert_eq!(cfg.poll_secs, Some(7));
    }

    #[test]
    fn load_edge_values() {
        let cfg = load_from_str(
            "host = \"\"\ninclude = []\nexclude = [  ]\npoll = 0\nnotify = on\n",
            "test",
        );
        assert_eq!(cfg.host.as_deref(), Some(""));
        assert!(cfg.include.is_empty());
        assert!(cfg.exclude.is_empty());
        assert_eq!(cfg.poll_secs, Some(0));
        assert!(cfg.notify);
    }

    #[test]
    fn load_huge_line_and_crlf() {
        let big = format!("host = \"{}\"\r\n", "x".repeat(100_000));
        let cfg = load_from_str(&big, "test");
        assert_eq!(cfg.host.map(|h| h.len()), Some(100_000));
    }

    #[test]
    fn dynamic_and_icons_parse() {
        let cfg = load_from_str(
            "icons = true\na.dynamic = \"1080, 127.0.0.1:1081\"\n",
            "test",
        );
        assert!(cfg.icons);
        assert_eq!(
            cfg.host_dynamic.get("a").cloned().unwrap_or_default(),
            vec!["1080".to_string(), "127.0.0.1:1081".to_string()]
        );
        let cfg = load_from_str("", "test");
        assert!(cfg.icons); // icons are on by default
        let cfg = load_from_str("icons = false\n", "test");
        assert!(!cfg.icons);
        assert!(cfg.host_dynamic.is_empty());
    }

    #[test]
    fn auto_update_defaults_on_and_parses_opt_out() {
        let cfg = load_from_str("", "test");
        assert!(cfg.auto_update);
        let cfg = load_from_str("auto_update = false\n", "test");
        assert!(!cfg.auto_update);
    }

    #[test]
    fn view_titles_defaults_on_and_parses_opt_out() {
        let cfg = load_from_str("", "test");
        assert!(cfg.view_titles);
        let cfg = load_from_str("view_titles = false\n", "test");
        assert!(!cfg.view_titles);
    }
}
