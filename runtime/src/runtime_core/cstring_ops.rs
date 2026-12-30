//! C-string operations: concatenation & in-place append fusion, comparison,
//! byte `ord`/`chr`, and fast scalar-to-string formatters.

use super::cstring::{
    alloc_cstring_raw, cstring_alloc_size, cstring_alloc_size_checked, cstring_base,
    cstring_data_len, cstring_debug_no_free, cstring_layout, leak_scan_registry,
    pith_copy_bytes_to_cstring, pith_cstring_release, try_alloc_cstring, with_cstring_refcount,
    StaticChar, CSTRING_ALIGN, CSTRING_HEADER_SIZE, CSTRING_MAGIC, CSTRING_STATIC_MAGIC,
};
use crate::strings as string;
use std::mem::MaybeUninit;
use std::sync::atomic::Ordering;

// Verify the single-bit difference between heap and static magic that
// `join_cstr_len` relies on to test both in one compare.
const _: () = assert!(CSTRING_MAGIC & 1 == 0 && CSTRING_STATIC_MAGIC == (CSTRING_MAGIC | 1));

/// Maximum decimal byte length of any `i64` (`"-9223372036854775808"`).
const MAX_I64_TEXT_LEN: usize = 20;

/// Fast inline byte length of a non-null C string for concat/append paths:
/// reads the 16-byte header length directly when `s` is an 8-aligned heap or
/// static literal string, falling back out of line to `pith_cstring_len` for
/// raw/foreign C strings (and quarantined freed strings).
#[inline(always)]
unsafe fn join_cstr_len(s: *const i8) -> usize {
    let addr = s as usize;
    if addr >= CSTRING_HEADER_SIZE && addr % CSTRING_ALIGN == 0 {
        // SAFETY: `addr >= CSTRING_HEADER_SIZE` and 8-aligned; volatile probe
        // matches `cstring_header_len` so LLVM cannot assume literal headers are writable.
        let base = unsafe { (s as *const u8).sub(CSTRING_HEADER_SIZE) };
        let magic = unsafe { std::ptr::read_volatile(base as *const u32) };
        if (magic & !1) == CSTRING_MAGIC {
            // SAFETY: Magic matched `CSTRING_MAGIC` or `CSTRING_STATIC_MAGIC`.
            return unsafe { cstring_data_len(base) };
        }
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { join_cstr_len_slow(s) }
}

#[cold]
#[inline(never)]
unsafe fn join_cstr_len_slow(s: *const i8) -> usize {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { string::pith_cstring_len(s) as usize }
}

/// Unhooked header lookup for `pith_cstring_append_many` when quarantine is off
/// (avoids the quarantine miss probe on literal/non-heap bases).
#[inline(always)]
unsafe fn cstring_base_unhooked(s: *const i8) -> Option<*mut u8> {
    let addr = s as usize;
    if addr < CSTRING_HEADER_SIZE || addr % CSTRING_ALIGN != 0 {
        return None;
    }
    // SAFETY: `addr >= CSTRING_HEADER_SIZE` and 8-aligned; probe the header magic.
    let base = unsafe { (s as *const u8).sub(CSTRING_HEADER_SIZE) as *mut u8 };
    let magic = unsafe { std::ptr::read_volatile(base as *const u32) };
    if magic != CSTRING_MAGIC {
        return None;
    }
    Some(base)
}

#[cold]
#[inline(never)]
fn append_debug_blocks_inplace() -> bool {
    cstring_debug_no_free() || leak_scan_registry().is_some()
}

#[no_mangle]
pub unsafe extern "C" fn pith_concat_cstr(a: *const i8, b: *const i8) -> *mut i8 {
    if a.is_null() {
        return if b.is_null() {
            std::ptr::null_mut()
        } else {
            // SAFETY: Preconditions forwarded from caller.
            unsafe { pith_strdup(b) }
        };
    }
    if b.is_null() {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { pith_strdup(a) };
    }

    // SAFETY: Both `a` and `b` are non-null valid C strings per caller contract.
    let len_a = unsafe { join_cstr_len(a) };
    let len_b = unsafe { join_cstr_len(b) };
    let total = len_a
        .checked_add(len_b)
        // panic-guard: combined string length exceeding usize::MAX cannot be allocated safely
        .expect("pith_concat_cstr: combined string length overflow");
    let result = alloc_cstring_raw(total);
    // SAFETY: `a` and `b` are valid for `len_a` and `len_b` readable bytes, and
    // `result` is a fresh non-overlapping buffer of at least `len_a + len_b + 1` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(a, result, len_a);
        std::ptr::copy_nonoverlapping(b, result.add(len_a), len_b);
    }
    result
}

