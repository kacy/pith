//! Text IR parsing, literal decoding and operand validation.

use crate::runtime_table::AbiType;
use crate::CompileError;

/// Validate combined IR wire-contract syntax (`call`, `callc`, `salloc`, `field`)
/// without allocating per-line token vectors.
pub fn validate_combined_ir_contract(ir_text: &str) -> Result<(), String> {
    for (index, raw_line) in ir_text.lines().enumerate() {
        let line_no = index + 1;
        let line = raw_line.trim();
        if line.starts_with("call ") || line.starts_with("callc ") {
            let op = if line.starts_with("callc ") { "callc" } else { "call" };
            let mut parts = line.split_whitespace();
            let _op = parts.next();
            let _dst = parts.next();
            let _target = parts.next();
            let Some(retkind) = parts.next() else {
                return Err(format!(
                    "IR contract error on line {}: malformed {}",
                    line_no, op
                ));
            };
            let Some(nargs) = parts.next() else {
                return Err(format!(
                    "IR contract error on line {}: malformed {}",
                    line_no, op
                ));
            };
            if retkind.parse::<usize>().is_ok() || nargs.parse::<usize>().is_err() {
                return Err(format!(
                    "IR contract error on line {}: {} instructions must include an explicit return kind",
                    line_no, op
                ));
            }
        } else if line.starts_with("salloc ") {
            let mut parts = line.split_whitespace();
            let _op = parts.next();
            let _dst = parts.next();
            let Some(kind) = parts.next() else {
                return Err(format!(
                    "IR contract error on line {}: malformed salloc",
                    line_no
                ));
            };
            let Some(nargs) = parts.next() else {
                return Err(format!(
                    "IR contract error on line {}: malformed salloc",
                    line_no
                ));
            };
            if kind.parse::<usize>().is_ok() || nargs.parse::<usize>().is_err() {
                return Err(format!(
                    "IR contract error on line {}: salloc instructions must include an explicit type kind and field count",
                    line_no
                ));
            }
        } else if line.starts_with("field ") {
            let mut parts = line.split_whitespace();
            let _op = parts.next();
            let _dst = parts.next();
            let _obj = parts.next();
            let offset = parts.next();
            if offset.is_none_or(|tok| tok.parse::<i32>().is_err()) {
                return Err(format!(
                    "IR contract error on line {}: field instructions must include an explicit offset",
                    line_no
                ));
            }
        }
    }
    Ok(())
}

/// The text of a `string ID "..."` line: what lies between its first quote
/// and the closing one, with the IR's escapes decoded. `{{` and `}}` stand
/// for a literal brace, and so do `\{` and `\}`; `\n`, `\t`, `\r`, `\0`, `\\`
/// and `\"` for their characters. the lexer reports any other escape, so a
/// backslash left over here is kept as written.
pub fn decode_string_literal(line: &str) -> String {
    let rest = &line[line.find('"').unwrap_or(0)..];
    // strip exactly one quote at each end; trim_matches would also eat the
    // quote of a trailing `\"`
    let raw = if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
        &rest[1..rest.len() - 1]
    } else {
        rest
    };
    // accumulated as bytes, not chars: `byte as char` maps a byte to the
    // code point of the same value, so the two bytes of a utf8 character
    // each got re-encoded and "café" came out as "cafÃ©". the escapes are
    // all ascii, and `raw` is valid utf8, so the assembled bytes are too.
    let bytes = raw.as_bytes();
    let mut content: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut j = 0;
    while j < bytes.len() {
        let next = bytes.get(j + 1).copied();
        let decoded = match (bytes[j], next) {
            (b'{', Some(b'{')) => Some(b'{'),
            (b'}', Some(b'}')) => Some(b'}'),
            (b'\\', Some(b'n')) => Some(b'\n'),
            (b'\\', Some(b't')) => Some(b'\t'),
            (b'\\', Some(b'\\')) => Some(b'\\'),
            (b'\\', Some(b'"')) => Some(b'"'),
            (b'\\', Some(b'r')) => Some(b'\r'),
            (b'\\', Some(b'0')) => Some(b'\0'),
            (b'\\', Some(b'{')) => Some(b'{'),
            (b'\\', Some(b'}')) => Some(b'}'),
            _ => None,
        };
        match decoded {
            Some(byte) => {
                content.push(byte);
                j += 2;
            }
            None => {
                content.push(bytes[j]);
                j += 1;
            }
        }
    }
    String::from_utf8(content)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// One `func ... endfunc` block of the IR: its name, its declared return
