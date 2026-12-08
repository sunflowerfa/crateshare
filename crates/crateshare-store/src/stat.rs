//! File identity: device, inode, size and times.

use std::fs::Metadata;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// What tells a version of a file apart without reading it. Two equal stats
/// of one path are taken to mean the same content only when the content was
/// read strictly after `mtime` (see [`crate::ContentIndex`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// Nanoseconds since the Unix epoch.
    pub mtime: i128,
    /// Nanoseconds since the Unix epoch; the inode change time on Unix,
    /// where any change to the file or its metadata moves it.
    pub ctime: i128,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

impl Stat {
    /// Follows symbolic links.
    pub fn of(path: &Path) -> io::Result<Stat> {
        Ok(Stat::from_metadata(&path.metadata()?))
    }

    /// Describes a symbolic link itself rather than its target.
    pub fn of_link(path: &Path) -> io::Result<Stat> {
        Ok(Stat::from_metadata(&path.symlink_metadata()?))
    }

    pub fn from_metadata(m: &Metadata) -> Stat {
        let kind = if m.file_type().is_symlink() {
            Kind::Symlink
        } else if m.is_dir() {
            Kind::Dir
        } else if m.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let (dev, ino, mtime, ctime) = platform(m);
        Stat {
            dev,
            ino,
            size: m.len(),
            mtime,
            ctime,
            kind,
        }
    }
}

#[cfg(unix)]
fn platform(m: &Metadata) -> (u64, u64, i128, i128) {
    use std::os::unix::fs::MetadataExt;
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    (
        m.dev(),
        m.ino(),
        ns(m.mtime(), m.mtime_nsec()),
        ns(m.ctime(), m.ctime_nsec()),
    )
}

// 稳定版的 Windows 元数据拿不到文件编号和变更时间：只能靠大小和写入时间，内容索引因此会多重读一些
#[cfg(not(unix))]
fn platform(m: &Metadata) -> (u64, u64, i128, i128) {
    let mtime = m.modified().map(nanos).unwrap_or(0);
    (0, 0, mtime, mtime)
}

/// Nanoseconds since the Unix epoch.
pub fn now_nanos() -> i128 {
    nanos(SystemTime::now())
}

fn nanos(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}
