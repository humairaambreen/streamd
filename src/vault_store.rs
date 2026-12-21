//! Locked folders: media kept encrypted inside the app, outside the file system you browse.
//!
//! * Each folder has its own password. The password is stretched (PBKDF2-HMAC-SHA256, 600k rounds)
//!   and unwraps a random 64-byte ML-KEM-768 seed that never touches the disk in the clear.
//! * Every imported file gets a fresh ML-KEM-768 encapsulation to that folder's key; the shared
//!   secret becomes the file key (HKDF-SHA256). The content is sealed in 256 KiB ChaCha20-Poly1305
//!   chunks so a video can be played and seeked without decrypting the whole file.
//! * The list of names is sealed too. Only the folder's own name is stored in the clear, so you can
//!   tell your folders apart while they are locked.
//! * Playback hands mpv decrypted bytes straight from memory (see `mpv.rs`); no plain copy is made.
use chacha20poly1305::{aead::Aead, aead::Payload, ChaCha20Poly1305, KeyInit as _, Nonce};
use hkdf::Hkdf;
use ml_kem::{
    kem::{Decapsulate, Encapsulate},
    DecapsulationKey, MlKem768,
};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use zeroize::Zeroize;

const MAGIC: &[u8; 4] = b"SDV1";
const CT_LEN: usize = 1088;
const HEADER: usize = 4 + CT_LEN + 4 + 8;
const CHUNK: usize = 256 * 1024;
const TAG: usize = 16;
pub const MIN_PASSWORD: usize = 6;

// ------------------------------------------------------------------ on disk

#[derive(Serialize, Deserialize)]
struct Lock {
    v: u32,
    id: String,
    /// Older folders kept their name here in the clear; new ones leave it empty.
    #[serde(default)]
    name: String,
    #[serde(default)]
    kdf: String,
    #[serde(default)]
    rounds: u32,
    salt: String,
    nonce: String,
    body: String,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq)]
pub enum Kind {
    Video,
    Audio,
    Photo,
    /// Any other file: kept and given back on request.
    Other,
    /// A web address kept in the list (nothing to encrypt but the address itself).
    Link,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub id: String,
    pub name: String,
}

#[cfg(test)]
static TEST_ROOT: OnceLock<PathBuf> = OnceLock::new();

#[cfg(test)]
pub fn use_test_root(p: PathBuf) {
    let _ = TEST_ROOT.set(p);
}

fn root() -> PathBuf {
    #[cfg(test)]
    if let Some(r) = TEST_ROOT.get() {
        return r.clone();
    }
    crate::library_state_path().with_file_name("vaults")
}

fn dir_of(id: &str) -> Option<PathBuf> {
    // Ids are ours (hex); anything else never reaches the file system.
    (id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| root().join(id))
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn unb64(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).map_err(|_| "damaged".to_string())
}

fn random<const N: usize>() -> [u8; N] {
    crate::party_crypto::random::<N>()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn write_private(p: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, p).map_err(|e| e.to_string())
}

pub(crate) fn hkdf32(secret: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let _ = Hkdf::<Sha256>::new(None, secret).expand(info, &mut out);
    out
}

const ARGON: &str = "argon2id";

fn password_key(pass: &str, salt: &[u8], rounds: u32, kdf: &str) -> Result<[u8; 32], String> {
    let mut s = if kdf == ARGON {
        crate::party_crypto::argon2id(pass, salt).ok_or("Not enough memory to check the password.")?
    } else {
        crate::party_crypto::stretch_n(pass, salt, rounds)
    };
    let k = hkdf32(&s, b"streamd vault password v1");
    s.zeroize();
    Ok(k)
}

