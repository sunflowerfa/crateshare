//! Where crateshare is installed.
//!
//! ```text
//! $CARGO_HOME/bin/cargo                     the launcher, in place of the rustup proxy
//! $CARGO_HOME/bin/cargo-crateshare                this tool, run as `cargo crateshare`
//! $CARGO_HOME/crateshare/bin/cargo          crateshare itself
//! $CARGO_HOME/crateshare/bin/...            copies of the launcher and this tool
//! $CARGO_HOME/crateshare/rustup-proxy/cargo the rustup proxy that was replaced
//! ```

use std::path::{Path, PathBuf};

pub struct Layout {
    /// `$CARGO_HOME/bin`.
    pub bin: PathBuf,
    /// `$CARGO_HOME/crateshare`.
    pub dir: PathBuf,
}

impl Layout {
    pub fn new() -> Option<Layout> {
        let home = home::cargo_home().ok()?;
        Some(Layout {
            bin: home.join("bin"),
            dir: home.join("crateshare"),
        })
    }

    /// The install the launcher at `exe` (`$CARGO_HOME/bin/cargo`) belongs
    /// to, found from where it is rather than from `CARGO_HOME`, which may
    /// name another directory; `None` when `exe` is not in such an install.
    #[allow(dead_code, reason = "used by the launcher only")]
    pub fn of_launcher(exe: &Path) -> Option<Layout> {
        let bin = exe.parent()?;
        let dir = bin.parent()?.join("crateshare");
        dir.is_dir().then(|| Layout {
            bin: bin.to_path_buf(),
            dir,
        })
    }

    /// The `cargo` everyone runs.
    #[allow(dead_code, reason = "not used by the launcher")]
    pub fn cargo(&self) -> PathBuf {
        self.bin.join(exe("cargo"))
    }

    /// The rustup proxy the launcher replaced, kept under its name: rustup
    /// acts as the proxy its file is named after.
    pub fn proxy(&self) -> PathBuf {
        self.dir.join("rustup-proxy").join(exe("cargo"))
    }

    /// An installed program of crateshare.
    pub fn installed(&self, name: &str) -> PathBuf {
        self.dir.join("bin").join(exe(name))
    }
}

/// Creates `path` if missing, keeping what it holds, and sets its
/// modification time to now: rewriting an empty file with nothing leaves its
/// time as it was on Windows.
#[allow(dead_code, reason = "used by the launcher, and by the tests of warm")]
pub fn touch(path: &Path) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.set_modified(std::time::SystemTime::now())
}

pub fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Embedded byte marker identifying `crateshare-launcher` binaries across
/// upgrades so `install` and `guard-run` never mistake an older launcher for
/// the rustup proxy.
pub const LAUNCHER_MARKER: &[u8] = b"\0CRATESHARE_LAUNCHER_V1\0";

/// Legacy unique diagnostic string emitted by earlier `crateshare-launcher`
/// builds predating [`LAUNCHER_MARKER`].
const LEGACY_LAUNCHER_SIGNATURE: &[u8] = b"crateshare launcher: cannot run";

/// Returns `true` if `bytes` contain the signature of any version of
/// `crateshare-launcher`.
#[allow(dead_code, reason = "used by crateshare, not by the launcher itself")]
pub fn is_crateshare_launcher_bytes(bytes: &[u8]) -> bool {
    contains_subslice(bytes, LAUNCHER_MARKER) || contains_subslice(bytes, LEGACY_LAUNCHER_SIGNATURE)
}

#[allow(dead_code, reason = "used by crateshare, not by the launcher itself")]
pub fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod launcher_layout_tests {
    use super::*;

    #[test]
    fn of_launcher_finds_the_install_it_is_in() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        std::fs::create_dir_all(home.join("bin")).unwrap();
        // 没有 crateshare 目录，就不是装好的位置，退回 CARGO_HOME
        assert!(Layout::of_launcher(&home.join("bin").join("cargo")).is_none());
        std::fs::create_dir_all(home.join("crateshare")).unwrap();
        let layout = Layout::of_launcher(&home.join("bin").join("cargo")).unwrap();
        assert_eq!(layout.bin, home.join("bin"));
        assert_eq!(layout.dir, home.join("crateshare"));
        assert_eq!(
            layout.proxy(),
            home.join("crateshare")
                .join("rustup-proxy")
                .join(exe("cargo"))
        );
    }
}
