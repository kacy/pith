//! C-string operations: length, UTF-8-checked slicing, splitting, trimming,
//! character access, case conversion, replacement, formatting/padding, and
//! SIMD/SWAR substring search.
//!
//! Core refcounted cstring allocation, retain/release, concatenation, and
//! comparison live in `runtime_core::cstring`.

pub mod search;

pub use search::*;

use crate::ffi_util::with_cstr_bytes;

/// The byte length of a cstring: read from the 16-byte header when it has one,
/// counted to the NUL otherwise.
#[cold]
#[inline(never)]
unsafe fn cstr_len_slow(cstr: *const i8) -> i64 {
    // SAFETY: Under quarantine, reports if `cstr` points to a freed heap string.
    unsafe { crate::runtime_core::cstring_check_freed(cstr) };
    let mut len = 0i64;
    let mut p = cstr;
    // SAFETY: Caller guarantees `cstr` points to a NUL-terminated C string.
    while unsafe { *p } != 0 {
        len += 1;
        // SAFETY: Advancing within the NUL-terminated C string.
        p = unsafe { p.add(1) };
    }
    len
}

/// Inline O(1) C-string length for internal runtime callers (`with_cstr_bytes`,
/// map/set key borrowing): reads the cstring/literal header length inline and
/// falls back out-of-line to `strlen` only for bare C strings.
#[inline(always)]
pub(crate) unsafe fn cstr_len_fast(cstr: *const i8) -> usize {
    // SAFETY: `cstr` is non-null; `cstring_header_len` validates alignment and magic.
    if let Some(len) = unsafe { crate::cstring_header_len(cstr) } {
        return len as usize;
    }
    // SAFETY: Caller guarantees `cstr` points to a NUL-terminated C string.
    unsafe { cstr_len_slow(cstr) as usize }
}

/// The length in bytes, or 0 for null.
///
/// # Safety
///
/// `cstr` is null or points to a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_len(cstr: *const i8) -> i64 {
    if cstr.is_null() {
        return 0;
    }
    // heap cstrings carry their length in the refcount header, which turns
    // every s.len(), including loops over multi-megabyte strings, into one
    // read instead of a strlen.
    // SAFETY: `cstr` is non-null and NUL-terminated per caller contract.
    unsafe { cstr_len_fast(cstr) as i64 }
}

/// Abort with the substring UTF-8 split diagnostic.
///
/// # Safety
/// `text` must point to at least `lead + width` readable bytes of valid UTF-8.
#[cold]
#[inline(never)]
#[no_mangle]
pub unsafe extern "C" fn pith_string_split_error(
    text: *const u8,
    lead: i64,
    width: i64,
    index: i64,
    start: i64,
    end: i64,
) -> ! {
    // SAFETY: Caller verified `lead..lead + width` is a valid UTF-8 sequence inside `text`.
    let bytes = unsafe { std::slice::from_raw_parts(text.add(lead as usize), width as usize) };
    let character = std::str::from_utf8(bytes).unwrap_or("");
    let message = format!(
        "substring({}, {}) would split the character '{}' \
         at byte {} (it occupies bytes {}..{})\n  \
         a String is indexed in bytes, so a byte offset can land inside a \
         multi-byte character. use std.text for character-aware work:\n    \
         text.slice(s, a, b)         slice by character index\n    \
         text.truncate(s, n)         keep n characters\n    \
         text.truncate_bytes(s, n)   keep n bytes, ending on a boundary",
        start,
        end,
        character,
        index,
        lead,
        lead + width
    );
    crate::failure::fail(message)
}

/// A new string of `length` bytes. The caller writes them before anything reads the string.
#[no_mangle]
pub extern "C" fn pith_string_new(length: i64) -> *mut i8 {
    // SAFETY: the bytes after the header belong to the new string alone.
    let room = usize::try_from(length)
        .ok()
        .and_then(|length| unsafe { crate::runtime_core::try_alloc_cstring(length) });
    room.unwrap_or_else(|| crate::failure::fail_static("out of memory for a string"))
}

/// A string of `length` bytes for the caller to write: a new one for null, and otherwise the
/// one that an earlier call gave, with another length. Its address can change. The caller can
/// write one byte more, in the place of the final zero, and what fits of the bytes stays. Null
/// when there is no memory, and then the old one is as it was.
///
/// # Safety
/// `text` must be null or from this function, and nothing else has it.
#[no_mangle]
pub unsafe extern "C" fn pith_string_room(text: *mut i8, length: i64) -> *mut i8 {
    let Ok(length) = usize::try_from(length) else {
        return std::ptr::null_mut();
    };
    // SAFETY: the caller has the only count of `text`.
    let room = unsafe {
        if text.is_null() {
            crate::runtime_core::try_alloc_cstring(length)
        } else {
            crate::runtime_core::try_resize_cstring(text, length)
        }
    };
    room.unwrap_or(std::ptr::null_mut())
}