/// The wrapped key file for a folder: the seed sealed under a key from the password.
fn wrap_lock(id: &str, seed: &[u8], password: &str) -> Result<Vec<u8>, String> {
    let (salt, nonce) = (random::<16>(), random::<12>());
    let mut key = password_key(password, &salt, 0, ARGON)?;
    let body = ChaCha20Poly1305::new((&key).into()).encrypt(&Nonce::from(nonce), Payload { msg: seed, aad: id.as_bytes() });
    key.zeroize();
    let lock = Lock { v: 1, id: id.to_string(), name: String::new(), kdf: ARGON.into(), rounds: 0, salt: b64(&salt), nonce: b64(&nonce), body: b64(&body.map_err(|_| "could not encrypt".to_string())?) };
    serde_json::to_vec(&lock).map_err(|e| e.to_string())
}

/// Proves the password and gives back the folder's seed.
fn open_lock(id: &str, password: &str) -> Result<(Vec<u8>, Lock), String> {
    let dir = dir_of(id).ok_or("Folder not found.")?;
    let raw = std::fs::read(dir.join("lock.json")).map_err(|_| "Folder not found.".to_string())?;
    let l: Lock = serde_json::from_slice(&raw).map_err(|_| "This folder is damaged.".to_string())?;
    if l.id != id || l.v != 1 || (l.kdf != ARGON && !(100_000..=10_000_000).contains(&l.rounds)) {
        return Err("This folder is damaged.".into());
    }
    let salt = unb64(&l.salt)?;
    let nonce: [u8; 12] = unb64(&l.nonce)?.try_into().map_err(|_| "This folder is damaged.".to_string())?;
    let body = unb64(&l.body)?;
    let mut key = password_key(password, &salt, l.rounds, &l.kdf)?;
    let plain = ChaCha20Poly1305::new((&key).into()).decrypt(&Nonce::from(nonce), Payload { msg: &body, aad: id.as_bytes() });
    key.zeroize();
    let plain = plain.map_err(|_| "Wrong password.".to_string())?;
    if plain.len() != 64 {
        return Err("This folder is damaged.".into());
    }
    Ok((plain, l))
}

// ------------------------------------------------------------------ unlocked folders

struct Seed([u8; 64]);

impl Drop for Seed {
    fn drop(&mut self) {
        crate::harden::unpin(self.0.as_ptr(), 64);
        self.0.zeroize();
    }
}

fn open_folders() -> &'static Mutex<HashMap<String, Arc<Seed>>> {
    static S: OnceLock<Mutex<HashMap<String, Arc<Seed>>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn seed_of(id: &str) -> Result<Arc<Seed>, String> {
    open_folders().lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned().ok_or_else(|| "This folder is locked.".to_string())
}

pub fn random_hex() -> String {
    hex(&random::<8>())
}

pub fn is_open(id: &str) -> bool {
    open_folders().lock().unwrap_or_else(|e| e.into_inner()).contains_key(id)
}

pub fn lock(id: &str) {
    open_folders().lock().unwrap_or_else(|e| e.into_inner()).remove(id);
}

pub fn lock_all() {
    open_folders().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn dk(seed: &Seed) -> DecapsulationKey<MlKem768> {
    DecapsulationKey::<MlKem768>::from_seed(seed.0.into())
}

// ------------------------------------------------------------------ folders

#[cfg(test)]
pub fn list() -> Vec<Folder> {
    let mut out: Vec<(u64, Folder)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root()) {
        for e in rd.flatten() {
            let Ok(raw) = std::fs::read(e.path().join("lock.json")) else { continue };
            let Ok(l) = serde_json::from_slice::<Lock>(&raw) else { continue };
            if Some(e.path()) != dir_of(&l.id) {
                continue;
            }
            let made = e.metadata().and_then(|m| m.created().or_else(|_| m.modified())).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            out.push((made, Folder { id: l.id, name: l.name }));
        }
    }
    out.sort_by_key(|(t, f)| (*t, f.name.clone()));
    out.into_iter().map(|(_, f)| f).collect()
}

fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(40).collect()
}

