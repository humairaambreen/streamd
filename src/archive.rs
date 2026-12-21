//! `.streamd` files: a folder packed into one shareable file only streamd opens.
//!
//! * Files that compress (documents, WAV, RAW photos…) are squeezed with zstd at its highest level
//!   (22). Pictures, video, music and archives are already compressed, so they are stored as they
//!   are instead of burning hours for nothing.
//! * With a password the whole stream is sealed: Argon2id turns the password into a key that wraps a
//!   random ML-KEM-768 seed; a fresh encapsulation gives the content key; the content goes out in
//!   256 KiB ChaCha20-Poly1305 chunks whose header is authenticated, with a marked last chunk so a
//!   cut-short file is refused. Without a password it is the compressed file and nothing else.
//! * Another copy of streamd opens it, asks for the password if there is one, and either keeps it as
//!   a locked folder or unpacks it to a folder you pick.
use crate::vault_store::{hkdf32, Reader};
use chacha20poly1305::{aead::Aead, aead::Payload, ChaCha20Poly1305, KeyInit as _, Nonce};
use ml_kem::kem::{Decapsulate, Encapsulate};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use zeroize::Zeroize;

const MAGIC: &[u8; 8] = b"STREAMD\x01";
const CHUNK: usize = 256 * 1024;
const TAG: usize = 16;
const BLOCK: usize = 64 * 1024;
const KEM_CT: usize = 1088;
/// Largest name or link we'll read back from a file we didn't make.
const MAX_NAME: usize = 4096;

pub const EXT: &str = "streamd";

/// Where an entry's bytes come from while writing.
pub enum Source {
    Path(PathBuf),
    Vault { folder: String, item: String },
    Link(String),
}

pub struct Spec {
    pub name: String,
    pub len: u64,
    pub source: Source,
}

fn stored_already(name: &str) -> bool {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "heic" | "heif" | "avif" | "jxl" | "mp4" | "mkv" | "mov" | "m4v" | "webm" | "avi" | "ts" | "m2ts" | "mts" | "flv" | "wmv" | "mpg" | "mpeg" | "3gp" | "ogv" | "mp3" | "m4a" | "aac" | "ogg" | "opus" | "wma" | "flac" | "mka" | "zip" | "7z" | "rar" | "gz" | "bz2" | "xz" | "zst" | "streamd"
    )
}

// ------------------------------------------------------------------ sealing the stream

struct Sealer<W: Write> {
    out: W,
    cipher: ChaCha20Poly1305,
    prefix: [u8; 4],
    aad: Vec<u8>,
    buf: Vec<u8>,
    index: u64,
}

fn nonce(prefix: &[u8; 4], index: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(prefix);
    n[4..].copy_from_slice(&index.to_be_bytes());
    Nonce::from(n)
}

