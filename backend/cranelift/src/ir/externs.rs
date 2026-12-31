//! Functions of C libraries that a program calls, and its own that C calls: the IR's
//! `extern` and `callback` lines.

/// The machine type of a C function's parameter or result. The IR hands
/// over every value as a word, so a backend cuts an argument to a narrower type and
/// widens a narrower result. `MACHINE_TYPES` in `backend/ir/check.pith` has every name, and the
/// one in `backend/llvm/pith/externs.pith` says the same for LLVM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineType {
    Bool,
    Float { bits: u8 },
    Int { bits: u8, signed: bool },
    /// Where C writes a struct that it returns.
    ResultAddress,
}

impl MachineType {
    fn parse(word: &str) -> Option<Self> {
        let int = |bits, signed| Some(MachineType::Int { bits, signed });
        match word {
            "bool" => Some(MachineType::Bool),
            "f32" => Some(MachineType::Float { bits: 32 }),
            "f64" => Some(MachineType::Float { bits: 64 }),
            "i8" => int(8, true),
            "u8" => int(8, false),
            "i16" => int(16, true),
            "u16" => int(16, false),
            "i32" => int(32, true),
            "u32" => int(32, false),
            "i64" => int(64, true),
            _ if word.starts_with("sret:") => Some(MachineType::ResultAddress),
            _ => None,
        }
    }
}

/// `extern NAME RESULT [PARAM...]`. The IR calls the function `c.NAME`. For one that
/// takes `...`, the name goes on with the types that a call gives in that place.
///
/// RESULT is `void`, a type, or the types of the parts that a struct comes back in, such as
/// `i64+f64`. The call then has one more argument ahead of the others, the address that the
/// parts go to.
///
/// `callback NAME RESULT [PARAM...]` is for a function of the program that C calls.
#[derive(Debug, PartialEq, Eq)]
pub struct ExternFunction<'a> {
    pub name: &'a str,
    pub results: Vec<MachineType>,
    pub params: Vec<MachineType>,
    /// How many parameters come before `...`, for a function that has it.
    pub fixed: Option<usize>,
}

impl<'a> ExternFunction<'a> {
    /// Read a line that starts with `kind`.
    fn parse(line: &'a str, kind: &str) -> Option<Result<Self, String>> {
        let mut words = line.split_ascii_whitespace();
        if words.next() != Some(kind) {
            return None;
        }
        let name = words.next().unwrap_or("");
        let Some(result) = words.next() else {
            return Some(Err(format!("{kind} {name} has no result type")));
        };
        let params: Vec<&str> = words.collect();
        let fixed = params.iter().position(|&word| word == "...");
        let read = |word: &str| MachineType::parse(word).ok_or_else(|| format!("{kind} {name} has the unknown type '{word}'"));
        let results = result.split('+').filter(|&word| word != "void").map(read).collect::<Result<_, _>>();
        let params = params.into_iter().filter(|&word| word != "...").map(read).collect::<Result<_, _>>();
        Some(results.and_then(|results| Ok(ExternFunction { name, results, params: params?, fixed })))
    }

    /// What the IR calls it.
    pub fn callee(&self) -> String {
        format!("c.{}", self.name)
    }

    /// What the linker calls it.
    pub fn symbol(&self) -> &'a str {
        self.name.split('.').next().unwrap_or(self.name)
    }
}

/// The functions in a program's lines of a kind, `extern` or `callback`.
pub fn c_functions<'a>(
    lines: impl Iterator<Item = &'a str>,
    kind: &str,
) -> Result<Vec<ExternFunction<'a>>, String> {
    lines.filter_map(|line| ExternFunction::parse(line, kind)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extern_lines_give_the_machine_types() {
        let found = ExternFunction::parse("extern f i32 i8 u16 f64 bool f32", "extern").unwrap().unwrap();
        assert_eq!(found.callee(), "c.f");
        assert_eq!(found.results, [MachineType::Int { bits: 32, signed: true }]);
        assert_eq!(found.params[1], MachineType::Int { bits: 16, signed: false });
        assert_eq!(found.params[2..], [MachineType::Float { bits: 64 }, MachineType::Bool, MachineType::Float { bits: 32 }]);
        assert_eq!(found.fixed, None);
        let printf = ExternFunction::parse("extern printf.i32.f64 i32 i64 ... i32 f64", "extern").unwrap().unwrap();
        assert_eq!((printf.symbol(), printf.fixed, printf.params.len()), ("printf", Some(1), 3));
        let parts = ExternFunction::parse("extern f i64+f64 i64", "extern").unwrap().unwrap();
        assert_eq!((parts.results.len(), parts.params.len()), (2, 1));
        let memory = ExternFunction::parse("extern f void sret:24", "extern").unwrap().unwrap();
        assert_eq!((memory.results.len(), memory.params), (0, vec![MachineType::ResultAddress]));
        assert!(ExternFunction::parse("call 1 f int 0", "extern").is_none());
        for bad in ["extern f", "extern f i128", "extern f i32 void"] {
            assert!(ExternFunction::parse(bad, "extern").unwrap().is_err(), "{bad}");
        }
    }
}
