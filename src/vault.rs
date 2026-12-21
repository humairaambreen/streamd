//! Post-quantum sealed storage for secrets (API keys).
//!
//! Layout of a sealed file:
//! * a fresh ML-KEM-768 (FIPS 203) encapsulation per save, so every file has its own one-time key,
//! * HKDF-SHA256 turns the KEM shared secret into a 256-bit key,
//! * ChaCha20-Poly1305 seals the payload (ML-KEM only moves a key; some symmetric cipher must
//!   do the bulk work, and a 256-bit key is the quantum-safe choice there),
//! * an ML-DSA-65 (FIPS 204) signature over the whole envelope, checked before anything is
//!   decrypted, so a tampered or swapped file is rejected up front.
//!
//! The two long-term seeds (KEM 64 bytes, DSA 32 bytes) live in owner-only hidden files beside the
//! app data (no Keychain). That protects against copied or synced sealed files and against
//! tampering, not against someone who can already read your whole account.

use chacha20poly1305::{aead::Aead, ChaCha20Poly1305, KeyInit as _, Nonce};
use hkdf::Hkdf;
use ml_dsa::{signature::Keypair as _, MlDsa65, Signer, Verifier};
use ml_kem::{
    kem::{Decapsulate, Encapsulate},
    DecapsulationKey, MlKem768,
};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

const MAGIC: &str = "streamd-vault";
const VERSION: u32 = 1;
const INFO: &[u8] = b"streamd vault v1 chacha20poly1305";

#[derive(Serialize, Deserialize)]
struct Envelope {
    magic: String,
    v: u32,
    kem: String,   // ML-KEM-768 ciphertext, base64
    nonce: String, // 96-bit, base64
    body: String,  // AEAD output, base64
    sig: String,   // ML-DSA-65 over magic|v|kem|nonce|body, base64
}

#[derive(Debug)]
pub enum VaultError {
    Missing,
    Corrupt,
    BadSignature,
    Crypto,
    Io(String),
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "sealed file not found"),
            Self::Corrupt => write!(f, "sealed file is damaged"),
            Self::BadSignature => write!(f, "signature check failed, file was modified"),
            Self::Crypto => write!(f, "could not decrypt"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Seeds: owner-only files.
// ---------------------------------------------------------------------------

pub struct Seeds {
    kem: [u8; 64],
    dsa: [u8; 32],
}

impl Drop for Seeds {
    fn drop(&mut self) {
        self.kem.zeroize();
        self.dsa.zeroize();
    }
}

fn fallback_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".{name}.seed"))
}

enum SeedRead {
    Found,
    Absent,
}

fn read_seed(dir: &Path, name: &str, out: &mut [u8]) -> SeedRead {
    if let Ok(v) = std::fs::read(fallback_file(dir, name)) {
        if v.len() == out.len() {
            out.copy_from_slice(&v);
            return SeedRead::Found;
        }
    }
    SeedRead::Absent
}

fn write_seed(dir: &Path, name: &str, seed: &[u8]) {
    let p = fallback_file(dir, name);
    let _ = std::fs::write(&p, seed);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
}

fn load_or_create_seeds(dir: &Path, create: bool) -> Option<Seeds> {
    if let Some((d, s)) = unlocked().lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if d == dir {
            return Some(Seeds { kem: s.kem, dsa: s.dsa });
        }
    }
    // Protected by a passphrase and not yet unlocked: never fall back to plain seeds or make new
    // ones, or the existing files would become unreadable.
    if locked_file(dir).exists() {
        return None;
    }
    let mut s = Seeds { kem: [0; 64], dsa: [0; 32] };
    let kem = read_seed(dir, "kem", &mut s.kem);
    let dsa = read_seed(dir, "dsa", &mut s.dsa);
    if matches!(kem, SeedRead::Found) && matches!(dsa, SeedRead::Found) {
        return Some(s);
    }
    if !create {
        return None;
    }
    getrandom::fill(&mut s.kem).ok()?;
    getrandom::fill(&mut s.dsa).ok()?;
    write_seed(dir, "kem", &s.kem);
    write_seed(dir, "dsa", &s.dsa);
    Some(s)
}

