//! The two conversions between a float and a json number.

/// What `pith_json_float_bits` answers for a span that is not a finite
/// number: a NaN, which no finite value's bit pattern can be.
pub const JSON_FLOAT_REFUSED: i64 = 0x7ff8_0000_0000_0001;

/// The f64 bit pattern of the json number span `ptr[start..end]`, or
/// `JSON_FLOAT_REFUSED` when the span is not one number. The readers of
/// `json.decode` find the span and hand it here, so a Float field gets the
/// value that `parse_float` and the node parser give the same text.
///
/// # Safety
/// The bytes `ptr[start..end]` must be readable.
#[no_mangle]
pub unsafe extern "C" fn pith_json_float_bits(ptr: i64, start: i64, end: i64) -> i64 {
    if ptr == 0 || start < 0 || end < start {
        return JSON_FLOAT_REFUSED;
    }
    // SAFETY: Caller guarantees the bytes `ptr[start..end]` are readable.
    let span = unsafe {
        std::slice::from_raw_parts((ptr as *const u8).add(start as usize), (end - start) as usize)
    };
    match read_float(span, 0) {
        Ok((bits, read)) if read == span.len() => bits,
        _ => JSON_FLOAT_REFUSED,
    }
}

/// The end of the digits at `pos`, or None when there is none.
#[inline(always)]
fn digits_end(input: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos;
    while i < input.len() && input[i].is_ascii_digit() {
        i += 1;
    }
    (i > pos).then_some(i)
}

/// The end of the json number at `pos`, or None when there is no number there.
/// The grammar is rfc 8259's: an optional `-`, an integer part that has no
/// zero in front of another digit, then an optional fraction and an optional
/// exponent, each with a digit. `010` ends after its zero, and the caller finds
/// a digit where a separator belongs.
#[inline(always)]
fn number_end(input: &[u8], pos: usize) -> Option<usize> {
    let start = pos + usize::from(input.get(pos) == Some(&b'-'));
    let mut i = if input.get(start) == Some(&b'0') {
        start + 1
    } else {
        digits_end(input, start)?
    };
    if input.get(i) == Some(&b'.') {
        i = digits_end(input, i + 1)?;
    }
    if matches!(input.get(i), Some(b'e' | b'E')) {
        let signed = matches!(input.get(i + 1), Some(b'+' | b'-'));
        i = digits_end(input, i + 1 + usize::from(signed))?;
    }
    Some(i)
}

/// The f64 of the json number at `pos`, as its bits, and the position after it.
/// `Err` when there is no json number there or it is not a finite f64. The
/// conversion is std's `f64::from_str`, the one `parse_float` uses, so the
/// readers and the node parser agree on the value to the last bit. It takes more than json does (`1.`, `.5`, `+5`, `NaN`), which
/// is why the grammar decides the span. An exponent past the type's range
/// comes back infinite and is refused here, which leaves
/// `1.7976931348623157e308` the largest value a field takes and `5e-324` the
/// smallest positive one. An integer (`3`) converts like any other number and
/// widens to `3.0`; `-0.0` keeps its sign.
#[inline(always)]
fn read_float(input: &[u8], pos: usize) -> Result<(i64, usize), ()> {
    let end = number_end(input, pos).ok_or(())?;
    let text = std::str::from_utf8(&input[pos..end]).map_err(|_| ())?;
    let value: f64 = text.parse().map_err(|_| ())?;
    if value.is_finite() {
        Ok((value.to_bits() as i64, end))
    } else {
        Err(())
    }
}

