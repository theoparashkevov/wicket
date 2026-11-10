//! Parser for `~/.ssh/config`. Hand-rolled, line-based: `Host <pattern>…`
//! blocks with `Keyword value` lines. Enough for wicket's needs — alias,
//! HostName, User, Port, ControlMaster/ControlPath/ControlPersist.
//! `Match` blocks are skipped; `Include` is followed one level (files are
//! read relative to the including file, `~` expanded). First-value-wins
//! within a block, and the FIRST matching block wins per ssh semantics
//! (except our lookup is exact-alias).

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostEntry {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub control_master: Option<String>,
    pub control_path: Option<String>,
    pub control_persist: Option<String>,
}

impl HostEntry {
    /// what's missing for wicket to work well on this host
    pub fn wicket_warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        match self.control_master.as_deref() {
            Some("auto") | Some("yes") => {}
            Some(other) => w.push(format!(
                "ControlMaster {other} is unusual for wicket (want `auto`)"
            )),
            None => w.push("no ControlMaster — wicket needs multiplexing".into()),
        }
        if self.control_path.is_none() {
            w.push("no ControlPath — master socket has nowhere to live".into());
        }
        w
    }
}

pub fn default_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".ssh/config");
    }
    PathBuf::from(".ssh/config")
}

/// Parse the config file into host entries. Missing file → empty vec;
/// unreadable lines are skipped silently (ssh itself is forgiving).
pub fn parse() -> Vec<HostEntry> {
    parse_file(&default_path(), 0)
}

fn parse_file(path: &Path, depth: u8) -> Vec<HostEntry> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut hosts: Vec<HostEntry> = Vec::new();
    let mut current_idx: Option<usize> = None;
    let mut in_match_block = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let keyword = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() && !eq(keyword, "host") && !eq(keyword, "match") {
            continue;
        }
        if eq(keyword, "host") {
            in_match_block = false;
            // a Host line with no patterns continues the previous block
            let first = rest.first().copied().unwrap_or("*");
            hosts.push(HostEntry {
                alias: first.to_string(),
                ..Default::default()
            });
            current_idx = Some(hosts.len() - 1);
        } else if eq(keyword, "match") {
            in_match_block = true;
            current_idx = None;
        } else if in_match_block {
            continue;
        } else if eq(keyword, "include") && depth == 0 {
            for inc in rest {
                let inc_path = expand_tilde(inc);
                let inc_path = if inc_path.is_absolute() {
                    inc_path
                } else {
                    path.parent().unwrap_or(Path::new(".")).join(inc_path)
                };
                // naive glob: if the path contains *, try each entry in its dir
                if inc.contains('*') {
                    if let Some(globbed) = simple_glob(&inc_path) {
                        for p in globbed {
                            hosts.extend(parse_file(&p, depth + 1));
                        }
                    }
                } else {
                    hosts.extend(parse_file(&inc_path, depth + 1));
                }
            }
            current_idx = None; // included entries are complete; don't leak keywords into current
        } else if let Some(i) = current_idx {
            let h = &mut hosts[i];
            let value = rest.join(" ");
            if eq(keyword, "hostname") {
                h.hostname = Some(value);
            } else if eq(keyword, "user") {
                h.user = Some(value);
            } else if eq(keyword, "port") {
                h.port = value.parse().ok();
            } else if eq(keyword, "controlmaster") {
                h.control_master = Some(value);
            } else if eq(keyword, "controlpath") {
                h.control_path = Some(value);
            } else if eq(keyword, "controlpersist") {
                h.control_persist = Some(value);
            }
        }
    }
    hosts
}

/// `*` matches any (possibly empty) run of characters, `?` one character.
/// Iterative two-pointer matcher.
pub fn glob_match(pattern: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (pattern.chars().collect(), s.chars().collect());
    let (mut pi, mut si) = (0, 0);
    let (mut star_p, mut star_s) = (None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_s = si;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_s += 1;
            si = star_s;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// First entry whose alias matches exactly (ssh takes the first match).
pub fn lookup<'a>(hosts: &'a [HostEntry], alias: &str) -> Option<&'a HostEntry> {
    hosts.iter().find(|h| h.alias == alias)
}

fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(p)
}