// ---------------------------------------------------------------------------
// Optional passphrase: the seeds are stored wrapped, and only live in memory once unlocked.
// ---------------------------------------------------------------------------

const WRAP_INFO: &[u8] = b"streamd seed wrap v1";

#[derive(Serialize, Deserialize)]
struct Wrapped {
    v: u32,
    #[serde(default)]
    kdf: String,
    #[serde(default)]
    rounds: u32,
    salt: String,
    nonce: String,
    body: String,
}

fn unlocked() -> &'static std::sync::Mutex<Option<(PathBuf, Seeds)>> {
    static U: std::sync::OnceLock<std::sync::Mutex<Option<(PathBuf, Seeds)>>> = std::sync::OnceLock::new();
    static PIN: std::sync::Once = std::sync::Once::new();
    let m = U.get_or_init(Default::default);
    // The unlocked keys live here, in a static that never moves: keep it out of swap.
    PIN.call_once(|| crate::harden::pin(std::ptr::from_ref(m).cast(), std::mem::size_of_val(m)));
    m
}

fn locked_file(dir: &Path) -> PathBuf {
    dir.join(".seeds.locked")
}

/// A passphrase is set for this folder.
pub fn has_passphrase(dir: &Path) -> bool {
    locked_file(dir).exists()
}

/// A passphrase is set and hasn't been entered yet in this run.
pub fn is_locked(dir: &Path) -> bool {
    has_passphrase(dir)
        && !unlocked().lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(d, _)| d == dir)
}

const ARGON: &str = "argon2id";

fn wrap_key(pass: &str, salt: &[u8], rounds: u32, kdf: &str) -> Result<[u8; 32], VaultError> {
    let stretched = if kdf == ARGON {
        crate::party_crypto::argon2id(pass, salt).ok_or(VaultError::Crypto)?
    } else {
        crate::party_crypto::stretch_n(pass, salt, rounds)
    };
    let mut key = [0u8; 32];
    let _ = Hkdf::<Sha256>::new(Some(salt), &stretched).expand(WRAP_INFO, &mut key);
    Ok(key)
}

fn write_private(p: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| VaultError::Io(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, p).map_err(|e| VaultError::Io(e.to_string()))
}

fn wrap_seeds(s: &Seeds, pass: &str) -> Result<Vec<u8>, VaultError> {
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut salt).map_err(|_| VaultError::Crypto)?;
    getrandom::fill(&mut nonce).map_err(|_| VaultError::Crypto)?;
    let mut key = wrap_key(pass, &salt, 0, ARGON)?;
    let mut plain = [s.kem.as_slice(), s.dsa.as_slice()].concat();
    let body = ChaCha20Poly1305::new((&key).into())
        .encrypt(&Nonce::from(nonce), plain.as_slice())
        .map_err(|_| VaultError::Crypto);
    key.zeroize();
    plain.zeroize();
    let w = Wrapped { v: 1, kdf: ARGON.into(), rounds: 0, salt: b64(&salt), nonce: b64(&nonce), body: b64(&body?) };
    serde_json::to_vec(&w).map_err(|_| VaultError::Crypto)
}

fn unwrap_seeds(raw: &[u8], pass: &str) -> Result<Seeds, VaultError> {
    let w: Wrapped = serde_json::from_slice(raw).map_err(|_| VaultError::Corrupt)?;
    if w.v != 1 || (w.kdf != ARGON && !(100_000..=10_000_000).contains(&w.rounds)) {
        return Err(VaultError::Corrupt);
    }
    let salt = unb64(&w.salt)?;
    let nonce: [u8; 12] = unb64(&w.nonce)?.try_into().map_err(|_| VaultError::Corrupt)?;
    let body = unb64(&w.body)?;
    let mut key = wrap_key(pass, &salt, w.rounds, &w.kdf)?;
    let plain = ChaCha20Poly1305::new((&key).into()).decrypt(&Nonce::from(nonce), body.as_slice());
    key.zeroize();
    let mut plain = plain.map_err(|_| VaultError::Crypto)?;
    if plain.len() != 96 {
        plain.zeroize();
        return Err(VaultError::Corrupt);
    }
    let mut s = Seeds { kem: [0; 64], dsa: [0; 32] };
    s.kem.copy_from_slice(&plain[..64]);
    s.dsa.copy_from_slice(&plain[64..]);
    plain.zeroize();
    Ok(s)
}