/// Makes a folder and leaves it unlocked.
pub fn create(name: &str, password: &str) -> Result<Folder, String> {
    let name = clean_name(name);
    if name.is_empty() {
        return Err("Give the folder a name.".into());
    }
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("Use at least {MIN_PASSWORD} characters."));
    }
    let id = hex(&random::<8>());
    let dir = dir_of(&id).ok_or("bad id")?;
    std::fs::create_dir_all(dir.join("blobs")).map_err(|e| e.to_string())?;
    let mut seed = Seed(random::<64>());
    let res = wrap_lock(&id, &seed.0, password).and_then(|j| write_private(&dir.join("lock.json"), &j));
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    let s = Arc::new(Seed(seed.0));
    crate::harden::pin(s.0.as_ptr(), 64);
    seed.0.zeroize();
    open_folders().lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), s);
    save_items(&id, &[])?;
    Ok(Folder { id, name })
}

/// `Err` carries a sentence for the screen; a wrong password is just "Wrong password."
pub fn unlock(id: &str, password: &str) -> Result<(), String> {
    let (mut plain, l) = open_lock(id, password)?;
    let mut seed = Seed([0; 64]);
    seed.0.copy_from_slice(&plain);
    // A folder made the old way (PBKDF2, folder name in the clear) is brought up to date now
    // that the password is proven.
    if l.kdf != ARGON || !l.name.is_empty() {
        if let (Some(dir), Ok(j)) = (dir_of(id), wrap_lock(id, &plain, password)) {
            let _ = write_private(&dir.join("lock.json"), &j);
        }
    }
    plain.zeroize();
    let seed = Arc::new(seed);
    crate::harden::pin(seed.0.as_ptr(), 64);
    open_folders().lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), seed);
    Ok(())
}

/// Deletes the folder and everything encrypted in it.
pub fn delete(id: &str) {
    lock(id);
    if let Some(d) = dir_of(id) {
        // Overwrite the wrapped key first: without it nothing in the folder can ever be read,
        // even if a deleted file is later recovered from the disk.
        let lockfile = d.join("lock.json");
        if let Ok(m) = std::fs::metadata(&lockfile) {
            let _ = std::fs::write(&lockfile, vec![0u8; m.len() as usize]);
            let _ = std::fs::write(&lockfile, random_bytes(m.len() as usize));
        }
        // And the header of every file (it holds that file's key material).
        if let Ok(rd) = std::fs::read_dir(d.join("blobs")) {
            for e in rd.flatten() {
                if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(e.path()) {
                    let _ = f.write_all(&random_bytes(HEADER));
                    let _ = f.sync_all();
                }
            }
        }
        let _ = std::fs::remove_dir_all(d);
    }
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    let _ = getrandom::fill(&mut v);
    v
}

// ------------------------------------------------------------------ items

fn index_key(seed: &Seed) -> [u8; 32] {
    hkdf32(&seed.0, b"streamd vault index v1")
}

fn save_items(id: &str, items: &[Item]) -> Result<(), String> {
    let seed = seed_of(id)?;
    let dir = dir_of(id).ok_or("bad id")?;
    let mut key = index_key(&seed);
    let nonce = random::<12>();
    let mut json = serde_json::to_vec(items).map_err(|e| e.to_string())?;
    // Spaces after the JSON are ignored; they hide how many files there are.
    json.resize(json.len().div_ceil(4096) * 4096, b' ');
    let ct = ChaCha20Poly1305::new((&key).into()).encrypt(&Nonce::from(nonce), Payload { msg: &json, aad: id.as_bytes() }).map_err(|_| "could not encrypt".to_string());
    key.zeroize();
    write_private(&dir.join("index.enc"), &[nonce.as_slice(), &ct?].concat())
}

pub fn items(id: &str) -> Result<Vec<Item>, String> {
    let seed = seed_of(id)?;
    let dir = dir_of(id).ok_or("bad id")?;
    let raw = std::fs::read(dir.join("index.enc")).map_err(|_| "This folder is damaged.".to_string())?;
    if raw.len() < 12 + TAG {
        return Err("This folder is damaged.".into());
    }
    let mut key = index_key(&seed);
    let plain = ChaCha20Poly1305::new((&key).into()).decrypt(&Nonce::try_from(&raw[..12]).map_err(|_| "This folder is damaged.".to_string())?, Payload { msg: &raw[12..], aad: id.as_bytes() });
    key.zeroize();
    let plain = plain.map_err(|_| "The list in this folder was changed and can't be trusted.".to_string())?;
    serde_json::from_slice(&plain).map_err(|_| "This folder is damaged.".to_string())
}

