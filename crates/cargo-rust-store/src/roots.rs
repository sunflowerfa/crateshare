//! Replacing checkout-specific paths with placeholders.

use std::path::{MAIN_SEPARATOR, Path, PathBuf};

/// Placeholder for the build directory of the checkout.
const BUILD: &str = "@cargo-rust:build@";
/// Placeholder for the checkout root.
const CHECKOUT: &str = "@cargo-rust:checkout@";

/// The two directories that differ between checkouts of a project: the
/// checkout root, which holds the workspace and every path dependency, and
/// the build directory. A path below them is the same file, for keying,
/// in every checkout.
///
/// Paths are compared as written, never canonicalized: when a checkout
/// reaches a sibling repository through a symbolic link, that repository
/// must still be verified at the path this checkout uses.
#[derive(Clone, Debug)]
pub struct Roots {
    checkout: String,
    build: String,
}

impl Roots {
    /// `build` may lie inside `checkout`; it is replaced first. `None` if
    /// either path is not valid UTF-8 or not absolute.
    pub fn new(checkout: &Path, build: &Path) -> Option<Roots> {
        if !checkout.is_absolute() || !build.is_absolute() {
            return None;
        }
        let trim = |p: &Path| -> Option<String> {
            let s = p.to_str()?;
            let s = s.trim_end_matches(['/', MAIN_SEPARATOR]);
            (!s.is_empty()).then(|| s.to_owned())
        };
        Some(Roots {
            checkout: trim(checkout)?,
            build: trim(build)?,
        })
    }

    pub fn checkout(&self) -> &Path {
        Path::new(&self.checkout)
    }

    pub fn build(&self) -> &Path {
        Path::new(&self.build)
    }

    /// Replaces every occurrence of the build directory, then of the
    /// checkout root, with a placeholder. Only whole path prefixes are
    /// replaced: `/a/bc` is left alone when the checkout is `/a/b`.
    pub fn normalize(&self, s: &str) -> String {
        let s = replace_prefix(s, &self.build, BUILD);
        replace_prefix(&s, &self.checkout, CHECKOUT)
    }

    /// The reverse of [`Roots::normalize`], for this checkout.
    pub fn denormalize(&self, s: &str) -> String {
        s.replace(BUILD, &self.build)
            .replace(CHECKOUT, &self.checkout)
    }

    pub fn denormalize_path(&self, s: &str) -> PathBuf {
        PathBuf::from(self.denormalize(s))
    }

    /// Whether `s` names a path inside the checkout outside of its build
    /// directory. A unit whose output embeds such a value (like
    /// `env!("CARGO_MANIFEST_DIR")`) is bound to this checkout.
    pub fn names_checkout(&self, s: &str) -> bool {
        self.normalize(s).contains(CHECKOUT)
    }
}

/// Replaces `prefix` in `s` where it starts a path and ends a path
/// component: preceded by the start of the string or a character that
/// cannot be part of a path (`=`, `:`, quotes, whitespace, brackets), and
/// followed by a path separator, such a character, or the end.
fn replace_prefix(s: &str, prefix: &str, with: &str) -> String {
    let delimits = |c: char| c.is_whitespace() || "=:;,\"'()[]".contains(c);
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find(prefix) {
        let after = &rest[at + prefix.len()..];
        let starts = out
            .chars()
            .chain(rest[..at].chars())
            .last()
            .is_none_or(delimits);
        let ends = after
            .chars()
            .next()
            .is_none_or(|c| c == '/' || c == MAIN_SEPARATOR || delimits(c));
        out.push_str(&rest[..at]);
        out.push_str(if starts && ends { with } else { prefix });
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn whole_prefixes_only() {
        let r = Roots::new(Path::new("/w/a"), Path::new("/w/a/target")).unwrap();
        assert_eq!(
            r.normalize("-L dependency=/w/a/target/release/build/x"),
            format!("-L dependency={BUILD}/release/build/x")
        );
        assert_eq!(
            r.normalize("/w/a/engine/src/lib.rs"),
            format!("{CHECKOUT}/engine/src/lib.rs")
        );
        assert_eq!(r.normalize("/w/ab/src"), "/w/ab/src");
        assert_eq!(r.normalize("/x/w/a/src"), "/x/w/a/src");
        assert_eq!(r.normalize("a:/w/a/src"), format!("a:{CHECKOUT}/src"));
        assert_eq!(r.normalize("/w/a"), CHECKOUT);
        let s = "x=/w/a/target:/w/a/b";
        assert_eq!(r.denormalize(&r.normalize(s)), s);
        assert!(r.names_checkout("/w/a/crates/x"));
        assert!(!r.names_checkout("/w/a/target/out"));
        assert!(!r.names_checkout("/home/u/.cargo/registry/src/x"));
    }
}
