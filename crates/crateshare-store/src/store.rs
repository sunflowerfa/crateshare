//! The store on disk.
//!
//! ```text
//! <root>/v1/
//!   units/<ab>/<pre-key>/
//!     entries/<entry-key>/manifest.json
//!     entries/<entry-key>/files/<output files>
//!     entries/<entry-key>/stats.json   what the output files were checked as
//!     inputs.json      files seen as inputs under this pre-key
//!     lock             held while a unit with this pre-key compiles
//!   tmp/               entries being written
//! ```

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::hash::Key;
use crate::manifest::Manifest;
use crate::stat::Stat;

/// The stats of the output files of an entry when they were known to hold
/// the content its manifest lists.
const STATS: &str = "stats.json";

/// Times the lock of a unit is taken again when `gc` removed it meanwhile.
/// Bounded for file systems whose files do not keep their number.
const LOCK_TRIES: usize = 16;

/// Entries of a pre-key looked at, newest first. More than this many
/// versions of one unit are rarely worth verifying one by one.
const MAX_CANDIDATES: usize = 32;

pub struct Store {
    root: PathBuf,
    id: String,
}

/// A stored build unit.
pub struct Entry {
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// The stats of its files when they were known to hold the content the
    /// manifest lists, by name: a file with the same stat still does.
    pub stats: BTreeMap<String, Stat>,
}

/// An entry being written, in `tmp/`.
pub struct Staging {
    dir: PathBuf,
}

/// Held while compiling a unit, so another build of the same unit waits
/// and restores it instead of compiling it too.
pub struct UnitLock {
    _file: Option<File>,
    /// Whether another build held the lock first.
    pub waited: bool,
}

impl Drop for UnitLock {
    fn drop(&mut self) {
        // 只关文件不够：别的线程正在起的进程运行程序之前持有所有打开文件的副本，锁也跟着留在那份副本上
        #[expect(
            clippy::disallowed_methods,
            reason = "the store degrades to no locking where locks are unsupported"
        )]
        if let Some(file) = &self._file {
            let _ = file.unlock();
        }
    }
}

