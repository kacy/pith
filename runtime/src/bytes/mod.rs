//! Immutable refcounted `Bytes`, and the storage of a `ByteBuffer`, which is in `std/bytes.pith`.

mod json_scan;
mod ops;
mod simd;
#[cfg(test)]
mod tests;

pub use json_scan::*;
pub use ops::*;
pub use simd::*;

#[cfg(test)]
use crate::ffi_util::with_cstr_bytes;

#[repr(C)]
pub(crate) struct PithBytes {
    // data_ptr and data_len must stay at offsets 0 and 8: the codegen
    // inlines bytes indexing against this layout (`ir_consumer::fast_paths`), so the
    // magic word lives at the end. The strict `bytes[i]` fast path also
    // reads the magic word, through BYTES_MAGIC_OFFSET below.
    pub(crate) data_ptr: *const u8,
    pub(crate) data_len: usize,
    // owns the memory at data_ptr when `owner == 0`; empty for zero-copy views (`owner != 0`).
    // its own length can be less than data_len.
    pub(crate) data: Vec<u8>,
    // 0 when this object owns `data`; otherwise the root `PithBytes` handle whose
    // backing buffer `data_ptr..data_ptr + data_len` borrows from. Always flat (at
    // most 1 level): the referenced root always has `owner == 0`.
    pub(crate) owner: i64,
    pub(crate) rc: std::sync::atomic::AtomicU32,
    pub(crate) magic: u32,
}

/// Magic word for PithBytes ("PBYT")
pub const BYTES_MAGIC: u32 = 0x50425954;

/// Layout facts the codegen's inlined `bytes[i]` fast path reads directly,
/// so the two cannot drift apart: the data pointer, the length, the magic
/// word, and the alignment `pith_bytes_ref` requires of a handle.
pub const BYTES_DATA_PTR_OFFSET: i32 = std::mem::offset_of!(PithBytes, data_ptr) as i32;
pub const BYTES_DATA_LEN_OFFSET: i32 = std::mem::offset_of!(PithBytes, data_len) as i32;
pub const BYTES_MAGIC_OFFSET: i32 = std::mem::offset_of!(PithBytes, magic) as i32;
pub const BYTES_HANDLE_ALIGN: i64 = std::mem::align_of::<PithBytes>() as i64;

/// Switches that add diagnostic/quarantine work to bytes retain/release.
const BYTES_RC_HOOKS: u8 = crate::switches::PERF_STATS | crate::switches::QUARANTINE;

// SAFETY: `magic` is a `u32` field inside `PithBytes` scrubbed to 0 before free.
unsafe impl crate::handle::MagicHandle for PithBytes {
    const MAGIC: u32 = BYTES_MAGIC;
    #[inline(always)]
    fn magic_ptr(ptr: *const Self) -> *const u32 {
        // SAFETY: Field projection only; caller verifies alignment before reading.
        unsafe { std::ptr::addr_of!((*ptr).magic) }
    }
}

/// Validate `handle` as a `PithBytes` for `op` and borrow it for the duration of `f`.
/// When `REPORT` is false (caller already verified quarantine is off), skips
/// the out-of-line quarantine miss probe so unhooked retain/release stay frameless.
#[inline(always)]
unsafe fn with_bytes_obj_mode<const REPORT: bool, R>(
    handle: i64,
    op: crate::quarantine::Op,
    f: impl FnOnce(&PithBytes) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        crate::handle::with_handle_ref_mode::<PithBytes, REPORT, R>(
            handle as *const (),
            op,
            f,
        )
    }
}

/// Validate `handle` as a `PithBytes` for `op` and borrow it for the duration of `f`.
///
/// The borrow cannot escape the closure.
#[inline(always)]
pub(crate) unsafe fn with_bytes_obj_for<R>(
    handle: i64,
    op: crate::quarantine::Op,
    f: impl FnOnce(&PithBytes) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_bytes_obj_mode::<true, R>(handle, op, f) }
}

/// Validate `handle` as a `PithBytes` and borrow the object for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_bytes_obj<R>(handle: i64, f: impl FnOnce(&PithBytes) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_bytes_obj_for(handle, crate::quarantine::Op::Use, f) }
}