/// The most strings one `pith_concat_cstr_many` call joins. The consumer
/// splits a longer chain into calls of at most this many.
pub const CONCAT_MANY_MAX: usize = 8;

/// The first argument of the two join calls holds the part count in its low
/// byte. Above that, bit `i` is set when part `i` is an Int to be written in
/// decimal instead of a string, which is how `"id=" + n.to_string()` joins
/// without first making a string for the number.
pub const JOIN_INT_SHIFT: u32 = 8;

/// Whether part `i` of a join is an Int, going by the call's Int bits.
#[inline(always)]
fn join_part_is_int(ints: u64, i: usize) -> bool {
    ints >> i & 1 != 0
}

/// Format `n` in decimal right-aligned at the end of `buf`, returning its byte
/// length `len` (`1..=MAX_I64_TEXT_LEN`). Bytes
/// `buf[MAX_I64_TEXT_LEN - len .. MAX_I64_TEXT_LEN]` are initialized on return.
#[inline(always)]
fn format_int_right_aligned(n: i64, buf: &mut [MaybeUninit<u8>; MAX_I64_TEXT_LEN]) -> usize {
    let mut v = n.unsigned_abs();
    let mut pos = MAX_I64_TEXT_LEN;
    while v >= 100 {
        let pair = DIGIT_PAIRS[(v % 100) as usize];
        v /= 100;
        pos -= 2;
        buf[pos].write(pair[0]);
        buf[pos + 1].write(pair[1]);
    }
    if v >= 10 {
        let pair = DIGIT_PAIRS[v as usize];
        pos -= 2;
        buf[pos].write(pair[0]);
        buf[pos + 1].write(pair[1]);
    } else {
        pos -= 1;
        buf[pos].write(b'0' + v as u8);
    }
    if n < 0 {
        pos -= 1;
        buf[pos].write(b'-');
    }
    MAX_I64_TEXT_LEN - pos
}

/// Fill `lens` with the byte length of each part, formatting integer parts once
/// into `int_bufs`, and return their sum. A null string is empty. Inlined into
/// both join calls so the parts stay in the caller's array: handing them over
/// in a struct made the copy read back words that were still being stored.
#[inline(always)]
unsafe fn measure_join_parts(
    parts: &[*const i8],
    ints: u64,
    lens: &mut [usize; CONCAT_MANY_MAX],
    int_bufs: &mut [[MaybeUninit<u8>; MAX_I64_TEXT_LEN]; CONCAT_MANY_MAX],
) -> usize {
    let mut total = 0usize;
    for (i, &part) in parts.iter().enumerate() {
        let len = if join_part_is_int(ints, i) {
            format_int_right_aligned(part as i64, &mut int_bufs[i])
        } else if part.is_null() {
            0
        } else {
            // SAFETY: Caller guarantees non-int, non-null parts are valid C strings.
            unsafe { join_cstr_len(part) }
        };
        lens[i] = len;
        total = total
            .checked_add(len)
            // panic-guard: combined join length exceeding usize::MAX cannot be allocated safely
            .expect("measure_join_parts: combined string length overflow");
    }
    total
}

