//! GitHub release checking and self-install for wicket.
//!
//! The TUI owns the flow: a background thread fetches the latest release,
//! verifies its checksum asset, and replaces the current binary only after
//! the hash matches. Everything is injectable so tests never touch the
//! network.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const REPO: &str = "theoparashkevov/wicket";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().trim_start_matches('v');
        let mut it = s.split('.');
        let major = it.next()?.parse().ok()?;
        let minor = it.next()?.parse().ok()?;
        let patch = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Some(Version {
            major,
            minor,
            patch,
        })
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
        major: 0,
        minor: 0,
        patch: 0,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub version: Version,
    pub asset_name: String,
    pub asset_url: String,
    pub checksum_url: String,
}

#[derive(Clone, Debug)]
pub enum UpdateStatus {
    Checking,
    Latest(Version),
    Newer(Release),
    Installing(Release),
    Installed(Version),
    Failed(String),
    Unavailable(String),
}

/// fetcher for a URL body; injectable for tests
pub type FetchFn = dyn Fn(&str) -> Result<Vec<u8>, String>;

fn ureq_fetch(url: &str) -> Result<Vec<u8>, String> {
    let mut resp = ureq::get(url)
        .header("User-Agent", "wicket")
        .call()
        .map_err(|e| format!("request failed: {e}"))?;
    let mut body = Vec::new();
    let mut reader = resp.body_mut().as_reader();
    std::io::Read::read_to_end(&mut reader, &mut body).map_err(|e| format!("read body: {e}"))?;
    Ok(body)
}

pub fn default_fetch() -> &'static FetchFn {
    &ureq_fetch
}

fn assert_url_safe(url: &str) -> Result<(), String> {
    if url.starts_with("https://github.com/") || url.starts_with("https://api.github.com/") {
        Ok(())
    } else {
        Err(format!("refusing non-GitHub URL {url}"))
    }
}

fn platform_target() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    format!("{os}-{arch}")
}

/// parse the GitHub latest-release JSON into a matching asset + checksum
pub fn release_from_json(json: &str) -> Result<Option<Release>, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid release JSON: {e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(version) = Version::parse(&tag) else {
        return Ok(None);
    };
    let target = platform_target();
    let assets = v
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| "release has no assets".to_string())?;
    let mut found: Option<Release> = None;
    let mut checksums: BTreeMap<String, String> = BTreeMap::new();
    for a in assets {
        let Some(name) = a.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        let Some(url) = a.get("browser_download_url").and_then(|n| n.as_str()) else {
            continue;
        };
        if name.ends_with(".sha256") {
            checksums.insert(name.to_string(), url.to_string());
            continue;
        }
        if !name.contains(&tag) || !name.ends_with(&format!("{target}.tar.gz")) {
            continue;
        }
        assert_url_safe(url)?;
        found = Some(Release {
            tag: tag.clone(),
            version,
            asset_name: name.to_string(),
            asset_url: url.to_string(),
            checksum_url: String::new(),
        });
    }
    let Some(mut release) = found else {
        return Ok(None);
    };
    let checksum_name = format!("{}.sha256", release.asset_name);
    let Some(url) = checksums.get(&checksum_name) else {
        return Err(format!("checksum asset {checksum_name} missing"));
    };
    assert_url_safe(url)?;
    release.checksum_url = url.clone();
    Ok(Some(release))
}

pub fn fetch_latest(repo: &str, fetch: &FetchFn) -> Result<Option<Release>, String> {
    if repo != REPO {
        return Err(format!("unexpected repository {repo}"));
    }
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let body = fetch(&url)?;
    let text = String::from_utf8(body).map_err(|e| format!("invalid UTF-8 body: {e}"))?;
    release_from_json(&text)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// first field of a sha256 checksum file
pub fn parse_checksum(text: &str) -> Option<String> {
    let hex = text.split_whitespace().next()?;
    (hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| hex.to_lowercase())
}

fn install_binary(new_bin: &std::path::Path, exe_path: &std::path::Path) -> Result<(), String> {
    let backup = exe_path.with_file_name(format!(
        "{}.wicket-backup",
        exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("wicket")
    ));
    let _ = std::fs::remove_file(&backup);
    std::fs::rename(exe_path, &backup)
        .map_err(|e| format!("cannot back up {}: {e}", exe_path.display()))?;
    match std::fs::copy(new_bin, exe_path) {
        Ok(_) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(exe_path, std::fs::Permissions::from_mode(0o755));
            }
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::rename(&backup, exe_path);
            Err(format!("cannot replace {}: {e}", exe_path.display()))
        }
    }
}

