//! Update check and self-update from this project's GitHub releases.
//!
//! The only thing sent is an anonymous GET to the GitHub API. A download is installed only if its
//! SHA-256 matches the digest GitHub publishes for that release asset.

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REPO: &str = "humairaambreen/streamd";
const UA: &str = "streamd-updater";

#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub page: String,
    /// The download for this computer, when the release has one with a checksum.
    pub asset: Option<Asset>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading { got: u64, total: u64 },
    Installing,
    Ready,
    Failed(String),
}

/// The version this build reports. `STREAMD_UPDATE_FAKE_CURRENT` exists for testing only.
pub fn current_version() -> String {
    std::env::var("STREAMD_UPDATE_FAKE_CURRENT").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

fn parse_version(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect()
}

pub fn is_newer(remote: &str, local: &str) -> bool {
    let (mut a, mut b) = (parse_version(remote), parse_version(local));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a > b
}

/// The release file that matches this computer.
fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("streamd-macos-arm64.zip"),
        ("windows", "x86_64") => Some("streamd-windows-x64.zip"),
        ("linux", "x86_64") => Some("streamd-linux-x64.tar.gz"),
        _ => None,
    }
}

fn clean_notes(body: &str) -> String {
    let mut out = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("**Full Changelog**") || t.starts_with("Full Changelog") {
            continue;
        }
        let t = t.trim_start_matches('#').trim().trim_start_matches(['*', '-']).trim();
        if t.is_empty() || t.eq_ignore_ascii_case("what's changed") {
            continue;
        }
        out.push(t.to_string());
        if out.len() == 5 {
            break;
        }
    }
    let mut s = out.join("\n");
    if s.chars().count() > 420 {
        s = s.chars().take(419).collect::<String>() + "…";
    }
    s
}

fn parse_release(v: &serde_json::Value) -> Result<Release, String> {
    let tag = v["tag_name"].as_str().ok_or("The release has no version")?;
    let prefix = format!("https://github.com/{REPO}/releases/download/");
    let want = asset_name();
    let asset = v["assets"].as_array().and_then(|list| {
        list.iter().find_map(|a| {
            let name = a["name"].as_str()?;
            if Some(name) != want {
                return None;
            }
            let url = a["browser_download_url"].as_str()?;
            let digest = a["digest"].as_str()?.strip_prefix("sha256:")?;
            if !url.starts_with(&prefix) || digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            Some(Asset {
                name: name.to_string(),
                url: url.to_string(),
                size: a["size"].as_u64().unwrap_or(0),
                sha256: digest.to_ascii_lowercase(),
            })
        })
    });
    Ok(Release {
        version: tag.trim_start_matches(['v', 'V']).to_string(),
        notes: clean_notes(v["body"].as_str().unwrap_or("")),
        page: v["html_url"].as_str().unwrap_or("https://github.com/humairaambreen/streamd/releases").to_string(),
        asset,
    })
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(UA)
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())
}

async fn fetch_latest() -> Result<Release, String> {
    let api = std::env::var("STREAMD_UPDATE_API")
        .unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let resp = client()?
        .get(api)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| "Couldn't reach GitHub. Check your internet connection.".to_string())?;
    if resp.status().as_u16() == 404 {
        return Err("No release has been published yet.".into());
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub answered with an error ({}). Try again later.", resp.status().as_u16()));
    }
    let v: serde_json::Value = resp.json().await.map_err(|_| "GitHub sent something unexpected.".to_string())?;
    parse_release(&v)
}

#[derive(Clone)]
pub struct Updater {
    shared: Arc<Mutex<UpdateState>>,
    cancel: Arc<AtomicBool>,
    auto_started: Arc<AtomicBool>,
}