/// Write every part, in order, into `dst`, whose length equals `sum(lens[..parts.len()])`.
/// Integer parts copy directly from `int_bufs` formatted during `measure_join_parts`.
#[inline(always)]
unsafe fn write_join_parts(
    parts: &[*const i8],
    ints: u64,
    lens: &[usize; CONCAT_MANY_MAX],
    int_bufs: &[[MaybeUninit<u8>; MAX_I64_TEXT_LEN]; CONCAT_MANY_MAX],
    mut dst: &mut [MaybeUninit<u8>],
) {
    for (i, &part) in parts.iter().enumerate() {
        let len = lens[i];
        let Some((slice, rest)) = dst.split_at_mut_checked(len) else {
            break;
        };
        if join_part_is_int(ints, i) {
            // SAFETY: `measure_join_parts` formatted `part as i64` right-aligned into
            // `int_bufs[i][MAX_I64_TEXT_LEN - len .. MAX_I64_TEXT_LEN]` (`1 <= len <= 20`),
            // which sits on the stack and cannot overlap `slice`.
            unsafe {
                let src = int_bufs[i]
                    .as_ptr()
                    .add(MAX_I64_TEXT_LEN - len)
                    .cast::<u8>();
                std::ptr::copy_nonoverlapping(src, slice.as_mut_ptr().cast::<u8>(), len);
            }
        } else if len > 0 {
            // SAFETY: Caller guarantees `part` has `len` readable bytes non-overlapping with `slice`.
            unsafe {
                std::ptr::copy_nonoverlapping(part as *const u8, slice.as_mut_ptr() as *mut u8, len)
            };
        }
        dst = rest;
    }
}

/// Split a join call's first argument into its part count, capped at `max`,
/// and its Int bits.
fn join_count_and_ints(packed: i64, max: usize) -> (usize, u64) {
    let count = ((packed & 0xff) as usize).min(max);
    let ints = (packed as u64 >> JOIN_INT_SHIFT) & ((1 << count) - 1);
    (count, ints)
}

/// Join the first `count` of up to eight parts into one fresh string, the
/// way a chain of `pith_concat_cstr` calls would, with one allocation and one
/// copy of each part instead of one per step. `count` is packed as
/// `JOIN_INT_SHIFT` describes. A null string part is empty; with every part a
/// null string the result is null, as `pith_concat_cstr(null, null)` is.
/// The consumer turns `a + b + c ...` into this.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn pith_concat_cstr_many(
    count: i64,
    s0: *const i8,
    s1: *const i8,
    s2: *const i8,
    s3: *const i8,
    s4: *const i8,
    s5: *const i8,
    s6: *const i8,
    s7: *const i8,
) -> *mut i8 {
    let (count, ints) = join_count_and_ints(count, CONCAT_MANY_MAX);
    let all = [s0, s1, s2, s3, s4, s5, s6, s7];
    let parts = &all[..count];
    if ints == 0 && parts.iter().all(|p| p.is_null()) {
        return std::ptr::null_mut();
    }
    let mut lens = [0usize; CONCAT_MANY_MAX];
    let mut int_bufs = [[MaybeUninit::<u8>::uninit(); MAX_I64_TEXT_LEN]; CONCAT_MANY_MAX];
    // SAFETY: Caller guarantees non-int, non-null parts are valid C strings.
    let total = unsafe { measure_join_parts(parts, ints, &mut lens, &mut int_bufs) };
    let result = alloc_cstring_raw(total);
    // SAFETY: `result` points to `total` freshly allocated writable bytes.
    let dst = unsafe {
        std::slice::from_raw_parts_mut(result as *mut MaybeUninit<u8>, total)
    };
    // SAFETY: Caller guarantees non-int, non-null parts are valid non-overlapping C strings.
    unsafe { write_join_parts(parts, ints, &lens, &int_bufs, dst) };
    result
}

