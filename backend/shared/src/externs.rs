//! Functions of C libraries that a program calls: the IR's `extern` and
//! `link` lines.

/// The machine type of a C function's parameter or result. The IR hands
/// over every value as a word, so a backend cuts an argument to a narrower type and
/// widens a narrower result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineType {
    Void,
    Bool,
    Float,
    Int { bits: u8, signed: bool },
}

impl MachineType {
    fn parse(word: &str) -> Option<Self> {
        let int = |bits, signed| Some(MachineType::Int { bits, signed });
        match word {
            "void" => Some(MachineType::Void),
            "bool" => Some(MachineType::Bool),
            "f64" => Some(MachineType::Float),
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

/// `extern NAME RESULT [PARAM...]`. The IR calls the function `c.NAME`.
#[derive(Debug, PartialEq, Eq)]
pub struct ExternFunction<'a> {
    pub name: &'a str,
    pub result: MachineType,
    pub params: Vec<MachineType>,
}

impl<'a> ExternFunction<'a> {
    pub fn parse(line: &'a str) -> Option<Result<Self, String>> {
        let mut words = line.strip_prefix("extern ")?.split_ascii_whitespace();
        let name = words.next().unwrap_or("");
        let types = words.map(|word| MachineType::parse(word).ok_or_else(|| format!("extern {name} has the unknown type '{word}'")));
        Some(types.collect::<Result<Vec<_>, _>>().and_then(|mut types| {
            if types.is_empty() {
                return Err(format!("extern {name} has no result type"));
            }
            let result = types.remove(0);
            if types.contains(&MachineType::Void) {
                return Err(format!("extern {name} has a void parameter"));
            }
            Ok(ExternFunction { name, result, params: types })
        }))
    }

    /// What the IR calls it.
    pub fn callee(&self) -> String {
        format!("c.{}", self.name)
    }
}

/// The C functions that a program declares.
pub fn extern_functions<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Vec<ExternFunction<'a>>, String> {
    lines.filter_map(ExternFunction::parse).collect()
}

/// The library that a `link` line names, as the linker's `-l` takes it.
pub fn linked_library(line: &str) -> Option<Result<&str, String>> {
    let name = line.strip_prefix("link ")?;
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.');
    let is_name = !name.is_empty() && name.bytes().all(is_plain);
    Some(if is_name { Ok(name) } else { Err(format!("link has the library name '{name}'")) })
}

/// The libraries that a program links besides the ones the runtime needs.
pub fn linked_libraries(ir_text: &str) -> Result<Vec<String>, String> {
    ir_text.lines().filter_map(linked_library).map(|name| name.map(str::to_string)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extern_lines_give_the_machine_types() {
        let found = ExternFunction::parse("extern f i32 i8 u16 f64 bool").unwrap().unwrap();
        assert_eq!(found.callee(), "c.f");
        assert_eq!(found.result, MachineType::Int { bits: 32, signed: true });
        assert_eq!(found.params[1], MachineType::Int { bits: 16, signed: false });
        assert_eq!(found.params[2..], [MachineType::Float, MachineType::Bool]);
        assert!(ExternFunction::parse("call 1 f int 0").is_none());
        for bad in ["extern f", "extern f i128", "extern f i32 void"] {
            assert!(ExternFunction::parse(bad).unwrap().is_err(), "{bad}");
        }
    }

    #[test]
    fn link_lines_take_plain_library_names() {
        assert_eq!(linked_libraries("func f 0 int\nlink m\nlink sqlite3").unwrap(), ["m", "sqlite3"]);
        assert!(linked_libraries("link a/b").is_err());
        assert!(linked_libraries("link m -Wl,x").is_err());
    }
}
