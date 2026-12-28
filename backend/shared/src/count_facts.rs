//! What the count checker, `backend/shared/pith`, has to know about the runtime.

use pith_runtime::abi::child_kind;

/// A line for each runtime function, from `runtime/abi/runtime_ownership.txt`: its
/// name, what its result is, and what it does with the count of each argument.
const OWNERSHIP: &str = include_str!(concat!(env!("OUT_DIR"), "/runtime_ownership.txt"));

/// The text of `facts.txt`, a fact on each line. `facts.pith` reads it.
pub fn count_facts() -> String {
    format!("weak_tag {}\n{OWNERSHIP}", child_kind::WEAK)
}