/// Format an IEEE-754 `f64` (passed as raw bit pattern `i64`) as a valid,
/// shortest round-trip RFC 8259 JSON number string, or `"null"` for `NaN`/`Inf`.
#[no_mangle]
pub extern "C" fn pith_json_format_float(bits: i64) -> *mut i8 {
    let n = f64::from_bits(bits as u64);
    if !n.is_finite() {
        return crate::pith_copy_bytes_to_cstring(b"null");
    }
    if n == 0.0 {
        return crate::pith_copy_bytes_to_cstring(b"0");
    }
    let abs = n.abs();
    let s = if abs < 1e-6 || abs >= 1e15 {
        format!("{:e}", n)
    } else {
        format!("{}", n)
    };
    crate::pith_copy_bytes_to_cstring(s.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the float a text starts with and how many bytes it took.
    fn float_at_start(text: &str) -> Option<(f64, usize)> {
        let (bits, end) = read_float(text.as_bytes(), 0).ok()?;
        Some((f64::from_bits(bits as u64), end))
    }

    #[test]
    fn a_float_takes_every_json_number_form() {
        for (text, value) in [
            ("1.5", 1.5),
            ("-2.25", -2.25),
            ("1e10", 1e10),
            ("2.5E-3", 2.5e-3),
            ("0e+1", 0.0),
            ("3", 3.0),
            ("-7", -7.0),
            ("1.7976931348623157e308", f64::MAX),
            ("5e-324", f64::from_bits(1)),
        ] {
            assert_eq!(float_at_start(text), Some((value, text.len())), "{text}");
        }
    }

    #[test]
    fn negative_zero_keeps_its_sign() {
        let (value, _) = float_at_start("-0.0").unwrap();
        assert_eq!(value, 0.0);
        assert!(value.is_sign_negative());
    }

    #[test]
    fn a_number_outside_the_json_grammar_is_refused_or_ends_early() {
        for text in ["1e309", "-1e309", "1e", "1e+", "1.", "-.5", ".5", "+5", "-", "", "1.e1"] {
            assert_eq!(float_at_start(text), None, "{text}");
        }
        // the caller finds the rest where a comma or a bracket belongs
        for (text, value, end) in [("1-2", 1.0, 1), ("1.2.3", 1.2, 3), ("010", 0.0, 1), ("-01", -0.0, 2), ("1+", 1.0, 1)] {
            assert_eq!(float_at_start(text), Some((value, end)), "{text}");
        }
    }

    #[test]
    fn float_bits_converts_a_span_or_refuses_it() {
        let doc = b"x:-0.0,1e309,2.5";
        let ptr = doc.as_ptr() as i64;
        unsafe {
            assert_eq!(pith_json_float_bits(ptr, 2, 6), (-0.0f64).to_bits() as i64);
            assert_eq!(pith_json_float_bits(ptr, 7, 12), JSON_FLOAT_REFUSED);
            assert_eq!(pith_json_float_bits(ptr, 13, 16), 2.5f64.to_bits() as i64);
            assert_eq!(pith_json_float_bits(ptr, 13, 13), JSON_FLOAT_REFUSED);
            assert_eq!(pith_json_float_bits(0, 0, 1), JSON_FLOAT_REFUSED);
        }
        assert!(f64::from_bits(JSON_FLOAT_REFUSED as u64).is_nan());
    }

    #[test]
    fn pith_json_format_float_handles_specials_and_lossless_roundtrip() {
        let cases: &[(f64, &str)] = &[
            (f64::NAN, "null"),
            (f64::INFINITY, "null"),
            (f64::NEG_INFINITY, "null"),
            (0.0, "0"),
            (-0.0, "0"),
            (42.0, "42"),
            (1e-7, "1e-7"),
            (0.1 + 0.2, "0.30000000000000004"),
        ];
        for &(val, expected) in cases {
            let ptr = pith_json_format_float(val.to_bits() as i64);
            assert!(!ptr.is_null());
            let got = unsafe { std::ffi::CStr::from_ptr(ptr).to_str().unwrap().to_owned() };
            unsafe { crate::pith_cstring_release(ptr) };
            assert_eq!(got, expected, "for float {val:?}");
        }
        for val in [f64::MAX, f64::MIN_POSITIVE, -1.2345678901234567e-100, 1e21] {
            let ptr = pith_json_format_float(val.to_bits() as i64);
            let got = unsafe { std::ffi::CStr::from_ptr(ptr).to_str().unwrap().to_owned() };
            unsafe { crate::pith_cstring_release(ptr) };
            let reparsed: f64 = got.parse().expect("valid JSON float");
            assert_eq!(reparsed.to_bits(), val.to_bits(), "round-trip for {got}");
        }
    }
}
