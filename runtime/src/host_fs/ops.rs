//! Path, metadata, directory, and whole-file operations.

use super::{POOL, TREE_POOL};
use crate::blocking;
use crate::bytes::{pith_bytes_from_slice, pith_bytes_from_vec, with_bytes};
use crate::collections::list::{pith_list_new, pith_list_push_value_owned};
use crate::ffi_util::{path_result, with_cstr_str, with_cstr_str2, Outcome, ResultPair};

fn dir_exists_at(path_str: &str) -> bool {
    std::fs::metadata(path_str).is_ok_and(|meta| meta.is_dir())
}

fn file_size_at(path_str: &str) -> i64 {
    std::fs::metadata(path_str).map_or(-1, |meta| meta.len() as i64)
}

fn file_mtime_at(path_str: &str) -> i64 {
    let Ok(modified) = std::fs::metadata(path_str).and_then(|meta| meta.modified()) else {
        return -1;
    };
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_nanos()).unwrap_or(i64::MAX),
        Err(_) => -1,
    }
}

/// Check if a file exists
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_file_exists(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    i64::from(unsafe { with_cstr_str(path, |s| std::path::Path::new(s).exists()) }.unwrap_or(false))
}

/// Check if a directory exists
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_dir_exists(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    i64::from(unsafe { with_cstr_str(path, dir_exists_at) }.unwrap_or(false))
}

/// Create a directory
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_mkdir(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    i64::from(
        unsafe { with_cstr_str(path, |s| std::fs::create_dir_all(s).is_ok()) }.unwrap_or(false),
    )
}

/// Remove an empty directory
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_remove_dir(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    i64::from(unsafe { with_cstr_str(path, |s| std::fs::remove_dir(s).is_ok()) }.unwrap_or(false))
}

/// Remove a directory tree recursively
///
/// Offloaded: unlinking a tree costs one syscall per entry in it, so unlike the
/// single-file removes this one can hold a worker for an unbounded time.
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_remove_tree(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    let Some(path) = (unsafe { with_cstr_str(path, str::to_owned) }) else {
        return 0;
    };
    blocking::run(&TREE_POOL, move || std::fs::remove_dir_all(path).is_ok()) as i64
}

/// Read file size in bytes.
/// Returns -1 when metadata cannot be read.
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_file_size(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe { with_cstr_str(path, file_size_at) }.unwrap_or(-1)
}

/// Read a file's modification time, in nanoseconds since the unix epoch.
/// Returns -1 when metadata cannot be read or the time is before the epoch.
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_file_mtime(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe { with_cstr_str(path, file_mtime_at) }.unwrap_or(-1)
}

/// Remove a file
///
/// # Safety
/// path must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_remove_file(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    i64::from(unsafe { with_cstr_str(path, |s| std::fs::remove_file(s).is_ok()) }.unwrap_or(false))
}

/// Rename a file
///
/// # Safety
/// Both paths must be valid null-terminated C strings
#[no_mangle]
pub unsafe extern "C" fn pith_rename_file(from: *const i8, to: *const i8) -> i64 {
    // SAFETY: Caller guarantees `from` and `to` are null or valid null-terminated C strings.
    i64::from(
        unsafe { with_cstr_str2(from, to, |f, t| std::fs::rename(f, t).is_ok()) }.unwrap_or(false),
    )
}

/// replace a file's contents, or create it.
fn write_file_at(path: &str, content: &[u8]) -> Outcome<()> {
    std::fs::write(path, content).into()
}

/// add to the end of a file, creating it if it is not there yet.
fn append_file_at(path: &str, content: &[u8]) -> Outcome<()> {
    use std::fs::OpenOptions;
    use std::io::Write;

    (OpenOptions::new().create(true).append(true).open(path))
        .and_then(|mut file| file.write_all(content))
        .into()
}

/// the errno behind a failed call, or -1 when the error carries none.
fn errno_of(err: std::io::Error) -> i64 {
    err.raw_os_error().map_or(-1, i64::from)
}

/// create a file that must not exist yet and write `content` to it. the open
/// is `O_CREAT|O_EXCL|O_NOFOLLOW`, so an existing file or a symlink planted at
/// the name fails with `EEXIST` instead of being followed or truncated, and the
/// file starts with `mode` (less the umask). returns 0 or the errno. a write
/// that fails after the create removes the file again.
pub(super) fn create_new_file_at(path: &str, content: &[u8], mode: u32) -> i64 {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let opened = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(err) => return errno_of(err),
    };
    match file.write_all(content) {
        Ok(()) => 0,
        Err(err) => {
            let _ = std::fs::remove_file(path);
            errno_of(err)
        }
    }
}