/// Validate `handle` as a `PithBytes` and borrow its byte slice for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_bytes<R>(handle: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller; every live `PithBytes` has `data_len`
    // written bytes at a non-null `data_ptr`, owned by `b.data` (when `owner == 0`) or by
    // the retained root `PithBytes` referenced by `b.owner`.
    unsafe {
        with_bytes_obj(handle, |b| {
            f(std::slice::from_raw_parts(b.data_ptr, b.data_len))
        })
    }
}

/// The content of a live `PithBytes`, or `None` for any other handle. A freed handle
/// is not reported here: the caller has to fall back to a path that does.
///
/// # Safety
/// See [`with_bytes`]; the object must stay alive and unchanged while the slice is used.
#[inline(always)]
pub(crate) unsafe fn bytes_if_live<'a>(handle: i64) -> Option<&'a [u8]> {
    // SAFETY: Preconditions forwarded from caller; see `with_bytes` for the slice.
    unsafe {
        with_bytes_obj_mode::<false, _>(handle, crate::quarantine::Op::Use, |b| {
            std::slice::from_raw_parts(b.data_ptr, b.data_len)
        })
    }
}

/// Validate two `PithBytes` handles and borrow both slices for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_bytes2<R>(
    a: i64,
    b: i64,
    f: impl FnOnce(&[u8], &[u8]) -> R,
) -> Option<R> {
    // SAFETY: Both borrows are shared (`&[u8]`), so aliasing `a == b` is sound.
    unsafe { with_bytes(a, |a_slice| with_bytes(b, |b_slice| f(a_slice, b_slice))) }.flatten()
}

/// Validate three `PithBytes` handles and borrow all three slices for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_bytes3<R>(
    a: i64,
    b: i64,
    c: i64,
    f: impl FnOnce(&[u8], &[u8], &[u8]) -> R,
) -> Option<R> {
    // SAFETY: All borrows are shared (`&[u8]`), so any handle aliasing is sound.
    unsafe {
        with_bytes(a, |a_s| {
            with_bytes(b, |b_s| with_bytes(c, |c_s| f(a_s, b_s, c_s))).flatten()
        })
    }
    .flatten()
}

/// Maximum `Vec<u8>` capacity retained inside the small pooled `PithBytes` shell bucket.
/// Keeping this at 256 prevents small long-lived slices (such as KV map keys/values)
/// from pinning multi-kilobyte network or directory buffers in memory.
const BYTES_SMALL_POOL_MAX_CAP: usize = 256;
/// Maximum `Vec<u8>` capacity retained inside the large pooled `PithBytes` shell bucket.
const BYTES_POOL_MAX_CAP: usize = 16384;

pub(crate) fn pith_bytes_from_vec(data: Vec<u8>) -> i64 {
    crate::perf_stats!(PERF_BYTES_ALLOCS += 1, PERF_BYTES_ALLOC_BYTES += data.len());
    crate::alloc_sites::record("bytes");
    let data_ptr = data.as_ptr();
    let data_len = data.len();
    let pooled = crate::runtime_core::pool::bytes_shell_pool_take();
    if !pooled.is_null() {
        let ptr = pooled as *mut PithBytes;
        // SAFETY: `pooled` is an unowned recycled `PithBytes` box.
        unsafe {
            (*ptr).data_ptr = data_ptr;
            (*ptr).data_len = data_len;
            (*ptr).data = data;
            (*ptr).owner = 0;
            (*ptr).rc = std::sync::atomic::AtomicU32::new(1);
            (*ptr).magic = BYTES_MAGIC;
        }
        return ptr as i64;
    }
    let ptr = Box::into_raw(Box::new(PithBytes {
        data_ptr,
        data_len,
        data,
        owner: 0,
        rc: std::sync::atomic::AtomicU32::new(1),
        magic: BYTES_MAGIC,
    }));
    ptr as i64
}

