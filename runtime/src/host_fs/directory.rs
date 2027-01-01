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

const SLAB_WITH_SIZE: i64 = 1;
const SLAB_FOLLOW_LINKS: i64 = 2;
const SLAB_SKIP_LINKS: i64 = 4;
const SLAB_WITH_FILE_ID: i64 = 8;
const SLAB_MAX_BYTES: usize = 268_435_456;
/// Sentinel errno distinguishing slab size-limit overflow from OS errors.
/// `EFBIG` is 27 on both Linux and macOS and is never returned by directory reads.
const SLAB_LIMIT_ERRNO: i32 = libc::EFBIG;
const _: () = assert!(libc::EFBIG == 27);

struct OwnedRawFd(c_int);

impl Drop for OwnedRawFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is a uniquely owned open file descriptor.
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(any(not(target_os = "linux"), test))]
struct OwnedDir(*mut DIR);

#[cfg(any(not(target_os = "linux"), test))]
impl Drop for OwnedDir {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a uniquely owned open `DIR` stream.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

/// Append one directory entry to `slab` in the packed `dir_slab` binary format.
///
/// # Safety
/// `dir_fd` must be an open directory descriptor, and `name_ptr` must be a
/// NUL-terminated C string matching `name_bytes`.
#[inline]
unsafe fn append_slab_entry(
    dir_fd: c_int,
    name_ptr: *const c_char,
    name_bytes: &[u8],
    d_type: u8,
    flags: i64,
    slab: &mut Vec<u8>,
) -> Result<(), i32> {
    let with_size = (flags & SLAB_WITH_SIZE) != 0;
    let follow = (flags & SLAB_FOLLOW_LINKS) != 0;
    let skip = (flags & SLAB_SKIP_LINKS) != 0;
    let with_id = with_size && (flags & SLAB_WITH_FILE_ID) != 0;

    let mut kind: libc::mode_t = match d_type {
        libc::DT_DIR => libc::S_IFDIR,
        libc::DT_REG => libc::S_IFREG,
        libc::DT_LNK => libc::S_IFLNK,
        libc::DT_UNKNOWN => 0,
        _ => return Ok(()),
    };

    if kind == libc::S_IFLNK && skip {
        return Ok(());
    }

    let mut is_known = false;
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    if kind == 0 || (with_size && (kind == libc::S_IFREG || (kind == libc::S_IFLNK && !follow))) {
        // SAFETY: `dir_fd` is open and `name_ptr` is NUL-terminated.
        is_known = unsafe {
            libc::fstatat(dir_fd, name_ptr, st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
        } == 0;
        if kind == 0 && is_known {
            // SAFETY: `fstatat` succeeded and initialized `st`.
            kind = unsafe { st.assume_init_ref().st_mode } & libc::S_IFMT;
        }
    }
    if kind == libc::S_IFLNK && (skip || follow) {
        // SAFETY: `dir_fd` is open and `name_ptr` is NUL-terminated.
        is_known = !skip && unsafe { libc::fstatat(dir_fd, name_ptr, st.as_mut_ptr(), 0) } == 0;
        kind = if is_known {
            // SAFETY: `fstatat` succeeded and initialized `st`.
            unsafe { st.assume_init_ref().st_mode & libc::S_IFMT }
        } else {
            0
        };
    }

    let mut mark: u8 = match kind {
        libc::S_IFDIR => b'D',
        libc::S_IFREG => b'F',
        libc::S_IFLNK => b'L',
        _ => return Ok(()),
    };

    let mut size: i64 = 0;
    let mut dev: i64 = 0;
    let mut ino: i64 = 0;
    if with_size {
        let has_size = is_known && kind != libc::S_IFDIR;
        if has_size {
            // SAFETY: `is_known` guarantees `fstatat` initialized `st`.
            let stat_ref = unsafe { st.assume_init_ref() };
            size = stat_ref.st_size as i64;
            if with_id && stat_ref.st_nlink > 1 {
                mark = b'H';
                dev = stat_ref.st_dev as i64;
                ino = stat_ref.st_ino as i64;
            }
        }
    }

    // Fast path: ASCII names (and valid UTF-8 names) copy verbatim without
    // allocating; only invalid UTF-8 sequences go through lossy replacement.
    let lossy_owned;
    let out_name: &[u8] = if name_bytes.is_ascii() || std::str::from_utf8(name_bytes).is_ok() {
        name_bytes
    } else {
        lossy_owned = String::from_utf8_lossy(name_bytes);
        lossy_owned.as_bytes()
    };

    let Ok(name_len_u16) = u16::try_from(out_name.len()) else {
        return Err(SLAB_LIMIT_ERRNO);
    };
    let extra = if with_size {
        if mark == b'H' {
            24
        } else {
            8
        }
    } else {
        0
    };
    let rec_len = 3 + extra + out_name.len();
    if slab.len().saturating_add(rec_len) > SLAB_MAX_BYTES {
        return Err(SLAB_LIMIT_ERRNO);
    }

    slab.reserve(rec_len);
    slab.push(mark);
    slab.extend_from_slice(&name_len_u16.to_le_bytes());
    if with_size {
        slab.extend_from_slice(&size.to_le_bytes());
        if mark == b'H' {
            slab.extend_from_slice(&dev.to_le_bytes());
            slab.extend_from_slice(&ino.to_le_bytes());
        }
    }
    slab.extend_from_slice(out_name);
    Ok(())
}

/// Open a directory descriptor directly with `openat`, retrying on `EINTR`.
unsafe fn open_dir_fd(path: *const c_char) -> Result<OwnedRawFd, i32> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    loop {
        // SAFETY: Caller guarantees `path` is a valid NUL-terminated C string.
        let fd = unsafe { libc::openat(libc::AT_FDCWD, path, flags) };
        if fd >= 0 {
            return Ok(OwnedRawFd(fd));
        }
        let code = errno();
        if code != libc::EINTR {
            return Err(code);
        }
    }
}

/// Native Linux `getdents64(2)` directory slab filler: avoids `fdopendir`'s
/// 32 KiB `malloc`/`free`, `readdir` overhead, and per-entry FFI transitions.
#[cfg(target_os = "linux")]
unsafe fn read_slab_path_linux(
    path: *const c_char,
    flags: i64,
    slab: &mut Vec<u8>,
) -> Result<(), i32> {
    // Linux kernel ABI `struct linux_dirent64` layout (identical on x86_64 and aarch64):
    //   0..8:  d_ino (u64)
    //   8..16: d_off (i64)
    //  16..18: d_reclen (u16)
    //  18:     d_type (u8)
    //  19..:   d_name (NUL-terminated)
    const BUF_SIZE: usize = 32 * 1024;
    const RECLEN_OFF: usize = 16;
    const DTYPE_OFF: usize = 18;
    const NAME_OFF: usize = 19;

    // SAFETY: Caller guarantees `path`.
    let dir = unsafe { open_dir_fd(path) }?;
    let mut raw_buf = [std::mem::MaybeUninit::<u8>::uninit(); BUF_SIZE];
    let buf_ptr = raw_buf.as_mut_ptr().cast::<u8>();
    let mut reserved_once = false;

    loop {
        // SAFETY: `dir.0` is an open directory fd; `buf_ptr` has `BUF_SIZE` writable bytes.
        let nread = unsafe { libc::syscall(libc::SYS_getdents64, dir.0, buf_ptr, BUF_SIZE) };
        if nread < 0 {
            let code = errno();
            if code == libc::EINTR {
                continue;
            }
            return Err(code);
        }
        if nread == 0 {
            return Ok(());
        }
        let nread = nread as usize;
        if !reserved_once {
            let want = if (flags & SLAB_WITH_SIZE) != 0 {
                nread
            } else {
                (nread / 2).max(256)
            };
            if slab.capacity() < want {
                slab.reserve(want - slab.len());
            }
            reserved_once = true;
        }
        // SAFETY: Kernel initialized `nread` bytes at `buf_ptr`.
        let buf = unsafe { std::slice::from_raw_parts(buf_ptr, nread) };
        let mut pos = 0usize;
        while pos + NAME_OFF <= nread {
            let reclen =
                u16::from_ne_bytes([buf[pos + RECLEN_OFF], buf[pos + RECLEN_OFF + 1]]) as usize;
            if reclen < NAME_OFF || pos + reclen > nread {
                break;
            }
            let d_type = buf[pos + DTYPE_OFF];
            let name_field = &buf[pos + NAME_OFF..pos + reclen];
            pos += reclen;

            // SAFETY: `name_field` is a valid byte slice inside `buf`.
            let nul_ptr = unsafe { libc::memchr(name_field.as_ptr().cast(), 0, name_field.len()) };
            if nul_ptr.is_null() {
                continue;
            }
            let name_len = (nul_ptr as usize) - (name_field.as_ptr() as usize);
            let name_bytes = &name_field[..name_len];
            if name_len == 0
                || (name_bytes[0] == b'.'
                    && (name_len == 1 || (name_len == 2 && name_bytes[1] == b'.')))
            {
                continue;
            }
            let name_ptr = name_field.as_ptr().cast::<c_char>();
            // SAFETY: `dir.0` is open and `name_ptr` is NUL-terminated at `name_len`.
            unsafe {
                append_slab_entry(dir.0, name_ptr, name_bytes, d_type, flags, slab)?;
            }
        }
    }
}

/// POSIX fallback directory slab filler for macOS and other non-Linux Unix targets.
#[cfg(any(not(target_os = "linux"), test))]
unsafe fn read_slab_path_posix(
    path: *const c_char,
    flags: i64,
    slab: &mut Vec<u8>,
) -> Result<(), i32> {
    // SAFETY: Caller guarantees `path`.
    let dir_fd = unsafe { open_dir_fd(path) }?;
    let raw_fd = dir_fd.0;
    // SAFETY: `raw_fd` is an open directory fd; on success `fdopendir` takes ownership.
    let stream = unsafe { libc::fdopendir(raw_fd) };
    if stream.is_null() {
        return Err(errno());
    }
    // `stream` now owns `raw_fd`; prevent double-close when `dir_fd` drops.
    let mut dir_fd = dir_fd;
    dir_fd.0 = -1;
    let _stream = OwnedDir(stream);

    loop {
        set_errno(0);
        // SAFETY: `stream` is an open `DIR` stream.
        let Some(entry) = (unsafe { libc::readdir(stream).as_ref() }) else {
            let code = errno();
            if code != 0 {
                return Err(code);
            }
            return Ok(());
        };
        let name_ptr = entry.d_name.as_ptr();
        // SAFETY: POSIX `readdir` always NUL-terminates `d_name`.
        let name_bytes = unsafe { std::ffi::CStr::from_ptr(name_ptr) }.to_bytes();
        if name_bytes.is_empty()
            || (name_bytes[0] == b'.'
                && (name_bytes.len() == 1 || (name_bytes.len() == 2 && name_bytes[1] == b'.')))
        {
            continue;
        }
        // SAFETY: `raw_fd` stays open while `_stream` lives and `name_ptr` is NUL-terminated.
        unsafe {
            append_slab_entry(raw_fd, name_ptr, name_bytes, entry.d_type, flags, slab)?;
        }
    }
}

#[inline]
unsafe fn read_slab_path(path: *const c_char, flags: i64, slab: &mut Vec<u8>) -> Result<(), i32> {
    #[cfg(target_os = "linux")]
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        read_slab_path_linux(path, flags, slab)
    }
    #[cfg(not(target_os = "linux"))]
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        read_slab_path_posix(path, flags, slab)
    }
}