/// The most parts one `pith_cstring_append_many` call adds to its base.
pub const APPEND_MANY_MAX: usize = CONCAT_MANY_MAX - 1;

/// The block of a string that nothing else has, large enough for another length. The header
/// and what fits of the text stay. `None` when there is no memory, and then the old block is
/// as it was.
#[inline(always)]
unsafe fn resize_block(header: *mut u8, len: usize, new_len: usize) -> Option<*mut u8> {
    let new_size = cstring_alloc_size_checked(new_len)?;
    if new_size == cstring_alloc_size(len) {
        return Some(header);
    }
    // SAFETY: the block was allocated with the layout for `len`, and only the caller has it.
    let moved = unsafe { std::alloc::realloc(header, cstring_layout(len), new_size) };
    (!moved.is_null()).then_some(moved)
}

/// Give a string that nothing else has another length. Its address can change. What fits of
/// the text stays, and so does the byte after it, which a caller that fills the string can have
/// written. `None` when there is no memory, and then the string is as it was.
///
/// # Safety
/// `text` must be a heap string with one count, which is the caller's.
pub(crate) unsafe fn try_resize_cstring(text: *mut i8, new_len: usize) -> Option<*mut i8> {
    // SAFETY: a heap string has its header in front of it, and the block of the result has
    // room for the header, `new_len` bytes and the zero after them.
    unsafe {
        let header = text.cast::<u8>().sub(CSTRING_HEADER_SIZE);
        let len = cstring_data_len(header);
        // the leak scan knows a string by its address
        let resized = if append_debug_blocks_inplace() {
            let fresh = try_alloc_cstring(new_len)?;
            std::ptr::copy_nonoverlapping(text, fresh, len.min(new_len) + 1);
            pith_cstring_release(text);
            fresh
        } else {
            let header = resize_block(header, len, new_len)?;
            header.add(8).cast::<u64>().write(new_len as u64);
            header.add(CSTRING_HEADER_SIZE).cast::<i8>()
        };
        *resized.add(new_len) = 0;
        Some(resized)
    }
}

