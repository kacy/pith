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
        struct VecGuard<'a> {
            buf: &'a mut PithByteBuffer,
            v: ManuallyDrop<Vec<u8>>,
        }

        impl Drop for VecGuard<'_> {
            #[inline(always)]
            fn drop(&mut self) {
                self.buf.data_ptr = self.v.as_mut_ptr();
                self.buf.data_len = self.v.len();
                self.buf.data_cap = self.v.capacity();
            }
        }

        // SAFETY: `(data_ptr, data_len, data_cap)` are exclusively owned `Vec<u8>` raw parts.
        let v = ManuallyDrop::new(unsafe {
            Vec::from_raw_parts(self.data_ptr, self.data_len, self.data_cap)
        });
        let mut guard = VecGuard { buf: self, v };
        f(&mut guard.v)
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

/// Validate `handle` as a `PithByteBuffer` and borrow it read-only for the duration of `f`.
#[inline(always)]
unsafe fn with_byte_buffer_ref<R>(
    handle: i64,
    f: impl FnOnce(&PithByteBuffer) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { crate::handle_registry::with_handle_ref::<PithByteBuffer, R>(handle as *const (), f) }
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
    unsafe { with_byte_buffer_ref(handle, |buf| f(buf.as_slice())) }
}

/// Validate `handle` as a `PithByteBuffer` and borrow its backing `Vec<u8>`
/// mutably for the duration of `f`, writing back updated raw parts before
/// returning. Returns `None` on invalid/stale handles.
///
/// # Safety
/// `handle` must be a valid `PithByteBuffer` handle or garbage, and not
/// concurrently accessed during `f`.
#[inline(always)]
pub(crate) unsafe fn with_byte_buffer_vec<R>(
    handle: i64,
    f: impl FnOnce(&mut Vec<u8>) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_byte_buffer_mut(handle, |buf| buf.with_vec(f)) }
}

/// Validate `handle` as a `PithByteBuffer` and take ownership of its backing
/// `Vec<u8>`, leaving the buffer empty so the `Vec` can be moved to a blocking
/// pool thread without sending the raw handle across threads.
///
/// # Safety
/// `handle` must be a valid `PithByteBuffer` handle or garbage, and not
/// concurrently accessed.
#[inline(always)]
pub(crate) unsafe fn take_byte_buffer_vec(handle: i64) -> Option<Vec<u8>> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_byte_buffer_mut(handle, |buf| buf.take_vec()) }
}

/// Restore a `Vec<u8>` back into `handle` after a blocking-pool operation.
/// Returns `true` if `handle` was valid, `false` otherwise (dropping `v`).
///
/// # Safety
/// `handle` must be a valid `PithByteBuffer` handle or garbage, and not
/// concurrently accessed.
#[inline(always)]
pub(crate) unsafe fn restore_byte_buffer_vec(handle: i64, v: Vec<u8>) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        with_byte_buffer_mut(handle, |buf| {
            buf.drop_backing();
            let mut v = ManuallyDrop::new(v);
            buf.data_ptr = v.as_mut_ptr();
            buf.data_len = v.len();
            buf.data_cap = v.capacity();
        })
    }
    .is_some()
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
            if !crate::runtime_core::pool::byte_buffer_pool_return(pooled) {
                // SAFETY: `ptr` is an exclusively owned `Box<PithByteBuffer>` taken from
                // the pool with valid backing `Vec` raw parts and `magic == 0`.
                unsafe {
                    drop(Box::from_raw(ptr));
                }
            }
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

/// The eight decimal digits of `n`, most significant first in memory, for
/// `n < 100_000_000`. All eight come out of one word: split into two halves of
/// four digits, those into four pairs and those into eight digits, each split
/// a multiply by the reciprocal that is exact for the values it can meet.
#[inline(always)]
fn eight_digits(n: u64) -> u64 {
    const ZEROS: u64 = 0x3030_3030_3030_3030;
    let halves = (n / 10_000) | ((n % 10_000) << 32);
    let hundreds = ((halves * 10_486) >> 20) & 0x0000_007f_0000_007f;
    let pairs = hundreds | ((halves - 100 * hundreds) << 16);
    let tens = ((pairs * 103) >> 10) & 0x000f_000f_000f_000f;
    ZEROS + (tens | ((pairs - 10 * tens) << 8))
}

