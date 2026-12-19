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

/// Where the long-term seeds are kept right now (for the Settings page).
pub fn seed_location(dir: &Path) -> &'static str {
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
    fn wrong_seeds_cannot_open() {
        let sealed = seal_with(&seeds(), b"hello").unwrap();
        assert!(open_with(&seeds(), &sealed).is_err());
    }
}
