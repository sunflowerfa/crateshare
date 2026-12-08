//! `cargo crateshare update`: installs a release of crateshare from the releases
//! of its repository, once its signature is checked.
//!
//! A release has one archive per platform, `SHA256SUMS` listing their
//! digests, and `SHA256SUMS.sig`, an SSH signature of that list made with
//! the key in [`KEY`]. OpenSSH's `ssh-keygen` (8.1 or later) checks the
//! signature; without it nothing is installed.

use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::Result;
use crate::common::{Layout, exe};

/// The GitHub repository releases are published in.
const REPO: &str = match option_env!("CRATESHARE_REPO") {
    Some(repo) => repo,
    None => "sunflowerfa/crateshare",
};

/// The release this program was built for; `None` when built from source.
pub const RELEASE: Option<&str> = option_env!("CRATESHARE_RELEASE");

/// The public key releases are signed with.
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPVqzXagof/W89iiwdnnyAG43wY1gEv2kA5bT4nXdHxM";

/// The namespace and identity of release signatures.
const NAMESPACE: &str = "crateshare-release";

/// Which release to keep installed.
#[derive(Debug, PartialEq)]
pub enum Want {
    Latest,
    Release(String),
    Off,
}

/// What `crateshare.update` in `$CARGO_HOME/config.toml` asks for, unless
/// `CRATESHARE_UPDATE=0`: `true` or `"latest"` (the default), a release, or
/// `false`.
pub fn wanted() -> Result<Want> {
    if env::var_os("CRATESHARE_UPDATE").is_some_and(|v| v == "0" || v == "false") {
        return Ok(Want::Off);
    }
    let Ok(home) = home::cargo_home() else {
        return Ok(Want::Latest);
    };
    let path = home.join("config.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Want::Latest),
        Err(e) => return Err(format!("cannot read `{}`: {e}", path.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    parse_want(table.get("crateshare").and_then(|t| t.get("update")))
        .map_err(|e| format!("`crateshare.update` in `{}`: {e}", path.display()))
}

fn parse_want(value: Option<&toml::Value>) -> Result<Want> {
    Ok(match value {
        None | Some(toml::Value::Boolean(true)) => Want::Latest,
        Some(toml::Value::Boolean(false)) => Want::Off,
        Some(toml::Value::String(s)) if s == "latest" => Want::Latest,
        Some(toml::Value::String(s)) if !s.is_empty() => Want::Release(s.clone()),
        Some(_) => return Err("expected `true`, `false`, `\"latest\"` or a release".to_owned()),
    })
}

/// The platform of the archives this program can install.
fn platform() -> Option<&'static str> {
    match (env::consts::ARCH, env::consts::OS) {
        ("aarch64", "macos") => Some("aarch64-apple-darwin"),
        ("x86_64", "linux") => Some("x86_64-unknown-linux-gnu"),
        ("x86_64", "windows") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    /// The API address of the file, which also serves private repositories.
    url: String,
}

/// Installs `release`, or the one configured, when it is not the one
/// installed. `check` only tells. `auto` is the daily run the launcher
/// starts: it does nothing for a build from source, in CI, or when updates
/// are off.
pub fn update(layout: &Layout, release: Option<&str>, check: bool, auto: bool) -> Result<()> {
    if auto && (RELEASE.is_none() || env::var_os("CI").is_some()) {
        return Ok(());
    }
    let want = match release {
        Some(tag) => Want::Release(tag.to_owned()),
        None => wanted()?,
    };
    let path = match &want {
        Want::Off if auto => return Ok(()),
        Want::Off | Want::Latest => "releases/latest".to_owned(),
        Want::Release(tag) => format!("releases/tags/{tag}"),
    };
    let release: Release = serde_json::from_slice(&get(&path, "application/vnd.github+json")?)
        .map_err(|e| format!("cannot read the release from GitHub: {e}"))?;
    let tag = release.tag_name.as_str();
    if tag.is_empty()
        || !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(format!("not a release name: `{tag}`"));
    }
    let current = RELEASE.unwrap_or("built from source");
    if RELEASE == Some(tag) {
        println!("crateshare {tag} is installed");
        return Ok(());
    }
    if check {
        println!("crateshare {tag} is available; this is {current}");
        return Ok(());
    }
    let platform = platform().ok_or("crateshare releases have no build for this platform")?;
    let archive = format!("crateshare-{tag}-{platform}.tar.gz");
    let asset = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name)
            .ok_or(format!("release {tag} has no `{name}`"))
    };
    let (sums, sig, file) = (
        asset("SHA256SUMS")?,
        asset("SHA256SUMS.sig")?,
        asset(&archive)?,
    );

    // 下到 Cargo home 里：和装好的程序同一个卷，换上去是改名
    let dir = layout.dir.join("update").join(tag);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
    let result = (|| {
        let sums_text = download(sums, &dir.join("SHA256SUMS"))?;
        download(sig, &dir.join("SHA256SUMS.sig"))?;
        verify(&dir, KEY)?;
        let bytes = download(file, &dir.join(&archive))?;
        let listed = digest_of(&String::from_utf8_lossy(&sums_text), &archive)
            .ok_or(format!("`SHA256SUMS` of {tag} does not list `{archive}`"))?;
        if sha256(&bytes) != listed {
            return Err(format!("`{archive}` does not match its signed digest"));
        }
        let unpacked = dir.join("unpacked");
        tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()))
            .unpack(&unpacked)
            .map_err(|e| format!("cannot unpack `{archive}`: {e}"))?;
        let from = unpacked.join(archive.trim_end_matches(".tar.gz"));
        // 用新版自己的 install：新版要做的迁移它自己知道
        let ok = Command::new(from.join(exe("cargo-crateshare")))
            .arg("install")
            .arg("--from")
            .arg(&from)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Err(format!("installing {tag} failed; {current} is kept"));
        }
        Ok(())
    })();
    // 下载和解包的只是副本，装好的程序是另拷的
    let _ = fs::remove_dir_all(&dir);
    result?;
    println!("updated crateshare from {current} to {tag}");
    Ok(())
}

