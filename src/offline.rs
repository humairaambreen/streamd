use crate::{engine::OpenReq, library_state_path, vault};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// Only one user-requested download runs at a time. Never persist cookies,
// custom headers, seed files or temporary CDN URLs obtained by the extractor.
#[derive(Serialize, Deserialize)]
pub struct Job {
    pub url: String,
    pub dest: PathBuf,
    pub catalog: bool,
    pub alternatives: Vec<String>,
}

fn record() -> PathBuf {
    library_state_path().with_file_name("offline-job.sealed")
}

impl Job {
    pub fn remember(req: &OpenReq, dest: &Path, catalog: bool) -> bool {
        let path = record();
        let job = Job {
            url: req.url.clone(),
            dest: dest.into(),
            catalog,
            alternatives: req.alternatives.clone(),
        };
        let Ok(data) = serde_json::to_vec(&job) else {
            return false;
        };
        vault::seal_to_file(path.parent().unwrap(), &path, &data).is_ok()
    }

    pub fn pending() -> Option<Self> {
        let path = record();
        if !path.is_file() {
            return None;
        }
        let data = vault::open_file(path.parent()?, &path).ok()?;
        let job: Job = serde_json::from_slice(&data).ok()?;
        if !job.dest.is_absolute() || job.dest.exists() || !job.dest.parent()?.is_dir() {
            return None;
        }
        Some(job)
    }

    pub fn forget() {
        std::fs::remove_file(record()).ok();
    }
}

/// Keep incomplete exports beside the destination, separate from finished files.
/// Different source URLs must never append to one another's downloads.
pub fn staging_path(dest: &Path, url: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let hash: String = Sha256::digest(url.as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut name = std::ffi::OsString::from(format!(".streamd-{hash}-"));
    name.push(dest.file_name().unwrap_or_default());
    dest.with_file_name(name)
}

pub fn publish(stage: &Path, dest: &Path) -> Result<(), String> {
    if !stage.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err("Downloader did not produce a complete file".into());
    }
    std::fs::rename(stage, dest).map_err(|e| format!("Could not finish save: {e}"))
}

static AUDIO_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn pref_path() -> PathBuf {
    library_state_path().with_file_name("save_audio_only")
}

/// Whether "Save offline" keeps only the sound track (for streams that go through yt-dlp).
pub fn audio_only() -> bool {
    AUDIO_ONLY.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn load_pref() {
    let on = crate::secure::read_to_string(&pref_path()).is_some_and(|s| s.trim() == "1");
    AUDIO_ONLY.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn set_audio_only(on: bool) {
    AUDIO_ONLY.store(on, std::sync::atomic::Ordering::Relaxed);
    let _ = crate::secure::write(&pref_path(), if on { b"1" } else { b"0" });
}