/// The string that is the first `length` bytes of what `pith_string_room` gave.
///
/// # Safety
/// As for `pith_string_room`, and the caller has written the bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_string_in_room(text: *mut i8, length: i64) -> *mut i8 {
    // SAFETY: Preconditions forwarded from caller.
    let string = unsafe { pith_string_room(text, length) };
    if string.is_null() {
        crate::failure::fail_static("out of memory for a string");
    }
    string
}

/// A new string with a copy of `length` bytes from `start` on, which are not in it.
#[no_mangle]
pub unsafe extern "C" fn pith_string_copy(start: *const u8, length: i64) -> *mut i8 {
    let copy = pith_string_new(length);
    // SAFETY: the caller has `length` bytes at `start`, and the new string has room for them.
    unsafe { std::ptr::copy_nonoverlapping(start, copy as *mut u8, length as usize) };
    copy
}

#[cold]
#[inline(never)]
fn string_index_oob_fail(index: i64, len: i64) -> ! {
    crate::failure::fail(format!(
        "string index out of bounds: {} for string of length {} (use .get(i) for Optional access)",
        index, len
    ))
}

#[cold]
#[inline(never)]
fn invalid_string_handle_exit() -> ! {
    runtime_fatal!("string indexing on invalid string handle");
}

/// Format a float with a fixed number of decimal places.
///
/// # Safety
/// Pure math in, fresh allocation out.
#[no_mangle]
pub unsafe extern "C" fn pith_float_format(value: f64, precision: i64) -> i64 {
    let prec = precision.clamp(0, 17) as usize;
    let text = format!("{:.*}", prec, value);
    crate::runtime_core::pith_copy_bytes_to_cstring(text.as_bytes()) as i64
}

#[inline(always)]
fn byte_at_impl(bytes: &[u8], index: i64) -> i64 {
    if index < 0 || index as usize >= bytes.len() {
        return -1;
    }
    bytes[index as usize] as i64
}

/// Read one byte of a string as an integer: the allocation-free form of
/// s[i] for comparisons. Out of range returns -1, which matches no byte,
/// mirroring char_at's empty-string-on-out-of-range semantics under ==.
///
/// # Safety
/// s must be a valid null-terminated C string or garbage (checked).
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_byte_at(s: *const i8, index: i64) -> i64 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, |bytes| byte_at_impl(bytes, index)) }.unwrap_or(-1)
}

/// `pith_cstring_byte_at` for `ord(s[i])` and `s[i] == "c"`: an index out of
/// range is the runtime error `s[i]` gives on its own, so a scan for a byte the
/// text does not have stops there and does not run on for good.
///
/// # Safety
/// s must be a valid null-terminated C string or garbage (checked).
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_byte_at_strict(s: *const i8, index: i64) -> i64 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    let read = unsafe {
        with_cstr_bytes(s, |bytes| match byte_at_impl(bytes, index) {
            -1 => string_index_oob_fail(index, bytes.len() as i64),
            byte => byte,
        })
    };
    read.unwrap_or_else(|| invalid_string_handle_exit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_keeps_its_bytes_when_its_room_changes() {
        let text: Vec<u8> = (0..300u16).map(|i| b'a' + (i % 26) as u8).collect();
        // SAFETY: each length is written before the string is read, and has one owner here.
        unsafe {
            let mut room = pith_string_room(std::ptr::null_mut(), 300);
            // longer and shorter, inside of a size class and across many
            for length in [301, 5000, 298, 299, 1 << 20, 120, 121, 20, 1] {
                let written = with_cstr_bytes(room, <[u8]>::len).unwrap().min(299) + 1;
                std::ptr::copy_nonoverlapping(text.as_ptr(), room.cast(), written);
                room = pith_string_room(room, length);
                let kept = with_cstr_bytes(room, <[u8]>::to_vec).unwrap();
                assert_eq!(kept.len(), length as usize);
                let same = kept.len().min(written);
                assert_eq!(kept[..same], text[..same]);
                assert_eq!(*room.add(length as usize), 0);
            }
            // no memory is that large, and the string stays
            assert!(pith_string_room(room, i64::MAX).is_null());
            assert!(pith_string_room(room, -1).is_null());
            let text = pith_string_in_room(room, 1);
            assert_eq!(with_cstr_bytes(text, <[u8]>::to_vec).unwrap(), b"a");
            crate::pith_cstring_release(text);
            assert!(pith_string_room(std::ptr::null_mut(), i64::MAX).is_null());
        }
    }
}
