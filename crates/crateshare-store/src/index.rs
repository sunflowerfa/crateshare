//! Content hashes of files, cached by their [`Stat`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hash::{Key, hash_file};
use crate::stat::{Kind, Stat, now_nanos};

/// Remembers the content hash of each file it hashed with the file's stat,
/// so an unchanged file is not read again.
///
/// Like git's index, a hash is only trusted when it was taken strictly after
/// the file was last modified: a file written within the same clock tick as
/// the hash could change again without its stat changing.
#[derive(Default)]
pub struct ContentIndex {
    entries: BTreeMap<PathBuf, Remembered>,
    changed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Remembered {
    stat: Stat,
    key: String,
    /// When the file was read, in nanoseconds since the Unix epoch.
    hashed_at: i128,
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    format: u32,
    entries: BTreeMap<PathBuf, Remembered>,
}

/// More than this many remembered files are trimmed to the ones used by the
/// current build when saving.
const KEEP: usize = 300_000;

impl ContentIndex {
    /// Loads an index saved by [`ContentIndex::save`], or starts an empty one.
    pub fn load(path: &Path) -> ContentIndex {
        let entries = fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<OnDisk>(&b).ok())
            .filter(|d| d.format == crate::FORMAT)
            .map(|d| d.entries)
            .unwrap_or_default();
        ContentIndex {
            entries,
            changed: false,
        }
    }

    /// Writes the index atomically, if anything changed.
    pub fn save(&mut self, path: &Path, used: &dyn Fn(&Path) -> bool) -> io::Result<()> {
        if !self.changed {
            return Ok(());
        }
        if self.entries.len() > KEEP {
            self.entries.retain(|p, _| used(p));
        }
        let data = serde_json::to_vec(&OnDisk {
            format: crate::FORMAT,
            entries: std::mem::take(&mut self.entries),
        })?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&tmp, data)?;
        fs::rename(&tmp, path)?;
        self.changed = false;
        Ok(())
    }

    /// The content hash of the file at `path` (following symbolic links) and
    /// its stat, reading it only if it changed since it was last hashed.
    /// `Ok(None)` if it is not a regular file.
    pub fn hash(&mut self, path: &Path) -> io::Result<Option<(Key, Stat)>> {
        let before = match Stat::of(path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if before.kind != Kind::File {
            return Ok(None);
        }
        if let Some(key) = self.cached(path, &before) {
            return Ok(Some((key, before)));
        }
        let (key, hashed_at) = read(path, &before)?;
        self.remember(path, before, key, hashed_at);
        Ok(Some((key, before)))
    }

    /// The remembered content hash of `path` if it still has `stat`.
    pub fn cached(&self, path: &Path, stat: &Stat) -> Option<Key> {
        let r = self.entries.get(path)?;
        if r.stat == *stat && trusted(stat, r.hashed_at) {
            Key::from_hex(&r.key)
        } else {
            None
        }
    }

    /// Records that the file at `path`, with `stat`, has content `key`, read
    /// at `hashed_at`. Used for files whose content is known without reading
    /// them, like files cloned from the store.
    pub fn remember(&mut self, path: &Path, stat: Stat, key: Key, hashed_at: i128) {
        if !trusted(&stat, hashed_at) {
            self.entries.remove(path);
            return;
        }
        self.entries.insert(
            path.to_path_buf(),
            Remembered {
                stat,
                key: key.to_hex(),
                hashed_at,
            },
        );
        self.changed = true;
    }
}

fn trusted(stat: &Stat, hashed_at: i128) -> bool {
    stat.mtime < hashed_at && stat.ctime < hashed_at
}

/// Hashes the file at `path`, which had `stat`, and returns when it was
/// read. Fails if the file changed while it was read. Call it without
/// holding a shared index, then [`ContentIndex::remember`] the result.
pub fn read(path: &Path, stat: &Stat) -> io::Result<(Key, i128)> {
    let hashed_at = now_nanos();
    let key = hash_file(path)?;
    if Stat::of(path)? != *stat {
        return Err(io::Error::other(format!(
            "`{}` changed while it was read",
            path.display()
        )));
    }
    Ok((key, hashed_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rereads_only_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        fs::write(&file, "one").unwrap();
        // 让写入时间明显早于读取时间，避开「同一时钟刻」规则
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut index = ContentIndex::default();
        let (k1, _) = index.hash(&file).unwrap().unwrap();
        assert_eq!(k1, hash_file(&file).unwrap());
        let (k2, _) = index.hash(&file).unwrap().unwrap();
        assert_eq!(k1, k2);
        fs::write(&file, "two").unwrap();
        let (k3, _) = index.hash(&file).unwrap().unwrap();
        assert_ne!(k1, k3);
        assert_eq!(k3, hash_file(&file).unwrap());
    }

    #[test]
    fn saves_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        fs::write(&file, "one").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let saved = dir.path().join("index.json");
        let mut index = ContentIndex::default();
        let (k, _) = index.hash(&file).unwrap().unwrap();
        index.save(&saved, &|_| true).unwrap();
        let mut loaded = ContentIndex::load(&saved);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.hash(&file).unwrap().unwrap().0, k);
        assert!(
            ContentIndex::default()
                .hash(&dir.path().join("none"))
                .unwrap()
                .is_none()
        );
    }
}
