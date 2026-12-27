//! What the Pith version of this checker, `backend/shared/pith`, works from: the
//! IR, and the facts that are written down on this side.

use super::borrows::COPYING_NAME_PARTS;
use super::untagged_stores::{TAG_DEPENDENT_STORES, UNTAGGED_CTORS};
use super::writes::EVICTING_NAME_PARTS;
use super::{NEVER_RETURN, PLAIN_OPS, RELEASES, RETAINS, SCALAR_KINDS};
use crate::ir_symbols::*;
use crate::runtime_ownership::{ArgOwnership, ResultValue, runtime_ownership_rows};
use pith_runtime::abi::child_kind;
use std::path::Path;

/// Write the files that `count_checker` reads to `dir`.
pub fn write_handoff(ir_text: &str, dir: &Path) -> std::io::Result<()> {
    std::fs::write(dir.join("program.ir"), ir_text)?;
    std::fs::write(dir.join("facts.txt"), facts())
}

/// `facts.txt`, a fact on each line. `facts.pith` reads it.
fn facts() -> String {
    let weak_tag = child_kind::WEAK.to_string();
    let names = [
        ("tuple_cascade", TUPLE_CASCADE),
        ("tuple_stack_cascade", TUPLE_STACK_CASCADE),
        ("result_arg_release", RESULT_ARG_RELEASE),
        ("kinded_release", KINDED_RELEASE),
        ("result_unshare", RESULT_UNSHARE),
        ("json_field", JSON_FIELD_PREFIX),
        ("init_globals", INIT_GLOBALS),
        ("weak_tag", &weak_tag),
    ];
    let lists = [
        ("retains", RETAINS),
        ("releases", RELEASES),
        ("untagged_constructors", UNTAGGED_CTORS),
        ("never_return", NEVER_RETURN),
        ("plain_ops", PLAIN_OPS),
        ("scalar_kinds", SCALAR_KINDS),
        ("evicting", EVICTING_NAME_PARTS),
        ("copying", COPYING_NAME_PARTS),
    ];
    let mut lines: Vec<String> = Vec::new();
    lines.extend(names.map(|(key, name)| format!("name {key} {name}")));
    lines.extend(lists.map(|(key, words)| format!("list {key} {}", words.join(" "))));
    lines.extend(
        TAG_DEPENDENT_STORES
            .iter()
            .map(|(callee, container, value)| format!("store {callee} {container} {value}")),
    );
    for row in runtime_ownership_rows() {
        let result = match row.result.value {
            ResultValue::Plain => "-".to_string(),
            ResultValue::Own => "own".to_string(),
            ResultValue::Borrow(from) => format!("borrow:{from}"),
        };
        let args = row.args.iter().map(|arg| match arg {
            ArgOwnership::Plain => " -",
            ArgOwnership::Borrow => " b",
            ArgOwnership::Consume => " c",
        });
        lines.push(format!(
            "runtime {} {result}{}",
            row.key,
            args.collect::<String>()
        ));
    }
    lines.join("\n")
}
