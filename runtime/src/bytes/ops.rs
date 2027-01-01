//! Immutable `Bytes` operations, raw codegen word loads/stores, and RNG helpers.

use super::{
    pith_bytes_from_slice, pith_bytes_from_two, pith_bytes_from_vec, pith_bytes_retain,
    pith_bytes_view, with_bytes, with_bytes2, with_bytes_obj, PithBytes,
};
use crate::ffi_util::with_cstr_bytes;
use crate::strings::search::{find_any_from, find_from};

#[inline(always)]
fn bytes_from_slice(bytes: &[u8]) -> i64 {
    pith_bytes_from_slice(bytes)
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_from_string_utf8(s: *const i8) -> i64 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, bytes_from_slice) }
        .unwrap_or_else(|| pith_bytes_from_vec(Vec::new()))
}

#[inline(always)]
fn bytes_to_string_utf8_impl(data: &[u8]) -> *mut i8 {
    if std::str::from_utf8(data).is_err() {
        return std::ptr::null_mut();
    }
    crate::pith_copy_bytes_to_cstring(data)
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_to_string_utf8(handle: i64) -> *mut i8 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, bytes_to_string_utf8_impl) }.unwrap_or(std::ptr::null_mut())
}

#[inline(always)]
fn bytes_substring_utf8_impl(data: &[u8], start: i64, end: i64) -> *mut i8 {
    let len = data.len() as i64;
    // an inverted range is empty, not reversed: clamping `end` up to `start`
    // matches pith_cstring_substring and `slice` of a list. swapping the two
    // instead would hand back bytes the caller never asked for, which for a
    // parser walking a buffer is wrong data rather than no data.
    let start_idx = start.max(0).min(len);
    let end_idx = end.max(start_idx).min(len);
    let slice = &data[start_idx as usize..end_idx as usize];
    if std::str::from_utf8(slice).is_err() {
        return std::ptr::null_mut();
    }
    crate::pith_copy_bytes_to_cstring(slice)
}

/// Slice a byte range and decode it as UTF-8 in one step, returning a
/// pith C-string (null on invalid UTF-8). This avoids the intermediate
/// Bytes handle that `slice` then `to_string_utf8` would allocate and
/// register, a real cost in tight scanning loops (json, csv).
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_substring_utf8(handle: i64, start: i64, end: i64) -> *mut i8 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_substring_utf8_impl(data, start, end)) }
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_len(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| data.len() as i64) }.unwrap_or(0)
}

/// The data pointer of a bytes handle, or 0 for a handle `pith_bytes_ref`
/// refuses. The typed json decoder the compiler generates reads its input
/// through this pointer with `pith_load_u8`, checking every index against
/// the length itself, so the handle is tested once per decode rather than
/// once per byte. The codegen inlines both; these are what a build without
/// the inline fast paths (quarantine, sanitizers) calls.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_data_ptr(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before reading its data pointer.
    unsafe { with_bytes(handle, |data| data.as_ptr() as i64) }.unwrap_or(0)
}

/// The byte at `ptr + idx`, unchecked: the caller holds the bytes alive
/// and has compared `idx` against their length (see `pith_bytes_data_ptr`).
/// The wider forms read 2, 4 or 8 bytes there as one little-endian
/// integer, zero-extended, with no alignment asked of the address.
///
/// # Safety
/// The bytes `ptr + idx` up to the width must be readable.
#[no_mangle]
pub unsafe extern "C" fn pith_load_u8(ptr: i64, idx: i64) -> i64 {
    // SAFETY: Caller guarantees the byte at `ptr + idx` is readable.
    unsafe { *(ptr as *const u8).offset(idx as isize) as i64 }
}

/// # Safety
/// As `pith_load_u8`.
#[no_mangle]
pub unsafe extern "C" fn pith_load_u16(ptr: i64, idx: i64) -> i64 {
    // SAFETY: Caller guarantees 2 bytes at `ptr + idx` are readable.
    let raw = unsafe { std::ptr::read_unaligned((ptr as *const u8).offset(idx as isize) as *const u16) };
    u16::from_le(raw) as i64
}

