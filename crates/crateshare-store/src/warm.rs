//! Units to compile again in the background, for their incremental caches.
//!
//! rustc ties an incremental cache to the paths of the checkout it was made
//! in, so a unit restored from the store comes without one: the first change
//! to it, or to a unit it depends on, compiles it from scratch. A build that
//! restores units compiled incrementally lists them in
//! `<build-dir>/crateshare/warm/`, and `cargo crateshare warm` runs each rustc
//! invocation again, holding the lock Cargo holds while it builds. The
//! invocation must stay the same, output directory included: rustc keeps
//! the front end's results when only that changes, but generates all the
//! code again. So the restored outputs are moved aside while rustc runs and
//! put back after, unchanged.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// One rustc invocation to run again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WarmUnit {
    pub program: String,
    pub args: Vec<String>,
    /// Variables set (`Some`) or removed (`None`) for rustc.
    pub env: Vec<(String, Option<String>)>,
    pub cwd: Option<String>,
    /// The restored outputs and their modification times: a unit whose
    /// outputs changed since was compiled again, and has its cache.
    pub outputs: Vec<(String, u64, u32)>,
    /// The lock Cargo holds while it builds in this build directory.
    pub lock: String,
}

impl WarmUnit {
    /// The modification time of `path`, as recorded in [`WarmUnit::outputs`].
    pub fn mtime(path: &Path) -> Option<(u64, u32)> {
        let t = fs::metadata(path).ok()?.modified().ok()?;
        let d = t.duration_since(UNIX_EPOCH).ok()?;
        Some((d.as_secs(), d.subsec_nanos()))
    }

    /// Whether every output is still the one restored.
    pub fn unchanged(&self) -> bool {
        self.outputs
            .iter()
            .all(|(path, s, n)| Self::mtime(Path::new(path)) == Some((*s, *n)))
    }

    /// Lists the unit in `dir` under `name`, replacing what was listed there.
    pub fn write(&self, dir: &Path, name: &str) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let file = dir.join(format!("{name}.json"));
        let tmp = dir.join(format!("{name}.json.{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(self).map_err(io::Error::other)?)?;
        fs::rename(&tmp, &file).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    pub fn read(file: &Path) -> Option<WarmUnit> {
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }

    /// The output directory rustc is given.
    pub fn out_dir(&self) -> Option<PathBuf> {
        let mut it = self.args.iter();
        while let Some(arg) = it.next() {
            if arg == "--out-dir" {
                return it.next().map(PathBuf::from);
            }
            if let Some(dir) = arg.strip_prefix("--out-dir=") {
                return Some(PathBuf::from(dir));
            }
        }
        None
    }
}

/// Appended to the name of a restored output while it is moved aside.
pub const ASIDE: &str = ".crateshare-warm";

pub fn aside_name(name: &OsStr) -> OsString {
    let mut aside = name.to_owned();
    aside.push(ASIDE);
    aside
}

/// The outputs of a unit moved aside while rustc runs again, written
/// before they are moved (`<build-dir>/crateshare/warm-journal`).
#[derive(Clone, Debug, PartialEq)]
pub struct Journal {
    /// The lock held meanwhile.
    pub lock: String,
    pub out_dir: PathBuf,
    /// The files of `out_dir` before rustc ran.
    pub names: Vec<OsString>,
}

impl Journal {
    /// Written as the lock, the output directory, then the file names, one
    /// per line.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let mut text = format!(
            "{}\n{}\n",
            self.lock,
            self.out_dir
                .to_str()
                .ok_or_else(|| { io::Error::other("output directory not in UTF-8") })?
        );
        for name in &self.names {
            text.push_str(
                name.to_str()
                    .ok_or_else(|| io::Error::other("file name not in UTF-8"))?,
            );
            text.push('\n');
        }
        // 先写临时文件再改名：被杀在半路时，不留半份清单
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, path)
    }

    /// The journal at `path`; `None` when there is none, an error when it
    /// cannot be read: then what `warm` moved aside is not known.
    pub fn read(path: &Path) -> io::Result<Option<Journal>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut lines = text.lines();
        let (Some(lock), Some(out_dir)) = (lines.next(), lines.next()) else {
            return Err(io::Error::other("journal without its lock and directory"));
        };
        Ok(Some(Journal {
            lock: lock.to_owned(),
            out_dir: PathBuf::from(out_dir),
            names: lines.map(OsString::from).collect(),
        }))
    }

    /// Puts back every output moved aside, over whatever is in its place,
    /// and removes the other files rustc wrote. Only to be called holding
    /// the lock, when no `warm` can be between moving the outputs aside and
    /// putting them back: what is in their place can then only come from
    /// rustc run by `warm`, whole or not. Removes the journal at `path`
    /// once everything is back; `false` when something could not be put
    /// back, and the journal is kept to try again.
    pub fn recover(&self, path: &Path) -> bool {
        // 读不出元数据不能当成不存在：那样会把 rustc 写的东西留下
        let exists = |p: &Path| match fs::symlink_metadata(p) {
            Ok(_) => Some(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        };
        let Some(dir) = exists(&self.out_dir) else {
            return false;
        };
        let mut moved = Vec::new();
        if dir {
            for name in &self.names {
                match exists(&self.out_dir.join(aside_name(name))) {
                    Some(true) => moved.push(name),
                    Some(false) => {}
                    None => return false,
                }
            }
        }
        // 输出目录已经被清掉（cargo clean），或者一个都还没挪开（挪之前就被杀了）：
        // rustc 没跑过，没什么可放回、可删的
        if moved.is_empty() {
            return fs::remove_file(path).is_ok();
        }
        for name in moved {
            let aside = self.out_dir.join(aside_name(name));
            if fs::rename(&aside, self.out_dir.join(name)).is_err() {
                return false;
            }
        }
        let Ok(entries) = fs::read_dir(&self.out_dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if !is_dir
                && !self.names.contains(&entry.file_name())
                && fs::remove_file(entry.path()).is_err()
            {
                return false;
            }
        }
        fs::remove_file(path).is_ok()
    }

    /// When [`Journal::recover`] fails: removes every file of the output
    /// directory, moved aside or not, so that Cargo compiles the unit again
    /// instead of using what rustc run by `warm` left. Removes the journal
    /// once done; `false` when a file cannot be removed.
    pub fn discard(&self, path: &Path) -> bool {
        let entries = match fs::read_dir(&self.out_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return fs::remove_file(path).is_ok();
            }
            Err(_) => return false,
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            // 读不出类型也删：删不掉才算失败
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if !is_dir && fs::remove_file(entry.path()).is_err() {
                return false;
            }
        }
        fs::remove_file(path).is_ok()
    }
}