/// Enters the passphrase. `Err(Crypto)` means it was wrong.
pub fn unlock(dir: &Path, pass: &str) -> Result<(), VaultError> {
    let raw = std::fs::read(locked_file(dir)).map_err(|_| VaultError::Missing)?;
    let s = unwrap_seeds(&raw, pass)?;
    // A passphrase wrapped the old way (PBKDF2) is re-wrapped with Argon2id now that it's proven.
    if serde_json::from_slice::<Wrapped>(&raw).is_ok_and(|w| w.kdf != ARGON) {
        if let Ok(new) = wrap_seeds(&s, pass) {
            let _ = write_private(&locked_file(dir), &new);
        }
    }
    *unlocked().lock().unwrap_or_else(|e| e.into_inner()) = Some((dir.to_path_buf(), s));
    Ok(())
}

/// Sets or changes the passphrase. The plain seed files are removed once the wrapped copy is safe.
pub fn set_passphrase(dir: &Path, pass: &str) -> Result<(), VaultError> {
    if is_locked(dir) {
        return Err(VaultError::Crypto);
    }
    let seeds = load_or_create_seeds(dir, true).ok_or(VaultError::Crypto)?;
    let wrapped = wrap_seeds(&seeds, pass)?;
    write_private(&locked_file(dir), &wrapped)?;
    // Check it opens before the plain copy goes.
    let check = unwrap_seeds(&wrapped, pass)?;
    if check.kem != seeds.kem || check.dsa != seeds.dsa {
        return Err(VaultError::Crypto);
    }
    *unlocked().lock().unwrap_or_else(|e| e.into_inner()) = Some((dir.to_path_buf(), Seeds { kem: seeds.kem, dsa: seeds.dsa }));
    let _ = std::fs::remove_file(fallback_file(dir, "kem"));
    let _ = std::fs::remove_file(fallback_file(dir, "dsa"));
    Ok(())
}

fn device_file(dir: &Path) -> PathBuf {
    dir.join(".seeds.device")
}

#[derive(Serialize, Deserialize)]
struct DeviceWrapped {
    v: u32,
    nonce: String,
    body: String,
}

/// Is the passphrase right? (Opens nothing.)
pub fn verify_passphrase(dir: &Path, pass: &str) -> bool {
    std::fs::read(locked_file(dir)).ok().and_then(|raw| unwrap_seeds(&raw, pass).ok()).is_some()
}

/// Changes the passphrase. The current one has to be given again.
pub fn change_passphrase(dir: &Path, old: &str, new: &str) -> Result<(), VaultError> {
    if !verify_passphrase(dir, old) {
        return Err(VaultError::Crypto);
    }
    set_passphrase(dir, new)
}

pub fn has_passkey(dir: &Path) -> bool {
    device_file(dir).exists()
}

/// Lets the device's fingerprint or face open the app too. Needs a passphrase (the fallback) and
/// an unlocked vault.
pub fn enable_passkey(dir: &Path) -> Result<(), VaultError> {
    if !has_passphrase(dir) || is_locked(dir) {
        return Err(VaultError::Crypto);
    }
    let guard = unlocked().lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, s)) = guard.as_ref().filter(|(d, _)| d == dir) else { return Err(VaultError::Crypto) };
    let mut key = [0u8; 32];
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut key).map_err(|_| VaultError::Crypto)?;
    getrandom::fill(&mut nonce).map_err(|_| VaultError::Crypto)?;
    let mut plain = [s.kem.as_slice(), s.dsa.as_slice()].concat();
    let body = ChaCha20Poly1305::new((&key).into()).encrypt(&Nonce::from(nonce), plain.as_slice()).map_err(|_| VaultError::Crypto);
    plain.zeroize();
    drop(guard);
    let body = body?;
    if !crate::biometric::store_secret(&key) {
        key.zeroize();
        return Err(VaultError::Io("The device couldn't keep the key".into()));
    }
    key.zeroize();
    let w = DeviceWrapped { v: 1, nonce: b64(&nonce), body: b64(&body) };
    write_private(&device_file(dir), &serde_json::to_vec(&w).map_err(|_| VaultError::Crypto)?)
}

