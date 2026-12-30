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
        assert_eq!(runtime_decl("pith_int_to_float").map(|d| d.returns), Some(&[AbiType::F64][..]));
        assert_eq!(runtime_decl("pith_int_to_float").map(|d| d.returns), Some(&[AbiType::F64][..]));
        assert_eq!(runtime_decl("pow").map(|d| d.params), Some(&[AbiType::F64, AbiType::F64][..]));
        assert_eq!(runtime_decl("fmt_float").map(|d| d.params.get(0).copied()), Some(Some(AbiType::F64)));
        assert_ne!(runtime_decl("fmt_float").map(|d| d.params.get(1).copied()), Some(Some(AbiType::F64)));
    }
}
