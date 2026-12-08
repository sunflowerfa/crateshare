//! Telling whether the inputs of a compilation changed while it ran.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::stat::{Kind, Stat};

/// How long before a run an input must have last changed for the change to
/// count as made before it: file systems stamp times from a coarser clock
/// than the one [`SystemTime::now`] reads, some to two seconds.
pub const STAMP_SLACK: Duration = Duration::from_secs(2);

/// For inputs no [`Snapshot`] taken before a run covers: the first of `paths`
/// (absolute) whose change time is not before `since`, less
/// [`STAMP_SLACK`]; for a path missing now, that of the nearest directory
/// above it, which a file made or removed in it changes too. A symbolic
/// link and what it points to are both looked at.
///
/// The change time moves with every change to a file, its name or its
/// metadata, and cannot be set back. Taken after the inputs are read, it
/// tells that what was read is what the run saw, as the modification times
/// Cargo compares tell it for its own fingerprints. Unlike a snapshot, it
/// does not see a directory above an input replaced as a whole.
pub fn changed_since(paths: &[PathBuf], since: SystemTime) -> Option<&Path> {
    let since = since
        .checked_sub(STAMP_SLACK)
        .map(|t| t.duration_since(UNIX_EPOCH));
    let Some(Ok(since)) = since else {
        return paths.first().map(PathBuf::as_path);
    };
    let since = i128::try_from(since.as_nanos()).unwrap_or(i128::MAX);
    let before = |stat: Option<Stat>| stat.is_some_and(|s| s.ctime < since);
    paths.iter().map(PathBuf::as_path).find(|path| {
        let Some(at) = path.ancestors().find(|p| p.symlink_metadata().is_ok()) else {
            return true;
        };
        let link = Stat::of_link(at).ok();
        let target = match link {
            Some(s) if s.kind == Kind::Symlink => Stat::of(at).ok(),
            other => other,
        };
        !(before(link) && before(target))
    })
}

/// The stats of a set of files, of every directory and symbolic link on
/// their paths, taken before a compilation.
///
/// Comparing a file's own stat is not enough: if a parent directory is
/// swapped out and back while the compiler runs, the same path can name
/// another file for a while, and that file's stat and content may be the
/// same before and after. So every component of the path is recorded too.
/// Components at or below a given directory are compared in full, including
/// their change time, which moves whenever an entry is added, removed or
/// renamed in a directory; components above it only by device and inode,
/// for directories where unrelated entries come and go (the parent of many
/// checkouts, the build directory during a build, a checkout, where the
/// system and editors add files beside the inputs).
#[derive(Default)]
pub struct Snapshot {
    /// Keyed by path and whether the stat follows a final symbolic link.
    items: BTreeMap<(PathBuf, bool), Item>,
}

struct Item {
    stat: Option<Stat>,
    full: bool,
}

impl Snapshot {
    pub fn new() -> Snapshot {
        Snapshot::default()
    }

    /// Records `path` (absolute) and its ancestors; those at or below
    /// `full_from` in full. A missing file is recorded as missing.
    pub fn add(&mut self, path: &Path, full_from: &Path) {
        if self.items.contains_key(&(path.to_path_buf(), true)) {
            return;
        }
        let item = |stat, p: &Path| Item {
            stat,
            full: p.starts_with(full_from),
        };
        self.items
            .insert((path.to_path_buf(), true), item(Stat::of(path).ok(), path));
        let mut component = Some(path);
        while let Some(p) = component {
            let key = (p.to_path_buf(), false);
            match self.items.get_mut(&key) {
                Some(existing) => {
                    existing.full |= p.starts_with(full_from);
                }
                None => {
                    self.items.insert(key, item(Stat::of_link(p).ok(), p));
                }
            }
            component = p.parent();
        }
    }

    /// Whether `path` was recorded.
    pub fn covers(&self, path: &Path) -> bool {
        self.items.contains_key(&(path.to_path_buf(), true))
    }

    /// The stat `path` had when it was recorded.
    pub fn stat(&self, path: &Path) -> Option<Stat> {
        self.items
            .get(&(path.to_path_buf(), true))
            .and_then(|i| i.stat)
    }

    /// The first recorded path whose stat is not what it was, if any.
    pub fn changed(&self) -> Option<&Path> {
        for ((path, follow), item) in &self.items {
            let now = if *follow {
                Stat::of(path).ok()
            } else {
                Stat::of_link(path).ok()
            };
            let same = match (item.stat, now) {
                (None, None) => true,
                (Some(a), Some(b)) if *follow || item.full => a == b,
                (Some(a), Some(b)) => a.dev == b.dev && a.ino == b.ino,
                _ => false,
            };
            if !same {
                return Some(path);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sees_edits_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/lib.rs");
        fs::write(&file, "a").unwrap();

        let mut s = Snapshot::new();
        s.add(&file, &root);
        assert!(s.covers(&file));
        assert_eq!(s.changed(), None);

        // 改名换回：文件本身的 inode 变了
        fs::rename(&file, root.join("src/tmp")).unwrap();
        fs::write(&file, "a").unwrap();
        assert!(s.changed().is_some());

        let mut s = Snapshot::new();
        s.add(&file, &root);
        // 同目录新建别的文件：目录的变更时间动了
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("src/other.rs"), "b").unwrap();
        assert!(s.changed().is_some());

        // 全比起点以上的目录变化不算
        let mut s = Snapshot::new();
        s.add(&file, &root.join("src"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("sibling"), "c").unwrap();
        fs::write(dir.path().join("sibling"), "c").unwrap();
        assert_eq!(s.changed(), None);

        // 消失的文件
        let mut s = Snapshot::new();
        s.add(&root.join("none.rs"), &root);
        assert_eq!(s.changed(), None);
        fs::write(root.join("none.rs"), "d").unwrap();
        assert!(s.changed().is_some());
    }

    #[test]
    fn change_times_tell_inputs_older_than_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input.txt");
        fs::write(&file, "a").unwrap();
        let missing = dir.path().join("none/deeper.txt");
        let paths = [file.clone(), missing.clone()];
        let now = SystemTime::now();
        // 运行在文件写下很久之后才开始：都没变
        let later = now + STAMP_SLACK + Duration::from_secs(1);
        assert_eq!(changed_since(&paths, later), None);
        // 运行开始时文件刚写：算变过；不存在的路径看它上面那层目录，也刚变过
        assert_eq!(changed_since(&paths, now), Some(file.as_path()));
        assert_eq!(
            changed_since(std::slice::from_ref(&missing), now),
            Some(missing.as_path())
        );
        #[cfg(unix)]
        {
            // 链接本身早就在了，指向的文件刚写过
            let old = dir.path().join("old.txt");
            fs::write(&old, "b").unwrap();
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&old, &link).unwrap();
            let links = [link.clone()];
            assert_eq!(changed_since(&links, later), None);
            assert_eq!(changed_since(&links, now), Some(link.as_path()));
        }
    }
}