/// Files are padded up to the next step (at most 12.5% larger), so a file's exact size isn't
/// readable from the disk. The real length is in the sealed header.
fn padded_len(n: u64) -> u64 {
    let n = n.max(64 * 1024);
    let step = 1u64 << (63 - n.leading_zeros()).saturating_sub(3);
    n.div_ceil(step) * step
}

fn chunk_nonce(prefix: &[u8; 4], i: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(prefix);
    n[4..].copy_from_slice(&i.to_be_bytes());
    Nonce::from(n)
}

/// Encrypts a file into the folder. `done` counts plain bytes written so the screen can show progress.
pub fn import(id: &str, path: &Path, done: &AtomicU64) -> Result<Item, String> {
    let mut src = std::fs::File::open(path).map_err(|e| format!("Couldn't open the file: {e}"))?;
    let len = src.metadata().map_err(|e| e.to_string())?.len();
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("video").to_string();
    import_stream(id, &name, len, &mut src, done)
}

/// Same, from any reader that yields exactly `len` bytes (a file, or an entry of a `.streamd`).
pub fn import_stream(id: &str, name: &str, len: u64, src: &mut dyn Read, done: &AtomicU64) -> Result<Item, String> {
    let seed = seed_of(id)?;
    let dir = dir_of(id).ok_or("bad id")?;
    let name = name.to_string();
    let path = Path::new(&name);
    let kind = if crate::is_audio_ext(path) {
        Kind::Audio
    } else if crate::is_photo_ext(path) {
        Kind::Photo
    } else if crate::is_video_ext(path) || has_ext(path, &["3gp", "3g2", "mts", "vob", "ogv", "divx", "asf", "rm", "rmvb", "mxf", "f4v"]) {
        Kind::Video
    } else {
        Kind::Other
    };
    let (ct, mut shared) = dk(&seed).encapsulation_key().clone().encapsulate();
    let mut key = hkdf32(shared.as_slice(), b"streamd vault file v1");
    shared.as_mut_slice().zeroize();
    let prefix = random::<4>();
    let mut header = Vec::with_capacity(HEADER);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(ct.as_slice());
    header.extend_from_slice(&prefix);
    header.extend_from_slice(&len.to_le_bytes());
    debug_assert_eq!(header.len(), HEADER);
    let item_id = hex(&random::<8>());
    let blob = dir.join("blobs").join(format!("{item_id}.sdv"));
    let tmp = blob.with_extension("tmp");
    let cipher = ChaCha20Poly1305::new((&key).into());
    key.zeroize();
    let result = (|| -> Result<(), String> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp).map_err(|e| e.to_string())?);
        out.write_all(&header).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; CHUNK];
        let (mut index, mut left) = (0u64, len);
        while left > 0 {
            let want = (left as usize).min(CHUNK);
            src.read_exact(&mut buf[..want]).map_err(|e| format!("Couldn't read the file: {e}"))?;
            let sealed = cipher.encrypt(&chunk_nonce(&prefix, index), Payload { msg: &buf[..want], aad: &header }).map_err(|_| "could not encrypt".to_string())?;
            out.write_all(&sealed).map_err(|e| e.to_string())?;
            left -= want as u64;
            index += 1;
            done.fetch_add(want as u64, Relaxed);
        }
        buf.zeroize();
        let real = HEADER as u64 + len + len.div_ceil(CHUNK as u64) * TAG as u64;
        let mut pad = padded_len(real) - real;
        while pad > 0 {
            let n = pad.min(64 * 1024) as usize;
            out.write_all(&random_bytes(n)).map_err(|e| e.to_string())?;
            pad -= n as u64;
        }
        out.flush().map_err(|e| e.to_string())?;
        out.get_ref().sync_all().map_err(|e| e.to_string())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &blob).map_err(|e| e.to_string())?;
    let item = Item { id: item_id, name, kind, size: len, link: None };
    let mut all = items(id)?;
    all.push(item.clone());
    save_items(id, &all).inspect_err(|_| {
        let _ = std::fs::remove_file(&blob);
    })?;
    Ok(item)
}

