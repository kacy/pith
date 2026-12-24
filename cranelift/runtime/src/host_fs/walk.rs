//! Native `openat` + `getdents64` + `statx`/`fstatat` directory traversal,
//! packed binary directory slabs, recursive tree usage with hardlink
//! deduplication, and directory-relative batched file reads.

use super::ops::{
    read_fd_uninit, LIST_DIR_FOLLOW_SYMLINKS, LIST_DIR_SKIP_SYMLINKS, LIST_DIR_WITH_SIZE,
    MAX_BATCH_READ_FILES, MAX_BATCH_TOTAL_BYTES,
};
use super::POOL;
use crate::blocking;
use crate::bytes::pith_bytes_from_vec;
use crate::collections::list::{pith_list_get_value, pith_list_len, pith_list_new, pith_list_push_value_owned, PithList};
use crate::ffi_util::{path_result, with_cstr_bytes, with_cstr_str, Outcome, ResultPair};
use crate::int_hash::IntSet;
use std::ffi::{CStr, CString};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Reusable heap buffer size for `getdents64(2)` (kept off green stacks).
const DENTS_BUF_SIZE: usize = 32 * 1024;

/// Maximum encoded bytes emitted by one `pith_list_dir_slab` call (256 MiB).
const MAX_SLAB_BYTES: usize = 256 * 1024 * 1024;

/// Maximum recursive traversal depth for `pith_fs_tree_usage`.
const MAX_WALK_DEPTH: usize = 128;

/// Per-file byte cap inside `pith_read_dir_files` (matches `pith_read_file_bytes_batch`).
const MAX_BATCH_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Binary slab entry kind markers (`'D'`, `'F'`, `'L'`).
const KIND_DIR: u8 = b'D';
const KIND_FILE: u8 = b'F';
const KIND_LINK: u8 = b'L';

#[derive(Clone, Copy)]
struct StatInfo {
    mode: u32,
    size: u64,
    nlink: u64,
    dev: u64,
    ino: u64,
}

impl StatInfo {
    #[inline(always)]
    fn is_dir(self) -> bool {
        (self.mode & (libc::S_IFMT as u32)) == (libc::S_IFDIR as u32)
    }

    #[inline(always)]
    fn is_file(self) -> bool {
        (self.mode & (libc::S_IFMT as u32)) == (libc::S_IFREG as u32)
    }

    #[inline(always)]
    fn is_symlink(self) -> bool {
        (self.mode & (libc::S_IFMT as u32)) == (libc::S_IFLNK as u32)
    }
}

