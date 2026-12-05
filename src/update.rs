//! `pcms update`: self-update from the latest GitHub release.
//!
//! Downloads `pcms` and `pcms-gui` for this platform from
//! `github.com/mhs003/pcms`, verifies each file against its published
//! `.sha256`, and replaces the binaries in the user install directory
//! (`~/.local/bin` on Unix, `%LOCALAPPDATA%\pcms\bin` on Windows —
//! the same place `install.sh` / `install.bat` use, overridable with
//! `PCMS_INSTALL_DIR`). The config file is never touched.
//!
//! Downloads show an animated progress bar on a terminal
//! (`[██████░░░░] 45% 3.2 MB / 7.1 MB`); when stdout is not a
//! terminal, progress is printed as plain lines instead.
//!
//! Updating the binaries does not restart a running server: the
//! running process keeps the old version until `pcms restart`.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const REPO: &str = "mhs003/pcms";
/// Current version of this binary (the version it will compare
/// against the latest release).
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

fn die(msg: &str) -> ExitCode {
    eprintln!("error: {msg}");
    ExitCode::from(1)
}

/// Release-asset suffix for this platform, e.g. `linux-x86_64`.
/// Returns `None` on a platform with no published build.
fn platform_suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-aarch64"),
        ("macos", "aarch64") => Some("macos-aarch64"),
        ("windows", "x86_64") => Some("windows-x86_64"),
        _ => None,
    }
}

/// Asset file name for a binary on this platform, e.g.
/// `pcms-linux-x86_64` or `pcms-gui-windows-x86_64.exe`.
fn asset_name(binary: &str, suffix: &str) -> String {
    if cfg!(windows) {
        format!("{binary}-{suffix}.exe")
    } else {
        format!("{binary}-{suffix}")
    }
}

/// Installed file name for a binary, e.g. `pcms` or `pcms-gui.exe`.
fn installed_name(binary: &str) -> String {
    if cfg!(windows) {
        format!("{binary}.exe")
    } else {
        binary.to_string()
    }
}

/// User install directory: `PCMS_INSTALL_DIR` when set, else
/// `~/.local/bin` on Unix and `%LOCALAPPDATA%\pcms\bin` on Windows.
fn install_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PCMS_INSTALL_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    #[cfg(windows)]
    {
        dirs::data_local_dir().map(|dir| dir.join("pcms").join("bin"))
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir().map(|dir| dir.join(".local").join("bin"))
    }
}

/// Human-readable byte count, e.g. `7.1 MB`, `512 B`.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// One line of the progress bar, e.g.
/// `[██████████░░░░░░░░░░]  50%  3.6 MB / 7.1 MB`.
/// With an unknown total the bar is replaced by a spinner frame.
fn progress_line(label: &str, done: u64, total: Option<u64>, spin: usize) -> String {
    const WIDTH: usize = 24;
    const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
    match total {
        Some(total) if total > 0 => {
            let filled = (done as f64 / total as f64 * WIDTH as f64) as usize;
            let filled = filled.min(WIDTH);
            let percent = done as f64 / total as f64 * 100.0;
            format!(
                "{label} [{}{}] {:>5.1}%  {} / {}",
                "█".repeat(filled),
                "░".repeat(WIDTH - filled),
                percent,
                human_bytes(done),
                human_bytes(total),
            )
        }
        _ => format!(
            "{label} [{}] {}",
            FRAMES[spin % FRAMES.len()],
            human_bytes(done)
        ),
    }
}

/// Animated progress bar for one download. Draws at most every
/// 50 ms; on a non-terminal it prints a plain line at each 25%.
struct ProgressBar {
    label: String,
    total: Option<u64>,
    done: u64,
    spin: usize,
    last_draw: Instant,
    last_percent: u64,
    tty: bool,
}

impl ProgressBar {
    fn new(label: &str, total: Option<u64>) -> Self {
        let tty = std::io::stdout().is_terminal();
        Self {
            label: label.to_string(),
            total,
            done: 0,
            spin: 0,
            last_draw: Instant::now(),
            last_percent: 0,
            tty,
        }
    }

    fn advance(&mut self, chunk: u64) {
        self.done += chunk;
        self.spin += 1;
        let percent = match self.total {
            Some(total) if total > 0 => self.done * 100 / total,
            _ => 0,
        };
        if self.tty {
            if self.last_draw.elapsed() < Duration::from_millis(50) && percent < 100 {
                return;
            }
            self.last_draw = Instant::now();
            let line = progress_line(&self.label, self.done, self.total, self.spin);
            print!("\r{line}");
            let _ = std::io::stdout().flush();
        } else if percent >= self.last_percent + 25 {
            self.last_percent = percent - (percent % 25);
            let line = progress_line(&self.label, self.done, self.total, self.spin);
            println!("{line}");
        }
    }

