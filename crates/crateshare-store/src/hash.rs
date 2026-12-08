//! 256-bit BLAKE3 keys.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Files at least this large are hashed on every core: outputs of hundreds
/// of megabytes are hashed when a build stores them.
const PARALLEL_FROM: u64 = 1 << 20;
/// What is read at once from a file hashed on every core.
const CHUNK: usize = 16 << 20;

/// A 256-bit BLAKE3 hash.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key(pub [u8; 32]);

impl Key {
    /// The lowercase hex spelling, 64 characters.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Parses [`Key::to_hex`].
    pub fn from_hex(s: &str) -> Option<Key> {
        if s.len() != 64 || !s.is_ascii() {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(Key(out))
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Hashes a sequence of fields. Every field is prefixed with its length, so
/// `["ab", "c"]` and `["a", "bc"]` hash differently.
#[derive(Clone)]
pub struct KeyHasher(blake3::Hasher);

impl KeyHasher {
    /// A hasher for keys of one kind: `domain` keeps kinds apart.
    pub fn new(domain: &str) -> KeyHasher {
        let mut h = KeyHasher(blake3::Hasher::new());
        h.field(domain.as_bytes());
        h
    }

    pub fn field(&mut self, bytes: &[u8]) -> &mut KeyHasher {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
        self
    }

    pub fn str(&mut self, s: &str) -> &mut KeyHasher {
        self.field(s.as_bytes())
    }

    pub fn key(&mut self, key: &Key) -> &mut KeyHasher {
        self.field(&key.0)
    }

    pub fn finish(&self) -> Key {
        Key(*self.0.finalize().as_bytes())
    }
}

/// Hashes `bytes` the way [`hash_file`] hashes a file holding them.
pub fn hash_bytes(bytes: &[u8]) -> Key {
    Key(*blake3::hash(bytes).as_bytes())
}

/// Hashes the content of a file.
pub fn hash_file(path: &Path) -> io::Result<Key> {
    let (key, _) = hash_file_with(path, 0, |_| false)?;
    Ok(key)
}

/// Hashes the content of a file in a single pass, optionally calling `inspect`
/// on each chunk until it returns `true`. When `max_needle` is non-zero, up to
/// `max_needle - 1` trailing bytes of the previous chunk are prepended to the
/// next chunk so a match spanning a chunk boundary is never missed.
pub fn hash_file_with(
    path: &Path,
    max_needle: usize,
    inspect: impl FnMut(&[u8]) -> bool,
) -> io::Result<(Key, bool)> {
    hash_file_chunked(path, CHUNK, max_needle, inspect)
}

fn hash_file_chunked(
    path: &Path,
    chunk_size: usize,
    max_needle: usize,
    mut inspect: impl FnMut(&[u8]) -> bool,
) -> io::Result<(Key, bool)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    if max_needle == 0 && len < PARALLEL_FROM {
        hasher.update_reader(file)?;
        return Ok((Key(*hasher.finalize().as_bytes()), false));
    }
    let parallel = len >= PARALLEL_FROM;
    let effective_chunk = usize::try_from(len)
        .unwrap_or(chunk_size)
        .min(chunk_size)
        .max(4096)
        .min(chunk_size);
    let overlap = max_needle.saturating_sub(1);
    let mut buf = vec![0u8; overlap + effective_chunk];
    let mut carry = 0usize;
    let mut found = false;
    loop {
        let mut filled = 0usize;
        while filled < effective_chunk {
            match file.read(&mut buf[carry + filled..carry + effective_chunk]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if filled > 0 {
            let fresh = &buf[carry..carry + filled];
            if parallel {
                hasher.update_rayon(fresh);
            } else {
                hasher.update(fresh);
            }
            if max_needle > 0 && !found {
                found = inspect(&buf[..carry + filled]);
            }
        }
        if filled < effective_chunk {
            return Ok((Key(*hasher.finalize().as_bytes()), found));
        }
        // 已命中就不再保留重叠后缀，减少内存搬运
        if max_needle > 0 && !found && overlap > 0 {
            let total = carry + filled;
            let keep = total.min(overlap);
            buf.copy_within(total - keep..total, 0);
            carry = keep;
        } else {
            carry = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_files_hash_as_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        // 跨过并行阈值和一整块，最后一块不满
        for len in [10, PARALLEL_FROM as usize, CHUNK + 12_345, 2 * CHUNK] {
            let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let file = dir.path().join(format!("f{len}"));
            std::fs::write(&file, &bytes).unwrap();
            assert_eq!(hash_file(&file).unwrap(), hash_bytes(&bytes), "{len}");
        }
    }

    #[test]
    fn single_pass_scan_catches_chunk_boundary_needle() {
        let dir = tempfile::tempdir().unwrap();
        let needle = b"/Users/example/worktree-a";
        let mut bytes = vec![b'x'; 200];
        // 把目标串正好跨在 64 字节分块边界上
        bytes[55..55 + needle.len()].copy_from_slice(needle);
        let file = dir.path().join("bin");
        std::fs::write(&file, &bytes).unwrap();
        let (key, found) = hash_file_chunked(&file, 64, needle.len(), |chunk| {
            chunk.windows(needle.len()).any(|w| w == needle)
        })
        .unwrap();
        assert_eq!(key, hash_bytes(&bytes));
        assert!(found);

        let absent = b"/Users/example/worktree-b";
        let (key2, found2) = hash_file_chunked(&file, 64, absent.len(), |chunk| {
            chunk.windows(absent.len()).any(|w| w == absent)
        })
        .unwrap();
        assert_eq!(key2, key);
        assert!(!found2);
    }

    #[test]
    fn hex_round_trip() {
        let key = KeyHasher::new("t").str("x").finish();
        assert_eq!(Key::from_hex(&key.to_hex()), Some(key));
        assert_eq!(Key::from_hex("zz"), None);
    }

    #[test]
    fn fields_are_delimited() {
        let a = KeyHasher::new("t").str("ab").str("c").finish();
        let b = KeyHasher::new("t").str("a").str("bc").finish();
        assert_ne!(a, b);
        let c = KeyHasher::new("u").str("ab").str("c").finish();
        assert_ne!(a, c);
    }
}