/// Fetches `path` of the repository from the GitHub API, with a token when
/// there is one (`CRATESHARE_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN`, or
/// `gh auth token`), as a private repository needs.
fn get(path: &str, accept: &str) -> Result<Vec<u8>> {
    fetch(
        &format!("https://api.github.com/repos/{REPO}/{path}"),
        accept,
    )
}

fn download(asset: &Asset, to: &Path) -> Result<Vec<u8>> {
    let bytes = fetch(&asset.url, "application/octet-stream")?;
    fs::write(to, &bytes).map_err(|e| format!("cannot write `{}`: {e}", to.display()))?;
    Ok(bytes)
}

fn fetch(url: &str, accept: &str) -> Result<Vec<u8>> {
    let mut config =
        format!("header = \"Accept: {accept}\"\nheader = \"X-GitHub-Api-Version: 2022-11-28\"\n");
    if let Some(token) = token() {
        // 令牌从标准输入给 curl，不出现在进程参数里；curl 跳转到别的主机时不带它
        config.push_str(&format!("header = \"Authorization: Bearer {token}\"\n"));
    }
    let mut curl = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--retry", "2", "-K", "-", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if let Some(mut stdin) = curl.stdin.take() {
        let _ = stdin.write_all(config.as_bytes());
    }
    let out = curl
        .wait_with_output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cannot fetch {url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn token() -> Option<String> {
    for name in ["CRATESHARE_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if let Some(v) = env::var(name).ok().filter(|v| !v.is_empty()) {
            return Some(v);
        }
    }
    let out = Command::new("gh")
        .args(["auth", "token"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let token = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !token.is_empty()).then_some(token)
}

/// Checks `SHA256SUMS.sig` in `dir` is a signature of `SHA256SUMS` by `key`.
fn verify(dir: &Path, key: &str) -> Result<()> {
    let signers = dir.join("allowed_signers");
    fs::write(
        &signers,
        format!("{NAMESPACE} namespaces=\"{NAMESPACE}\" {key}\n"),
    )
    .map_err(|e| format!("cannot write `{}`: {e}", signers.display()))?;
    let sums = fs::read(dir.join("SHA256SUMS")).map_err(|e| e.to_string())?;
    let needed = |e: std::io::Error| {
        format!(
            "cannot check the signature of the release: ssh-keygen (OpenSSH 8.1 or later) is needed: {e}"
        )
    };
    // 清单经管道交给它，写完就关上：Windows 自带的 OpenSSH 从重定向的文件读标准输入时会一直挂住
    let mut child = ssh_keygen()
        .args(["-Y", "verify", "-I", NAMESPACE, "-n", NAMESPACE, "-f"])
        .arg(&signers)
        .arg("-s")
        .arg(dir.join("SHA256SUMS.sig"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(needed)?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        // 写不进去（它已经退出）时照样等它的结果
        let _ = stdin.write_all(&sums);
    }
    let out = child.wait_with_output().map_err(needed)?;
    if !out.status.success() {
        return Err(format!(
            "the signature of the release does not check: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// The digest `sums` lists for `name`, in the format of `sha256sum`.
fn digest_of(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (digest, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name).then(|| digest.to_ascii_lowercase())
    })
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `ssh-keygen`, started on Windows without a console: OpenSSH for Windows
/// reads a passphrase it wants from the console, not from standard input,
/// and would wait for one forever; without a console it fails instead.
fn ssh_keygen() -> Command {
    #[allow(unused_mut, reason = "set on Windows only")]
    let mut cmd = Command::new("ssh-keygen");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_to_keep_installed() {
        let v = |s: &str| toml::from_str::<toml::Table>(s).unwrap();
        let get = |t: &toml::Table| parse_want(t.get("update").cloned().as_ref());
        assert_eq!(get(&v("")).unwrap(), Want::Latest);
        assert_eq!(get(&v("update = true")).unwrap(), Want::Latest);
        assert_eq!(get(&v("update = \"latest\"")).unwrap(), Want::Latest);
        assert_eq!(get(&v("update = false")).unwrap(), Want::Off);
        assert_eq!(
            get(&v("update = \"v1.100.0-cs.1\"")).unwrap(),
            Want::Release("v1.100.0-cs.1".to_owned())
        );
        assert!(get(&v("update = 3")).is_err());
    }

    #[test]
    fn digests_are_read_as_sha256sum_writes_them() {
        let sums = "ab12  crateshare-v1-x.tar.gz\nCD34 *crateshare-v1-y.tar.gz\n";
        assert_eq!(
            digest_of(sums, "crateshare-v1-x.tar.gz").as_deref(),
            Some("ab12")
        );
        assert_eq!(
            digest_of(sums, "crateshare-v1-y.tar.gz").as_deref(),
            Some("cd34")
        );
        assert_eq!(digest_of(sums, "crateshare-v1-z.tar.gz"), None);
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn only_a_signature_by_the_key_is_accepted() {
        let ok = |c: &mut Command| c.output().is_ok_and(|o| o.status.success());
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let keygen = |name: &str| {
            ok(super::ssh_keygen()
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(d.join(name)))
        };
        if !keygen("signer") || !keygen("other") {
            // 没有 ssh-keygen 的机器上 update 本来就不装
            return;
        }
        let public = |name: &str| {
            let text = fs::read_to_string(d.join(format!("{name}.pub"))).unwrap();
            text.split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        };
        fs::write(d.join("SHA256SUMS"), "ab12  a.tar.gz\n").unwrap();
        let sign = |name: &str| {
            assert!(ok(super::ssh_keygen()
                .args(["-Y", "sign", "-q", "-n", NAMESPACE, "-f"])
                .arg(d.join(name))
                .arg(d.join("SHA256SUMS"))));
        };
        sign("signer");
        verify(d, &public("signer")).unwrap();
        assert!(verify(d, &public("other")).is_err());
        // 改了清单，签名就对不上
        fs::write(d.join("SHA256SUMS"), "ff12  a.tar.gz\n").unwrap();
        assert!(verify(d, &public("signer")).is_err());
        // 别的用途的签名也不认
        fs::write(d.join("SHA256SUMS"), "ab12  a.tar.gz\n").unwrap();
        let _ = fs::remove_file(d.join("SHA256SUMS.sig"));
        assert!(ok(super::ssh_keygen()
            .args(["-Y", "sign", "-q", "-n", "file", "-f"])
            .arg(d.join("signer"))
            .arg(d.join("SHA256SUMS"))));
        assert!(verify(d, &public("signer")).is_err());
    }
}
