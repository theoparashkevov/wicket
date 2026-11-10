//! Minimal config file loading: `$XDG_CONFIG_HOME/wicket/config.toml`,
//! falling back to `~/.config/wicket/config.toml`.
//!
//! Deliberately dependency-free. The format is a tiny subset of TOML:
//! one `key = value` per line, `#` comments, optional quotes. Unknown keys
//! and malformed lines are ignored with a warning on stderr so a typo never
//! prevents startup.

use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Default, Debug)]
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
    /// compact | normal | detailed
    pub view: Option<String>,
    /// debug | info | warn
    pub log_level: Option<String>,
    /// only forward these ports (empty = all except excludes)
    pub include: Vec<u16>,
    /// never forward these ports (defaults to [22] when include is empty)
    pub exclude: Vec<u16>,
    /// send desktop notifications on forward add/drop (default false)
    pub notify: bool,
    /// glob of ~/.ssh/config Host aliases to also watch at startup
    /// (e.g. "dev-*"); composable with explicit hosts
    pub import: Option<String>,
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

    let mut cfg = Config::default();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            eprintln!(
                "wicket: {}:{}: expected `key = value`, got `{line}` — skipping",
                path.display(),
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
                        path.display(),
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
                        eprintln!("wicket: {}:{}: {msg}, skipping", path.display(), lineno + 1)
                    }
                },
                other => eprintln!(
                    "wicket: {}:{}: unknown per-host key `{other}` (expected poll, bind, or map) — skipping",
                    path.display(),
                    lineno + 1
                ),
            }
            continue;
        }
        match key {
            "host" => cfg.host = Some(value.to_string()),
            "hosts" => match parse_string_list(value) {
                Ok(hosts) => cfg.hosts = hosts,
                Err(msg) => eprintln!("wicket: {}:{}: {msg}, skipping", path.display(), lineno + 1),
            },
            "poll" | "poll_secs" => match value.parse::<u64>() {
                Ok(v) => cfg.poll_secs = Some(v),
                Err(_) => eprintln!(
                    "wicket: {}:{}: poll must be an integer, skipping",
                    path.display(),
                    lineno + 1
                ),
            },
            "view" => cfg.view = Some(value.to_string()),
            "log_level" => cfg.log_level = Some(value.to_string()),
            "notify" => cfg.notify = matches!(value, "true" | "yes" | "1" | "on"),
            "import" => cfg.import = Some(value.to_string()),
            "include" | "exclude" => match parse_port_list(value) {
                Ok(ports) => {
                    if key == "include" {
                        cfg.include = ports;
                    } else {
                        cfg.exclude = ports;
                    }
                }
                Err(msg) => eprintln!("wicket: {}:{}: {msg}, skipping", path.display(), lineno + 1),
            },
            other => eprintln!(
                "wicket: {}:{}: unknown key `{other}` (known: host, hosts, poll, view, log_level, include, exclude, notify) — skipping",
                path.display(),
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
    use super::{parse_port_list, parse_string_list};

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
}
