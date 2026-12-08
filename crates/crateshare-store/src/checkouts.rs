//! Which checkouts use which entries, for cleaning the store.
//!
//! A build that shares units writes `checkouts/<id>.json` in the store when
//! it ends: its build directory, its checkout and volume, when it last
//! built, and the entries the units of its build directory came from or
//! were stored as. Entries restored are also marked used (their directory's
//! modification time). Cleaning keeps the entries of the checkouts in use
//! and those used recently, and removes at once those only checkouts that
//! are gone used.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hash::KeyHasher;

/// Changes of what a build directory uses less than this apart are one run,
/// see [`CheckoutUse::base`]; `cargo crateshare gc` keeps the base of a run this
/// long after its last change.
pub const RUN_GAP: u64 = 60 * 60;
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
    /// The entries it used before its last build changed what it uses: the
    /// build before an edit, kept so that undoing the edit restores them.
    #[serde(default)]
    pub previous: BTreeSet<String>,
    /// The entries it used before the run of changes it is in (each less
    /// than an hour after the one before), kept while the run goes on so
    /// that undoing them all restores them.
    #[serde(default)]
    pub base: BTreeSet<String>,
    /// When what it uses last changed, in seconds since the Unix epoch.
    #[serde(default)]
    pub changed_at: u64,
    /// The entries it stopped using, neither used nor previous any more, and
    /// when, in seconds since the Unix epoch: `cargo crateshare gc` removes those
    /// built shortly before, the versions edits went through.
    #[serde(default)]
    pub replaced: BTreeMap<String, u64>,
    /// Where in the store, relative to its root, its incremental caches start
    /// from and go to (see [`crate::incremental`]), when it starts them from
    /// other checkouts'. Not named as earlier versions named theirs, which
    /// laid them out otherwise: those do not read it.
    #[serde(default, rename = "starts_at")]
    pub incremental_starts: Option<String>,
}

impl CheckoutUse {
    /// The registration in `file`, if it can be read. Prefer
    /// [`CheckoutUse::read_with_mtime`] when evaluating checkout recency so
    /// [`Store::touch`] updates are included.
    pub fn read(file: &Path) -> Option<CheckoutUse> {
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }

