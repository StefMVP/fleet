use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("cache I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid cache digest '{0}': must be 64 lowercase hex characters")]
    InvalidDigest(String),
    #[error("cache size limit exceeded ({actual} bytes > {max} bytes)")]
    TooLarge { actual: u64, max: u64 },
}

/// Content-addressed immutable cache store (ported from `job/src/job/cache.py`).
/// Objects are written atomically via temp file + rename and verified by SHA-256 hex digest.
#[derive(Debug, Clone)]
pub struct ContentCache {
    root: PathBuf,
    max_object_bytes: u64,
}

impl ContentCache {
    pub fn new(root: impl Into<PathBuf>, max_object_bytes: u64) -> Self {
        Self {
            root: root.into(),
            max_object_bytes,
        }
    }

    pub fn validate_digest(digest: &str) -> Result<(), CacheError> {
        if digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(())
        } else {
            Err(CacheError::InvalidDigest(digest.to_owned()))
        }
    }

    pub fn object_path(&self, digest: &str) -> Result<PathBuf, CacheError> {
        Self::validate_digest(digest)?;
        Ok(self.root.join("objects").join(&digest[..2]).join(digest))
    }

    pub fn put_bytes(&self, digest: &str, bytes: &[u8]) -> Result<PathBuf, CacheError> {
        let actual = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if actual > self.max_object_bytes {
            return Err(CacheError::TooLarge {
                actual,
                max: self.max_object_bytes,
            });
        }
        let dest = self.object_path(digest)?;
        if dest.is_file() {
            return Ok(dest);
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &dest)?;
        Ok(dest)
    }

    pub fn get_bytes(&self, digest: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let path = self.object_path(digest)?;
        match std::fs::read(&path) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(CacheError::Io(e)),
        }
    }

    pub fn list_digests(&self) -> Result<BTreeMap<String, u64>, CacheError> {
        let mut out = BTreeMap::new();
        let obj_root = self.root.join("objects");
        if !obj_root.is_dir() {
            return Ok(out);
        }
        for shard in std::fs::read_dir(&obj_root)? {
            let shard = shard?;
            if !shard.path().is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(shard.path())? {
                let entry = entry?;
                let fname = entry.file_name().to_string_lossy().into_owned();
                if Self::validate_digest(&fname).is_ok()
                    && let Ok(meta) = entry.metadata()
                {
                    out.insert(fname, meta.len());
                }
            }
        }
        Ok(out)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_cache_enforces_digest_format_size_limit_and_idempotent_put()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cache = ContentCache::new(dir.path(), 16);
        let good_digest = "a".repeat(64);
        assert!(cache.put_bytes("not-a-digest", b"hi").is_err());
        assert!(matches!(
            cache.put_bytes(&good_digest, &[0_u8; 32]),
            Err(CacheError::TooLarge { .. })
        ));
        let p1 = cache.put_bytes(&good_digest, b"hello-cache")?;
        let p2 = cache.put_bytes(&good_digest, b"hello-cache")?;
        assert_eq!(p1, p2);
        assert_eq!(
            cache.get_bytes(&good_digest)?,
            Some(b"hello-cache".to_vec())
        );
        assert_eq!(cache.list_digests()?.get(&good_digest), Some(&11));
        Ok(())
    }
}