/// Build an immutable `PithBytes` view borrowing `data_ptr..data_ptr + data_len`
/// from `root`. Caller must have already retained `root`, and `root` must be a
/// root owner (`owner == 0`) so ownership stays flat at 1 level.
pub(crate) fn pith_bytes_view(root: i64, data_ptr: *const u8, data_len: usize) -> i64 {
    crate::perf_stats!(PERF_BYTES_ALLOCS += 1, PERF_BYTES_ALLOC_BYTES += 0);
    crate::alloc_sites::record("bytes");
    let pooled = crate::runtime_core::pool::bytes_shell_pool_take();
    if !pooled.is_null() {
        let ptr = pooled as *mut PithBytes;
        // SAFETY: `pooled` is an unowned recycled `PithBytes` box.
        unsafe {
            // Release any leftover backing capacity so this view never holds an unused Vec.
            if (*ptr).data.capacity() > 0 {
                (*ptr).data = Vec::new();
            }
            (*ptr).data_ptr = data_ptr;
            (*ptr).data_len = data_len;
            (*ptr).owner = root;
            (*ptr).rc = std::sync::atomic::AtomicU32::new(1);
            (*ptr).magic = BYTES_MAGIC;
        }
        return ptr as i64;
    }
    let ptr = Box::into_raw(Box::new(PithBytes {
        data_ptr,
        data_len,
        data: Vec::new(),
        owner: root,
        rc: std::sync::atomic::AtomicU32::new(1),
        magic: BYTES_MAGIC,
    }));
    ptr as i64
}

/// Build an immutable `PithBytes` with room for `len` bytes, which the caller writes before
/// anything reads them. Reuses both a pooled shell and its backing `Vec<u8>` allocation when
/// available. Returns `None` when there is no memory.
#[inline(always)]
fn bytes_with_room(len: usize) -> Option<i64> {
    crate::perf_stats!(PERF_BYTES_ALLOCS += 1, PERF_BYTES_ALLOC_BYTES += len);
    crate::alloc_sites::record("bytes");
    let pooled = if len > BYTES_SMALL_POOL_MAX_CAP && len <= BYTES_POOL_MAX_CAP {
        let large = crate::runtime_core::pool::bytes_large_shell_pool_take();
        if !large.is_null() {
            large
        } else {
            crate::runtime_core::pool::bytes_shell_pool_take()
        }
    } else {
        crate::runtime_core::pool::bytes_shell_pool_take()
    };
    let mut shell = if pooled.is_null() {
        Box::new(PithBytes {
            data_ptr: std::ptr::null(),
            data_len: 0,
            data: Vec::new(),
            owner: 0,
            rc: std::sync::atomic::AtomicU32::new(1),
            magic: BYTES_MAGIC,
        })
    } else {
        // SAFETY: `pooled` is an unowned recycled `PithBytes` box with empty `data`.
        unsafe { Box::from_raw(pooled as *mut PithBytes) }
    };
    shell.data.try_reserve_exact(len).ok()?;
    shell.data_ptr = shell.data.as_ptr();
    shell.data_len = len;
    shell.owner = 0;
    shell.rc = std::sync::atomic::AtomicU32::new(1);
    shell.magic = BYTES_MAGIC;
    Some(Box::into_raw(shell) as i64)
}

/// Build an immutable `PithBytes` by populating a recycled `Vec<u8>` from a
/// pooled shell when available. On `Err`, returns the cleared shell to the pool
/// so errors avoid heap churn.
pub(crate) fn pith_bytes_build_with<E>(
    f: impl FnOnce(&mut Vec<u8>) -> Result<(), E>,
) -> Result<i64, E> {
    let large = crate::runtime_core::pool::bytes_large_shell_pool_take();
    let pooled = if !large.is_null() {
        large
    } else {
        crate::runtime_core::pool::bytes_shell_pool_take()
    };
    let mut shell = if pooled.is_null() {
        Box::new(PithBytes {
            data_ptr: std::ptr::null(),
            data_len: 0,
            data: Vec::new(),
            owner: 0,
            rc: std::sync::atomic::AtomicU32::new(1),
            magic: BYTES_MAGIC,
        })
    } else {
        // SAFETY: `pooled` is an unowned recycled `PithBytes` box with empty `data`.
        unsafe { Box::from_raw(pooled as *mut PithBytes) }
    };
    shell.data.clear();
    match f(&mut shell.data) {
        Ok(()) => {
            crate::perf_stats!(
                PERF_BYTES_ALLOCS += 1,
                PERF_BYTES_ALLOC_BYTES += shell.data.len()
            );
            crate::alloc_sites::record("bytes");
            shell.data_ptr = shell.data.as_ptr();
            shell.data_len = shell.data.len();
            shell.owner = 0;
            shell.rc = std::sync::atomic::AtomicU32::new(1);
            shell.magic = BYTES_MAGIC;
            Ok(Box::into_raw(shell) as i64)
        }
        Err(err) => {
            shell.data.clear();
            shell.data_ptr = std::ptr::null();
            shell.data_len = 0;
            shell.owner = 0;
            shell.magic = 0;
            if !crate::quarantine::on() {
                let cap = shell.data.capacity();
                if cap > BYTES_POOL_MAX_CAP {
                    shell.data = Vec::new();
                }
                let raw = Box::into_raw(shell) as *mut u8;
                let kept = if cap > BYTES_SMALL_POOL_MAX_CAP && cap <= BYTES_POOL_MAX_CAP {
                    if crate::runtime_core::pool::bytes_large_shell_pool_return(raw) {
                        true
                    } else {
                        // SAFETY: `raw` was not accepted by the large pool; shrink and try small pool.
                        unsafe { (*(raw as *mut PithBytes)).data = Vec::new() };
                        crate::runtime_core::pool::bytes_shell_pool_return(raw)
                    }
                } else {
                    crate::runtime_core::pool::bytes_shell_pool_return(raw)
                };
                if !kept {
                    // SAFETY: pool did not accept `raw`, so reclaim the box.
                    unsafe { drop(Box::from_raw(raw as *mut PithBytes)) };
                }
            }
            Err(err)
        }
    }
}