/// kind, its parameter names in order, and its other lines.
pub struct IrFunction<'a> {
    pub name: &'a str,
    pub declared_nparam: Option<usize>,
    pub retkind: &'a str,
    pub params: Vec<String>,
    pub body: Vec<&'a str>,
}

/// Every function block in the stream, in order. A name defined twice (two
/// modules emitting the same helper) appears twice; the first definition is
/// the one compiled.
pub fn ir_functions<'a>(lines: &[&'a str]) -> Vec<IrFunction<'a>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let mut header = lines[i].split_whitespace();
        i += 1;
        if header.next() != Some("func") {
            continue;
        }
        let Some(name) = header.next() else {
            continue;
        };
        let declared_nparam = header.next().and_then(|tok| tok.parse::<usize>().ok());
        let retkind = header.next().unwrap_or("");
        let mut params: Vec<String> = Vec::new();
        let mut body: Vec<&'a str> = Vec::new();
        while i < lines.len() {
            let mut parts = lines[i].split_whitespace();
            match (parts.next(), parts.next()) {
                (Some("endfunc"), _) => {
                    i += 1;
                    break;
                }
                (Some("param"), Some(param)) => {
                    params.push(param.to_string());
                }
                _ => body.push(lines[i]),
            }
            i += 1;
        }
        out.push(IrFunction { name, declared_nparam, retkind, params, body });
    }
    out
}

pub fn is_count_mark(line: &str) -> bool {
    let line = line.trim_start();
    line == "mark" || line.starts_with("mark ")
}

/// A `-> T!` function whose ok value fits one register returns two values
/// instead of a heap-allocated result box: `(is_ok: i64, payload)`. The payload
/// carries the ok value when is_ok=1, else the error-message string pointer.
/// `result_reg` uses an i64 payload (ints, handles, pointers); `result_reg_f`
/// uses an f64 payload for float ok values. Any other retkind is the normal
/// single-i64 return. Callers and the callee agree via this retkind string.
pub fn result_abi_payload_type(retkind: &str) -> Option<AbiType> {
    match retkind {
        "result_reg" => Some(AbiType::I64),
        "result_reg_f" => Some(AbiType::F64),
        _ => None,
    }
}

pub fn parse_call_shape<'a>(parts: &'a [&'a str]) -> Option<(&'a str, &'a str, usize, usize)> {
    if parts.len() < 5 {
        return None;
    }

    let fname = parts[2];
    if parts[3].parse::<usize>().is_ok() {
        return None;
    }
    let nargs = parts[4].parse::<usize>().ok()?;
    Some((fname, parts[3], nargs, 5))
}

pub fn parse_reg(s: &str, instruction: &str, func_name: &str) -> Result<usize, CompileError> {
    s.parse::<usize>().map_err(|_| {
        CompileError::ModuleError(format!(
            "IR consumer: invalid destination register '{}' in {}: {}",
            s, func_name, instruction
        ))
    })
}

fn split_radix_prefix(raw: &str) -> Option<(u32, &str)> {
    match raw.as_bytes() {
        [b'0', b'x' | b'X', ..] => Some((16, &raw[2..])),
        [b'0', b'b' | b'B', ..] => Some((2, &raw[2..])),
        [b'0', b'o' | b'O', ..] => Some((8, &raw[2..])),
        _ => None,
    }
}

