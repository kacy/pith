//! The kinds of a counted value, as the numbers that say how to release one and what it can
//! lead to. A list and a channel have the kind of their elements, a map that of its values, and
//! a closure that of each capture. A tracer gives `pith_cc_visit` the kind of each child.
//!
//! The numbers are in the IR, which gets them from `ir_element_tag_code` in
//! `compiler/ir_storage_emit.pith`, and `std/runtime/table.pith` names the ones that it looks
//! at. 0 is a value without a count. `RUNTIME_ABI` covers the constants below, so a seed or an
//! `ir_driver` with other numbers is refused.

pub const STRING: u8 = 1;
pub const LIST: u8 = 2;
/// Everything with the header of a struct: a map, a tuple and the box of an optional too.
pub const STRUCT: u8 = 4;
pub const BYTES: u8 = 5;
pub const CLOSURE: u8 = 6;
/// A weak reference to a struct, which only a closure and a tracer have.
pub const WEAK: u8 = 7;
pub const CHANNEL: u8 = 8;
/// A Mutex, WaitGroup, Semaphore or AtomicInt.
pub const SYNC: u8 = 9;

/// Whether a value of this kind can be part of a cycle: it owns others, which can lead back.
#[inline(always)]
pub(crate) fn can_be_in_cycle(kind: u8) -> bool {
    matches!(kind, LIST | STRUCT | CLOSURE | CHANNEL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::list::element_tag_from_code;

    /// Pith can't ask for the numbers, so the emitter and the library have them too.
    #[test]
    fn pith_has_the_same_numbers() {
        let emitter = include_str!("../../compiler/ir_storage_emit.pith");
        let library = include_str!("../../std/runtime/table.pith");
        let kinds = [
            ("string", "TEXTS", STRING),
            ("list", "LISTS", LIST),
            ("tuple", "STRUCTS", STRUCT),
            ("bytes", "", BYTES),
            ("closure", "CLOSURES", CLOSURE),
            ("weak", "", WEAK),
            ("channel", "CHANNELS", CHANNEL),
            ("sync", "", SYNC),
        ];
        for (kind, name, number) in kinds {
            assert!(emitter.contains(&format!("\"{kind}\" => {number}\n")), "{kind} is {number}");
            let named = format!("{name} := {number}");
            let is_named = library.lines().any(|line| line.trim_start_matches("pub ") == named);
            assert!(name.is_empty() || is_named, "{name} is {number}");
            // a list has the same number, and can't have weak elements
            assert_eq!(element_tag_from_code(number) as u8, if number == WEAK { 0 } else { number });
        }
    }
}