    fn finish(&mut self) {
        if self.tty {
            let line = progress_line(&self.label, self.done, self.total, self.spin);
            println!("\r{line}");
        } else {
            println!("{} done ({})", self.label, human_bytes(self.done));
        }
    }
}

/// SHA-256 of a file, hex-encoded. Small files only (checksum files
/// are a few dozen bytes; downloaded binaries are read in chunks).
fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    use std::io::Read;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(format!("pcms/{CURRENT_VERSION}"))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))
}

/// Latest release tag (without the leading `v`) from the GitHub API.
async fn latest_tag(client: &reqwest::Client) -> Result<String, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("cannot reach GitHub ({e}); check the network and try again"))?;
    if !response.status().is_success() {
        let status = response.status();
        let mut message = format!("GitHub returned {status} for the latest release");
        if status.as_u16() == 403 || status.as_u16() == 429 {
            message.push_str(
                " (GitHub's unauthenticated API limit is 60 requests/hour for this network address)",
            );
        }
        return Err(message);
    }
    let value: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("cannot parse GitHub's reply: {e}"))?;
    let tag = value
        .get("tag_name")
        .and_then(|tag| tag.as_str())
        .ok_or_else(|| "GitHub's reply has no release tag".to_string())?;
    Ok(tag.strip_prefix('v').unwrap_or(tag).to_string())
}

/// Tag (without the leading `v`) from the final URL of a
/// `https://github.com/<repo>/releases/latest` redirect, e.g.
/// `https://github.com/mhs003/pcms/releases/tag/v0.20.0` -> `0.20.0`.
fn parse_tag_from_final_url(final_url: &str) -> Option<String> {
    let after = final_url.split("/releases/tag/").nth(1)?;
    let tag = after.split(['/', '?', '#']).next()?;
    if tag.is_empty() {
        return None;
    }
    Some(tag.strip_prefix('v').unwrap_or(tag).to_string())
}

/// Latest release tag without touching the GitHub API: the
/// `/releases/latest` web page redirects to `/releases/tag/<tag>`,
/// and that redirect does not count against the API rate limit.
/// Used when the API answers 403/429 (or is unreachable at all).
async fn latest_tag_via_redirect(client: &reqwest::Client) -> Result<String, String> {
    let url = format!("https://github.com/{REPO}/releases/latest");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("cannot reach GitHub ({e})"))?;
    let final_url = response.url().to_string();
    parse_tag_from_final_url(&final_url)
        .ok_or_else(|| format!("GitHub redirected to an unexpected page: {final_url}"))
}

/// Download a URL to `dest`, showing the animated progress bar.
/// Small files (checksums) are downloaded without a bar.
async fn download(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    label: &str,
) -> Result<u64, String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("download failed for {url}: {}", response.status()));
    }
    let total = response.content_length();
    let mut file =
        fs::File::create(dest).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    let mut bar = ProgressBar::new(label, total);
    let mut downloaded: u64 = 0;
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|e| format!("download interrupted for {url}: {e}"))?;
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk)
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        downloaded += chunk.len() as u64;
        bar.advance(chunk.len() as u64);
    }
    bar.finish();
    Ok(downloaded)
}

/// Download a small text file (a `.sha256`) and return its contents.
async fn download_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("download failed for {url}: {}", response.status()));
    }
    response
        .text()
        .await
        .map_err(|e| format!("cannot read {url}: {e}"))
}

/// Best-effort note: a server started from the default state dir is
/// still running, so the new binary only takes effect after restart.
fn running_server_note() -> Option<String> {
    let home = crate::config::home_dir().ok()?;
    let state_dir = crate::config::state_dir(&home);
    let pid_text = fs::read_to_string(state_dir.join("run.pid")).ok()?;
    let pid: u32 = pid_text.trim().parse().ok()?;
    if crate::process_registry::pid_is_alive(pid) {
        Some(format!(
            "Note: pcms is still running (pid {pid}) with the old version; run `pcms restart` to use the new one."
        ))
    } else {
        None
    }
}