/// Open the root directory of a walk (follows a symlinked root, omits `O_NOFOLLOW`).
fn open_dir_root(path: &str) -> std::io::Result<OwnedFd> {
    let cpath = CString::new(path).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL byte")
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    loop {
        // SAFETY: `cpath` is a valid NUL-terminated path; `O_CLOEXEC` is set.
        let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
        if fd >= 0 {
            // SAFETY: `fd` is a freshly opened owned file descriptor.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Open a child directory relative to `parent_fd`, refusing symlinks (`O_NOFOLLOW`).
fn open_dir_child(parent_fd: RawFd, name: &CStr) -> std::io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    loop {
        // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
        let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
        if fd >= 0 {
            // SAFETY: `fd` is a freshly opened owned file descriptor.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Open a child regular file candidate relative to `parent_fd` without blocking
/// on FIFOs or following symlinks (`O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC`).
fn open_file_child_nonblocking(parent_fd: RawFd, name: &CStr) -> std::io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    loop {
        // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
        let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
        if fd >= 0 {
            // SAFETY: `fd` is a freshly opened owned file descriptor.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn stat_at_fstatat(dirfd: RawFd, name: &CStr, follow: bool) -> std::io::Result<StatInfo> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: `dirfd` is a valid directory fd, `name` is NUL-terminated, and
    // `st.as_mut_ptr()` points to writable `libc::stat` storage.
    let rc = unsafe { libc::fstatat(dirfd, name.as_ptr(), st.as_mut_ptr(), flags) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    Ok(StatInfo {
        mode: st.st_mode as u32,
        size: st.st_size.max(0) as u64,
        nlink: st.st_nlink as u64,
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
    })
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
static STATX_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn stat_at(dirfd: RawFd, name: &CStr, follow: bool) -> std::io::Result<StatInfo> {
    if !STATX_UNAVAILABLE.load(std::sync::atomic::Ordering::Relaxed) {
        let mut stx = std::mem::MaybeUninit::<libc::statx>::zeroed();
        let flags = if follow {
            libc::AT_STATX_DONT_SYNC
        } else {
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_DONT_SYNC
        };
        let mask = libc::STATX_TYPE | libc::STATX_SIZE | libc::STATX_NLINK | libc::STATX_INO;
        // SAFETY: `dirfd` is a valid directory fd, `name` is NUL-terminated, and
        // `stx.as_mut_ptr()` points to writable `libc::statx` storage.
        let rc = unsafe { libc::statx(dirfd, name.as_ptr(), flags, mask, stx.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: `statx` succeeded and initialized `stx`.
            let stx = unsafe { stx.assume_init() };
            let dev = ((stx.stx_dev_major as u64) << 32) | (stx.stx_dev_minor as u64);
            return Ok(StatInfo {
                mode: stx.stx_mode as u32,
                size: stx.stx_size,
                nlink: stx.stx_nlink as u64,
                dev,
                ino: stx.stx_ino,
            });
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error();
        if raw == Some(libc::ENOSYS) || raw == Some(libc::EPERM) {
            STATX_UNAVAILABLE.store(true, std::sync::atomic::Ordering::Relaxed);
        } else {
            return Err(err);
        }
    }
    stat_at_fstatat(dirfd, name, follow)
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn stat_at(dirfd: RawFd, name: &CStr, follow: bool) -> std::io::Result<StatInfo> {
    stat_at_fstatat(dirfd, name, follow)
}

#[inline(always)]
fn stat_at_nofollow(dirfd: RawFd, name: &CStr) -> std::io::Result<StatInfo> {
    stat_at(dirfd, name, false)
}

#[inline(always)]
fn stat_at_follow(dirfd: RawFd, name: &CStr) -> std::io::Result<StatInfo> {
    stat_at(dirfd, name, true)
}

struct DentsBufGuard(Vec<u8>);

impl DentsBufGuard {
    fn acquire() -> std::io::Result<Self> {
        let mut buf = crate::runtime_core::pool::dents_buf_take();
        if buf.capacity() < DENTS_BUF_SIZE {
            buf.clear();
            buf.try_reserve_exact(DENTS_BUF_SIZE).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::OutOfMemory,
                    "directory buffer allocation failed",
                )
            })?;
        }
        Ok(Self(buf))
    }
}

impl Drop for DentsBufGuard {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.0);
        crate::runtime_core::pool::dents_buf_return(buf);
    }
}

/// Iterate every directory entry in `dirfd` (excluding `.` and `..`), invoking
/// `f(d_type, name_bytes, name_cstr)`. Returning `Ok(false)` from `f` stops
/// iteration early.
#[cfg(target_os = "linux")]
fn for_each_dirent<F>(dirfd: RawFd, dents_buf: &mut Vec<u8>, mut f: F) -> std::io::Result<()>
where
    F: FnMut(u8, &[u8], &CStr) -> std::io::Result<bool>,
{
    // Linux `struct linux_dirent64` layout:
    //   0..8   d_ino (u64)
    //   8..16  d_off (i64)
    //  16..18  d_reclen (u16)
    //  18      d_type (u8)
    //  19..    d_name (NUL-terminated bytes)
    const HEADER_LEN: usize = 19;

    let cap = dents_buf.capacity();
    loop {
        dents_buf.clear();
        // SAFETY: `dirfd` is a valid open directory fd and `dents_buf` has
        // `cap` writable bytes starting at `as_mut_ptr()`. `SYS_getdents64`
        // initializes `0..nread` bytes without requiring prior zero-fill.
        let nread = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                dirfd,
                dents_buf.as_mut_ptr() as *mut libc::c_void,
                cap,
            )
        };
        if nread == 0 {
            return Ok(());
        }
        if nread < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let nread = (nread as usize).min(cap);
        // SAFETY: `SYS_getdents64` initialized exactly `nread <= cap` bytes.
        unsafe { dents_buf.set_len(nread) };
        let mut pos = 0usize;
        while pos + HEADER_LEN <= nread {
            let reclen = u16::from_ne_bytes([dents_buf[pos + 16], dents_buf[pos + 17]]) as usize;
            if reclen < HEADER_LEN || pos + reclen > nread {
                break;
            }
            let d_type = dents_buf[pos + 18];
            let name_region = &dents_buf[pos + HEADER_LEN..pos + reclen];
            if let Some(nul_pos) = name_region.iter().position(|&b| b == 0) {
                let name_bytes = &name_region[..nul_pos];
                if !name_bytes.is_empty() && name_bytes != b"." && name_bytes != b".." {
                    // SAFETY: `nul_pos` is the index of the first NUL byte in
                    // `name_region`, so `&name_region[..=nul_pos]` has no interior
                    // NULs and ends with NUL.
                    let name_cstr = unsafe {
                        CStr::from_bytes_with_nul_unchecked(&name_region[..=nul_pos])
                    };
                    if !f(d_type, name_bytes, name_cstr)? {
                        return Ok(());
                    }
                }
            }
            pos += reclen;
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
struct DirGuard(*mut libc::DIR);

#[cfg(all(unix, not(target_os = "linux")))]
impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned `DIR*` obtained from `fdopendir`.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn for_each_dirent<F>(dirfd: RawFd, _dents_buf: &mut Vec<u8>, mut f: F) -> std::io::Result<()>
where
    F: FnMut(u8, &[u8], &CStr) -> std::io::Result<bool>,
{
    // Duplicate `dirfd` with `FD_CLOEXEC` because `fdopendir` takes ownership
    // of the descriptor and `closedir` closes it while the caller retains `dirfd`.
    // SAFETY: `dirfd` is a live directory fd.
    let dup_fd = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `dup_fd` is a valid owned directory fd transferred to `fdopendir`.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup_fd` is still owned here.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(err);
    }
    let _guard = DirGuard(dirp);
    loop {
        // SAFETY: `dirp` is a valid open `DIR*` stream owned by `_guard`.
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            return Ok(());
        }
        // SAFETY: `ent` is non-null and valid until the next `readdir`/`closedir`.
        let (d_type, name_cstr) = unsafe {
            let d_type = (*ent).d_type;
            let name_cstr = CStr::from_ptr((*ent).d_name.as_ptr());
            (d_type, name_cstr)
        };
        let name_bytes = name_cstr.to_bytes();
        if name_bytes.is_empty() || name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        if !f(d_type, name_bytes, name_cstr)? {
            return Ok(());
        }
    }
}

fn push_slab_record(
    slab: &mut Vec<u8>,
    kind: u8,
    name_bytes: &[u8],
    size: Option<u64>,
) -> std::io::Result<()> {
    let utf8 = String::from_utf8_lossy(name_bytes);
    let utf8_bytes = utf8.as_bytes();
    let Ok(name_len) = u16::try_from(utf8_bytes.len()) else {
        return Ok(());
    };
    let header_len = if size.is_some() { 11 } else { 3 };
    let rec_len = header_len + utf8_bytes.len();
    if slab.len().saturating_add(rec_len) > MAX_SLAB_BYTES {
        return Err(std::io::Error::other("directory listing exceeds size limit"));
    }
    let reserve_hint = if slab.is_empty() { rec_len.max(512) } else { rec_len };
    slab.try_reserve(reserve_hint).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "directory listing allocation failed",
        )
    })?;
    slab.push(kind);
    slab.extend_from_slice(&name_len.to_le_bytes());
    if let Some(sz) = size {
        slab.extend_from_slice(&sz.to_le_bytes());
    }
    slab.extend_from_slice(utf8_bytes);
    Ok(())
}

fn list_dir_slab_at(path: &str, flags: i64) -> std::io::Result<Vec<u8>> {
    let with_size = (flags & LIST_DIR_WITH_SIZE) != 0;
    let follow_symlinks = (flags & LIST_DIR_FOLLOW_SYMLINKS) != 0;
    let skip_symlinks = (flags & LIST_DIR_SKIP_SYMLINKS) != 0;

    let dirfd = open_dir_root(path)?;
    let mut dents_buf = DentsBufGuard::acquire()?;
    let mut slab = Vec::new();
    let raw_fd = dirfd.as_raw_fd();

    for_each_dirent(raw_fd, &mut dents_buf.0, |d_type, name_bytes, name_cstr| {
        match d_type {
            libc::DT_DIR => {
                push_slab_record(&mut slab, KIND_DIR, name_bytes, with_size.then_some(0))?;
            }
            libc::DT_REG => {
                let sz = if with_size {
                    Some(stat_at_nofollow(raw_fd, name_cstr).map_or(0, |st| st.size))
                } else {
                    None
                };
                push_slab_record(&mut slab, KIND_FILE, name_bytes, sz)?;
            }
            libc::DT_LNK => {
                if skip_symlinks {
                    return Ok(true);
                }
                if !follow_symlinks {
                    let sz = if with_size {
                        Some(stat_at_nofollow(raw_fd, name_cstr).map_or(0, |st| st.size))
                    } else {
                        None
                    };
                    push_slab_record(&mut slab, KIND_LINK, name_bytes, sz)?;
                } else if let Ok(st) = stat_at_follow(raw_fd, name_cstr) {
                    if st.is_dir() {
                        push_slab_record(&mut slab, KIND_DIR, name_bytes, with_size.then_some(0))?;
                    } else if st.is_file() {
                        push_slab_record(
                            &mut slab,
                            KIND_FILE,
                            name_bytes,
                            with_size.then_some(st.size),
                        )?;
                    }
                }
            }
            libc::DT_UNKNOWN => {
                let Ok(st) = stat_at_nofollow(raw_fd, name_cstr) else {
                    return Ok(true);
                };
                if st.is_dir() {
                    push_slab_record(&mut slab, KIND_DIR, name_bytes, with_size.then_some(0))?;
                } else if st.is_file() {
                    push_slab_record(
                        &mut slab,
                        KIND_FILE,
                        name_bytes,
                        with_size.then_some(st.size),
                    )?;
                } else if st.is_symlink() {
                    if skip_symlinks {
                        return Ok(true);
                    }
                    if !follow_symlinks {
                        push_slab_record(
                            &mut slab,
                            KIND_LINK,
                            name_bytes,
                            with_size.then_some(st.size),
                        )?;
                    } else if let Ok(target) = stat_at_follow(raw_fd, name_cstr) {
                        if target.is_dir() {
                            push_slab_record(
                                &mut slab,
                                KIND_DIR,
                                name_bytes,
                                with_size.then_some(0),
                            )?;
                        } else if target.is_file() {
                            push_slab_record(
                                &mut slab,
                                KIND_FILE,
                                name_bytes,
                                with_size.then_some(target.size),
                            )?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    })?;

    Ok(slab)
}

/// Packed binary directory listing via `open` + `getdents64` + `statx`/`fstatat`.
///
/// Record layout:
/// - Without size (`flags & 1 == 0`): `[kind: u8 ('D'/'F'/'L')] [name_len: u16 LE] [name_utf8]`
/// - With size (`flags & 1 != 0`):    `[kind: u8] [name_len: u16 LE] [size: u64 LE] [name_utf8]`
///
/// Returns `ResultPair`: `Ok(Bytes)` on success (empty `Bytes` for an empty
/// directory), or `Err(cstr)` on invalid path or OS error.
#[no_mangle]
pub unsafe extern "C" fn pith_list_dir_slab(path: *const i8, flags: i64) -> ResultPair {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result("list_dir_slab", path, |path| {
            let owned = path.to_owned();
            blocking::run(&POOL, move || Outcome::from(list_dir_slab_at(&owned, flags)))
                .0
                .map(pith_bytes_from_vec)
        })
    }
}

#[inline(always)]
fn checked_add_u64_to_i64(total: i64, size: u64) -> Option<i64> {
    let sz = i64::try_from(size).ok()?;
    total.checked_add(sz)
}

fn walk_tree_usage(
    dirfd: &OwnedFd,
    depth: usize,
    max_depth: usize,
    dents_buf: &mut Vec<u8>,
    seen: &mut IntSet<(u64, u64)>,
) -> std::io::Result<Option<i64>> {
    let raw_fd = dirfd.as_raw_fd();
    let mut total: i64 = 0;
    let mut overflow = false;
    let mut child_dirs: Vec<CString> = Vec::new();
    let can_descend = depth < max_depth;

    for_each_dirent(raw_fd, dents_buf, |d_type, _name_bytes, name_cstr| {
        match d_type {
            libc::DT_DIR => {
                if can_descend {
                    child_dirs.push(name_cstr.to_owned());
                }
            }
            libc::DT_REG => {
                if let Ok(st) = stat_at_nofollow(raw_fd, name_cstr) {
                    if st.nlink > 1 && !seen.insert((st.dev, st.ino)) {
                        return Ok(true);
                    }
                    match checked_add_u64_to_i64(total, st.size) {
                        Some(next) => total = next,
                        None => {
                            overflow = true;
                            return Ok(false);
                        }
                    }
                }
            }
            libc::DT_LNK => {
                if let Ok(st) = stat_at_nofollow(raw_fd, name_cstr) {
                    match checked_add_u64_to_i64(total, st.size) {
                        Some(next) => total = next,
                        None => {
                            overflow = true;
                            return Ok(false);
                        }
                    }
                }
            }
            libc::DT_UNKNOWN => {
                if let Ok(st) = stat_at_nofollow(raw_fd, name_cstr) {
                    if st.is_dir() {
                        if can_descend {
                            child_dirs.push(name_cstr.to_owned());
                        }
                    } else if st.is_file() {
                        if st.nlink > 1 && !seen.insert((st.dev, st.ino)) {
                            return Ok(true);
                        }
                        match checked_add_u64_to_i64(total, st.size) {
                            Some(next) => total = next,
                            None => {
                                overflow = true;
                                return Ok(false);
                            }
                        }
                    } else if st.is_symlink() {
                        match checked_add_u64_to_i64(total, st.size) {
                            Some(next) => total = next,
                            None => {
                                overflow = true;
                                return Ok(false);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    })?;

    if overflow {
        return Ok(None);
    }

    for child_name in child_dirs {
        let Ok(child_fd) = open_dir_child(raw_fd, &child_name) else {
            // Skip unreadable, vanished, or symlink-raced subdirectories without
            // aborting the root walk.
            continue;
        };
        let Ok(sub_opt) = walk_tree_usage(&child_fd, depth + 1, max_depth, dents_buf, seen) else {
            continue;
        };
        let Some(sub_total) = sub_opt else {
            return Ok(None);
        };
        let Some(next) = total.checked_add(sub_total) else {
            return Ok(None);
        };
        total = next;
    }

    Ok(Some(total))
}

fn tree_usage_at(path: &str, max_depth: usize) -> std::io::Result<i64> {
    let root_fd = open_dir_root(path)?;
    let mut dents_buf = DentsBufGuard::acquire()?;
    let mut seen: IntSet<(u64, u64)> = IntSet::default();
    match walk_tree_usage(&root_fd, 0, max_depth, &mut dents_buf.0, &mut seen)? {
        Some(total) => Ok(total),
        None => Ok(-1),
    }
}

/// Recursively sum apparent byte sizes under `path` up to `max_depth` (clamped
/// to `0..=128`), deduplicating hardlinked regular files (`nlink > 1`) by
/// `(dev, ino)` and avoiding path concatenation via `openat` + `getdents64` +
/// `statx`/`fstatat`.
///
/// Returns `Ok(-1)` when the cumulative byte total overflows signed 64-bit `Int`,
/// or `Err(cstr)` if the root directory cannot be opened or read.
#[no_mangle]
pub unsafe extern "C" fn pith_fs_tree_usage(path: *const i8, max_depth: i64) -> ResultPair {
    let clamped_depth = max_depth.clamp(0, MAX_WALK_DEPTH as i64) as usize;
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result("fs_tree_usage", path, |path| {
            let owned = path.to_owned();
            blocking::run(&POOL, move || {
                Outcome::from(tree_usage_at(&owned, clamped_depth))
            })
            .0
        })
    }
}

fn read_dir_files_at(dir_path: &str, names: Vec<Option<CString>>) -> Vec<Vec<u8>> {
    let count = names.len();
    let Ok(dirfd) = open_dir_root(dir_path) else {
        return vec![Vec::new(); count];
    };
    let raw_dir = dirfd.as_raw_fd();
    let mut budget = MAX_BATCH_TOTAL_BYTES;
    let mut out = Vec::with_capacity(count);

    for opt_name in names {
        let Some(cname) = opt_name else {
            out.push(Vec::new());
            continue;
        };
        let Ok(file_fd) = open_file_child_nonblocking(raw_dir, &cname) else {
            out.push(Vec::new());
            continue;
        };
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `file_fd` is a live open fd and `st.as_mut_ptr()` is writable.
        let rc = unsafe { libc::fstat(file_fd.as_raw_fd(), st.as_mut_ptr()) };
        if rc != 0 {
            out.push(Vec::new());
            continue;
        }
        // SAFETY: `fstat` returned 0 and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode as u32 & libc::S_IFMT as u32) != (libc::S_IFREG as u32) {
            out.push(Vec::new());
            continue;
        }
        let Ok(size) = usize::try_from(st.st_size.max(0) as u64) else {
            out.push(Vec::new());
            continue;
        };
        let cap = budget.min(MAX_BATCH_FILE_BYTES);
        if size == 0 || size > cap {
            out.push(Vec::new());
            continue;
        }
        let data = read_fd_uninit(file_fd.as_raw_fd(), size, None).unwrap_or_default();
        budget = budget.saturating_sub(data.len());
        out.push(data);
    }
    out
}

/// Read a batch of single-component filenames inside `dir_path` using one
/// `open(dir_path)` + `openat(dirfd, name, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC)`
/// per file.
///
/// Names that are empty, `.`, `..`, contain `/` or `\0`, are symlinks, non-regular
/// files, unreadable, or exceed per-file (64 MiB) / batch (256 MiB) caps yield
/// an empty `Bytes` at their positional index.
///
/// # Safety
/// `dir_path` must be null or a valid C string; `names` must be a valid
/// `List[String]` handle or 0.
#[no_mangle]
pub unsafe extern "C" fn pith_read_dir_files(dir_path: *const i8, names: i64) -> i64 {
    let list_in = PithList {
        ptr: names as *mut (),
    };
    let raw_len = pith_list_len(list_in);
    let count = raw_len.max(0).min(MAX_BATCH_READ_FILES as i64) as usize;
    // SAFETY: Caller guarantees `dir_path` is null or a valid null-terminated C string.
    let dir_owned = unsafe { with_cstr_str(dir_path, str::to_owned) };

    let results = if let Some(dir_str) = dir_owned {
        let mut owned_names: Vec<Option<CString>> = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: `i < count <= raw_len` on a validated list handle.
            let elem = unsafe { pith_list_get_value(list_in, i as i64) } as *const i8;
            // SAFETY: `elem` is null or a valid C string owned by `list_in`.
            let valid = unsafe {
                with_cstr_bytes(elem, |bytes| {
                    if bytes.is_empty()
                        || bytes == b"."
                        || bytes == b".."
                        || bytes.contains(&b'/')
                        || bytes.contains(&0)
                    {
                        return None;
                    }
                    CString::new(bytes).ok()
                })
            }
            .flatten();
            owned_names.push(valid);
        }
        blocking::run(&POOL, move || read_dir_files_at(&dir_str, owned_names))
    } else {
        vec![Vec::new(); count]
    };

    // SAFETY: Allocates a fresh Bytes-tagged list (elem_size = 8, tag = 5).
    let out = unsafe { pith_list_new(8, 5) };
    for data in results {
        let handle = pith_bytes_from_vec(data);
        // SAFETY: `out` is a live Bytes-tagged list and `handle` transfers one owned count.
        unsafe { pith_list_push_value_owned(out, handle) };
    }
    out.ptr as i64
}