fn fs_create_new_impl(path_str: &str, data: &[u8], mode: i64) -> i64 {
    let mode = (mode & 0o7777) as u32;
    // `blocking::run` reports a job that panicked as the default, and a
    // default 0 would read as success, so the job answers in an option.
    blocking::run_or_inline(
        &POOL,
        || Some(create_new_file_at(path_str, data, mode)),
        || {
            let (path, content) = (path_str.to_string(), data.to_vec());
            move || Some(create_new_file_at(&path, &content, mode))
        },
    )
    .unwrap_or(-1)
}

fn fs_mkdir_new_at(path_str: &str, mode: i64) -> i64 {
    use std::os::unix::fs::DirBuilderExt;

    let mode = (mode & 0o7777) as u32;
    match std::fs::DirBuilder::new().mode(mode).create(path_str) {
        Ok(()) => 0,
        Err(err) => errno_of(err),
    }
}

/// write `data` to the file, answering the `true` its pith caller sees.
fn write_file_impl(path_str: &str, data: &[u8]) -> Result<i64, String> {
    // handing the content to another thread means owning it, which for a write
    // means copying it. `run_or_inline` writes straight out of the caller's
    // buffer when there is no worker to protect, and copies the bytes (never
    // a pith handle, which belongs to the caller's thread-local machinery)
    // only when offloading to a pool thread.
    blocking::run_or_inline(
        &POOL,
        || write_file_at(path_str, data),
        || {
            let (path, content) = (path_str.to_string(), data.to_vec());
            move || write_file_at(&path, &content)
        },
    )
    .0
    .map(|()| 1)
}

fn append_file_impl(path_str: &str, data: &[u8]) -> Result<i64, String> {
    blocking::run_or_inline(
        &POOL,
        || append_file_at(path_str, data),
        || {
            let (path, content) = (path_str.to_string(), data.to_vec());
            move || append_file_at(&path, &content)
        },
    )
    .0
    .map(|()| 1)
}

/// `create_new_file_at` for pith: `content` is a `Bytes` handle and `mode` the
/// permission bits. the bytes are copied before the job crosses to a pool
/// thread, as in `pith_write_file_bytes`.
#[no_mangle]
pub unsafe extern "C" fn pith_fs_create_new(path: *const i8, content: i64, mode: i64) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid C string; `with_bytes` validates `content`.
    unsafe {
        with_cstr_str(path, |path_str| {
            with_bytes(content, |data| fs_create_new_impl(path_str, data, mode))
        })
    }
    .flatten()
    .unwrap_or(libc::EINVAL as i64)
}

/// create one directory with `mode` (less the umask). `mkdir(2)` fails with
/// `EEXIST` on any existing path, a symlink included, so a planted name is
/// never reused. returns 0 or the errno.
#[no_mangle]
pub unsafe extern "C" fn pith_fs_mkdir_new(path: *const i8, mode: i64) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe { with_cstr_str(path, |p| fs_mkdir_new_at(p, mode)) }.unwrap_or(libc::EINVAL as i64)
}

/// The absolute path `path` leads to, with every symlink and `..` resolved. It
/// fails when any part of the path does not exist.
#[no_mangle]
pub unsafe extern "C" fn pith_fs_real_path(path: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result("fs_real_path", path, |path| {
            let owned = path.to_owned();
            let resolved = blocking::run(&POOL, move || Outcome::from(std::fs::canonicalize(owned))).0?;
            match resolved.to_str() {
                Some(text) => Ok(crate::pith_strdup_string(text) as i64),
                None => Err("the resolved path is not valid UTF-8".to_string()),
            }
        })
    }
}

/// Read a whole file as UTF-8 text.
#[no_mangle]
pub unsafe extern "C" fn pith_read_file(path: *const i8) -> ResultPair {
    // the contents come back as a plain `String` and become a pith C string
    // here, on the calling task's thread.
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result("read_file", path, |path| {
            let owned = path.to_owned();
            blocking::run(&POOL, move || Outcome::from(std::fs::read_to_string(owned)))
                .0
                .map(|contents| crate::pith_copy_bytes_to_cstring(contents.as_bytes()) as i64)
        })
    }
}

