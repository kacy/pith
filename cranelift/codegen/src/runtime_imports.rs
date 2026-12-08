//! Generated runtime ABI function table and Cranelift import declarations.
//!
//! `build.rs` compiles `cranelift/runtime-abi/runtime_functions.txt` into the
//! sorted `ABI_RUNTIME_FUNCTIONS` slice included here. Both module import
//! declaration (`declare_runtime_functions`) and static signature queries
//! (`runtime_decl`, `runtime_returns_float`, `runtime_param_is_float`) read
//! from this single source of truth.

use crate::CompileError;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub struct RuntimeDecl {
    pub key: &'static str,
    pub symbol: &'static str,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}

include!(concat!(env!("OUT_DIR"), "/runtime_table.rs"));

/// Look up a runtime function declaration by its IR call key in O(log N).
pub fn runtime_decl(key: &str) -> Option<&'static RuntimeDecl> {
    ABI_RUNTIME_FUNCTIONS
        .binary_search_by_key(&key, |decl| decl.key)
        .ok()
        .map(|idx| &ABI_RUNTIME_FUNCTIONS[idx])
}

/// Whether the runtime function named by `key` returns `F64` per the ABI table.
pub fn runtime_returns_float(key: &str) -> bool {
    runtime_decl(key).is_some_and(|decl| decl.returns == [types::F64])
}

/// Whether parameter `arg_pos` of runtime function `key` has ABI type `F64`.
pub fn runtime_param_is_float(key: &str, arg_pos: usize) -> bool {
    runtime_decl(key)
        .and_then(|decl| decl.params.get(arg_pos))
        .is_some_and(|&ty| ty == types::F64)
}

fn declare_runtime_function(
    module: &mut ObjectModule,
    name: &str,
    params: &[Type],
    returns: &[Type],
) -> Result<FuncId, CompileError> {
    let mut sig = module.make_signature();

    // a two-value return is the runtime's two-word result pair, which Rust
    // returns in two integer registers under System V (x86-64 and aarch64
    // linux) and Apple's aarch64 variant, exactly where a two-return
    // Cranelift signature reads them. Windows x64 returns a 16-byte struct
    // through a hidden pointer instead, so refuse to compile rather than read
    // garbage there.
    if returns.len() == 2 {
        use cranelift::codegen::isa::CallConv;
        if !matches!(sig.call_conv, CallConv::SystemV | CallConv::AppleAarch64) {
            return Err(CompileError::ModuleError(format!(
                "runtime function {} returns a register pair, which calling convention {} does not support",
                name, sig.call_conv
            )));
        }
    }

    for param in params {
        sig.params.push(AbiParam::new(*param));
    }

    for ret in returns {
        sig.returns.push(AbiParam::new(*ret));
    }

    let func_id = module
        .declare_function(name, Linkage::Import, &sig)
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;

    Ok(func_id)
}

/// Every name the IR may call a runtime function by.
pub fn runtime_function_keys() -> impl Iterator<Item = &'static str> {
    ABI_RUNTIME_FUNCTIONS.iter().map(|decl| decl.key)
}

