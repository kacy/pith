//! What the lowering has to know about the runtime.

use pith_backend_shared::runtime_table::{runtime_decls, AbiType, RuntimeDecl};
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

/// Read the thread-local struct freelist pointer directly from the Linux x86-64
/// thread register so a task that resumes on another thread never keeps a stale
/// address across a call. On other targets `inline_alloc` is off and callers
/// never emit calls to the pooled helpers; a null pointer keeps `prelude.ll`
/// valid target-independent IR even if an uninlined prelude helper reaches `llc`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const READ_STRUCT_POOL: &str =
    "call ptr asm sideeffect \"movq %fs:PITH_STRUCT_POOL@tpoff, $0\", \"=r\"() nounwind memory(inaccessiblemem: readwrite)";

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
const READ_STRUCT_POOL: &str = "select i1 false, ptr null, ptr null";

pub(crate) fn llvm_type(ty: AbiType) -> &'static str {
    match ty {
        AbiType::I64 => "i64",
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
    ("LIST_LEN", LIST_IMPL_VALUES_LEN_OFFSET as i64),
    ("LIST_PTR", LIST_IMPL_VALUES_PTR_OFFSET as i64),
    ("LIST_CAP", LIST_IMPL_VALUES_CAP_OFFSET as i64),
    ("LIST_TAG", LIST_IMPL_TYPE_TAG_OFFSET as i64),
    ("LIST_TAG_PRIMITIVE", LIST_TYPE_TAG_PRIMITIVE as i64),
    ("BYTES_HANDLE_ALIGN", BYTES_HANDLE_ALIGN),
    ("BYTES_MAGIC_OFFSET", BYTES_MAGIC_OFFSET as i64),
    ("BYTES_MAGIC", BYTES_MAGIC as i64),
    ("BYTES_LEN", BYTES_DATA_LEN_OFFSET as i64),
    ("BYTES_PTR", BYTES_DATA_PTR_OFFSET as i64),
    ("CSTRING_STATIC_MAGIC", CSTRING_STATIC_MAGIC as i64),
    ("CSTRING_MAGIC", CSTRING_MAGIC as i64),
    ("STRING_HOOKS", SWITCH_CSTRING_HOOKS as i64),
    ("LOCAL_COUNTS", SWITCH_LOCAL_COUNTS as i64),
    ("RETAIN_MASK", SWITCH_STRUCT_RETAIN_FAST_MASK as i64),
    ("RELEASE_MASK", SWITCH_STRUCT_RELEASE_FAST_MASK as i64),
    ("STRUCT_MAGIC_FROM_DATA", STRUCT_MAGIC_FROM_DATA as i64),
    ("STRUCT_FLAGS_FROM_DATA", STRUCT_FLAGS_FROM_DATA as i64),
    ("STRUCT_STRONG_FROM_DATA", STRUCT_STRONG_FROM_DATA as i64),
    ("STRUCT_WEAK_FROM_DATA", STRUCT_WEAK_OFFSET as i64 - STRUCT_HEADER as i64),
    ("STRUCT_SIZE_FROM_DATA", STRUCT_SIZE_OFFSET as i64 - STRUCT_HEADER as i64),
    ("STRUCT_DTOR_FROM_DATA", STRUCT_DTOR_FROM_DATA as i64),
    ("STRUCT_MAGIC", STRUCT_MAGIC as i64),
    ("STRUCT_STATIC_MAGIC", (STRUCT_MAGIC | 1) as i64),
    ("STRUCT_DTOR_GUARD", STRUCT_DTOR_GUARD as i64),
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
    ("STRUCT_POOL_HEADS", STRUCT_POOL_HEADS_OFFSET as i64),
    ("STRUCT_POOL_BYTES", STRUCT_POOL_BYTES_OFFSET as i64),
    ("STRUCT_POOL_NEXT", STRUCT_POOL_NEXT_OFFSET as i64),
    ("STRUCT_POOL_MAX_FIELDS", STRUCT_POOL_MAX_FIELDS),
    ("STRUCT_POOL_MAX_SIZE", STRUCT_POOL_MAX_FIELDS * 8),
    ("STRUCT_POOL_MAX_BYTES", 1024 * 1024),
];

pub(crate) fn prelude() -> String {
    let mut text = PRELUDE
        .replace("{TRAP}", TRAP)
        .replace("{READ_STRUCT_POOL}", READ_STRUCT_POOL);
    for (name, value) in LAYOUT {
        text = text.replace(&format!("{{{name}}}"), &value.to_string());
    }
    // every spelling of `xs[i] = v`
    for decl in runtime_decls().filter(|decl| decl.key.starts_with("pith_list_set_")) {
        let (name, ty) = (decl.key, runtime_ret(decl));
        let (bind, value) = if ty == "void" { ("", "") } else { ("%r = ", " %r") };
        let _ = writeln!(
            text,
            "define internal preserve_allcc {ty} @cold.{name}(i64 %a, i64 %b, i64 %c) noinline cold nounwind nomerge \"frame-pointer\"=\"all\" {{\n  {bind}call {ty} @{name}(i64 %a, i64 %b, i64 %c)\n  ret {ty}{value}\n}}"
        );
    }
    text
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

    #[test]
    fn prelude_avoids_x86_tls_asm_outside_linux_x86_64() {
        let text = prelude();
        let has_fs_tpoff = text.contains("%fs:PITH_STRUCT_POOL@tpoff");
        let expect_fs_tpoff = cfg!(all(target_os = "linux", target_arch = "x86_64"));
        assert_eq!(has_fs_tpoff, expect_fs_tpoff);
    }
}