/// Maximum bytes returned by a single `pith_read_file_bytes_range` or `pith_file_pread_*` call.
pub(super) const MAX_RANGE_READ_BYTES: usize = 256 * 1024 * 1024;

/// Maximum files accepted in a single batch read call.
pub(super) const MAX_BATCH_READ_FILES: usize = 4096;

/// Maximum total bytes accumulated across a single batch read call.
pub(super) const MAX_BATCH_TOTAL_BYTES: usize = 256 * 1024 * 1024;

/// Result wrapper carrying a reusable `Vec<u8>` buffer across a `blocking::run`
/// pool handoff so the caller can always restore or recycle the buffer even on
/// EOF, error, or panic.
pub(super) struct BufReadOutcome {
    pub(super) buf: Vec<u8>,
    pub(super) res: Result<usize, String>,
}

impl Default for BufReadOutcome {
    fn default() -> Self {
        BufReadOutcome {
            buf: Vec::new(),
            res: Err("the operation did not complete".to_string()),
        }
    }
}

/// Initial buffer capacity when reading a file whose length is unknown or
/// reported as zero (e.g., Linux `/proc`, `/sys`, or growing files), avoiding
/// a huge upfront reservation for callers passing a large `max_len`.
pub(super) const INITIAL_GROW_CAP: usize = 64 * 1024;

/// Error text for a socket, pipe or device. `std.fs.copy_tree` looks for it to
/// tell a file it leaves out from one it could not read.
const NOT_REGULAR_FILE: &str = "not a regular file";

/// Open a regular file without blocking on FIFOs/devices (`O_NONBLOCK` on open,
/// followed by `fstat` checking `meta.is_file()`). When `nofollow` is true,
/// sets `O_NOFOLLOW` so symlinks are rejected atomically. Regular files ignore
/// `O_NONBLOCK` for `read`/`pread` on POSIX, while named pipes return
/// immediately so we can reject them without wedging a blocking-pool thread.
pub(super) fn open_regular_file_nonblocking(
    path: &str,
    nofollow: bool,
) -> std::io::Result<(std::fs::File, u64)> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    if nofollow {
        flags |= libc::O_NOFOLLOW;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        // a socket fails here, and not at the check below
        .map_err(|err| match err.raw_os_error() {
            Some(libc::ENXIO | libc::EOPNOTSUPP) => std::io::Error::other(NOT_REGULAR_FILE),
            _ => err,
        })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other(NOT_REGULAR_FILE));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // Best-effort kernel readahead hint for sequential chunk streaming.
        // SAFETY: `file.as_raw_fd()` is a live open regular file descriptor.
        unsafe {
            let _ = libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL);
        }
    }
    Ok((file, meta.len()))
}