/// The units listed in `dir`, the most recently listed first: those depend
/// on the others, and are compiled again whatever is changed below them.
pub fn listed(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<(SystemTime, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .map(|p| {
            let t = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            (t, p)
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    files.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(args: &[&str]) -> WarmUnit {
        WarmUnit {
            program: "rustc".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: Vec::new(),
            cwd: None,
            outputs: Vec::new(),
            lock: String::new(),
        }
    }

    #[test]
    fn the_output_directory_is_found() {
        let u = unit(&[
            "--crate-name",
            "a",
            "--out-dir",
            "/b/deps",
            "-C",
            "incremental=/b/i",
        ]);
        assert_eq!(u.out_dir().unwrap(), Path::new("/b/deps"));
        let u = unit(&["--out-dir=/b/deps", "--emit=dep-info,link"]);
        assert_eq!(u.out_dir().unwrap(), Path::new("/b/deps"));
        assert!(unit(&["--emit=link"]).out_dir().is_none());
    }

    #[test]
    fn changed_outputs_are_seen() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("liba.rlib");
        fs::write(&out, b"a").unwrap();
        let (s, n) = WarmUnit::mtime(&out).unwrap();
        let mut u = unit(&[]);
        u.outputs.push((out.to_str().unwrap().into(), s, n));
        assert!(u.unchanged());
        filetime::set_file_mtime(&out, filetime::FileTime::from_unix_time(1, 0)).unwrap();
        assert!(!u.unchanged());
        fs::remove_file(&out).unwrap();
        assert!(!u.unchanged());
    }

    #[test]
    fn recovery_puts_back_every_output_over_what_rustc_left() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let journal_path = dir.path().join("warm-journal");
        let journal = Journal {
            lock: "/b/.cargo-build-lock".into(),
            out_dir: out.clone(),
            names: vec!["liba.rlib".into(), "liba.rmeta".into(), "a".into()],
        };
        journal.write(&journal_path).unwrap();
        assert_eq!(Journal::read(&journal_path).unwrap(), Some(journal.clone()));
        // 没有日志和读不出日志要分开：读不出时不知道挪开了什么
        assert_eq!(Journal::read(&dir.path().join("none")).unwrap(), None);
        fs::write(dir.path().join("short"), "/b/.cargo-build-lock\n").unwrap();
        assert!(Journal::read(&dir.path().join("short")).is_err());
        // 中断时：rlib 挪开后 rustc 写了半个，rmeta 挪开后没写，a 还没挪；rustc 另写了 dep-info
        fs::write(out.join(format!("liba.rlib{ASIDE}")), b"restored").unwrap();
        fs::write(out.join("liba.rlib"), b"half").unwrap();
        fs::write(out.join(format!("liba.rmeta{ASIDE}")), b"restored").unwrap();
        fs::write(out.join("a"), b"restored").unwrap();
        fs::write(out.join("a.d"), b"warm").unwrap();
        assert!(journal.recover(&journal_path));
        let mut names: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["a", "liba.rlib", "liba.rmeta"]);
        for n in &names {
            assert_eq!(fs::read(out.join(n)).unwrap(), b"restored");
        }
        assert!(!journal_path.exists());
    }

    #[test]
    fn units_are_listed_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let u = unit(&["--out-dir", "/b"]);
        u.write(dir.path(), "x").unwrap();
        let files = listed(dir.path());
        assert_eq!(files.len(), 1);
        assert_eq!(WarmUnit::read(&files[0]).unwrap().args, u.args);
    }
}
