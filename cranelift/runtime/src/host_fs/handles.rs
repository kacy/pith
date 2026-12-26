//! Streaming open file handles (`pith_file_open_*`, `read`, `write`, `close`).

use super::ops::{
    finish_pooled_read, open_regular_file_nonblocking, read_fd_into_vec, BufReadOutcome,
    INITIAL_GROW_CAP, MAX_RANGE_READ_BYTES,
};
use super::POOL;
use crate::blocking;
use crate::bytes::pith_bytes_from_vec;
use crate::ffi_util::{
    path_result, result_err, result_ok, write_bytes_result, write_cstr_result, write_result,
    Outcome, ResultPair,
};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

struct FileEntry {
    file: Arc<File>,
    regular_size: i64,
}

/// open files by handle. a handle is a counter value that is never reused, so
/// a closed handle can never name a later file (see `fd_handle` for why
/// sockets need more than this). Storing `Arc<File>` lets reads and writes
/// borrow `&File` across blocking pool handoffs without per-op `dup(2)`/`close(2)`.
static FILE_HANDLES: LazyLock<Mutex<HashMap<i64, FileEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_FILE_HANDLE: AtomicI64 = AtomicI64::new(1);

/// the open itself, with no pith types anywhere near it so it can run on a pool
/// thread.
pub(super) fn open_file_at(path: &str, create: bool, write: bool, append: bool) -> std::io::Result<File> {
    use std::fs::OpenOptions;

    let mut options = OpenOptions::new();
    options.read(!write && !append);
    options.write(write || append);
    options.create(create || append);
    options.truncate(write && !append);
    options.append(append);
    options.open(path)
}

/// give an opened file its pith-visible handle. always runs on the calling
/// task's thread, never on a pool thread.
fn register_file_with_size(file: File, regular_size: i64) -> i64 {
    let handle = NEXT_FILE_HANDLE.fetch_add(1, Ordering::Relaxed);
    crate::sync::lock(&FILE_HANDLES).insert(
        handle,
        FileEntry {
            file: Arc::new(file),
            regular_size,
        },
    );
    handle
}

fn register_file(file: File) -> i64 {
    register_file_with_size(file, -1)
}

fn clone_entry(handle: i64) -> Option<FileEntry> {
    crate::sync::lock(&FILE_HANDLES).get(&handle).map(|e| FileEntry {
        file: Arc::clone(&e.file),
        regular_size: e.regular_size,
    })
}

/// a ref-counted handle to the open file behind `handle`, or `None` if the
/// handle is unknown.
///
/// the offloaded read and write paths work on this `Arc<File>` so the handle
/// table's lock is never held across a park or syscall, and `(&*file).read`/
/// `write` share the underlying file description and offset with zero
/// `dup(2)` / `close(2)` overhead per call.
pub(super) fn clone_file(handle: i64) -> Option<Arc<File>> {
    crate::sync::lock(&FILE_HANDLES)
        .get(&handle)
        .map(|e| Arc::clone(&e.file))
}

/// read up to `size` bytes, `None` on error. `Some` of an empty vec is eof.
fn read_chunk(mut file: &File, size: usize) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut buf = vec![0u8; size];
    match file.read(&mut buf) {
        Ok(n) => {
            buf.truncate(n);
            Some(buf)
        }
        Err(_) => None,
    }
}

/// write once, returning the bytes accepted. a short write is reported as it
/// happened; the caller loops. a failure is the os's description of it
/// (`Bad file descriptor (os error 9)` for a handle opened for reading).
fn write_chunk(mut file: &File, data: &[u8]) -> Outcome<usize> {
    use std::io::Write;

    file.write(data).into()
}

/// the reason a write names when its handle is not in the table: never
/// opened, or closed since.
const UNKNOWN_FILE_HANDLE: &str = "invalid or closed file handle";

/// open the file at `path` and register it, answering its handle. the shared
/// body of the three `pith_file_open_*` exports.
unsafe fn open_file_handle(
    builtin: &str,
    path: *const i8,
    create: bool,
    write: bool,
    append: bool,
) -> ResultPair {
    // the path is the only thing to hand over and it is short, so this one does
    // not bother with a separate direct arm: `blocking::run` runs the open
    // right here when there is no worker to protect.
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result(builtin, path, |path| {
            let owned = path.to_owned();
            blocking::run(&POOL, move || {
                Outcome::from(open_file_at(&owned, create, write, append))
            })
            .0
            .map(register_file)
        })
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_file_open_read(path: *const i8) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { open_file_handle("file_open_read", path, false, false, false) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_file_open_write(path: *const i8) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { open_file_handle("file_open_write", path, true, true, false) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_file_open_append(path: *const i8) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { open_file_handle("file_open_append", path, true, false, true) }
}

unsafe fn open_regular_read_handle(
    builtin: &str,
    path: *const i8,
    nofollow: bool,
) -> ResultPair {
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe {
        path_result(builtin, path, |path| {
            let owned = path.to_owned();
            blocking::run(&POOL, move || {
                Outcome::from(open_regular_file_nonblocking(&owned, nofollow))
            })
            .0
            .map(|(file, len)| {
                let size = i64::try_from(len).unwrap_or(i64::MAX);
                register_file_with_size(file, size)
            })
        })
    }
}

/// Open a regular file for positional `pread(2)` reads without blocking on
/// FIFOs/devices (`O_NONBLOCK` + `fstat` checking `S_IFREG`). Caches the file's
/// byte length in `FILE_HANDLES` for `pith_file_handle_size`.
#[no_mangle]
pub unsafe extern "C" fn pith_file_open_regular_read(path: *const i8) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { open_regular_read_handle("file_open_regular_read", path, false) }
}

/// Open a regular file for positional `pread(2)` reads with `O_NOFOLLOW` so
/// symlinks are rejected atomically, without blocking on FIFOs/devices.
#[no_mangle]
pub unsafe extern "C" fn pith_file_open_regular_read_nofollow(path: *const i8) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { open_regular_read_handle("file_open_regular_read_nofollow", path, true) }
}

