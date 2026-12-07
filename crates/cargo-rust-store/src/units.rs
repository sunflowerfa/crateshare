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
use std::path::Path;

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
}

/// The records of a build directory, by output directory.
pub type Units = BTreeMap<String, UnitRecord>;

pub fn load_units(path: &Path) -> Units {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Writes `units` atomically.
pub fn save_units(path: &Path, units: &Units) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(units)?)?;
    fs::rename(&tmp, path)
}
