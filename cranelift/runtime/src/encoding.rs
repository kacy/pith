//! Numeric parsing (`parse_int`, `parse_float`), base64/hex/radix encoding and
//! decoding, and UTF-8 byte-level string encoding builtins.

use crate::ffi_util::{result_err, result_ok, with_cstr_bytes, with_cstr_str, ResultPair};

#[inline(always)]
fn parse_int_impl(slice: &[u8]) -> ResultPair {
    let mut start = 0;
    let mut end = slice.len();
    while start < end && slice[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && slice[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if start == end {
        return result_err(b"invalid integer");
    }
    let mut pos = start;
    let mut negative = false;
    if slice[pos] == b'-' || slice[pos] == b'+' {
        negative = slice[pos] == b'-';
        pos += 1;
        if pos == end {
            return result_err(b"invalid integer");
        }
    }
    let limit = if negative {
        i64::MAX as u64 + 1
    } else {
        i64::MAX as u64
    };
    let mut value: u64 = 0;
    while pos < end {
        let digit = slice[pos];
        if !digit.is_ascii_digit() {
            return result_err(b"invalid integer");
        }
        let digit_value = (digit - b'0') as u64;
        if value > (limit - digit_value) / 10 {
            return result_err(b"integer overflow");
        }
        value = value * 10 + digit_value;
        pos += 1;
    }
    let parsed = if negative {
        if value == limit {
            i64::MIN
        } else {
            -(value as i64)
        }
    } else {
        value as i64
    };
    result_ok(parsed)
}

#[inline(always)]
fn parse_float_impl(text: &str) -> ResultPair {
    let text = text.trim();
    let Ok(value) = text.parse::<f64>() else {
        return result_err(b"invalid float");
    };
    if !value.is_finite() {
        // from_str spells a NaN or an infinity with letters, so text with
        // no letter but the exponent's that comes back infinite overflowed
        if text
            .bytes()
            .any(|b| b.is_ascii_alphabetic() && b != b'e' && b != b'E')
        {
            return result_err(b"float is not finite");
        }
        return result_err(b"float out of range");
    }
    result_ok(value.to_bits() as i64)
}

fn b64_encode_impl(input: &[u8]) -> *mut i8 {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let len = input.len();
    let out_len = len.div_ceil(3) * 4;
    crate::alloc_cstring_with(out_len, |out| {
        let mut i = 0;
        while i < len {
            let b0 = input[i];
            let b1 = if i + 1 < len { input[i + 1] } else { 0 };
            let b2 = if i + 2 < len { input[i + 2] } else { 0 };

            out.push(CHARS[(b0 >> 2) as usize]);
            out.push(CHARS[((b0 & 3) << 4 | b1 >> 4) as usize]);
            out.push(if i + 1 < len {
                CHARS[((b1 & 0xf) << 2 | b2 >> 6) as usize]
            } else {
                b'='
            });
            out.push(if i + 2 < len {
                CHARS[(b2 & 0x3f) as usize]
            } else {
                b'='
            });

            i += 3;
        }
    })
}

fn hex_encode_impl(input: &[u8]) -> *mut i8 {
    const HEX: &[u8] = b"0123456789abcdef";
    let out_len = input.len() * 2;
    crate::alloc_cstring_with(out_len, |out| {
        for &byte in input {
            out.push(HEX[(byte >> 4) as usize]);
            out.push(HEX[(byte & 0xf) as usize]);
        }
    })
}

fn hex_digit_opt(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn from_hex_impl(input: &[u8]) -> i64 {
    if input.len() % 2 != 0 {
        return 0;
    }
    let out_len = input.len() / 2;
    let mut out = Vec::new();
    if out.try_reserve_exact(out_len).is_err() {
        return 0;
    }
    for pair in input.chunks_exact(2) {
        let (Some(hi), Some(lo)) = (hex_digit_opt(pair[0]), hex_digit_opt(pair[1])) else {
            return 0;
        };
        out.push((hi << 4) | lo);
    }
    crate::bytes::pith_bytes_from_vec(out)
}

/// Parse a string to an int, as the (is_ok, payload) register pair: the value,
/// or an owned message (`invalid integer`, `integer overflow`).
///
/// # Safety
/// s must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_parse_int(s: *const i8) -> ResultPair {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, parse_int_impl) }
        .unwrap_or_else(|| result_err(b"invalid integer"))
}

/// Parse a string to a float, as the (is_ok, payload) register pair that
/// parse_int returns, with the payload holding the f64's bit pattern so every
/// value, a signed zero included, round-trips.
///
/// The text is trimmed of whitespace and converted by std's
/// `f64::from_str`: an optional sign, digits with an optional fraction
/// (`5`, `5.`, `.5`, `5.25`) and an optional exponent. A value too small
/// for the type rounds to a zero of the text's sign and is a success. The
/// failures are text that is not a number (`invalid float`), an exponent
/// past the type's range (`float out of range`), and the spellings of a
/// NaN or an infinity (`float is not finite`), because a parsed float is
/// always finite.
///
/// # Safety
/// s must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_parse_float(s: *const i8) -> ResultPair {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_str(s, parse_float_impl) }
        .unwrap_or_else(|| result_err(b"invalid float"))
}

/// Base64-encode a C string into a new C string.
///
/// # Safety
/// s must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_b64_encode(s: *const i8) -> *mut i8 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, b64_encode_impl) }.unwrap_or(std::ptr::null_mut())
}

