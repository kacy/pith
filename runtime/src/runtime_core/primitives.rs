//! Print/exit, bitwise, checked/wrapping integer casts, math, float bitcasts,
//! and container display helpers.

use super::cstring::{pith_copy_bytes_to_cstring, preview_lossy};
use super::cstring_ops::format_float;
use crate::ffi_util::{with_cstr_bytes, with_cstr_bytes_or_empty};
use std::borrow::Cow;
use std::io::Write;

fn write_stdout_line(s: &str) {
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    let _ = writeln!(handle, "{}", s);
}

fn write_stderr_line(s: &str) {
    let stderr = std::io::stderr();
    let mut handle = stderr.lock();
    let _ = writeln!(handle, "{}", s);
}

/// The text in `bytes`, with U+FFFD for what isn't UTF-8.
fn text_of(bytes: &[u8]) -> Cow<'_, str> {
    // checking a valid text is faster than converting it
    std::str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed)
}

#[no_mangle]
pub unsafe extern "C" fn pith_print_cstr(ptr: *const i8) {
    // SAFETY: Caller guarantees `ptr` is null or a valid NUL-terminated C string.
    unsafe { with_cstr_bytes_or_empty(ptr, |bytes| write_stdout_line(&text_of(bytes))) };
}

#[no_mangle]
pub unsafe extern "C" fn pith_print_err(ptr: *const i8) {
    // SAFETY: Caller guarantees `ptr` is null or a valid NUL-terminated C string.
    unsafe { with_cstr_bytes_or_empty(ptr, |bytes| write_stderr_line(&text_of(bytes))) };
}

fn report_main_error_msg(msg: &str) {
    let stderr = std::io::stderr();
    let mut handle = stderr.lock();
    let _ = writeln!(handle, "error: {}", msg);
}

/// Report an error escaping `main` and exit nonzero. The emitter calls this on
/// main's error-return paths, because the entry glue pins main's process exit
/// code to 0. Without this, a program that failed out of main looked like it
/// succeeded. `is_string` says whether `err` is a string handle; a typed error
/// gets a generic line rather than a read through a non-string pointer.
#[no_mangle]
pub unsafe extern "C" fn pith_main_error_exit(err: i64, is_string: i64) -> i64 {
    let printed = if is_string != 0 && err != 0 {
        // SAFETY: When `is_string != 0` and `err != 0`, emitter passes a valid C string handle.
        unsafe { with_cstr_bytes(err as *const i8, |bytes| report_main_error_msg(&text_of(bytes))) }.is_some()
    } else {
        false
    };
    if !printed {
        write_stderr_line("error: main returned an error");
    }
    // panic-guard: main returned an error; this is the process exit status for it.
    std::process::exit(1);
}

// the error an integer that does not fit raises, the same one the code
// generator's overflow trap reports (overflow_trap.rs).
fn integer_overflow() -> ! {
    crate::failure::fail("integer overflow".to_string())
}

#[no_mangle]
pub extern "C" fn pith_int_trailing_zeros(n: i64) -> i64 {
    (n as u64).trailing_zeros() as i64
}

// counts leading zero bits of `n` interpreted as 64 unsigned bits (64 for 0,
// 0 for negative values). codegen lowers calls to a `clz` instruction, and
// this is the fallback with the same result.
#[no_mangle]
pub extern "C" fn pith_int_leading_zeros(n: i64) -> i64 {
    (n as u64).leading_zeros() as i64
}

// the conversions from Int. `UInt8(x)` and the rest stop the program when x
// does not fit the target type, and the `wrapping_*` forms keep the low bits
// of the two's complement value. a narrow value is held sign or zero extended
// to 64 bits and an unsigned word as the bits of an i64. codegen inlines all
// of these, and these are the fallback with the same result.
fn fit(n: i64, lo: i64, hi: i64) -> i64 {
    if n < lo || n > hi {
        integer_overflow();
    }
    n
}

#[no_mangle]
pub extern "C" fn pith_uint(n: i64) -> i64 {
    fit(n, 0, i64::MAX)
}

#[no_mangle]
pub extern "C" fn pith_int8(n: i64) -> i64 {
    fit(n, i8::MIN as i64, i8::MAX as i64)
}

#[no_mangle]
pub extern "C" fn pith_int16(n: i64) -> i64 {
    fit(n, i16::MIN as i64, i16::MAX as i64)
}

#[no_mangle]
pub extern "C" fn pith_int32(n: i64) -> i64 {
    fit(n, i32::MIN as i64, i32::MAX as i64)
}

#[no_mangle]
pub extern "C" fn pith_int64(n: i64) -> i64 {
    n
}

#[no_mangle]
pub extern "C" fn pith_uint8(n: i64) -> i64 {
    fit(n, 0, u8::MAX as i64)
}

#[no_mangle]
pub extern "C" fn pith_uint16(n: i64) -> i64 {
    fit(n, 0, u16::MAX as i64)
}

