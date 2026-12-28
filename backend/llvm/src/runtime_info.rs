//! What the lowering has to know about the runtime.

use pith_backend_shared::options::TargetCpu;
use pith_backend_shared::runtime_table::{AbiType, RuntimeDecl};
use pith_runtime::abi::*;
use std::fmt::Write;

const PRELUDE: &str = include_str!("prelude.ll");

/// The trap an overflow raises, which the runtime's signal handler knows by its
/// bytes. It is inline assembly that may read memory, where `llvm.trap` claims
/// to read none: a program can catch the overflow and look at what was stored
/// before it.
#[cfg(target_arch = "aarch64")]
pub(crate) const TRAP: &str = "asm sideeffect \"udf #7\", \"~{memory}\"() cold noreturn nounwind nomerge";

#[cfg(not(target_arch = "aarch64"))]
pub(crate) const TRAP: &str = "asm sideeffect \"ud2\", \"~{memory}\"() cold noreturn nounwind nomerge";

/// Every spelling of `xs[i] = v`.
const LIST_STORES: &[&str] = &[
    "pith_list_set_value", "pith_list_set_value_owned", "pith_list_set_scalar",
    "pith_list_set_value_strict", "pith_list_set_value_owned_strict", "pith_list_set_scalar_strict",
    "pith_list_set_value_checked", "pith_list_set_value_owned_checked", "pith_list_set_scalar_checked",
];

pub(crate) fn llvm_type(ty: AbiType) -> &'static str {
    match ty {
        AbiType::I64 => "i64",
        AbiType::I32 => "i32",
        AbiType::F64 => "double",
    }
}

pub(crate) fn runtime_ret(decl: &RuntimeDecl) -> &'static str {
    match decl.returns {
        [] => "void",
        [one] => llvm_type(*one),
        _ => "{i64, i64}",
    }
}

