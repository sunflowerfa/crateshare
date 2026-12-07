//! Where the units in a build directory came from.
//!
//! Cargo records every unit it compiles or restores in
//! `<build-dir>/cargo-rust/units.json`, keyed by the unit's output directory
//! relative to the build directory. A unit is found by the content of any of
//! its output files, and its dependencies by the content of the artifacts it
//! was built from, so the units linked into a program can be listed from the
//! program alone.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::manifest::Provenance;

/// One unit of a build directory.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UnitRecord {
    /// Output file names and their hex content hashes.
    pub outputs: Vec<(String, String)>,
    /// Hex content hashes of the dependency artifacts it was built from.
    pub deps: Vec<String>,
    /// The store entry it was restored from or stored as, if any.
    pub entry: Option<String>,
    /// Who built it. For a unit built here and not stored, this build.
    pub provenance: Provenance,
    /// Whether it was compiled here or restored, and from which store.
    #[serde(default)]
    pub origin: Origin,
}

/// Where the outputs of a unit in a build directory came from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// Recorded before origins were: compiled or restored from a store of
    /// an older format.
    #[default]
    Unknown,
    /// Compiled in this build directory.
    Compiled,
    /// Restored from the store with this id.
    Restored(String),
}

/// The records of a build directory, by output directory.
pub type Units = BTreeMap<String, UnitRecord>;

pub fn load_units(path: &Path) -> Units {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The lock of the records at a path, held while they are read and
/// written: builds of other profiles or targets in the same build directory
/// run alongside and change them too. Released when dropped.
pub struct UnitsLock {
    _file: fs::File,
    path: PathBuf,
}

impl UnitsLock {
    /// Waits for the lock. One that cannot be taken is an error: writing
    /// anyway could lose the records of units restored from a store.
    pub fn acquire(path: &Path) -> io::Result<UnitsLock> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        #[expect(
            clippy::disallowed_methods,
            reason = "a lock that cannot be taken is reported, not worked around"
        )]
        file.lock()?;
        Ok(UnitsLock {
            _file: file,
            path: path.to_path_buf(),
        })
    }

    /// The records; those that cannot be read are an error.
    pub fn load(&self) -> io::Result<Units> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                io::Error::other(format!("cannot read `{}`: {e}", self.path.display()))
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Units::new()),
            Err(e) => Err(e),
        }
    }

    /// Writes the records atomically.
    pub fn save(&self, units: &Units) -> io::Result<()> {
        let tmp = self
            .path
            .with_extension(format!("json.{}", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(units)?)?;
        fs::rename(&tmp, &self.path)
    }
}

/// Changes the records at `path` with `change`, holding their lock.
pub fn update_units<T>(path: &Path, change: impl FnOnce(&mut Units) -> T) -> io::Result<T> {
    let lock = UnitsLock::acquire(path)?;
    let mut units = lock.load()?;
    let result = change(&mut units);
    lock.save(&units)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_updates_keep_every_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("units.json");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        update_units(&path, |units| {
                            units.insert(format!("{t}/{i}"), UnitRecord::default());
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(load_units(&path).len(), 160);
        // 读不出来的记录不覆盖
        fs::write(&path, "{").unwrap();
        assert!(update_units(&path, |_| ()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{");
    }
}
