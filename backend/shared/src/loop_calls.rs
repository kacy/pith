//! What the runtime functions a loop calls do to the handles in it, for the
//! passes that move header reads and checks out of loops.

/// Runtime functions a loop may call and still have its list header reads hoisted. The
/// retains in the `LOOP_RETAIN_` lists are here too.
pub const LOOP_KEEP_CALLS: &[&str] = &[
    "pith_green_maybe_yield",
    "pith_list_get_value_strict",
    "pith_list_len",
    "pith_list_set_scalar_strict",
    "pith_list_set_scalar_checked",
    "pith_list_retain_handle",
    "bytes_read_word",
    "bytes_get_strict",
    "bytes_len",
    "bytes_is_empty",
    "bytes_eq",
    "bytes_index_of_from",
    "bytes_index_of_byte_from",
    "bytes_index_of_any_from",
    "bytes_count_byte_range",
    "bytes_index_of_alt_pair_from",
    "bytes_index_of_multi_from",
    "bytes_mask_eq16",
    "pith_mask_eq16",
    "pith_json_mask16",
    "pith_known_length",
    "bytes_mask_any4_16",
    "bytes_mask_lt16",
    "pith_bytes_data_ptr",
    "pith_bytes_retain",
    "pith_cstring_byte_at",
    "pith_cstring_byte_at_strict",
    "pith_cstring_len",
    "pith_cstring_index_of_from",
    "pith_cstring_index_of_any_from",
    "pith_cstring_index_of_multi_from",
    "pith_cstring_retain",
    "pith_struct_retain",
    "pith_closure_retain",
    "pith_sync_retain",
    "pith_int_to_float",
    "pith_float_to_int",
    "float_from_bits",
    "float_to_bits",
    "pith_float_from_bits32",
    "pith_float_to_bits32",
    "pith_int_trailing_zeros",
    "pith_int_leading_zeros",
    "abs",
    "min",
    "max",
    "clamp",
    "pith_list_get_opt_pair",
];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `List` handle (magic at offset 0) without freeing or modifying any other handle.
pub const LOOP_ALLOC_LIST_CALLS: &[&str] = &["pith_list_new", "pith_list_of"];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `Bytes` handle (magic at `BYTES_MAGIC_OFFSET`) without freeing or modifying
/// any other handle.
pub const LOOP_ALLOC_BYTES_CALLS: &[&str] = &[
    "bytes_from_string_utf8",
    "bytes_slice",
    "bytes_concat",
];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `CString` handle (magic at `CSTRING_MAGIC_OFFSET`) without freeing or
/// modifying any other handle.
pub const LOOP_ALLOC_CSTRING_CALLS: &[&str] = &[
    "pith_cstring_from_raw",
    "string_substring",
    "bytes_to_string_utf8",
    "bytes_substring_utf8",
    "format_int",
    "format_uint",
    "float_to_string",
    "text_join_2",
    "text_join_3",
    "text_join_4",
    "text_join_int_str",
    "text_join_str_int",
    "text_join_str_int_str",
    "text_join_str_int_str_str",
    "text_join_many",
];

/// Runtime retain calls that validate/dereference their `List` handle argument
/// and bump its refcount without mutating headers or freeing any handle.
pub const LOOP_RETAIN_LIST_CALLS: &[&str] = &["pith_list_retain_handle"];

/// Runtime retain calls that validate/dereference their `Bytes` handle argument
/// and bump its refcount without mutating headers or freeing any handle.
pub const LOOP_RETAIN_BYTES_CALLS: &[&str] = &["pith_bytes_retain"];

/// Runtime retain calls that validate/dereference their `CString` handle argument
/// and bump its refcount without mutating headers or freeing any handle.
pub const LOOP_RETAIN_CSTRING_CALLS: &[&str] = &["pith_cstring_retain"];

/// Runtime release calls for `List` handles (no-op on `0` and non-freeing when
/// this function holds an unmatched retain credit on the handle).
pub const LOOP_RELEASE_LIST_CALLS: &[&str] = &["pith_list_release_handle"];

/// Runtime release calls for `Bytes` handles.
pub const LOOP_RELEASE_BYTES_CALLS: &[&str] = &["pith_bytes_release"];

