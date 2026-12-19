//! What an entry records.

use serde::{Deserialize, Serialize};

use crate::hash::{Key, KeyHasher};

/// The description of a stored build unit, `manifest.json` in its entry.
/// Paths and values are normalized (see [`crate::Roots`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The pre-key the entry is stored under.
    pub pre_key: String,
    /// The files the compiler read.
    pub inputs: Vec<Input>,
    /// The environment variables the crate read (`env!`, `option_env!`) and
    /// their values; `None` for a variable that was not set.
    pub env: Vec<(String, Option<String>)>,
    /// For a unit whose output embeds a path inside the checkout it was built
    /// in: that checkout's root. Only that checkout may restore it.
    pub bound: Option<String>,
    /// What bound the unit, for `cargo crateshare why`: the variables whose
    /// value, a path inside the checkout, the output holds. Not part of the
    /// entry's key, and left out of entries that are not bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_by: Option<String>,
    /// The output files, relative to the unit's output directory, and the
    /// hex content hash of each as stored (the dep-info file normalized).
    /// Restoring checks every file against it.
    pub files: Vec<(String, String)>,
    /// Among `files`, the compiler's dep-info file, stored normalized.
    pub dep_info: Option<String>,
    /// What the compiler printed, normalized, to replay on restore.
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    pub provenance: Provenance,
}

/// A file the compiler read.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Input {
    /// Normalized path.
    pub path: String,
    /// Hex content hash, or `None` for a file in an immutable source (a
    /// registry package), which is only checked to exist.
    pub hash: Option<String>,
}

/// Where an entry came from, for tracing a binary back to the checkouts and
/// commits its parts were built from.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Provenance {
    /// The checkout root that built it.
    pub checkout: String,
    /// The commit checked out there, if known.
    pub commit: Option<String>,
    /// Seconds since the Unix epoch.
    pub built_at: u64,
    /// The Cargo version that built it.
    pub tool: String,
}

impl Manifest {
    /// Identifies the entry among those of its pre-key: what it was built
    /// from. Two builds from the same inputs get the same key, so a second
    /// one is not stored again.
    pub fn entry_key(&self) -> Key {
        let mut h = KeyHasher::new("crateshare entry");
        h.str(&self.pre_key);
        let mut inputs = self.inputs.clone();
        inputs.sort();
        for input in &inputs {
            h.str(&input.path).str(input.hash.as_deref().unwrap_or("-"));
        }
        let mut env = self.env.clone();
        env.sort();
        for (name, value) in &env {
            h.str(name).str(value.as_deref().unwrap_or("\u{0}unset"));
        }
        h.str(self.bound.as_deref().unwrap_or(""));
        h.finish()
    }
}