impl Store {
    /// Opens the store in `dir`, creating it if needed.
    pub fn open(dir: &Path) -> io::Result<Store> {
        let root = dir.join(format!("v{}", crate::FORMAT));
        fs::create_dir_all(root.join("units"))?;
        fs::create_dir_all(root.join("tmp"))?;
        let mut store = Store {
            root,
            id: String::new(),
        };
        let path = store.root.join("id");
        store.id = match read_id(&path) {
            Ok(id) => id,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 先写好再用硬链接原子地放到位：同时打开的进程要么看不到，要么看到完整的
                let staging = store.stage()?;
                let written = staging.dir.join("id");
                let id = format!("{}-{}", std::process::id(), crate::stat::now_nanos());
                fs::write(&written, &id)?;
                let placed = fs::hard_link(&written, &path);
                staging.discard();
                match placed {
                    Ok(()) => id,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_id(&path)?,
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        Ok(store)
    }

    /// Opens the store in `dir` without creating or changing anything:
    /// `None` when there is no store there, an error when there is one that
    /// cannot be read.
    pub fn open_existing(dir: &Path) -> io::Result<Option<Store>> {
        let root = dir.join(format!("v{}", crate::FORMAT));
        match fs::metadata(&root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        let id = read_id(&root.join("id"))?;
        Ok(Some(Store { root, id }))
    }

    /// The id of the store in `dir`, if there is one, without creating it.
    pub fn id_of(dir: &Path) -> Option<String> {
        read_id(&dir.join(format!("v{}", crate::FORMAT)).join("id")).ok()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Identifies this store: a store emptied and made again gets another
    /// id, so units restored from the old one can be told apart.
    pub fn id(&self) -> &str {
        &self.id
    }

    fn unit(&self, pre_key: &Key) -> PathBuf {
        let hex = pre_key.to_hex();
        self.root.join("units").join(&hex[..2]).join(hex)
    }

    /// The entries stored under `pre_key`, newest first.
    pub fn entries(&self, pre_key: &Key) -> Vec<Entry> {
        let Ok(dirs) = fs::read_dir(self.unit(pre_key).join("entries")) else {
            return Vec::new();
        };
        let mut entries: Vec<Entry> = dirs
            .flatten()
            .filter_map(|d| Entry::load(&d.path()))
            .collect();
        entries.sort_by(|a, b| {
            b.manifest
                .provenance
                .built_at
                .cmp(&a.manifest.provenance.built_at)
        });
        entries.truncate(MAX_CANDIDATES);
        entries
    }

    /// Starts writing an entry, in a directory no other build writes to.
    pub fn stage(&self) -> io::Result<Staging> {
        // 同一进程里几个单元可能在同一微秒入库：名字带计数，目录用 create_dir 原子地占住
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let tmp = self.root.join("tmp");
        loop {
            let dir = tmp.join(format!(
                "{}-{}-{}",
                std::process::id(),
                crate::stat::now_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::create_dir(dir.join("files"))?;
                    return Ok(Staging { dir });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&tmp)?,
                Err(e) => return Err(e),
            }
        }
    }

    /// Writes `manifest` into `staging` and moves it into place as the entry
    /// of its pre-key and inputs. Returns the entry's directory, and whether
    /// it is new: `false` if the same entry was already stored.
    pub fn publish(&self, staging: Staging, manifest: &Manifest) -> io::Result<(PathBuf, bool)> {
        let pre_key = Key::from_hex(&manifest.pre_key)
            .ok_or_else(|| io::Error::other("invalid pre-key in manifest"))?;
        let target = self
            .unit(&pre_key)
            .join("entries")
            .join(manifest.entry_key().to_hex());
        if target.exists() {
            // 按库里那份自己的清单核对：清单读不出来也算坏
            if Entry::load(&target).is_some_and(|e| e.intact()) {
                staging.discard();
                return Ok((target, false));
            }
            // 同一条目已在库里但被改坏了：先挪进 tmp/ 再删，放这次编出的；
            // 删不掉的（Windows 上的只读文件）留给清理
            let aside = self.stage()?;
            fs::remove_dir_all(&aside.dir)?;
            fs::rename(&target, &aside.dir)?;
            aside.discard();
        }
        // 文件已只读，之后它们的 stat 不再变：恢复时 stat 没变就不用重读核对
        let mut stats = BTreeMap::new();
        for (name, _) in &manifest.files {
            stats.insert(
                name.clone(),
                Stat::of(&staging.dir.join("files").join(name))?,
            );
        }
        write_stats(&staging.dir, &stats)?;
        let manifest_path = staging.dir.join("manifest.json");
        fs::write(&manifest_path, serde_json::to_vec_pretty(manifest)?)?;
        make_read_only(&manifest_path)?;
        fs::create_dir_all(target.parent().expect("entries dir"))?;
        match fs::rename(&staging.dir, &target) {
            Ok(()) => Ok((target, true)),
            // 另一个构建抢先放好了同一个条目
            Err(_) if target.exists() => {
                staging.discard();
                Ok((target, false))
            }
            Err(e) => {
                staging.discard();
                Err(e)
            }
        }
    }

    /// The paths (normalized) seen as inputs of units under `pre_key`, so a
    /// build can record them before compiling.
    pub fn known_inputs(&self, pre_key: &Key) -> Vec<String> {
        fs::read(self.unit(pre_key).join("inputs.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Adds `inputs` to [`Store::known_inputs`].
    pub fn remember_inputs(&self, pre_key: &Key, inputs: &[String]) -> io::Result<()> {
        let mut known = self.known_inputs(pre_key);
        let before = known.len();
        known.extend(inputs.iter().cloned());
        known.sort();
        known.dedup();
        if known.len() == before {
            return Ok(());
        }
        let dir = self.unit(pre_key);
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("inputs.json.{}", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(&known)?)?;
        fs::rename(&tmp, dir.join("inputs.json"))
    }

    /// Locks `pre_key` for compiling, waiting while another build holds it.
    pub fn lock(&self, pre_key: &Key) -> io::Result<UnitLock> {
        let dir = self.unit(pre_key);
        let path = dir.join("lock");
        let mut waited = false;
        // 清理会删掉没有条目的单元目录，连同锁文件：打开或等锁时它被删了，锁住的就是一个没人
        // 再看得到的文件，要重新来
        for _ in 0..LOCK_TRIES {
            let mut lock = match Self::lock_file(&dir, &path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            waited |= lock.waited;
            if lock._file.as_ref().is_none_or(|f| Stat::is_at(f, &path)) {
                lock.waited = waited;
                return Ok(lock);
            }
        }
        let mut lock = Self::lock_file(&dir, &path)?;
        lock.waited |= waited;
        Ok(lock)
    }

    fn lock_file(dir: &Path, path: &Path) -> io::Result<UnitLock> {
        fs::create_dir_all(dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "the store degrades to no locking where locks are unsupported"
        )]
        let waited = match file.try_lock() {
            Ok(()) => false,
            Err(fs::TryLockError::WouldBlock) => match file.lock() {
                Ok(()) => true,
                Err(_) => {
                    return Ok(UnitLock {
                        _file: None,
                        waited: true,
                    });
                }
            },
            // 文件系统不支持锁时不去重，入库仍是原子改名，结果照样正确
            Err(fs::TryLockError::Error(_)) => {
                return Ok(UnitLock {
                    _file: None,
                    waited: false,
                });
            }
        };
        Ok(UnitLock {
            _file: Some(file),
            waited,
        })
    }

    /// Removes the directory of a unit in `units/` that holds no entry, with
    /// its lock and the inputs seen. Returns whether it did: not when it
    /// holds an entry, or a build holds its lock.
    pub fn remove_bare_unit(&self, unit: &Path) -> io::Result<bool> {
        let path = unit.join("lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        // 锁不上（有构建在用，或文件系统不支持锁）就不删，也不等
        #[expect(
            clippy::disallowed_methods,
            reason = "a unit whose lock cannot be taken is left alone"
        )]
        if file.try_lock().is_err() {
            return Ok(false);
        }
        let lock = UnitLock {
            _file: Some(file),
            waited: false,
        };
        if lock._file.as_ref().is_none_or(|f| !Stat::is_at(f, &path)) {
            return Ok(false);
        }
        match fs::remove_dir(unit.join("entries")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Ok(false),
            _ => {}
        }
        for file in fs::read_dir(unit)?.flatten() {
            if file.file_name() != "lock" {
                fs::remove_file(file.path())?;
            }
        }
        fs::remove_file(&path)?;
        drop(lock);
        // 这时又有构建来用：它重新建了锁文件，目录删不掉，留给它
        Ok(fs::remove_dir(unit).is_ok())
    }

    /// Records that a third-party `Build` unit identified by `sig` has a
    /// confirmed store entry at `entry_rel` (relative to `self.root()`), so
    /// subsequent `cargo check` / `clippy` / `doc` runs can safely reuse it.
    pub fn record_built_dep(&self, sig: &Key, entry_rel: &str) -> io::Result<()> {
        if !entry_rel.starts_with("units/") || entry_rel.contains("..") {
            return Ok(());
        }
        let dir = self.root.join("built-deps");
        fs::create_dir_all(&dir)?;
        let hex = sig.to_hex();
        let path = dir.join(&hex);
        let tmp = dir.join(format!(".{hex}.{}.tmp", std::process::id()));
        fs::write(&tmp, entry_rel.as_bytes())?;
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Whether a confirmed `Build` entry for `sig` currently exists in this
    /// store (verifying the referenced `units/.../manifest.json` is still on
    /// disk so GC'd or cleared entries fall back to cold `Check`).
    pub fn has_built_dep(&self, sig: &Key) -> bool {
        let path = self.root.join("built-deps").join(sig.to_hex());
        let Ok(rel) = fs::read_to_string(&path) else {
            return false;
        };
        let rel = rel.trim();
        if !rel.starts_with("units/") || rel.contains("..") {
            return false;
        }
        self.root.join(rel).join("manifest.json").is_file()
    }

    /// Removes stale `built-deps/` markers whose referenced store entry is no
    /// longer present.
    pub fn clean_stale_built_deps(&self) {
        let dir = self.root.join("built-deps");
        let Ok(list) = fs::read_dir(&dir) else {
            return;
        };
        for item in list.flatten() {
            let path = item.path();
            if item
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let alive = fs::read_to_string(&path).is_ok_and(|rel| {
                let rel = rel.trim();
                rel.starts_with("units/")
                    && !rel.contains("..")
                    && self.root.join(rel).join("manifest.json").is_file()
            });
            if !alive {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn read_id(path: &Path) -> io::Result<String> {
    fs::read_to_string(path)
}

impl Entry {
    /// The entry in `dir`, if its manifest can be read, is of this format
    /// and has the keys the entry is stored under.
    pub fn load(dir: &Path) -> Option<Entry> {
        let manifest = fs::read(dir.join("manifest.json")).ok()?;
        let manifest: Manifest = serde_json::from_slice(&manifest).ok()?;
        let name = |p: Option<&Path>| p?.file_name()?.to_str().map(str::to_owned);
        let in_place = manifest.format == crate::FORMAT
            && name(Some(dir))? == manifest.entry_key().to_hex()
            && name(dir.parent().and_then(Path::parent))? == manifest.pre_key;
        // 记不下或读不出的 stat 只是让恢复时重读核对
        let stats = fs::read(dir.join(STATS))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        in_place.then(|| Entry {
            dir: dir.to_path_buf(),
            manifest,
            stats,
        })
    }

    /// The size of its output files, as recorded when they were stored;
    /// `None` when it was not recorded for all of them.
    pub fn recorded_bytes(&self) -> Option<u64> {
        self.manifest
            .files
            .iter()
            .map(|(name, _)| self.stats.get(name).map(|s| s.size))
            .sum()
    }

    /// Whether every file of the entry has the content its manifest lists.
    pub fn intact(&self) -> bool {
        self.manifest.files.iter().all(|(name, hex)| {
            self.unchanged(name)
                || crate::hash::hash_file(&self.file(name)).is_ok_and(|key| key.to_hex() == *hex)
        })
    }

    /// Whether output file `name` has the stat it had when it was known to
    /// hold the content the manifest lists, and so still holds it: what
    /// changes a file changes its stat (its inode change time at least).
    pub fn unchanged(&self, name: &str) -> bool {
        self.stats
            .get(name)
            .is_some_and(|s| Stat::of(&self.file(name)).is_ok_and(|now| now == *s))
    }

    /// Records `stats`, of files read and found to hold the content the
    /// manifest lists, for an entry stored without them; others' stats
    /// are left as they are.
    pub fn save_stats(&self, stats: BTreeMap<String, Stat>) -> io::Result<()> {
        if !self.stats.is_empty() || stats.is_empty() {
            return Ok(());
        }
        write_stats(&self.dir, &stats)
    }

    /// The stored copy of output file `name`.
    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.join("files").join(name)
    }

    /// Copies output file `name` to `dst`, replacing it, and makes the copy
    /// writable. On file systems that support it (APFS, Btrfs, XFS) the copy
    /// is a clone sharing the stored blocks.
    pub fn restore_file(&self, name: &str, dst: &Path) -> io::Result<()> {
        match fs::remove_file(dst) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Some(dir) = dst.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::copy(self.file(name), dst)?;
        make_writable(dst)
    }
}

impl Staging {
    /// Path of the staged copy of output file `name`.
    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.join("files").join(name)
    }

    /// Stores a copy of `src` as output file `name`.
    pub fn add_file(&self, name: &str, src: &Path) -> io::Result<()> {
        let dst = self.dir.join("files").join(name);
        if let Some(dir) = dst.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::copy(src, &dst)?;
        make_read_only(&dst)
    }

    /// Stores `content` as output file `name`.
    pub fn add_bytes(&self, name: &str, content: &[u8]) -> io::Result<()> {
        let dst = self.dir.join("files").join(name);
        if let Some(dir) = dst.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&dst, content)?;
        make_read_only(&dst)
    }

    pub fn discard(self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Writes `stats` as the [`STATS`] of the entry in `dir`, replacing it at
/// once.
fn write_stats(dir: &Path, stats: &BTreeMap<String, Stat>) -> io::Result<()> {
    let tmp = dir.join(format!("{STATS}.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(stats)?)?;
    fs::rename(&tmp, dir.join(STATS))
}

fn make_read_only(path: &Path) -> io::Result<()> {
    let mut perm = fs::metadata(path)?.permissions();
    perm.set_readonly(true);
    fs::set_permissions(path, perm)
}

fn make_writable(path: &Path) -> io::Result<()> {
    let mut perm = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(perm.mode() | 0o200);
    }
    #[cfg(not(unix))]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "only the owner's bit on Windows"
    )]
    perm.set_readonly(false);
    fs::set_permissions(path, perm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::KeyHasher;
    use crate::manifest::{Input, Provenance};

    fn manifest(pre_key: &Key, input_hash: &str) -> Manifest {
        Manifest {
            format: crate::FORMAT,
            pre_key: pre_key.to_hex(),
            inputs: vec![Input {
                path: "src/lib.rs".into(),
                hash: Some(input_hash.into()),
            }],
            env: vec![],
            bound: None,
            bound_by: None,
            files: vec![(
                "libx.rlib".into(),
                crate::hash::hash_bytes(b"rlib").to_hex(),
            )],
            dep_info: None,
            stdout: vec![],
            stderr: vec!["warning".into()],
            provenance: Provenance::default(),
        }
    }

    #[test]
    fn publish_restore_and_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pk = KeyHasher::new("t").str("unit").finish();
        assert!(store.entries(&pk).is_empty());

        let src = dir.path().join("libx.rlib");
        fs::write(&src, "rlib").unwrap();
        let staging = store.stage().unwrap();
        staging.add_file("libx.rlib", &src).unwrap();
        let m = manifest(&pk, "aa");
        let (entry_dir, new) = store.publish(staging, &m).unwrap();
        assert!(new);
        let entry = Entry::load(&entry_dir).unwrap();
        assert!(
            fs::metadata(entry.file("libx.rlib"))
                .unwrap()
                .permissions()
                .readonly()
        );
        // 入库时记下了 stat：没动过的文件不用重读就知道没坏
        assert!(entry.unchanged("libx.rlib"));
        // 没有 stat 的旧条目：核对过后补记
        fs::rename(entry.dir.join(STATS), dir.path().join("stats.aside")).unwrap();
        let old = Entry::load(&entry_dir).unwrap();
        assert!(!old.unchanged("libx.rlib") && old.intact());
        let stat = Stat::of(&old.file("libx.rlib")).unwrap();
        old.save_stats([("libx.rlib".to_owned(), stat)].into())
            .unwrap();
        assert!(Entry::load(&entry_dir).unwrap().unchanged("libx.rlib"));

        // 同一输入再入库一次：已经有了
        let staging = store.stage().unwrap();
        staging.add_file("libx.rlib", &src).unwrap();
        assert!(!store.publish(staging, &m).unwrap().1);
        // 库里那份被改坏了：换成这次的
        make_writable(&entry.file("libx.rlib")).unwrap();
        fs::write(entry.file("libx.rlib"), "damaged").unwrap();
        assert!(!entry.unchanged("libx.rlib"));
        assert!(!entry.intact());
        let staging = store.stage().unwrap();
        staging.add_file("libx.rlib", &src).unwrap();
        assert!(store.publish(staging, &m).unwrap().1);
        assert!(entry.intact());
        // 库里那份的清单坏了（产物没坏）：也换掉
        let manifest_path = entry.dir.join("manifest.json");
        make_writable(&manifest_path).unwrap();
        fs::write(&manifest_path, "{").unwrap();
        assert!(Entry::load(&entry.dir).is_none());
        let staging = store.stage().unwrap();
        staging.add_file("libx.rlib", &src).unwrap();
        assert!(store.publish(staging, &m).unwrap().1);
        assert!(Entry::load(&entry.dir).is_some_and(|e| e.intact()));
        // 清单能读、产物也对，但键和所在位置不符：同样不认
        let mut wrong = m.clone();
        wrong.pre_key = KeyHasher::new("t").str("other").finish().to_hex();
        make_writable(&manifest_path).unwrap();
        fs::write(&manifest_path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert!(Entry::load(&entry.dir).is_none());
        assert!(store.entries(&pk).iter().all(|e| e.dir != entry.dir));
        let staging = store.stage().unwrap();
        staging.add_file("libx.rlib", &src).unwrap();
        assert!(store.publish(staging, &m).unwrap().1);
        // 不同输入：另一个条目
        let staging = store.stage().unwrap();
        staging.add_file("libx.rlib", &src).unwrap();
        assert!(store.publish(staging, &manifest(&pk, "bb")).unwrap().1);
        assert_eq!(store.entries(&pk).len(), 2);
        assert_eq!(fs::read_dir(store.root().join("tmp")).unwrap().count(), 0);

        let out = dir.path().join("out/libx.rlib");
        entry.restore_file("libx.rlib", &out).unwrap();
        entry.restore_file("libx.rlib", &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"rlib");
        assert!(!fs::metadata(&out).unwrap().permissions().readonly());
    }

    #[test]
    fn concurrent_stagings_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let root = root.clone();
                std::thread::spawn(move || {
                    let store = Store::open(&root).unwrap();
                    let id = store.id().to_owned();
                    let dirs = (0..200)
                        .map(|_| store.stage().unwrap().dir)
                        .collect::<Vec<_>>();
                    (id, dirs)
                })
            })
            .collect();
        let (ids, dirs): (Vec<String>, Vec<Vec<PathBuf>>) =
            threads.into_iter().map(|t| t.join().unwrap()).unzip();
        assert!(ids.iter().all(|id| *id == ids[0] && !id.is_empty()));
        let mut all: Vec<PathBuf> = dirs.into_iter().flatten().collect();
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n);
        // 同时打开的都认同一个 id；清空后重建的库是另一个
        let id = Store::open(&root).unwrap().id().to_owned();
        assert_eq!(Store::id_of(&root).as_deref(), Some(id.as_str()));
        fs::rename(
            root.join(format!("v{}", crate::FORMAT)),
            root.join("cleared"),
        )
        .unwrap();
        assert_eq!(Store::id_of(&root), None);
        assert_ne!(Store::open(&root).unwrap().id(), id);
    }

    #[test]
    fn known_inputs_accumulate() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pk = KeyHasher::new("t").str("unit").finish();
        store
            .remember_inputs(&pk, &["b".into(), "a".into()])
            .unwrap();
        store
            .remember_inputs(&pk, &["a".into(), "c".into()])
            .unwrap();
        assert_eq!(store.known_inputs(&pk), ["a", "b", "c"]);
    }

    #[test]
    fn lock_waits_for_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pk = KeyHasher::new("t").str("unit").finish();
        let first = store.lock(&pk).unwrap();
        assert!(!first.waited);
        let root = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            let store = Store::open(&root).unwrap();
            store.lock(&pk).unwrap().waited
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(first);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn units_without_entries_are_removed_and_locked_anew() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pk = KeyHasher::new("t").str("unit").finish();
        let unit = store.unit(&pk);
        store.remember_inputs(&pk, &["a".into()]).unwrap();
        let held = store.lock(&pk).unwrap();
        // 有构建拿着锁：不删，也不等
        assert!(!store.remove_bare_unit(&unit).unwrap());
        // 有条目：不删
        drop(held);
        fs::create_dir_all(unit.join("entries").join("e")).unwrap();
        assert!(!store.remove_bare_unit(&unit).unwrap());
        assert_eq!(store.known_inputs(&pk), ["a"]);
        // 条目没了：连同锁和输入清单一起删，之后照样能锁
        fs::remove_dir(unit.join("entries").join("e")).unwrap();
        assert!(store.remove_bare_unit(&unit).unwrap());
        assert!(!unit.exists());
        assert!(!store.lock(&pk).unwrap().waited);
        assert!(unit.join("lock").exists());
    }

    // Windows 上锁着的文件删掉后目录要等句柄关了才删得掉，这里模拟不出来
    #[cfg(unix)]
    #[test]
    fn a_lock_removed_while_waited_for_is_taken_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pk = KeyHasher::new("t").str("unit").finish();
        let unit = store.unit(&pk);
        let first = store.lock(&pk).unwrap();
        let root = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            let store = Store::open(&root).unwrap();
            let lock = store.lock(&pk).unwrap();
            let there = Stat::is_at(lock._file.as_ref().unwrap(), &store.unit(&pk).join("lock"));
            (lock.waited, there)
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        // 像清理那样，拿着锁删掉整个目录
        fs::remove_dir_all(&unit).unwrap();
        drop(first);
        assert_eq!(waiter.join().unwrap(), (true, true));
    }

    #[test]
    fn built_dep_markers_track_live_entries_and_clean_stale() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let sig = KeyHasher::new("t").str("ext-dep").finish();
        assert!(!store.has_built_dep(&sig));

        let entry_rel = "units/ab/deadbeef/entries/0123";
        let entry_dir = store.root().join(entry_rel);
        fs::create_dir_all(&entry_dir).unwrap();
        fs::write(entry_dir.join("manifest.json"), b"{}").unwrap();

        store.record_built_dep(&sig, entry_rel).unwrap();
        assert!(store.has_built_dep(&sig));

        // 模拟 GC 删除该条目：立即失效并能被 clean_stale_built_deps 清理
        fs::remove_dir_all(&entry_dir).unwrap();
        assert!(!store.has_built_dep(&sig));
        store.clean_stale_built_deps();
        assert!(!store.root().join("built-deps").join(sig.to_hex()).exists());
    }
}
