//! Locked folders in the library: lock a folder, open it, add files, change its password, delete it.
//!
//! A locked folder is an ordinary folder card whose `source` is `sdvault-folder://<id>`. Its files
//! live encrypted in `vault_store`; while it is open the card's children are rebuilt in memory
//! only (never saved to the library file) and carry `sdvault-item://<id>/<item>` sources.
use crate::lock_ui::{data_dir, field};
use crate::vault;
use crate::settings_screen::{caption, text_btn};
use crate::vault_store::{self as store, Folder, Item, Kind};
use crate::{paint_frosted, LibraryItem, MediaKind, StreamdApp};
use eframe::egui::{self, Align2, Color32, Key, Pos2, Rect, Sense, Vec2};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

pub const FOLDER: &str = "sdvault-folder://";
pub const ITEM: &str = "sdvault-item://";

pub fn folder_id(source: &str) -> Option<&str> {
    source.strip_prefix(FOLDER)
}

pub fn is_vault_source(source: &str) -> bool {
    source.starts_with(FOLDER) || source.starts_with(ITEM)
}

fn keep_open_marker() -> PathBuf {
    data_dir().join("keep_vaults_open")
}

fn relock_flag() -> &'static std::sync::atomic::AtomicBool {
    static FLAG: std::sync::OnceLock<std::sync::atomic::AtomicBool> = std::sync::OnceLock::new();
    FLAG.get_or_init(|| std::sync::atomic::AtomicBool::new(!keep_open_marker().exists()))
}

/// Settings → Privacy: lock a folder the moment you leave it (the default). When off, folders
/// stay open until you choose Lock now, or quit or restart streamd.
pub fn relock_on_leave() -> bool {
    relock_flag().load(Relaxed)
}

pub fn set_relock_on_leave(on: bool) {
    if on {
        let _ = std::fs::remove_file(keep_open_marker());
    } else {
        let _ = std::fs::write(keep_open_marker(), b"1");
    }
    relock_flag().store(on, Relaxed);
}

pub fn split_item(source: &str) -> Option<(&str, &str)> {
    source.strip_prefix(ITEM)?.split_once('/')
}

#[derive(Default, Clone, PartialEq)]
pub enum Dlg {
    #[default]
    None,
    /// Turn this library folder into a locked one.
    Lock(String),
    /// A new, empty locked folder.
    New,
    Unlock(String),
    Change(String),
    Delete(String),
    /// Take the lock off: decrypt everything into a folder you pick, and make this a normal folder.
    Remove(String),
    /// Agree to hand this video to something outside the vault.
    Share(Share),
    /// Pack a folder into a `.streamd` file.
    Export(String),
    /// Open a `.streamd` file: (path, needs a password).
    Import(PathBuf, bool),
}

/// What a locked video may be handed to. Each needs the decrypted video outside the vault.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Share {
    Cast,
    Party,
    Dub,
}

enum Done {
    Locked(String, Folder),
    Created(Folder),
    Unlocked(String),
    Changed,
    Added(String),
    /// The app's own passphrase or passkey was confirmed for this erase.
    Verified(String),
    Unprotected(String, PathBuf),
    Extracted(PathBuf),
    Exported(PathBuf),
    Failed(String),
}

#[derive(Default)]
pub struct VaultUi {
    dlg: Dlg,
    name: String,
    pw0: String,
    pw1: String,
    pw2: String,
    reveal: bool,
    error: String,
    working: Option<(Receiver<Done>, Arc<AtomicU64>, u64, String)>,
    confirm: bool,
    fails: HashMap<String, (u32, Instant)>,
    shared: std::collections::HashSet<(String, Share)>,
    asked_party: std::collections::HashSet<String>,
    dub_purge: std::collections::HashSet<String>,
    pub toast: Option<String>,
}

impl VaultUi {
    pub fn dlg_is_none(&self) -> bool {
        self.dlg == Dlg::None
    }

    pub fn is_busy(&self) -> bool {
        self.dlg != Dlg::None || self.working.is_some()
    }
}

impl VaultUi {
    pub fn ask(&mut self, d: Dlg) {
        self.clear();
        self.dlg = d;
    }

    fn clear(&mut self) {
        self.name.clear();
        self.pw0.zeroize();
        self.pw1.zeroize();
        self.pw2.zeroize();
        self.error.clear();
        self.confirm = false;
        self.reveal = false;
    }

    fn close(&mut self) {
        self.clear();
        self.dlg = Dlg::None;
    }

}

/// What the library knows about a child, copied so a worker thread can use it.
struct Child {
    name: String,
    source: String,
    local: bool,
}

pub fn children_of(fid: &str) -> Vec<LibraryItem> {
    store::items(fid)
        .unwrap_or_default()
        .into_iter()
        .map(|it| {
            let (kind, source) = match it.kind {
                Kind::Link => (MediaKind::Video, it.link.clone().unwrap_or_default()),
                Kind::Photo => (MediaKind::Photo, format!("{ITEM}{fid}/{}", it.id)),
                Kind::Audio => (MediaKind::Audio, format!("{ITEM}{fid}/{}", it.id)),
                Kind::Video | Kind::Other => (MediaKind::Video, format!("{ITEM}{fid}/{}", it.id)),
            };
            LibraryItem {
                name: it.name,
                source,
                kind,
                is_local: false,
                position: 0.0,
                duration: 0.0,
                last_idx: 0,
                poster_thumb: None,
                resume_thumb: None,
                children: Vec::new(),
                catalog_origin: false,
                alternatives: Vec::new(),
            }
        })
        .collect()
}

fn name_of_lib(lib: &[LibraryItem], src: &str) -> String {
    lib.iter().find(|x| x.source == src).map(|x| x.name.clone()).unwrap_or_else(|| "Folder".into())
}

fn clean_name(name: &str) -> String {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or("");
    let leaf: String = leaf.chars().filter(|c| !c.is_control()).collect();
    let leaf = leaf.trim().trim_start_matches('.').to_string();
    if leaf.is_empty() { "file".into() } else { leaf }
}

fn unique_dir(parent: &std::path::Path, name: &str) -> Result<PathBuf, String> {
    let base = clean_name(name);
    for n in 0..1000 {
        let p = parent.join(if n == 0 { base.clone() } else { format!("{base} ({n})") });
        if !p.exists() {
            std::fs::create_dir_all(&p).map_err(|e| format!("Couldn't make the folder: {e}"))?;
            return Ok(p);
        }
    }
    Err("Couldn't find a free folder name.".into())
}

