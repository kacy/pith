//! Functions of C libraries that a program calls: the IR's `extern` lines.

/// The machine type of a C function's parameter or result. The IR hands
/// over every value as a word, so a backend cuts an argument to a narrower type and
/// widens a narrower result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineType {
    Void,
    Bool,
    Float { bits: u8 },
    Int { bits: u8, signed: bool },
}

impl MachineType {
    fn parse(word: &str) -> Option<Self> {
        let int = |bits, signed| Some(MachineType::Int { bits, signed });
        match word {
            "void" => Some(MachineType::Void),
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
            _ => None,
        }
    }
}

/// `extern NAME RESULT [PARAM...]`. The IR calls the function `c.NAME`. For one that
/// takes `...`, the name goes on with the types that a call gives in that place.
#[derive(Debug, PartialEq, Eq)]
pub struct ExternFunction<'a> {
    pub name: &'a str,
    pub result: MachineType,
    pub params: Vec<MachineType>,
    /// How many parameters come before `...`, for a function that has it.
    pub fixed: Option<usize>,
}

impl<'a> ExternFunction<'a> {
    pub fn parse(line: &'a str) -> Option<Result<Self, String>> {
        let words: Vec<&str> = line.strip_prefix("extern ")?.split_ascii_whitespace().collect();
        let (&name, words) = words.split_first().unwrap_or((&"", &[]));
        // the result is ahead of the parameters
        let fixed = words.iter().position(|&word| word == "...").map(|at| at.saturating_sub(1));
        let types = words
            .iter()
            .filter(|&&word| word != "...")
            .map(|word| MachineType::parse(word).ok_or_else(|| format!("extern {name} has the unknown type '{word}'")));
        Some(types.collect::<Result<Vec<_>, _>>().and_then(|mut types| {
            if types.is_empty() {
                return Err(format!("extern {name} has no result type"));
            }
            let result = types.remove(0);
            if types.contains(&MachineType::Void) {
                return Err(format!("extern {name} has a void parameter"));
            }
            Ok(ExternFunction { name, result, params: types, fixed })
        }))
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

/// The C functions that a program declares.
pub fn extern_functions<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Vec<ExternFunction<'a>>, String> {
    lines.filter_map(ExternFunction::parse).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extern_lines_give_the_machine_types() {
        let found = ExternFunction::parse("extern f i32 i8 u16 f64 bool f32").unwrap().unwrap();
        assert_eq!(found.callee(), "c.f");
        assert_eq!(found.result, MachineType::Int { bits: 32, signed: true });
        assert_eq!(found.params[1], MachineType::Int { bits: 16, signed: false });
        assert_eq!(found.params[2..], [MachineType::Float { bits: 64 }, MachineType::Bool, MachineType::Float { bits: 32 }]);
        assert_eq!(found.fixed, None);
        let printf = ExternFunction::parse("extern printf.i32.f64 i32 i64 ... i32 f64").unwrap().unwrap();
        assert_eq!((printf.symbol(), printf.fixed, printf.params.len()), ("printf", Some(1), 3));
        assert!(ExternFunction::parse("call 1 f int 0").is_none());
        for bad in ["extern f", "extern f i128", "extern f i32 void"] {
            assert!(ExternFunction::parse(bad).unwrap().is_err(), "{bad}");
        }
    }
}
