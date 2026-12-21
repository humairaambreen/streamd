//! The secret channel between the people in a party.
//!
//! * The host makes a fresh ML-KEM-768 key for each party. A guest encapsulates to it, so the
//!   session key cannot be recovered later even by someone who recorded the traffic and has a
//!   quantum computer.
//! * The party password is stretched (PBKDF2) and mixed into the session key. Someone without
//!   the password cannot read anything or take part, even if they stand in the middle of the
//!   connection.
//! * Everything after the handshake, chat and video alike, is ChaCha20-Poly1305.

use chacha20poly1305::{aead::Aead, ChaCha20Poly1305, KeyInit as _, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use ml_kem::{
    kem::{Decapsulate, Encapsulate},
    DecapsulationKey, EncapsulationKey, KeyExport as _, MlKem768,
};
use sha2::{Digest, Sha256};

const ROUNDS: u32 = 150_000;

/// Directions and the video get their own keys so a message can never be replayed as another kind.
#[derive(Clone)]
pub struct Keys {
    pub to_host: [u8; 32],
    pub to_guest: [u8; 32],
    pub media: [u8; 32],
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("random");
    b
}

/// Argon2id with a large memory cost, so a stolen file can't be guessed at on GPUs cheaply.
/// 256 MiB, 3 passes, 2 lanes. Fixed here: the files never carry their own parameters.
pub fn argon2id(password: &str, salt: &[u8]) -> Option<[u8; 32]> {
    use argon2::{Algorithm, Argon2, Params, Version};
    // Tests run unoptimised, so they use a small memory cost.
    let mem = if cfg!(test) { 8 * 1024 } else { 256 * 1024 };
    let params = Params::new(mem, 3, 2, Some(32)).ok()?;
    let mut out = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into(password.as_bytes(), salt, &mut out).ok()?;
    Some(out)
}

/// PBKDF2-HMAC-SHA256, 32 bytes.
pub fn stretch(password: &str, salt: &[u8]) -> [u8; 32] {
    stretch_n(password, salt, ROUNDS)
}

/// Same, with a chosen number of rounds (the storage passphrase uses far more).
pub fn stretch_n(password: &str, salt: &[u8], rounds: u32) -> [u8; 32] {
    let mac = Hmac::<Sha256>::new_from_slice(password.as_bytes()).expect("any key length");
    let mut first = mac.clone();
    first.update(salt);
    first.update(&1u32.to_be_bytes());
    let mut u: [u8; 32] = first.finalize().into_bytes().into();
    let mut out = u;
    for _ in 1..rounds {
        let mut m = mac.clone();
        m.update(&u);
        u = m.finalize().into_bytes().into();
        for (o, x) in out.iter_mut().zip(u) {
            *o ^= x;
        }
    }
    out
}

fn derive(stretched: &[u8; 32], shared: &[u8], ek: &[u8]) -> Keys {
    let hk = Hkdf::<Sha256>::new(Some(stretched), shared);
    let bind = Sha256::digest(ek);
    let one = |label: &str| {
        let mut info = format!("streamd party v1 {label} ").into_bytes();
        info.extend_from_slice(&bind);
        let mut k = [0u8; 32];
        hk.expand(&info, &mut k).expect("32 bytes");
        k
    };
    Keys { to_host: one("to host"), to_guest: one("to guest"), media: one("media") }
}

/// The host's half: made once per party.
pub struct HostKem {
    dk: DecapsulationKey<MlKem768>,
    pub public: Vec<u8>,
}

impl HostKem {
    pub fn new() -> HostKem {
        let seed: [u8; 64] = random();
        let dk = DecapsulationKey::<MlKem768>::from_seed(seed.into());
        let public = dk.encapsulation_key().to_bytes().to_vec();
        HostKem { dk, public }
    }

    pub fn open_session(&self, stretched: &[u8; 32], ciphertext: &[u8]) -> Option<Keys> {
        let ct = ml_kem::Ciphertext::<MlKem768>::try_from(ciphertext).ok()?;
        let shared = self.dk.decapsulate(&ct);
        Some(derive(stretched, shared.as_slice(), &self.public))
    }
}

/// The guest's half: returns what to send the host and the keys it will use.
pub fn start_session(stretched: &[u8; 32], host_public: &[u8]) -> Option<(Vec<u8>, Keys)> {
    let enc = ml_kem::kem::Key::<EncapsulationKey<MlKem768>>::try_from(host_public).ok()?;
    let ek = EncapsulationKey::<MlKem768>::new(&enc).ok()?;
    let (ct, shared) = ek.encapsulate();
    Some((ct.as_slice().to_vec(), derive(stretched, shared.as_slice(), host_public)))
}

/// nonce(12) || ciphertext. A fresh random nonce each time; keys are per session.
pub fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let nonce: [u8; 12] = random();
    let mut out = nonce.to_vec();
    out.extend(ChaCha20Poly1305::new(key.into()).encrypt(&Nonce::from(nonce), plain).expect("encrypt"));
    out
}

