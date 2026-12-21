//! Optional "encrypt everything the app stores" mode (off by default; Settings → Storage).
//!
//! Every file goes through `vault.rs`: a fresh ML-KEM-768 key per file, ChaCha20-Poly1305 for the
//! bulk, and an ML-DSA-65 signature checked before anything is decrypted. A sealed file sits beside
//! where its plain twin would be, with `.sealed` added to the name.
//!
//! * Small state (profile, logo list, thumbnails) is sealed on every write and never touches disk
//!   in plaintext while the mode is on.
//! * Files that other programs open by path (a finished dub's audio, which mpv and ffmpeg read) are
//!   opened on demand with `ensure_open` and sealed again when the app closes, on the next launch
//!   if it crashed, or right away when the mode is switched on and nothing is using them.
//! * The streaming cache is a sparse file read by offset, which can't be sealed piece by piece, so
//!   it is wiped instead.
//!
//! The library, the AI keys and the interrupted-save record were already sealed all the time and
//! stay that way.
use crate::vault;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

static ON: AtomicBool = AtomicBool::new(false);
static WORKING: AtomicBool = AtomicBool::new(false);
static DONE: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);

const EXT: &str = "sealed";

#[cfg(test)]
static TEST_BASE: OnceLock<PathBuf> = OnceLock::new();

fn base() -> PathBuf {
    #[cfg(test)]
    if let Some(b) = TEST_BASE.get() {
        return b.clone();
    }
    crate::library_state_path().parent().map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

fn marker() -> PathBuf {
    base().join("encrypt_all")
}

/// Directories that something is using as real files right now. Sweeps leave them alone.
fn in_use() -> &'static Mutex<HashSet<PathBuf>> {
    static S: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub fn enabled() -> bool {
    ON.load(Relaxed)
}

/// Reads the saved choice. On a launch with the mode on, also seals anything a crash left behind.
pub fn init() {
    let on = std::fs::read_to_string(marker()).is_ok_and(|s| s.trim() == "1");
    ON.store(on, Relaxed);
    if on {
        wipe_stream_cache();
    }
}

/// Once the passphrase (if any) is in: seal whatever a crash left behind.
pub fn launch_sweep() {
    if enabled() {
        std::thread::spawn(|| sweep(true));
    }
}

/// `Some((done, total))` while a switch is still being applied.
pub fn progress() -> Option<(usize, usize)> {
    WORKING.load(Relaxed).then(|| (DONE.load(Relaxed), TOTAL.load(Relaxed)))
}

pub fn set_enabled(on: bool) {
    if on == enabled() || WORKING.swap(true, Relaxed) {
        return;
    }
    ON.store(on, Relaxed);
    let _ = std::fs::write(marker(), if on { "1" } else { "0" });
    DONE.store(0, Relaxed);
    TOTAL.store(0, Relaxed);
    std::thread::spawn(move || {
        // Single files first, so they are safe within the first moments.
        for p in single_files() {
            if let Some(b) = read(&p) {
                let _ = write(&p, &b);
            }
        }
        sweep(on);
        if on {
            wipe_stream_cache();
        }
        WORKING.store(false, Relaxed);
    });
}

fn single_files() -> Vec<PathBuf> {
    let b = base();
    ["profile.json", "catalog_logos.json", "save_audio_only"].iter().map(|n| b.join(n)).collect()
}

fn roots() -> Vec<PathBuf> {
    vec![base().join("thumbs"), crate::ai::ai_cache_dir()]
}

fn sealed_name(p: &Path) -> PathBuf {
    let mut n = p.file_name().unwrap_or_default().to_os_string();
    n.push(format!(".{EXT}"));
    p.with_file_name(n)
}

fn is_sealed(p: &Path) -> bool {
    p.extension().is_some_and(|x| x == EXT)
}

// ---------------------------------------------------------------- files

/// Saves `bytes` at `path`: sealed while the mode is on, plain otherwise.
pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let sealed = sealed_name(path);
    if enabled() {
        match vault::seal_to_file(&base(), &sealed, bytes) {
            Ok(()) => {
                let _ = std::fs::remove_file(path);
                return Ok(());
            }
            Err(e) => eprintln!("[secure] could not seal {}: {e}", path.display()),
        }
    }
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::remove_file(&sealed);
    Ok(())
}

/// Reads a file whether it is sealed or plain.
pub fn read(path: &Path) -> Option<Vec<u8>> {
    let sealed = sealed_name(path);
    if sealed.is_file() {
        if let Ok(b) = vault::open_file(&base(), &sealed) {
            return Some(b);
        }
    }
    std::fs::read(path).ok()
}

pub fn read_to_string(path: &Path) -> Option<String> {
    String::from_utf8(read(path)?).ok()
}

pub fn exists(path: &Path) -> bool {
    path.is_file() || sealed_name(path).is_file()
}

pub fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(sealed_name(path));
}