#[no_mangle]
pub extern "C" fn pith_uint32(n: i64) -> i64 {
    fit(n, 0, u32::MAX as i64)
}

#[no_mangle]
pub extern "C" fn pith_uint64(n: i64) -> i64 {
    fit(n, 0, i64::MAX)
}

#[no_mangle]
pub extern "C" fn pith_wrapping_int8(n: i64) -> i64 {
    (n as i8) as i64
}

#[no_mangle]
pub extern "C" fn pith_wrapping_int16(n: i64) -> i64 {
    (n as i16) as i64
}

#[no_mangle]
pub extern "C" fn pith_wrapping_int32(n: i64) -> i64 {
    (n as i32) as i64
}

#[no_mangle]
pub extern "C" fn pith_wrapping_uint8(n: i64) -> i64 {
    (n as u8) as i64
}

#[no_mangle]
pub extern "C" fn pith_wrapping_uint16(n: i64) -> i64 {
    (n as u16) as i64
}

#[no_mangle]
pub extern "C" fn pith_wrapping_uint32(n: i64) -> i64 {
    (n as u32) as i64
}

#[no_mangle]
pub extern "C" fn pith_wrapping_uint64(n: i64) -> i64 {
    n
}

#[no_mangle]
pub extern "C" fn pith_abs(n: i64) -> i64 {
    match n.checked_abs() {
        Some(v) => v,
        None => integer_overflow(),
    }
}

#[no_mangle]
pub extern "C" fn pith_min(a: i64, b: i64) -> i64 {
    a.min(b)
}

#[no_mangle]
pub extern "C" fn pith_max(a: i64, b: i64) -> i64 {
    a.max(b)
}

// Keep manual bounds order instead of `i64::clamp`, which panics when `min > max`.
#[no_mangle]
pub extern "C" fn pith_clamp(n: i64, min: i64, max: i64) -> i64 {
    if n < min {
        min
    } else if n > max {
        max
    } else {
        n
    }
}

#[no_mangle]
pub extern "C" fn pith_pow(a: f64, b: f64) -> f64 {
    a.powf(b)
}

#[no_mangle]
pub extern "C" fn pith_sqrt(n: f64) -> f64 {
    n.sqrt()
}

#[no_mangle]
pub extern "C" fn pith_floor(n: f64) -> f64 {
    n.floor()
}

#[no_mangle]
pub extern "C" fn pith_ceil(n: f64) -> f64 {
    n.ceil()
}

#[no_mangle]
pub extern "C" fn pith_round(n: f64) -> f64 {
    n.round()
}

// --- container display -------------------------------------------------
//
// interpolating a list or map renders it through these. the emitter passes
// an element-kind code because the runtime cannot tell an int list from a
// float list (both store 8-byte values): 0=int, 1=float, 2=bool, 3=string,
// 4=an unsigned 64-bit int. it renders every other element type itself and
// passes the texts.

unsafe fn display_value(out: &mut String, raw: i64, kind: i64) {
    use std::fmt::Write as _;

    match kind {
        1 => out.push_str(&format_float(f64::from_bits(raw as u64))),
        2 => out.push_str(if raw != 0 { "true" } else { "false" }),
        // SAFETY: Caller guarantees `raw` is a valid C string handle when `kind == 3`.
        3 => out.push_str(&unsafe { cstr_to_display(raw as *const i8) }),
        4 => {
            let _ = write!(out, "{}", raw as u64);
        }
        _ => {
            let _ = write!(out, "{raw}");
        }
    }
}

pub(crate) unsafe fn cstr_to_display(ptr: *const i8) -> String {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { crate::ffi_util::with_cstr_bytes(ptr, preview_lossy) }.unwrap_or_default()
}

fn collect_list_values(list: &crate::collections::list::ListImpl) -> Vec<i64> {
    let mut values = Vec::with_capacity(list.len());
    for i in 0..list.len() {
        if let Some(raw) = list.get_value(i) {
            values.push(raw);
        }
    }
    values
}

/// The elements of the list `handle`.
unsafe fn list_values(handle: i64) -> Vec<i64> {
    // SAFETY: `handle` is validated by `with_list_ref_handle` before reading elements.
    unsafe { crate::collections::list::with_list_ref_handle(handle, collect_list_values) }.unwrap_or_default()
}