pub fn open(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, body) = sealed.split_at_checked(12)?;
    let nonce: [u8; 12] = nonce.try_into().ok()?;
    ChaCha20Poly1305::new(key.into()).decrypt(&Nonce::from(nonce), body).ok()
}

pub fn nonce_of(sealed: &[u8]) -> Option<[u8; 12]> {
    sealed.get(..12)?.try_into().ok()
}

/// Video travels in fixed blocks so a guest can seek: block `index` of the file shared as `epoch`.
pub const BLOCK: usize = 64 * 1024;
pub const TAG: usize = 16;

fn block_nonce(epoch: u32, index: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&epoch.to_be_bytes());
    n[4..].copy_from_slice(&index.to_be_bytes());
    Nonce::from(n)
}

pub fn seal_block(key: &[u8; 32], epoch: u32, index: u64, plain: &[u8]) -> Vec<u8> {
    ChaCha20Poly1305::new(key.into()).encrypt(&block_nonce(epoch, index), plain).expect("encrypt")
}

pub fn open_block(key: &[u8; 32], epoch: u32, index: u64, sealed: &[u8]) -> Option<Vec<u8>> {
    ChaCha20Poly1305::new(key.into()).decrypt(&block_nonce(epoch, index), sealed).ok()
}

/// A password someone can read over the phone: three easy-to-say words.
pub fn suggest_password() -> String {
    const C: &[u8] = b"bdfgklmnprstvz";
    const V: &[u8] = b"aeiou";
    let r: [u8; 18] = random();
    let word = |i: usize| -> String {
        (0..3).flat_map(|s| [C[r[i * 6 + s * 2] as usize % C.len()] as char, V[r[i * 6 + s * 2 + 1] as usize % V.len()] as char]).collect()
    };
    format!("{}-{}-{}", word(0), word(1), word(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_agree_only_with_the_same_password() {
        let kem = HostKem::new();
        let salt: [u8; 16] = random();
        let host_pw = stretch("blue-door-seven", &salt);
        let (ct, guest) = start_session(&stretch("blue-door-seven", &salt), &kem.public).unwrap();
        let host = kem.open_session(&host_pw, &ct).unwrap();
        assert_eq!(open(&host.to_host, &seal(&guest.to_host, b"hi")).unwrap(), b"hi");
        assert!(open(&host.to_guest, &seal(&host.to_host, b"hi")).is_none(), "directions use different keys");

        let (ct2, wrong) = start_session(&stretch("blue-door-eight", &salt), &kem.public).unwrap();
        let host2 = kem.open_session(&host_pw, &ct2).unwrap();
        assert!(open(&host2.to_host, &seal(&wrong.to_host, b"hi")).is_none());
    }

    #[test]
    fn blocks_do_not_open_under_another_file_or_position() {
        let key: [u8; 32] = random();
        let b = seal_block(&key, 7, 3, b"movie bytes");
        assert_eq!(open_block(&key, 7, 3, &b).unwrap(), b"movie bytes");
        assert!(open_block(&key, 8, 3, &b).is_none());
        assert!(open_block(&key, 7, 4, &b).is_none());
    }

    #[test]
    fn suggested_passwords_look_right() {
        let p = suggest_password();
        assert_eq!(p.len(), 20);
        assert_ne!(p, suggest_password());
    }
}
