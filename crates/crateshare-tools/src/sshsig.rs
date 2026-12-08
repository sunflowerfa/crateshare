//! Checking SSH signatures (`ssh-keygen -Y sign`, OpenSSH's
//! `PROTOCOL.sshsig`) made with Ed25519 keys, without `ssh-keygen`: OpenSSH
//! for Windows never returns from `-Y verify`, and older systems have no
//! OpenSSH 8.1.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest as _, Sha256, Sha512};

const MAGIC: &[u8] = b"SSHSIG";
const ED25519: &[u8] = b"ssh-ed25519";
const BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const END: &str = "-----END SSH SIGNATURE-----";

/// Checks that `armored` is a signature of `message` by `key`
/// (`ssh-ed25519 <base64>`) for `namespace`, as `ssh-keygen -Y verify` does
/// with an allowed signers file naming that key for that namespace.
pub fn verify(key: &str, namespace: &str, armored: &str, message: &[u8]) -> Result<(), String> {
    let mut words = key.split_whitespace();
    if words.next().map(str::as_bytes) != Some(ED25519) {
        return Err("the key is not an Ed25519 key".to_owned());
    }
    let wire = STANDARD
        .decode(words.next().ok_or("the key is incomplete")?)
        .map_err(|e| format!("the key is malformed: {e}"))?;
    let trusted = ed25519_key(&wire)?;

    let body: String = armored
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != BEGIN)
        .skip(1)
        .take_while(|l| *l != END)
        .collect();
    if body.is_empty() {
        return Err("it is not an SSH signature".to_owned());
    }
    let blob = STANDARD
        .decode(body)
        .map_err(|e| format!("the signature is malformed: {e}"))?;
    let mut r = Reader(&blob);
    if r.take(MAGIC.len())? != MAGIC {
        return Err("it is not an SSH signature".to_owned());
    }
    if r.u32()? != 1 {
        return Err("the signature is of an unknown version".to_owned());
    }
    if ed25519_key(r.string()?)? != trusted {
        return Err("it is signed by another key".to_owned());
    }
    let signed_namespace = r.string()?;
    if signed_namespace != namespace.as_bytes() {
        return Err("it is signed for another purpose".to_owned());
    }
    let reserved = r.string()?;
    let hash = r.string()?;
    let digest = match hash {
        b"sha512" => Sha512::digest(message).to_vec(),
        b"sha256" => Sha256::digest(message).to_vec(),
        _ => return Err("the signature uses an unknown hash".to_owned()),
    };
    let mut s = Reader(r.string()?);
    if s.string()? != ED25519 {
        return Err("it is not an Ed25519 signature".to_owned());
    }
    let signature: [u8; 64] = s
        .string()?
        .try_into()
        .map_err(|_| "the signature is malformed".to_owned())?;

    // 签的不是消息本身，而是这几项拼起来（PROTOCOL.sshsig）
    let mut signed = MAGIC.to_vec();
    for field in [signed_namespace, reserved, hash, &digest] {
        put_string(&mut signed, field);
    }
    VerifyingKey::from_bytes(&trusted)
        .map_err(|e| format!("the key is malformed: {e}"))?
        .verify_strict(&signed, &Signature::from_bytes(&signature))
        .map_err(|_| "the signature does not match".to_owned())
}

/// The 32 bytes of an Ed25519 public key in SSH wire format.
fn ed25519_key(wire: &[u8]) -> Result<[u8; 32], String> {
    let mut r = Reader(wire);
    if r.string()? != ED25519 {
        return Err("the key is not an Ed25519 key".to_owned());
    }
    r.string()?
        .try_into()
        .map_err(|_| "the key is malformed".to_owned())
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s);
}

/// SSH wire format: strings follow their length, a big-endian `u32`.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("the signature is truncated".to_owned());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn string(&mut self) -> Result<&'a [u8], String> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}
