//! Where cargo-rust is installed.
//!
//! ```text
//! $CARGO_HOME/bin/cargo                     the launcher, in place of the rustup proxy
//! $CARGO_HOME/bin/cargo-rust                this tool, run as `cargo rust`
//! $CARGO_HOME/cargo-rust/bin/cargo          cargo-rust itself
//! $CARGO_HOME/cargo-rust/bin/...            copies of the launcher and this tool
//! $CARGO_HOME/cargo-rust/rustup-proxy/cargo the rustup proxy that was replaced
//! ```

use std::path::PathBuf;

pub struct Layout {
    /// `$CARGO_HOME/bin`.
    pub bin: PathBuf,
    /// `$CARGO_HOME/cargo-rust`.
    pub dir: PathBuf,
}

impl Layout {
    pub fn new() -> Option<Layout> {
        let home = home::cargo_home().ok()?;
        Some(Layout {
            bin: home.join("bin"),
            dir: home.join("cargo-rust"),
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

    /// An installed program of cargo-rust.
    pub fn installed(&self, name: &str) -> PathBuf {
        self.dir.join("bin").join(exe(name))
    }
}

pub fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Embedded byte marker identifying `cargo-rust-launcher` binaries across
/// upgrades so `install` and `guard-run` never mistake an older launcher for
/// the rustup proxy.
pub const LAUNCHER_MARKER: &[u8] = b"\0CARGO_RUST_LAUNCHER_V1\0";

/// Legacy unique diagnostic string emitted by earlier `cargo-rust-launcher`
/// builds predating [`LAUNCHER_MARKER`].
const LEGACY_LAUNCHER_SIGNATURE: &[u8] = b"cargo-rust launcher: cannot run";

/// Returns `true` if `bytes` contain the signature of any version of
/// `cargo-rust-launcher`.
#[allow(dead_code, reason = "used by cargo-rust, not by the launcher itself")]
pub fn is_cargo_rust_launcher_bytes(bytes: &[u8]) -> bool {
    contains_subslice(bytes, LAUNCHER_MARKER) || contains_subslice(bytes, LEGACY_LAUNCHER_SIGNATURE)
}

#[allow(dead_code, reason = "used by cargo-rust, not by the launcher itself")]
pub fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}