/// Keeps a web address in the folder's sealed list.
pub fn add_link(id: &str, name: &str, url: &str) -> Result<Item, String> {
    let item = Item { id: hex(&random::<8>()), name: clean_name(name), kind: Kind::Link, size: 0, link: Some(url.to_string()) };
    let mut all = items(id)?;
    all.push(item.clone());
    save_items(id, &all)?;
    Ok(item)
}

/// Decrypts a whole (small) item into memory, for photos.
pub fn read_all(id: &str, item_id: &str, max: u64) -> Result<Vec<u8>, String> {
    let r = open_reader(id, item_id)?;
    if r.len() > max {
        return Err("That file is too large to open here. Save a copy instead.".into());
    }
    let mut out = vec![0u8; r.len() as usize];
    let mut at = 0usize;
    while at < out.len() {
        let n = r.read_at(at as u64, &mut out[at..]).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("The encrypted file is incomplete.".into());
        }
        at += n;
    }
    Ok(out)
}

/// Writes a decrypted copy of an item to `dest` (the only way plain data leaves a folder).
pub fn export(id: &str, item_id: &str, dest: &Path) -> Result<(), String> {
    let r = open_reader(id, item_id)?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(dest).map_err(|e| e.to_string())?);
    let mut buf = vec![0u8; CHUNK];
    let mut at = 0u64;
    while at < r.len() {
        let n = r.read_at(at, &mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("The encrypted file is incomplete.".into());
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        at += n as u64;
    }
    buf.zeroize();
    out.flush().map_err(|e| e.to_string())
}

/// Sets a new password. Needs the old one, even though the folder is open.
pub fn change_password(id: &str, old: &str, new: &str) -> Result<(), String> {
    if new.chars().count() < MIN_PASSWORD {
        return Err(format!("Use at least {MIN_PASSWORD} characters."));
    }
    let dir = dir_of(id).ok_or("Folder not found.")?;
    // Proves the old password and gives the seed, without touching what is open.
    let (mut seed, _) = open_lock(id, old)?;
    let j = wrap_lock(id, &seed, new);
    seed.zeroize();
    write_private(&dir.join("lock.json"), &j?)
}

pub fn remove_item(id: &str, item_id: &str) -> Result<(), String> {
    let dir = dir_of(id).ok_or("bad id")?;
    let mut all = items(id)?;
    let before = all.len();
    all.retain(|i| i.id != item_id);
    if all.len() != before {
        save_items(id, &all)?;
    }
    if item_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        let _ = std::fs::remove_file(dir.join("blobs").join(format!("{item_id}.sdv")));
    }
    Ok(())
}

// ------------------------------------------------------------------ reading

/// Random-access reader over one sealed file. Holds only that file's key.
pub struct Reader {
    file: Mutex<std::fs::File>,
    cipher: ChaCha20Poly1305,
    prefix: [u8; 4],
    header: Vec<u8>,
    len: u64,
    last: Mutex<Option<(u64, Vec<u8>)>>,
}

impl Reader {
    pub fn len(&self) -> u64 {
        self.len
    }