/// Return the cached regular-file byte length for `handle`, or -1 when unknown
/// or not opened via `pith_file_open_regular_read` / `pith_file_open_regular_read_nofollow`.
#[no_mangle]
pub unsafe extern "C" fn pith_file_handle_size(handle: i64) -> i64 {
    crate::sync::lock(&FILE_HANDLES)
        .get(&handle)
        .map_or(-1, |e| e.regular_size)
}

fn clamp_pread_len(regular_size: i64, offset: u64, max_len: usize) -> usize {
    let clamped = max_len.min(MAX_RANGE_READ_BYTES);
    if clamped == 0 {
        return 0;
    }
    // Only clamp against `regular_size` when strictly positive: files reporting
    // `st_size == 0` (such as Linux `/proc`, `/sys`, or newly-created growing
    // files) may still yield bytes on `pread`, while genuine empty files return
    // 0 bytes directly from `pread`.
    if regular_size > 0 {
        let size_u64 = regular_size as u64;
        // Past the size seen at open there is only what the file has gained
        // since, so ask the file.
        if offset >= size_u64 {
            return clamped;
        }
        let remaining = usize::try_from(size_u64 - offset).unwrap_or(clamped);
        return clamped.min(remaining);
    }
    clamped
}

/// Positional `pread(2)` returning a fresh `Bytes` handle, recycling buffers
/// through `PoolSlot.io_bufs` so chunk-streaming loops reuse one warm buffer.
#[no_mangle]
pub unsafe extern "C" fn pith_file_pread_bytes(
    handle: i64,
    offset: i64,
    max_len: i64,
) -> ResultPair {
    let (Ok(offset), Ok(max_len)) = (u64::try_from(offset), usize::try_from(max_len)) else {
        return result_err(b"file_pread_bytes failed: the range is negative");
    };
    let Some(entry) = clone_entry(handle) else {
        return result_err(format!("file_pread_bytes failed: {UNKNOWN_FILE_HANDLE}").as_bytes());
    };
    let to_read = clamp_pread_len(entry.regular_size, offset, max_len);
    if to_read == 0 {
        return result_ok(pith_bytes_from_vec(Vec::new()));
    }
    let exact = entry.regular_size > 0;
    let pool_hint = if exact {
        to_read
    } else {
        to_read.min(INITIAL_GROW_CAP)
    };
    let mut buf = crate::runtime_core::pool::io_buf_pool_take(pool_hint);
    let file = entry.file;
    let outcome = blocking::run(&POOL, move || {
        let res = read_fd_into_vec(file.as_raw_fd(), Some(offset), to_read, &mut buf, exact)
            .map_err(|e| e.to_string());
        BufReadOutcome { buf, res }
    });
    match finish_pooled_read(outcome) {
        Ok(bytes_handle) => result_ok(bytes_handle),
        Err(reason) => result_err(format!("file_pread_bytes failed: {reason}").as_bytes()),
    }
}

