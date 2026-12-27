//! What the tool asks of the file system and the standard library does not give: paths that Windows takes as they are,
//! a last step that never replaces, and the marks by which a change of a file is noticed.
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The path as the system is to take it. Windows drops a dot or a space at the end of a name ("a." opens "a") unless the
/// path begins with \\?\. What was typed is read the Windows way first, as every program there reads it; every path the
/// tool makes from it afterwards is then taken letter by letter.
#[cfg(windows)]
pub fn full(p: &Path) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};
    let a = std::path::absolute(p)?;
    let wide: Vec<u16> = a.as_os_str().encode_wide().collect();
    let (head, skip) = match a.components().next() {
        Some(Component::Prefix(x)) => match x.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            Prefix::UNC(..) => (r"\\?\UNC\", 2),
            _ => ("", 0), // verbatim already, or a device
        },
        _ => ("", 0),
    };
    let mut out: Vec<u16> = head.encode_utf16().collect();
    out.extend_from_slice(&wide[skip..]);
    // no separator at the end: a link given as "name\" would else be followed
    Ok(PathBuf::from(OsString::from_wide(&out)).components().collect())
}
#[cfg(not(windows))]
pub fn full(p: &Path) -> io::Result<PathBuf> {
    Ok(p.components().collect())
}

pub enum NotRenamed {
    /// The name is taken.
    Taken,
    /// The file system cannot promise not to replace.
    #[cfg_attr(windows, allow(dead_code))]
    Cannot,
    Failed(io::Error),
}

/// Gives `from` the name `to` in one step that fails if the name exists.
#[cfg(windows)]
pub fn rename_new(from: &Path, to: &Path) -> Result<(), NotRenamed> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (f, t) = (wide(from), wide(to));
    // no flags: in particular not MOVEFILE_REPLACE_EXISTING
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    Err(if matches!(e.raw_os_error(), Some(80 | 183)) { NotRenamed::Taken } else { NotRenamed::Failed(e) })
}

/// Linux: renameat2 with RENAME_NOREPLACE. Where the file system has not got that, a file gets the new name as a second
/// link (which fails if the name is taken) and loses the old one; where it has no links either, nothing is done. A folder
/// is then renamed the ordinary way, which the system allows onto nothing or onto an empty folder only.
#[cfg(unix)]
pub fn rename_new(from: &Path, to: &Path) -> Result<(), NotRenamed> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        unsafe extern "C" {
            fn renameat2(a: i32, from: *const u8, b: i32, to: *const u8, flags: u32) -> i32;
        }
        let text = |p: &Path| p.as_os_str().as_bytes().iter().copied().chain([0]).collect::<Vec<u8>>();
        let (f, t) = (text(from), text(to));
        if unsafe { renameat2(-100, f.as_ptr(), -100, t.as_ptr(), 1) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(17) => return Err(NotRenamed::Taken),
            Some(22 | 38 | 95) => {} // not known to this system or file system
            _ => return Err(NotRenamed::Failed(e)),
        }
    }
    by_link(from, to)
}

#[cfg(unix)]
fn by_link(from: &Path, to: &Path) -> Result<(), NotRenamed> {
    if std::fs::symlink_metadata(from).map_err(NotRenamed::Failed)?.is_dir() {
        return std::fs::rename(from, to).map_err(NotRenamed::Failed);
    }
    std::fs::hard_link(from, to).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists { NotRenamed::Taken } else { NotRenamed::Cannot }
    })?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// What a file is when it is read: any of these differs after a change. `change` is the system's own time of the last
/// change, which a program that puts the modification time back does not put back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub len: u64,
    modified: Option<SystemTime>,
    id: (u64, u64),
    change: (i64, i64),
}

#[cfg(unix)]
pub fn stamp(f: &File) -> io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    Ok(Stamp { len: m.len(), modified: m.modified().ok(), id: (m.dev(), m.ino()), change: (m.ctime(), m.ctime_nsec()) })
}

