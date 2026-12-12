use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::StoreError;

/// Maximum inline log bytes kept in SQLite before externalizing to zstd blob files.
pub const MAX_INLINE_PREVIEW_BYTES: usize = 1024;

/// Default retention TTL for externalized log blobs and `check_cache` entries (7 days).
pub const DEFAULT_BLOB_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

const ZSTD_LEVEL: i32 = 3;

#[derive(Debug)]
pub(crate) enum BlobStore {
    Dir(PathBuf),
    Memory(Mutex<BTreeMap<String, Vec<u8>>>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlobSweepStats {
    pub removed_files: usize,
    pub reclaimed_bytes: u64,
}

impl BlobStore {
    pub(crate) fn for_db_path(db_path: &Path) -> Self {
        let dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("blobs");
        Self::Dir(dir)
    }

    pub(crate) const fn in_memory() -> Self {
        Self::Memory(Mutex::new(BTreeMap::new()))
    }

    /// Stores `text` inline when `<= MAX_INLINE_PREVIEW_BYTES`, otherwise writes a zstd-compressed
    /// content-addressed blob and returns `(bounded_preview, Some(blob_ref))`.
    pub(crate) fn put_text(&self, text: &str) -> Result<(String, Option<String>), StoreError> {
        if text.len() <= MAX_INLINE_PREVIEW_BYTES {
            return Ok((text.to_owned(), None));
        }
        let compressed = zstd::stream::encode_all(Cursor::new(text.as_bytes()), ZSTD_LEVEL)
            .map_err(|e| StoreError::BlobIo(format!("zstd compress: {e}")))?;
        let digest = sha256_hex(text.as_bytes());
        let rel = format!("{}/{digest}.zst", &digest[..2]);
        self.write_compressed(&rel, &compressed)?;
        let preview = truncate_preview(text);
        Ok((preview, Some(rel)))
    }

    /// Reads and decompresses a blob by its relative reference. Returns `Ok(None)` if missing
    /// (for example after TTL garbage collection).
    pub(crate) fn get_text(&self, rel: &str) -> Result<Option<String>, StoreError> {
        if !is_safe_blob_ref(rel) {
            return Err(StoreError::CorruptState(format!("invalid blob ref: {rel}")));
        }
        let Some(compressed) = self.read_compressed(rel)? else {
            return Ok(None);
        };
        let raw = zstd::stream::decode_all(Cursor::new(&compressed))
            .map_err(|e| StoreError::BlobIo(format!("zstd decompress {rel}: {e}")))?;
        let text = String::from_utf8(raw)
            .map_err(|e| StoreError::BlobIo(format!("utf8 decode {rel}: {e}")))?;
        Ok(Some(text))
    }

    /// Deletes every blob not present in `referenced`.
    pub(crate) fn sweep_unreferenced(
        &self,
        referenced: &BTreeSet<String>,
    ) -> Result<BlobSweepStats, StoreError> {
        match self {
            Self::Memory(map) => {
                let mut guard = map
                    .lock()
                    .map_err(|_| StoreError::BlobIo("blob memory lock poisoned".to_owned()))?;
                let mut stats = BlobSweepStats::default();
                let stale: Vec<String> = guard
                    .keys()
                    .filter(|k| !referenced.contains(*k))
                    .cloned()
                    .collect();
                for key in stale {
                    if let Some(bytes) = guard.remove(&key) {
                        stats.removed_files = stats.removed_files.saturating_add(1);
                        stats.reclaimed_bytes = stats
                            .reclaimed_bytes
                            .saturating_add(u64::try_from(bytes.len()).unwrap_or(0));
                    }
                }
                Ok(stats)
            }
            Self::Dir(root) => {
                let mut stats = BlobSweepStats::default();
                if !root.is_dir() {
                    return Ok(stats);
                }
                let entries = std::fs::read_dir(root)
                    .map_err(|e| StoreError::BlobIo(format!("read {}: {e}", root.display())))?;
                for shard in entries.flatten() {
                    let shard_path = shard.path();
                    if !shard_path.is_dir() {
                        continue;
                    }
                    let Some(shard_name) = shard_path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let Ok(files) = std::fs::read_dir(&shard_path) else {
                        continue;
                    };
                    for file in files.flatten() {
                        let file_path = file.path();
                        let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if !Path::new(file_name)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("zst"))
                        {
                            continue;
                        }
                        let rel = format!("{shard_name}/{file_name}");
                        if referenced.contains(&rel) {
                            continue;
                        }
                        let size = file.metadata().map_or(0, |m| m.len());
                        if std::fs::remove_file(&file_path).is_ok() {
                            stats.removed_files = stats.removed_files.saturating_add(1);
                            stats.reclaimed_bytes = stats.reclaimed_bytes.saturating_add(size);
                        }
                    }
                }
                Ok(stats)
            }
        }
    }

    fn write_compressed(&self, rel: &str, compressed: &[u8]) -> Result<(), StoreError> {
        match self {
            Self::Memory(map) => {
                let mut guard = map
                    .lock()
                    .map_err(|_| StoreError::BlobIo("blob memory lock poisoned".to_owned()))?;
                guard
                    .entry(rel.to_owned())
                    .or_insert_with(|| compressed.to_vec());
                Ok(())
            }
            Self::Dir(root) => {
                let dest = root.join(rel);
                if dest.exists() {
                    return Ok(());
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        StoreError::BlobIo(format!("mkdir {}: {e}", parent.display()))
                    })?;
                }
                let tmp = dest.with_extension(format!("zst.tmp.{}", std::process::id()));
                std::fs::write(&tmp, compressed)
                    .map_err(|e| StoreError::BlobIo(format!("write {}: {e}", tmp.display())))?;
                if let Err(err) = std::fs::rename(&tmp, &dest) {
                    let _ = std::fs::remove_file(&tmp);
                    if !dest.exists() {
                        return Err(StoreError::BlobIo(format!(
                            "rename {} -> {}: {err}",
                            tmp.display(),
                            dest.display()
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    fn read_compressed(&self, rel: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match self {
            Self::Memory(map) => {
                let guard = map
                    .lock()
                    .map_err(|_| StoreError::BlobIo("blob memory lock poisoned".to_owned()))?;
                Ok(guard.get(rel).cloned())
            }
            Self::Dir(root) => {
                let path = root.join(rel);
                match std::fs::read(&path) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(StoreError::BlobIo(format!("read {}: {e}", path.display()))),
                }
            }
        }
    }
}

pub(crate) fn truncate_preview(text: &str) -> String {
    if text.len() <= MAX_INLINE_PREVIEW_BYTES {
        return text.to_owned();
    }
    let mut start = text.len().saturating_sub(MAX_INLINE_PREVIEW_BYTES);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let omitted = start;
    format!("[... externalized {omitted} bytes ...]\n{}", &text[start..])
}

fn is_safe_blob_ref(rel: &str) -> bool {
    let Some((prefix, file)) = rel.split_once('/') else {
        return false;
    };
    !file.contains('/')
        && prefix.len() == 2
        && prefix.bytes().all(|b| b.is_ascii_hexdigit())
        && Path::new(file)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zst"))
        && !file.contains("..")
}

/// Pure-Rust SHA-256 hex digest (FIPS 180-4) so content-addressed blobs need no extra crate.
#[allow(clippy::unreadable_literal, clippy::many_single_char_names)]
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0_u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn blob_store_round_trips_and_sweeps_unreferenced() -> Result<(), StoreError> {
        let dir = tempfile::tempdir().map_err(|e| StoreError::BlobIo(e.to_string()))?;
        let store = BlobStore::for_db_path(&dir.path().join("fleet.db"));

        let small = "short output";
        let (inline, blob_ref) = store.put_text(small)?;
        assert_eq!(inline, small);
        assert!(blob_ref.is_none());

        let large = "line of build output\n".repeat(400);
        let (preview, blob_ref) = store.put_text(&large)?;
        assert!(preview.len() < large.len());
        let rel = blob_ref.ok_or_else(|| StoreError::BlobIo("expected blob ref".to_owned()))?;
        assert_eq!(store.get_text(&rel)?.as_deref(), Some(large.as_str()));

        let sweep_keep = store.sweep_unreferenced(&BTreeSet::from([rel.clone()]))?;
        assert_eq!(sweep_keep.removed_files, 0);

        let sweep_drop = store.sweep_unreferenced(&BTreeSet::new())?;
        assert_eq!(sweep_drop.removed_files, 1);
        assert!(sweep_drop.reclaimed_bytes > 0);
        assert!(store.get_text(&rel)?.is_none());
        Ok(())
    }
}
