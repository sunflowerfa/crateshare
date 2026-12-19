//! A store of compiled build units shared by the checkouts (worktrees,
//! clones) of a project.
//!
//! Each checkout keeps its own build directory. Before running the compiler
//! for a unit, Cargo computes a *pre-key* from the compiler invocation, with
//! paths inside the checkout and inside its build directory replaced by
//! placeholders (see [`Roots`]) and the dependencies' artifacts replaced by
//! their content hashes. The store keeps, under each pre-key, immutable
//! entries recording the files the compiler read and their content hashes.
//! An entry whose inputs all match the current checkout is restored by
//! cloning its files into the build directory, instead of compiling.
//!
//! Correctness rests on three rules:
//!
//! * Entries are never changed once published: they are staged in a private
//!   directory and renamed into place, and their files are read-only. Builds
//!   never read them in place, they clone them, so an entry can be removed at
//!   any time without breaking a build that restored it. An entry found
//!   damaged when the same unit is published again is replaced.
//! * An entry is only published when every input it lists was recorded
//!   before the compiler ran and is unchanged afterwards ([`Snapshot`]). An
//!   input modified while compiling may not match what the compiler read.
//! * Restoring an entry verifies every input it lists against the current
//!   checkout, by content ([`ContentIndex`]), and every file it restores
//!   against the content hash the entry lists for it.

mod checkouts;
mod hash;
pub mod incremental;
mod index;
mod manifest;
mod roots;
mod snapshot;
mod stat;
mod store;
mod units;
pub mod volume;
pub mod warm;

pub use checkouts::{CheckoutUse, RUN_GAP};
pub use hash::{Key, KeyHasher, hash_bytes, hash_file, hash_file_with};
pub use index::{ContentIndex, read as read_file};
pub use manifest::{Input, Manifest, Provenance};
pub use roots::Roots;
pub use snapshot::{STAMP_SLACK, Snapshot, changed_since};
pub use stat::{Kind, Stat, now_nanos};
pub use store::{Entry, Staging, Store, UnitLock};
pub use units::{Origin, UnitRecord, Units, UnitsLock, load_units, update_units};
pub use volume::{
    default_global_store, git_common_dir, git_dirs, resolve_default_store, same_volume, volume_of,
};

/// Version of the on-disk format. Stores of other versions live in sibling
/// directories and are never read. Version 1 stores may hold entries
/// written before staging directories were made unique; version 2 stores,
/// units not bound to their checkout whose outputs name its `OUT_DIR`;
/// version 3 stores predate direct shared incremental caches coordinated by
/// the store-level `shared-incremental.lock` (so older v3 tools cannot clear
/// an active v4+ shared incremental cache); version 4 stores predate
/// normalizing the store root in unit keys (so a store inside the main
/// checkout produced keys that nested worktrees could not restore).
///
/// Raise it too when the keys of units change: entries under the old keys
/// are never restored again, and only those of an older version are cleared
/// at once by gc instead of filling the store until they age out. Version 5
/// normalizes store root paths via [`Roots`].
pub const FORMAT: u32 = 5;