#[cfg(windows)]
pub fn stamp(f: &File) -> io::Result<Stamp> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    #[derive(Default)]
    struct ById {
        attributes: u32,
        times: [u32; 6],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index: [u32; 2],
    }
    #[repr(C)]
    #[derive(Default)]
    struct Basic {
        creation: i64,
        access: i64,
        write: i64,
        change: i64,
        attributes: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut core::ffi::c_void, out: *mut ById) -> i32;
        fn GetFileInformationByHandleEx(file: *mut core::ffi::c_void, class: i32, out: *mut Basic, size: u32) -> i32;
    }
    let m = f.metadata()?;
    let handle = f.as_raw_handle().cast();
    let (mut a, mut b) = (ById::default(), Basic::default());
    // a file system that does not answer leaves zeros: length and modification time are still compared
    // SAFETY: the handle is open for as long as `f`, and both structures are as large as the system says
    let id = if unsafe { GetFileInformationByHandle(handle, &mut a) } != 0 {
        (u64::from(a.volume), u64::from(a.index[0]) << 32 | u64::from(a.index[1]))
    } else {
        (0, 0)
    };
    let size = core::mem::size_of::<Basic>() as u32;
    let change = if unsafe { GetFileInformationByHandleEx(handle, 0, &mut b, size) } != 0 { b.change } else { 0 };
    Ok(Stamp { len: m.len(), modified: m.modified().ok(), id, change: (change, 0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_name_is_left_alone() {
        let d = std::env::temp_dir().join(format!("theevuzip-test-{}-fsx", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        let (a, b) = (d.join("a"), d.join("b"));
        std::fs::write(&a, "new").unwrap();
        std::fs::write(&b, "old").unwrap();
        assert!(matches!(rename_new(&a, &b), Err(NotRenamed::Taken)));
        #[cfg(unix)]
        assert!(matches!(by_link(&a, &b), Err(NotRenamed::Taken)));
        assert_eq!(std::fs::read(&b).unwrap(), b"old");
        assert!(rename_new(&a, &d.join("c")).is_ok() && !a.exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}

/// Where memory is refused and nobody is prepared for it, the program is ended on the spot: nothing is unwound and no
/// temporary file removed. While `temp` is given, such an end removes it, says why and leaves with an error.
#[cfg(unix)]
pub fn on_abort_remove(temp: Option<&std::path::Path>) {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicPtr, Ordering};
    static TEMP: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
    const WORD: &[u8] = b"error: memory ran out (or the program failed badly); no archive was written. Pack again with more \
                          memory free or fewer --threads\n";
    unsafe extern "C" {
        fn signal(number: i32, handler: usize) -> usize;
        fn unlink(path: *const u8) -> i32;
        fn write(file: i32, data: *const u8, size: usize) -> isize;
        fn _exit(code: i32) -> !;
    }
    // (nothing here may ask for memory)
    extern "C" fn end(_: i32) {
        let path = TEMP.load(Ordering::SeqCst);
        unsafe {
            if !path.is_null() {
                unlink(path);
            }
            write(2, WORD.as_ptr(), WORD.len());
            _exit(1)
        }
    }
    // the name is left allocated: the handler may be reading it at any time
    let name = temp.and_then(|t| std::ffi::CString::new(t.as_os_str().as_bytes()).ok());
    TEMP.store(name.map_or(std::ptr::null_mut(), |n| n.into_raw().cast()), Ordering::SeqCst);
    const SIGILL: i32 = 4;
    const SIGABRT: i32 = 6;
    for number in [SIGILL, SIGABRT] {
        // 0 is what the system does by itself
        let handler = if temp.is_some() { end as extern "C" fn(i32) as usize } else { 0 };
        unsafe { signal(number, handler) };
    }
}
#[cfg(not(unix))]
pub fn on_abort_remove(_temp: Option<&std::path::Path>) {}

/// Windows ends such a program without running any code of ours, so the system is asked to delete the temporary file
/// when its last handle is closed, which it does however the program ends. Keep this until the file is to stay, then
/// drop it. Where the system will not do it, or on another system, this does nothing.
#[cfg(windows)]
pub struct Doomed(Option<File>);
#[cfg(windows)]
fn delete_on_close(f: &File, delete: bool) -> bool {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(file: *mut core::ffi::c_void, class: i32, data: *const u8, size: u32) -> i32;
    }
    let flag = u8::from(delete);
    // SAFETY: the handle is open for as long as `f`; class 4 (disposition) takes one byte
    unsafe { SetFileInformationByHandle(f.as_raw_handle().cast(), 4, &flag, 1) != 0 }
}
#[cfg(windows)]
impl Doomed {
    /// `f` must have been opened with the right to delete (`may_delete`).
    pub fn new(f: &File) -> Self {
        Self(f.try_clone().ok().filter(|f| delete_on_close(f, true)))
    }
}
#[cfg(windows)]
impl Drop for Doomed {
    fn drop(&mut self) {
        if let Some(f) = &self.0 {
            delete_on_close(f, false);
        }
    }
}
/// The rights a temporary file is opened with, so that `Doomed` can be used on it.
#[cfg(windows)]
pub fn may_delete(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    use std::os::windows::fs::OpenOptionsExt;
    o.access_mode(0x4000_0000 | 0x0001_0000) // GENERIC_WRITE | DELETE
}
#[cfg(not(windows))]
pub struct Doomed;
#[cfg(not(windows))]
impl Doomed {
    pub fn new(_: &File) -> Self {
        Self
    }
}
#[cfg(not(windows))]
pub fn may_delete(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    o
}