/// Build an immutable `PithBytes` copying from `slice`.
pub(crate) fn pith_bytes_from_slice(slice: &[u8]) -> i64 {
    pith_bytes_from_two(slice, &[])
}

/// Build an immutable `PithBytes` copying from `first` and then from `second`.
#[inline(always)]
fn pith_bytes_from_two(first: &[u8], second: &[u8]) -> i64 {
    // two slices are shorter than `usize::MAX` together
    let Some(handle) = bytes_with_room(first.len() + second.len()) else {
        crate::failure::fail_static("out of memory for bytes");
    };
    // SAFETY: `handle` is a new object with room for both, and nothing else has it.
    unsafe {
        let room = (*(handle as *mut PithBytes)).data.as_mut_ptr();
        std::ptr::copy_nonoverlapping(first.as_ptr(), room, first.len());
        std::ptr::copy_nonoverlapping(second.as_ptr(), room.add(first.len()), second.len());
    }
    handle
}

/// New bytes for Pith code to write, before anything reads them.
#[no_mangle]
pub extern "C" fn pith_bytes_new(length: i64) -> i64 {
    usize::try_from(length)
        .ok()
        .and_then(bytes_with_room)
        .unwrap_or_else(|| crate::failure::fail_static("out of memory for bytes"))
}

/// The largest storage that is kept for a later `ByteBuffer`.
const STORAGE_POOL_MAX: i64 = 16384;

/// Storage that an earlier `ByteBuffer` of this thread left, whose first word is its size,
/// or null.
#[no_mangle]
pub extern "C" fn pith_storage_take() -> *mut u8 {
    crate::runtime_core::pool::storage_pool_take()
}

/// Keep the storage of a `ByteBuffer` for a later one, or free it.
///
/// # Safety
/// `start` must be the start of `size` bytes from `malloc`, 8 at least, that nothing uses.
#[no_mangle]
pub unsafe extern "C" fn pith_storage_keep(start: *mut u8, size: i64) {
    // SAFETY: Caller hands over the storage, which has room for a word.
    unsafe {
        if size <= STORAGE_POOL_MAX && !crate::quarantine::on() {
            start.cast::<i64>().write_unaligned(size);
            if crate::runtime_core::pool::storage_pool_return(start) {
                return;
            }
        }
        libc::free(start.cast());
    }
}

/// Bytes that own the storage of a `ByteBuffer`: `size` bytes, of which `count` are written.
///
/// # Safety
/// As for `pith_storage_keep`, with `count` bytes that are written.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_adopt(start: *mut u8, count: i64, size: i64) -> i64 {
    // SAFETY: `Vec` frees its memory with the system allocator, which is `malloc`'s.
    pith_bytes_from_vec(unsafe { Vec::from_raw_parts(start, count as usize, size as usize) })
}

#[inline(always)]
fn release_bytes_rc<const HOOKED: bool>(b: &PithBytes) -> bool {
    let prev = crate::runtime_core::count_release(&b.rc);
    if prev > 1 {
        return false;
    }
    if prev == 0 {
        if HOOKED {
            crate::quarantine::over_release(crate::quarantine::Kind::Bytes);
        }
        // over-release: put the count back and leave the object alone
        // rather than double-freeing
        b.rc.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return false;
    }
    acquire_last_count!(b.rc);
    true
}

