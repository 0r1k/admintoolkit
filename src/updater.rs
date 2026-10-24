//! Self-update from GitHub releases of https://github.com/0r1k/admintoolkit.
//!
//! A release is a `vX.Y[.Z]` tag; `.github/workflows/release.yml` builds
//! the binaries and attaches them under stable names (`atk-linux-x86_64`,
//! `atk-linux-aarch64`) plus a `.sha256` next to each. `atk update` swaps
//! the running binary for the downloaded one in place — the same file
//! `which atk` points at — after checking the checksum.

use std::{
    error::Error,
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

use reqwest::{blocking::Client, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const GITHUB_REPO: &str = "0r1k/admintoolkit";
pub const RELEASES_PAGE: &str = "https://github.com/0r1k/admintoolkit/releases";

/// A fork or a mirror can point the updater elsewhere.
fn releases_api() -> String {
    std::env::var("ATK_RELEASES_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest"))
}

/// The release asset built for this OS/arch, `None` where no binary is
/// published (anything that isn't Linux x86_64/aarch64).
pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("atk-linux-x86_64"),
        ("linux", "aarch64") => Some("atk-linux-aarch64"),
        _ => None,
    }
}

pub struct Release {
    pub version: String,
    pub url: String,
    pub notes: String,
    binary_url: Option<String>,
    sha256_url: Option<String>,
}

impl Release {
    fn from_json(data: &Value) -> Option<Self> {
        let tag = data["tag_name"].as_str()?;
        let asset_url = |name: &str| {
            data["assets"].as_array()?.iter().find(|a| a["name"] == name)?["browser_download_url"].as_str().map(String::from)
        };
        let (binary_url, sha256_url) = match asset_name() {
            Some(name) => (asset_url(name), asset_url(&format!("{name}.sha256"))),
            None => (None, None),
        };
        Some(Self {
            version: tag.trim_start_matches('v').to_string(),
            url: data["html_url"].as_str().unwrap_or(RELEASES_PAGE).to_string(),
            notes: data["body"].as_str().unwrap_or_default().trim().to_string(),
            binary_url,
            sha256_url,
        })
    }

    pub fn is_newer(&self) -> bool {
        is_outdated(CURRENT_VERSION, &self.version)
    }
}

// ── versions ──────────────────────────────────────────────────────────

/// `"1.0"` -> `[1, 0, 0]`, `"1.2.10"` -> `[1, 2, 10]`. Padded to three
/// parts so a `v1.0` tag equals Cargo's `1.0.0`; non-numeric suffixes
/// (`-rc1`) are ignored.
fn version_key(version: &str) -> Vec<u64> {
    let mut key: Vec<u64> = Vec::new();
    for part in version.trim_start_matches('v').split('.') {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        match digits.parse() {
            Ok(n) => key.push(n),
            Err(_) => break,
        }
    }
    while key.len() < 3 {
        key.push(0);
    }
    key
}

pub fn is_outdated(current: &str, latest: &str) -> bool {
    version_key(latest) > version_key(current)
}

// ── GitHub ────────────────────────────────────────────────────────────

fn client(timeout: Duration) -> Client {
    // GitHub's API rejects requests without a User-Agent.
    Client::builder()
        .timeout(timeout)
        .user_agent(format!("atk/{CURRENT_VERSION}"))
        .build()
        .unwrap_or_else(|_| Client::new())
}

/// The latest GitHub release, `None` if there are no releases yet.
pub fn fetch_latest_release(timeout: Duration) -> Result<Option<Release>, String> {
    let resp = client(timeout)
        .get(releases_api())
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("failed to check {RELEASES_PAGE}: {e}"))?;
    match resp.status() {
        StatusCode::NOT_FOUND => return Ok(None),
        StatusCode::FORBIDDEN if resp.headers().get("x-ratelimit-remaining").is_some_and(|v| v == "0") => {
            return Err("GitHub API rate limit exceeded, try again in an hour".into());
        }
        s if !s.is_success() => return Err(format!("failed to check {RELEASES_PAGE}: HTTP {s}")),
        _ => {}
    }
    let data: Value = resp.json().map_err(|e| format!("bad response from GitHub: {e}"))?;
    Release::from_json(&data).map(Some).ok_or_else(|| "bad response from GitHub: no tag_name".into())
}

/// Checks for a newer release in the background, for the TUI's home
/// screen. Sends the new version once if there is one; any error (offline,
/// rate limit) is silently a "no" — an update hint is never worth an error
/// on startup. `ATK_NO_UPDATE_CHECK=1` turns the check off.
pub fn spawn_check() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    if std::env::var_os("ATK_NO_UPDATE_CHECK").is_some() {
        return rx;
    }
    thread::spawn(move || {
        if let Ok(Some(release)) = fetch_latest_release(Duration::from_secs(10)) {
            if release.is_newer() {
                let _ = tx.send(release.version);
            }
        }
    });
    rx
}

// ── installation ──────────────────────────────────────────────────────

