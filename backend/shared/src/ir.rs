//! Text IR parsing, literal decoding and operand validation.

use crate::externs::{linked_library, ExternFunction};
use crate::runtime_table::AbiType;
use crate::CompileError;

/// Check that every function has its end, and every instruction the operands its
/// form needs (docs/ir-contract.md), so a back end can index them.
pub fn validate_combined_ir_contract(ir_text: &str) -> Result<(), String> {
    let mut open = None;
    for (index, line) in ir_text.lines().map(str::trim).enumerate() {
        let at = |e: String| format!("IR contract error on line {}: {e}", index + 1);
        check_operands(line).map_err(at)?;
        if let Some(function) = line.strip_prefix("func ") {
            if let Some(before) = open.replace(function) {
                return Err(at(format!("no endfunc for 'func {before}'")));
            }
        } else if line == "endfunc" {
            open = None;
        }
    }
    match open {
        Some(function) => Err(format!("IR contract error: no endfunc for 'func {function}'")),
        None => Ok(()),
    }
}

fn check_operands(line: &str) -> Result<(), String> {
    let mut words = line.split_ascii_whitespace();
    let op = words.next().unwrap_or("");
    let needed = match op {
        "extern" => return ExternFunction::parse(line).map_or(Ok(()), |found| found.map(drop)),
        "link" => return linked_library(line).map_or(Ok(()), |name| name.map(drop)),
        "ret" | "jmp" | "label" | "loc" | "struct" => 1,
        "iconst" | "fconst" | "strref" | "bnot" | "optflag" | "store" | "load" | "funcref"
        | "closure_ref" | "closure_stack" | "tuple_stack" | "ret2" => 2,
        "add" | "sub" | "mul" | "div" | "mod" | "udiv" | "urem" | "addnsw" | "addc" | "subc"
        | "mulc" | "uaddc" | "usubc" | "umulc" | "band" | "bor" | "bxor" | "and" | "or" | "shl"
        | "shr" | "rotl32" | "rotr32" | "rotl64" | "rotr64" | "eq" | "neq" | "lt" | "gt"
        | "lte" | "gte" | "ult" | "ugt" | "ulte" | "ugte" | "fadd" | "fsub" | "fmul" | "fdiv"
        | "feq" | "fneq" | "flt" | "fgt" | "flte" | "fgte" | "concat" | "sstore" | "brif"
        | "field" | "salloc" | "optval" => 3,
        "concatn" | "appendn" | "call" | "callc" | "calli" => 4,
        "rcall" => 5,
        _ => return Ok(()),
    };
    // the first few hold every operand looked at below.
    let mut operands = [""; 5];
    let mut given = 0;
    for word in words {
        if let Some(operand) = operands.get_mut(given) {
            *operand = word;
        }
        given += 1;
    }
    if given < needed {
        return Err(format!("{op} needs {needed} operands and has {given}"));
    }
    // the operand that counts the arguments, and the first argument.
    let (count, first) = match op {
        "loc" if operands[0].parse::<u32>().is_err() => {
            return Err(format!("loc has the line number '{}'", operands[0]));
        }
        "sstore" if operands[1].parse::<u32>().is_err() => {
            return Err(format!("sstore has the field index '{}'", operands[1]));
        }
        "field" if operands[2].parse::<i32>().is_err() => {
            return Err("field instructions must include an explicit offset".into());
        }
        "call" | "callc" | "calli" => (3, 4),
        "rcall" => (4, 5),
        "salloc" => (2, 3),
        "concatn" => (1, 2),
        "appendn" => (1, 3),
        _ => return Ok(()),
    };
    let Ok(mut arguments) = operands[count].parse::<usize>() else {
        return Err(format!("{op} has the argument count '{}'", operands[count]));
    };
    if op == "concatn" || op == "appendn" {
        // the high byte says which parts are integers.
        arguments &= 0xff;
    } else if operands[count - 1].parse::<usize>().is_ok() {
        return Err(format!("{op} instructions must include an explicit type"));
    }
    if given - first != arguments {
        return Err(format!("{op} counts {arguments} arguments and has {}", given - first));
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
    fn an_instruction_without_its_operands_is_refused() {
        let check = |line: &str| validate_combined_ir_contract(&format!("func main 0 int\n{line}\nendfunc\n"));
        for line in [
            "load 1 x", "jmp L1", "label L1 cold", "field 1 2 8", "call 1 f int 0", "rcall 1 2 f int 1 3",
            "salloc 1 Point 2 3 4", "concatn 9 258 3 4", "appendn 76 1 75 73", "tuple_stack 1 2",
            "string 0 \"load\"", "loc 7", "",
        ] {
            assert_eq!(check(line), Ok(()), "{line}");
        }
        for (line, message) in [
            ("load", "load needs 2 operands and has 0"),
            ("  eq 3 1", "eq needs 3 operands and has 2"),
            ("call 1 f int 2 3", "call counts 2 arguments and has 1"),
            ("call 1 f int 1 3 4", "call counts 1 arguments and has 2"),
            ("rcall 1 2 f int", "rcall needs 5 operands and has 4"),
            ("calli 1 2 int x", "calli has the argument count 'x'"),
            ("concatn 9 3 4 5", "concatn counts 3 arguments and has 2"),
            ("sstore 1 x 2", "sstore has the field index 'x'"),
            ("loc -1", "loc has the line number '-1'"),
            ("salloc 1 2 3 4", "salloc instructions must include an explicit type"),
        ] {
            assert_eq!(check(line), Err(format!("IR contract error on line 2: {message}")));
        }
        assert!(validate_combined_ir_contract("func f 0 int\niconst 1 0\nret 1\n").is_err());
        assert!(validate_combined_ir_contract("func f 0 int\nret 1\nfunc main 0 int\nret 1\nendfunc\n").is_err());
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