/// Minimal glob: supports a single `*` in the filename.
fn simple_glob(path: &Path) -> Option<Vec<PathBuf>> {
    let s = path.to_string_lossy();
    let (dir_part, pat) = match s.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => (".", s.as_ref()),
    };
    let (prefix, suffix) = pat.split_once('*')?;
    let dir = std::fs::read_dir(dir_part).ok()?;
    let mut out = Vec::new();
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with(prefix) && name.ends_with(suffix) {
            out.push(e.path());
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_config(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wicket-sshcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::File::create(&p)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        p
    }

    #[test]
    fn parses_basic_block() {
        let p = write_config(
            "basic",
            "Host dev\n  HostName 192.168.1.5\n  User teo\n  Port 2222\n  ControlMaster auto\n  ControlPath ~/.ssh/cm-%r@%h:%p\n  ControlPersist 30m\n",
        );
        let hosts = parse_file(&p, 0);
        assert_eq!(hosts.len(), 1);
        let h = &hosts[0];
        assert_eq!(h.alias, "dev");
        assert_eq!(h.hostname.as_deref(), Some("192.168.1.5"));
        assert_eq!(h.user.as_deref(), Some("teo"));
        assert_eq!(h.port, Some(2222));
        assert_eq!(h.control_master.as_deref(), Some("auto"));
        assert!(h.control_path.is_some());
        assert!(h.wicket_warnings().is_empty());
    }

    #[test]
    fn warns_on_missing_control() {
        let p = write_config("plain", "Host plain\n  HostName example.com\n");
        let hosts = parse_file(&p, 0);
        assert_eq!(hosts[0].wicket_warnings().len(), 2);
    }

    #[test]
    fn skips_match_blocks() {
        let p = write_config(
            "match",
            "Host a\n  User x\nMatch user bob\n  User y\nHost b\n  User z\n",
        );
        let hosts = parse_file(&p, 0);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, vec!["a", "b"]);
    }

    #[test]
    fn first_match_wins() {
        let p = write_config("dup", "Host dup\n  User first\nHost dup\n  User second\n");
        let hosts = parse_file(&p, 0);
        assert_eq!(
            lookup(&hosts, "dup").unwrap().user.as_deref(),
            Some("first")
        );
    }

    #[test]
    fn glob_star_and_question() {
        assert!(glob_match("dev-*", "dev-teo"));
        assert!(glob_match("dev-*", "dev-"));
        assert!(!glob_match("dev-*", "prod-teo"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("?eo", "teo"));
        assert!(!glob_match("?eo", "teoo"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYY"));
    }

    #[test]
    fn include_followed_one_level() {
        let dir = std::env::temp_dir().join(format!("wicket-sshcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let inc = dir.join("included");
        std::fs::File::create(&inc)
            .unwrap()
            .write_all(b"Host inner\n  User inneruser\n")
            .unwrap();
        let main = dir.join("main-inc");
        std::fs::File::create(&main)
            .unwrap()
            .write_all(b"Host outer\n  User outeruser\nInclude included\nHost outer2\n  User z\n")
            .unwrap();
        let hosts = parse_file(&main, 0);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, vec!["outer", "inner", "outer2"]);
    }

    #[test]
    fn include_does_not_recurse_forever() {
        // an include cycle must stop at the depth guard: the nested parse
        // yields its own Host block but never recurses past depth 0
        let dir = std::env::temp_dir().join(format!("wicket-sshcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cyc = dir.join("cycle");
        std::fs::File::create(&cyc)
            .unwrap()
            .write_all(b"Host self\n  Include cycle\n")
            .unwrap();
        let hosts = parse_file(&cyc, 0);
        assert_eq!(hosts.len(), 2);
    }

    #[test]
    fn survives_weird_input() {
        let p = write_config(
            "weird",
            "\n# only comments\n\nHost\nHost x\n  Port notaport\n  HostName\n  = stray\n\x00 binary\nHost y trailing words\n  User a b c\n",
        );
        let hosts = parse_file(&p, 0);
        // "Host" continues-previous as "*" (no current block yet -> new "*"),
        // then x with unparsable Port (stays None), then y
        let y = lookup(&hosts, "y").unwrap();
        assert_eq!(y.user.as_deref(), Some("a b c"));
        let x = lookup(&hosts, "x").unwrap();
        assert_eq!(x.port, None);
    }

    #[test]
    fn quoted_values_kept_verbatim() {
        let p = write_config("quoted", "Host q\n  HostName \"weird host\"\n");
        let hosts = parse_file(&p, 0);
        assert_eq!(
            lookup(&hosts, "q").unwrap().hostname.as_deref(),
            Some("\"weird host\"")
        );
    }
}