/// Render a list as "[a, b, c]" for interpolation. `sorted` is set when the
/// source is a set: hash iteration order is not part of the language, so a
/// displayed set sorts its elements.
#[no_mangle]
pub unsafe extern "C" fn pith_display_list(handle: i64, elem_kind: i64, sorted: i64) -> *mut i8 {
    // SAFETY: Preconditions forwarded from caller.
    let mut values = unsafe { list_values(handle) };
    if sorted != 0 {
        match elem_kind {
            1 => values.sort_by(|a, b| {
                f64::from_bits(*a as u64).total_cmp(&f64::from_bits(*b as u64))
            }),
            3 => values.sort_by_key(|v| {
                // SAFETY: Caller guarantees elements are valid C strings when `elem_kind == 3`.
                unsafe { cstr_to_display(*v as *const i8) }
            }),
            4 => values.sort_by_key(|v| *v as u64),
            _ => values.sort(),
        }
    }
    let mut out = String::from("[");
    for (i, raw) in values.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        // SAFETY: Caller guarantees elements match `elem_kind`.
        unsafe { display_value(&mut out, *raw, elem_kind) };
    }
    out.push(']');
    pith_copy_bytes_to_cstring(out.as_bytes())
}

/// Render a map as "{k: v, ...}" for interpolation, from the lists of its keys and values.
/// The order of a map is not part of the language, so the entries are sorted by key.
///
/// # Safety
/// `key_kind` and `val_kind` must match the lists. A key kind of -1 is for Bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_display_entries(keys: i64, values: i64, key_kind: i64, val_kind: i64) -> *mut i8 {
    // the number of a key, or its text if it is not a number, says where it goes
    let key_order = |key: i64| match key_kind {
        // SAFETY: Caller guarantees that the key is a string.
        3 => (0, unsafe { cstr_to_display(key as *const i8) }),
        // SAFETY: Caller guarantees that the key is Bytes.
        -1 => (0, unsafe { crate::bytes::with_bytes(key, crate::collections::table::bytes_text) }.unwrap_or_default()),
        4 => (key as u64 as i128, (key as u64).to_string()),
        _ => (key as i128, key.to_string()),
    };
    // SAFETY: Preconditions forwarded from caller.
    let (keys, values) = unsafe { (list_values(keys), list_values(values)) };
    let mut entries: Vec<_> = keys.into_iter().map(key_order).zip(values).collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from("{");
    for (i, ((_, key), value)) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(key);
        out.push_str(": ");
        // SAFETY: Caller guarantees that the values match `val_kind`.
        unsafe { display_value(&mut out, *value, val_kind) };
    }
    out.push('}');
    pith_copy_bytes_to_cstring(out.as_bytes())
}

pub use pith_ceil as pith_math_ceil;
pub use pith_floor as pith_math_floor;
pub use pith_pow as pith_math_pow;
pub use pith_round as pith_math_round;
pub use pith_sqrt as pith_math_sqrt;
#[no_mangle]
pub extern "C" fn pith_int_to_float(n: i64) -> f64 {
    n as f64
}

#[no_mangle]
pub extern "C" fn pith_float_to_int(n: f64) -> i64 {
    // truncates toward zero. NaN and a value outside Int's range stop the
    // program instead of turning into 0 or the nearest end of the range.
    // -2^63 converts exactly, and 2^63 is the first value past the top.
    if n.is_nan() {
        crate::failure::fail("NaN converted to an integer".to_string());
    }
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&n) {
        integer_overflow();
    }
    n as i64
}

// Reinterpret the raw bits, not the numeric value: the bit pattern of a float
// read as an integer and vice versa. `to_float`/`to_int` above convert values
// (5 -> 5.0); these preserve bits, which is what binary wire formats need.
#[no_mangle]
pub extern "C" fn pith_float_from_bits(bits: i64) -> f64 {
    f64::from_bits(bits as u64)
}

#[no_mangle]
pub extern "C" fn pith_float_to_bits(value: f64) -> i64 {
    value.to_bits() as i64
}

/// The number that a C `float` has, from its bits.
#[no_mangle]
pub extern "C" fn pith_float_from_bits32(bits: i64) -> f64 {
    f32::from_bits(bits as u32).into()
}

/// The bits of the C `float` nearest to a number.
#[no_mangle]
pub extern "C" fn pith_float_to_bits32(value: f64) -> i64 {
    (value as f32).to_bits().into()
}

#[cfg(test)]
mod tests {
    use super::{pith_int_leading_zeros, pith_int_trailing_zeros};

    #[test]
    fn leading_and_trailing_zeros_cover_edge_cases() {
        assert_eq!(pith_int_leading_zeros(0), 64);
        assert_eq!(pith_int_leading_zeros(1), 63);
        assert_eq!(pith_int_leading_zeros(2), 62);
        assert_eq!(pith_int_leading_zeros(0x80), 56);
        assert_eq!(pith_int_leading_zeros(1 << 62), 1);
        assert_eq!(pith_int_leading_zeros(i64::MAX), 1);
        assert_eq!(pith_int_leading_zeros(i64::MIN), 0);
        assert_eq!(pith_int_leading_zeros(-1), 0);

        assert_eq!(pith_int_trailing_zeros(0), 64);
        assert_eq!(pith_int_trailing_zeros(1), 0);
        assert_eq!(pith_int_trailing_zeros(i64::MIN), 63);
        assert_eq!(pith_int_trailing_zeros(-1), 0);
    }
}
