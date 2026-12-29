//! What the runtime functions a loop calls do to the handles in it, for the
//! passes that move header reads and checks out of loops.

/// Runtime functions a loop may call and still have its list header reads hoisted.
pub const LOOP_KEEP_CALLS: &[&str] = &[
    "pith_green_maybe_yield",
    "pith_list_get_value_strict",
    "pith_list_len",
    "pith_list_set_scalar",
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
    "bytes_index_of_ascii_case_from",
    "bytes_index_of_any_from",
    "bytes_count_byte_range",
    "bytes_index_of_alt_pair_from",
    "bytes_index_of_multi_from",
    "bytes_mask_eq16",
    "bytes_mask_any4_16",
    "bytes_mask_lt16",
    "pith_bytes_data_ptr",
    "pith_bytes_retain",
    "byte_buffer_len",
    "byte_buffer_write_word",
    "byte_buffer_write_byte",
    "byte_buffer_write_range",
    "byte_buffer_copy_within",
    "pith_byte_buffer_write_int",
    "byte_buffer_write_json_text",
    "pith_cstring_byte_at",
    "pith_cstring_byte_at_strict",
    "pith_cstring_len",
    "pith_cstring_eq",
    "pith_cstring_lt",
    "pith_cstring_lte",
    "pith_cstring_is_empty",
    "pith_cstring_starts_with",
    "pith_cstring_ends_with",
    "pith_cstring_contains",
    "pith_cstring_index_of",
    "pith_cstring_index_of_from",
    "pith_cstring_last_index_of",
    "pith_cstring_index_of_any",
    "pith_cstring_index_of_any_from",
    "pith_cstring_index_of_multi_from",
    "pith_cstring_retain",
    "pith_map_retain_handle",
    "pith_set_retain_handle",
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
    "pith_list_first_opt_pair",
    "pith_list_last_opt_pair",
    "pith_map_get_cstr_opt_pair",
    "pith_map_get_cstr_substr_opt_pair",
    "pith_map_get_cstr_buf_opt_pair",
    "pith_map_get_ikey_opt_pair",
    "pith_map_get_bkey_opt_pair",
    "pith_map_get_bkey_slice_opt_pair",
    "pith_map_contains_cstr_substr",
    "pith_map_contains_cstr_buf",
    "pith_map_contains_bkey_slice",
    "contains_key",
    "map_contains_key",
];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `List` handle (magic at offset 0) without freeing or modifying any other handle.
pub const LOOP_ALLOC_LIST_CALLS: &[&str] = &[
    "pith_list_new",
    "pith_list_new_default",
    "pith_list_new_cstr",
    "pith_list_new_nested_list",
    "pith_list_new_nested_map",
    "pith_list_new_struct",
    "pith_list_new_bytes",
    "pith_list_new_closure",
    "pith_list_new_set",
    "pith_list_new_channel",
    "pith_list_new_sync",
    "pith_list_of",
    "list_slice_copy",
    "list_copy",
    "list_sort_copy",
    "list_sort_strings_copy",
    "list_sort_floats_copy",
    "list_sort_uints_copy",
];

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
    "pith_cstring_substring",
    "bytes_to_string_utf8",
    "bytes_substring_utf8",
    "int_to_string",
    "float_to_string",
    "list_join",
    "list_join_int",
    "list_join_uint",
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
    "pith_map_release_handle",
    "pith_set_release_handle",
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
    "byte_buffer_new",
    "byte_buffer_with_capacity",
    "bytes_scan_json_structural",
];

/// Every call that leaves the headers of the lists, bytes and strings a loop
/// already holds alone.
pub const KEEPING_CALLS: &[&[&str]] = &[
    LOOP_KEEP_CALLS,
    LOOP_ALLOC_LIST_CALLS,
    LOOP_ALLOC_BYTES_CALLS,
    LOOP_ALLOC_CSTRING_CALLS,
    LOOP_RETAIN_LIST_CALLS,
    LOOP_RETAIN_BYTES_CALLS,
    LOOP_RETAIN_CSTRING_CALLS,
];
