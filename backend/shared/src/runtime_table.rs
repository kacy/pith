//! Generated runtime ABI function table.
//!
//! `build.rs` compiles `runtime/abi/runtime_functions.txt` into the
//! sorted `ABI_RUNTIME_FUNCTIONS` slice included here. The imports each
//! backend declares and static signature queries (`runtime_decl`) read from
//! this single source of truth.

/// The machine type of a runtime function's parameter or result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiType {
    I64,
    I32,
    F64,
}

#[derive(Clone, Copy, Debug)]
pub struct RuntimeDecl {
    pub key: &'static str,
    pub symbol: &'static str,
    pub params: &'static [AbiType],
    pub returns: &'static [AbiType],
}

include!(concat!(env!("OUT_DIR"), "/runtime_table.rs"));

/// Look up a runtime function declaration by its IR call key in O(log N).
pub fn runtime_decl(key: &str) -> Option<&'static RuntimeDecl> {
    ABI_RUNTIME_FUNCTIONS
        .binary_search_by_key(&key, |decl| decl.key)
        .ok()
        .map(|idx| &ABI_RUNTIME_FUNCTIONS[idx])
}

/// Every row of the table, sorted by key. Several keys may name one symbol.
pub fn runtime_decls() -> impl Iterator<Item = &'static RuntimeDecl> {
    ABI_RUNTIME_FUNCTIONS.iter()
}

/// Every name the IR may call a runtime function by.
pub fn runtime_function_keys() -> impl Iterator<Item = &'static str> {
    runtime_decls().map(|decl| decl.key)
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
        assert_eq!(runtime_decl("to_float").map(|d| d.returns), Some(&[AbiType::F64][..]));
        assert_eq!(runtime_decl("pith_int_to_float").map(|d| d.returns), Some(&[AbiType::F64][..]));
        assert_eq!(runtime_decl("pow").map(|d| d.params), Some(&[AbiType::F64, AbiType::F64][..]));
        assert_eq!(runtime_decl("fmt_float").map(|d| d.params.get(0).copied()), Some(Some(AbiType::F64)));
        assert_ne!(runtime_decl("fmt_float").map(|d| d.params.get(1).copied()), Some(Some(AbiType::F64)));
    }

    /// Every hardcoded runtime-key list in this crate must reference real
    /// keys in `runtime/abi/runtime_functions.txt`, preventing silent
    /// drift like stale C-symbol names or deleted keys.
    #[test]
    fn hardcoded_key_lists_exist_in_abi_table() {
        let groups: &[(&str, &[&str])] = &[
            ("loop_calls::LOOP_KEEP_CALLS", crate::loop_calls::LOOP_KEEP_CALLS),
            (
                "loop_calls::LOOP_ALLOC_LIST_CALLS",
                crate::loop_calls::LOOP_ALLOC_LIST_CALLS,
            ),
            (
                "loop_calls::LOOP_ALLOC_BYTES_CALLS",
                crate::loop_calls::LOOP_ALLOC_BYTES_CALLS,
            ),
            (
                "loop_calls::LOOP_ALLOC_CSTRING_CALLS",
                crate::loop_calls::LOOP_ALLOC_CSTRING_CALLS,
            ),
            (
                "loop_calls::LOOP_RETAIN_LIST_CALLS",
                crate::loop_calls::LOOP_RETAIN_LIST_CALLS,
            ),
            (
                "loop_calls::LOOP_RETAIN_BYTES_CALLS",
                crate::loop_calls::LOOP_RETAIN_BYTES_CALLS,
            ),
            (
                "loop_calls::LOOP_RETAIN_CSTRING_CALLS",
                crate::loop_calls::LOOP_RETAIN_CSTRING_CALLS,
            ),
            (
                "loop_calls::LOOP_RELEASE_LIST_CALLS",
                crate::loop_calls::LOOP_RELEASE_LIST_CALLS,
            ),
            (
                "loop_calls::LOOP_RELEASE_BYTES_CALLS",
                crate::loop_calls::LOOP_RELEASE_BYTES_CALLS,
            ),
            (
                "loop_calls::LOOP_RELEASE_CSTRING_CALLS",
                crate::loop_calls::LOOP_RELEASE_CSTRING_CALLS,
            ),
            (
                "loop_calls::LOOP_RELEASE_OTHER_CALLS",
                crate::loop_calls::LOOP_RELEASE_OTHER_CALLS,
            ),
            (
                "loop_calls::LOOP_PRESERVE_LIVE_CALLS",
                crate::loop_calls::LOOP_PRESERVE_LIVE_CALLS,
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