impl<W: Write> Sealer<W> {
    fn emit(&mut self, last: bool) -> std::io::Result<()> {
        let take = if last { self.buf.len() } else { CHUNK };
        let mut aad = self.aad.clone();
        aad.push(last as u8);
        let ct = self
            .cipher
            .encrypt(&nonce(&self.prefix, self.index), Payload { msg: &self.buf[..take], aad: &aad })
            .map_err(|_| std::io::Error::other("could not encrypt"))?;
        self.out.write_all(&[last as u8])?;
        self.out.write_all(&(ct.len() as u32).to_le_bytes())?;
        self.out.write_all(&ct)?;
        self.buf.drain(..take);
        self.index += 1;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<W> {
        self.emit(true)?;
        self.buf.zeroize();
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealer<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        // Always keep something back: the last chunk has to be marked as the last.
        while self.buf.len() > CHUNK {
            self.emit(false)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Unsealer<R: Read> {
    src: R,
    cipher: ChaCha20Poly1305,
    prefix: [u8; 4],
    aad: Vec<u8>,
    plain: Vec<u8>,
    at: usize,
    index: u64,
    done: bool,
}

impl<R: Read> Read for Unsealer<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
        while self.at >= self.plain.len() {
            if self.done {
                return Ok(0);
            }
            let mut head = [0u8; 5];
            self.src.read_exact(&mut head).map_err(|_| bad("This file was cut short."))?;
            let last = match head[0] {
                0 => false,
                1 => true,
                _ => return Err(bad("This file is damaged.")),
            };
            let n = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if !(TAG..=CHUNK + TAG).contains(&n) {
                return Err(bad("This file is damaged."));
            }
            let mut ct = vec![0u8; n];
            self.src.read_exact(&mut ct).map_err(|_| bad("This file was cut short."))?;
            let mut aad = self.aad.clone();
            aad.push(last as u8);
            self.plain = self
                .cipher
                .decrypt(&nonce(&self.prefix, self.index), Payload { msg: &ct, aad: &aad })
                .map_err(|_| bad("This file was changed and can't be trusted."))?;
            self.at = 0;
            self.index += 1;
            self.done = last;
        }
        let n = (self.plain.len() - self.at).min(out.len());
        out[..n].copy_from_slice(&self.plain[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl<R: Read> Drop for Unsealer<R> {
    fn drop(&mut self) {
        self.plain.zeroize();
    }
}

// ------------------------------------------------------------------ blocks inside an entry

struct BlockWriter<'a> {
    out: &'a mut dyn Write,
    buf: Vec<u8>,
}

impl BlockWriter<'_> {
    fn put(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            self.out.write_all(&(self.buf.len() as u32).to_le_bytes())?;
            self.out.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn end(&mut self) -> std::io::Result<()> {
        self.put()?;
        self.out.write_all(&0u32.to_le_bytes())
    }
}

impl Write for BlockWriter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        while self.buf.len() >= BLOCK {
            let rest = self.buf.split_off(BLOCK);
            self.put()?;
            self.buf = rest;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct BlockReader<'a> {
    src: &'a mut dyn Read,
    left: usize,
    ended: bool,
}

impl Read for BlockReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.ended {
            return Ok(0);
        }
        if self.left == 0 {
            let mut n = [0u8; 4];
            self.src.read_exact(&mut n)?;
            let n = u32::from_le_bytes(n) as usize;
            if n == 0 {
                self.ended = true;
                return Ok(0);
            }
            if n > BLOCK * 2 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "This file is damaged."));
            }
            self.left = n;
        }
        let want = out.len().min(self.left);
        let got = self.src.read(&mut out[..want])?;
        if got == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= got;
        Ok(got)
    }
}

// ------------------------------------------------------------------ writing

struct VaultRead {
    reader: Arc<Reader>,
    at: u64,
}

impl Read for VaultRead {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read_at(self.at, out)?;
        self.at += n as u64;
        Ok(n)
    }
}

fn put_str(w: &mut dyn Write, s: &str) -> std::io::Result<()> {
    let b = s.as_bytes();
    let b = &b[..b.len().min(MAX_NAME)];
    w.write_all(&(b.len() as u16).to_le_bytes())?;
    w.write_all(b)
}

fn pw_key(password: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    let mut s = crate::party_crypto::argon2id(password, salt).ok_or("Not enough memory to check the password.")?;
    let k = hkdf32(&s, b"streamd archive password v1");
    s.zeroize();
    Ok(k)
}

