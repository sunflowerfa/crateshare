//! `cargo crateshare why` and `cargo crateshare usage`: what the last build of a
//! checkout compiled and why, and the space the store and the checkouts
//! using it take.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crateshare_store::{Origin, Store, load_units};
use serde::Deserialize;

use crate::Result;
use crate::gc::{CheckoutState, checkout_state, now, tree_bytes};
use crate::{measure, size};

#[derive(Deserialize)]
struct Report {
    #[serde(default)]
    restored: u64,
    #[serde(default)]
    published: u64,
    #[serde(default)]
    finished_at: u64,
    #[serde(default)]
    compiled: Vec<Compiled>,
    #[serde(default)]
    bound: Vec<Compiled>,
}

#[derive(Deserialize)]
struct Compiled {
    unit: String,
    why: String,
}

/// How many units `why` lists before summing up the rest.
const SHOWN: usize = 40;

/// Prints what the last build in the build directory compiled, and why.
pub fn why(build_dir: Option<&Path>) -> Result<()> {
    let build = match build_dir {
        Some(dir) => dir.to_path_buf(),
        None => find_build_dir()?,
    };
    let file = build.join("crateshare").join("last-build.json");
    let text = fs::read_to_string(&file).map_err(|_| {
        format!(
            "no build with the store recorded in `{}` yet",
            build.display()
        )
    })?;
    let report: Report = serde_json::from_str(&text)
        .map_err(|e| format!("cannot read `{}`: {e}", file.display()))?;
    print!("{}", render(&report, &build, now()));
    Ok(())
}

/// What `why` prints for `report`, the last build in `build`, `at` being now.
fn render(report: &Report, build: &Path, at: u64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let when = match report.finished_at {
        0 => String::new(),
        done => format!(", {}", ago(at.saturating_sub(done))),
    };
    let _ = writeln!(
        out,
        "last build that compiled or restored units in {}{when}:",
        build.display()
    );
    let _ = writeln!(out, "  restored from the store: {}", report.restored);
    let _ = writeln!(out, "  compiled and stored:     {}", report.published);
    if report.compiled.is_empty() {
        let _ = writeln!(out, "  nothing was compiled or run here");
    } else {
        let _ = writeln!(out, "compiled, or run, here rather than restored:");
        list(&mut out, &report.compiled);
    }
    if !report.bound.is_empty() {
        let _ = writeln!(
            out,
            "named a path inside the checkout in their output, so only this checkout can restore them:"
        );
        list(&mut out, &report.bound);
    }
    out
}

/// Appends `units` and what is said about each, at most [`SHOWN`].
fn list(out: &mut String, units: &[Compiled]) {
    use std::fmt::Write;
    let width = units
        .iter()
        .take(SHOWN)
        .map(|c| c.unit.len())
        .max()
        .unwrap_or(0);
    for c in units.iter().take(SHOWN) {
        let _ = writeln!(out, "  {:width$}  {}", c.unit, c.why);
    }
    if units.len() > SHOWN {
        let _ = writeln!(out, "  ... and {} more", units.len() - SHOWN);
    }
}

/// The build directory of the current directory: `CARGO_BUILD_BUILD_DIR`
/// or `CARGO_TARGET_DIR`, else the nearest `target` with a record.
fn find_build_dir() -> Result<PathBuf> {
    for name in ["CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_DIR"] {
        if let Some(dir) = env::var_os(name) {
            return Ok(PathBuf::from(dir));
        }
    }
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    cwd.ancestors()
        .map(|d| d.join("target"))
        .find(|t| t.join("crateshare").is_dir())
        .ok_or_else(|| "no build directory with the store here; pass --build-dir".to_owned())
}