/// Import every runtime function in the generated table, keyed by the name
/// the IR calls it by. Several keys may name one symbol (a short key and
/// its full-symbol spelling), so each symbol is declared once.
pub fn declare_runtime_functions(
    module: &mut ObjectModule,
) -> Result<HashMap<String, FuncId>, CompileError> {
    let mut funcs = HashMap::new();
    let mut declared: HashMap<&str, FuncId> = HashMap::new();

    for decl in ABI_RUNTIME_FUNCTIONS.iter() {
        let fid = match declared.get(decl.symbol) {
            Some(&existing) => existing,
            None => {
                let fid = declare_runtime_function(module, decl.symbol, decl.params, decl.returns)?;
                declared.insert(decl.symbol, fid);
                fid
            }
        };
        funcs.insert(decl.key.to_string(), fid);
    }

    Ok(funcs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_table_is_strictly_sorted_by_key() {
        for pair in ABI_RUNTIME_FUNCTIONS.windows(2) {
            assert!(
                pair[0].key < pair[1].key,
                "ABI_RUNTIME_FUNCTIONS not sorted: {} >= {}",
                pair[0].key,
                pair[1].key
            );
        }
    }

    #[test]
    fn float_abi_queries_match_runtime_functions_txt() {
        assert!(runtime_returns_float("to_float"));
        assert!(runtime_returns_float("pith_int_to_float"));
        assert!(runtime_returns_float("float_from_bits"));
        assert!(runtime_returns_float("random_float"));
        assert!(runtime_param_is_float("to_int", 0));
        assert!(runtime_param_is_float("fmt_float", 0));
        assert!(runtime_param_is_float("float_fixed", 0));
        assert!(runtime_param_is_float("pow", 0));
        assert!(runtime_param_is_float("pow", 1));
        assert!(!runtime_param_is_float("fmt_float", 1));
    }

    /// Every hardcoded runtime-key list across `codegen` must reference real
    /// keys in `cranelift/runtime-abi/runtime_functions.txt`, preventing silent
    /// drift like stale C-symbol names or deleted keys.
    #[test]
    fn hardcoded_codegen_key_lists_exist_in_abi_table() {
        let groups: &[(&str, &[&str])] = &[
            ("nonneg::LENGTH_CALLS", crate::ir_consumer::passes::nonneg::LENGTH_CALLS),
            (
                "string_fusion::PURE_CONCAT_CALLS",
                crate::ir_consumer::passes::string_fusion::PURE_CONCAT_CALLS,
            ),
            ("module::LOOP_KEEP_CALLS", crate::ir_consumer::module::LOOP_KEEP_CALLS),
            (
                "module::LOOP_ALLOC_LIST_CALLS",
                crate::ir_consumer::module::LOOP_ALLOC_LIST_CALLS,
            ),
            (
                "module::LOOP_ALLOC_BYTES_CALLS",
                crate::ir_consumer::module::LOOP_ALLOC_BYTES_CALLS,
            ),
            (
                "module::LOOP_ALLOC_CSTRING_CALLS",
                crate::ir_consumer::module::LOOP_ALLOC_CSTRING_CALLS,
            ),
            (
                "module::LOOP_RETAIN_LIST_CALLS",
                crate::ir_consumer::module::LOOP_RETAIN_LIST_CALLS,
            ),
            (
                "module::LOOP_RETAIN_BYTES_CALLS",
                crate::ir_consumer::module::LOOP_RETAIN_BYTES_CALLS,
            ),
            (
                "module::LOOP_RETAIN_CSTRING_CALLS",
                crate::ir_consumer::module::LOOP_RETAIN_CSTRING_CALLS,
            ),
            (
                "module::LOOP_RELEASE_LIST_CALLS",
                crate::ir_consumer::module::LOOP_RELEASE_LIST_CALLS,
            ),
            (
                "module::LOOP_RELEASE_BYTES_CALLS",
                crate::ir_consumer::module::LOOP_RELEASE_BYTES_CALLS,
            ),
            (
                "module::LOOP_RELEASE_CSTRING_CALLS",
                crate::ir_consumer::module::LOOP_RELEASE_CSTRING_CALLS,
            ),
            (
                "module::LOOP_RELEASE_OTHER_CALLS",
                crate::ir_consumer::module::LOOP_RELEASE_OTHER_CALLS,
            ),
            (
                "module::LOOP_PRESERVE_LIVE_CALLS",
                crate::ir_consumer::module::LOOP_PRESERVE_LIVE_CALLS,
            ),
            ("count_check::RETAINS", crate::count_check::RETAINS),
            ("count_check::RELEASES", crate::count_check::RELEASES),
            (
                "untagged_stores::UNTAGGED_CTORS",
                crate::count_check::untagged_stores::UNTAGGED_CTORS,
            ),
        ];
        let mut missing = Vec::new();
        for &(group, keys) in groups {
            for &key in keys {
                if runtime_decl(key).is_none() {
                    missing.push(format!("{group}: `{key}`"));
                }
            }
        }
        for &(key, _, _) in crate::count_check::untagged_stores::TAG_DEPENDENT_STORES {
            if runtime_decl(key).is_none() {
                missing.push(format!("untagged_stores::TAG_DEPENDENT_STORES: `{key}`"));
            }
        }
        assert!(
            missing.is_empty(),
            "hardcoded runtime keys absent from runtime_functions.txt:\n  {}",
            missing.join("\n  ")
        );
    }
}