/// Read up to `target` bytes from `fd` directly into `buf` via `pread(2)` (when
/// `offset` is `Some`) or `read(2)` (when `None`), reusing `buf`'s capacity and
/// avoiding the zero-fill page-fault pass of `Vec::resize(n, 0)`.
///
/// When `exact_reserve` is true, reserves `target` upfront in one allocation
/// (optimal when `target` is bounded by a known `fstat` file size). When false,
/// starts at `target.min(INITIAL_GROW_CAP)` and grows on demand until EOF or
/// `target` bytes are read.
pub(super) fn read_fd_into_vec(
    fd: std::os::unix::io::RawFd,
    offset: Option<u64>,
    target: usize,
    buf: &mut Vec<u8>,
    exact_reserve: bool,
) -> std::io::Result<usize> {
    buf.clear();
    if target == 0 {
        return Ok(0);
    }
    let initial = if exact_reserve {
        target
    } else {
        target.min(INITIAL_GROW_CAP)
    };
    if buf.capacity() < initial {
        let reserve = if buf.capacity() == 0 {
            buf.try_reserve_exact(initial)
        } else {
            buf.try_reserve(initial)
        };
        reserve.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::OutOfMemory, "file read allocation failed")
        })?;
    }
    let mut filled = 0usize;
    while filled < target {
        if filled == buf.capacity() {
            let grow_to = buf
                .capacity()
                .saturating_mul(2)
                .max(INITIAL_GROW_CAP)
                .min(target);
            let additional = grow_to.saturating_sub(filled);
            if additional > 0 {
                let reserve = if grow_to == target {
                    buf.try_reserve_exact(additional)
                } else {
                    buf.try_reserve(additional)
                };
                if reserve.is_err() {
                    buf.clear();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::OutOfMemory,
                        "file read allocation failed",
                    ));
                }
            }
        }
        // Keep each syscall within Linux/POSIX `MAX_RW_COUNT`, `isize::MAX`,
        // and `buf`'s currently allocated capacity.
        let avail = buf.capacity().saturating_sub(filled);
        let chunk = (target - filled).min(avail).min(0x4000_0000);
        let n = match offset {
            Some(base) => {
                let Some(cur_off) = base.checked_add(filled as u64) else {
                    buf.clear();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "file offset overflow",
                    ));
                };
                let Ok(off) = libc::off_t::try_from(cur_off) else {
                    buf.clear();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "file offset overflow",
                    ));
                };
                // SAFETY: `filled + chunk <= buf.capacity()`, so `buf.as_mut_ptr().add(filled)`
                // points to `chunk` writable bytes within the allocation. `pread` writes
                // at most `chunk` bytes and returns the count written or -1.
                unsafe {
                    let dst = buf.as_mut_ptr().add(filled) as *mut libc::c_void;
                    libc::pread(fd, dst, chunk, off)
                }
            }
            None => {
                // SAFETY: `filled + chunk <= buf.capacity()`, so `buf.as_mut_ptr().add(filled)`
                // points to `chunk` writable bytes within the allocation. `read` writes
                // at most `chunk` bytes and returns the count written or -1.
                unsafe {
                    let dst = buf.as_mut_ptr().add(filled) as *mut libc::c_void;
                    libc::read(fd, dst, chunk)
                }
            }
        };
        if n == 0 {
            break;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            buf.clear();
            return Err(err);
        }
        filled += (n as usize).min(chunk);
        // SAFETY: `0..filled` bytes were initialized by `read`/`pread`, and
        // `filled <= target` and `filled <= buf.capacity()`. Keeping `buf.len()`
        // synchronized ensures any subsequent `try_reserve` preserves initialized bytes.
        unsafe { buf.set_len(filled) };
    }
    Ok(filled)
}

/// Read a regular file into a `Vec<u8>` up to `max_bytes`, avoiding the extra
/// EOF `read` syscall that `std::fs::read` performs when `metadata.len()`
/// already gave the exact size and reading directly into uninitialized capacity
/// so large reads do not zero-fault every page twice. Non-regular files (FIFOs,
/// sockets, devices) are opened with `O_NONBLOCK` and rejected via `fstat` so a
/// batch read cannot hang on a blocking pipe.
fn read_regular_file_fast(path: &str, max_bytes: usize) -> Option<Vec<u8>> {
    use std::os::unix::io::AsRawFd;
    let (file, file_len) = open_regular_file_nonblocking(path, false).ok()?;
    let size = usize::try_from(file_len).ok()?;
    if size == 0 {
        return Some(Vec::new());
    }
    if size > max_bytes {
        return None;
    }
    let mut buf = Vec::new();
    read_fd_into_vec(file.as_raw_fd(), None, size, &mut buf, true).ok()?;
    Some(buf)
}

fn read_file_range_into(
    path: &str,
    offset: u64,
    max_len: usize,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    use std::os::unix::io::AsRawFd;
    let (file, file_len) = open_regular_file_nonblocking(path, false)?;
    if max_len == 0 {
        buf.clear();
        return Ok(0);
    }
    let (to_read, exact) = if file_len > 0 {
        if offset >= file_len {
            buf.clear();
            return Ok(0);
        }
        let remaining = usize::try_from(file_len - offset).unwrap_or(max_len);
        (max_len.min(remaining).min(MAX_RANGE_READ_BYTES), true)
    } else {
        (max_len.min(MAX_RANGE_READ_BYTES), false)
    };
    read_fd_into_vec(file.as_raw_fd(), Some(offset), to_read, buf, exact)
}