// ---------------------------------------------------------------- folders

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            // Cloned voices manage their own sealing (see `vault::SealedDir`).
            if p.file_name().is_some_and(|n| n == "voices") {
                continue;
            }
            files_under(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn busy(set: &HashSet<PathBuf>, p: &Path) -> bool {
    set.iter().any(|d| p.starts_with(d))
}

/// Brings the sealed files under `dir` back to plain ones and keeps sweeps away from them. Call it
/// before handing a cache folder to something that needs real files.
pub fn ensure_open(dir: &Path) {
    if !enabled() {
        return;
    }
    let mut set = in_use().lock().unwrap_or_else(|e| e.into_inner());
    if busy(&set, dir) {
        return;
    }
    let mut files = Vec::new();
    files_under(dir, &mut files);
    for p in files.into_iter().filter(|p| is_sealed(p)) {
        if let Ok(bytes) = vault::open_file(&base(), &p) {
            let plain = p.with_extension("");
            if std::fs::write(&plain, bytes).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    set.insert(dir.to_path_buf());
}

/// Seals (`on`) or unseals (`!on`) every cache file that isn't in use.
fn sweep(on: bool) {
    let mut files = Vec::new();
    for r in roots() {
        files_under(&r, &mut files);
    }
    let todo: Vec<PathBuf> = files
        .into_iter()
        .filter(|p| p.extension().is_none_or(|x| x != "tmp") && (on != is_sealed(p)))
        .collect();
    TOTAL.fetch_add(todo.len(), Relaxed);
    for p in todo {
        // Held across each file so a sweep can't seal something `ensure_open` just opened.
        let set = in_use().lock().unwrap_or_else(|e| e.into_inner());
        if on && busy(&set, &p) {
            DONE.fetch_add(1, Relaxed);
            continue;
        }
        if on {
            if let Ok(bytes) = std::fs::read(&p) {
                if vault::seal_to_file(&base(), &sealed_name(&p), &bytes).is_ok() {
                    let _ = std::fs::remove_file(&p);
                }
            }
        } else if let Ok(bytes) = vault::open_file(&base(), &p) {
            let plain = p.with_extension("");
            if std::fs::write(&plain, bytes).is_ok() {
                let _ = std::fs::remove_file(&p);
            }
        }
        drop(set);
        DONE.fetch_add(1, Relaxed);
    }
}

fn wipe_stream_cache() {
    // The resumable cache, and the partial downloads of whatever was streamed.
    for dir in [crate::library_state_path().with_file_name("media-cache"), std::env::temp_dir().join("streamd")] {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.path().is_file() {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// When a video closes and no dub is being made: seal what was opened for it right away, instead
/// of waiting for the app to quit.
pub fn reseal_idle() {
    if !enabled() || WORKING.load(Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        in_use().lock().unwrap_or_else(|e| e.into_inner()).clear();
        sweep(true);
    });
}

/// On quit: seal what was opened for use and clear the streaming cache.
pub fn on_exit() {
    if !enabled() {
        return;
    }
    in_use().lock().unwrap_or_else(|e| e.into_inner()).clear();
    sweep(true);
    wipe_stream_cache();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_names_keep_the_original_extension() {
        assert_eq!(sealed_name(Path::new("/a/b/x.jpg")), PathBuf::from("/a/b/x.jpg.sealed"));
        assert!(is_sealed(Path::new("/a/x.jpg.sealed")));
        assert!(!is_sealed(Path::new("/a/x.jpg")));
    }

    #[test]
    fn sealed_round_trip_and_reopening() {
        let dir = std::env::temp_dir().join(format!("streamd-secure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dub")).unwrap();
        let _ = TEST_BASE.set(dir.clone());
        ON.store(true, Relaxed);

        // Small state: never plain on disk, still readable.
        let f = dir.join("profile.json");
        write(&f, b"{\"name\":\"private-name\"}").unwrap();
        assert!(!f.exists() && sealed_name(&f).is_file() && exists(&f));
        assert!(!String::from_utf8_lossy(&std::fs::read(sealed_name(&f)).unwrap()).contains("private-name"));
        assert_eq!(read(&f).unwrap(), b"{\"name\":\"private-name\"}");

        // A tampered file is refused, not read as garbage.
        let mut raw = std::fs::read(sealed_name(&f)).unwrap();
        let n = raw.len() / 2;
        raw[n] ^= 1;
        std::fs::write(sealed_name(&f), raw).unwrap();
        assert!(read(&f).is_none());

        // A folder opened for use is plain, and a sweep leaves it alone until quit.
        let t = dir.join("dub").join("track.m4a");
        vault::seal_to_file(&dir, &sealed_name(&t), b"audio").unwrap();
        ensure_open(&dir.join("dub"));
        assert_eq!(std::fs::read(&t).unwrap(), b"audio");
        assert!(!sealed_name(&t).exists());
        let set = in_use().lock().unwrap();
        assert!(busy(&set, &t));
        drop(set);

        // Turning it off writes plain again and drops the sealed copy.
        ON.store(false, Relaxed);
        write(&f, b"x").unwrap();
        assert!(f.exists() && !sealed_name(&f).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_covers_everything_below_an_open_folder() {
        let mut s = HashSet::new();
        s.insert(PathBuf::from("/c/abc"));
        assert!(busy(&s, Path::new("/c/abc/track.m4a")));
        assert!(busy(&s, Path::new("/c/abc/sub/x")));
        assert!(!busy(&s, Path::new("/c/abd/x")));
    }
}
