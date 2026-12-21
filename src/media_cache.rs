//! Sparse, restartable cache for versioned HTTP range responses.
use crate::engine::{read_exact_at, write_all_at, CHUNK_BYTES};
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, ETAG, LAST_MODIFIED, REFERER, USER_AGENT};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct Cache {
    pub path: PathBuf,
    pub data: Arc<File>,
    pub validator: HeaderValue,
    // The lock also prevents a second session from replacing blocks under a reader.
    map: File,
}

fn private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

pub fn validator(headers: &HeaderMap) -> Option<HeaderValue> {
    headers
        .get(ETAG)
        .filter(|v| {
            let bytes = v.as_bytes();
            bytes.len() >= 2 && bytes.starts_with(b"\"") && bytes.ends_with(b"\"")
        })
        .or_else(|| headers.get(LAST_MODIFIED).filter(|v| !v.is_empty()))
        .cloned()
}

impl Cache {
    pub fn open(
        dir: &Path,
        url: &str,
        request: &HeaderMap,
        version: HeaderValue,
        len: u64,
    ) -> io::Result<Self> {
        let mut hash = Sha256::new();
        hash.update(CHUNK_BYTES.to_le_bytes());
        hash.update(len.to_le_bytes());
        for field in [
            url.as_bytes(),
            version.as_bytes(),
            request.get(COOKIE).map_or(&[][..], HeaderValue::as_bytes),
            request.get(REFERER).map_or(&[][..], HeaderValue::as_bytes),
            request
                .get(USER_AGENT)
                .map_or(&[][..], HeaderValue::as_bytes),
        ] {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field);
        }
        let key: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{key}.part"));
        let map = private_file(&path.with_extension("map"))?;
        map.try_lock().map_err(io::Error::from)?;
        let data = private_file(&path)?;
        if data.metadata()?.len() != len {
            map.set_len(0)?;
            data.set_len(len)?;
        }
        Ok(Self {
            path,
            data: Arc::new(data),
            map,
            validator: version,
        })
    }

    // A preallocated file's size says nothing about which ranges were received.
    // Commit each digest after the data write. A torn write fails verification.
    pub fn commit(&self, index: usize, bytes: &[u8]) -> io::Result<()> {
        write_all_at(&self.map, &Sha256::digest(bytes), index as u64 * 32)
    }

    pub fn restore(&self, len: u64, chunks: &mut [u8]) -> io::Result<u64> {
        let records = (self.map.metadata()?.len() / 32).min(chunks.len() as u64) as usize;
        let mut buf = vec![0; CHUNK_BYTES as usize];
        let mut loaded = 0;
        for (index, state) in chunks.iter_mut().take(records).enumerate() {
            let mut expected = [0; 32];
            read_exact_at(&self.map, &mut expected, index as u64 * 32)?;
            if expected == [0; 32] {
                continue;
            }
            let offset = index as u64 * CHUNK_BYTES;
            let size = (len - offset).min(CHUNK_BYTES) as usize;
            read_exact_at(&self.data, &mut buf[..size], offset)?;
            if Sha256::digest(&buf[..size])[..] == expected {
                *state = 2;
                loaded += size as u64;
            }
        }
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restores_only_verified_ranges_of_same_version() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("streamd-cache-test-{}", std::process::id()));
        let len = 2 * CHUNK_BYTES + 7;
        let open = |version: &str| {
            Cache::open(
                &dir,
                "https://example.org/movie",
                &HeaderMap::new(),
                HeaderValue::from_str(version).unwrap(),
                len,
            )
        };
        let cache = open("v1")?;
        assert!(open("v1").is_err());
        let first = vec![7; CHUNK_BYTES as usize];
        write_all_at(&cache.data, &first, 0)?;
        cache.commit(0, &first)?;
        write_all_at(&cache.data, b"trailer", 2 * CHUNK_BYTES)?;
        cache.commit(2, b"trailer")?;
        drop(cache);
        let cache = open("v1")?;
        let mut chunks = [0; 3];
        assert_eq!(cache.restore(len, &mut chunks)?, CHUNK_BYTES + 7);
        assert_eq!(chunks, [2, 0, 2]);
        write_all_at(&cache.data, b"!", 0)?;
        assert_eq!(cache.restore(len, &mut [0; 3])?, 7);
        assert_eq!(open("v2")?.restore(len, &mut [0; 3])?, 0);
        drop(cache);
        std::fs::remove_dir_all(dir)
    }
}
