//! What Pith code can't know about directories on its own, for `std.runtime.directory`:
//! the layout of an entry and of `stat`'s struct, and the flags of the `*at` calls.
//!
//! Each call sets errno when it fails.

use crate::fdio::{errno, set_errno};
use libc::{c_char, c_int, DIR};

/// What the calls find out about an entry. `std.runtime.directory` reads the words by
/// their place.
#[repr(C)]
pub struct Entry {
    /// Where its name is, until the next one is read or the directory is closed.
    name: *const c_char,
    mode: i64,
    size: i64,
    links: i64,
    device: i64,
    inode: i64,
}

/// Make a system call that may take a while, which the cycle collector then doesn't wait
/// for. Waiting for the collector afterwards leaves errno as the call left it.
fn away<T>(call: impl FnOnce() -> T) -> T {
    let native = crate::cycle::native_bracket();
    let result = call();
    let code = errno();
    drop(native);
    set_errno(code);
    result
}

/// The directory that a path without a leading slash starts from: an open one, or the
/// process's own for a negative number.
pub(super) fn start_of(parent: i64) -> c_int {
    c_int::try_from(parent).ok().filter(|&file| file >= 0).unwrap_or(libc::AT_FDCWD)
}

/// Open a directory to read its entries. Without `follow`, `path` can't be a link to it.
/// Returns null when that fails.
///
/// # Safety
/// `path` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_directory_open(parent: i64, path: *const c_char, follow: i64) -> *mut DIR {
    let no_link = if follow == 0 { libc::O_NOFOLLOW } else { 0 };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | no_link;
    away(|| loop {
        // SAFETY: Caller guarantees `path`.
        let file = unsafe { libc::openat(start_of(parent), path, flags) };
        if file >= 0 {
            // SAFETY: `file` is an open directory, which now belongs to the stream.
            let directory = unsafe { libc::fdopendir(file) };
            if directory.is_null() {
                let code = errno();
                // SAFETY: nothing took it.
                unsafe { libc::close(file) };
                set_errno(code);
            }
            return directory;
        }
        if errno() != libc::EINTR {
            return std::ptr::null_mut();
        }
    })
}

/// Read the next entry that isn't the directory itself or its parent, and note its name.
/// Returns the bits of a mode that say what it is, 0 when the file system doesn't, or -1
/// at the end, with 0 in errno.
///
/// # Safety
/// `directory` must be open, and `entry` valid for writes.
#[no_mangle]
pub unsafe extern "C" fn pith_directory_next(directory: *mut DIR, entry: *mut Entry) -> i64 {
    away(|| loop {
        set_errno(0);
        // SAFETY: Caller guarantees `directory`.
        let Some(found) = (unsafe { libc::readdir(directory).as_ref() }) else {
            return -1;
        };
        let name = found.d_name.as_ptr();
        // SAFETY: the system ends a name with a zero.
        if matches!(unsafe { std::ffi::CStr::from_ptr(name) }.to_bytes(), b"." | b"..") {
            continue;
        }
        // SAFETY: Caller guarantees `entry`.
        unsafe { (*entry).name = name };
        return i64::from(found.d_type) << 12;
    })
}

/// Look up everything but the name of what `name` is in an open directory, or of the
/// directory itself when it is null. Without `follow`, a link is looked up and not what it
/// leads to. Returns 0, or -1 when that fails.
///
/// # Safety
/// `name` must be null or a valid null-terminated C string, and `entry` valid for writes.
#[no_mangle]
pub unsafe extern "C" fn pith_directory_look_up(
    parent: i64,
    name: *const c_char,
    follow: i64,
    entry: *mut Entry,
) -> i64 {
    let mut found = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let flags = if follow == 0 { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
    // SAFETY: Caller guarantees `name`, and `found` has room for what C writes.
    let status = away(|| unsafe {
        if name.is_null() {
            libc::fstat(start_of(parent), found.as_mut_ptr())
        } else {
            libc::fstatat(start_of(parent), name, found.as_mut_ptr(), flags)
        }
    });
    if status != 0 {
        return -1;
    }
    // SAFETY: C filled in `found`, and Caller guarantees `entry`.
    unsafe {
        let found = found.assume_init();
        (*entry).mode = found.st_mode.into();
        (*entry).size = found.st_size;
        (*entry).links = found.st_nlink as i64;
        (*entry).device = found.st_dev as i64;
        (*entry).inode = found.st_ino as i64;
    }
    0
}

/// Take an entry out of an open directory. One that is a directory has to be empty.
/// Returns 0, or -1 when that fails.
///
/// # Safety
/// `name` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_directory_remove(parent: i64, name: *const c_char, is_directory: i64) -> i64 {
    let flags = if is_directory == 0 { 0 } else { libc::AT_REMOVEDIR };
    // SAFETY: Caller guarantees `name`.
    away(|| unsafe { libc::unlinkat(start_of(parent), name, flags) }).into()
}

#[cfg(test)]
mod tests {
    use super::Entry;
    use std::mem::{offset_of, size_of};

    /// The Pith module has these numbers too, because it can't ask for them.
    #[test]
    fn std_has_the_same_offsets() {
        let source = include_str!("../../../std/runtime/directory.pith");
        let offsets = [
            ("NAME", offset_of!(Entry, name)),
            ("MODE", offset_of!(Entry, mode)),
            ("SIZE", offset_of!(Entry, size)),
            ("LINKS", offset_of!(Entry, links)),
            ("DEVICE", offset_of!(Entry, device)),
            ("INODE", offset_of!(Entry, inode)),
            ("ENTRY_SIZE", size_of::<Entry>()),
        ];
        for (name, offset) in offsets {
            assert!(source.contains(&format!("\n{name} := {offset}\n")), "{name} is {offset}");
        }
    }
}
