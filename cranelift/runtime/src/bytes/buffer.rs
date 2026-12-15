//! Mutable single-owner `PithByteBuffer` operations.

use super::{pith_bytes_from_slice, pith_bytes_from_vec, with_bytes};
use crate::ffi_util::{with_cstr_bytes, write_result, ResultPair};
use std::mem::ManuallyDrop;

/// Magic word for PithByteBuffer ("PBUF")
pub const BYTE_BUFFER_MAGIC: u32 = 0x50425546;
/// Maximum `Vec<u8>` capacity retained inside a pooled `PithByteBuffer`.
const BYTE_BUFFER_POOL_MAX_CAP: usize = 4096;

/// Mutable single-owner byte buffer with explicit `#[repr(C)]` raw `Vec<u8>`
/// parts pinned at offsets 0, 8, 16 so Cranelift can inline `write_word`.
#[repr(C)]
pub(crate) struct PithByteBuffer {
    pub(crate) data_ptr: *mut u8,
    pub(crate) data_len: usize,
    pub(crate) data_cap: usize,
    magic: u32,
}

/// Layout facts the codegen's inlined `byte_buffer_write_word` fast path reads
/// directly, exported via `abi`.
pub const BYTE_BUFFER_DATA_PTR_OFFSET: i32 = std::mem::offset_of!(PithByteBuffer, data_ptr) as i32;
pub const BYTE_BUFFER_DATA_LEN_OFFSET: i32 = std::mem::offset_of!(PithByteBuffer, data_len) as i32;
pub const BYTE_BUFFER_DATA_CAP_OFFSET: i32 = std::mem::offset_of!(PithByteBuffer, data_cap) as i32;
pub const BYTE_BUFFER_MAGIC_OFFSET: i32 = std::mem::offset_of!(PithByteBuffer, magic) as i32;
pub const BYTE_BUFFER_HANDLE_ALIGN: i64 = std::mem::align_of::<PithByteBuffer>() as i64;

impl PithByteBuffer {
    #[inline(always)]
    fn from_vec(v: Vec<u8>) -> Self {
        let mut v = ManuallyDrop::new(v);
        PithByteBuffer {
            data_ptr: v.as_mut_ptr(),
            data_len: v.len(),
            data_cap: v.capacity(),
            magic: BYTE_BUFFER_MAGIC,
        }
    }

    #[inline(always)]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: `(data_ptr, data_len)` are valid `Vec<u8>` raw parts (`data_ptr` is non-null).
        unsafe { std::slice::from_raw_parts(self.data_ptr, self.data_len) }
    }

    #[inline(always)]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `(data_ptr, data_len)` are valid exclusively-owned `Vec<u8>` raw parts.
        unsafe { std::slice::from_raw_parts_mut(self.data_ptr, self.data_len) }
    }

    #[inline(always)]
    fn clear(&mut self) {
        self.data_len = 0;
    }

    #[inline(always)]
    fn with_vec<R>(&mut self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        // SAFETY: `(data_ptr, data_len, data_cap)` are exclusively owned `Vec<u8>` raw parts.
        let mut v = ManuallyDrop::new(unsafe {
            Vec::from_raw_parts(self.data_ptr, self.data_len, self.data_cap)
        });
        let result = f(&mut v);
        self.data_ptr = v.as_mut_ptr();
        self.data_len = v.len();
        self.data_cap = v.capacity();
        result
    }

    #[inline(always)]
    fn take_vec(&mut self) -> Vec<u8> {
        let mut empty = ManuallyDrop::new(Vec::<u8>::new());
        let ptr = std::mem::replace(&mut self.data_ptr, empty.as_mut_ptr());
        let len = std::mem::replace(&mut self.data_len, 0);
        let cap = std::mem::replace(&mut self.data_cap, 0);
        // SAFETY: `(ptr, len, cap)` were valid exclusively owned `Vec<u8>` raw parts.
        unsafe { Vec::from_raw_parts(ptr, len, cap) }
    }

    #[inline(always)]
    fn drop_backing(&mut self) {
        if self.data_cap > 0 {
            drop(self.take_vec());
        } else {
            self.data_len = 0;
        }
    }
}

impl Drop for PithByteBuffer {
    fn drop(&mut self) {
        self.drop_backing();
    }
}