/// `base` followed by the first `count` of up to seven parts, for
/// `s = s + a + b ...` where `s` owns `base`. `count` is packed as
/// `JOIN_INT_SHIFT` describes, with bit 0 naming the first part after the
/// base. The call takes over the caller's count on `base`: the result
/// carries it, and `base` must not be released afterwards. When that count
/// is the only one, nothing else can see the string, so the parts are
/// written in place, reallocating only when the new length leaves the size
/// class (see `cstring_alloc_size`). A shared or literal base, or a part
/// that is the base itself, gets a fresh string and the base loses the
/// caller's count. A null part is empty.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn pith_cstring_append_many(
    count: i64,
    base: *const i8,
    s0: *const i8,
    s1: *const i8,
    s2: *const i8,
    s3: *const i8,
    s4: *const i8,
    s5: *const i8,
    s6: *const i8,
) -> *mut i8 {
    let (count, ints) = join_count_and_ints(count, APPEND_MANY_MAX);
    let all = [s0, s1, s2, s3, s4, s5, s6];
    let parts = &all[..count];
    let mut lens = [0usize; CONCAT_MANY_MAX];
    let mut int_bufs = [[MaybeUninit::<u8>::uninit(); MAX_I64_TEXT_LEN]; CONCAT_MANY_MAX];
    // SAFETY: Caller guarantees non-int, non-null parts are valid C strings.
    let added = unsafe { measure_join_parts(parts, ints, &mut lens, &mut int_bufs) };
    // a string part that is the base itself would be read while it grows
    let reads_base = parts
        .iter()
        .enumerate()
        .any(|(i, &part)| part == base && !join_part_is_int(ints, i));
    let switches = crate::switches::get();
    let base_header = if switches & crate::switches::QUARANTINE != 0 {
        // SAFETY: `base` is validated by `cstring_base` (with quarantine reporting).
        unsafe { cstring_base(base) }
    } else {
        // SAFETY: `base` is validated by `cstring_base_unhooked`.
        unsafe { cstring_base_unhooked(base) }
    };
    let header = base_header.filter(|&h| {
        // SAFETY: `h` was just validated as a live heap cstring header.
        let sole = unsafe { with_cstring_refcount(h, |rc| rc.load(Ordering::Acquire) == 1) };
        let debug_blocks = switches & crate::switches::CSTRING_DEBUG != 0
            && append_debug_blocks_inplace();
        sole && !reads_base && !debug_blocks
    });
    let Some(header) = header else {
        let packed = (count + 1) as i64 | (ints << (JOIN_INT_SHIFT + 1)) as i64;
        // SAFETY: Preconditions forwarded from caller.
        let fresh = unsafe { pith_concat_cstr_many(packed, base, s0, s1, s2, s3, s4, s5, s6) };
        // SAFETY: Caller transferred one refcount on `base` to this call.
        unsafe { pith_cstring_release(base) };
        return fresh;
    };
    // SAFETY: `header` is a validated sole-owned heap cstring header.
    let len = unsafe { cstring_data_len(header) };
    let Some(new_len) = len.checked_add(added) else {
        runtime_fatal!("invalid allocation layout");
    };
    // SAFETY: `header` is sole-owned, and its string has `len` bytes.
    let Some(header) = (unsafe { resize_block(header, len, new_len) }) else {
        runtime_fatal!("allocation failed");
    };
    // SAFETY: `header` is sole-owned with capacity for `CSTRING_HEADER_SIZE + new_len + 1` bytes.
    let (data, tail) = unsafe {
        let data = header.add(CSTRING_HEADER_SIZE) as *mut i8;
        let tail = std::slice::from_raw_parts_mut(
            (data as *mut MaybeUninit<u8>).add(len),
            added,
        );
        (data, tail)
    };
    // SAFETY: `reads_base` is false, so no part aliases `tail`, and lengths match `added`.
    unsafe { write_join_parts(parts, ints, &lens, &int_bufs, tail) };
    // SAFETY: `header` is sole-owned; write trailing NUL and updated byte length.
    unsafe {
        *data.add(new_len) = 0;
        (header.add(8) as *mut u64).write(new_len as u64);
    }
    data
}

