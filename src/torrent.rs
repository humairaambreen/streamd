//! Torrents: a `.torrent` file or a magnet link, watched while it downloads or saved to a folder.
//!
//! The download engine is librqbit (DHT, trackers, many peers at once, pieces fetched in the order
//! the player needs them). Watching serves the file to mpv over an address only this computer can
//! reach, so seeking jumps the download to that part of the file.
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("streamd-torrent")
            .build()
            .expect("torrent runtime")
    })
}

/// Pieces of torrents being watched live here, in a folder of this process, and are deleted when
/// streamd quits. A second streamd running at the same time keeps its own folder.
pub fn cache_dir() -> PathBuf {
    root_dir().join(std::process::id().to_string())
}

fn root_dir() -> PathBuf {
    crate::library_state_path().with_file_name("torrent-cache")
}

pub fn wipe_cache() {
    let _ = std::fs::remove_dir_all(cache_dir());
}

/// Removes what a crashed or killed streamd left behind (folders of processes that no longer run,
/// and the single-folder layout of older versions).
pub fn sweep_stale() {
    let Ok(rd) = std::fs::read_dir(root_dir()) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        match name.parse::<u32>() {
            Ok(pid) if pid == std::process::id() || process_alive(pid) => {}
            _ => {
                let p = e.path();
                let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
            }
        }
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // Signal 0 only checks that the process exists (EPERM still means it does).
    let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        ok && code == 259 // STILL_ACTIVE
    }
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_pid: u32) -> bool {
    false
}

async fn session() -> Result<Arc<Session>, String> {
    static S: tokio::sync::OnceCell<Arc<Session>> = tokio::sync::OnceCell::const_new();
    S.get_or_try_init(|| async {
        let dir = cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        Session::new(dir).await.map_err(|e| format!("Couldn't start the torrent engine: {e}"))
    })
    .await
    .cloned()
}

pub enum Input {
    Magnet(String),
    File(Vec<u8>),
}

#[derive(Clone)]
pub struct FileEntry {
    pub idx: usize,
    pub name: String,
    pub len: u64,
}

#[derive(Clone)]
pub struct Meta {
    pub name: String,
    pub files: Vec<FileEntry>,
    pub bytes: Vec<u8>,
}

fn is_video(name: &str) -> bool {
    let p = std::path::Path::new(name);
    crate::is_video_ext(p) || crate::is_audio_ext(p) || matches!(p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(), Some("m4v" | "ogv" | "3gp" | "rmvb"))
}

impl Meta {
    /// The file to watch by default: the biggest picture-and-sound file.
    pub fn default_file(&self) -> usize {
        self.files
            .iter()
            .enumerate()
            .filter(|(_, f)| is_video(&f.name))
            .max_by_key(|(_, f)| f.len)
            .or_else(|| self.files.iter().enumerate().max_by_key(|(_, f)| f.len))
            .map_or(0, |(i, _)| i)
    }
}

/// Reads what is in a torrent. A magnet link first has to find peers that have its description,
/// which can take a little while. Blocks: call it off the UI thread.
pub fn inspect(input: Input) -> Result<Meta, String> {
    rt().block_on(async {
        let s = session().await?;
        let add = match input {
            Input::Magnet(m) => AddTorrent::from_url(m),
            Input::File(b) => AddTorrent::from_bytes(b),
        };
        let opts = AddTorrentOptions { list_only: true, ..Default::default() };
        let resp = tokio::time::timeout(std::time::Duration::from_secs(90), s.add_torrent(add, Some(opts)))
            .await
            .map_err(|_| "No one answered for this magnet link. Try again in a moment.".to_string())?
            .map_err(|e| format!("That torrent couldn't be read: {e}"))?;
        let AddTorrentResponse::ListOnly(l) = resp else { return Err("That torrent couldn't be read.".to_string()) };
        let files: Vec<FileEntry> = l
            .info
            .iter_file_details()
            .enumerate()
            .map(|(idx, d)| FileEntry { idx, name: d.filename.to_string(), len: d.len })
            .collect();
        let name = l.info.info().name.as_ref().map(|n| String::from_utf8_lossy(n.as_ref()).into_owned()).unwrap_or_else(|| "Torrent".into());
        Ok(Meta { name, files, bytes: l.torrent_bytes.to_vec() })
    })
}