// SAFETY: `magic` is a `u32` field inside `PithByteBuffer` scrubbed to 0 before free.
unsafe impl crate::handle_registry::MagicHandle for PithByteBuffer {
    const MAGIC: u32 = BYTE_BUFFER_MAGIC;
    #[inline(always)]
    fn magic_ptr(ptr: *const Self) -> *const u32 {
        // SAFETY: Field projection only; caller verifies alignment before reading.
        unsafe { std::ptr::addr_of!((*ptr).magic) }
    }
}

/// Validate `handle` as a `PithByteBuffer` and borrow it mutably for the duration of `f`.
#[inline(always)]
unsafe fn with_byte_buffer_mut<R>(
    handle: i64,
    f: impl FnOnce(&mut PithByteBuffer) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { crate::handle_registry::with_handle_mut::<PithByteBuffer, R>(handle as *const (), f) }
}

/// Validate `handle` as a `PithByteBuffer` and borrow its accumulated bytes
/// read-only for the duration of `f`. Returns `None` on invalid/stale handles.
///
/// # Safety
/// `handle` must be a valid `PithByteBuffer` handle or garbage, and not
/// concurrently mutated during `f`.
#[inline(always)]
pub(crate) unsafe fn with_byte_buffer_slice<R>(
    handle: i64,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        crate::handle_registry::with_handle_ref::<PithByteBuffer, R>(handle as *const (), |buf| {
            f(buf.as_slice())
        })
    }
}

/// Free a byte buffer: single-owner lifecycle, no refcount. After this
/// call the handle is dead and fails the magic check.
///
/// # Safety
/// handle must be a valid PithByteBuffer or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_free(handle: i64) {
    // SAFETY: Validates handle and scrubs magic before freeing; borrow ends before `free_box`.
    let valid = unsafe {
        with_byte_buffer_mut(handle, |buf| {
            // scrub the magic so a stale handle fails the validity check instead
            // of touching freed memory
            buf.magic = 0;
        })
    }
    .is_some();
    if !valid {
        return;
    }
    crate::perf_count(&crate::PERF_BYTE_BUFFER_FREES, 1);
    let ptr = handle as *mut PithByteBuffer;
    // SAFETY: Handle was validated, its magic is scrubbed, and no borrow remains live.
    unsafe {
        if !crate::quarantine::on() {
            if (*ptr).data_cap > BYTE_BUFFER_POOL_MAX_CAP {
                (*ptr).drop_backing();
            } else {
                (*ptr).clear();
            }
            if crate::runtime_core::pool::byte_buffer_pool_return(ptr as *mut u8) {
                return;
            }
        }
        let magic = std::ptr::addr_of_mut!((*ptr).magic);
        crate::quarantine::free_box(ptr, magic, crate::quarantine::Kind::ByteBuffer);
    }
}

/// Allocate a fresh byte buffer.
#[no_mangle]
pub extern "C" fn pith_byte_buffer_new() -> i64 {
    crate::perf_stats!(PERF_BYTE_BUFFER_NEWS += 1);
    let pooled = crate::runtime_core::pool::byte_buffer_pool_take();
    if !pooled.is_null() {
        let ptr = pooled as *mut PithByteBuffer;
        // SAFETY: `pooled` is an unowned recycled `PithByteBuffer` box with cleared `data`.
        unsafe {
            (*ptr).clear();
            (*ptr).magic = BYTE_BUFFER_MAGIC;
        }
        return ptr as i64;
    }
    let ptr = Box::into_raw(Box::new(PithByteBuffer::from_vec(Vec::new())));
    ptr as i64
}

#[no_mangle]
pub extern "C" fn pith_byte_buffer_with_capacity(capacity: i64) -> i64 {
    let cap = if capacity > 0 { capacity as usize } else { 0 };
    crate::perf_stats!(PERF_BYTE_BUFFER_NEWS += 1);
    let pooled = crate::runtime_core::pool::byte_buffer_pool_take();
    if !pooled.is_null() {
        let ptr = pooled as *mut PithByteBuffer;
        // SAFETY: `pooled` is an unowned recycled `PithByteBuffer` box.
        let ok = unsafe {
            (*ptr).clear();
            if cap > (*ptr).data_cap {
                (*ptr).with_vec(|v| v.try_reserve(cap).is_ok())
            } else {
                true
            }
        };
        if !ok {
            let _ = crate::runtime_core::pool::byte_buffer_pool_return(pooled);
            crate::failure::fail_static("byte buffer capacity allocation failed");
        }
        // SAFETY: `pooled` is exclusively owned and reserved.
        unsafe { (*ptr).magic = BYTE_BUFFER_MAGIC };
        return ptr as i64;
    }
    let mut data = Vec::new();
    if cap > 0 && data.try_reserve(cap).is_err() {
        crate::failure::fail_static("byte buffer capacity allocation failed");
    }
    let ptr = Box::into_raw(Box::new(PithByteBuffer::from_vec(data)));
    ptr as i64
}