pub fn disable_passkey(dir: &Path) {
    crate::biometric::delete_secret();
    let _ = std::fs::remove_file(device_file(dir));
}

/// Asks for the fingerprint or face, then opens the vault. Blocks: call it off the UI thread.
pub fn unlock_with_passkey(dir: &Path) -> Result<(), VaultError> {
    if !has_passkey(dir) {
        return Err(VaultError::Missing);
    }
    if !crate::biometric::authenticate("Unlock streamd") {
        return Err(VaultError::Crypto);
    }
    let mut key: [u8; 32] = crate::biometric::load_secret().and_then(|v| v.try_into().ok()).ok_or(VaultError::Crypto)?;
    let raw = std::fs::read(device_file(dir)).map_err(|_| VaultError::Missing)?;
    let w: DeviceWrapped = serde_json::from_slice(&raw).map_err(|_| VaultError::Corrupt)?;
    let nonce: [u8; 12] = unb64(&w.nonce)?.try_into().map_err(|_| VaultError::Corrupt)?;
    let plain = ChaCha20Poly1305::new((&key).into()).decrypt(&Nonce::from(nonce), unb64(&w.body)?.as_slice());
    key.zeroize();
    let mut plain = plain.map_err(|_| VaultError::Crypto)?;
    if plain.len() != 96 {
        return Err(VaultError::Corrupt);
    }
    let mut s = Seeds { kem: [0; 64], dsa: [0; 32] };
    s.kem.copy_from_slice(&plain[..64]);
    s.dsa.copy_from_slice(&plain[64..]);
    plain.zeroize();
    *unlocked().lock().unwrap_or_else(|e| e.into_inner()) = Some((dir.to_path_buf(), s));
    Ok(())
}

/// Goes back to plain seed files (only possible while unlocked).
pub fn remove_passphrase(dir: &Path) -> Result<(), VaultError> {
    if is_locked(dir) {
        return Err(VaultError::Crypto);
    }
    let guard = unlocked().lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, s)) = guard.as_ref().filter(|(d, _)| d == dir) else { return Ok(()) };
    write_seed(dir, "kem", &s.kem);
    write_seed(dir, "dsa", &s.dsa);
    drop(guard);
    let _ = std::fs::remove_file(locked_file(dir));
    disable_passkey(dir);
    *unlocked().lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(())
}

/// Where the long-term seeds are kept right now (for the Settings page).
pub fn seed_location(dir: &Path) -> &'static str {
    if locked_file(dir).exists() {
        return "passphrase-protected file";
    }
    if fallback_file(dir, "kem").exists() {
        return "owner-only file";
    }
    "not created yet"
}

fn kem_key(s: &Seeds) -> DecapsulationKey<MlKem768> {
    DecapsulationKey::<MlKem768>::from_seed(s.kem.into())
}

fn dsa_key(s: &Seeds) -> ml_dsa::SigningKey<MlDsa65> {
    use ml_dsa::KeyInit;
    ml_dsa::SigningKey::<MlDsa65>::new(&s.dsa.into())
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn unb64(s: &str) -> Result<Vec<u8>, VaultError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).map_err(|_| VaultError::Corrupt)
}

fn signed_bytes(e: &Envelope) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(e.magic.as_bytes());
    m.extend_from_slice(&e.v.to_le_bytes());
    for part in [&e.kem, &e.nonce, &e.body] {
        m.extend_from_slice(&(part.len() as u32).to_le_bytes());
        m.extend_from_slice(part.as_bytes());
    }
    m
}

// ---------------------------------------------------------------------------
// Seal / open
// ---------------------------------------------------------------------------