/// `pcms update [--check] [--force]`: check for, or install, the
/// latest release. `--check` only reports; `--force` reinstalls even
/// when the latest version is already installed. Needs no config.
pub async fn cmd_update(check: bool, force: bool) -> ExitCode {
    let Some(suffix) = platform_suffix() else {
        return die(&format!(
            "no pcms release build is published for {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    };
    let Some(install) = install_dir() else {
        return die("cannot find the user install directory");
    };
    let Ok(client) = http_client() else {
        return die("cannot build HTTP client");
    };
    let latest = match latest_tag(&client).await {
        Ok(tag) => tag,
        Err(api_error) => match latest_tag_via_redirect(&client).await {
            Ok(tag) => {
                eprintln!(
                    "note: {api_error}; resolved the latest release from github.com instead."
                );
                tag
            }
            Err(_) => {
                return die(&format!(
                    "{api_error}; try again later, or set a GitHub token to raise the limit"
                ));
            }
        },
    };
    if latest == CURRENT_VERSION && !force {
        println!("pcms is already up to date ({CURRENT_VERSION}).");
        return ExitCode::SUCCESS;
    }
    if check {
        println!("Update available: {CURRENT_VERSION} -> {latest}.");
        println!("Run `pcms update` to install it.");
        return ExitCode::SUCCESS;
    }
    println!("Updating pcms {CURRENT_VERSION} -> {latest}...");
    if let Err(e) = fs::create_dir_all(&install) {
        return die(&format!("cannot create {}: {e}", install.display()));
    }
    let tmp_dir = std::env::temp_dir().join(format!("pcms-update-{}", std::process::id()));
    if let Err(e) = fs::create_dir_all(&tmp_dir) {
        return die(&format!("cannot create {}: {e}", tmp_dir.display()));
    }
    let base_url = format!("https://github.com/{REPO}/releases/download/v{latest}");
    for binary in ["pcms", "pcms-gui"] {
        let asset = asset_name(binary, suffix);
        let url = format!("{base_url}/{asset}");
        let dest = tmp_dir.join(&asset);
        let label = format!("Downloading {asset}");
        if let Err(message) = download(&client, &url, &dest, &label).await {
            let _ = fs::remove_dir_all(&tmp_dir);
            return die(&message);
        }
        let expected = match download_text(&client, &format!("{url}.sha256")).await {
            Ok(text) => text.split_whitespace().next().unwrap_or("").to_string(),
            Err(message) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                return die(&message);
            }
        };
        let actual = match sha256_file(&dest) {
            Ok(hash) => hash,
            Err(message) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                return die(&message);
            }
        };
        if expected.is_empty() || expected.to_lowercase() != actual {
            let _ = fs::remove_dir_all(&tmp_dir);
            return die(&format!(
                "checksum mismatch for {asset} (expected {expected}, got {actual})"
            ));
        }
        // Replace via a temporary file in the same directory so a
        // running binary is never truncated in place.
        let target = install.join(installed_name(binary));
        let staged = install.join(format!(".{binary}.tmp.{}", std::process::id()));
        if let Err(e) = fs::copy(&dest, &staged) {
            let _ = fs::remove_dir_all(&tmp_dir);
            return die(&format!("cannot stage {}: {e}", staged.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
        }
        if let Err(e) = fs::rename(&staged, &target) {
            let _ = fs::remove_file(&staged);
            let _ = fs::remove_dir_all(&tmp_dir);
            return die(&format!(
                "cannot replace {}: {e} (if pcms or pcms-gui is running, stop it first and retry)",
                target.display()
            ));
        }
        println!("Installed {}.", target.display());
    }
    let _ = fs::remove_dir_all(&tmp_dir);
    println!("Updated pcms to {latest}.");
    if let Some(note) = running_server_note() {
        println!("{note}");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_match_the_release_workflow() {
        assert_eq!(asset_name("pcms", "linux-x86_64"), "pcms-linux-x86_64");
        assert_eq!(
            asset_name("pcms-gui", "linux-aarch64"),
            "pcms-gui-linux-aarch64"
        );
        assert_eq!(asset_name("pcms", "macos-aarch64"), "pcms-macos-aarch64");
    }

    #[test]
    fn human_bytes_formats() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(7_340_032), "7.0 MB");
    }

    #[test]
    fn progress_line_renders_known_and_unknown_totals() {
        let line = progress_line("Downloading x", 5_000, Some(10_000), 0);
        assert!(line.contains("50.0%"), "{line}");
        assert!(line.contains("4.9 KB / 9.8 KB"), "{line}");
        let line = progress_line("Downloading x", 100, None, 1);
        assert!(line.contains('/'), "{line}");
    }

    #[test]
    fn redirect_tag_parsing() {
        assert_eq!(
            parse_tag_from_final_url("https://github.com/mhs003/pcms/releases/tag/v0.20.0"),
            Some("0.20.0".to_string())
        );
        assert_eq!(
            parse_tag_from_final_url("https://github.com/mhs003/pcms/releases/tag/0.19.0"),
            Some("0.19.0".to_string())
        );
        assert_eq!(
            parse_tag_from_final_url("https://github.com/mhs003/pcms"),
            None
        );
        assert_eq!(
            parse_tag_from_final_url("https://github.com/mhs003/pcms/releases/tag/"),
            None
        );
    }

    #[test]
    fn sha256_of_known_bytes() {
        let dir = std::env::temp_dir().join("pcms-update-sha-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("abc.txt");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