/// Writes `items` into a new `.streamd` file at `dest`. `done` counts plain bytes handled.
pub fn write(dest: &Path, folder_name: &str, items: Vec<Spec>, password: Option<&str>, done: &AtomicU64) -> Result<(), String> {
    let tmp = dest.with_extension("streamd-part");
    let res = write_inner(&tmp, folder_name, items, password, done);
    match res {
        Ok(()) => std::fs::rename(&tmp, dest).map_err(|e| e.to_string()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn write_inner(tmp: &Path, folder_name: &str, items: Vec<Spec>, password: Option<&str>, done: &AtomicU64) -> Result<(), String> {
    let file = std::fs::File::create(tmp).map_err(|e| format!("Couldn't create the file: {e}"))?;
    let mut file = std::io::BufWriter::with_capacity(1 << 20, file);
    let mut header = MAGIC.to_vec();
    let sealed = if let Some(pw) = password {
        header.push(1);
        let salt = crate::party_crypto::random::<16>();
        let wnonce = crate::party_crypto::random::<12>();
        let mut seed = crate::party_crypto::random::<64>();
        let mut pk = pw_key(pw, &salt)?;
        let wrapped = ChaCha20Poly1305::new((&pk).into()).encrypt(&Nonce::from(wnonce), Payload { msg: &seed, aad: MAGIC }).map_err(|_| "could not encrypt".to_string())?;
        pk.zeroize();
        let key_src = ml_kem::DecapsulationKey::<ml_kem::MlKem768>::from_seed(seed.into());
        seed.zeroize();
        let (ct, mut shared) = key_src.encapsulation_key().clone().encapsulate();
        let mut key = hkdf32(shared.as_slice(), b"streamd archive content v1");
        shared.as_mut_slice().zeroize();
        let prefix = crate::party_crypto::random::<4>();
        header.extend_from_slice(&salt);
        header.extend_from_slice(&wnonce);
        header.extend_from_slice(&wrapped);
        header.extend_from_slice(ct.as_slice());
        header.extend_from_slice(&prefix);
        let cipher = ChaCha20Poly1305::new((&key).into());
        key.zeroize();
        Some((cipher, prefix))
    } else {
        header.push(0);
        None
    };
    file.write_all(&header).map_err(|e| e.to_string())?;
    let io = |e: std::io::Error| e.to_string();
    let mut out = match sealed {
        Some((cipher, prefix)) => Out::Sealed(Box::new(Sealer { out: file, cipher, prefix, aad: header.clone(), buf: Vec::new(), index: 0 })),
        None => Out::Plain(file),
    };
    put_str(&mut out, folder_name).map_err(io)?;
    let mut buf = vec![0u8; BLOCK];
    for spec in items {
        let (kind, method) = match &spec.source {
            Source::Link(_) => (1u8, 0u8),
            _ if stored_already(&spec.name) => (0, 0),
            _ => (0, 1),
        };
        out.write_all(&[kind, method]).map_err(io)?;
        put_str(&mut out, &spec.name).map_err(io)?;
        let mut input: Box<dyn Read> = match &spec.source {
            Source::Path(p) => Box::new(std::fs::File::open(p).map_err(|e| format!("Couldn't read {}: {e}", spec.name))?),
            Source::Vault { folder, item } => Box::new(VaultRead { reader: crate::vault_store::open_reader(folder, item)?, at: 0 }),
            Source::Link(url) => Box::new(std::io::Cursor::new(url.clone().into_bytes())),
        };
        let len = match &spec.source {
            Source::Link(url) => url.len() as u64,
            _ => spec.len,
        };
        out.write_all(&len.to_le_bytes()).map_err(io)?;
        let mut blocks = BlockWriter { out: &mut out, buf: Vec::with_capacity(BLOCK) };
        let mut left = len;
        if method == 1 {
            let mut enc = zstd::stream::write::Encoder::new(&mut blocks, 22).map_err(io)?;
            enc.window_log(26).map_err(io)?;
            enc.include_checksum(true).map_err(io)?;
            while left > 0 {
                let n = input.read(&mut buf[..(left as usize).min(BLOCK)]).map_err(io)?;
                if n == 0 {
                    return Err(format!("{} changed while it was being packed.", spec.name));
                }
                enc.write_all(&buf[..n]).map_err(io)?;
                left -= n as u64;
                done.fetch_add(n as u64, Relaxed);
            }
            enc.finish().map_err(io)?;
        } else {
            while left > 0 {
                let n = input.read(&mut buf[..(left as usize).min(BLOCK)]).map_err(io)?;
                if n == 0 {
                    return Err(format!("{} changed while it was being packed.", spec.name));
                }
                blocks.write_all(&buf[..n]).map_err(io)?;
                left -= n as u64;
                done.fetch_add(n as u64, Relaxed);
            }
        }
        blocks.end().map_err(io)?;
    }
    out.write_all(&[255, 0]).map_err(io)?;
    // Closing the sealed stream writes the chunk marked as the last one.
    out.finish().map_err(io)
}

enum Out {
    Plain(std::io::BufWriter<std::fs::File>),
    Sealed(Box<Sealer<std::io::BufWriter<std::fs::File>>>),
}

impl Write for Out {
    fn write(&mut self, d: &[u8]) -> std::io::Result<usize> {
        match self {
            Out::Plain(w) => w.write(d),
            Out::Sealed(w) => w.write(d),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Out {
    fn finish(self) -> std::io::Result<()> {
        match self {
            Out::Plain(mut w) => w.flush(),
            Out::Sealed(s) => {
                let mut w = s.finish()?;
                w.flush()?;
                w.get_ref().sync_all()
            }
        }
    }
}

// ------------------------------------------------------------------ reading

/// Does the file need a password?
pub fn is_protected(path: &Path) -> Result<bool, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 9];
    f.read_exact(&mut head).map_err(|_| "That isn't a streamd file.".to_string())?;
    if &head[..8] != MAGIC {
        return Err("That isn't a streamd file.".into());
    }
    Ok(head[8] == 1)
}

/// One thing found in the archive. Read `data` fully or leave it; the rest is skipped for you.
pub struct Incoming<'a> {
    /// The folder this archive was made from.
    pub folder: &'a str,
    pub name: String,
    pub is_link: bool,
    pub len: u64,
    pub data: &'a mut dyn Read,
}

/// Unpacks `path`, calling `each` for every entry in order. Returns the folder's name.
pub fn read(path: &Path, password: Option<&str>, each: &mut dyn FnMut(Incoming) -> Result<(), String>) -> Result<String, String> {
    let mut f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(path).map_err(|e| e.to_string())?);
    let mut head = [0u8; 9];
    f.read_exact(&mut head).map_err(|_| "That isn't a streamd file.".to_string())?;
    if &head[..8] != MAGIC {
        return Err("That isn't a streamd file.".into());
    }
    let mut header = head.to_vec();
    let mut input: Box<dyn Read> = if head[8] == 1 {
        let mut fixed = vec![0u8; 16 + 12 + 64 + TAG + KEM_CT + 4];
        f.read_exact(&mut fixed).map_err(|_| "This file is damaged.".to_string())?;
        header.extend_from_slice(&fixed);
        let (salt, rest) = fixed.split_at(16);
        let (wnonce, rest) = rest.split_at(12);
        let (wrapped, rest) = rest.split_at(64 + TAG);
        let (ct, prefix) = rest.split_at(KEM_CT);
        let pw = password.ok_or("This file needs its password.")?;
        let mut pk = pw_key(pw, salt)?;
        let seed = ChaCha20Poly1305::new((&pk).into()).decrypt(&Nonce::try_from(wnonce).map_err(|_| "This file is damaged.".to_string())?, Payload { msg: wrapped, aad: MAGIC });
        pk.zeroize();
        let mut seed = seed.map_err(|_| "Wrong password.".to_string())?;
        let seed_arr: [u8; 64] = seed.as_slice().try_into().map_err(|_| "This file is damaged.".to_string())?;
        seed.zeroize();
        let dkey = ml_kem::DecapsulationKey::<ml_kem::MlKem768>::from_seed(seed_arr.into());
        let ct = ml_kem::Ciphertext::<ml_kem::MlKem768>::try_from(ct).map_err(|_| "This file is damaged.".to_string())?;
        let mut shared = dkey.decapsulate(&ct);
        let mut key = hkdf32(shared.as_slice(), b"streamd archive content v1");
        shared.as_mut_slice().zeroize();
        let cipher = ChaCha20Poly1305::new((&key).into());
        key.zeroize();
        Box::new(Unsealer { src: f, cipher, prefix: prefix.try_into().unwrap(), aad: header, plain: Vec::new(), at: 0, index: 0, done: false })
    } else {
        Box::new(f)
    };
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::InvalidData => e.to_string(),
        _ => "This file is damaged or was cut short.".to_string(),
    };
    let name = get_str(&mut input).map_err(io)?;
    loop {
        let mut kh = [0u8; 2];
        input.read_exact(&mut kh).map_err(io)?;
        if kh[0] == 255 {
            return Ok(name);
        }
        let (is_link, method) = (kh[0] == 1, kh[1]);
        if kh[0] > 1 || method > 1 {
            return Err("This file was made by a newer streamd.".into());
        }
        let entry = get_str(&mut input).map_err(io)?;
        let mut l = [0u8; 8];
        input.read_exact(&mut l).map_err(io)?;
        let len = u64::from_le_bytes(l);
        let mut blocks = BlockReader { src: &mut input, left: 0, ended: false };
        if method == 1 {
            let mut dec = zstd::stream::read::Decoder::new(&mut blocks).map_err(io)?.single_frame();
            let mut limited = (&mut dec).take(len);
            each(Incoming { folder: &name, name: entry, is_link, len, data: &mut limited })?;
            std::io::copy(&mut limited, &mut std::io::sink()).map_err(io)?;
            std::io::copy(&mut dec, &mut std::io::sink()).map_err(io)?;
        } else {
            let mut limited = (&mut blocks).take(len);
            each(Incoming { folder: &name, name: entry, is_link, len, data: &mut limited })?;
            std::io::copy(&mut limited, &mut std::io::sink()).map_err(io)?;
        }
        // Run to the end marker of this entry.
        std::io::copy(&mut blocks, &mut std::io::sink()).map_err(io)?;
    }
}

fn get_str(r: &mut dyn Read) -> std::io::Result<String> {
    let mut n = [0u8; 2];
    r.read_exact(&mut n)?;
    let n = u16::from_le_bytes(n) as usize;
    if n > MAX_NAME {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "This file is damaged."));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    String::from_utf8(b).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "This file is damaged."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(path: &Path, pw: Option<&str>) -> Result<(String, Vec<(String, bool, Vec<u8>)>), String> {
        let mut got = Vec::new();
        let name = read(path, pw, &mut |e| {
            let mut v = Vec::new();
            let (n, l) = (e.name.clone(), e.is_link);
            e.data.read_to_end(&mut v).map_err(|e| e.to_string())?;
            got.push((n, l, v));
            Ok(())
        })?;
        Ok((name, got))
    }

    #[test]
    fn archives_round_trip_protected_and_plain() {
        let dir = std::env::temp_dir().join(format!("streamd-arc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let text: Vec<u8> = b"hello streamd ".iter().cycle().take(700_000).copied().collect();
        let video: Vec<u8> = (0..900_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        std::fs::write(dir.join("notes.txt"), &text).unwrap();
        std::fs::write(dir.join("clip.mp4"), &video).unwrap();
        let specs = || {
            vec![
                Spec { name: "notes.txt".into(), len: text.len() as u64, source: Source::Path(dir.join("notes.txt")) },
                Spec { name: "clip.mp4".into(), len: video.len() as u64, source: Source::Path(dir.join("clip.mp4")) },
                Spec { name: "A link".into(), len: 0, source: Source::Link("https://example.org/v".into()) },
            ]
        };
        let done = AtomicU64::new(0);
        for pw in [None, Some("correct horse")] {
            let out = dir.join(if pw.is_some() { "locked.streamd" } else { "plain.streamd" });
            write(&out, "Trip", specs(), pw, &done).unwrap();
            assert_eq!(is_protected(&out).unwrap(), pw.is_some());
            let (name, got) = collect(&out, pw).unwrap();
            assert_eq!(name, "Trip");
            assert_eq!(got.len(), 3);
            assert_eq!(got[0].2, text);
            assert_eq!(got[1].2, video);
            assert!(got[2].1 && got[2].2 == b"https://example.org/v");
            // Compression really happened for the text, and nothing readable sits in a locked file.
            let raw = std::fs::read(&out).unwrap();
            assert!(raw.len() < text.len() / 2 + video.len() + 4096);
            if pw.is_some() {
                assert!(!raw.windows(14).any(|w| w == b"hello streamd "));
                assert_eq!(collect(&out, Some("wrong")).unwrap_err(), "Wrong password.");
                assert!(collect(&out, None).is_err());
                // A flipped byte and a cut-short file are both refused.
                let mut bad = raw.clone();
                let at = bad.len() / 2;
                bad[at] ^= 1;
                std::fs::write(dir.join("bad.streamd"), &bad).unwrap();
                assert!(collect(&dir.join("bad.streamd"), pw).is_err());
                std::fs::write(dir.join("cut.streamd"), &raw[..raw.len() - 40]).unwrap();
                assert!(collect(&dir.join("cut.streamd"), pw).is_err());
            }
        }
        assert!(is_protected(&dir.join("notes.txt")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
