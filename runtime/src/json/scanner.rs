//! Single-pass JSON token scanner, UTF-8/escape decoder, and value skipper.

use super::spec::{NestedAbort, NESTED_MAX_DEPTH};

pub(super) fn skip_ws(input: &[u8], mut pos: usize) -> usize {
    while pos < input.len() && matches!(input[pos], b' ' | b'\t' | b'\n' | b'\r') {
        pos += 1;
    }
    pos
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
/// filler, the generated flat decoder and the node parser agree on the value to
/// the last bit. It takes more than json does (`1.`, `.5`, `+5`, `NaN`), which
/// is why the grammar decides the span. An exponent past the type's range
/// comes back infinite and is refused here, which leaves
/// `1.7976931348623157e308` the largest value a field takes and `5e-324` the
/// smallest positive one. An integer (`3`) converts like any other number and
/// widens to `3.0`; `-0.0` keeps its sign.
#[inline(always)]
pub(super) fn nested_read_float(input: &[u8], pos: usize) -> Result<(i64, usize), ()> {
    let end = number_end(input, pos).ok_or(())?;
    let text = std::str::from_utf8(&input[pos..end]).map_err(|_| ())?;
    let value: f64 = text.parse().map_err(|_| ())?;
    if value.is_finite() {
        Ok((value.to_bits() as i64, end))
    } else {
        Err(())
    }
}

/// std.json's json_utf8_encode.
fn nested_push_utf8(out: &mut Vec<u8>, code: u32) {
    if code < 0x80 {
        out.push(code as u8);
    } else if code < 0x800 {
        out.push((0xC0 + code / 64) as u8);
        out.push((0x80 + code % 64) as u8);
    } else if code < 0x10000 {
        out.push((0xE0 + code / 4096) as u8);
        out.push((0x80 + (code / 64) % 64) as u8);
        out.push((0x80 + code % 64) as u8);
    } else {
        out.push((0xF0 + code / 262144) as u8);
        out.push((0x80 + (code / 4096) % 64) as u8);
        out.push((0x80 + (code / 64) % 64) as u8);
        out.push((0x80 + code % 64) as u8);
    }
}

fn nested_hex4(raw: &[u8], at: usize) -> Option<u32> {
    let mut code = 0u32;
    for d in 0..4 {
        let digit = match raw[at + d] {
            b @ b'0'..=b'9' => (b - b'0') as u32,
            b @ b'a'..=b'f' => (b - b'a' + 10) as u32,
            b @ b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        code = code * 16 + digit;
    }
    Some(code)
}

/// std.json's json_unescape_text: rfc 8259 escapes, a surrogate pair
/// combined into one code point, anything else invalid.
pub(super) fn nested_unescape(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let c = raw[i];
        if c != b'\\' {
            out.push(c);
            i += 1;
            continue;
        }
        if i + 1 >= raw.len() {
            return None;
        }
        match raw[i + 1] {
            b'"' | b'\\' | b'/' => out.push(raw[i + 1]),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(10),
            b'r' => out.push(13),
            b't' => out.push(9),
            b'u' => {
                if i + 5 >= raw.len() {
                    return None;
                }
                let mut code = nested_hex4(raw, i + 2)?;
                i += 6;
                if (0xD800..=0xDBFF).contains(&code) {
                    if i + 5 >= raw.len() || raw[i] != b'\\' || raw[i + 1] != b'u' {
                        return None;
                    }
                    let low = nested_hex4(raw, i + 2)?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return None;
                    }
                    code = 0x10000 + (code - 0xD800) * 1024 + (low - 0xDC00);
                    i += 6;
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    return None;
                }
                nested_push_utf8(&mut out, code);
                continue;
            }
            _ => return None,
        }
        i += 2;
    }
    Some(out)
}

/// std.json's parse_string_raw: the content of the string opening at
/// `pos`, decoded when it carried an escape, and the position after its
/// closing quote. `Err` is an unterminated string, a bad escape or a control
/// byte, which json writes as an escape.
pub(super) fn nested_read_string(input: &[u8], pos: usize) -> Result<(std::borrow::Cow<'_, [u8]>, usize), ()> {
    // one scan finds the end quote and whether a backslash sat before it,
    // so a string without escapes, which is nearly every one, is looked at
    // once and borrowed.
    let mut i = pos + 1;
    let mut escaped = false;
    let end = loop {
        if i >= input.len() {
            return Err(());
        }
        match input[i] {
            b'"' => break i,
            b'\\' => {
                escaped = true;
                i += 2;
            }
            0..=31 => return Err(()),
            _ => i += 1,
        }
    };
    let raw = &input[pos + 1..end];
    if !escaped {
        return Ok((std::borrow::Cow::Borrowed(raw), end + 1));
    }
    match nested_unescape(raw) {
        Some(decoded) => Ok((std::borrow::Cow::Owned(decoded), end + 1)),
        None => Err(()),
    }
}

