//! Which checkouts use which entries, for cleaning the store.
//!
//! A build that shares units writes `checkouts/<id>.json` in the store when
//! it ends: its build directory, its checkout and volume, when it last
//! built, and the entries the units of its build directory came from or
//! were stored as. Entries restored are also marked used (their directory's
//! modification time). Cleaning keeps the entries of the checkouts in use
//! and those used recently, and removes at once those only checkouts that
//! are gone used.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hash::KeyHasher;
use crate::store::Store;

/// What one build directory uses of the store.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CheckoutUse {
    pub build_dir: String,
    pub checkout: String,
    /// When it last built, in seconds since the Unix epoch.
    pub last_build: u64,
    /// The entries it uses, relative to the store's root (`units/...`).
    pub entries: BTreeSet<String>,
    /// The volume of the build directory (its device number), where known:
    /// a build directory missing from a volume that is mounted is gone.
    #[serde(default)]
    pub volume: Option<u64>,
}

impl CheckoutUse {
    /// The registration in `file`, if it can be read.
    pub fn read(file: &Path) -> Option<CheckoutUse> {
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }
}

impl Store {
    fn checkout_file(&self, build_dir: &Path) -> PathBuf {
        let id = KeyHasher::new("cargo-rust checkout")
            .str(&build_dir.to_string_lossy())
            .finish()
            .to_hex();
        self.root()
            .join("checkouts")
            .join(format!("{}.json", &id[..32]))
    }

    /// The entry `dir` relative to the store's root, as [`CheckoutUse`]
    /// lists it.
    pub fn relative(&self, dir: &Path) -> Option<String> {
        let rel = dir.strip_prefix(self.root()).ok()?.to_str()?;
        Some(rel.replace('\\', "/"))
    }

    /// Records what a build directory uses, replacing what it used before.
    pub fn register(&self, used: &CheckoutUse) -> io::Result<()> {
        let path = self.checkout_file(Path::new(&used.build_dir));
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("json.{}", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(used)?)?;
        fs::rename(&tmp, &path)
    }

    /// Marks the entry in `dir` as used now: restoring it.
    pub fn mark_used(&self, dir: &Path) {
        let _ = filetime::set_file_mtime(dir, filetime::FileTime::now());
    }

    /// Marks a build directory as built now, without changing what it
    /// uses: a build that finds every unit fresh records nothing else.
    pub fn touch(&self, build_dir: &Path) {
        if let Ok(file) = fs::File::options()
            .write(true)
            .open(self.checkout_file(build_dir))
        {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }

    /// Forgets a build directory, after it was cleaned.
    pub fn deregister(&self, build_dir: &Path) -> io::Result<()> {
        match fs::remove_file(self.checkout_file(build_dir)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Every build directory registered, with the file it is recorded in;
    /// `last_build` counts [`Store::touch`] too.
    pub fn checkouts(&self) -> Vec<(PathBuf, CheckoutUse)> {
        let Ok(files) = fs::read_dir(self.root().join("checkouts")) else {
            return Vec::new();
        };
        files
            .flatten()
            .map(|f| f.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .filter_map(|p| {
                let mut used: CheckoutUse = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
                let touched = fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                used.last_build = used.last_build.max(touched);
                Some((p, used))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_replace_and_deregister() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut used = CheckoutUse {
            build_dir: "/w/a/target".into(),
            checkout: "/w/a".into(),
            last_build: 1,
            entries: ["units/aa/x/entries/1".to_owned()].into(),
            volume: None,
        };
        store.register(&used).unwrap();
        used.last_build = 2;
        store.register(&used).unwrap();
        let all = store.checkouts();
        assert_eq!(all.len(), 1);
        // 读出来的时间不早于登记的，也不早于文件的修改时间
        assert!(all[0].1.last_build > 2);
        store.deregister(Path::new("/w/a/target")).unwrap();
        store.deregister(Path::new("/w/a/target")).unwrap();
        assert!(store.checkouts().is_empty());
        assert_eq!(
            store.relative(&store.root().join("units/aa")).as_deref(),
            Some("units/aa")
        );
    }
}