/// download, verify and install; returns the installed version tag
pub fn download_and_install(
    release: &Release,
    fetch: &FetchFn,
    exe_path: &std::path::Path,
) -> Result<String, String> {
    assert_url_safe(&release.asset_url)?;
    assert_url_safe(&release.checksum_url)?;
    let archive = fetch(&release.asset_url)?;
    let checksum_text = fetch(&release.checksum_url)?;
    let checksum_text = String::from_utf8(checksum_text)
        .map_err(|e| format!("checksum asset is not UTF-8: {e}"))?;
    let expected =
        parse_checksum(&checksum_text).ok_or_else(|| "checksum asset is malformed".to_string())?;
    let actual = sha256_hex(&archive);
    if actual != expected {
        return Err("checksum mismatch — download rejected".into());
    }
    let dir = std::env::temp_dir().join(format!("wicket-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create temp dir: {e}"))?;
    let tar_path = dir.join(&release.asset_name);
    std::fs::write(&tar_path, &archive).map_err(|e| format!("cannot write archive: {e}"))?;
    let status = std::process::Command::new("tar")
        .args([
            "-xzf",
            tar_path.to_string_lossy().as_ref(),
            "-C",
            dir.to_string_lossy().as_ref(),
        ])
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("cannot run tar: {e}"))?;
    if !status.success() {
        return Err("archive extraction failed".into());
    }
    let mut candidate = None;
    for entry in std::fs::read_dir(&dir)
        .map_err(|e| format!("cannot read temp dir: {e}"))?
        .filter_map(|e| e.ok())
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != release.asset_name && name.ends_with(release.tag.trim_start_matches('v')) {
            candidate = Some(entry.path());
            break;
        }
    }
    let Some(new_bin) = candidate else {
        return Err("archive does not contain the wicket binary".into());
    };
    install_binary(&new_bin, exe_path)?;
    Ok(release.tag.clone())
}

fn state_path() -> std::path::PathBuf {
    crate::config::log_dir().join("update")
}

/// version the user chose to skip (no more prompts for it)
pub fn load_skipped() -> Option<String> {
    let text = std::fs::read_to_string(state_path()).ok()?;
    let tag = text.trim().strip_prefix("skipped ")?;
    Version::parse(tag).map(|_| tag.to_string())
}

pub fn save_skipped(tag: &str) {
    let path = state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        path,
        format!(
            "skipped {tag}
"
        ),
    );
}

pub fn clear_skipped() {
    let _ = std::fs::remove_file(state_path());
}

/// run one check against the current version and report on the event channel
pub fn check_once(fetch: &FetchFn, tx: &std::sync::mpsc::Sender<crate::watcher::Event>) {
    let _ = tx.send(crate::watcher::Event::Update(UpdateStatus::Checking));
    let status = match fetch_latest(REPO, fetch) {
        Ok(Some(release)) => {
            if release.version > current_version() {
                UpdateStatus::Newer(release)
            } else {
                UpdateStatus::Latest(current_version())
            }
        }
        Ok(None) => UpdateStatus::Unavailable("no matching release asset".into()),
        Err(e) => UpdateStatus::Unavailable(e),
    };
    let _ = tx.send(crate::watcher::Event::Update(status));
}

