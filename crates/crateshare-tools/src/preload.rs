//! `cargo crateshare preload <library>`: loads a procedural macro a build
//! restored, so that macOS checks it now. The system checks a library the
//! first time a file is loaded and keeps the result for that file; a
//! restored file is a new one, which the next compile using it would
//! otherwise wait for.

use std::path::Path;

use crate::Result;

/// Loads `library` and returns; does nothing but on macOS.
pub fn preload(library: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt as _;
        use std::time::Duration;

        // 库的初始化代码不该拖住它：一会儿还没返回就退出
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(30));
            std::process::exit(0);
        });
        let path = CString::new(library.as_os_str().as_bytes())
            .map_err(|_| format!("`{}` holds a NUL byte", library.display()))?;
        // SAFETY: rustc loads the same library with dlopen when it compiles a
        // crate using the macro; the handle is left open until the process exits.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if handle.is_null() {
            // SAFETY: dlerror returns a message of the last dlopen error or null.
            let why = unsafe { libc::dlerror() };
            let why = if why.is_null() {
                "unknown error".to_owned()
            } else {
                // SAFETY: a non-null dlerror result is a NUL-terminated string.
                unsafe { CStr::from_ptr(why) }
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(format!("cannot load `{}`: {why}", library.display()));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = library;
    Ok(())
}
