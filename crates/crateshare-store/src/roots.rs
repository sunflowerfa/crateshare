//! Replacing checkout-specific paths with placeholders.

use std::path::{MAIN_SEPARATOR, Path, PathBuf};

/// Placeholder for the shared store root.
const STORE: &str = "@crateshare:store@";
/// Placeholder for the build directory of the checkout.
const BUILD: &str = "@crateshare:build@";
/// Placeholder for the checkout root.
const CHECKOUT: &str = "@crateshare:checkout@";

/// The directories that differ between checkouts of a project, plus the
/// shared store root: the checkout root, which holds the workspace and every
/// path dependency, the build directory, and optionally the store root. A
/// path below them is the same file, for keying, in every checkout.
///
/// Paths are compared as written, never canonicalized: when a checkout
/// reaches a sibling repository through a symbolic link, that repository
/// must still be verified at the path this checkout uses.
#[derive(Clone, Debug)]
pub struct Roots {
    checkout: String,
    build: String,
    store: Option<String>,
}

fn trim_root(p: &Path) -> Option<String> {
    if !p.is_absolute() {
        return None;
    }
    let s = p.to_str()?;
    let s = s.trim_end_matches(['/', MAIN_SEPARATOR]);
    (!s.is_empty()).then(|| s.to_owned())
}

impl Roots {
    /// `build` may lie inside `checkout`; it is replaced before `checkout`.
    /// `None` if either path is not valid UTF-8 or not absolute.
    pub fn new(checkout: &Path, build: &Path) -> Option<Roots> {
        Some(Roots {
            checkout: trim_root(checkout)?,
            build: trim_root(build)?,
            store: None,
        })
    }

    /// Attaches the shared store root so paths inside it (such as shared
    /// incremental directories) normalize to the same placeholder even when
    /// the store lives inside one checkout. `None` if `store` is not valid
    /// UTF-8 or not absolute.
    pub fn with_store(mut self, store: &Path) -> Option<Roots> {
        self.store = Some(trim_root(store)?);
        Some(self)
    }

    pub fn checkout(&self) -> &Path {
        Path::new(&self.checkout)
    }

    pub fn build(&self) -> &Path {
        Path::new(&self.build)
    }

    pub fn store(&self) -> Option<&Path> {
        self.store.as_deref().map(Path::new)
    }

    /// Replaces every occurrence of the store root, build directory, and
    /// checkout root with their placeholders. Longer prefixes are replaced
    /// first (breaking ties in `store`, `build`, `checkout` order) so nested
    /// layouts such as a store inside a checkout or build directory map each
    /// path to its most specific root. Only whole path prefixes are replaced:
    /// `/a/bc` is left alone when the checkout is `/a/b`.
    pub fn normalize(&self, s: &str) -> String {
        let mut prefixes: [Option<(&str, &str)>; 3] = [
            self.store.as_deref().map(|p| (p, STORE)),
            Some((&self.build, BUILD)),
            Some((&self.checkout, CHECKOUT)),
        ];
        // 按前缀长度降序稳定排序：嵌套目录总由最深的前缀匹配，等长时按 store -> build -> checkout
        prefixes.sort_by(|a, b| {
            let len = |x: &Option<(&str, &str)>| x.map_or(0, |(p, _)| p.len());
            len(b).cmp(&len(a))
        });
        let mut out = s.to_owned();
        for (prefix, with) in prefixes.into_iter().flatten() {
            out = replace_prefix(&out, prefix, with);
        }
        out
    }

    /// The reverse of [`Roots::normalize`], for this checkout.
    pub fn denormalize(&self, s: &str) -> String {
        let s = match &self.store {
            Some(store) => s.replace(STORE, store),
            None => s.to_owned(),
        };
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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

    #[test]
    fn store_root_normalization_and_roundtrip() {
        let store = Path::new("/w/main/.store/v5");
        let main = Roots::new(Path::new("/w/main"), Path::new("/w/main/target"))
            .unwrap()
            .with_store(store)
            .unwrap();
        let wt = Roots::new(
            Path::new("/w/main/.wt/wt1"),
            Path::new("/w/main/.wt/wt1/target"),
        )
        .unwrap()
        .with_store(store)
        .unwrap();

        let inc_arg = "incremental=/w/main/.store/v5/shared-incremental/k/debug%2Fincremental";
        let norm_main = main.normalize(inc_arg);
        let norm_wt = wt.normalize(inc_arg);
        assert_eq!(
            norm_main,
            format!("incremental={STORE}/shared-incremental/k/debug%2Fincremental")
        );
        assert_eq!(norm_main, norm_wt);
        assert_eq!(main.denormalize(&norm_main), inc_arg);
        assert_eq!(wt.denormalize(&norm_wt), inc_arg);

        // 主副本内的共享库路径不属于主副本源码，不得触发 names_checkout
        assert!(!main.names_checkout("/w/main/.store/v5/shared-incremental/k"));
        assert!(main.names_checkout("/w/main/crates/a/src/lib.rs"));

        // 三种路径同时出现时对称往返
        let combo = "a=/w/main/.store/v5/x:/w/main/target/y:/w/main/src/z";
        let norm_combo = main.normalize(combo);
        assert_eq!(
            norm_combo,
            format!("a={STORE}/x:{BUILD}/y:{CHECKOUT}/src/z")
        );
        assert_eq!(main.denormalize(&norm_combo), combo);

        // 共享库位于 build 目录内部时仍由更深的 store 优先匹配
        let inside_build = Roots::new(Path::new("/w/a"), Path::new("/w/a/target"))
            .unwrap()
            .with_store(Path::new("/w/a/target/store/v5"))
            .unwrap();
        assert_eq!(
            inside_build.normalize("/w/a/target/store/v5/shared-incremental/k"),
            format!("{STORE}/shared-incremental/k")
        );
        assert_eq!(
            inside_build.normalize("/w/a/target/release/deps"),
            format!("{BUILD}/release/deps")
        );

        // 共享库是 checkout 的祖先目录时，更深的 checkout/build 仍正确匹配
        let parent_store = Roots::new(Path::new("/w/proj"), Path::new("/w/proj/target"))
            .unwrap()
            .with_store(Path::new("/w"))
            .unwrap();
        assert_eq!(
            parent_store.normalize("/w/proj/src/lib.rs"),
            format!("{CHECKOUT}/src/lib.rs")
        );
        assert_eq!(
            parent_store.normalize("/w/proj/target/debug"),
            format!("{BUILD}/debug")
        );
        assert_eq!(
            parent_store.normalize("/w/shared-incremental/k"),
            format!("{STORE}/shared-incremental/k")
        );
        assert!(parent_store.names_checkout("/w/proj/src/lib.rs"));

        // 相对 store 路径被拒绝
        assert!(
            Roots::new(Path::new("/w/a"), Path::new("/w/a/target"))
                .unwrap()
                .with_store(Path::new("relative/store"))
                .is_none()
        );
    }
}