/// Hex-encode a C string into a new C string.
///
/// # Safety
/// s must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_hex_encode(s: *const i8) -> *mut i8 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, hex_encode_impl) }.unwrap_or(std::ptr::null_mut())
}

/// Decode a hex string into a fresh `PithBytes` handle, or `0` on invalid input.
///
/// # Safety
/// s must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_from_hex(s: *const i8) -> i64 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, from_hex_impl) }.unwrap_or(0)
}

/// Convert an integer to hex string (e.g., 255 → "ff")
///
/// # Safety
/// Returns heap-allocated null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_int_to_hex(n: i64) -> *mut i8 {
    let s = format!("{:x}", n);
    crate::pith_copy_bytes_to_cstring(s.as_bytes())
}

/// Convert an integer to octal string (e.g., 8 → "10")
///
/// # Safety
/// Returns heap-allocated null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_int_to_oct(n: i64) -> *mut i8 {
    let s = format!("{:o}", n);
    crate::pith_copy_bytes_to_cstring(s.as_bytes())
}

/// Convert an integer to binary string (e.g., 10 → "1010")
///
/// # Safety
/// Returns heap-allocated null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_int_to_bin(n: i64) -> *mut i8 {
    let s = format!("{:b}", n);
    crate::pith_copy_bytes_to_cstring(s.as_bytes())
}