/// Runtime release calls for `CString` handles.
pub const LOOP_RELEASE_CSTRING_CALLS: &[&str] = &["pith_cstring_release"];

/// Other runtime release calls that are guaranteed no-ops when passed `0`.
pub const LOOP_RELEASE_OTHER_CALLS: &[&str] = &[
    "pith_struct_release",
    "pith_closure_release",
    "pith_sync_release",
];

/// Runtime calls that may grow/mutate a list's length/data pointer (so cached
/// header field values must be invalidated) without freeing any existing handle
/// or consuming any caller-owned reference count.
pub const LOOP_PRESERVE_LIVE_CALLS: &[&str] = &[
    "pith_list_push_value",
    "list_push_kind",
    "bytes_scan_json_structural",
];

/// The C functions that a ByteBuffer or string helper uses without touching other handles.
pub const LOOP_STORAGE_CALLS: &[&str] = &[
    "c.memcpy",
    "c.memcmp",
    "c.memset",
    "c.realloc",
    "c.pith_storage_take",
    "c.pith_runtime_error",
    "c.pith_string_copy",
    "c.pith_string_new",
    "c.pith_string_room",
    "c.pith_string_in_room",
    "c.pith_string_split_error",
    "c.pith_cstring_byte_at_strict",
];

/// The functions of `std/runtime/` in the library that make a new list or text and change nothing
/// else. LLVM reads the bodies of a program's own functions, and these are in the library.
pub const LOOP_LIBRARY_CALLS: &[&str] = &[
    "list_slice_copy",
    "list_copy",
    "list_sort_copy",
    "list_sort_strings_copy",
    "list_sort_floats_copy",
    "list_sort_uints_copy",
    "list_join",
    "list_join_int",
    "list_join_uint",
    "string_to_upper",
    "string_to_lower",
    "string_repeat",
    "string_pad_left",
    "string_pad_right",
    "format_pad",
    "string_split",
    "string_split_exact",
    "string_replace",
    "string_eq",
];

/// Every call that leaves the headers of the lists, bytes and strings a loop
/// already holds alone.
pub const KEEPING_CALLS: &[&[&str]] = &[
    LOOP_KEEP_CALLS,
    LOOP_STORAGE_CALLS,
    LOOP_LIBRARY_CALLS,
    LOOP_ALLOC_LIST_CALLS,
    LOOP_ALLOC_BYTES_CALLS,
    LOOP_ALLOC_CSTRING_CALLS,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_table::runtime_decl;

    /// Nothing else would notice a name that no function has. The loops would only be slower.
    #[test]
    fn every_name_is_one_of_a_function() {
        let lists = include_str!("../../../std/runtime/lists.pith");
        let text = include_str!("../../../std/runtime/text.pith");
        let new_text = include_str!("../../../std/runtime/new_text.pith");
        let numbers = include_str!("../../../std/runtime/numbers.pith");
        let joins = include_str!("../../../std/runtime/joins.pith");
        let bytes = include_str!("../../../std/bytes.pith");
        let is_known = |name: &str| match name.strip_prefix("c.") {
            Some(symbol) => {
                let decl = format!(" fn {symbol}(");
                bytes.contains(&decl) || text.contains(&decl) || new_text.contains(&decl)
            }
            None => {
                let decl = format!("pub fn {name}(");
                runtime_decl(name).is_some()
                    || lists.contains(&decl)
                    || text.contains(&decl)
                    || new_text.contains(&decl)
                    || numbers.contains(&decl)
                    || joins.contains(&decl)
            }
        };
        let others = [
            LOOP_RETAIN_LIST_CALLS,
            LOOP_RETAIN_BYTES_CALLS,
            LOOP_RETAIN_CSTRING_CALLS,
            LOOP_RELEASE_LIST_CALLS,
            LOOP_RELEASE_BYTES_CALLS,
            LOOP_RELEASE_CSTRING_CALLS,
            LOOP_RELEASE_OTHER_CALLS,
            LOOP_PRESERVE_LIVE_CALLS,
        ];
        let names = KEEPING_CALLS.iter().chain(&others).copied().flatten().copied();
        let unknown: Vec<&str> = names.filter(|name| !is_known(name)).collect();
        assert!(unknown.is_empty(), "{unknown:?}");
    }
}
