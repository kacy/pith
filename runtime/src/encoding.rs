//! Number parsing: the `parse_float` builtin.

use crate::ffi_util::{result_err, result_ok, with_cstr_str, ResultPair};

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

/// Parse a string to a float, as the (is_ok, payload) register pair: the f64's
/// bit pattern, so that every value round-trips, a signed zero included, or an
/// owned message.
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

#[cfg(test)]
mod tests {
    use super::pith_parse_float;
    use crate::collections::alloc_probe::allocations_during;
    use crate::ffi_util::unbox_result;
    use std::ffi::CString;

    // a successful parse hands its value back in two registers: no result box
    // and no allocation of any kind. more calls than the struct pool can hold
    // blocks for, with nothing released in between, so a box would have to
    // come from the allocator on most of them.
    #[test]
    fn a_successful_parse_allocates_nothing() {
        let float_text = CString::new("2.5").unwrap();
        let count = allocations_during(|| {
            for _ in 0..2000 {
                let float_pair = unsafe { pith_parse_float(float_text.as_ptr()) };
                assert_eq!(
                    (float_pair.is_ok, float_pair.payload),
                    (1, 2.5f64.to_bits() as i64)
                );
            }
        });
        assert_eq!(count, 0);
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
}