pub unsafe fn pith_strdup(ptr: *const i8) -> *mut i8 {
    // SAFETY: Caller guarantees `ptr` is null or a valid NUL-terminated C string.
    unsafe { crate::ffi_util::with_cstr_bytes(ptr, pith_copy_bytes_to_cstring) }
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_eq(a: *const i8, b: *const i8) -> i64 {
    if a.is_null() && b.is_null() {
        return 1;
    }
    if a.is_null() || b.is_null() {
        return 0;
    }
    if std::ptr::eq(a, b) {
        return 1;
    }
    // most unequal pairs differ in the first byte, which settles it before
    // either length is taken. an empty string's first byte is its zero
    // terminator, so this holds for empty strings too.
    // SAFETY: Both pointers are non-null valid NUL-terminated C strings, so byte 0 is readable.
    if unsafe { *a != *b } {
        return 0;
    }
    // compare by length, then bytes. a heap string's length is one header
    // read, and a string holding a zero byte compares in full rather than
    // stopping at the zero.
    // SAFETY: Both pointers are non-null valid NUL-terminated C strings.
    unsafe { crate::ffi_util::with_cstr_bytes2(a, b, |sa, sb| (sa == sb) as i64) }.unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_ord_cstr(s: *const i8) -> i64 {
    if s.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees non-null `s` points to a readable NUL-terminated C string.
    let first = unsafe { *s };
    if first == 0 {
        return 0;
    }
    // a byte, 0 to 255, as `ord(s[i])` reads it (pith_cstring_byte_at).
    // widening the signed `i8` turned bytes from 128 up negative, so the same
    // byte read through a variable and through an index compared unequal.
    first as u8 as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_chr_cstr(n: i64) -> *mut i8 {
    // the string is static and never written: retain and release leave a
    // string with the literal magic alone.
    STATIC_CHARS[(n as u8) as usize].bytes.as_ptr() as *mut i8
}

/// One static string per byte value, so `chr` hands out a string instead of
/// allocating one. http code builds CR, LF and quotes with it per request.
pub(super) static STATIC_CHARS: [StaticChar; 256] = {
    let mut table = [StaticChar {
        magic: CSTRING_STATIC_MAGIC,
        zero: 0,
        len: 1,
        bytes: [0; 8],
    }; 256];
    let mut i = 0;
    while i < 256 {
        table[i].bytes[0] = i as u8;
        i += 1;
    }
    table
};

fn compare_bytes(sa: &[u8], sb: &[u8]) -> i64 {
    match sa.cmp(sb) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

unsafe fn compare(a: *const i8, b: *const i8) -> i64 {
    if a.is_null() && b.is_null() {
        return 0;
    }
    if a.is_null() {
        return -1;
    }
    if b.is_null() {
        return 1;
    }
    // compare the full bytes so a zero byte inside a string does not end
    // the compare; a string that is a prefix of the other sorts first
    // SAFETY: Both pointers are non-null valid NUL-terminated C strings.
    unsafe { crate::ffi_util::with_cstr_bytes2(a, b, compare_bytes) }.unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_lt(a: *const i8, b: *const i8) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    i64::from(unsafe { compare(a, b) } < 0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_lte(a: *const i8, b: *const i8) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    i64::from(unsafe { compare(a, b) } <= 0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_int_to_cstr(n: i64) -> *mut i8 {
    let len = int_text_len(n);
    let ptr = alloc_cstring_raw(len);
    // SAFETY: `ptr` points to `len` freshly allocated writable bytes.
    let dst =
        unsafe { std::slice::from_raw_parts_mut(ptr as *mut std::mem::MaybeUninit<u8>, len) };
    write_int_text(n, dst);
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn pith_uint_to_cstr(n: i64) -> *mut i8 {
    let len = uint_text_len(n as u64);
    let ptr = alloc_cstring_raw(len);
    // SAFETY: `ptr` points to `len` freshly allocated writable bytes.
    let dst =
        unsafe { std::slice::from_raw_parts_mut(ptr as *mut std::mem::MaybeUninit<u8>, len) };
    write_decimal_into(n as u64, dst);
    ptr
}

/// The number of digits `n` has in decimal.
#[inline]
fn uint_text_len(n: u64) -> usize {
    n.checked_ilog10().map_or(1, |d| d as usize + 1)
}

/// The number of bytes `n` takes in decimal, sign included.
#[inline]
pub(super) fn int_text_len(n: i64) -> usize {
    uint_text_len(n.unsigned_abs()) + usize::from(n < 0)
}

/// Write `n` in decimal into `dst`, whose length is `int_text_len(n)`.
#[inline(always)]
fn write_int_text(n: i64, dst: &mut [std::mem::MaybeUninit<u8>]) {
    write_decimal_into(n.unsigned_abs(), dst);
    if n < 0 {
        if let Some(first) = dst.first_mut() {
            first.write(b'-');
        }
    }
}

/// "00", "01" ... "99", end to end.
const DIGIT_PAIRS: [[u8; 2]; 100] = {
    let mut pairs = [[0u8; 2]; 100];
    let mut i = 0;
    while i < 100 {
        pairs[i] = [b'0' + (i / 10) as u8, b'0' + (i % 10) as u8];
        i += 1;
    }
    pairs
};

/// Write the digits of `n` right-aligned into `dst`. The caller measured the
/// number, so the digits go straight to their place: a number's text costs one
/// allocation and no copy. Two digits per step halve the chain of divisions
/// each digit waits on, which is what a conversion spends most of its time in.
#[inline(always)]
fn write_decimal_into(mut n: u64, mut dst: &mut [std::mem::MaybeUninit<u8>]) {
    while n >= 100 {
        let Some((rest, tail)) = dst.split_last_chunk_mut::<2>() else {
            return;
        };
        let pair = DIGIT_PAIRS[(n % 100) as usize];
        n /= 100;
        tail[0].write(pair[0]);
        tail[1].write(pair[1]);
        dst = rest;
    }
    if n >= 10 {
        if let Some((_, tail)) = dst.split_last_chunk_mut::<2>() {
            let pair = DIGIT_PAIRS[n as usize];
            tail[0].write(pair[0]);
            tail[1].write(pair[1]);
        }
    } else if let Some(last) = dst.last_mut() {
        last.write(b'0' + n as u8);
    }
}

pub(super) fn format_float(n: f64) -> String {
    if n == n.floor() && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let formatted = format!("{:.6}", n);
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

#[no_mangle]
pub extern "C" fn pith_float_to_cstr(n: f64) -> *mut i8 {
    pith_copy_bytes_to_cstring(format_float(n).as_bytes())
}

#[no_mangle]
pub extern "C" fn pith_bool_to_cstr(b: i64) -> *mut i8 {
    let s = if b != 0 { "true" } else { "false" };
    pith_copy_bytes_to_cstring(s.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_int_right_aligned_matches_display_at_all_boundaries() {
        let cases = [
            0, 1, 9, 10, 99, 100, 999, 1000, -1, -9, -10, -99, -100, -999, 1234567890,
            -1234567890, i64::MAX, i64::MIN,
        ];
        for n in cases {
            let mut buf = [MaybeUninit::<u8>::uninit(); MAX_I64_TEXT_LEN];
            let len = format_int_right_aligned(n, &mut buf);
            let expected = n.to_string();
            assert_eq!(len, expected.len(), "length mismatch for {n}");
            let slice = unsafe {
                std::slice::from_raw_parts(
                    buf.as_ptr().add(MAX_I64_TEXT_LEN - len).cast::<u8>(),
                    len,
                )
            };
            assert_eq!(slice, expected.as_bytes(), "text mismatch for {n}");
        }
    }

    #[test]
    fn join_handles_raw_static_heap_and_many_int_parts() {
        unsafe {
            let heap = pith_copy_bytes_to_cstring(b"hdr:");
            let stat = pith_chr_cstr(b'|' as i64);
            let raw = c"raw=".as_ptr();
            let int = |n: i64| n as *const i8;
            let ints = |bits: i64| bits << JOIN_INT_SHIFT;

            // 8 parts mixing heap, static, raw C string, and extreme ints.
            let joined = pith_concat_cstr_many(
                8 | ints(0b1010_1000),
                heap,
                stat,
                raw,
                int(i64::MIN),
                stat,
                int(0),
                stat,
                int(i64::MAX),
            );
            let got = std::ffi::CStr::from_ptr(joined).to_str().unwrap();
            assert_eq!(got, format!("hdr:|raw={}|0|{}", i64::MIN, i64::MAX));

            // Append across size-class boundary in place with mixed static/raw/int parts.
            let mut acc = pith_copy_bytes_to_cstring(b"start:");
            for i in 0..40i64 {
                acc = pith_cstring_append_many(
                    4 | ints(0b0100),
                    acc,
                    raw,
                    stat,
                    int(i * 1000 - 500),
                    stat,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                );
            }
            let acc_str = std::ffi::CStr::from_ptr(acc).to_str().unwrap();
            assert!(acc_str.starts_with("start:raw=|-500|raw=|500|"));
            assert!(acc_str.ends_with("raw=|38500|"));

            pith_cstring_release(acc);
            pith_cstring_release(joined);
            pith_cstring_release(heap);
        }
    }
}