/// Append `bytes` to `buffer`, copying directly into spare capacity on the fast
/// path and outlining growth to `append_bytes_to_buf_grow`.
#[inline(always)]
fn append_slice_to_buf(buffer: &mut PithByteBuffer, bytes: &[u8]) {
    let n = bytes.len();
    if let Some(new_len) = buffer.data_len.checked_add(n) {
        if new_len <= buffer.data_cap {
            if n > 0 {
                // SAFETY: `n > 0` and `new_len <= data_cap` imply `data_ptr` points to a
                // live backing allocation with at least `n` writable spare bytes starting at
                // `data_len`; `buffer` is exclusively borrowed, so `bytes` cannot overlap.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        buffer.data_ptr.add(buffer.data_len),
                        n,
                    );
                }
                buffer.data_len = new_len;
            }
            return;
        }
    }
    append_bytes_to_buf_grow(buffer, bytes);
}

#[cold]
#[inline(never)]
fn append_bytes_to_buf_grow(buffer: &mut PithByteBuffer, bytes: &[u8]) {
    let ok = buffer.with_vec(|v| {
        if v.try_reserve(bytes.len()).is_err() {
            return false;
        }
        v.extend_from_slice(bytes);
        true
    });
    if !ok {
        crate::failure::fail_static("byte buffer allocation failed");
    }
}

#[cold]
#[inline(never)]
fn byte_buffer_write_byte_grow(buffer: &mut PithByteBuffer, byte: u8) {
    let ok = buffer.with_vec(|v| {
        if v.try_reserve(1).is_err() {
            return false;
        }
        v.push(byte);
        true
    });
    if !ok {
        crate::failure::fail_static("byte buffer allocation failed");
    }
}

/// append `bytes` to `buffer`, returning the count appended (`0` for an empty
/// slice, which is a success).
#[inline(always)]
fn append_bytes_to_buf(buffer: &mut PithByteBuffer, bytes: &[u8]) -> ResultPair {
    crate::perf_stats!(
        PERF_BYTE_BUFFER_WRITES += 1,
        PERF_BYTE_BUFFER_WRITE_BYTES += bytes.len(),
    );
    append_slice_to_buf(buffer, bytes);
    crate::ffi_util::result_ok(bytes.len() as i64)
}

#[cold]
#[inline(never)]
fn invalid_buffer_result(builtin: &str) -> ResultPair {
    write_result(builtin, Err("invalid buffer handle".to_string()))
}

#[cold]
#[inline(never)]
fn invalid_value_result(builtin: &str, what: &str) -> ResultPair {
    write_result(builtin, Err(format!("invalid {what}")))
}

/// append a `Bytes` value to a buffer, as a result pair holding the count or
/// the failure's reason: an invalid buffer handle or an invalid bytes value.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write(handle: i64, data: i64) -> ResultPair {
    // SAFETY: `handle` (`PithByteBuffer`) and `data` (`PithBytes`) are distinct handle
    // types validated before borrowing.
    let result = unsafe {
        with_byte_buffer_mut(handle, |buffer| {
            with_bytes(data, |bytes| append_bytes_to_buf(buffer, bytes))
        })
    };
    match result {
        None => invalid_buffer_result("byte_buffer_write"),
        Some(None) => invalid_value_result("byte_buffer_write", "bytes value"),
        Some(Some(pair)) => pair,
    }
}

/// append a string's bytes to a buffer, as a result pair holding the count or
/// the failure's reason: an invalid buffer handle or an invalid string.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_string_utf8(handle: i64, s: *const i8) -> ResultPair {
    // SAFETY: `handle` (`PithByteBuffer`) and `s` (C string) are distinct and validated
    // before borrowing.
    let result = unsafe {
        with_byte_buffer_mut(handle, |buffer| {
            with_cstr_bytes(s, |bytes| append_bytes_to_buf(buffer, bytes))
        })
    };
    match result {
        None => invalid_buffer_result("byte_buffer_write_string_utf8"),
        Some(None) => invalid_value_result("byte_buffer_write_string_utf8", "string"),
        Some(Some(pair)) => pair,
    }
}