fn unique_file(dir: &std::path::Path, name: &str) -> PathBuf {
    let name = clean_name(name);
    let path = std::path::Path::new(&name);
    let (stem, ext) = (path.file_stem().and_then(|s| s.to_str()).unwrap_or("file").to_string(), path.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default());
    for n in 0..10000 {
        let p = dir.join(if n == 0 { name.clone() } else { format!("{stem} ({n}){ext}") });
        if !p.exists() {
            return p;
        }
    }
    dir.join(name)
}

/// Every regular file under `p` (links are skipped so nothing outside the chosen folder is pulled in).
fn expand(p: &std::path::Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::symlink_metadata(p) else { return };
    if meta.is_file() {
        out.push(p.to_path_buf());
    } else if meta.is_dir() && depth < 12 {
        let mut kids: Vec<PathBuf> = std::fs::read_dir(p).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        kids.sort();
        for k in kids {
            expand(&k, depth + 1, out);
        }
    }
}

/// Pictures decode in memory. Formats the built-in decoder doesn't know (HEIC, AVIF, DNG and other
/// camera RAW) go through the system decoder, which needs a file: it is written to a private
/// folder, overwritten with zeros and removed the moment the picture has been read.
fn decode_photo(mut bytes: Vec<u8>, name: &str) -> Result<egui::ColorImage, String> {
    let native = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| image::load_from_memory(&bytes)));
    if let Ok(Ok(img)) = native {
        bytes.zeroize();
        let rgba = img.thumbnail(3840, 3840).to_rgba8();
        return Ok(egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()));
    }
    // Next try ffmpeg reading the picture from a pipe, still without a file.
    if let Some(ci) = ffmpeg_from_pipe(&bytes) {
        bytes.zeroize();
        return Ok(ci);
    }
    let ext = std::path::Path::new(name).extension().and_then(|e| e.to_str()).filter(|e| e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or("img").to_string();
    let dir = std::env::temp_dir().join(format!("streamd-pic-{}", store::random_hex()));
    #[allow(unused_mut)]
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("p.{ext}"));
    let len = bytes.len();
    let wrote = std::fs::write(&file, &bytes);
    bytes.zeroize();
    let out = if wrote.is_ok() { crate::decode_any_photo(&file, 3840) } else { None };
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&file) {
        use std::io::Write;
        let _ = f.write_all(&vec![0u8; len]);
        let _ = f.sync_all();
    }
    let _ = std::fs::remove_dir_all(&dir);
    out.ok_or_else(|| "This picture couldn't be opened. Save a copy to view it.".to_string())
}

fn ffmpeg_from_pipe(bytes: &[u8]) -> Option<egui::ColorImage> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-i", "pipe:0", "-frames:v", "1", "-vf", "scale='min(iw,3840)':-2", "-f", "mjpeg", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let data = bytes.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
        let mut data = data;
        data.zeroize();
    });
    let out = child.wait_with_output().ok()?;
    let _ = writer.join();
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let rgba = image::load_from_memory(&out.stdout).ok()?.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

fn vault_item(fid: &str, iid: &str) -> Option<Item> {
    store::items(fid).ok()?.into_iter().find(|i| i.id == iid)
}

impl StreamdApp {
    fn lib_pos(&self, src: &str) -> Option<usize> {
        self.library.iter().position(|x| x.source == src)
    }

    /// A vault folder's card: open it (asking for the password first when it is locked).
    pub(crate) fn vault_enter(&mut self, fi: usize) -> bool {
        let Some(src) = self.library.get(fi).map(|f| f.source.clone()) else { return false };
        let Some(id) = folder_id(&src) else { return false };
        if store::is_open(id) {
            if self.library[fi].children.is_empty() {
                self.library[fi].children = children_of(id);
            }
            return false;
        }
        self.vui.ask(Dlg::Unlock(src));
        true
    }

    /// The id of the playing session when it comes from a locked folder.
    pub(crate) fn vault_session_id(&self) -> Option<String> {
        self.session.as_ref().filter(|m| m.media_url.starts_with("sdvault://")).map(|m| m.id.clone())
    }

    /// True when `what` may use the playing video. For a locked-folder video it asks once first.
    pub(crate) fn vault_share_ok(&mut self, what: Share) -> bool {
        let Some(id) = self.vault_session_id() else { return true };
        if self.vui.shared.contains(&(id, what)) {
            return true;
        }
        if self.vui.dlg == Dlg::None {
            self.vui.ask(Dlg::Share(what));
        }
        false
    }

    pub(crate) fn vault_share_granted(&self, what: Share) -> bool {
        self.vault_session_id().is_some_and(|id| self.vui.shared.contains(&(id, what)))
    }

    /// Watch Together: ask once per video before a locked one is offered to the party.
    pub(crate) fn vault_party_prompt(&mut self) {
        if let Some(id) = self.vault_session_id() {
            if !self.vui.shared.contains(&(id.clone(), Share::Party)) && self.vui.dlg == Dlg::None && self.vui.asked_party.insert(id) {
                self.vui.ask(Dlg::Share(Share::Party));
            }
        }
    }

    /// Dub notes for a locked video are wiped as soon as nothing is using them.
    pub(crate) fn vault_purge_dubs(&mut self, all: bool) {
        if self.vui.dub_purge.is_empty() || (!all && self.ai.pipeline_rx.is_some()) {
            return;
        }
        let keep = self.session_source.clone();
        let gone: Vec<String> = self.vui.dub_purge.iter().filter(|s| all || **s != keep).cloned().collect();
        for src in gone {
            crate::ai::purge_dub_traces(&src);
            self.vui.dub_purge.remove(&src);
        }
    }

    /// Keeps a folder locked whenever you are not looking at it.
    pub(crate) fn vault_housekeeping(&mut self) {
        self.vault_purge_dubs(false);
        // Belt and braces: a locked folder and what is in it never hold a picture.
        for f in self.library.iter_mut().filter(|f| folder_id(&f.source).is_some()) {
            f.poster_thumb = None;
            f.resume_thumb = None;
            for c in &mut f.children {
                c.poster_thumb = None;
                c.resume_thumb = None;
            }
        }
        if !relock_on_leave() {
            return;
        }
        let active = self.active_folder;
        for i in 0..self.library.len() {
            let Some(id) = folder_id(&self.library[i].source).map(str::to_owned) else { continue };
            if active == Some(i) || self.vui.working.is_some() || self.vui.dlg != Dlg::None {
                continue;
            }
            if store::is_open(&id) {
                store::lock(&id);
            }
            if !self.library[i].children.is_empty() {
                self.library[i].children.clear();
            }
        }
    }