enum SlabResult {
    Built(i64),
    Vec(Vec<u8>),
    Err(i32),
}

impl Default for SlabResult {
    fn default() -> Self {
        SlabResult::Err(libc::EIO)
    }
}

/// Read an entire directory into a packed binary `Bytes` slab in one native call.
///
/// On success sets `errno` to `0` and returns the owned `Bytes` handle.
/// On failure sets `errno` to the OS error code (or `EFBIG` if the slab exceeds
/// `SLAB_MAX_BYTES`) and returns an empty `Bytes` handle.
///
/// # Safety
/// `path` must be null or a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_directory_read_slab(path: *const c_char, flags: i64) -> i64 {
    if path.is_null() {
        let empty = crate::bytes::pith_bytes_from_slice(&[]);
        set_errno(libc::EINVAL);
        return empty;
    }
    let result = crate::concurrency::c_call::run_borrowed(
        || {
            match crate::bytes::pith_bytes_build_with(|slab| {
                // SAFETY: `path` is valid on this thread for the duration of the inline call.
                unsafe { read_slab_path(path, flags, slab) }
            }) {
                Ok(handle) => SlabResult::Built(handle),
                Err(code) => SlabResult::Err(code),
            }
        },
        || {
            // SAFETY: `path` is a valid NUL-terminated C string on the calling thread.
            let owned = unsafe { std::ffi::CStr::from_ptr(path) }.to_owned();
            move || {
                let mut slab = Vec::new();
                // SAFETY: `owned` is a valid NUL-terminated `CString`.
                match unsafe { read_slab_path(owned.as_ptr(), flags, &mut slab) } {
                    Ok(()) => SlabResult::Vec(slab),
                    Err(code) => SlabResult::Err(code),
                }
            }
        },
    );
    match result {
        SlabResult::Built(handle) => {
            set_errno(0);
            handle
        }
        SlabResult::Vec(vec) => {
            let handle = if vec.is_empty() {
                crate::bytes::pith_bytes_from_slice(&[])
            } else {
                crate::bytes::pith_bytes_from_vec(vec)
            };
            set_errno(0);
            handle
        }
        SlabResult::Err(code) => {
            let empty = crate::bytes::pith_bytes_from_slice(&[]);
            set_errno(code);
            empty
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::ffi::CString;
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

    fn decode_slab_entries(slab: &[u8], with_size: bool) -> BTreeSet<(u8, String, i64, bool)> {
        let mut out = BTreeSet::new();
        let mut pos = 0usize;
        while pos + 3 <= slab.len() {
            let mark = slab[pos];
            let nlen = u16::from_le_bytes([slab[pos + 1], slab[pos + 2]]) as usize;
            pos += 3;
            let mut size = 0i64;
            let mut has_id = false;
            if with_size {
                size = i64::from_le_bytes(slab[pos..pos + 8].try_into().unwrap());
                pos += 8;
                if mark == b'H' {
                    has_id = true;
                    pos += 16;
                }
            }
            let name = String::from_utf8(slab[pos..pos + nlen].to_vec()).unwrap();
            pos += nlen;
            out.insert((mark, name, size, has_id));
        }
        assert_eq!(pos, slab.len());
        out
    }

    #[test]
    fn read_slab_linux_and_posix_match_across_flags_and_errors() {
        let dir = std::env::temp_dir().join(format!("pith-dir-slab-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("alpha.txt"), b"hello").unwrap();
        std::fs::write(dir.join("hard1.txt"), b"0123456789").unwrap();
        std::fs::hard_link(dir.join("hard1.txt"), dir.join("hard2.txt")).unwrap();
        std::os::unix::fs::symlink(dir.join("alpha.txt"), dir.join("link_file")).unwrap();
        std::os::unix::fs::symlink(dir.join("sub"), dir.join("link_dir")).unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), dir.join("dangling")).unwrap();

        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        for flags in [
            0,
            SLAB_SKIP_LINKS,
            SLAB_FOLLOW_LINKS,
            SLAB_WITH_SIZE,
            SLAB_WITH_SIZE | SLAB_FOLLOW_LINKS,
            SLAB_WITH_SIZE | SLAB_WITH_FILE_ID,
            SLAB_WITH_FILE_ID,
        ] {
            let with_size = (flags & SLAB_WITH_SIZE) != 0;
            let mut posix_slab = Vec::new();
            unsafe { read_slab_path_posix(c_dir.as_ptr(), flags, &mut posix_slab) }.unwrap();

            let handle = unsafe { pith_directory_read_slab(c_dir.as_ptr(), flags) };
            assert_eq!(errno(), 0);
            let native_slab = unsafe {
                crate::bytes::with_bytes(handle, |b| b.to_vec()).unwrap()
            };
            unsafe { crate::bytes::pith_bytes_release(handle) };

            assert_eq!(
                decode_slab_entries(&native_slab, with_size),
                decode_slab_entries(&posix_slab, with_size),
                "linux and posix slabs differed for flags={flags}"
            );
        }

        // Error cases: ENOENT and ENOTDIR.
        let missing = CString::new(dir.join("nope").to_str().unwrap()).unwrap();
        let h_missing = unsafe { pith_directory_read_slab(missing.as_ptr(), 0) };
        assert_eq!(errno(), libc::ENOENT);
        unsafe { crate::bytes::pith_bytes_release(h_missing) };

        let not_dir = CString::new(dir.join("alpha.txt").to_str().unwrap()).unwrap();
        let h_not_dir = unsafe { pith_directory_read_slab(not_dir.as_ptr(), 0) };
        assert_eq!(errno(), libc::ENOTDIR);
        unsafe { crate::bytes::pith_bytes_release(h_not_dir) };

        let _ = std::fs::remove_dir_all(&dir);
    }
}
