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
mod index;
mod manifest;
mod roots;
mod snapshot;
mod stat;
mod store;
mod units;
pub mod warm;

pub use checkouts::CheckoutUse;
pub use hash::{Key, KeyHasher, hash_bytes, hash_file};
pub use index::{ContentIndex, read as read_file};
pub use manifest::{Input, Manifest, Provenance};
pub use roots::Roots;
pub use snapshot::Snapshot;
pub use stat::{Kind, Stat, now_nanos};
pub use store::{Entry, Staging, Store, UnitLock};
pub use units::{Origin, UnitRecord, Units, UnitsLock, load_units, update_units};

/// Version of the on-disk format. Stores of other versions live in sibling
/// directories and are never read. Version 1 stores may hold entries
/// written before staging directories were made unique; version 2 stores,
/// units not bound to their checkout whose outputs name its `OUT_DIR`.
pub const FORMAT: u32 = 3;