#[inline(always)]
pub(super) fn nested_is_number_start(b: u8) -> bool {
    b.is_ascii_digit() || b == b'-'
}

/// The number at `pos` and the position after it: `Ok(None)` when it has a
/// fraction or an exponent and so parses as a float, `Err` when it is not a
/// json number or its integer is outside i64, as json.parse refuses it. The
/// digits are accumulated as a negative number, since i64::MIN has no positive
/// counterpart.
pub(super) fn nested_read_number(input: &[u8], pos: usize) -> Result<(Option<i64>, usize), ()> {
    let i = number_end(input, pos).ok_or(())?;
    let neg = input[pos] == b'-';
    let digits = &input[pos + usize::from(neg)..i];
    let mut value: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return Ok((None, i));
        }
        value = value.checked_mul(10).and_then(|v| v.checked_sub((b - b'0') as i64)).ok_or(())?;
    }
    let value = if neg { value } else { value.checked_neg().ok_or(())? };
    Ok((Some(value), i))
}

/// std.json's parse_value for a value nobody keeps: consumed with the
/// parser's grammar so a malformed value under an unknown key fails the
/// decode the way it always has. `depth` is the value's nesting level.
pub(super) fn nested_skip_value(input: &[u8], pos: usize, depth: usize) -> Result<usize, NestedAbort> {
    if depth > NESTED_MAX_DEPTH {
        return Err(NestedAbort::TooDeep);
    }
    let pos = skip_ws(input, pos);
    if pos >= input.len() {
        return Err(NestedAbort::Malformed);
    }
    let b = input[pos];
    if b == b'"' {
        return nested_read_string(input, pos).map(|(_, end)| end).map_err(NestedAbort::from);
    }
    if input[pos..].starts_with(b"true") || input[pos..].starts_with(b"null") {
        return Ok(pos + 4);
    }
    if input[pos..].starts_with(b"false") {
        return Ok(pos + 5);
    }
    if b == b'[' {
        return nested_skip_array(input, pos, depth);
    }
    if b == b'{' {
        return nested_skip_object(input, pos, depth);
    }
    if nested_is_number_start(b) {
        return nested_read_number(input, pos).map(|(_, end)| end).map_err(NestedAbort::from);
    }
    Err(NestedAbort::Malformed)
}

/// What follows a value inside an array or object: a comma with more to
/// come, or the closing byte.
pub(super) enum NestedSep {
    /// a comma; the position is the first byte after it that is not space
    More(usize),
    /// the closing byte; the position is the one after it
    Closed(usize),
}

/// The separator after a value that ends at `pos`, in a container closed by
/// `close`. Anything else, the end of the input included, is malformed,
/// as it is to the node parser. The object and map fill loops spell this
/// out in place: through this helper the nested decode bench ran 4% slower,
/// while the list loop runs 6% slower without it.
#[inline(always)]
pub(super) fn nested_after_value(input: &[u8], pos: usize, close: u8) -> Result<NestedSep, NestedAbort> {
    let pos = skip_ws(input, pos);
    match input.get(pos) {
        Some(&b',') => Ok(NestedSep::More(skip_ws(input, pos + 1))),
        Some(&c) if c == close => Ok(NestedSep::Closed(pos + 1)),
        _ => Err(NestedAbort::Malformed),
    }
}

/// The position after the colon that must follow an object key ending at
/// `pos`.
#[inline(always)]
pub(super) fn nested_expect_colon(input: &[u8], pos: usize) -> Result<usize, NestedAbort> {
    let pos = skip_ws(input, pos);
    if input.get(pos) == Some(&b':') {
        Ok(pos + 1)
    } else {
        Err(NestedAbort::Malformed)
    }
}

/// The parser's array branch for an array nobody keeps.
fn nested_skip_array(input: &[u8], pos: usize, depth: usize) -> Result<usize, NestedAbort> {
    let mut pos = skip_ws(input, pos + 1);
    if input.get(pos) == Some(&b']') {
        return Ok(pos + 1);
    }
    loop {
        pos = nested_skip_value(input, pos, depth + 1)?;
        match nested_after_value(input, pos, b']')? {
            NestedSep::More(next) => pos = next,
            NestedSep::Closed(end) => return Ok(end),
        }
    }
}

/// The parser's object branch for an object nobody keeps.
fn nested_skip_object(input: &[u8], pos: usize, depth: usize) -> Result<usize, NestedAbort> {
    let mut pos = skip_ws(input, pos + 1);
    if input.get(pos) == Some(&b'}') {
        return Ok(pos + 1);
    }
    loop {
        if input.get(pos) != Some(&b'"') {
            return Err(NestedAbort::Malformed);
        }
        let (_, after_key) = nested_read_string(input, pos)?;
        pos = nested_expect_colon(input, after_key)?;
        pos = nested_skip_value(input, pos, depth + 1)?;
        match nested_after_value(input, pos, b'}')? {
            NestedSep::More(next) => pos = next,
            NestedSep::Closed(end) => return Ok(end),
        }
    }
}