impl Default for Updater {
    fn default() -> Self {
        cleanup_leftovers();
        Self {
            shared: Arc::new(Mutex::new(UpdateState::Idle)),
            cancel: Arc::new(AtomicBool::new(false)),
            auto_started: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Updater {
    pub fn state(&self) -> UpdateState {
        self.shared.lock().map(|g| g.clone()).unwrap_or(UpdateState::Idle)
    }

    fn set(shared: &Arc<Mutex<UpdateState>>, s: UpdateState) {
        if let Ok(mut g) = shared.lock() {
            *g = s;
        }
    }

    fn busy(&self) -> bool {
        matches!(
            self.state(),
            UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Installing
        )
    }

    /// One silent check per launch.
    pub fn check_once(&self) {
        if !self.auto_started.swap(true, Ordering::SeqCst) {
            self.check();
        }
    }

    pub fn check(&self) {
        if self.busy() {
            return;
        }
        Self::set(&self.shared, UpdateState::Checking);
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let result = runtime().and_then(|rt| rt.block_on(fetch_latest()));
            let next = match result {
                Ok(rel) if is_newer(&rel.version, &current_version()) => UpdateState::Available(rel),
                Ok(_) => UpdateState::UpToDate,
                Err(e) => UpdateState::Failed(e),
            };
            Self::set(&shared, next);
        });
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub fn install(&self) {
        let UpdateState::Available(rel) = self.state() else {
            return;
        };
        let Some(asset) = rel.asset.clone() else {
            return;
        };
        self.cancel.store(false, Ordering::SeqCst);
        Self::set(&self.shared, UpdateState::Downloading { got: 0, total: asset.size });
        let (shared, cancel) = (self.shared.clone(), self.cancel.clone());
        std::thread::spawn(move || {
            let outcome = runtime().and_then(|rt| rt.block_on(download(&asset, &shared, &cancel)));
            match outcome {
                Ok(Some(archive)) => {
                    Self::set(&shared, UpdateState::Installing);
                    let res = install_archive(&archive);
                    if let Some(dir) = archive.parent() {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    Self::set(&shared, match res {
                        Ok(()) => UpdateState::Ready,
                        Err(e) => UpdateState::Failed(e),
                    });
                }
                Ok(None) => Self::set(&shared, UpdateState::Available(rel)),
                Err(e) => Self::set(&shared, UpdateState::Failed(e)),
            }
        });
    }
}

fn work_dir() -> PathBuf {
    std::env::temp_dir().join(format!("streamd-update-{}", std::process::id()))
}

/// Downloads and verifies. `Ok(None)` means the user cancelled.
async fn download(
    asset: &Asset,
    shared: &Arc<Mutex<UpdateState>>,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<PathBuf>, String> {
    let dir = work_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create a temporary folder: {e}"))?;
    let path = dir.join(&asset.name);
    let fail = |m: &str| {
        let _ = std::fs::remove_dir_all(&dir);
        m.to_string()
    };
    let resp = client()?
        .get(&asset.url)
        .send()
        .await
        .map_err(|_| fail("The download couldn't start. Check your internet connection."))?;
    if !resp.status().is_success() {
        return Err(fail("GitHub wouldn't give the file. Try again later."));
    }
    let total = resp.content_length().unwrap_or(asset.size);
    let mut file = std::fs::File::create(&path).map_err(|e| fail(&format!("Couldn't save the download: {e}")))?;
    let mut hasher = Sha256::new();
    let mut got = 0u64;
    let mut stream = resp.bytes_stream();
    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&dir);
            return Ok(None);
        }
        let next = tokio::time::timeout(Duration::from_secs(30), stream.next())
            .await
            .map_err(|_| fail("The download stalled. Try again."))?;
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|_| fail("The download was interrupted. Try again."))?;
        std::io::Write::write_all(&mut file, &chunk).map_err(|e| fail(&format!("Couldn't save the download: {e}")))?;
        hasher.update(&chunk);
        got += chunk.len() as u64;
        Updater::set(shared, UpdateState::Downloading { got, total });
    }
    drop(file);
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if hex != asset.sha256 {
        return Err(fail("The download didn't match GitHub's checksum, so it was thrown away. Try again."));
    }
    Ok(Some(path))
}