/// Format a signed 64-bit integer as base-10 ASCII straight into `buffer`
/// without allocating an intermediate string.
const DIGIT_PAIRS: &[u8; 200] = b"00010203040506070809\
10111213141516171819\
20212223242526272829\
30313233343536373839\
40414243444546474849\
50515253545556575859\
60616263646566676869\
70717273747576777879\
80818283848586878889\
90919293949596979899";

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_int(handle: i64, value: i64) -> ResultPair {
    let mut digits = [0u8; 24];
    let mut pos = digits.len();
    let mut mag = value.unsigned_abs();
    while mag >= 100 {
        let idx = ((mag % 100) as usize) * 2;
        mag /= 100;
        pos -= 2;
        digits[pos] = DIGIT_PAIRS[idx];
        digits[pos + 1] = DIGIT_PAIRS[idx + 1];
    }
    if mag >= 10 {
        let idx = (mag as usize) * 2;
        pos -= 2;
        digits[pos] = DIGIT_PAIRS[idx];
        digits[pos + 1] = DIGIT_PAIRS[idx + 1];
    } else {
        pos -= 1;
        digits[pos] = b'0' + mag as u8;
    }
    if value < 0 {
        pos -= 1;
        digits[pos] = b'-';
    }
    let formatted = &digits[pos..];
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before mutating.
    match unsafe { with_byte_buffer_mut(handle, |buffer| append_bytes_to_buf(buffer, formatted)) } {
        Some(pair) => pair,
        None => invalid_buffer_result("byte_buffer_write_int"),
    }
}