/// Convert a read result carrying a pooled/reusable `Vec<u8>` into a `Bytes`
/// handle, copying into a tight buffer and recycling the pooled `Vec` on empty
/// reads, small tails, oversized capacity (>4x utilization waste), or errors.
pub(super) fn finish_pooled_read(outcome: BufReadOutcome) -> Result<i64, String> {
    match outcome.res {
        Ok(0) => {
            crate::runtime_core::pool::io_buf_pool_return(outcome.buf);
            Ok(pith_bytes_from_vec(Vec::new()))
        }
        Ok(_) => {
            let cap = outcome.buf.capacity();
            let len = outcome.buf.len();
            if cap > 4096 && (len <= 4096 || len <= cap / 4) {
                let handle = pith_bytes_from_slice(&outcome.buf);
                crate::runtime_core::pool::io_buf_pool_return(outcome.buf);
                Ok(handle)
            } else {
                Ok(pith_bytes_from_vec(outcome.buf))
            }
        }
        Err(err) => {
            crate::runtime_core::pool::io_buf_pool_return(outcome.buf);
            Err(err)
        }
    }
}

/// Read a whole file as a `Bytes` handle.
#[no_mangle]
pub unsafe extern "C" fn pith_read_file_bytes(path: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result("read_file_bytes", path, |path| {
            let owned = path.to_owned();
            blocking::run(&POOL, move || Outcome::from(std::fs::read(owned)))
                .0
                .map(pith_bytes_from_vec)
        })
    }
}

/// Read a batch of regular files in a single blocking-pool round-trip.
///
/// Returns a fresh `Bytes`-tagged `List[Bytes]` of the same length as `paths`
/// (capped at `MAX_BATCH_READ_FILES`), with an empty `Bytes` for any entry
/// that could not be opened or is not a regular file.
///
/// # Safety
/// `paths` must be a valid `List[String]` handle or 0.
#[no_mangle]
pub unsafe extern "C" fn pith_read_file_bytes_batch(paths: i64) -> i64 {
    let list_in = crate::collections::list::PithList { ptr: paths as *mut () };
    let raw_len = crate::collections::list::pith_list_len(list_in);
    let count = raw_len.max(0).min(MAX_BATCH_READ_FILES as i64) as usize;
    let mut owned_paths: Vec<Option<String>> = Vec::with_capacity(count);
    for i in 0..count {
        // SAFETY: `i < count <= raw_len` on a validated list handle.
        let elem = unsafe { crate::collections::list::pith_list_get_value(list_in, i as i64) }
            as *const i8;
        // SAFETY: `elem` is null or a valid C string owned by `list_in`.
        owned_paths.push(unsafe { with_cstr_str(elem, str::to_owned) });
    }
    let results = blocking::run(&POOL, move || {
        let mut budget = MAX_BATCH_TOTAL_BYTES;
        owned_paths
            .into_iter()
            .map(|opt_p| {
                let data = opt_p
                    .and_then(|p| read_regular_file_fast(&p, budget.min(64 * 1024 * 1024)))
                    .unwrap_or_default();
                budget = budget.saturating_sub(data.len());
                data
            })
            .collect::<Vec<Vec<u8>>>()
    });
    // SAFETY: Allocates a fresh Bytes-tagged list (elem_size = 8, tag = 5).
    let out = unsafe { pith_list_new(8, 5) };
    for data in results {
        let handle = pith_bytes_from_vec(data);
        // SAFETY: `out` is a live Bytes-tagged list and `handle` transfers one owned count.
        unsafe { pith_list_push_value_owned(out, handle) };
    }
    out.ptr as i64
}

/// Read up to `max_len` bytes from regular file `path` starting at `offset`
/// using `pread(2)` (`FileExt::read_at`). Returns a fresh `Bytes` handle, or 0
/// on invalid arguments, non-regular file, or I/O error.
///
/// # Safety
/// `path` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_read_file_bytes_range(
    path: *const i8,
    offset: i64,
    max_len: i64,
) -> ResultPair {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result("read_file_bytes_range", path, |path| {
            let (Ok(offset), Ok(max_len)) = (u64::try_from(offset), usize::try_from(max_len)) else {
                return Err("the range is negative".to_string());
            };
            let max_len = max_len.min(MAX_RANGE_READ_BYTES);
            let mut buf = crate::runtime_core::pool::io_buf_pool_take(max_len);
            let owned = path.to_owned();
            let outcome = blocking::run(&POOL, move || {
                let res = read_file_range_into(&owned, offset, max_len, &mut buf)
                    .map_err(|e| e.to_string());
                BufReadOutcome { buf, res }
            });
            finish_pooled_read(outcome)
        })
    }
}