fn seal_with(seeds: &Seeds, plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    let dk = kem_key(seeds);
    let ek = dk.encapsulation_key().clone();
    let (ct, mut shared) = ek.encapsulate();

    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, shared.as_slice())
        .expand(INFO, &mut key)
        .map_err(|_| VaultError::Crypto)?;
    shared.as_mut_slice().zeroize();

    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| VaultError::Crypto)?;
    let cipher = ChaCha20Poly1305::new((&key).into());
    let body = cipher
        .encrypt(&Nonce::from(nonce), plaintext)
        .map_err(|_| VaultError::Crypto)?;
    key.zeroize();

    let mut env = Envelope {
        magic: MAGIC.into(),
        v: VERSION,
        kem: b64(ct.as_slice()),
        nonce: b64(&nonce),
        body: b64(&body),
        sig: String::new(),
    };
    let sig = dsa_key(seeds).sign(&signed_bytes(&env));
    env.sig = b64(&sig.encode());
    serde_json::to_vec(&env).map_err(|e| VaultError::Io(e.to_string()))
}

fn open_with(seeds: &Seeds, sealed: &[u8]) -> Result<Vec<u8>, VaultError> {
    let env: Envelope = serde_json::from_slice(sealed).map_err(|_| VaultError::Corrupt)?;
    if env.magic != MAGIC || env.v != VERSION {
        return Err(VaultError::Corrupt);
    }
    // Signature first: nothing is decrypted from a file that was touched.
    let sig_bytes = unb64(&env.sig)?;
    let sig = ml_dsa::Signature::<MlDsa65>::try_from(sig_bytes.as_slice())
        .map_err(|_| VaultError::Corrupt)?;
    dsa_key(seeds)
        .verifying_key()
        .verify(&signed_bytes(&env), &sig)
        .map_err(|_| VaultError::BadSignature)?;

    let ct_bytes = unb64(&env.kem)?;
    let ct = ml_kem::Ciphertext::<MlKem768>::try_from(ct_bytes.as_slice())
        .map_err(|_| VaultError::Corrupt)?;
    let mut shared = kem_key(seeds).decapsulate(&ct);

    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, shared.as_slice())
        .expand(INFO, &mut key)
        .map_err(|_| VaultError::Crypto)?;
    shared.as_mut_slice().zeroize();

    let nonce: [u8; 12] = unb64(&env.nonce)?.try_into().map_err(|_| VaultError::Corrupt)?;
    let body = unb64(&env.body)?;
    let out = ChaCha20Poly1305::new((&key).into())
        .decrypt(&Nonce::from(nonce), body.as_slice())
        .map_err(|_| VaultError::Crypto);
    key.zeroize();
    out
}

/// Seals `plaintext` into `path` (atomic, owner-only). `dir` holds the fallback seed files.
pub fn seal_to_file(dir: &Path, path: &Path, plaintext: &[u8]) -> Result<(), VaultError> {
    let seeds = load_or_create_seeds(dir, true).ok_or(VaultError::Crypto)?;
    let sealed = seal_with(&seeds, plaintext)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, sealed).map_err(|e| VaultError::Io(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| VaultError::Io(e.to_string()))
}

pub fn open_file(dir: &Path, path: &Path) -> Result<Vec<u8>, VaultError> {
    let sealed = std::fs::read(path).map_err(|_| VaultError::Missing)?;
    let seeds = load_or_create_seeds(dir, false).ok_or(VaultError::Crypto)?;
    open_with(&seeds, &sealed)
}

const SEALED_EXT: &str = "sealed";