/// # Safety
/// As `pith_load_u8`.
#[no_mangle]
pub unsafe extern "C" fn pith_load_u32(ptr: i64, idx: i64) -> i64 {
    // SAFETY: Caller guarantees 4 bytes at `ptr + idx` are readable.
    let raw = unsafe { std::ptr::read_unaligned((ptr as *const u8).offset(idx as isize) as *const u32) };
    u32::from_le(raw) as i64
}

/// # Safety
/// As `pith_load_u8`.
#[no_mangle]
pub unsafe extern "C" fn pith_load_u64(ptr: i64, idx: i64) -> i64 {
    // SAFETY: Caller guarantees 8 bytes at `ptr + idx` are readable.
    let raw = unsafe { std::ptr::read_unaligned((ptr as *const u8).offset(idx as isize) as *const u64) };
    u64::from_le(raw) as i64
}

/// Store the low byte of `value` at `ptr + off`. The wider forms store 2, 4 or 8
/// bytes there, the mirrors of the loads above.
///
/// # Safety
/// The bytes from `ptr + off` up to the width must be writable.
#[no_mangle]
pub unsafe extern "C" fn pith_store_u8(ptr: i64, off: i64, value: i64) {
    // SAFETY: Caller guarantees the byte at `ptr + off` is writable.
    unsafe { *(ptr as *mut u8).offset(off as isize) = value as u8 };
}

/// # Safety
/// As `pith_store_u8`.
#[no_mangle]
pub unsafe extern "C" fn pith_store_u16(ptr: i64, off: i64, value: i64) {
    // SAFETY: Caller guarantees 2 bytes at `ptr + off` are writable.
    unsafe { std::ptr::write_unaligned((ptr as *mut u8).offset(off as isize) as *mut u16, value as u16) };
}

/// # Safety
/// As `pith_store_u8`.
#[no_mangle]
pub unsafe extern "C" fn pith_store_u32(ptr: i64, off: i64, value: i64) {
    // SAFETY: Caller guarantees 4 bytes at `ptr + off` are writable.
    unsafe { std::ptr::write_unaligned((ptr as *mut u8).offset(off as isize) as *mut u32, value as u32) };
}

/// Store `value` as the 8 bytes at `ptr + off`, the mirror of
/// `pith_load_u64`: the generated json decoder writes a struct slot whose
/// index it holds in a variable with it.
///
/// # Safety
/// The 8 bytes at `ptr + off` must be writable.
#[no_mangle]
pub unsafe extern "C" fn pith_store_u64(ptr: i64, off: i64, value: i64) {
    // SAFETY: Caller guarantees 8 bytes at `ptr + off` are writable.
    unsafe { std::ptr::write_unaligned((ptr as *mut u8).offset(off as isize) as *mut i64, value) };
}

/// A fresh counted string holding the `len` bytes at `ptr`, copied as
/// they are: no UTF-8 check and no escape decoding. The typed json decoder
/// mints a flat struct's string fields with it.
///
/// # Safety
/// `len` bytes at `ptr` must be readable.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_from_raw(ptr: i64, len: i64) -> i64 {
    if len <= 0 {
        return crate::pith_cstring_empty() as i64;
    }
    if len == 1 {
        // SAFETY: Caller guarantees 1 byte at `ptr` is readable.
        let b = unsafe { *(ptr as *const u8) };
        // SAFETY: `pith_chr_cstr` returns a static 1-byte string.
        return unsafe { crate::pith_chr_cstr(b as i64) as i64 };
    }
    // SAFETY: Caller guarantees `len` bytes at `ptr` are readable.
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    crate::pith_copy_bytes_to_cstring(slice) as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_is_empty(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    let is_empty = unsafe { with_bytes(handle, <[u8]>::is_empty) }.unwrap_or(true);
    i64::from(is_empty)
}