/// Append `value` in base 10 and return how many bytes that took.
#[inline(always)]
fn append_int_to_buf(buffer: &mut PithByteBuffer, value: i64) -> usize {
    /// Room for a sign and three words of digits.
    const MOST: usize = 25;
    if buffer.data_cap - buffer.data_len < MOST {
        reserve_spare(buffer, MOST);
    }
    // SAFETY: `MOST` bytes are spare past `data_len`, the writes below stay
    // inside them, and `buffer` is exclusively borrowed.
    let start = unsafe { buffer.data_ptr.add(buffer.data_len) };
    let mut written = 0usize;
    let mut put = |word: u64, count: usize| {
        // SAFETY: as above: at most one byte, then three times eight.
        unsafe { start.add(written).cast::<[u8; 8]>().write_unaligned(word.to_le_bytes()) };
        written += count;
    };
    if value < 0 {
        put(b'-' as u64, 1);
    }
    let magnitude = value.unsigned_abs();
    // the first word without its leading zeros, keeping one digit for a zero
    let mut leading = |n: u64| {
        let digits = eight_digits(n);
        let zeros = ((digits - 0x3030_3030_3030_3030) | 1 << 63).trailing_zeros() / 8;
        put(digits >> (zeros * 8), 8 - zeros as usize);
    };
    const WORD: u64 = 100_000_000;
    if magnitude < WORD {
        leading(magnitude);
    } else if magnitude < WORD * WORD {
        leading(magnitude / WORD);
        put(eight_digits(magnitude % WORD), 8);
    } else {
        leading(magnitude / (WORD * WORD));
        put(eight_digits(magnitude / WORD % WORD), 8);
        put(eight_digits(magnitude % WORD), 8);
    }
    crate::perf_stats!(
        PERF_BYTE_BUFFER_WRITES += 1,
        PERF_BYTE_BUFFER_WRITE_BYTES += written,
    );
    buffer.data_len += written;
    written
}

/// Make room for at least `more` bytes past the end.
#[cold]
#[inline(never)]
fn reserve_spare(buffer: &mut PithByteBuffer, more: usize) {
    if !buffer.with_vec(|v| v.try_reserve(more).is_ok()) {
        crate::failure::fail_static("byte buffer allocation failed");
    }
}

/// Append a signed 64-bit integer in base 10, without a string in between.
///
/// # Safety
/// handle must be a valid PithByteBuffer or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_int(handle: i64, value: i64) -> ResultPair {
    // SAFETY: `handle` is validated by `with_byte_buffer_mut` before mutating.
    match unsafe { with_byte_buffer_mut(handle, |buffer| append_int_to_buf(buffer, value)) } {
        Some(written) => crate::ffi_util::result_ok(written as i64),
        None => invalid_buffer_result("byte_buffer_write_int"),
    }
}

/// The bytes JSON has to escape in `word`, eight bytes of text: a control byte,
/// a quote or a backslash sets the top bit of its byte. A borrow can also flag
/// a byte above a real hit but never one below it, so the lowest flag is real.
#[inline(always)]
fn json_escapes(word: u64) -> u64 {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let quote = word ^ (LOW * b'"' as u64);
    let slash = word ^ (LOW * b'\\' as u64);
    ((word.wrapping_sub(LOW * 0x20) & !word)
        | (quote.wrapping_sub(LOW) & !quote)
        | (slash.wrapping_sub(LOW) & !slash))
        & HIGH
}

/// How JSON writes a byte it has to escape, and how long that is.
#[inline(always)]
fn json_escape(byte: u8) -> (u64, usize) {
    let short = |c: u8| (u64::from_le_bytes([b'\\', c, 0, 0, 0, 0, 0, 0]), 2);
    match byte {
        b'"' | b'\\' => short(byte),
        b'\n' => short(b'n'),
        b'\r' => short(b'r'),
        b'\t' => short(b't'),
        _ => {
            let hex = |digit: u8| b"0123456789abcdef"[(digit & 15) as usize];
            let escape = [b'\\', b'u', b'0', b'0', hex(byte >> 4), hex(byte), 0, 0];
            (u64::from_le_bytes(escape), 6)
        }
    }
}

/// The last word of `text`, padded with zeros, when `at..` holds less than one.
#[inline(always)]
fn last_word(text: &[u8], at: usize) -> u64 {
    let left = text.len() - at;
    if let Some(last) = text.last_chunk::<8>() {
        // the eight bytes that end the text, with those before `at` shifted out
        return match left {
            0 => 0,
            _ => u64::from_le_bytes(*last) >> ((8 - left) * 8),
        };
    }
    let rest = &text[at..];
    match (rest.first_chunk::<4>(), rest.last_chunk::<4>()) {
        // two halves that overlap in the middle, where they agree
        (Some(head), Some(tail)) => {
            u32::from_le_bytes(*head) as u64
                | (u32::from_le_bytes(*tail) as u64) << ((left - 4) * 8)
        }
        _ => rest.iter().rev().fold(0, |word, &b| word << 8 | b as u64),
    }
}