    fn chunk(&self, index: u64) -> std::io::Result<Vec<u8>> {
        if let Some((i, d)) = self.last.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if *i == index {
                return Ok(d.clone());
            }
        }
        let start = index * CHUNK as u64;
        let plain = (self.len - start).min(CHUNK as u64) as usize;
        let mut ct = vec![0u8; plain + TAG];
        {
            let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
            f.seek(SeekFrom::Start(HEADER as u64 + index * (CHUNK + TAG) as u64))?;
            f.read_exact(&mut ct)?;
        }
        let data = self
            .cipher
            .decrypt(&chunk_nonce(&self.prefix, index), Payload { msg: &ct, aad: &self.header })
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "sealed data was changed"))?;
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((index, data.clone()));
        Ok(data)
    }

    /// Reads up to `buf.len()` bytes at `offset`. 0 means the end.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let mut done = 0;
        let mut pos = offset;
        while done < buf.len() && pos < self.len {
            let c = self.chunk(pos / CHUNK as u64)?;
            let inside = (pos % CHUNK as u64) as usize;
            let n = (c.len() - inside).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&c[inside..inside + n]);
            done += n;
            pos += n as u64;
        }
        Ok(done)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some((_, d)) = self.last.get_mut().unwrap_or_else(|e| e.into_inner()).as_mut() {
            d.zeroize();
        }
    }
}

pub fn open_reader(id: &str, item_id: &str) -> Result<Arc<Reader>, String> {
    let seed = seed_of(id)?;
    let dir = dir_of(id).ok_or("bad id")?;
    if !items(id)?.iter().any(|i| i.id == item_id) {
        return Err("That item isn't in this folder.".into());
    }
    let mut file = std::fs::File::open(dir.join("blobs").join(format!("{item_id}.sdv"))).map_err(|_| "The encrypted file is missing.".to_string())?;
    let mut header = vec![0u8; HEADER];
    file.read_exact(&mut header).map_err(|_| "The encrypted file is damaged.".to_string())?;
    if &header[..4] != MAGIC {
        return Err("The encrypted file is damaged.".into());
    }
    let ct = ml_kem::Ciphertext::<MlKem768>::try_from(&header[4..4 + CT_LEN]).map_err(|_| "The encrypted file is damaged.".to_string())?;
    let mut shared = dk(&seed).decapsulate(&ct);
    let mut key = hkdf32(shared.as_slice(), b"streamd vault file v1");
    shared.as_mut_slice().zeroize();
    let prefix: [u8; 4] = header[4 + CT_LEN..8 + CT_LEN].try_into().unwrap();
    let len = u64::from_le_bytes(header[8 + CT_LEN..HEADER].try_into().unwrap());
    // The file has to be exactly as long as its header says, or it was cut short.
    let chunks = len.div_ceil(CHUNK as u64);
    let want = HEADER as u64 + len + chunks * TAG as u64;
    let have = file.metadata().map_err(|e| e.to_string())?.len();
    if have != want && have != padded_len(want) {
        key.zeroize();
        return Err("The encrypted file is incomplete.".into());
    }
    let cipher = ChaCha20Poly1305::new((&key).into());
    key.zeroize();
    Ok(Arc::new(Reader { file: Mutex::new(file), cipher, prefix, header, len, last: Mutex::new(None) }))
}

// ------------------------------------------------------------------ handing a file to the player

fn streams() -> &'static Mutex<HashMap<String, Arc<Reader>>> {
    static S: OnceLock<Mutex<HashMap<String, Arc<Reader>>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// The address mpv is given. Unguessable, and good only inside this process.
pub fn publish(reader: Arc<Reader>) -> String {
    let token = hex(&random::<16>());
    let mut s = streams().lock().unwrap_or_else(|e| e.into_inner());
    // A few at once (the player, and a dub that is still running on the previous video).
    while s.len() >= 4 {
        let Some(k) = s.keys().next().cloned() else { break };
        s.remove(&k);
    }
    s.insert(token.clone(), reader);
    format!("sdvault://{token}")
}

pub fn stream_for(uri: &str) -> Option<Arc<Reader>> {
    let token = uri.strip_prefix("sdvault://")?;
    streams().lock().unwrap_or_else(|e| e.into_inner()).get(token).cloned()
}