/// run the install for a release and report on the event channel
pub fn install_once(
    release: Release,
    fetch: &FetchFn,
    exe_path: std::path::PathBuf,
    tx: &std::sync::mpsc::Sender<crate::watcher::Event>,
) {
    let _ = tx.send(crate::watcher::Event::Update(UpdateStatus::Installing(
        release.clone(),
    )));
    let status = match download_and_install(&release, fetch, &exe_path) {
        Ok(tag) => UpdateStatus::Installed(Version::parse(&tag).unwrap_or_else(current_version)),
        Err(e) => UpdateStatus::Failed(e),
    };
    let _ = tx.send(crate::watcher::Event::Update(status));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json() -> String {
        r#"{
            "tag_name": "v0.4.0",
            "assets": [
                {"name": "wicket-v0.4.0-linux-x86_64.tar.gz", "browser_download_url": "https://github.com/theoparashkevov/wicket/releases/download/v0.4.0/wicket-v0.4.0-linux-x86_64.tar.gz"},
                {"name": "wicket-v0.4.0-linux-x86_64.tar.gz.sha256", "browser_download_url": "https://github.com/theoparashkevov/wicket/releases/download/v0.4.0/wicket-v0.4.0-linux-x86_64.tar.gz.sha256"}
            ]
        }"#
        .to_string()
    }

    #[test]
    fn version_parse_and_compare() {
        let a = Version::parse("v0.3.9").unwrap();
        let b = Version::parse("0.4.0").unwrap();
        assert!(b > a);
        assert_eq!(Version::parse("nope"), None);
        assert_eq!(Version::parse("1.2"), None);
        assert_eq!(format!("{b}"), "0.4.0");
    }

    #[test]
    fn parses_matching_release_and_checksum() {
        let r = release_from_json(&json()).unwrap().unwrap();
        assert_eq!(r.version.to_string(), "0.4.0");
        assert!(r.asset_url.contains("v0.4.0"));
        assert!(r.checksum_url.ends_with(".sha256"));
        let bad = json().replace("https://github.com", "http://example.com");
        assert!(release_from_json(&bad).is_err());
        let no_checksum = json().replace(
            r#",
                {"name": "wicket-v0.4.0-linux-x86_64.tar.gz.sha256", "browser_download_url": "https://github.com/theoparashkevov/wicket/releases/download/v0.4.0/wicket-v0.4.0-linux-x86_64.tar.gz.sha256"}"#,
            "",
        );
        assert!(release_from_json(&no_checksum).is_err());
    }

    #[test]
    fn checksum_hex_and_parse() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            parse_checksum(
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  wicket\n"
            )
            .as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(parse_checksum("nope"), None);
    }

    #[test]
    fn install_replaces_binary_after_checksum_verification() {
        let release = release_from_json(&json()).unwrap().unwrap();
        let dir = std::env::temp_dir().join(format!("wicket-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin_src = dir.join(format!("wicket-{}", release.tag));
        std::fs::write(&bin_src, b"new-binary").unwrap();
        let tar_path = dir.join(&release.asset_name);
        let status = std::process::Command::new("tar")
            .args([
                "-czf",
                tar_path.to_string_lossy().as_ref(),
                "-C",
                dir.to_string_lossy().as_ref(),
                &format!("wicket-{}", release.tag),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let tar_bytes = std::fs::read(&tar_path).unwrap();
        let checksum = sha256_hex(&tar_bytes);
        let checksum = checksum.clone();
        let asset_name = release.asset_name.clone();
        let tar_bytes = tar_bytes.clone();
        let fetch = move |url: &str| -> Result<Vec<u8>, String> {
            if url.ends_with(".sha256") {
                Ok(format!(
                    "{checksum}  {asset_name}
"
                )
                .into_bytes())
            } else {
                Ok(tar_bytes.clone())
            }
        };
        let exe = dir.join("wicket-current");
        std::fs::write(&exe, b"old-binary").unwrap();
        let tag = download_and_install(&release, &fetch, &exe).unwrap();
        assert_eq!(tag, release.tag);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_rejects_checksum_mismatch() {
        let release = release_from_json(&json()).unwrap().unwrap();
        let fetch = |url: &str| -> Result<Vec<u8>, String> {
            if url.ends_with(".sha256") {
                Ok(
                    b"0000000000000000000000000000000000000000000000000000000000000000  x\n"
                        .to_vec(),
                )
            } else {
                Ok(b"not a tar".to_vec())
            }
        };
        let exe = std::env::temp_dir().join(format!("wicket-test-exe-{}", std::process::id()));
        std::fs::write(&exe, b"old").unwrap();
        let err = download_and_install(&release, &fetch, &exe).unwrap_err();
        assert!(err.contains("checksum mismatch"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        let _ = std::fs::remove_file(exe);
    }
}