/// the reason a write gives when its text is null or not utf-8. the text is
/// checked rather than written as raw bytes because that is what these entry
/// points have always done: bad text fails the write instead of landing on disk.
const INVALID_TEXT: &str = "the text to write is not valid UTF-8";
const INVALID_BYTES: &str = "invalid bytes value";

#[no_mangle]
pub unsafe extern "C" fn pith_write_file(path: *const i8, content: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `path` and `content` are null or valid null-terminated C strings.
    unsafe {
        path_result("write_file", path, |path| {
            with_cstr_str(content, |text| write_file_impl(path, text.as_bytes()))
                .unwrap_or_else(|| Err(INVALID_TEXT.to_string()))
        })
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_write_file_bytes(path: *const i8, content: i64) -> ResultPair {
    // SAFETY: `with_bytes` validates `content`; caller guarantees `path` is null or a valid C string.
    unsafe {
        path_result("write_file_bytes", path, |path| {
            with_bytes(content, |data| write_file_impl(path, data))
                .unwrap_or_else(|| Err(INVALID_BYTES.to_string()))
        })
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_append_file(path: *const i8, content: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `path` and `content` are null or valid null-terminated C strings.
    unsafe {
        path_result("append_file", path, |path| {
            with_cstr_str(content, |text| append_file_impl(path, text.as_bytes()))
                .unwrap_or_else(|| Err(INVALID_TEXT.to_string()))
        })
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_append_file_bytes(path: *const i8, content: i64) -> ResultPair {
    // SAFETY: `with_bytes` validates `content`; caller guarantees `path` is null or a valid C string.
    unsafe {
        path_result("append_file_bytes", path, |path| {
            with_bytes(content, |data| append_file_impl(path, data))
                .unwrap_or_else(|| Err(INVALID_BYTES.to_string()))
        })
    }
}

/// the entry names of a directory, in whatever order the filesystem gives them,
/// or `None` if it cannot be read. a String holds utf-8, so a name that is not
/// utf-8 comes back with replacement characters. opening it then fails and names
/// it, where leaving it out made a copy or an archive quietly incomplete.
pub(super) fn list_dir_at(path: &str) -> Option<Vec<String>> {
    let entries = std::fs::read_dir(path).ok()?;
    Some(
        entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
    )
}

/// Offloaded: a directory with many entries costs many syscalls to walk, so
/// this one is not the single cheap lookup the other metadata calls are.
#[no_mangle]
pub unsafe extern "C" fn pith_list_dir(path: *const i8) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    let names = unsafe { with_cstr_str(path, str::to_owned) }
        .and_then(|path| blocking::run(&POOL, move || list_dir_at(&path)));

    // an unreadable directory is an empty list, not an error. the
    // list and its strings are pith objects, so they are built here rather than
    // on the pool thread.
    // each name is born with one count, which the String-tagged list takes
    // over; a plain push would add a second one nobody gives back.
    // SAFETY: Allocates a fresh String-tagged list.
    let list = unsafe { pith_list_new(8, 1) };
    for name in names.unwrap_or_default() {
        let cstr = crate::pith_strdup_string(&name) as i64;
        // SAFETY: `list` is a live String-tagged list and `cstr` transfers one owned count.
        unsafe { pith_list_push_value_owned(list, cstr) };
    }
    list.ptr as i64
}

/// Bitmask flags for `pith_list_dir_entries`.
pub(super) const LIST_DIR_WITH_SIZE: i64 = 1;
pub(super) const LIST_DIR_FOLLOW_SYMLINKS: i64 = 2;
pub(super) const LIST_DIR_SKIP_SYMLINKS: i64 = 4;

/// List direct entries of `path` using `DirEntry::file_type()` (`d_type`) so
/// directories and regular files require zero `stat` syscalls when `with_size`
/// is false, and only one `stat` per file when `with_size` is true.
///
/// Each returned string is encoded as:
/// - `"D/<name>"` for directories
/// - `"F/<name>"` or `"F<size>/<name>"` for regular files
/// - `"L/<name>"` or `"L<size>/<name>"` for non-followed symlinks (when not skipped)
///
/// Special files (FIFOs, sockets, device nodes) are skipped so callers walking
/// files do not accidentally open blocking pipes or unbounded devices.
/// Returns `None` when `path` cannot be read as a directory.
pub(super) fn list_dir_entries_at(path: &str, flags: i64) -> Option<Vec<String>> {
    let with_size = (flags & LIST_DIR_WITH_SIZE) != 0;
    let follow_symlinks = (flags & LIST_DIR_FOLLOW_SYMLINKS) != 0;
    let skip_symlinks = (flags & LIST_DIR_SKIP_SYMLINKS) != 0;
    let entries = std::fs::read_dir(path).ok()?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let mut encoded = String::with_capacity(2 + name.len());
            encoded.push_str("D/");
            encoded.push_str(&name);
            out.push(encoded);
        } else if ft.is_file() {
            if with_size {
                let size = entry.metadata().map_or(0, |m| m.len());
                out.push(format!("F{}/{}", size, name));
            } else {
                let mut encoded = String::with_capacity(2 + name.len());
                encoded.push_str("F/");
                encoded.push_str(&name);
                out.push(encoded);
            }
        } else if ft.is_symlink() {
            if skip_symlinks {
                continue;
            }
            if !follow_symlinks {
                if with_size {
                    let size = std::fs::symlink_metadata(entry.path()).map_or(0, |m| m.len());
                    out.push(format!("L{}/{}", size, name));
                } else {
                    let mut encoded = String::with_capacity(2 + name.len());
                    encoded.push_str("L/");
                    encoded.push_str(&name);
                    out.push(encoded);
                }
            } else {
                // Followed symlink: resolve target via stat(2). Broken symlinks and
                // symlinks pointing to special files (FIFOs/sockets/devices) are skipped.
                let Ok(meta) = std::fs::metadata(entry.path()) else {
                    continue;
                };
                if meta.is_dir() {
                    let mut encoded = String::with_capacity(2 + name.len());
                    encoded.push_str("D/");
                    encoded.push_str(&name);
                    out.push(encoded);
                } else if meta.is_file() {
                    if with_size {
                        out.push(format!("F{}/{}", meta.len(), name));
                    } else {
                        let mut encoded = String::with_capacity(2 + name.len());
                        encoded.push_str("F/");
                        encoded.push_str(&name);
                        out.push(encoded);
                    }
                }
            }
        }
        // Other file types (FIFOs, Unix sockets, char/block devices) are skipped.
    }
    Some(out)
}

/// Offloaded typed directory listing using `d_type`.
///
/// Returns a fresh String-tagged list of encoded entries (`"D/<name>"`,
/// `"F/<name>"`, `"F<size>/<name>"`, `"L/<name>"`, `"L<size>/<name>"`).
/// When `path` is not a readable directory, returns a 1-element list
/// containing `""` so callers can distinguish errors from empty directories
/// without an extra `stat` syscall.
///
/// # Safety
/// path must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_list_dir_entries(path: *const i8, flags: i64) -> i64 {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    let entries = unsafe { with_cstr_str(path, str::to_owned) }
        .and_then(|path| blocking::run(&POOL, move || list_dir_entries_at(&path, flags)));

    match entries {
        None => {
            // SAFETY: Allocates a fresh String-tagged list with one empty sentinel.
            let list = unsafe { pith_list_new(8, 1) };
            let empty = crate::pith_strdup_string("") as i64;
            // SAFETY: `list` is a live String-tagged list and `empty` transfers one owned count.
            unsafe { pith_list_push_value_owned(list, empty) };
            list.ptr as i64
        }
        Some(items) => {
            // SAFETY: Allocates a fresh String-tagged list.
            let list = unsafe { pith_list_new(8, 1) };
            for item in items {
                let cstr = crate::pith_strdup_string(&item) as i64;
                // SAFETY: `list` is a live String-tagged list and `cstr` transfers one owned count.
                unsafe { pith_list_push_value_owned(list, cstr) };
            }
            list.ptr as i64
        }
    }
}

/// Legacy alias for `pith_write_file` (returns 1 on success, 0 on failure).
#[no_mangle]
pub unsafe extern "C" fn pith_fs_write(path: *const i8, content: *const i8) -> i64 {
    // SAFETY: Both pointers are null or valid null-terminated C strings.
    let wrote = unsafe {
        with_cstr_str2(path, content, |path, text| write_file_impl(path, text.as_bytes()).is_ok())
    };
    i64::from(wrote.unwrap_or(false))
}

/// Legacy alias for `pith_dir_exists`.
#[no_mangle]
pub unsafe extern "C" fn pith_is_dir(path: i64) -> i64 {
    // SAFETY: `path` is null or a valid null-terminated C string.
    unsafe { pith_dir_exists(path as *const i8) }
}