    pub(crate) fn lock_folder_now(&mut self, fi: usize) {
        if let Some(id) = self.library.get(fi).and_then(|f| folder_id(&f.source)).map(str::to_owned) {
            store::lock(&id);
            self.library[fi].children.clear();
            if self.active_folder == Some(fi) {
                self.active_folder = None;
            }
        }
    }

    pub(crate) fn vault_add_files(&mut self, fi: usize, ctx: &egui::Context) {
        let picked = rfd::FileDialog::new().pick_files().unwrap_or_default();
        self.vault_import_paths(fi, picked, ctx);
    }

    /// Files dropped onto the window go into the open locked folder you are looking at.
    pub(crate) fn vault_take_drop(&mut self, paths: &[PathBuf], ctx: &egui::Context) -> bool {
        let Some(fi) = self.active_folder else { return false };
        let open = self.library.get(fi).and_then(|f| folder_id(&f.source)).is_some_and(store::is_open);
        if !open || paths.is_empty() {
            return false;
        }
        self.vault_import_paths(fi, paths.to_vec(), ctx);
        true
    }

    /// Encrypts files of any type into the folder. Folders are walked, and everything inside goes in.
    pub(crate) fn vault_import_paths(&mut self, fi: usize, picked: Vec<PathBuf>, ctx: &egui::Context) {
        let Some(src) = self.library.get(fi).map(|f| f.source.clone()) else { return };
        let Some(id) = folder_id(&src).map(str::to_owned) else { return };
        if picked.is_empty() || self.vui.working.is_some() {
            return;
        }
        let mut files = Vec::new();
        for p in picked {
            expand(&p, 0, &mut files);
        }
        if files.is_empty() {
            self.vui.toast = Some("Nothing to add".into());
            return;
        }
        let total: u64 = files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum();
        let done = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (d2, ctx2) = (done.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut err = None;
            for p in files {
                if let Err(e) = store::import(&id, &p, &d2) {
                    err = Some(format!("{}: {e}", p.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
                    break;
                }
            }
            let _ = tx.send(match err {
                Some(e) => Done::Failed(e),
                None => Done::Added(src),
            });
            ctx2.request_repaint();
        });
        self.vui.working = Some((rx, done, total.max(1), "Encrypting".into()));
    }

    pub(crate) fn open_vault_item(&mut self, source: &str, ctx: &egui::Context) {
        let Some((fid, iid)) = split_item(source) else { return };
        let (fid, iid) = (fid.to_string(), iid.to_string());
        let Some(item) = vault_item(&fid, &iid) else {
            self.vui.toast = Some("That item is locked or missing.".into());
            return;
        };
        match item.kind {
            Kind::Video | Kind::Audio => self.play_vault(&fid, &item),
            Kind::Photo => self.open_vault_photo(&fid, &item, ctx),
            Kind::Other | Kind::Link => {
                let Some(dest) = rfd::FileDialog::new().set_file_name(&item.name).save_file() else { return };
                let (tx, ctx2) = (self.vui_toast_tx(), ctx.clone());
                std::thread::spawn(move || {
                    let msg = match store::export(&fid, &iid, &dest) {
                        Ok(()) => "Saved a copy".to_string(),
                        Err(e) => e,
                    };
                    let _ = tx.send(msg);
                    ctx2.request_repaint();
                });
            }
        }
    }

    fn play_vault(&mut self, folder: &str, item: &Item) {
        let reader = match store::open_reader(folder, &item.id) {
            Ok(r) => r,
            Err(e) => {
                self.vui.toast = Some(e);
                return;
            }
        };
        let url = store::publish(reader);
        self.destroy_active_session();
        self.queue.clear();
        self.queue_idx = 0;
        let meta = crate::engine::SessionMeta {
            id: format!("vault_{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())),
            name: item.name.clone(),
            media_url: url,
            page_origin: None,
            previews: None,
            is_local: true,
        };
        self.activate_session(meta, false);
    }

    fn open_vault_photo(&mut self, folder: &str, item: &Item, ctx: &egui::Context) {
        self.err_msg.clear();
        self.destroy_active_session();
        self.queue.clear();
        self.queue_idx = 0;
        let src = format!("{ITEM}{folder}/{}", item.id);
        self.photo_viewer = Some(crate::PhotoViewer {
            source: src.clone(),
            title: item.name.clone(),
            tex: None,
            prev_tex: None,
            crossfade_start: Instant::now(),
            zoom: 1.0,
            pan: Vec2::ZERO,
            rotate_deg: 0,
            slideshow: false,
            interval_secs: 4.0,
            slide_started: Instant::now(),
            morph_start: Instant::now(),
            closing: false,
        });
        self.last_mouse_move = Instant::now();
        let (tx, ctx2) = (self.photo_tx.clone(), ctx.clone());
        let (fid, iid, toast, name) = (folder.to_string(), item.id.clone(), self.vui_toast_tx(), item.name.clone());
        std::thread::spawn(move || {
            let decoded = store::read_all(&fid, &iid, 512 << 20).and_then(|bytes| decode_photo(bytes, &name));
            match decoded {
                Ok(ci) => {
                    let _ = tx.send((src, ci));
                }
                Err(e) => {
                    let _ = toast.send(e);
                }
            }
            ctx2.request_repaint();
        });
    }

    fn vui_toast_tx(&mut self) -> mpsc::Sender<String> {
        self.vault_toast.0.clone()
    }

    fn finish_vault(&mut self, done: Done, ctx: &egui::Context) {
        match done {
            Done::Failed(e) if self.vui.dlg == Dlg::None => {
                // A background add that stopped part-way: show what did get in.
                self.vui.toast = Some(e);
                if let Some(i) = self.active_folder {
                    if let Some(id) = folder_id(&self.library[i].source).map(str::to_owned) {
                        self.library[i].children = children_of(&id);
                    }
                }
            }
            Done::Failed(e) => {
                self.vui.error = e;
                self.vui.pw0.zeroize();
                self.vui.pw1.zeroize();
                self.vui.pw2.zeroize();
            }
            Done::Locked(src, folder) => {
                if let Some(i) = self.lib_pos(&src) {
                    // Nothing from the plain folder stays behind: not its path, not its pictures.
                    let old: Vec<String> = std::iter::once(self.library[i].source.clone()).chain(self.library[i].children.iter().map(|c| c.source.clone())).collect();
                    for s in &old {
                        crate::delete_cached_thumbs(s);
                    }
                    let it = &mut self.library[i];
                    it.source = format!("{FOLDER}{}", folder.id);
                    it.is_local = false;
                    it.poster_thumb = None;
                    it.resume_thumb = None;
                    it.children = children_of(&folder.id);
                    it.last_idx = 0;
                    it.catalog_origin = false;
                    it.alternatives.clear();
                    self.save_library();
                }
                self.vui.close();
            }
            Done::Created(folder) => {
                self.library.insert(
                    0,
                    LibraryItem {
                        name: folder.name.clone(),
                        source: format!("{FOLDER}{}", folder.id),
                        kind: MediaKind::Folder,
                        is_local: false,
                        position: 0.0,
                        duration: 0.0,
                        last_idx: 0,
                        poster_thumb: None,
                        resume_thumb: None,
                        children: Vec::new(),
                        catalog_origin: false,
                        alternatives: Vec::new(),
                    },
                );
                self.carousel_target = 1;
                self.save_library();
                self.vui.close();
            }
            Done::Unlocked(src) => {
                self.vui.fails.remove(&src);
                if let Some(i) = self.lib_pos(&src) {
                    if let Some(id) = folder_id(&src) {
                        self.library[i].children = children_of(id);
                    }
                    self.active_folder = Some(i);
                    self.folder_carousel_target = 0;
                    self.folder_carousel_pos = 0.0;
                    self.folder_entered_at = Instant::now();
                    self.card_menu_idx = None;
                    self.card_menu_visual_idx = None;
                    self.card_menu_t = 0.0;
                }
                self.vui.close();
            }
            Done::Changed => {
                self.vui.toast = Some("Password changed".into());
                self.vui.close();
            }
            Done::Added(src) => {
                if let (Some(i), Some(id)) = (self.lib_pos(&src), folder_id(&src)) {
                    self.library[i].children = children_of(id);
                }
                self.vui.toast = Some("Added and encrypted".into());
            }
            Done::Verified(src) => self.erase_vault_folder(&src),
            Done::Extracted(target) => {
                self.vui.close();
                self.add_folder(target.clone(), ctx);
                self.vui.toast = Some(format!("Unpacked to {}", target.display()));
            }
            Done::Exported(path) => {
                self.vui.close();
                self.vui.toast = Some(format!("Saved {}", path.display()));
            }
            Done::Unprotected(src, target) => {
                if let (Some(i), Some(id)) = (self.lib_pos(&src), folder_id(&src).map(str::to_owned)) {
                    store::delete(&id);
                    self.library.remove(i);
                    self.active_folder = None;
                    self.carousel_target = self.carousel_target.min(self.library.len());
                    self.save_library();
                }
                self.vui.close();
                self.add_folder(target.clone(), ctx);
                self.vui.toast = Some(format!("Decrypted to {}", target.display()));
            }
        }
        ctx.request_repaint();
    }

    pub(crate) fn vault_dialogs(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.vault_toast.1.try_recv() {
            self.home_toast = Some((m, Instant::now()));
        }
        if let Some(t) = self.vui.toast.take() {
            self.home_toast = Some((t, Instant::now()));
        }
        if let Some((rx, _, _, _)) = &self.vui.working {
            match rx.try_recv() {
                Ok(d) => {
                    self.vui.working = None;
                    self.finish_vault(d, ctx);
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(80)),
                Err(_) => self.vui.working = None,
            }
        }
        if self.vui.dlg == Dlg::None {
            return;
        }
        let busy = self.vui.working.is_some();
        let scr = ctx.screen_rect();
        let mut close = false;
        let dim = egui::Area::new(egui::Id::new("vault_dim")).order(egui::Order::Foreground).fixed_pos(scr.min).show(ctx, |ui| {
            ui.set_clip_rect(scr);
            paint_frosted(ui.painter(), &self.blur, scr, [0.035, 0.035, 0.045, 0.94], 1.0, false);
            if ui.allocate_rect(scr, Sense::click()).clicked() && !busy {
                close = true;
            }
        });
        ctx.move_to_top(dim.response.layer_id);
        if ctx.input(|i| i.key_pressed(Key::Escape)) && !busy {
            close = true;
        }
        let dlg = self.vui.dlg.clone();
        let name_of = |src: &str| self.library.iter().find(|x| x.source == src).map(|x| x.name.clone()).unwrap_or_default();
        let (mut go, mut fresh) = (false, false);
        let mut extract = false;
        let mut passkey: Option<String> = None;
        let frame = egui::Frame::NONE.fill(Color32::TRANSPARENT).inner_margin(egui::Margin::same(26));
        let progress = self.vui.working.as_ref().map(|(_, d, t, label)| (d.load(Relaxed), *t, label.clone()));
        let win = egui::Area::new(egui::Id::new("vault_dialog")).order(egui::Order::Foreground).anchor(Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(400.0);
                let x = Rect::from_center_size(Pos2::new(ui.max_rect().right() + 4.0, ui.cursor().top() - 4.0), Vec2::splat(28.0));
                let resp = ui.interact(x, ui.id().with("close"), Sense::click());
                crate::draw_close_x_small(ui.painter(), x, if resp.hovered() { Color32::WHITE } else { Color32::from_gray(170) });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !busy {
                    close = true;
                }
                let title = |ui: &mut egui::Ui, t: &str| {
                    ui.label(egui::RichText::new(t).size(20.0).color(Color32::WHITE));
                    ui.add_space(10.0);
                };
                let w = ui.available_width();
                let secret = !self.vui.reveal;
                match &dlg {
                    Dlg::Lock(src) => {
                        title(ui, &format!("Lock {}", name_of(src)));
                        caption(ui, "Everything in this folder is encrypted and kept inside streamd. Its pictures stop showing, and it asks for this password to open.");
                        ui.add_space(8.0);
                        field(ui, &mut self.vui.pw1, "Password", w, false, !busy, secret);
                        let r = field(ui, &mut self.vui.pw2, "Type it again", w, false, !busy, secret);
                        fresh = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    }
                    Dlg::New => {
                        title(ui, "New locked folder");
                        field(ui, &mut self.vui.name, "Folder name", w, false, !busy, false);
                        field(ui, &mut self.vui.pw1, "Password", w, false, !busy, secret);
                        let r = field(ui, &mut self.vui.pw2, "Type it again", w, false, !busy, secret);
                        fresh = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    }
                    Dlg::Unlock(src) => {
                        title(ui, &name_of(src));
                        let wait = self.vui.fails.get(src).filter(|(n, t)| *n >= 5 && t.elapsed() < Duration::from_secs(30)).map(|(_, t)| 30 - t.elapsed().as_secs());
                        let ok = !busy && wait.is_none();
                        let r = field(ui, &mut self.vui.pw1, "Password", w, ok, ok, secret);
                        fresh = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if let Some(s) = wait {
                            ctx.request_repaint_after(Duration::from_secs(1));
                            self.vui.error = format!("Too many tries. Wait {s} seconds.");
                        }
                    }
                    Dlg::Change(src) => {
                        title(ui, &format!("Change password for {}", name_of(src)));
                        field(ui, &mut self.vui.pw0, "Current password", w, false, !busy, secret);
                        field(ui, &mut self.vui.pw1, "New password", w, false, !busy, secret);
                        let r = field(ui, &mut self.vui.pw2, "Type the new one again", w, false, !busy, secret);
                        fresh = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    }
                    Dlg::Export(src) => {
                        title(ui, &format!("Export {} as a .streamd file", name_of(src)));
                        caption(ui, "One compressed file that only streamd opens. A password seals it (ML-KEM-768); leave it empty to share it unsealed.");
                        ui.add_space(8.0);
                        field(ui, &mut self.vui.pw1, "Password (optional)", w, true, !busy, secret);
                        let r = field(ui, &mut self.vui.pw2, "Type it again", w, false, !busy, secret);
                        fresh = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    }
                    Dlg::Import(path, protected) => {
                        title(ui, "Open a .streamd file");
                        caption(ui, path.file_name().and_then(|n| n.to_str()).unwrap_or(""));
                        ui.add_space(8.0);
                        if *protected {
                            field(ui, &mut self.vui.pw0, "Password of this file", w, true, !busy, secret);
                        }
                        field(ui, &mut self.vui.pw1, if *protected { "Password for the locked folder (empty: same)" } else { "Password for the locked folder" }, w, !*protected, !busy, secret);
                    }
                    Dlg::Remove(src) => {
                        title(ui, &format!("Remove the lock from {}", name_of(src)));
                        caption(ui, "Everything is decrypted into a folder you choose, and this becomes a normal folder. Its password stops being needed.");
                        ui.add_space(8.0);
                        field(ui, &mut self.vui.pw1, "Folder password", w, true, !busy, secret);
                    }
                    Dlg::Share(what) => {
                        title(ui, "Use this locked video?");
                        let msg = match what {
                            Share::Cast => "Casting sends this video, decrypted, over your network to the TV. Anyone on the network could capture it while it plays.",
                            Share::Party => "Everyone in the party would be able to watch this video, and could keep it. It is decrypted here and sealed again only for the trip.",
                            Share::Dub => "Dubbing listens to this video's audio. If any step of your dubbing setup uses a cloud service, that audio is sent to it. The dub files are deleted when you close the video.",
                        };
                        ui.label(egui::RichText::new(msg).size(13.0).color(Color32::from_gray(190)));
                    }
                    Dlg::Delete(src) => {
                        title(ui, &format!("Delete {}", name_of(src)));
                        let guarded = vault::has_passphrase(&data_dir());
                        let msg = if guarded {
                            "This permanently erases the folder and everything encrypted in it, and it can't be undone. You don't need the folder's password, but streamd asks for its own passphrase first."
                        } else {
                            "Forgot the password, or don't need this folder any more? This permanently erases the folder and everything encrypted in it. No password is needed, and it can't be undone."
                        };
                        ui.label(egui::RichText::new(msg).size(13.0).color(Color32::from_gray(190)));
                        if guarded {
                            ui.add_space(8.0);
                            let r = field(ui, &mut self.vui.pw1, "streamd passphrase", w, true, !busy, secret);
                            fresh = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        }
                    }
                    Dlg::None => {}
                }
                ui.add_space(8.0);
                if let Some((done, total, label)) = &progress {
                    let pct = if *total > 0 { done * 100 / total } else { 0 };
                    ui.label(egui::RichText::new(format!("{label}  ·  {pct}%")).size(12.5).color(Color32::from_gray(170)));
                } else {
                    ui.horizontal(|ui| {
                        let (label, col) = match &dlg {
                            Dlg::Lock(_) => ("Lock folder", Color32::WHITE),
                            Dlg::New => ("Create", Color32::WHITE),
                            Dlg::Unlock(_) => ("Open", Color32::WHITE),
                            Dlg::Change(_) => ("Change password", Color32::WHITE),
                            Dlg::Remove(_) => ("Choose a folder and decrypt", Color32::WHITE),
                            Dlg::Share(_) => ("Allow for this video", Color32::WHITE),
                            Dlg::Export(_) => ("Choose where to save", Color32::WHITE),
                            Dlg::Import(..) => ("Keep as locked folder", Color32::WHITE),
                            Dlg::Delete(_) if vault::has_passphrase(&data_dir()) => ("Erase everything", Color32::from_rgb(235, 90, 90)),
                            Dlg::Delete(_) if self.vui.confirm => ("Click again to erase everything", Color32::from_rgb(235, 90, 90)),
                            Dlg::Delete(_) => ("Delete folder", Color32::from_rgb(235, 90, 90)),
                            Dlg::None => ("", Color32::WHITE),
                        };
                        go = text_btn(ui, label, col);
                        if let Dlg::Delete(src) = &dlg {
                            let d = data_dir();
                            if vault::has_passphrase(&d) {
                                if vault::has_passkey(&d) && crate::biometric::available() && text_btn(ui, &format!("Use {}", crate::biometric::label()), Color32::from_gray(190)) {
                                    passkey = Some(src.clone());
                                }
                                if text_btn(ui, if self.vui.reveal { "Hide" } else { "Show" }, Color32::from_gray(150)) {
                                    self.vui.reveal = !self.vui.reveal;
                                }
                            }
                        }
                        if !matches!(dlg, Dlg::Delete(_) | Dlg::Share(_)) && text_btn(ui, if self.vui.reveal { "Hide" } else { "Show" }, Color32::from_gray(150)) {
                            self.vui.reveal = !self.vui.reveal;
                        }
                        if matches!(dlg, Dlg::Import(..)) && text_btn(ui, "Unpack to a folder…", Color32::from_gray(190)) {
                            extract = true;
                        }
                        if let Dlg::Unlock(src) = &dlg {
                            if text_btn(ui, "Forgot password", Color32::from_gray(120)) {
                                self.vui.dlg = Dlg::Delete(src.clone());
                                self.vui.clear();
                            }
                        }
                    });
                }
                if !self.vui.error.is_empty() {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(&self.vui.error).size(12.5).color(Color32::from_rgb(235, 90, 90)));
                }
            })
        });
        ctx.move_to_top(win.response.layer_id);

        if close {
            self.vui.close();
            return;
        }
        if let (Dlg::Import(path, protected), true, false) = (&dlg, extract, busy) {
            self.archive_unpack(path.clone(), *protected, ctx);
            return;
        }
        if let (Some(src), false) = (passkey, busy) {
            self.erase_with_passkey(src, ctx);
            return;
        }
        if (go || fresh) && !busy {
            self.vault_submit(dlg, ctx);
        }
    }

    fn erase_vault_folder(&mut self, src: &str) {
        if let (Some(i), Some(id)) = (self.lib_pos(src), folder_id(src).map(str::to_owned)) {
            store::delete(&id);
            self.library.remove(i);
            self.active_folder = None;
            self.carousel_target = self.carousel_target.min(self.library.len());
            self.save_library();
            self.vui.toast = Some("Folder erased".into());
        }
        self.vui.close();
    }

    /// Confirms the app's own lock with the device passkey, then erases.
    fn erase_with_passkey(&mut self, src: String, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel::<Done>();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let ok = crate::biometric::authenticate("Erase a locked folder");
            let _ = tx.send(if ok { Done::Verified(src) } else { Done::Failed("It wasn't confirmed.".into()) });
            ctx2.request_repaint();
        });
        self.vui.working = Some((rx, Arc::new(AtomicU64::new(0)), 0, "Waiting for your device".into()));
    }

    fn vault_submit(&mut self, dlg: Dlg, ctx: &egui::Context) {
        self.vui.error.clear();
        let (tx, rx) = mpsc::channel::<Done>();
        let progress = Arc::new(AtomicU64::new(0));
        let ctx2 = ctx.clone();
        let take = |s: &mut String| std::mem::take(s);
        match dlg {
            Dlg::Lock(src) | Dlg::Unlock(src) | Dlg::Change(src) | Dlg::Delete(src) | Dlg::Remove(src) | Dlg::Export(src) if self.lib_pos(&src).is_none() => {
                self.vui.close();
            }
            Dlg::Lock(src) => {
                if self.vui.pw1 != self.vui.pw2 {
                    self.vui.error = "The two passwords don't match.".into();
                    return;
                }
                let i = self.lib_pos(&src).unwrap();
                let name = self.library[i].name.clone();
                let kids: Vec<Child> = self.library[i].children.iter().map(|c| Child { name: c.name.clone(), source: c.source.clone(), local: c.is_local }).collect();
                let total: u64 = kids.iter().filter(|c| c.local).filter_map(|c| std::fs::metadata(&c.source).ok()).map(|m| m.len()).sum();
                let mut pw = take(&mut self.vui.pw1);
                self.vui.pw2.zeroize();
                let p2 = progress.clone();
                std::thread::spawn(move || {
                    let res = (|| -> Result<Folder, String> {
                        let f = store::create(&name, &pw)?;
                        for k in &kids {
                            let r = if k.local && PathBuf::from(&k.source).is_file() {
                                store::import(&f.id, &PathBuf::from(&k.source), &p2).map(|_| ())
                            } else {
                                store::add_link(&f.id, &k.name, &k.source).map(|_| ())
                            };
                            if let Err(e) = r {
                                // Undo: your originals were never touched.
                                store::delete(&f.id);
                                return Err(e);
                            }
                        }
                        Ok(f)
                    })();
                    pw.zeroize();
                    let _ = tx.send(match res {
                        Ok(f) => Done::Locked(src, f),
                        Err(e) => Done::Failed(e),
                    });
                    ctx2.request_repaint();
                });
                self.vui.working = Some((rx, progress, total.max(1), "Encrypting".into()));
            }
            Dlg::New => {
                if self.vui.pw1 != self.vui.pw2 {
                    self.vui.error = "The two passwords don't match.".into();
                    return;
                }
                let (name, mut pw) = (self.vui.name.clone(), take(&mut self.vui.pw1));
                self.vui.pw2.zeroize();
                std::thread::spawn(move || {
                    let r = store::create(&name, &pw);
                    pw.zeroize();
                    let _ = tx.send(r.map(Done::Created).unwrap_or_else(Done::Failed));
                    ctx2.request_repaint();
                });
                self.vui.working = Some((rx, progress, 0, "Creating".into()));
            }
            Dlg::Unlock(src) => {
                if self.vui.pw1.is_empty() {
                    return;
                }
                let id = folder_id(&src).unwrap_or_default().to_string();
                let mut pw = take(&mut self.vui.pw1);
                let e = self.vui.fails.entry(src.clone()).or_insert((0, Instant::now()));
                *e = (e.0 + 1, Instant::now());
                std::thread::spawn(move || {
                    let r = store::unlock(&id, &pw);
                    pw.zeroize();
                    let _ = tx.send(match r {
                        Ok(()) => Done::Unlocked(src),
                        Err(e) => Done::Failed(e),
                    });
                    ctx2.request_repaint();
                });
                self.vui.working = Some((rx, progress, 0, "Opening".into()));
            }
            Dlg::Change(src) => {
                if self.vui.pw1 != self.vui.pw2 {
                    self.vui.error = "The two new passwords don't match.".into();
                    return;
                }
                let id = folder_id(&src).unwrap_or_default().to_string();
                let (mut old, mut new) = (take(&mut self.vui.pw0), take(&mut self.vui.pw1));
                self.vui.pw2.zeroize();
                std::thread::spawn(move || {
                    let r = store::change_password(&id, &old, &new);
                    old.zeroize();
                    new.zeroize();
                    let _ = tx.send(match r {
                        Ok(()) => Done::Changed,
                        Err(e) => Done::Failed(e),
                    });
                    ctx2.request_repaint();
                });
                self.vui.working = Some((rx, progress, 0, "Changing".into()));
            }
            Dlg::Export(src) => self.archive_export(src, ctx),
            Dlg::Import(path, protected) => self.archive_import(path, protected, ctx),
            Dlg::Share(what) => {
                if let Some(id) = self.vault_session_id() {
                    if what == Share::Dub {
                        self.vui.dub_purge.insert(self.session_source.clone());
                    }
                    self.vui.shared.insert((id, what));
                    self.vui.toast = Some("Allowed for this video. Choose it again to continue.".into());
                }
                self.vui.close();
            }
            Dlg::Remove(src) => {
                if self.vui.pw1.is_empty() {
                    return;
                }
                let id = folder_id(&src).unwrap_or_default().to_string();
                let Some(dest) = rfd::FileDialog::new().set_title("Where should the decrypted files go?").pick_folder() else { return };
                let mut pw = take(&mut self.vui.pw1);
                let (done, folder_name) = (progress.clone(), name_of_lib(&self.library, &src));
                let total = store::items(&id).map(|v| v.len() as u64).unwrap_or(1).max(1);
                std::thread::spawn(move || {
                    let res = (|| -> Result<PathBuf, String> {
                        store::unlock(&id, &pw)?;
                        let target = unique_dir(&dest, &folder_name)?;
                        let items = store::items(&id)?;
                        let mut links = String::new();
                        for it in &items {
                            if it.kind == Kind::Link {
                                links.push_str(&format!("{}\n{}\n\n", it.name, it.link.clone().unwrap_or_default()));
                            } else {
                                store::export(&id, &it.id, &unique_file(&target, &it.name))?;
                            }
                            done.fetch_add(1, Relaxed);
                        }
                        if !links.is_empty() {
                            std::fs::write(unique_file(&target, "Links.txt"), links).map_err(|e| e.to_string())?;
                        }
                        Ok(target)
                    })();
                    pw.zeroize();
                    let _ = tx.send(match res {
                        Ok(t) => Done::Unprotected(src, t),
                        Err(e) => Done::Failed(e),
                    });
                    ctx2.request_repaint();
                });
                self.vui.working = Some((rx, progress, total, "Decrypting".into()));
            }
            Dlg::Delete(src) => {
                let dir = data_dir();
                if vault::has_passphrase(&dir) {
                    // The app's own lock guards erasing: its passphrase (or passkey) is required.
                    if self.vui.pw1.is_empty() {
                        self.vui.error = "Enter your streamd passphrase to erase this folder.".into();
                        return;
                    }
                    let mut pw = take(&mut self.vui.pw1);
                    std::thread::spawn(move || {
                        let ok = vault::verify_passphrase(&dir, &pw);
                        pw.zeroize();
                        let _ = tx.send(if ok { Done::Verified(src) } else { Done::Failed("That isn't your streamd passphrase.".into()) });
                        ctx2.request_repaint();
                    });
                    self.vui.working = Some((rx, progress, 0, "Checking".into()));
                    return;
                }
                if !self.vui.confirm {
                    self.vui.confirm = true;
                    return;
                }
                self.erase_vault_folder(&src);
            }
            Dlg::None => {}
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn heic_pictures_decode_from_memory_bytes() {
        let dir = std::env::temp_dir().join(format!("streamd-heic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 4, y as u8 * 5, 90])).save(&png).unwrap();
        let heic = dir.join("a.heic");
        let ok = std::process::Command::new("sips").args(["-s", "format", "heic", png.to_str().unwrap(), "--out", heic.to_str().unwrap()]).output().map(|o| o.status.success()).unwrap_or(false);
        if !ok {
            return; // this Mac can't write HEIC
        }
        let img = super::decode_photo(std::fs::read(&heic).unwrap(), "a.heic").unwrap();
        assert_eq!(img.size[0] * 48, img.size[1] * 64, "keeps the 4:3 shape");
        // Nothing is left behind.
        assert!(!std::fs::read_dir(std::env::temp_dir()).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("streamd-pic-")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ------------------------------------------------------------------ .streamd files

fn collect_specs(items: &[LibraryItem], out: &mut Vec<crate::archive::Spec>) {
    use crate::archive::{Source, Spec};
    for it in items {
        match it.kind {
            MediaKind::Folder => collect_specs(&it.children, out),
            _ if it.is_local && PathBuf::from(&it.source).is_file() => {
                let len = std::fs::metadata(&it.source).map_or(0, |m| m.len());
                let name = PathBuf::from(&it.source).file_name().and_then(|n| n.to_str()).unwrap_or(&it.name).to_string();
                out.push(Spec { name, len, source: Source::Path(PathBuf::from(&it.source)) });
            }
            _ if !it.is_local && !is_vault_source(&it.source) => out.push(Spec { name: it.name.clone(), len: 0, source: Source::Link(it.source.clone()) }),
            _ => {}
        }
    }
}

impl StreamdApp {
    pub(crate) fn archive_export(&mut self, src: String, ctx: &egui::Context) {
        use crate::archive::{Source, Spec};
        let Some(i) = self.lib_pos(&src) else { return };
        let (pw1, pw2) = (self.vui.pw1.clone(), self.vui.pw2.clone());
        if pw1 != pw2 {
            self.vui.error = "The two passwords don't match.".into();
            return;
        }
        if !pw1.is_empty() && pw1.chars().count() < 6 {
            self.vui.error = "Use at least 6 characters.".into();
            return;
        }
        if pw1.is_empty() && !self.vui.confirm {
            self.vui.confirm = true;
            self.vui.error = "No password: anyone with the file can open it. Click again to continue.".into();
            return;
        }
        let name = self.library[i].name.clone();
        let mut specs = Vec::new();
        if let Some(fid) = folder_id(&src) {
            match store::items(fid) {
                Ok(list) => {
                    for it in list {
                        specs.push(match (it.kind, it.link) {
                            (Kind::Link, Some(url)) => Spec { name: it.name, len: 0, source: Source::Link(url) },
                            _ => Spec { name: it.name, len: it.size, source: Source::Vault { folder: fid.to_string(), item: it.id } },
                        });
                    }
                }
                Err(_) => {
                    self.vui.error = "Open the folder first, then export it.".into();
                    return;
                }
            }
        } else {
            collect_specs(&self.library[i].children, &mut specs);
        }
        if specs.is_empty() {
            self.vui.error = "There is nothing in this folder to export.".into();
            return;
        }
        let safe = name.replace(['/', '\\', ':'], "_");
        let Some(dest) = rfd::FileDialog::new().set_file_name(format!("{safe}.streamd")).add_filter("streamd", &["streamd"]).save_file() else { return };
        let total: u64 = specs.iter().map(|s| s.len).sum();
        let done = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (d2, ctx2) = (done.clone(), ctx.clone());
        let mut pw = std::mem::take(&mut self.vui.pw1);
        self.vui.pw2.zeroize();
        std::thread::spawn(move || {
            let r = crate::archive::write(&dest, &name, specs, (!pw.is_empty()).then_some(pw.as_str()), &d2);
            pw.zeroize();
            let _ = tx.send(match r {
                Ok(()) => Done::Exported(dest),
                Err(e) => Done::Failed(e),
            });
            ctx2.request_repaint();
        });
        self.vui.working = Some((rx, done, total.max(1), "Packing".into()));
    }

    /// Keeps the contents of a `.streamd` as a new locked folder.
    pub(crate) fn archive_import(&mut self, path: PathBuf, protected: bool, ctx: &egui::Context) {
        let (pw0, pw1) = (self.vui.pw0.clone(), self.vui.pw1.clone());
        let folder_pw = if pw1.is_empty() { pw0.clone() } else { pw1 };
        if protected && pw0.is_empty() {
            self.vui.error = "Enter the password of this file.".into();
            return;
        }
        if folder_pw.chars().count() < store::MIN_PASSWORD {
            self.vui.error = format!("Choose a password of at least {} characters for the locked folder.", store::MIN_PASSWORD);
            return;
        }
        let done = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (d2, ctx2) = (done.clone(), ctx.clone());
        let mut arc_pw = pw0;
        self.vui.pw0.zeroize();
        self.vui.pw1.zeroize();
        let mut folder_pw = folder_pw;
        std::thread::spawn(move || {
            let mut made: Option<Folder> = None;
            let r = crate::archive::read(&path, protected.then_some(arc_pw.as_str()), &mut |e| {
                if made.is_none() {
                    made = Some(store::create(e.folder, &folder_pw)?);
                }
                let id = made.as_ref().map(|f| f.id.clone()).unwrap_or_default();
                let leaf = e.name.rsplit(['/', '\\']).next().unwrap_or("file").to_string();
                if e.is_link {
                    let mut url = String::new();
                    std::io::Read::read_to_string(e.data, &mut url).map_err(|e| e.to_string())?;
                    store::add_link(&id, &leaf, &url)?;
                } else {
                    store::import_stream(&id, &leaf, e.len, e.data, &d2)?;
                }
                Ok(())
            });
            let res = r.and_then(|name| match made.take() {
                Some(f) => Ok(f),
                None => store::create(&name, &folder_pw),
            });
            arc_pw.zeroize();
            folder_pw.zeroize();
            let _ = tx.send(match res {
                Ok(f) => Done::Created(f),
                Err(e) => {
                    if let Some(f) = &made {
                        store::delete(&f.id);
                    }
                    Done::Failed(e)
                }
            });
            ctx2.request_repaint();
        });
        self.vui.working = Some((rx, done, 0, "Importing".into()));
    }

    /// Unpacks a `.streamd` into a folder you pick, as ordinary files.
    pub(crate) fn archive_unpack(&mut self, path: PathBuf, protected: bool, ctx: &egui::Context) {
        let pw = self.vui.pw0.clone();
        if protected && pw.is_empty() {
            self.vui.error = "Enter the password of this file.".into();
            return;
        }
        let Some(dest) = rfd::FileDialog::new().set_title("Where should the files go?").pick_folder() else { return };
        let (tx, rx) = mpsc::channel();
        let ctx2 = ctx.clone();
        let mut pw = pw;
        self.vui.pw0.zeroize();
        std::thread::spawn(move || {
            let mut target: Option<PathBuf> = None;
            let mut links = String::new();
            let r = crate::archive::read(&path, protected.then_some(pw.as_str()), &mut |e| {
                if target.is_none() {
                    target = Some(unique_dir(&dest, e.folder)?);
                }
                let dir = target.clone().unwrap_or_default();
                if e.is_link {
                    let mut url = String::new();
                    std::io::Read::read_to_string(e.data, &mut url).map_err(|e| e.to_string())?;
                    links.push_str(&format!("{}\n{url}\n\n", e.name));
                } else {
                    let mut f = std::fs::File::create(unique_file(&dir, &e.name)).map_err(|e| e.to_string())?;
                    std::io::copy(e.data, &mut f).map_err(|e| e.to_string())?;
                }
                Ok(())
            });
            pw.zeroize();
            let res = r.and_then(|name| {
                let dir = match target.take() {
                    Some(d) => d,
                    None => unique_dir(&dest, &name)?,
                };
                if !links.is_empty() {
                    std::fs::write(unique_file(&dir, "Links.txt"), &links).map_err(|e| e.to_string())?;
                }
                Ok(dir)
            });
            let _ = tx.send(match res {
                Ok(d) => Done::Extracted(d),
                Err(e) => Done::Failed(e),
            });
            ctx2.request_repaint();
        });
        self.vui.working = Some((rx, Arc::new(AtomicU64::new(0)), 0, "Unpacking".into()));
    }

    /// `.streamd` and `.torrent` files and magnet links, from a drop, the command line or a menu.
    pub(crate) fn open_special(&mut self, path: &std::path::Path) -> bool {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if ext == crate::archive::EXT {
            match crate::archive::is_protected(path) {
                Ok(p) => self.vui.ask(Dlg::Import(path.to_path_buf(), p)),
                Err(e) => self.vui.toast = Some(e),
            }
            return true;
        }
        if ext == "torrent" {
            self.torrent_add_file(path);
            return true;
        }
        false
    }
}