/// Seals every plain file in `dir` in place (`name` becomes `name.sealed`) and removes the plain
/// copy. Files that already carry the sealed extension are left alone.
pub fn seal_dir(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() || p.extension().is_some_and(|x| x == SEALED_EXT || x == "tmp") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        let mut name = p.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{SEALED_EXT}"));
        if seal_to_file(dir, &p.with_file_name(name), &bytes).is_ok() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Reverse of `seal_dir`: restores plain files next to their sealed copies so tools that need a
/// real path (ffmpeg, the voice models) can read them. Sealed copies stay until re-sealed.
pub fn open_dir(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != SEALED_EXT) {
            continue;
        }
        if let Ok(bytes) = open_file(dir, &p) {
            let plain = p.with_extension("");
            let _ = std::fs::write(&plain, bytes);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Opens a directory now and seals it again when dropped, on every exit path including panics.
pub struct SealedDir(PathBuf);

impl SealedDir {
    pub fn open(dir: &Path) -> Self {
        open_dir(dir);
        Self(dir.to_path_buf())
    }
}

impl Drop for SealedDir {
    fn drop(&mut self) {
        seal_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeds() -> Seeds {
        let mut s = Seeds { kem: [0; 64], dsa: [0; 32] };
        getrandom::fill(&mut s.kem).unwrap();
        getrandom::fill(&mut s.dsa).unwrap();
        s
    }

    #[test]
    fn round_trip_and_no_plaintext() {
        let s = seeds();
        let secret = b"{\"api_key\":\"sk-super-secret-123\"}";
        let sealed = seal_with(&s, secret).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("sk-super-secret"));
        assert_eq!(open_with(&s, &sealed).unwrap(), secret);
    }

    #[test]
    fn every_seal_uses_a_fresh_key() {
        let s = seeds();
        let a = seal_with(&s, b"same").unwrap();
        let b = seal_with(&s, b"same").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn tampering_is_caught_before_decrypting() {
        let s = seeds();
        let sealed = seal_with(&s, b"hello").unwrap();
        let mut env: Envelope = serde_json::from_slice(&sealed).unwrap();
        let mut body = unb64(&env.body).unwrap();
        body[0] ^= 1;
        env.body = b64(&body);
        let bad = serde_json::to_vec(&env).unwrap();
        assert!(matches!(open_with(&s, &bad), Err(VaultError::BadSignature)));
    }

    #[test]
    fn dir_guard_leaves_only_sealed_files() {
        let dir = std::env::temp_dir().join(format!("streamd-vault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("speaker_0_ref.wav"), b"RIFFvoice").unwrap();
        seal_dir(&dir);
        assert!(!dir.join("speaker_0_ref.wav").exists());
        {
            let _g = SealedDir::open(&dir);
            assert_eq!(std::fs::read(dir.join("speaker_0_ref.wav")).unwrap(), b"RIFFvoice");
        }
        assert!(!dir.join("speaker_0_ref.wav").exists());
        assert!(dir.join("speaker_0_ref.wav.sealed").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn passphrase_wraps_the_seeds() {
        let dir = std::env::temp_dir().join(format!("streamd-vault-pw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secret.sealed");
        seal_to_file(&dir, &file, b"keep me").unwrap();
        assert!(!has_passphrase(&dir));

        set_passphrase(&dir, "correct horse battery").unwrap();
        // The plain seeds are gone and what is left holds no key bytes.
        assert!(!fallback_file(&dir, "kem").exists() && !fallback_file(&dir, "dsa").exists());
        assert!(!is_locked(&dir));
        assert_eq!(open_file(&dir, &file).unwrap(), b"keep me");

        // A new run: nothing opens until the passphrase is entered.
        *unlocked().lock().unwrap() = None;
        assert!(is_locked(&dir));
        assert!(open_file(&dir, &file).is_err());
        assert!(seal_to_file(&dir, &dir.join("new.sealed"), b"x").is_err());
        assert!(!fallback_file(&dir, "kem").exists(), "must not make fresh seeds while locked");
        assert!(matches!(unlock(&dir, "wrong passphrase"), Err(VaultError::Crypto)));
        assert!(is_locked(&dir));
        unlock(&dir, "correct horse battery").unwrap();
        assert_eq!(open_file(&dir, &file).unwrap(), b"keep me");

        // Changing it keeps old files readable; removing it restores plain seeds.
        set_passphrase(&dir, "another long phrase").unwrap();
        *unlocked().lock().unwrap() = None;
        assert!(unlock(&dir, "correct horse battery").is_err());
        unlock(&dir, "another long phrase").unwrap();
        assert_eq!(open_file(&dir, &file).unwrap(), b"keep me");
        remove_passphrase(&dir).unwrap();
        assert!(!has_passphrase(&dir) && fallback_file(&dir, "kem").exists());
        assert_eq!(open_file(&dir, &file).unwrap(), b"keep me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_seeds_cannot_open() {
        let sealed = seal_with(&seeds(), b"hello").unwrap();
        assert!(open_with(&seeds(), &sealed).is_err());
    }
}
