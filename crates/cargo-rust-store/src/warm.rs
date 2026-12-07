//! Units to compile again in the background, for their incremental caches.
//!
//! rustc ties an incremental cache to the paths of the checkout it was made
//! in, so a unit restored from the store comes without one: the first change
//! to it, or to a unit it depends on, compiles it from scratch. A build that
//! restores units compiled incrementally lists them in
//! `<build-dir>/cargo-rust/warm/`, and `cargo rust warm` runs each rustc
//! invocation again, holding the lock Cargo holds while it builds. The
//! invocation must stay the same, output directory included: rustc keeps
//! the front end's results when only that changes, but generates all the
//! code again. So the restored outputs are moved aside while rustc runs and
//! put back after, unchanged.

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
    fn units_are_listed_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let u = unit(&["--out-dir", "/b"]);
        u.write(dir.path(), "x").unwrap();
        let files = listed(dir.path());
        assert_eq!(files.len(), 1);
        assert_eq!(WarmUnit::read(&files[0]).unwrap().args, u.args);
    }
}