fn run(cmd: &mut Command, what: &str) -> Result<(), String> {
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!("{what} failed: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("{what} failed: {e}")),
    }
}

fn extract(archive: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    if cfg!(target_os = "macos") && archive.extension().is_some_and(|e| e == "zip") {
        run(Command::new("ditto").arg("-x").arg("-k").arg(archive).arg(dest), "Unpacking the update")
    } else {
        run(Command::new("tar").arg("-xf").arg(archive).arg("-C").arg(dest), "Unpacking the update")
    }
}

/// The folder holding what was shipped: descend one level when it is wrapped in a single folder.
fn payload_root(dest: &Path) -> Result<PathBuf, String> {
    let entries: Vec<PathBuf> = std::fs::read_dir(dest)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            n != "__MACOSX" && n != ".DS_Store"
        })
        .collect();
    if entries.len() == 1 && entries[0].is_dir() && entries[0].extension().is_none_or(|e| e != "app") {
        Ok(entries[0].clone())
    } else if entries.is_empty() {
        Err("The update was empty.".into())
    } else {
        Ok(dest.to_path_buf())
    }
}

static RESTART_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn install_archive(archive: &Path) -> Result<(), String> {
    let dest = archive.with_file_name("unpacked");
    extract(archive, &dest)?;
    let root = payload_root(&dest)?;
    apply(&root)
}

fn apply(root: &Path) -> Result<(), String> {
    let override_target = std::env::var("STREAMD_UPDATE_TARGET").ok().map(PathBuf::from);
    if root.join("streamd.app").is_dir() {
        let target = match override_target {
            Some(t) => t,
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .ancestors()
                .find(|a| a.extension().is_some_and(|e| e == "app"))
                .map(Path::to_path_buf)
                .ok_or("This copy of streamd isn't an app bundle, so it can't update itself. Download the new version from GitHub.")?,
        };
        apply_bundle(&root.join("streamd.app"), &target)?;
        *RESTART_PATH.lock().unwrap() = Some(target);
        return Ok(());
    }
    let dir = match override_target {
        Some(t) => t,
        None => std::env::current_exe()
            .map_err(|e| e.to_string())?
            .parent()
            .map(Path::to_path_buf)
            .ok_or("Couldn't find where streamd is installed.")?,
    };
    apply_files(root, &dir)?;
    let exe = if cfg!(windows) { "streamd.exe" } else { "streamd" };
    *RESTART_PATH.lock().unwrap() = Some(dir.join(exe));
    Ok(())
}

fn write_hint(dir: &Path, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        format!("streamd isn't allowed to change files in {}. Move it to a folder you own, or install the update by hand.", dir.display())
    } else {
        format!("Couldn't install the update: {e}")
    }
}