/// Append `text` with what JSON escapes escaped, between the low `lead_len`
/// bytes of `lead` and the low `trail_len` bytes of `trail`, and return how
/// many bytes that took. `ByteBuffer.write_json_text` is this function.
///
/// One pass finds the escapes and copies the text: each word is written as it
/// is and tested after, and a hit moves back to the byte that has to change.
#[inline(always)]
fn append_json_text(
    buffer: &mut PithByteBuffer,
    text: &[u8],
    (lead, lead_len): (u64, usize),
    (trail, trail_len): (u64, usize),
) -> usize {
    /// What may be written past the text itself: `lead`, `trail`, one escape
    /// and the unused end of a word.
    const EXTRA: usize = 32;
    let from = buffer.data_len;
    if buffer.data_cap - from < text.len() + EXTRA {
        reserve_spare(buffer, text.len() + EXTRA);
    }
    // `len` is where the next byte goes, and past it there is always room for
    // the rest of the text and `EXTRA - 8` bytes more
    let put = |buffer: &mut PithByteBuffer, len: usize, word: u64| {
        // SAFETY: eight bytes are spare past `len`, as above, and `buffer` is
        // exclusively borrowed.
        unsafe {
            let slot = buffer.data_ptr.add(len).cast::<[u8; 8]>();
            slot.write_unaligned(word.to_le_bytes());
        }
    };
    put(buffer, from, lead);
    let mut len = from + lead_len;
    let mut at = 0;
    loop {
        let word = match text[at..].first_chunk::<8>() {
            Some(word) => u64::from_le_bytes(*word),
            None => last_word(text, at),
        };
        let left = text.len() - at;
        put(buffer, len, word);
        let hits = json_escapes(word);
        let plain = (hits.trailing_zeros() / 8) as usize;
        // padding past the end reads as control bytes, which are not there
        if plain >= left {
            len += left;
            break;
        }
        len += plain;
        at += plain;
        if plain < 8 {
            let (escape, escape_len) = json_escape(text[at]);
            put(buffer, len, escape);
            len += escape_len;
            at += 1;
            buffer.data_len = len;
            if buffer.data_cap - len < text.len() - at + EXTRA {
                reserve_spare(buffer, text.len() - at + EXTRA);
            }
        }
    }
    put(buffer, len, trail);
    len += trail_len;
    buffer.data_len = len;
    let written = len - from;
    crate::perf_stats!(
        PERF_BYTE_BUFFER_WRITES += 1,
        PERF_BYTE_BUFFER_WRITE_BYTES += written,
    );
    written
}

/// Append a string as JSON writes it: `append_json_text`, or -1 for a bad
/// handle or a length outside 0..=8. A null string is an empty one.
///
/// # Safety
/// `handle` must be a valid PithByteBuffer or garbage, and `s` null or a valid
/// null-terminated string.
#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_write_json_text(
    handle: i64,
    s: *const i8,
    lead: i64,
    lead_len: i64,
    trail: i64,
    trail_len: i64,
) -> i64 {
    if !(0..=8).contains(&lead_len) || !(0..=8).contains(&trail_len) {
        return -1;
    }
    let lead = (lead as u64, lead_len as usize);
    let trail = (trail as u64, trail_len as usize);
    let s = if s.is_null() { crate::pith_cstring_empty() as *const i8 } else { s };
    // SAFETY: `handle` is validated before mutating, and `s` is a valid C
    // string per the caller, distinct from the buffer.
    unsafe {
        with_byte_buffer_mut(handle, |buffer| {
            with_cstr_bytes(s, |text| append_json_text(buffer, text, lead, trail) as i64)
        })
    }
    .flatten()
    .unwrap_or(-1)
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
    // SAFETY: `handle` is validated by `with_byte_buffer_ref` before copying its bytes.
    unsafe { with_byte_buffer_ref(handle, |buf| pith_bytes_from_slice(buf.as_slice())) }.unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_string_impl(buffer: &PithByteBuffer) -> *mut i8 {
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
    // SAFETY: `handle` is validated by `with_byte_buffer_ref` before reading.
    unsafe { with_byte_buffer_ref(handle, byte_buffer_string_impl) }
        .unwrap_or_else(crate::pith_cstring_empty)
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_len(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_ref` before reading its length.
    unsafe { with_byte_buffer_ref(handle, |buf| buf.data_len as i64) }.unwrap_or(0)
}

#[inline(always)]
fn byte_buffer_get_impl(buffer: &PithByteBuffer, index: i64) -> i64 {
    if index < 0 {
        return 0;
    }
    buffer.as_slice().get(index as usize).copied().unwrap_or(0) as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_byte_buffer_get(handle: i64, index: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_byte_buffer_ref` before reading.
    unsafe { with_byte_buffer_ref(handle, |buf| byte_buffer_get_impl(buf, index)) }.unwrap_or(0)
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
