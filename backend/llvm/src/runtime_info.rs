//! What the lowering has to know about the runtime.

use pith_backend_shared::options::TargetCpu;
use pith_backend_shared::externs::{ExternFunction, MachineType};
use pith_backend_shared::runtime_table::{runtime_decl, runtime_function_keys, AbiType, RuntimeDecl};
use pith_runtime::abi::*;
use std::collections::HashSet;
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

/// Marks a call that can't change a list, bytes or string header.
pub(crate) const KEEPS_HEADERS: &str = ", !tbaa !21";

/// Marks one that can change a string's header, by freeing it, but no other.
pub(crate) const KEEPS_LISTS: &str = ", !tbaa !27";

/// Every spelling of `xs[i] = v`.
pub(crate) const LIST_STORES: &[&str] = &[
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
/// name `prelude.ll` and the Pith version of this backend know them under.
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    List,
    Bytes,
    Text,
}

impl Kind {
    /// The prelude function that gives the elements' address and count.
    pub(crate) fn view(self) -> &'static str {
        if self == Kind::Bytes { "bytes_view" } else { "str_view" }
    }
}

/// What a runtime call reads the elements or the length of, in its first argument.
pub(crate) fn read_kind(name: &str) -> Option<Kind> {
    match name {
        "pith_bytes_data_ptr" | "bytes_read_word" | "bytes_mask_eq16" | "bytes_mask_lt16" | "bytes_mask_any4_16" => Some(Kind::Bytes),
        _ => element_call(name).map(|e| e.0).or(length_call(name)),
    }
}

/// What a runtime call reads or stores one element of.
pub(crate) fn element_call(name: &str) -> Option<(Kind, bool)> {
    match name {
        "pith_list_get_value_strict" | "pith_list_get_value" | "pith_list_get_value_unchecked"
        | "pith_list_get_opt_pair" => Some((Kind::List, false)),
        "bytes_get_strict" | "bytes_get" => Some((Kind::Bytes, false)),
        "byte_at" | "pith_cstring_byte_at" | "pith_cstring_byte_at_strict" => Some((Kind::Text, false)),
        _ => LIST_STORES.contains(&name).then_some((Kind::List, true)),
    }
}

/// The prelude function that inlines a length call, and what it measures.
pub(crate) fn length_call(name: &str) -> Option<Kind> {
    match name {
        "pith_list_len" => Some(Kind::List),
        "bytes_len" => Some(Kind::Bytes),
        "string_len" | "pith_cstring_len" => Some(Kind::Text),
        _ => None,
    }
}

/// A runtime call's name and arguments.
pub(crate) fn runtime_call<'t, 'a>(t: &'t [&'a str]) -> Option<(&'a str, &'t [&'a str])> {
    match t.first() {
        Some(&"call") => Some((t[2], &t[5..])),
        Some(&"rcall") => Some((t[3], &t[6..])),
        _ => None,
    }
}

/// Runtime calls that are a few inline instructions, or a scan that is short
/// next to a time slice.
pub(crate) fn is_inline_call(name: &str) -> bool {
    LIST_STORES.contains(&name)
        || matches!(name, "pith_list_get_value_strict" | "pith_list_get_value" | "pith_list_get_value_unchecked"
            | "pith_list_len" | "bytes_len" | "pith_bytes_data_ptr" | "bytes_get" | "bytes_get_strict"
            | "bytes_read_word" | "bytes_mask_eq16" | "bytes_mask_lt16" | "bytes_mask_any4_16"
            | "byte_buffer_len" | "byte_buffer_write_byte" | "byte_buffer_write_word" | "string_len" | "byte_at" | "pith_cstring_byte_at"
            | "pith_cstring_byte_at_strict" | "min" | "max" | "pith_min" | "pith_max" | "abs" | "pith_abs" | "clamp" | "pith_clamp"
            | "pith_cstring_len" | "pith_byte_buffer_len" | "pith_closure_get_env" | "pith_int_trailing_zeros" | "pith_int_leading_zeros"
            | "pith_load_u8" | "pith_load_u16" | "pith_load_u32" | "pith_load_u64" | "pith_store_u64"
            | "pith_store_u8" | "pith_store_u16" | "pith_store_u32"
            | "pith_int_to_float" | "to_float" | "pith_float_to_int" | "to_int" | "pith_sqrt" | "sqrt" | "Int64")
        || name.starts_with("pith_wrapping_")
        || name.starts_with("Int") && name.len() < 6
        || name.starts_with("UInt") && name.len() < 7
}

/// A machine type of a C function, as llvm spells it, and what the callee may
/// expect of the bits above a narrow argument.
pub(crate) fn machine_type(ty: MachineType) -> (&'static str, &'static str) {
    match ty {
        MachineType::Void => ("void", ""),
        MachineType::Float => ("double", ""),
        MachineType::Bool => ("i1", " zeroext"),
        MachineType::Int { bits: 8, signed } => ("i8", if signed { " signext" } else { " zeroext" }),
        MachineType::Int { bits: 16, signed } => ("i16", if signed { " signext" } else { " zeroext" }),
        MachineType::Int { bits: 32, .. } => ("i32", ""),
        MachineType::Int { .. } => ("i64", ""),
    }
}

/// The declaration of a C function. `nobuiltin` keeps every call that the program makes:
/// LLVM knows functions such as `memset` and `free` by name, and would drop a wipe of
/// memory that is freed next.
pub(crate) fn extern_declaration(function: &ExternFunction) -> String {
    let params: Vec<String> = function.params.iter().map(|ty| machine_type(*ty)).map(|(name, attribute)| format!("{name}{attribute}")).collect();
    format!("declare {} @{}({}) nobuiltin nounwind nomerge\n", machine_type(function.result).0, function.name, params.join(", "))
}

/// The declarations of the runtime's functions.
pub(crate) fn declarations() -> String {
    let mut text = String::new();
    let mut declared: HashSet<&str> = HashSet::new();
    for key in runtime_function_keys() {
        let Some(decl) = runtime_decl(key) else { continue };
        if declared.insert(decl.symbol) {
            let params: Vec<&str> = decl.params.iter().map(|t| llvm_type(*t)).collect();
            let _ = writeln!(text, "declare {} @{}({}) nounwind nomerge", runtime_ret(decl), decl.symbol, params.join(", "));
        }
    }
    text
}