/// Starts downloading only `files`. `out` is the folder they go to (the cache for watching).
pub fn start(bytes: &[u8], files: Vec<usize>, out: Option<PathBuf>) -> Result<Arc<ManagedTorrent>, String> {
    rt().block_on(async {
        let s = session().await?;
        let opts = AddTorrentOptions {
            only_files: Some(files),
            overwrite: true,
            output_folder: out.map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let resp = s.add_torrent(AddTorrent::from_bytes(bytes.to_vec()), Some(opts)).await.map_err(|e| format!("Couldn't start the download: {e}"))?;
        resp.into_handle().ok_or_else(|| "Couldn't start the download.".to_string())
    })
}

/// (bytes done, bytes total, bytes per second, finished)
pub fn progress(h: &ManagedTorrent) -> (u64, u64, f64, bool) {
    let st = h.stats();
    let speed = st.live.as_ref().map_or(0.0, |l| l.download_speed.mbps * 1024.0 * 1024.0 / 8.0);
    (st.progress_bytes, st.total_bytes, speed, st.finished)
}

// ------------------------------------------------------------------ handing a file to the player

fn streams() -> &'static Mutex<HashMap<String, (Arc<ManagedTorrent>, usize)>> {
    static S: OnceLock<Mutex<HashMap<String, (Arc<ManagedTorrent>, usize)>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// A loopback address that serves file `file` of the torrent, with seeking.
pub fn watch_url(h: Arc<ManagedTorrent>, file: usize, name: &str) -> Option<String> {
    let key = crate::party_crypto::random::<8>().iter().map(|b| format!("{b:02x}")).collect::<String>();
    streams().lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), (h, file));
    crate::cast_send::torrent_loopback(&key, name)
}

pub fn stream_for(key: &str) -> Option<(Arc<ManagedTorrent>, usize)> {
    streams().lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};
    use std::io::{Read, Write};

    /// A real torrent whose data is already on disk: it reads, starts, finishes at once, and the
    /// loopback address serves the right bytes for a range request. Needs no peers.
    /// Run with `cargo test torrent_ -- --ignored`.
    #[test]
    #[ignore]
    fn torrent_file_is_listed_started_and_served_with_ranges() {
        let dir = std::env::temp_dir().join(format!("streamd-tor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..100_000u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
        std::fs::write(dir.join("clip.mp4"), &data).unwrap();
        let piece = 16384usize;
        let pieces: Vec<u8> = data.chunks(piece).flat_map(|c| Sha1::digest(c).to_vec()).collect();
        let mut t = Vec::new();
        t.extend_from_slice(format!("d4:infod6:lengthi{}e4:name8:clip.mp412:piece lengthi{}e6:pieces{}:", data.len(), piece, pieces.len()).as_bytes());
        t.extend_from_slice(&pieces);
        t.extend_from_slice(b"ee");
        let meta = inspect(Input::File(t)).unwrap();
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].len, data.len() as u64);
        let h = start(&meta.bytes, vec![0], Some(dir.clone())).unwrap();
        for _ in 0..100 {
            if progress(&h).3 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(progress(&h).3, "the data on disk should count as downloaded");
        let url = watch_url(h, 0, "clip.mp4").unwrap();
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut c = std::net::TcpStream::connect(host).unwrap();
        write!(c, "GET /{path} HTTP/1.1\r\nHost: x\r\nRange: bytes=20000-20099\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = Vec::new();
        c.read_to_end(&mut out).unwrap();
        let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert!(out.starts_with(b"HTTP/1.1 206"), "{}", String::from_utf8_lossy(&out[..40.min(out.len())]));
        assert_eq!(&out[at..], &data[20000..20100]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Needs the internet: finds a real swarm and reads its file list. `STREAMD_TEST_MAGNET=<link>`.
    #[test]
    #[ignore]
    fn magnet_links_find_peers() {
        let Ok(link) = std::env::var("STREAMD_TEST_MAGNET") else { return };
        let meta = inspect(Input::Magnet(link)).unwrap();
        eprintln!("{} files; first: {:?}", meta.files.len(), meta.files.first().map(|f| (f.name.clone(), f.len)));
        assert!(!meta.files.is_empty());
        // Watch the biggest file: the first megabyte has to arrive quickly, and a seek far into
        // the file has to be answered too.
        let sel = meta.default_file();
        let out = std::env::temp_dir().join(format!("streamd-tor-live-{}", std::process::id()));
        let h = start(&meta.bytes, vec![sel], Some(out.clone())).unwrap();
        let url = watch_url(h, sel, "video.mp4").unwrap();
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        for range in ["bytes=0-1048575", "bytes=50000000-50262143"] {
            let t0 = std::time::Instant::now();
            let mut c = std::net::TcpStream::connect(host).unwrap();
            write!(c, "GET /{path} HTTP/1.1\r\nHost: x\r\nRange: {range}\r\nConnection: close\r\n\r\n").unwrap();
            let mut out_bytes = Vec::new();
            c.read_to_end(&mut out_bytes).unwrap();
            eprintln!("{range}: {} bytes in {:?}", out_bytes.len(), t0.elapsed());
            assert!(out_bytes.starts_with(b"HTTP/1.1 206"));
        }
        let _ = std::fs::remove_dir_all(&out);
    }
}