#[inline(always)]
fn bytes_get_impl(data: &[u8], idx: i64) -> i64 {
    if idx < 0 {
        return 0;
    }
    data.get(idx as usize).copied().unwrap_or(0) as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_get(handle: i64, idx: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_get_impl(data, idx)) }.unwrap_or(0)
}

#[cold]
#[inline(never)]
fn bytes_index_oob_fail(idx: i64, len: i64) -> ! {
    crate::failure::fail(format!(
        "bytes index out of bounds: {} for bytes of length {}",
        idx, len
    ))
}

#[cold]
#[inline(never)]
fn invalid_bytes_handle_exit() -> ! {
    runtime_fatal!("bytes indexing on invalid bytes handle");
}

#[inline(always)]
fn bytes_get_strict_impl(data: &[u8], idx: i64) -> i64 {
    let len = data.len() as i64;
    if idx < 0 || idx >= len {
        bytes_index_oob_fail(idx, len);
    }
    data[idx as usize] as i64
}

/// Strict indexed byte access for `bytes[i]`. Aborts with a structured
/// diagnostic on out-of-bounds instead of returning silent 0.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_get_strict(handle: i64, idx: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    match unsafe { with_bytes(handle, |data| bytes_get_strict_impl(data, idx)) } {
        Some(byte) => byte,
        None => invalid_bytes_handle_exit(),
    }
}

/// Minimum sub-slice length eligible for zero-copy view sharing.
const BYTES_SLICE_SHARE_MIN_LEN: usize = 256;
/// Maximum root-capacity-to-slice-length ratio before copying instead of pinning.
const BYTES_SLICE_MAX_PIN_RATIO: usize = 32;

enum SliceOutcome {
    ShareWhole,
    ShareView {
        root: i64,
        data_ptr: *const u8,
        data_len: usize,
    },
    Owned(i64),
}