/// The numbers of the runtime's layout that generated code is built on, by the
/// name `prelude.ll` and the Pith program know them under.
pub(crate) const LAYOUT: &[(&str, i64)] = &[
    ("ERR_DIV_ZERO", ERR_DIV_ZERO),
    ("ERR_DIV_OVERFLOW", ERR_DIV_OVERFLOW),
    ("LIST_HANDLE_ALIGN", LIST_HANDLE_ALIGN),
    ("LIST_MAGIC", LIST_MAGIC as i64),
    ("LIST_LEN", LIST_IMPL_VALUES8_LEN_OFFSET as i64),
    ("LIST_PTR", LIST_IMPL_VALUES8_PTR_OFFSET as i64),
    ("LIST_CAP", LIST_IMPL_VALUES8_CAP_OFFSET as i64),
    ("LIST_ELEM_SIZE", LIST_IMPL_ELEM_SIZE_OFFSET as i64),
    ("LIST_TAG", LIST_IMPL_TYPE_TAG_OFFSET as i64),
    ("LIST_TAG_PRIMITIVE", LIST_TYPE_TAG_PRIMITIVE as i64),
    ("BYTES_HANDLE_ALIGN", BYTES_HANDLE_ALIGN),
    ("BYTES_MAGIC_OFFSET", BYTES_MAGIC_OFFSET as i64),
    ("BYTES_MAGIC", BYTES_MAGIC as i64),
    ("BYTES_LEN", BYTES_DATA_LEN_OFFSET as i64),
    ("BYTES_PTR", BYTES_DATA_PTR_OFFSET as i64),
    ("BUF_HANDLE_ALIGN", BYTE_BUFFER_HANDLE_ALIGN),
    ("BUF_MAGIC_OFFSET", BYTE_BUFFER_MAGIC_OFFSET as i64),
    ("BUF_MAGIC", BYTE_BUFFER_MAGIC as i64),
    ("BUF_LEN", BYTE_BUFFER_DATA_LEN_OFFSET as i64),
    ("BUF_CAP", BYTE_BUFFER_DATA_CAP_OFFSET as i64),
    ("BUF_PTR", BYTE_BUFFER_DATA_PTR_OFFSET as i64),
    ("CSTRING_STATIC_MAGIC", CSTRING_STATIC_MAGIC as i64),
    ("CSTRING_MAGIC", CSTRING_MAGIC as i64),
    ("STRING_HOOKS", SWITCH_CSTRING_HOOKS as i64),
    ("LOCAL_COUNTS", SWITCH_LOCAL_COUNTS as i64),
    ("RETAIN_MASK", SWITCH_STRUCT_RETAIN_FAST_MASK as i64),
    ("RELEASE_MASK", SWITCH_STRUCT_RELEASE_FAST_MASK as i64),
    ("STRUCT_MAGIC_FROM_DATA", STRUCT_MAGIC_FROM_DATA as i64),
    ("STRUCT_FLAGS_FROM_DATA", STRUCT_FLAGS_FROM_DATA as i64),
    ("STRUCT_STRONG_FROM_DATA", STRUCT_STRONG_FROM_DATA as i64),
    ("STRUCT_DTOR_FROM_DATA", STRUCT_DTOR_FROM_DATA as i64),
    ("STRUCT_MAGIC", STRUCT_MAGIC as i64),
    ("UNIT_VARIANTS", UNIT_VARIANTS as i64),
    ("UNIT_VARIANT_SIZE", UNIT_VARIANT_SIZE as i64),
    ("STRUCT_BAD_FLAGS", (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64),
    ("STRUCT_SHARED_MASK", STRUCT_SHARED_MASK as i64),
    ("STRUCT_DEAD_MASK", STRUCT_DEAD_MASK as i64),
    ("CLOSURE_HANDLE_ALIGN", CLOSURE_HANDLE_ALIGN),
    ("CLOSURE_MAGIC_OFFSET", CLOSURE_MAGIC_OFFSET as i64),
    ("CLOSURE_MAGIC", CLOSURE_MAGIC as i64),
    ("CLOSURE_FUNC_PTR_OFFSET", CLOSURE_FUNC_PTR_OFFSET as i64),
    ("CLOSURE_ENV_OFFSET", CLOSURE_ENV_OFFSET as i64),
    ("CLOSURE_ENV_SLOTS", PITH_CLOSURE_ENV_SLOTS as i64),
    ("CSTRING_ALIGN", CSTRING_ALIGN as i64),
    ("CSTRING_HEADER_SIZE", CSTRING_HEADER_SIZE as i64),
    ("CONCAT_MANY_MAX", CONCAT_MANY_MAX as i64),
    ("APPEND_MANY_MAX", APPEND_MANY_MAX as i64),
    ("JOIN_INT_SHIFT", JOIN_INT_SHIFT as i64),
    ("CLOSURE_SIZE", CLOSURE_SIZE as i64),
    ("CLOSURE_REF_COUNT_OFFSET", CLOSURE_REF_COUNT_OFFSET as i64),
    ("CLOSURE_ENV_TAGS_OFFSET", CLOSURE_ENV_TAGS_OFFSET as i64),
    ("CLOSURE_CYCLE_FLAGS_OFFSET", CLOSURE_CYCLE_FLAGS_OFFSET as i64),
    ("CLOSURE_OVERFLOW_OFFSET", CLOSURE_OVERFLOW_OFFSET as i64),
    ("STRUCT_HEADER", STRUCT_HEADER as i64),
    ("STRUCT_STRONG_OFFSET", STRUCT_STRONG_OFFSET as i64),
    ("STRUCT_WEAK_OFFSET", STRUCT_WEAK_OFFSET as i64),
    ("STRUCT_DEAD_OFFSET", STRUCT_DEAD_OFFSET as i64),
    ("STRUCT_SIZE_OFFSET", STRUCT_SIZE_OFFSET as i64),
    ("STRUCT_DTOR_OFFSET", STRUCT_DTOR_OFFSET as i64),
];

pub(crate) fn prelude() -> String {
    let mut text = PRELUDE.replace("{TRAP}", TRAP);
    for (name, value) in LAYOUT {
        text = text.replace(&format!("{{{name}}}"), &value.to_string());
    }
    for name in LIST_STORES {
        let (ty, bind, value) = if name.ends_with("_checked") { ("i64", "%r = ", " %r") } else { ("void", "", "") };
        let _ = writeln!(
            text,
            "define internal preserve_allcc {ty} @cold.{name}(i64 %a, i64 %b, i64 %c) noinline cold nounwind nomerge \"frame-pointer\"=\"all\" {{\n  {bind}call {ty} @{name}(i64 %a, i64 %b, i64 %c)\n  ret {ty}{value}\n}}"
        );
    }
    text
}

pub(crate) fn wide_vectors() -> bool {
    #[cfg(target_arch = "x86_64")]
    let has_wide = std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_wide = false;
    has_wide && matches!(TargetCpu::from_env(), Ok(TargetCpu::Native))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prelude_has_every_constant_filled_in() {
        let text = prelude();
        let left = text.split('{').skip(1).filter_map(|p| p.split_once('}')).map(|(name, _)| name);
        let is_name = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        let left: Vec<&str> = left.filter(|n| is_name(n)).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