fn b64_decode_impl(input: &[u8]) -> i64 {
    const DECODE: [u8; 256] = {
        let mut t = [255u8; 256];
        let mut i = 0u8;
        while i < 26 {
            t[(b'A' + i) as usize] = i;
            i += 1;
        }
        i = 0;
        while i < 26 {
            t[(b'a' + i) as usize] = i + 26;
            i += 1;
        }
        i = 0;
        while i < 10 {
            t[(b'0' + i) as usize] = i + 52;
            i += 1;
        }
        t[b'+' as usize] = 62;
        t[b'/' as usize] = 63;
        t
    };

    let mut in_len = input.len();
    let mut pad = 0usize;
    while in_len > 0 && input[in_len - 1] == b'=' {
        in_len -= 1;
        pad += 1;
        if pad > 2 {
            return 0;
        }
    }
    if pad > 0 && input.len() % 4 != 0 {
        return 0;
    }
    if in_len % 4 == 1 {
        return 0;
    }
    let out_len = in_len * 3 / 4;
    let mut out = Vec::new();
    if out.try_reserve_exact(out_len).is_err() {
        return 0;
    }
    let mut si = 0;
    while si + 3 < in_len {
        let a = DECODE[input[si] as usize];
        let b = DECODE[input[si + 1] as usize];
        let c = DECODE[input[si + 2] as usize];
        let d = DECODE[input[si + 3] as usize];
        if (a | b | c | d) == 255 {
            return 0;
        }
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        si += 4;
    }
    if si + 1 < in_len {
        let a = DECODE[input[si] as usize];
        let b = DECODE[input[si + 1] as usize];
        if (a | b) == 255 {
            return 0;
        }
        let n = ((a as u32) << 18) | ((b as u32) << 12);
        out.push((n >> 16) as u8);
        if si + 2 < in_len {
            let c = DECODE[input[si + 2] as usize];
            if c == 255 {
                return 0;
            }
            let n2 = n | ((c as u32) << 6);
            out.push(((n2 >> 8) & 0xff) as u8);
        }
    }
    crate::bytes::pith_bytes_from_vec(out)
}

/// Decode a base64 string into a fresh `PithBytes` handle, or `0` on invalid input.
///
/// # Safety
/// s must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_b64_decode(s: *const i8) -> i64 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, b64_decode_impl) }.unwrap_or(0)
}


#[cfg(test)]
mod tests {
    use super::{pith_parse_float, pith_parse_int};
    use crate::collections::alloc_probe::allocations_during;
    use crate::ffi_util::unbox_result;
    use std::ffi::CString;

    // (is_ok, the value) with 0 standing in for the value of a failure
    fn parse(input: &str) -> (bool, i64) {
        let c_input = CString::new(input).unwrap();
        match unsafe { unbox_result(pith_parse_int(c_input.as_ptr())) } {
            Ok(value) => (true, value),
            Err(_) => (false, 0),
        }
    }

    // a successful parse hands its value back in two registers: no result box
    // and no allocation of any kind. more calls than the struct pool can hold
    // blocks for, with nothing released in between, so a box would have to
    // come from the allocator on most of them.
    #[test]
    fn a_successful_parse_allocates_nothing() {
        let int_text = CString::new("12345").unwrap();
        let float_text = CString::new("2.5").unwrap();
        let count = allocations_during(|| {
            for _ in 0..2000 {
                let int_pair = unsafe { pith_parse_int(int_text.as_ptr()) };
                assert_eq!((int_pair.is_ok, int_pair.payload), (1, 12345));
                let float_pair = unsafe { pith_parse_float(float_text.as_ptr()) };
                assert_eq!(
                    (float_pair.is_ok, float_pair.payload),
                    (1, 2.5f64.to_bits() as i64)
                );
            }
        });
        assert_eq!(count, 0);
    }

    #[test]
    fn parse_int_accepts_trimmed_signed_values() {
        assert_eq!(parse("42"), (true, 42));
        assert_eq!(parse("  -17\n"), (true, -17));
        assert_eq!(parse("+5"), (true, 5));
        assert_eq!(parse("-1"), (true, -1));
        assert_eq!(parse("0"), (true, 0));
    }

    #[test]
    fn parse_int_rejects_invalid_or_overflowing_values() {
        assert_eq!(parse(""), (false, 0));
        assert_eq!(parse("12x"), (false, 0));
        assert_eq!(parse("9223372036854775808"), (false, 0));
        assert_eq!(parse("-9223372036854775809"), (false, 0));
    }

    #[test]
    fn parse_int_handles_i64_bounds() {
        assert_eq!(parse("9223372036854775807"), (true, i64::MAX));
        assert_eq!(parse("-9223372036854775808"), (true, i64::MIN));
    }