    /// Reads a registration file and folds its filesystem modification time
    /// into `last_build`, matching [`Store::checkouts`] so [`Store::touch`]
    /// updates on fresh builds are always observed.
    pub fn read_with_mtime(file: &Path) -> Option<CheckoutUse> {
        let mut used = Self::read(file)?;
        let touched = fs::metadata(file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        used.last_build = used.last_build.max(touched);
        Some(used)
    }
}

impl Store {
    /// Shared lock held by [`Store::touch`] and [`Store::register`] while
    /// updating registration metadata and entry modification times. `gc` takes
    /// a non-blocking exclusive lock on the same file around its final
    /// liveness check and atomic rename, closing the touch-vs-delete race
    /// without blocking concurrent builds.
    fn lock_checkouts_shared(&self) -> Option<fs::File> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root().join("checkouts.lock"))
            .ok()?;
        #[expect(
            clippy::disallowed_methods,
            reason = "degrades gracefully when the filesystem does not support locks"
        )]
        file.lock_shared().ok()?;
        Some(file)
    }

    /// Non-blocking exclusive lock matching [`Store::lock_checkouts_shared`],
    /// acquired by `gc` before re-checking liveness and atomically renaming an
    /// entry out of the store. Returns `Ok(None)` when a build is currently
    /// touching or registering a checkout.
    pub fn try_lock_checkouts_exclusive(&self) -> io::Result<Option<fs::File>> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root().join("checkouts.lock"))?;
        #[expect(
            clippy::disallowed_methods,
            reason = "non-blocking exclusive lock so gc never blocks starting builds"
        )]
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    fn checkout_file(&self, build_dir: &Path) -> PathBuf {
        let id = KeyHasher::new("crateshare checkout")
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

    /// Records what a build directory uses, replacing what it used before,
    /// and what it stopped using as [`CheckoutUse::replaced`]. With
    /// `keep_for_undo`, what it used before its last edit and before its
    /// current run of edits is kept as [`CheckoutUse::previous`] and
    /// [`CheckoutUse::base`], for undoing edits to restore it. Whether this
    /// build stopped using entries.
    pub fn register(&self, used: &CheckoutUse, keep_for_undo: bool) -> io::Result<bool> {
        let _guard = self.lock_checkouts_shared();
        let path = self.checkout_file(Path::new(&used.build_dir));
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut used = used.clone();
        let mut replaced_now = false;
        if let Some(old) = CheckoutUse::read(&path) {
            let dropped: BTreeSet<String> =
                old.entries.difference(&used.entries).cloned().collect();
            // 这次没换掉什么就留着上一代
            used.previous = if dropped.is_empty() {
                old.previous.difference(&used.entries).cloned().collect()
            } else {
                dropped.clone()
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            // 一轮改动的起点：离上次改动一小时以上（或还没有起点）再改，改之前用的就是新一轮的起点
            let old_base = old.base.clone();
            let base = if dropped.is_empty() {
                used.changed_at = old.changed_at;
                old.base
            } else {
                used.changed_at = now;
                if old.base.is_empty() || now.saturating_sub(old.changed_at) > RUN_GAP {
                    old.entries.clone()
                } else {
                    old.base
                }
            };
            // 起点存整套：一轮里先后改了几个 crate，全撤回时每个都要在
            used.base = base;
            // 不为撤销留：换下的和用不着的一样构建后就清
            if !keep_for_undo {
                used.previous.clear();
                used.base.clear();
            }
            let in_use = |e: &String| {
                used.entries.contains(e) || used.previous.contains(e) || used.base.contains(e)
            };
            used.replaced = old.replaced;
            let mut newly = Vec::new();
            for e in old.entries.iter().chain(&old.previous).chain(&old_base) {
                if !in_use(e) && !used.replaced.contains_key(e) {
                    used.replaced.insert(e.clone(), now);
                    newly.push(e);
                }
            }
            // 又用上的、已经不在库里的不再记
            used.replaced
                .retain(|e, _| !in_use(e) && self.root().join(e).is_dir());
            replaced_now = newly.iter().any(|e| used.replaced.contains_key(*e));
        }
        let tmp = path.with_extension(format!("json.{}", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(&used)?)?;
        fs::rename(&tmp, &path)?;
        Ok(replaced_now)
    }

    /// Marks the entry in `dir` as used now: restoring it.
    pub fn mark_used(&self, dir: &Path) {
        let _ = filetime::set_file_mtime(dir, filetime::FileTime::now());
    }

    /// Marks a build directory as built now, and the entries it uses as
    /// used, when its build starts: a build that finds every unit fresh
    /// records nothing else.
    pub fn touch(&self, build_dir: &Path) {
        let file = self.checkout_file(build_dir);
        // 一小时内标记过就不再标：这期间副本本来就算在用，清理不会动它的条目
        let recent = fs::metadata(&file)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 60 * 60));
        if recent {
            return;
        }
        // 与 gc 删除临界区共用 checkouts.lock（构建持共享锁，gc 取非阻塞独占锁），
        // 避免 gc 刚查完登记、准备改名删除的瞬间被本副本恢复活跃打断
        let _guard = self.lock_checkouts_shared();
        if let Some(used) = CheckoutUse::read(&file) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let base = (now.saturating_sub(used.changed_at) <= RUN_GAP).then_some(&used.base);
            for rel in used
                .entries
                .iter()
                .chain(&used.previous)
                .chain(base.into_iter().flatten())
            {
                self.mark_used(&self.root().join(rel));
            }
        }
        if let Ok(f) = fs::File::options().write(true).open(&file) {
            let _ = f.set_modified(std::time::SystemTime::now());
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
    /// `last_build` counts [`Store::touch`] too. `None` when a registration
    /// cannot be read: what is in use is not known.
    pub fn checkouts(&self) -> Option<Vec<(PathBuf, CheckoutUse)>> {
        let files = match fs::read_dir(self.root().join("checkouts")) {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
            Err(_) => return None,
        };
        files
            .map(|f| f.ok().map(|f| f.path()))
            .filter(|p| {
                p.as_ref()
                    .is_none_or(|p| p.extension().is_some_and(|e| e == "json"))
            })
            .map(|p| {
                let p = p?;
                let used = CheckoutUse::read_with_mtime(&p)?;
                Some((p, used))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_keeping_for_undo_what_an_edit_replaced_goes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut used = CheckoutUse {
            build_dir: "/w/a/target".into(),
            checkout: "/w/a".into(),
            last_build: 1,
            entries: ["units/a0", "units/b0"].map(str::to_owned).into(),
            volume: Some(1),
            previous: Default::default(),
            base: Default::default(),
            changed_at: 0,
            replaced: Default::default(),
            incremental_starts: None,
        };
        for e in &used.entries {
            fs::create_dir_all(store.root().join(e)).unwrap();
        }
        assert!(!store.register(&used, false).unwrap());
        used.entries = ["units/a1", "units/b0"].map(str::to_owned).into();
        fs::create_dir_all(store.root().join("units/a1")).unwrap();
        assert!(store.register(&used, false).unwrap());
        let file = store.checkout_file(Path::new(&used.build_dir));
        let now = CheckoutUse::read(&file).unwrap();
        assert!(now.previous.is_empty() && now.base.is_empty());
        assert_eq!(now.replaced.keys().collect::<Vec<_>>(), ["units/a0"]);
    }

    #[test]
    fn the_base_of_a_run_keeps_every_crate_it_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let set =
            |v: &[&str]| -> BTreeSet<String> { v.iter().map(|e| format!("units/{e}")).collect() };
        for e in ["a0", "b0", "c0", "a1", "b1", "c1"] {
            fs::create_dir_all(store.root().join("units").join(e)).unwrap();
        }
        let mut used = CheckoutUse {
            build_dir: "/w/a/target".into(),
            entries: set(&["a0", "b0", "c0"]),
            ..CheckoutUse::default()
        };
        store.register(&used, true).unwrap();
        // 一轮里先后改 a、b、c：起点一直是改之前的整套，b0 不会被当成途经版本
        for step in [["a1", "b0", "c0"], ["a1", "b1", "c0"], ["a1", "b1", "c1"]] {
            used.entries = set(&step);
            store.register(&used, true).unwrap();
        }
        let all = store.checkouts().unwrap();
        assert_eq!(all[0].1.base, set(&["a0", "b0", "c0"]));
        assert_eq!(all[0].1.previous, set(&["c0"]));
        assert!(all[0].1.replaced.is_empty());
        // 全撤回：起点还是那一套
        used.entries = set(&["a0", "b0", "c0"]);
        store.register(&used, true).unwrap();
        assert_eq!(
            store.checkouts().unwrap()[0].1.base,
            set(&["a0", "b0", "c0"])
        );
    }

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
            previous: BTreeSet::new(),
            base: BTreeSet::new(),
            changed_at: 0,
            replaced: BTreeMap::new(),
            incremental_starts: None,
        };
        store.register(&used, true).unwrap();
        used.last_build = 2;
        store.register(&used, true).unwrap();
        let all = store.checkouts().unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].1.previous.is_empty());
        // 改了一处再编：换下来的条目记作上一代；再编一次没换掉什么，上一代留着
        used.entries = ["units/aa/x/entries/2".to_owned()].into();
        store.register(&used, true).unwrap();
        store.register(&used, true).unwrap();
        let all = store.checkouts().unwrap();
        assert_eq!(
            all[0].1.previous,
            ["units/aa/x/entries/1".to_owned()].into()
        );
        // 读出来的时间不早于登记的，也不早于文件的修改时间
        assert!(all[0].1.last_build > 2);
        assert!(all[0].1.replaced.is_empty());
        // 这一轮改动的起点是第一次改之前的
        assert_eq!(all[0].1.base, ["units/aa/x/entries/1".to_owned()].into());
        // 再换一次：起点留着；再换一次，上上一代既不在用、不是上一代也不是起点，
        // 记作换下的（库里还在才记）
        fs::create_dir_all(store.root().join("units/aa/x/entries/2")).unwrap();
        used.entries = ["units/aa/x/entries/3".to_owned()].into();
        assert!(!store.register(&used, true).unwrap());
        used.entries = ["units/aa/x/entries/4".to_owned()].into();
        assert!(store.register(&used, true).unwrap());
        let all = store.checkouts().unwrap();
        assert_eq!(
            all[0].1.previous,
            ["units/aa/x/entries/3".to_owned()].into()
        );
        assert_eq!(all[0].1.base, ["units/aa/x/entries/1".to_owned()].into());
        let replaced: Vec<&String> = all[0].1.replaced.keys().collect();
        assert_eq!(replaced, ["units/aa/x/entries/2"]);
        // 又用上的不再记，不在库里的不记；起点不变
        assert!(all[0].1.base.contains("units/aa/x/entries/1"));
        used.entries = ["units/aa/x/entries/2".to_owned()].into();
        assert!(!store.register(&used, true).unwrap());
        let all = store.checkouts().unwrap();
        assert!(all[0].1.replaced.is_empty());
        assert_eq!(all[0].1.base, ["units/aa/x/entries/1".to_owned()].into());
        store.deregister(Path::new("/w/a/target")).unwrap();
        store.deregister(Path::new("/w/a/target")).unwrap();
        assert!(store.checkouts().unwrap().is_empty());
        // 读不出来的登记：不知道哪些在用
        fs::write(store.root().join("checkouts/bad.json"), "{").unwrap();
        assert!(store.checkouts().is_none());
        assert_eq!(
            store.relative(&store.root().join("units/aa")).as_deref(),
            Some("units/aa")
        );
    }
}
