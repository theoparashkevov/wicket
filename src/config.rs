//! Minimal config file loading: `$XDG_CONFIG_HOME/wicket/config.toml`,
//! falling back to `~/.config/wicket/config.toml`.
//!
//! Deliberately dependency-free. The format is a tiny subset of TOML:
//! one `key = value` per line, `#` comments, optional quotes. Unknown keys
//! and malformed lines are ignored with a warning on stderr so a typo never
//! prevents startup.

use std::path::PathBuf;

#[derive(Default, Debug)]
pub struct Config {
    pub host: Option<String>,
    pub poll_secs: Option<u64>,
    /// compact | normal | detailed
    pub view: Option<String>,
    /// debug | info | warn
    pub log_level: Option<String>,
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
                "wicket: {}:{}: expected `key = value`, skipping",
                path.display(),
                lineno + 1
            );
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        match key {
            "host" => cfg.host = Some(value.to_string()),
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
            other => eprintln!(
                "wicket: {}:{}: unknown key `{other}`, skipping",
                path.display(),
                lineno + 1
            ),
        }
    }
    cfg
}