    // the bits of the ok value, or the error message
    fn parse_f(input: &str) -> Result<u64, String> {
        let c_input = CString::new(input).unwrap();
        unsafe { unbox_result(pith_parse_float(c_input.as_ptr())) }.map(|bits| bits as u64)
    }

    #[test]
    fn parse_float_accepts_zeros_with_their_sign() {
        assert_eq!(parse_f("0"), Ok(0.0f64.to_bits()));
        assert_eq!(parse_f("0.0"), Ok(0.0f64.to_bits()));
        assert_eq!(parse_f("-0.0"), Ok((-0.0f64).to_bits()));
        assert_eq!(parse_f("1e-400"), Ok(0.0f64.to_bits()));
        assert_eq!(parse_f("-1e-400"), Ok((-0.0f64).to_bits()));
    }

    #[test]
    fn parse_float_accepts_trimmed_values() {
        assert_eq!(parse_f("1.5"), Ok(1.5f64.to_bits()));
        assert_eq!(parse_f(" -2.5e3\n"), Ok((-2500.0f64).to_bits()));
        assert_eq!(parse_f(".5"), Ok(0.5f64.to_bits()));
        assert_eq!(parse_f("1.7976931348623157e308"), Ok(f64::MAX.to_bits()));
    }

    #[test]
    fn parse_float_rejects_malformed_and_non_finite_text() {
        let err = |m: &str| Err(m.to_string());
        assert_eq!(parse_f(""), err("invalid float"));
        assert_eq!(parse_f("abc"), err("invalid float"));
        assert_eq!(parse_f("1.5x"), err("invalid float"));
        assert_eq!(parse_f("1e400"), err("float out of range"));
        assert_eq!(parse_f("-1e400"), err("float out of range"));
        assert_eq!(parse_f("inf"), err("float is not finite"));
        assert_eq!(parse_f("-Infinity"), err("float is not finite"));
        assert_eq!(parse_f("NaN"), err("float is not finite"));
    }

    #[test]
    fn from_hex_and_b64_decode_return_valid_bytes_handles_or_zero() {
        let hex_ok = CString::new("680069").unwrap();
        let h_hex = unsafe { super::pith_from_hex(hex_ok.as_ptr()) };
        assert_ne!(h_hex, 0);
        unsafe {
            assert_eq!(crate::bytes::pith_bytes_len(h_hex), 3);
            assert_eq!(crate::bytes::pith_bytes_get(h_hex, 0), b'h' as i64);
            assert_eq!(crate::bytes::pith_bytes_get(h_hex, 1), 0);
            assert_eq!(crate::bytes::pith_bytes_get(h_hex, 2), b'i' as i64);
            crate::bytes::pith_bytes_release(h_hex);
        }
        let hex_bad = CString::new("zz").unwrap();
        assert_eq!(unsafe { super::pith_from_hex(hex_bad.as_ptr()) }, 0);
        assert_eq!(unsafe { super::pith_from_hex(std::ptr::null()) }, 0);

        let b64_ok = CString::new("aGVsbG8=").unwrap();
        let h_b64 = unsafe { super::pith_b64_decode(b64_ok.as_ptr()) };
        assert_ne!(h_b64, 0);
        unsafe {
            assert_eq!(crate::bytes::pith_bytes_len(h_b64), 5);
            assert_eq!(crate::bytes::pith_bytes_get(h_b64, 0), b'h' as i64);
            assert_eq!(crate::bytes::pith_bytes_get(h_b64, 4), b'o' as i64);
            crate::bytes::pith_bytes_release(h_b64);
        }
        let b64_bad = CString::new("!!!!").unwrap();
        assert_eq!(unsafe { super::pith_b64_decode(b64_bad.as_ptr()) }, 0);
        let b64_bad_len = CString::new("a").unwrap();
        assert_eq!(unsafe { super::pith_b64_decode(b64_bad_len.as_ptr()) }, 0);
        assert_eq!(unsafe { super::pith_b64_decode(std::ptr::null()) }, 0);
    }
}