/// Prints the size of the store in `dir` and of each build directory
/// registered in it; `max_idle` is `crateshare.max-idle`.
pub fn usage(dir: &Path, max_idle: Option<u64>) -> Result<()> {
    let store = Store::open(dir).map_err(|e| format!("cannot open the store: {e}"))?;
    println!("store {}: {}", dir.display(), measure(&store));
    let Some(mut registered) = store.checkouts() else {
        return Err("cannot read the registrations of the store".to_owned());
    };
    registered.sort_by(|a, b| b.1.last_build.cmp(&a.1.last_build));
    let now = now();
    let mut shared_total = 0;
    println!(
        "\n{:<9} {:>11} {:>11} {:>11}  {}",
        "state", "build dir", "restored", "incremental", "checkout, last build"
    );
    for (_, used) in &registered {
        let state = checkout_state(used, store.root(), now, max_idle);
        let build = Path::new(&used.build_dir);
        let label = match state {
            CheckoutState::InUse => "in use",
            CheckoutState::Idle => "idle",
            CheckoutState::Gone => "gone",
            CheckoutState::Unknown => "unknown",
        };
        let last = ago(now.saturating_sub(used.last_build));
        if !matches!(state, CheckoutState::InUse | CheckoutState::Idle) {
            println!(
                "{label:<9} {:>11} {:>11} {:>11}  {}, {last}",
                "-", "-", "-", used.checkout
            );
            continue;
        }
        let total = tree_bytes(build);
        let restored = restored_bytes(build);
        let incremental = incremental_bytes(build);
        shared_total += restored;
        println!(
            "{label:<9} {:>11} {:>11} {:>11}  {}, {last}",
            size(total),
            size(restored),
            size(incremental),
            used.checkout
        );
    }
    println!(
        "\nrestored: outputs cloned from the store, {} in all; on a file system with \
         clones (APFS, Btrfs, XFS, ReFS) they share the store's blocks and take no \
         more space. Sizes count each file once per directory.",
        size(shared_total)
    );
    Ok(())
}

/// The bytes of the outputs restored from a store in `build`.
fn restored_bytes(build: &Path) -> u64 {
    let units = load_units(&build.join("crateshare").join("units.json"));
    units
        .iter()
        .filter(|(_, r)| matches!(r.origin, Origin::Restored(_)))
        .flat_map(|(rel, r)| {
            r.outputs
                .iter()
                .map(move |(name, _)| build.join(rel).join(name))
        })
        .filter_map(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

/// The bytes of the incremental caches of every profile in `build`.
fn incremental_bytes(build: &Path) -> u64 {
    let mut bytes = 0;
    for e in fs::read_dir(build).into_iter().flatten().flatten() {
        let dir = e.path();
        bytes += tree_bytes(&dir.join("incremental"));
        for f in fs::read_dir(&dir).into_iter().flatten().flatten() {
            if f.file_type().is_ok_and(|t| t.is_dir()) {
                bytes += tree_bytes(&f.path().join("incremental"));
            }
        }
    }
    bytes
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn why_names_the_variable_that_binds_a_unit() {
        let text = r#"{
            "restored": 3, "published": 1, "finished_at": 100,
            "compiled": [
                {"unit": "bar 0.1.0 (lib)",
                 "why": "the stored build names another checkout's path: the value of `CARGO_MANIFEST_DIR`"}
            ],
            "bound": [
                {"unit": "foo 0.1.0 (bin \"foo\")", "why": "the value of `CARGO_MANIFEST_DIR`"}
            ]
        }"#;
        let report: Report = serde_json::from_str(text).unwrap();
        let out = render(&report, Path::new("/w/target"), 160);
        assert!(out.contains("in /w/target, 1 min ago"), "{out}");
        assert!(out.contains("bar 0.1.0 (lib)  the stored build names another checkout's path: the value of `CARGO_MANIFEST_DIR`"), "{out}");
        assert!(
            out.contains("only this checkout can restore them:"),
            "{out}"
        );
        assert!(
            out.contains("foo 0.1.0 (bin \"foo\")  the value of `CARGO_MANIFEST_DIR`"),
            "{out}"
        );
    }

    #[test]
    fn why_reads_a_report_without_bound_units() {
        let report: Report = serde_json::from_str(r#"{"restored": 2}"#).unwrap();
        let out = render(&report, Path::new("/w/target"), 0);
        assert!(out.contains("nothing was compiled or run here"), "{out}");
        assert!(!out.contains("only this checkout"), "{out}");
    }

    #[test]
    fn units_holding_a_path_show_even_when_nothing_was_compiled() {
        let text = r#"{"restored": 1, "bound": [{"unit": "x 1.0.0 (lib)", "why": "a path inside the checkout"}]}"#;
        let report: Report = serde_json::from_str(text).unwrap();
        let out = render(&report, Path::new("/w/target"), 0);
        assert!(out.contains("nothing was compiled or run here"), "{out}");
        assert!(
            out.contains("x 1.0.0 (lib)  a path inside the checkout"),
            "{out}"
        );
    }
}
