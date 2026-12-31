//! C-string operations: concatenation & in-place append fusion, comparison,
//! byte `ord`/`chr`, and fast scalar-to-string formatters.

use super::cstring::{
    cstring_alloc_size, cstring_alloc_size_checked, cstring_base, cstring_data_len,
    cstring_debug_no_free, cstring_layout, leak_scan_registry, pith_copy_bytes_to_cstring,
    pith_cstring_release, try_alloc_cstring, with_cstring_refcount, StaticChar, CSTRING_ALIGN,
    CSTRING_HEADER_SIZE, CSTRING_MAGIC, CSTRING_STATIC_MAGIC,
};
use std::sync::atomic::Ordering;

/// The most parts one `text_join_many` call joins. The backends split a longer
/// chain into calls of at most this many.
pub const CONCAT_MANY_MAX: usize = 8;

/// The most parts one `text_append_many` call adds to its base.
pub const APPEND_MANY_MAX: usize = CONCAT_MANY_MAX - 1;

/// The first argument of the two multi-part join calls holds the part count in
/// its low byte. Above that, bit `i` is set when part `i` is an Int to be
/// written in decimal instead of a string.
pub const JOIN_INT_SHIFT: u32 = 8;

/// Unhooked header lookup for `pith_string_grow_unique` when quarantine is off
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

/// If `base` is a live, uniquely owned heap string (checked with `Acquire` ordering) and
/// debug/leak-scan modes do not forbid in-place growth, grow its buffer by `added` bytes
/// (updating header length and trailing NUL) and return the new data pointer.
/// Returns null if `base` is null, static, bare, shared, or debug mode forbids in-place
/// growth; in that case `base` is untouched and the caller must allocate fresh and release it.
///
/// # Safety
/// `base` is null or a valid C string, and `added >= 0`. Caller must have already verified
/// that no appended slice aliases `base`.
#[no_mangle]
pub unsafe extern "C" fn pith_string_grow_unique(base: *const i8, added: i64) -> *mut i8 {
    let Ok(added) = usize::try_from(added) else {
        runtime_fatal!("invalid allocation layout");
    };
    let switches = crate::switches::get();
    let base_header = if switches & crate::switches::QUARANTINE != 0 {
        // SAFETY: `base` is validated by `cstring_base` (with quarantine reporting).
        unsafe { cstring_base(base) }
    } else {
        // SAFETY: `base` is validated by `cstring_base_unhooked`.
        unsafe { cstring_base_unhooked(base) }
    };
    let Some(header) = base_header.filter(|&h| {
        // SAFETY: `h` was just validated as a live heap cstring header.
        let sole = unsafe { with_cstring_refcount(h, |rc| rc.load(Ordering::Acquire) == 1) };
        let debug_blocks = switches & crate::switches::CSTRING_DEBUG != 0
            && append_debug_blocks_inplace();
        sole && !debug_blocks
    }) else {
        return std::ptr::null_mut();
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
    unsafe {
        let data = header.add(CSTRING_HEADER_SIZE) as *mut i8;
        *data.add(new_len) = 0;
        (header.add(8) as *mut u64).write(new_len as u64);
        data
    }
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