/// Positional `pread(2)` directly into a mutable `ByteBuffer`/`ByteArray`
/// (`buf_handle` is arg 0 to match `sharing_alias.pith` mutator analysis),
/// reusing its backing capacity without allocating a `PithBytes` wrapper.
#[no_mangle]
pub unsafe extern "C" fn pith_file_pread_into(
    buf_handle: i64,
    file_handle: i64,
    offset: i64,
    max_len: i64,
) -> ResultPair {
    let (Ok(offset), Ok(max_len)) = (u64::try_from(offset), usize::try_from(max_len)) else {
        return write_result("file_pread_into", Err("the range is negative".to_string()));
    };
    let Some(entry) = clone_entry(file_handle) else {
        return write_result("file_pread_into", Err(UNKNOWN_FILE_HANDLE.to_string()));
    };
    let to_read = clamp_pread_len(entry.regular_size, offset, max_len);
    if to_read == 0 {
        // SAFETY: `buf_handle` is validated by `with_byte_buffer_vec` before clearing.
        let valid = unsafe { crate::bytes::with_byte_buffer_vec(buf_handle, |v| v.clear()) }.is_some();
        return write_result(
            "file_pread_into",
            if valid {
                Ok(0)
            } else {
                Err("invalid buffer handle".to_string())
            },
        );
    }
    let exact = entry.regular_size > 0;
    if !blocking::offloads() {
        // SAFETY: `buf_handle` is validated by `with_byte_buffer_vec` before mutating.
        let outcome = unsafe {
            crate::bytes::with_byte_buffer_vec(buf_handle, |vec| {
                let _native = crate::cycle::native_bracket();
                read_fd_into_vec(entry.file.as_raw_fd(), Some(offset), to_read, vec, exact)
                    .map_err(|e| e.to_string())
            })
        };
        let res = outcome.unwrap_or_else(|| Err("invalid buffer handle".to_string()));
        return write_result("file_pread_into", res);
    }
    // Never send raw `PithByteBuffer` handles across to a pool thread: take its
    // backing `Vec<u8>` on the calling task's thread and restore it upon return.
    // SAFETY: `buf_handle` is validated on the calling task's thread.
    let Some(mut vec) = (unsafe { crate::bytes::take_byte_buffer_vec(buf_handle) }) else {
        return write_result("file_pread_into", Err("invalid buffer handle".to_string()));
    };
    let file = entry.file;
    let outcome = blocking::run(&POOL, move || {
        let res = read_fd_into_vec(file.as_raw_fd(), Some(offset), to_read, &mut vec, exact)
            .map_err(|e| e.to_string());
        BufReadOutcome { buf: vec, res }
    });
    // SAFETY: Restores the taken `Vec<u8>` back into `buf_handle` on the calling task's thread.
    unsafe { crate::bytes::restore_byte_buffer_vec(buf_handle, outcome.buf) };
    write_result("file_pread_into", outcome.res)
}

/// read one chunk from an open handle, on a pool thread when there is a worker
/// to protect. `None` covers both an unknown handle and a read error, which is
/// what the callers already collapse them to.
pub(super) fn read_handle_chunk(handle: i64, max_bytes: i64) -> Option<Vec<u8>> {
    let size = crate::fdio::chunk_size(max_bytes);
    let file = clone_file(handle)?;
    blocking::run(&POOL, move || read_chunk(&file, size))
}

/// write one chunk to an open handle, on a pool thread when there is a worker
/// to protect. returns the bytes accepted, `Ok(0)` for an empty chunk, or the
/// reason the write failed: an unknown or closed handle, or the os error. an
/// empty chunk makes no syscall on either path, so it succeeds on any open
/// handle, one opened for reading included, as an empty pipe or socket write
/// does.
fn write_handle_chunk(handle: i64, data: &[u8]) -> Result<usize, String> {
    let Some(file) = clone_file(handle) else {
        return Err(UNKNOWN_FILE_HANDLE.to_string());
    };
    if data.is_empty() {
        return Ok(0);
    }
    if !blocking::offloads() {
        let _native = crate::cycle::native_bracket();
        return write_chunk(&file, data).0;
    }
    let data = data.to_vec();
    blocking::run(&POOL, move || write_chunk(&file, &data)).0
}

#[no_mangle]
pub unsafe extern "C" fn pith_file_read(handle: i64, max_bytes: i64) -> *mut i8 {
    match read_handle_chunk(handle, max_bytes) {
        Some(buf) if buf.is_empty() => crate::pith_cstring_empty(),
        Some(buf) => crate::pith_copy_bytes_to_cstring(&buf),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_file_read_bytes(handle: i64, max_bytes: i64) -> i64 {
    match read_handle_chunk(handle, max_bytes) {
        // the `Bytes` object is built here, on the calling task's thread, out
        // of the plain vec the read produced.
        Some(buf) => pith_bytes_from_vec(buf),
        None => 0,
    }
}

/// one write of a string's bytes to an open file, as a result pair holding the
/// count (`0` for an empty string, which is a success) or the failure's
/// reason.
#[no_mangle]
pub unsafe extern "C" fn pith_file_write(handle: i64, data: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `data` is null or a valid null-terminated C string.
    unsafe { write_cstr_result("file_write", data, |text| write_handle_chunk(handle, text)) }
}

/// the `Bytes` form of `pith_file_write`.
#[no_mangle]
pub unsafe extern "C" fn pith_file_write_bytes(handle: i64, data: i64) -> ResultPair {
    // SAFETY: `write_bytes_result` validates `data` before borrowing its slice.
    unsafe { write_bytes_result("file_write_bytes", data, |bytes| write_handle_chunk(handle, bytes)) }
}

#[no_mangle]
pub extern "C" fn pith_file_close(handle: i64) {
    let removed = crate::sync::lock(&FILE_HANDLES).remove(&handle);
    if removed.is_some() {
        // Release the `Arc<File>` (and its eventual `close(2)`) AFTER unlocking
        // `FILE_HANDLES`, inside a native bracket so slow `close(2)` never
        // blocks other file-table operations or cycle-GC stop-the-world.
        let _native = crate::cycle::native_bracket();
        drop(removed);
    }
}