/// The binary to replace. Refuses a `cargo build` output inside a source
/// checkout (`<repo>/target/release/atk`): that one is updated with
/// `git pull && make release`, overwriting it would just get clobbered by
/// the next build.
fn install_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).map_err(|e| format!("can't locate the atk binary: {e}"))?;
    let profile_dir = exe.parent();
    let target_dir = profile_dir.and_then(Path::parent);
    let in_checkout = profile_dir.and_then(Path::file_name).is_some_and(|n| n == "release" || n == "debug")
        && target_dir.and_then(Path::file_name).is_some_and(|n| n == "target")
        && target_dir.and_then(Path::parent).is_some_and(|repo| repo.join("Cargo.toml").is_file());
    if in_checkout {
        return Err(format!(
            "atk runs from a source checkout ({}): update it with `git pull && make release`, \
             or install the release binary with `make install` / the README's curl command",
            exe.display()
        ));
    }
    Ok(exe)
}

fn download(client: &Client, url: &str) -> Result<Vec<u8>, String> {
    let resp = client.get(url).send().map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {} for {url}", resp.status()));
    }
    resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("download failed: {e}"))
}

/// Downloads the release binary, checks it against its `.sha256`, and
/// renames it over `target`. The new file is written next to the old one
/// first, so the final step is a same-filesystem `rename` — atomic, and
/// safe while this very binary is running (the running process keeps the
/// old inode).
fn install(release: &Release, target: &Path) -> Result<(), String> {
    let (Some(binary_url), Some(sha256_url)) = (&release.binary_url, &release.sha256_url) else {
        return Err(format!(
            "release {} has no {} binary: {}",
            release.version,
            asset_name().unwrap_or("prebuilt"),
            release.url
        ));
    };
    let client = client(Duration::from_secs(300));
    let expected = String::from_utf8_lossy(&download(&client, sha256_url)?)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let bytes = download(&client, binary_url)?;
    let actual: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if expected.is_empty() || actual != expected {
        return Err(format!("checksum mismatch for {binary_url}: expected {expected}, got {actual}"));
    }

    let dir = target.parent().ok_or("the atk binary has no parent directory")?;
    let tmp = dir.join(format!(".atk.update-{}", std::process::id()));
    let write = || -> io::Result<()> {
        fs::write(&tmp, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        }
        fs::rename(&tmp, target)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        if e.kind() == io::ErrorKind::PermissionDenied {
            format!("no permission to replace {}: run `sudo atk update`", target.display())
        } else {
            format!("failed to replace {}: {e}", target.display())
        }
    })
}

fn confirm(question: &str) -> bool {
    print!("{question} [Y/n] ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes")
}

/// `atk update`: shows what's new, asks, installs.
pub fn run_update(force: bool, yes: bool) -> Result<(), Box<dyn Error>> {
    let Some(release) = fetch_latest_release(Duration::from_secs(15))? else {
        println!("No releases yet: {RELEASES_PAGE}");
        return Ok(());
    };
    if !release.is_newer() && !force {
        println!("atk {CURRENT_VERSION} is up to date");
        return Ok(());
    }

    println!("atk {CURRENT_VERSION} -> {}  {}", release.version, release.url);
    if !release.notes.is_empty() {
        let notes: String = release.notes.chars().take(2000).collect();
        println!("\n{notes}{}\n", if notes.len() < release.notes.len() { "\n\n…" } else { "" });
    }
    let target = install_path()?;
    println!("binary: {}", target.display());
    if !yes && !confirm(&format!("Update atk to {}?", release.version)) {
        println!("Cancelled");
        return Ok(());
    }
    install(&release, &target)?;
    println!("atk {} installed", release.version);
    Ok(())
}

/// `atk check-updates`: only reports, installs nothing.
pub fn run_check() -> Result<(), Box<dyn Error>> {
    match fetch_latest_release(Duration::from_secs(15))? {
        None => println!("atk {CURRENT_VERSION}, no releases yet: {RELEASES_PAGE}"),
        Some(r) if r.is_newer() => {
            println!("atk {CURRENT_VERSION} -> {} available: {}", r.version, r.url);
            println!("run `atk update` to install it");
        }
        Some(r) => println!("atk {CURRENT_VERSION} is up to date (latest release: {})", r.version),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_tag_equals_full_version() {
        assert!(!is_outdated("1.0.0", "1.0"));
        assert!(!is_outdated("1.0.0", "v1.0"));
    }

    #[test]
    fn newer_versions_are_detected() {
        assert!(is_outdated("1.0.0", "1.1"));
        assert!(is_outdated("1.0.0", "v1.0.1"));
        assert!(is_outdated("1.9.0", "1.10"));
        assert!(!is_outdated("1.1.0", "1.0.5"));
    }

    #[test]
    fn suffixes_are_ignored() {
        assert_eq!(version_key("1.2.0-rc1"), vec![1, 2, 0]);
    }

    #[test]
    fn release_assets_are_picked_by_name() {
        let Some(name) = asset_name() else { return };
        let data = serde_json::json!({
            "tag_name": "v1.2",
            "html_url": "https://example.com/r",
            "body": " notes ",
            "assets": [
                {"name": name, "browser_download_url": "https://example.com/bin"},
                {"name": format!("{name}.sha256"), "browser_download_url": "https://example.com/sha"},
            ],
        });
        let r = Release::from_json(&data).unwrap();
        assert_eq!(r.version, "1.2");
        assert_eq!(r.notes, "notes");
        assert_eq!(r.binary_url.as_deref(), Some("https://example.com/bin"));
        assert_eq!(r.sha256_url.as_deref(), Some("https://example.com/sha"));
    }
}
