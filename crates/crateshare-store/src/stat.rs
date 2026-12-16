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
    /// Nanoseconds since the Unix epoch; the inode change time on Unix, the
    /// change time on Windows: any change to the file or its metadata moves
    /// it.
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
        Stat::query(path, true)
    }

    /// Describes a symbolic link itself rather than its target.
    pub fn of_link(path: &Path) -> io::Result<Stat> {
        Stat::query(path, false)
    }

    #[cfg(not(windows))]
    fn query(path: &Path, follow: bool) -> io::Result<Stat> {
        let m = if follow {
            path.metadata()?
        } else {
            path.symlink_metadata()?
        };
        Ok(Stat::from_metadata(&m))
    }

    /// Reads the volume serial number, file index and change time too,
    /// which the metadata of the standard library does not tell on stable
    /// Rust: without the file index, a file replaced by another of the same
    /// size within one tick of the clock would look unchanged.
    #[cfg(windows)]
    fn query(path: &Path, follow: bool) -> io::Result<Stat> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        // 只要读属性的权限：不受别的进程打开方式的共享限制；目录要带 BACKUP_SEMANTICS 才打得开
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if !follow {
            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
        }
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(flags)
            .open(path)?;
        let mut stat = Stat::from_metadata(&file.metadata()?);
        if let Some((dev, ino, ctime)) = identity(&file) {
            stat.dev = dev;
            stat.ino = ino;
            stat.ctime = ctime;
        }
        Ok(stat)
    }

    /// Whether `file`, open, is still the file at `path`: not once it was
    /// removed, or another was put in its place.
    pub(crate) fn is_at(file: &std::fs::File, path: &Path) -> bool {
        let Ok(metadata) = file.metadata() else {
            return false;
        };
        #[cfg_attr(not(windows), expect(unused_mut, reason = "changed on Windows"))]
        let mut open = Stat::from_metadata(&metadata);
        #[cfg(windows)]
        if let Some((dev, ino, _)) = identity(file) {
            open.dev = dev;
            open.ino = ino;
        }
        Stat::of(path).is_ok_and(|there| (there.dev, there.ino) == (open.dev, open.ino))
    }

    /// Without the device and inode on Windows, and with the write time as
    /// the change time there: [`Stat::of`] tells them.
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

#[cfg(not(unix))]
fn platform(m: &Metadata) -> (u64, u64, i128, i128) {
    let mtime = m.modified().map(nanos).unwrap_or(0);
    (0, 0, mtime, mtime)
}

/// The volume serial number, file index and change time of an open file.
#[cfg(windows)]
fn identity(file: &std::fs::File) -> Option<(u64, u64, i128)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    let handle = file.as_raw_handle();
    // SAFETY: Win32 calls on an open handle, writing into locals of the sizes given.
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return None;
        }
        let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
        let ok = GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        );
        if ok == 0 {
            return None;
        }
        let ino = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        // FILETIME 以 1601 年起的 100 纳秒为单位
        let ctime = (i128::from(basic.ChangeTime) - 116_444_736_000_000_000) * 100;
        Some((u64::from(info.dwVolumeSerialNumber), ino, ctime))
    }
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