#[inline(always)]
fn byte_buffer_write_byte_impl(buffer: &mut PithByteBuffer, value: i64) -> i64 {
    if !(0..=255).contains(&value) {
        return 0;
    }
    crate::perf_stats!(PERF_BYTE_BUFFER_WRITES += 1, PERF_BYTE_BUFFER_WRITE_BYTES += 1);
    if buffer.data_len < buffer.data_cap {
        // SAFETY: `data_len < data_cap`, so `data_ptr + data_len` is writable spare capacity.
        unsafe { *buffer.data_ptr.add(buffer.data_len) = value as u8 };
        buffer.data_len += 1;
        return 1;
    }
    byte_buffer_write_byte_grow(buffer, value as u8);
    1
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_byte(handle: i64, value: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before mutating.
    unsafe { with_byte_buffer_mut(handle, |buf| byte_buffer_write_byte_impl(buf, value)) }
        .unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_copy_within_impl(buffer: &mut PithByteBuffer, src: i64, len: i64) -> i64 {
    if src < 0 || len < 0 || (src as usize) >= buffer.data_len {
        return 0;
    }
    let src = src as usize;
    let len = len as usize;
    buffer.with_vec(|data| {
        if data.try_reserve(len).is_err() {
            return 0;
        }
        crate::perf_stats!(PERF_BYTE_BUFFER_WRITES += 1, PERF_BYTE_BUFFER_WRITE_BYTES += len);
        if src.checked_add(len).is_some_and(|end| end <= data.len()) {
            data.extend_from_within(src..src + len);
        } else {
            let mut remaining = len;
            while remaining > 0 {
                let avail = data.len() - src;
                let n = avail.min(remaining);
                data.extend_from_within(src..src + n);
                remaining -= n;
            }
        }
        1
    })
}

/// Append `len` bytes copied from `src` within this same buffer.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_copy_within(handle: i64, src: i64, len: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before mutating.
    unsafe { with_byte_buffer_mut(handle, |buf| byte_buffer_copy_within_impl(buf, src, len)) }
        .unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_write_range_impl(
    buffer: &mut PithByteBuffer,
    data: &[u8],
    start: i64,
    len: i64,
) -> i64 {
    if start < 0 || len < 0 {
        return 0;
    }
    let start = start as usize;
    let len = len as usize;
    let Some(end) = start.checked_add(len) else {
        return 0;
    };
    if end > data.len() {
        return 0;
    }
    crate::perf_stats!(PERF_BYTE_BUFFER_WRITES += 1, PERF_BYTE_BUFFER_WRITE_BYTES += len);
    append_slice_to_buf(buffer, &data[start..end]);
    1
}

/// Append `len` bytes of `src` starting at `start`.
///
/// # Safety
/// handle must be a valid PithByteBuffer and src a valid PithBytes, or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_range(handle: i64, src: i64, start: i64, len: i64) -> i64 {
    // SAFETY: `handle` (`PithByteBuffer`) and `src` (`PithBytes`) are distinct handle
    // types validated before borrowing.
    unsafe {
        with_byte_buffer_mut(handle, |buffer| {
            with_bytes(src, |data| byte_buffer_write_range_impl(buffer, data, start, len))
        })
    }
    .flatten()
    .unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_write_word_impl(buffer: &mut PithByteBuffer, word: i64, count: i64) -> i64 {
    if !(1..=8).contains(&count) {
        return 0;
    }
    crate::perf_stats!(
        PERF_BYTE_BUFFER_WRITES += 1,
        PERF_BYTE_BUFFER_WRITE_BYTES += count as usize,
    );
    let ok = buffer.with_vec(|data| {
        if data.try_reserve(8).is_err() {
            return false;
        }
        let len = data.len();
        // SAFETY: `try_reserve(8)` ensures 8 bytes of spare capacity at `len`, and
        // `1 <= count <= 8`, so `len + count` bytes are initialized.
        unsafe {
            std::ptr::write_unaligned(
                data.as_mut_ptr().add(len).cast::<[u8; 8]>(),
                (word as u64).to_le_bytes(),
            );
            data.set_len(len + count as usize);
        }
        true
    });
    if ok { 1 } else { 0 }
}

/// Append the low `count` bytes of `word`, least significant first.
///
/// # Safety
/// handle must be a valid PithByteBuffer or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_word(handle: i64, word: i64, count: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before mutating.
    unsafe { with_byte_buffer_mut(handle, |buf| byte_buffer_write_word_impl(buf, word, count)) }
        .unwrap_or(0)
}

/// Extract the accumulated bytes (moving the storage, no copy).
///
/// # Safety
/// handle must be a valid PithByteBuffer or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_take_bytes(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before borrowing.
    unsafe { with_byte_buffer_mut(handle, |buf| pith_bytes_from_vec(buf.take_vec())) }.unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_bytes(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before copying its bytes.
    unsafe { with_byte_buffer_mut(handle, |buf| pith_bytes_from_slice(buf.as_slice())) }.unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_string_impl(buffer: &mut PithByteBuffer) -> *mut i8 {
    let slice = buffer.as_slice();
    if slice.is_empty() {
        return crate::pith_cstring_empty();
    }
    crate::pith_copy_bytes_to_cstring(slice)
}

/// Copy the accumulated bytes into a fresh pith string, verbatim.
///
/// # Safety
/// handle must be a valid PithByteBuffer or garbage (returns an empty string for garbage).
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_string(handle: i64) -> *mut i8 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before reading.
    unsafe { with_byte_buffer_mut(handle, byte_buffer_string_impl) }
        .unwrap_or_else(crate::pith_cstring_empty)
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_len(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before reading its length.
    unsafe { with_byte_buffer_mut(handle, |buf| buf.data_len as i64) }.unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_get_impl(buffer: &mut PithByteBuffer, index: i64) -> i64 {
    if index < 0 {
        return 0;
    }
    buffer.as_slice().get(index as usize).copied().unwrap_or(0) as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_get(handle: i64, index: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before reading.
    unsafe { with_byte_buffer_mut(handle, |buf| byte_buffer_get_impl(buf, index)) }.unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_set_impl(buffer: &mut PithByteBuffer, index: i64, value: i64) -> i64 {
    if index < 0 || !(0..=255).contains(&value) {
        return 0;
    }
    let idx = index as usize;
    let slice = buffer.as_mut_slice();
    if idx >= slice.len() {
        return 0;
    }
    slice[idx] = value as u8;
    1
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_set(handle: i64, index: i64, value: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before mutating.
    unsafe { with_byte_buffer_mut(handle, |buf| byte_buffer_set_impl(buf, index, value)) }
        .unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_clear(handle: i64) {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before clearing.
    unsafe { with_byte_buffer_mut(handle, |buf| buf.clear()) };
}