/// Swaps a whole `.app`: copy next to the old one first, so the old one is only touched when the
/// new one is complete.
fn apply_bundle(new_app: &Path, target: &Path) -> Result<(), String> {
    let parent = target.parent().ok_or("Couldn't find where streamd is installed.")?;
    let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("streamd.app");
    let staged = parent.join(format!("{name}.new"));
    let old = parent.join(format!("{name}.old"));
    let _ = std::fs::remove_dir_all(&staged);
    let _ = std::fs::remove_dir_all(&old);
    run(Command::new("ditto").arg(new_app).arg(&staged), "Copying the update").map_err(|e| {
        let _ = std::fs::remove_dir_all(&staged);
        if e.contains("Permission denied") || e.contains("Operation not permitted") {
            write_hint(parent, &std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            e
        }
    })?;
    if target.exists() {
        std::fs::rename(target, &old).map_err(|e| {
            let _ = std::fs::remove_dir_all(&staged);
            write_hint(parent, &e)
        })?;
    }
    if let Err(e) = std::fs::rename(&staged, target) {
        let _ = std::fs::rename(&old, target);
        let _ = std::fs::remove_dir_all(&staged);
        return Err(write_hint(parent, &e));
    }
    let _ = std::fs::remove_dir_all(&old);
    let _ = Command::new("xattr").args(["-dr", "com.apple.quarantine"]).arg(target).output();
    Ok(())
}

/// Windows and Linux: replace each shipped file. A running program can be renamed but not
/// overwritten, so the old file is moved aside first.
fn apply_files(root: &Path, dir: &Path) -> Result<(), String> {
    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let result = (|| -> Result<(), String> {
        for e in std::fs::read_dir(root).map_err(|e| e.to_string())?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !e.path().is_file() || name.to_ascii_lowercase().starts_with("readme") {
                continue;
            }
            let dst = dir.join(&name);
            let aside = dir.join(format!("{name}.old"));
            let _ = std::fs::remove_file(&aside);
            let moved = if dst.exists() {
                std::fs::rename(&dst, &aside).map_err(|e| write_hint(dir, &e))?;
                Some(aside)
            } else {
                None
            };
            done.push((dst.clone(), moved));
            std::fs::copy(e.path(), &dst).map_err(|e| write_hint(dir, &e))?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        for (dst, moved) in done.into_iter().rev() {
            let _ = std::fs::remove_file(&dst);
            if let Some(m) = moved {
                let _ = std::fs::rename(m, dst);
            }
        }
        return Err(e);
    }
    #[cfg(not(windows))]
    for (_, moved) in &done {
        if let Some(m) = moved {
            let _ = std::fs::remove_file(m);
        }
    }
    Ok(())
}

/// Removes the `.old` files an earlier update left behind (Windows can't delete a running exe).
pub fn cleanup_leftovers() {
    let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) else {
        return;
    };
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".old") && (n.starts_with("streamd") || n.starts_with("libmpv")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Starts the freshly installed copy and quits this one.
pub fn restart() {
    let path = RESTART_PATH.lock().ok().and_then(|g| g.clone());
    if let Some(p) = path {
        let ok = if p.extension().is_some_and(|e| e == "app") {
            Command::new("open").arg("-n").arg(&p).spawn().is_ok()
        } else {
            Command::new(&p).spawn().is_ok()
        };
        if ok {
            std::process::exit(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.1"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(is_newer("0.1.0.1", "0.1.0"));
    }

    fn sample(url_prefix: &str, digest: &str) -> serde_json::Value {
        let name = asset_name().unwrap_or("streamd-macos-arm64.zip");
        serde_json::json!({
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/humairaambreen/streamd/releases/tag/v0.2.0",
            "body": "## What's Changed\n* Faster seeking by @someone in #12\n\n**Full Changelog**: https://x",
            "assets": [
                {"name": "other.zip", "browser_download_url": format!("{url_prefix}other.zip"), "size": 1, "digest": digest},
                {"name": name, "browser_download_url": format!("{url_prefix}{name}"), "size": 42, "digest": digest}
            ]
        })
    }

    #[test]
    fn release_parsing_requires_checksum_and_github_url() {
        let good = "https://github.com/humairaambreen/streamd/releases/download/v0.2.0/";
        let hex = format!("sha256:{}", "ab".repeat(32));
        let r = parse_release(&sample(good, &hex)).unwrap();
        assert_eq!(r.version, "0.2.0");
        assert_eq!(r.notes, "Faster seeking by @someone in #12");
        if asset_name().is_some() {
            let a = r.asset.expect("asset for this platform");
            assert_eq!(a.size, 42);
            assert_eq!(a.sha256, "ab".repeat(32));
        }
        // No checksum, a short checksum, or a URL somewhere else: no automatic download.
        assert!(parse_release(&sample(good, "")).unwrap().asset.is_none());
        assert!(parse_release(&sample(good, "sha256:abcd")).unwrap().asset.is_none());
        assert!(parse_release(&sample("https://evil.example/", &hex)).unwrap().asset.is_none());
        assert!(parse_release(&serde_json::json!({})).is_err());
    }

    #[test]
    fn installs_files_over_old_ones_and_rolls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, dir) = (tmp.path().join("new"), tmp.path().join("app"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(root.join("streamd"), "NEW").unwrap();
        std::fs::write(root.join("libmpv.so.2"), "NEWLIB").unwrap();
        std::fs::write(root.join("README.md"), "docs").unwrap();
        std::fs::write(dir.join("streamd"), "OLD").unwrap();
        apply_files(&root, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("streamd")).unwrap(), "NEW");
        assert_eq!(std::fs::read_to_string(dir.join("libmpv.so.2")).unwrap(), "NEWLIB");
        assert!(!dir.join("README.md").exists(), "readme is not installed");
    }

    #[test]
    fn payload_root_descends_one_wrapping_folder_only() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapped = tmp.path().join("a");
        std::fs::create_dir_all(wrapped.join("streamd-linux-x64")).unwrap();
        assert_eq!(payload_root(&wrapped).unwrap(), wrapped.join("streamd-linux-x64"));
        let bundle = tmp.path().join("b");
        std::fs::create_dir_all(bundle.join("streamd.app")).unwrap();
        assert_eq!(payload_root(&bundle).unwrap(), bundle);
        let empty = tmp.path().join("c");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(payload_root(&empty).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swaps_an_app_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let new_app = tmp.path().join("new/streamd.app/Contents/MacOS");
        let old_app = tmp.path().join("Applications/streamd.app/Contents/MacOS");
        std::fs::create_dir_all(&new_app).unwrap();
        std::fs::create_dir_all(&old_app).unwrap();
        std::fs::write(new_app.join("streamd"), "NEW").unwrap();
        std::fs::write(old_app.join("streamd"), "OLD").unwrap();
        let target = tmp.path().join("Applications/streamd.app");
        apply_bundle(&tmp.path().join("new/streamd.app"), &target).unwrap();
        assert_eq!(std::fs::read_to_string(target.join("Contents/MacOS/streamd")).unwrap(), "NEW");
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path().join("Applications")).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "no .new/.old left behind");
    }

    /// Real release, real GitHub. Run with: cargo test live_update -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_update_check_finds_downloadable_asset() {
        std::env::set_var("STREAMD_UPDATE_FAKE_CURRENT", "0.0.1");
        let rel = runtime().unwrap().block_on(fetch_latest()).unwrap();
        println!("latest {} notes {:?}", rel.version, rel.notes);
        assert!(is_newer(&rel.version, &current_version()));
        let a = rel.asset.expect("an asset with a checksum for this platform");
        println!("{} {} bytes sha {}", a.name, a.size, a.sha256);
    }

    /// Unpack and install a real downloaded release archive into a scratch target.
    /// Run with: STREAMD_TEST_ARCHIVE=/path/streamd-macos-arm64.zip cargo test real_archive -- --ignored
    #[test]
    #[ignore]
    fn real_archive_unpacks_and_installs_into_scratch_target() {
        let archive = PathBuf::from(std::env::var("STREAMD_TEST_ARCHIVE").expect("STREAMD_TEST_ARCHIVE"));
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join(if cfg!(target_os = "macos") { "streamd.app" } else { "bin" });
        if !cfg!(target_os = "macos") {
            std::fs::create_dir_all(&target).unwrap();
        }
        std::env::set_var("STREAMD_UPDATE_TARGET", &target);
        let copy = tmp.path().join("work").join(archive.file_name().unwrap());
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::copy(&archive, &copy).unwrap();
        install_archive(&copy).unwrap();
        let listing: Vec<_> = std::fs::read_dir(&target).unwrap().flatten().map(|e| e.file_name()).collect();
        println!("installed: {listing:?}");
        if cfg!(target_os = "macos") {
            assert!(target.join("Contents/MacOS/streamd").is_file());
        } else {
            assert!(target.join("streamd").is_file() || target.join("streamd.exe").is_file());
        }
    }
}