/// One more owner of this bytes object.
///
/// # Safety
/// handle must be a valid PithBytes handle or garbage (the magic check
/// rejects garbage).
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_retain(handle: i64) {
    if crate::switches::any(BYTES_RC_HOOKS) {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { bytes_retain_hooked(handle) };
    }
    // SAFETY: `handle` is validated by `with_bytes_obj_mode` before bumping its refcount.
    unsafe {
        with_bytes_obj_mode::<false, _>(handle, crate::quarantine::Op::Retain, |b| {
            crate::runtime_core::count_retain(&b.rc);
        });
    }
}

#[cold]
#[inline(never)]
unsafe fn bytes_retain_hooked(handle: i64) {
    crate::perf::perf_rc_op(crate::perf::RC_BYTES_RETAIN);
    // SAFETY: `handle` is validated by `with_bytes_obj_mode` before bumping its refcount.
    unsafe {
        with_bytes_obj_mode::<true, _>(handle, crate::quarantine::Op::Retain, |b| {
            crate::runtime_core::count_retain(&b.rc);
        });
    }
}

/// Drop one owner; the last release frees the object and its storage.
///
/// # Safety
/// handle must be a valid PithBytes handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_release(handle: i64) {
    if crate::switches::any(BYTES_RC_HOOKS) {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { bytes_release_hooked(handle) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { bytes_release_impl::<false>(handle) };
}

#[cold]
#[inline(never)]
unsafe fn bytes_release_hooked(handle: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { bytes_release_impl::<true>(handle) };
}

#[inline(always)]
unsafe fn bytes_release_impl<const HOOKED: bool>(handle: i64) {
    if HOOKED {
        crate::perf::perf_rc_op(crate::perf::RC_BYTES_RELEASE);
    }
    // SAFETY: `handle` is validated by `with_bytes_obj_mode`; the shared borrow
    // ends before any mutation or deallocation below.
    let should_free = unsafe {
        with_bytes_obj_mode::<HOOKED, _>(
            handle,
            crate::quarantine::Op::Release,
            release_bytes_rc::<HOOKED>,
        )
    }
    .unwrap_or(false);
    if !should_free {
        return;
    }
    // SAFETY: Last reference was released and no borrow of `ptr` remains live.
    unsafe { bytes_free_last::<HOOKED>(handle as *mut PithBytes) };
}

#[inline(never)]
unsafe fn bytes_free_last<const HOOKED: bool>(ptr: *mut PithBytes) {
    if HOOKED {
        crate::perf_count(&crate::PERF_BYTES_FREES, 1);
    }
    // SAFETY: Last reference was released and no borrow of `ptr` remains live.
    let owner = unsafe {
        let owner = (*ptr).owner;
        (*ptr).owner = 0;
        // scrub the magic so stale handles fail the validity check
        (*ptr).magic = 0;
        let mut recycled = false;
        if !HOOKED || !crate::quarantine::on() {
            let cap = (*ptr).data.capacity();
            (*ptr).data_ptr = std::ptr::null();
            (*ptr).data_len = 0;
            if cap > BYTES_SMALL_POOL_MAX_CAP && cap <= BYTES_POOL_MAX_CAP {
                (*ptr).data.clear();
                if crate::runtime_core::pool::bytes_large_shell_pool_return(ptr as *mut u8) {
                    recycled = true;
                } else {
                    (*ptr).data = Vec::new();
                    recycled = crate::runtime_core::pool::bytes_shell_pool_return(ptr as *mut u8);
                }
            } else {
                if cap > BYTES_POOL_MAX_CAP {
                    (*ptr).data = Vec::new();
                } else {
                    (*ptr).data.clear();
                }
                recycled = crate::runtime_core::pool::bytes_shell_pool_return(ptr as *mut u8);
            }
        }
        if !recycled {
            if HOOKED {
                crate::quarantine::free_box(
                    ptr,
                    std::ptr::addr_of_mut!((*ptr).magic),
                    crate::quarantine::Kind::Bytes,
                );
            } else {
                drop(Box::from_raw(ptr));
            }
        }
        owner
    };
    if owner != 0 {
        // SAFETY: `owner` is the flat root `PithBytes` (always `owner == 0`) retained
        // when this view was created, so release depth is at most 1.
        unsafe { bytes_release_impl::<HOOKED>(owner) };
    }
}