#[inline(always)]
fn bytes_slice_impl(handle: i64, b: &PithBytes, start: i64, end: i64) -> SliceOutcome {
    let len = b.data_len as i64;
    // see the note in pith_bytes_substring_utf8: an inverted range is empty.
    let start_idx = start.max(0).min(len);
    let end_idx = end.max(start_idx).min(len);
    // bytes values are immutable, so the whole range can share the value
    if start_idx == 0 && end_idx == len {
        return SliceOutcome::ShareWhole;
    }
    let slice_len = (end_idx - start_idx) as usize;
    if slice_len == 0 {
        return SliceOutcome::Owned(pith_bytes_from_slice(&[]));
    }
    if slice_len >= BYTES_SLICE_SHARE_MIN_LEN {
        let (root, root_cap) = if b.owner == 0 {
            (handle, b.data.capacity().max(b.data_len))
        } else {
            // SAFETY: `b` is a live view holding a strong reference to `b.owner`.
            let cap = unsafe {
                with_bytes_obj(b.owner, |r| r.data.capacity().max(r.data_len))
            }
            .unwrap_or(usize::MAX);
            (b.owner, cap.max(b.data_len))
        };
        if root_cap <= slice_len.saturating_mul(BYTES_SLICE_MAX_PIN_RATIO) {
            // SAFETY: `start_idx <= end_idx <= b.data_len` and `b.data_ptr` covers `b.data_len`.
            let data_ptr = unsafe { b.data_ptr.add(start_idx as usize) };
            return SliceOutcome::ShareView {
                root,
                data_ptr,
                data_len: slice_len,
            };
        }
    }
    // SAFETY: `start_idx + slice_len <= b.data_len` and `b.data_ptr` covers `b.data_len` bytes.
    let slice = unsafe { std::slice::from_raw_parts(b.data_ptr.add(start_idx as usize), slice_len) };
    SliceOutcome::Owned(pith_bytes_from_slice(slice))
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_slice(handle: i64, start: i64, end: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes_obj` before reading its fields.
    match unsafe { with_bytes_obj(handle, |b| bytes_slice_impl(handle, b, start, end)) } {
        None => 0,
        Some(SliceOutcome::ShareWhole) => {
            // SAFETY: `handle` was just validated as a live `PithBytes`.
            unsafe { pith_bytes_retain(handle) };
            handle
        }
        Some(SliceOutcome::ShareView {
            root,
            data_ptr,
            data_len,
        }) => {
            // SAFETY: `root` is the flat root owner (`owner == 0`), kept alive by `handle`.
            unsafe { pith_bytes_retain(root) };
            pith_bytes_view(root, data_ptr, data_len)
        }
        Some(SliceOutcome::Owned(new_handle)) => new_handle,
    }
}

enum ConcatOutcome {
    ShareLeft,
    ShareRight,
    Owned(i64),
}

#[inline(always)]
fn bytes_concat_impl(a_data: &[u8], b_data: &[u8]) -> ConcatOutcome {
    // bytes values are immutable, so a concat with an empty side can share
    // the other one. a buffered reader concatenates each read onto what it
    // has cached, which is usually nothing.
    if a_data.is_empty() {
        return ConcatOutcome::ShareRight;
    }
    if b_data.is_empty() {
        return ConcatOutcome::ShareLeft;
    }
    ConcatOutcome::Owned(pith_bytes_from_two(a_data, b_data))
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_concat(a: i64, b: i64) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    match unsafe { with_bytes2(a, b, bytes_concat_impl) } {
        None => 0,
        Some(ConcatOutcome::ShareLeft) => {
            // SAFETY: `a` was just validated as a live `PithBytes`.
            unsafe { pith_bytes_retain(a) };
            a
        }
        Some(ConcatOutcome::ShareRight) => {
            // SAFETY: `b` was just validated as a live `PithBytes`.
            unsafe { pith_bytes_retain(b) };
            b
        }
        Some(ConcatOutcome::Owned(new_handle)) => new_handle,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_bytes_eq(a: i64, b: i64) -> i64 {
    if a == 0 && b == 0 {
        return 1;
    }
    // SAFETY: Both handles are validated by `with_bytes2` before comparing slices.
    let eq = unsafe { with_bytes2(a, b, |left, right| left == right) }.unwrap_or(false);
    i64::from(eq)
}

#[inline(never)]
fn constant_time_eq_impl(a_bytes: &[u8], b_bytes: &[u8]) -> i64 {
    if a_bytes.len() != b_bytes.len() {
        return 0;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a_bytes.iter().zip(b_bytes.iter()) {
        // Opaque barrier prevents LLVM from turning the XOR fold into a
        // short-circuiting branch on secret bytes.
        diff |= std::hint::black_box(x ^ y);
    }
    let diff = std::hint::black_box(diff);
    i64::from((u16::from(diff).wrapping_sub(1) >> 8) & 1)
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_constant_time_eq(a: i64, b: i64) -> i64 {
    // an invalid handle (null, or a freed/fabricated id) must never read as a
    // match: this is the primitive that gates every MAC, tag, and password
    // comparison. degrading a bad handle to an empty slice made two invalid
    // handles compare EQUAL (both len 0). fail closed instead. this branch is
    // on handle validity, not on secret content, so it leaks no timing about
    // the compared values.
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    unsafe { with_bytes2(a, b, constant_time_eq_impl) }.unwrap_or(0)
}

/// Maximum single secure-random draw (64 MiB): prevents an untrusted or buggy
/// caller from triggering an unrecoverable OOM abort in `vec![0; len]`.
pub(super) const MAX_SECURE_RANDOM_BYTES: i64 = 64 * 1024 * 1024;

#[no_mangle]
pub extern "C" fn pith_secure_random_bytes(count: i64) -> i64 {
    if !(0..=MAX_SECURE_RANDOM_BYTES).contains(&count) {
        return 0;
    }
    let len = count as usize;
    let mut out = Vec::new();
    if out.try_reserve_exact(len).is_err() {
        return 0;
    }
    out.resize(len, 0_u8);
    if len == 0 {
        return pith_bytes_from_vec(out);
    }

    if fill_secure_random(&mut out) {
        pith_bytes_from_vec(out)
    } else {
        0
    }
}

/// fill `out` from the kernel's random source. on linux that is one
/// `getrandom` call: opening `/dev/urandom` per request cost an open, a read
/// and a close, and the open and close contend on the process's fd table, so
/// 32 tasks minting trace ids spent most of their time there.
#[cfg(target_os = "linux")]
fn fill_secure_random(out: &mut [u8]) -> bool {
    let mut filled = 0;
    while filled < out.len() {
        // SAFETY: the pointer and length name the unfilled tail of `out`.
        let n = unsafe {
            libc::getrandom(
                out[filled..].as_mut_ptr() as *mut libc::c_void,
                out.len() - filled,
                0,
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        filled += n as usize;
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn fill_secure_random(out: &mut [u8]) -> bool {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(out))
        .is_ok()
}
#[inline(always)]
fn bytes_read_word_impl(data: &[u8], off: i64, count: i64) -> i64 {
    if off < 0 || !(1..=8).contains(&count) {
        return 0;
    }
    let off = off as usize;
    let count = count as usize;
    let Some(end) = off.checked_add(count) else {
        return 0;
    };
    if end > data.len() {
        return 0;
    }
    let mut le = [0u8; 8];
    le[..count].copy_from_slice(&data[off..end]);
    u64::from_le_bytes(le) as i64
}

/// Read `count` bytes at `off` as one little-endian integer, the mirror
/// of `write_word`. A word-at-a-time consumer (the xxhash kernel, the
/// bitstream refill) pays one call here instead of a byte loop. Returns 0
/// on a bad handle, a count outside 1..=8, or a range outside the bytes;
/// callers needing the zero-past-the-end tolerance check bounds first.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_read_word(handle: i64, off: i64, count: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_read_word_impl(data, off, count)) }.unwrap_or(0)
}

/// First byte offset at or after `start` where `needle` occurs in `handle`,
/// or -1 when absent, when `needle` is empty, or when either handle is invalid.
///
/// # Safety
/// handles must be valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_from(handle: i64, needle: i64, start: i64) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    let place = unsafe {
        with_bytes2(handle, needle, |data, needle| {
            if needle.is_empty() { None } else { find_from(data, needle, start.max(0) as usize) }
        })
    };
    place.flatten().map_or(-1, |at| at as i64)
}

#[inline(always)]
fn bytes_index_of_byte_from_impl(data: &[u8], byte: i64, start: i64) -> i64 {
    if !(0..=255).contains(&byte) {
        return -1;
    }
    let start_idx = start.max(0) as usize;
    if start_idx >= data.len() {
        return -1;
    }
    let rest = &data[start_idx..];
    // SAFETY: `memchr` reads only within `rest`'s valid length `rest.len()`.
    let found = unsafe {
        libc::memchr(
            rest.as_ptr() as *const std::ffi::c_void,
            byte as i32,
            rest.len(),
        )
    };
    if found.is_null() {
        -1
    } else {
        (start_idx + (found as usize - rest.as_ptr() as usize)) as i64
    }
}

/// First byte offset at or after `start` where `byte` (0..=255) occurs in
/// `handle`, or -1 when absent, out of range, or when `handle` is invalid.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_byte_from(handle: i64, byte: i64, start: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_index_of_byte_from_impl(data, byte, start)) }
        .unwrap_or(-1)
}

/// First byte offset at or after `start` where any byte of `needles` occurs in
/// `handle`, or -1 when absent, when `needles` is empty, or when either handle
/// is invalid.
///
/// # Safety
/// handles must be valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_any_from(
    handle: i64,
    needles: i64,
    start: i64,
) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    let place = unsafe { with_bytes2(handle, needles, |data, set| find_any_from(data, set, start.max(0) as usize)) };
    place.flatten().map_or(-1, |at| at as i64)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn count_byte_avx2(slice: &[u8], target: u8) -> usize {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi64, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
        _mm256_sad_epu8, _mm256_set1_epi8, _mm256_setzero_si256, _mm256_storeu_si256,
        _mm256_sub_epi8,
    };
    let needle = _mm256_set1_epi8(target as i8);
    let zero = _mm256_setzero_si256();
    let mut total_v = zero;
    let ptr = slice.as_ptr();
    let len = slice.len();
    let mut pos = 0usize;

    while pos + 64 <= len {
        let mut acc0 = zero;
        let mut acc1 = zero;
        let iters = ((len - pos) / 64).min(255);
        for _ in 0..iters {
            // SAFETY: `pos + 64 <= len` holds for every iteration in `0..iters`.
            let (c0, c1) = unsafe {
                (
                    _mm256_loadu_si256(ptr.add(pos) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i),
                )
            };
            acc0 = _mm256_sub_epi8(acc0, _mm256_cmpeq_epi8(c0, needle));
            acc1 = _mm256_sub_epi8(acc1, _mm256_cmpeq_epi8(c1, needle));
            pos += 64;
        }
        total_v = _mm256_add_epi64(total_v, _mm256_sad_epu8(acc0, zero));
        total_v = _mm256_add_epi64(total_v, _mm256_sad_epu8(acc1, zero));
    }

    let mut extra = 0usize;
    if pos + 32 <= len {
        // SAFETY: `pos + 32 <= len`.
        let c = unsafe { _mm256_loadu_si256(ptr.add(pos) as *const __m256i) };
        let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(c, needle)) as u32;
        extra += m.count_ones() as usize;
        pos += 32;
    }

    let mut lanes = [0u64; 4];
    // SAFETY: `lanes` is a 32-byte writable stack array.
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, total_v) };
    let mut total = (lanes[0] + lanes[1] + lanes[2] + lanes[3]) as usize + extra;

    if pos < len {
        let rem = &slice[pos..];
        if rem.len() >= 16 {
            total += count_byte_sse2(rem, target);
        } else {
            total += rem.iter().filter(|&&b| b == target).count();
        }
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
pub(super) fn count_byte_sse2(slice: &[u8], target: u8) -> usize {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi64, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_sad_epu8, _mm_set1_epi8,
        _mm_setzero_si128, _mm_storeu_si128, _mm_sub_epi8,
    };
    let needle = _mm_set1_epi8(target as i8);
    let zero = _mm_setzero_si128();
    let mut total_v = zero;
    let ptr = slice.as_ptr();
    let len = slice.len();
    let mut pos = 0usize;

    while pos + 16 <= len {
        let mut acc = zero;
        let iters = ((len - pos) / 16).min(255);
        for _ in 0..iters {
            // SAFETY: `pos + 16 <= len` holds for every iteration in `0..iters`.
            let c = unsafe { _mm_loadu_si128(ptr.add(pos) as *const __m128i) };
            acc = _mm_sub_epi8(acc, _mm_cmpeq_epi8(c, needle));
            pos += 16;
        }
        total_v = _mm_add_epi64(total_v, _mm_sad_epu8(acc, zero));
    }

    let mut lanes = [0u64; 2];
    // SAFETY: `lanes` is a 16-byte writable stack array.
    unsafe { _mm_storeu_si128(lanes.as_mut_ptr() as *mut __m128i, total_v) };
    let mut total = (lanes[0] + lanes[1]) as usize;
    for &b in &slice[pos..] {
        total += usize::from(b == target);
    }
    total
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
fn count_byte_neon(slice: &[u8], target: u8) -> usize {
    use std::arch::aarch64::{vaddlvq_u8, vceqq_u8, vdupq_n_u8, vld1q_u8, vsubq_u8};
    let needle = vdupq_n_u8(target);
    let zero = vdupq_n_u8(0);
    let ptr = slice.as_ptr();
    let len = slice.len();
    let mut pos = 0usize;
    let mut total = 0usize;

    while pos + 32 <= len {
        let mut acc0 = zero;
        let mut acc1 = zero;
        let iters = ((len - pos) / 32).min(255);
        for _ in 0..iters {
            // SAFETY: `pos + 32 <= len` holds for every iteration in `0..iters`.
            let (c0, c1) = unsafe { (vld1q_u8(ptr.add(pos)), vld1q_u8(ptr.add(pos + 16))) };
            acc0 = vsubq_u8(acc0, vceqq_u8(c0, needle));
            acc1 = vsubq_u8(acc1, vceqq_u8(c1, needle));
            pos += 32;
        }
        total += vaddlvq_u8(acc0) as usize + vaddlvq_u8(acc1) as usize;
    }
    if pos + 16 <= len {
        // SAFETY: `pos + 16 <= len`.
        let c = unsafe { vld1q_u8(ptr.add(pos)) };
        let acc = vsubq_u8(zero, vceqq_u8(c, needle));
        total += vaddlvq_u8(acc) as usize;
        pos += 16;
    }
    for &b in &slice[pos..] {
        total += usize::from(b == target);
    }
    total
}

#[inline(always)]
fn count_byte_slice(slice: &[u8], target: u8) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if slice.len() >= 64 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just verified on this CPU.
            return unsafe { count_byte_avx2(slice, target) };
        }
        if slice.len() >= 16 {
            // SAFETY: SSE2 is part of the x86_64 baseline.
            return unsafe { count_byte_sse2(slice, target) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if slice.len() >= 16 {
            // SAFETY: NEON is mandatory on all aarch64 targets.
            return unsafe { count_byte_neon(slice, target) };
        }
    }
    slice.iter().filter(|&&b| b == target).count()
}

#[inline(always)]
fn bytes_count_byte_range_impl(data: &[u8], byte: i64, start: i64, end: i64) -> i64 {
    if !(0..=255).contains(&byte) {
        return 0;
    }
    let len = data.len() as i64;
    let s = start.max(0).min(len) as usize;
    let e = end.max(s as i64).min(len) as usize;
    if s >= e {
        return 0;
    }
    count_byte_slice(&data[s..e], byte as u8) as i64
}

/// Count occurrences of `byte` (0..=255) inside clamped `handle[start..end)`.
/// Returns 0 on invalid handle, out-of-range byte, or empty/inverted range.
/// Uses batched 255-iteration AVX2/SSE2/NEON accumulation.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_count_byte_range(
    handle: i64,
    byte: i64,
    start: i64,
    end: i64,
) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe {
        with_bytes(handle, |data| {
            bytes_count_byte_range_impl(data, byte, start, end)
        })
    }
    .unwrap_or(0)
}

#[inline(always)]
fn bytes_window16(data: &[u8], off: i64) -> Option<&[u8]> {
    if off < 0 {
        return None;
    }
    let start = off as usize;
    let end = start.checked_add(16)?;
    data.get(start..end)
}

#[inline(always)]
fn bytes_mask_eq16_impl(data: &[u8], off: i64, byte: i64) -> i64 {
    if !(0..=255).contains(&byte) {
        return 0;
    }
    bytes_window16(data, off).map_or(0, |window| equal_bytes(window, byte as u8))
}

#[inline(always)]
fn equal_bytes(window: &[u8], byte: u8) -> i64 {
    let bits = window.iter().enumerate();
    bits.fold(0, |mask, (j, &b)| mask | i64::from(b == byte) << j)
}

/// Which of the 16 bytes at `start` are `byte`: bit `j` is set if the one at
/// `start + j` is. The codegen inlines this, as it does `pith_load_u8`.
///
/// # Safety
/// The 16 bytes from `start` on must be readable.
#[no_mangle]
pub unsafe extern "C" fn pith_mask_eq16(start: i64, byte: i64) -> i64 {
    // SAFETY: Caller guarantees that the 16 bytes are readable.
    let window = unsafe { (start as *const [u8; 16]).read() };
    equal_bytes(&window, byte as u8)
}

/// Which of 16 bytes JSON escapes in a text: bit `j` is set if byte `j` is a control byte, a
/// quote or a backslash. `low` has the first 8 of them, and the first byte of each word is
/// its lowest. The codegen inlines this, as it does `pith_mask_eq16`.
#[no_mangle]
pub extern "C" fn pith_json_mask16(low: i64, high: i64) -> i64 {
    let window = (low as u64 as u128 | (high as u64 as u128) << 64).to_le_bytes();
    let bits = window.iter().enumerate();
    bits.fold(0, |mask, (j, &b)| mask | i64::from(b < b' ' || b == b'"' || b == b'\\') << j)
}

/// How long a text is if the compiler knows it, as LLVM does for a short literal, or -1. The
/// codegen writes out the answer, and this is the one of a backend that never knows.
#[no_mangle]
pub extern "C" fn pith_known_length(_text: *const i8) -> i64 {
    -1
}

/// 16-bit mask over `handle[off..off + 16)` where bit `j` is set iff
/// `handle[off + j] == byte`. Returns 0 on invalid handle, out-of-bounds
/// window, or `byte` outside `0..=255`.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_mask_eq16(handle: i64, off: i64, byte: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_mask_eq16_impl(data, off, byte)) }.unwrap_or(0)
}

#[inline(always)]
fn bytes_mask_any4_16_impl(
    data: &[u8],
    off: i64,
    b0: i64,
    b1: i64,
    b2: i64,
    b3: i64,
) -> i64 {
    let Some(window) = bytes_window16(data, off) else {
        return 0;
    };
    let mut mask = 0i64;
    for (j, &b) in window.iter().enumerate() {
        let v = b as i64;
        if v == b0 || v == b1 || v == b2 || v == b3 {
            mask |= 1i64 << j;
        }
    }
    mask
}

/// 16-bit mask over `handle[off..off + 16)` where bit `j` is set iff
/// `handle[off + j]` equals any of `b0..=b3`. Returns 0 on invalid handle or
/// out-of-bounds window; any byte argument outside `0..=255` never matches.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_mask_any4_16(
    handle: i64,
    off: i64,
    b0: i64,
    b1: i64,
    b2: i64,
    b3: i64,
) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_mask_any4_16_impl(data, off, b0, b1, b2, b3)) }
        .unwrap_or(0)
}

#[inline(always)]
fn bytes_mask_lt16_impl(data: &[u8], off: i64, bound: i64) -> i64 {
    if bound <= 0 {
        return 0;
    }
    let Some(window) = bytes_window16(data, off) else {
        return 0;
    };
    if bound >= 256 {
        return 0xFFFF;
    }
    let limit = bound as u8;
    let mut mask = 0i64;
    for (j, &b) in window.iter().enumerate() {
        if b < limit {
            mask |= 1i64 << j;
        }
    }
    mask
}

/// 16-bit mask over `handle[off..off + 16)` where bit `j` is set iff
/// `handle[off + j] < bound`. Returns 0 on invalid handle, out-of-bounds
/// window, or `bound <= 0`; returns `0xFFFF` on valid in-bounds window when
/// `bound >= 256`.
///
/// # Safety
/// handle must be a valid PithBytes or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_mask_lt16(handle: i64, off: i64, bound: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(handle, |data| bytes_mask_lt16_impl(data, off, bound)) }.unwrap_or(0)
}