pub fn drop_streams() {
    streams().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_items_and_random_access() {
        let dir = std::env::temp_dir().join(format!("streamd-vs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = TEST_ROOT.set(dir.join("vaults"));

        assert!(create("Trips", "short").is_err());
        let f = create("Trips", "hunter2hunter2").unwrap();
        // The folder's name is not kept on disk; the library keeps it (sealed).
        assert_eq!(list().iter().map(|x| x.id.clone()).collect::<Vec<_>>(), vec![f.id.clone()]);

        // 2.6 chunks of data that isn't all zeros.
        let data: Vec<u8> = (0..(CHUNK * 2 + 150_000)).map(|i| (i * 31 % 251) as u8).collect();
        let src = dir.join("holiday secret clip.mp4");
        std::fs::write(&src, &data).unwrap();
        let done = AtomicU64::new(0);
        let item = import(&f.id, &src, &done).unwrap();
        assert_eq!(done.load(Relaxed), data.len() as u64);
        assert_eq!(items(&f.id).unwrap(), vec![item.clone()]);
        assert_eq!(item.kind, Kind::Video);

        // What is on disk has neither the bytes nor the name.
        let mut seen = String::new();
        let mut all = Vec::new();
        for e in walk(&dir.join("vaults")) {
            seen.push_str(&e.to_string_lossy());
            all.extend(std::fs::read(&e).unwrap());
        }
        assert!(!seen.contains("holiday"));
        assert!(!all.windows(64).any(|w| w == &data[1000..1064]));
        assert!(!String::from_utf8_lossy(&all).contains("holiday secret clip"));

        // Seeking anywhere returns the right bytes, including across chunk edges and the end.
        let r = open_reader(&f.id, &item.id).unwrap();
        assert_eq!(r.len(), data.len() as u64);
        for (off, n) in [(0usize, 100usize), (CHUNK - 10, 50), (CHUNK * 2 - 1, 5), (data.len() - 20, 100), (777, CHUNK + 5)] {
            let mut buf = vec![0u8; n];
            let got = r.read_at(off as u64, &mut buf).unwrap();
            let end = (off + n).min(data.len());
            assert_eq!(&buf[..got], &data[off..end], "offset {off}");
        }
        assert_eq!(r.read_at(data.len() as u64, &mut [0u8; 4]).unwrap(), 0);

        // The player gets it through a one-off address.
        let uri = publish(r.clone());
        assert!(stream_for(&uri).is_some() && stream_for("sdvault://nope").is_none());

        // The loopback address ffmpeg uses (previews, dubbing) serves decrypted ranges from memory.
        {
            use std::io::{Read as _, Write as _};
            let url = crate::cast_send::vault_loopback(&uri).unwrap();
            let rest = url.strip_prefix("http://").unwrap();
            let (host, path) = rest.split_once('/').unwrap();
            let get = |range: &str, path: &str| {
                let mut c = std::net::TcpStream::connect(host).unwrap();
                write!(c, "GET /{path} HTTP/1.1\r\nHost: x\r\nRange: {range}\r\nConnection: close\r\n\r\n").unwrap();
                let mut out = Vec::new();
                c.read_to_end(&mut out).unwrap();
                out
            };
            let resp = get("bytes=10-19", path);
            let at = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            assert!(resp.starts_with(b"HTTP/1.1 206"));
            assert_eq!(&resp[at..], &data[10..20]);
            let bad = get("bytes=0-3", &path.replace("/v/", "/v/").replacen(&path[2..], "wrongtoken/x", 1));
            assert!(bad.starts_with(b"HTTP/1.1 404"));
        }
        drop_streams();

        // Sizes on disk are padded, and padding never changes what is read back.
        let blob = std::fs::metadata(root().join(&f.id).join("blobs").join(format!("{}.sdv", item.id))).unwrap().len();
        assert_eq!(blob, padded_len(HEADER as u64 + data.len() as u64 + (data.len() as u64).div_ceil(CHUNK as u64) * TAG as u64));
        assert!(padded_len(1_000_000) >= 1_000_000 && padded_len(1_000_000) <= 1_125_000);
        // New folders keep their name out of the clear and use Argon2id.
        let lock_text = std::fs::read_to_string(root().join(&f.id).join("lock.json")).unwrap();
        assert!(lock_text.contains("argon2id") && !lock_text.contains("Trips"));

        // A folder from before (PBKDF2, name in the clear) opens, and is upgraded on the spot.
        {
            let seed = seed_of(&f.id).unwrap();
            let (salt, nonce) = ([7u8; 16], [9u8; 12]);
            let key = password_key("hunter2hunter2", &salt, 100_000, "").unwrap();
            let body = ChaCha20Poly1305::new((&key).into()).encrypt(&Nonce::from(nonce), Payload { msg: &seed.0, aad: f.id.as_bytes() }).unwrap();
            let old = Lock { v: 1, id: f.id.clone(), name: "Trips".into(), kdf: String::new(), rounds: 100_000, salt: b64(&salt), nonce: b64(&nonce), body: b64(&body) };
            write_private(&root().join(&f.id).join("lock.json"), &serde_json::to_vec(&old).unwrap()).unwrap();
            lock(&f.id);
            unlock(&f.id, "hunter2hunter2").unwrap();
            let now = std::fs::read_to_string(root().join(&f.id).join("lock.json")).unwrap();
            assert!(now.contains("argon2id") && !now.contains("Trips"));
            lock(&f.id);
            unlock(&f.id, "hunter2hunter2").unwrap();
        }

        // Locked: nothing opens, and a wrong password changes nothing.
        lock(&f.id);
        assert!(items(&f.id).is_err() && open_reader(&f.id, &item.id).is_err());
        assert_eq!(unlock(&f.id, "wrong password").unwrap_err(), "Wrong password.");
        assert!(!is_open(&f.id));
        unlock(&f.id, "hunter2hunter2").unwrap();
        assert_eq!(items(&f.id).unwrap().len(), 1);

        // Tampering is caught, not played back as noise.
        let blob = dir.join("vaults").join(&f.id).join("blobs").join(format!("{}.sdv", item.id));
        let mut raw = std::fs::read(&blob).unwrap();
        raw[HEADER + 5000] ^= 1;
        std::fs::write(&blob, &raw).unwrap();
        let bad = open_reader(&f.id, &item.id).unwrap();
        assert!(bad.read_at(0, &mut [0u8; 10]).is_err());
        raw.truncate(raw.len() - 100);
        std::fs::write(&blob, &raw).unwrap();
        assert!(open_reader(&f.id, &item.id).is_err());

        // Any file type, links, a copy given back, and a new password.
        let note = dir.join("notes.txt");
        std::fs::write(&note, b"my diary").unwrap();
        let other = import(&f.id, &note, &done).unwrap();
        assert_eq!(other.kind, Kind::Other);
        assert_eq!(read_all(&f.id, &other.id, 1 << 20).unwrap(), b"my diary");
        let link = add_link(&f.id, "Clip", "https://example.org/a.mp4").unwrap();
        assert_eq!(items(&f.id).unwrap().last().unwrap(), &link);
        let back = dir.join("copy.txt");
        export(&f.id, &other.id, &back).unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), b"my diary");
        assert_eq!(change_password(&f.id, "not it", "brand new pass").unwrap_err(), "Wrong password.");
        change_password(&f.id, "hunter2hunter2", "brand new pass").unwrap();
        lock(&f.id);
        assert!(unlock(&f.id, "hunter2hunter2").is_err());
        unlock(&f.id, "brand new pass").unwrap();
        assert_eq!(read_all(&f.id, &other.id, 1 << 20).unwrap(), b"my diary");

        remove_item(&f.id, &item.id).unwrap();
        assert!(!items(&f.id).unwrap().iter().any(|i| i.id == item.id) && !blob.exists());
        delete(&f.id);
        assert!(list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn walk(d: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
        out
    }
}

fn has_ext(path: &Path, list: &[&str]) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| list.iter().any(|x| e.eq_ignore_ascii_case(x)))
}