// An integer literal operand, with the 0x / 0b / 0o prefixes the emitter uses.
// A token that does not parse is malformed IR, so this reports it rather than
// coercing to 0 and miscompiling silently.
pub fn parse_i64_operand(
    s: &str,
    what: &str,
    instruction: &str,
    func_name: &str,
) -> Result<i64, CompileError> {
    let parsed: Result<i64, ()> = if let Some(rest) = s.strip_prefix('-') {
        if let Some((radix, digits)) = split_radix_prefix(rest) {
            u64::from_str_radix(digits, radix)
                .ok()
                .filter(|&v| v <= (i64::MAX as u64) + 1)
                .map(|v| v.wrapping_neg() as i64)
                .ok_or(())
        } else {
            s.parse::<i64>().map_err(|_| ())
        }
    } else if let Some((radix, digits)) = split_radix_prefix(s) {
        // accept full 64-bit unsigned bit patterns (UInt64 globals/constants >= 2^63)
        u64::from_str_radix(digits, radix)
            .map(|v| v as i64)
            .map_err(|_| ())
    } else {
        s.parse::<u64>().map(|v| v as i64).map_err(|_| ())
    };
    parsed.map_err(|_| {
        CompileError::ModuleError(format!(
            "IR consumer: invalid {} '{}' in {}: {}",
            what, s, func_name, instruction
        ))
    })
}

// whether a call's retkind promises the destination register a real value.
// `void` says the register is never read, and `unknown` is the emitter
// admitting it does not know, so neither can contradict the callee.
pub fn retkind_expects_a_value(retkind: &str) -> bool {
    retkind != "void" && retkind != "unknown"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_literals_decode_their_escapes() {
        assert_eq!(decode_string_literal(r#"string m0s0 "a\nb\tc""#), "a\nb\tc");
        assert_eq!(
            decode_string_literal(r#"string 1 "{{x}} \"q\" \\ \0""#),
            "{x} \"q\" \\ \0"
        );
        // a trailing escaped quote keeps its quote
        assert_eq!(decode_string_literal(r#"string 1 "say \"""#), "say \"");
        // an escaped brace is the brace; an unknown escape (which the lexer
        // reports before any ir exists) and a lone brace stay as written
        assert_eq!(decode_string_literal(r#"string 1 "\{x\}""#), "{x}");
        assert_eq!(decode_string_literal(r#"string 1 "\q { }""#), "\\q { }");
        assert_eq!(decode_string_literal("string 1 \"café\""), "café");
    }

    #[test]
    fn parse_call_shape_requires_explicit_retkind() {
        let old = vec!["call", "7", "print", "1", "3"];
        let new = vec!["call", "8", "char_at", "string", "2", "1", "2"];
        let imported_struct = vec!["call", "9", "advance_token", "struct:Token", "0"];

        assert_eq!(parse_call_shape(&old), None);
        assert_eq!(parse_call_shape(&new), Some(("char_at", "string", 2, 5)));
        assert_eq!(
            parse_call_shape(&imported_struct),
            Some(("advance_token", "struct:Token", 0, 5))
        );
    }

    #[test]
    fn parse_i64_operand_accepts_full_u64_and_i64_min_literals() {
        assert_eq!(
            parse_i64_operand("0xFFFFFFFFFFFFFFFF", "constant", "iconst", "main").unwrap(),
            -1i64
        );
        assert_eq!(
            parse_i64_operand("18446744073709551615", "constant", "iconst", "main").unwrap(),
            -1i64
        );
        assert_eq!(
            parse_i64_operand("-0x8000000000000000", "constant", "iconst", "main").unwrap(),
            i64::MIN
        );
        assert!(parse_i64_operand("-0x8000000000000001", "constant", "iconst", "main").is_err());
    }

    #[test]
    fn ir_functions_parses_param_names_and_ignores_optional_kind() {
        let ir = "\
    func f 6 int
    param float
    param word
    param string
    param s string
    param x float
    param y int float
    ret 0
    endfunc
    ";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = ir_functions(&lines);
        assert_eq!(funcs.len(), 1);
        assert_eq!(
            funcs[0].params,
            vec!["float", "word", "string", "s", "x", "y"]
        );
    }
}
