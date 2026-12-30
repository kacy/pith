#!/usr/bin/env bash
#
# the leak growth gate. every case under tests/leaks/ runs one churn pattern
# `PITH_LEAK_ROUNDS` times and prints its peak resident set in kilobytes. this
# runs each case twice, once at a low round count and once at a multiple of
# it, and fails when the peak grew between the two.
#
# growth rather than an absolute number because a program that leaks k bytes
# per round moves its peak by k times the extra rounds, which is a signal that
# scales with the round count and does not care what the program's working set
# happens to be. an absolute ceiling would drift with every unrelated allocator
# or runtime change and would need retuning to stay useful.
#
# valgrind's leak check is deliberately not what this uses: the runtime keeps a
# struct freelist, a coroutine stack pool, arenas and thread pools alive for the
# life of the process, so "still reachable" bytes swamp anything real.
set -euo pipefail

low_rounds="${PITH_LEAK_ROUNDS_LOW:-200000}"
high_rounds="${PITH_LEAK_ROUNDS_HIGH:-800000}"
# the leaks this gate was built from ran 20 to 90 bytes per round, so 600k
# extra rounds move the peak by 12 mb at the very quietest. measured run to run
# noise on the flat cases is under 200 kb. 2 mb sits an order of magnitude above
# the noise and well below the smallest real signal.
limit_kb="${PITH_LEAK_GROWTH_LIMIT_KB:-2048}"

# a case is a path, optionally followed by KEY=VALUE pairs the measure runs
# receive in their environment (e.g. the cycle-collector case, which only
# collects with its flag on).
pith="./target/release/pith"
cases=(
  tests/leaks/leak_container_eviction
  tests/leaks/leak_index_key
  tests/leaks/leak_direct_store
  tests/leaks/leak_operand_early_exit
  tests/leaks/leak_variant_payload
  tests/leaks/leak_result_slot_miss
  tests/leaks/leak_method_on_string
  tests/leaks/leak_generic_results
  tests/leaks/leak_void_branch_call
  tests/leaks/leak_string_append_assign
  tests/leaks/leak_struct_store
  tests/leaks/leak_loop_var_slot
  tests/leaks/leak_binding_shadow_forms
  tests/leaks/leak_list_transform
  tests/leaks/leak_module_call_string
  tests/leaks/leak_fn_value_optional
  tests/leaks/leak_runtime_shell_dtor
  tests/leaks/leak_map_take_remove
  tests/leaks/leak_map_key_overwrite
  tests/leaks/leak_map_fused_update
  tests/leaks/leak_map_key_remove
  tests/leaks/leak_map_key_lifecycle
  tests/leaks/leak_bytes_key_churn
  tests/leaks/leak_bytes_keyed_map_drop
  tests/leaks/leak_optional_over_tuple
  tests/leaks/leak_bare_none_binding
  tests/leaks/leak_env_overlay
  "tests/leaks/leak_pool_thread_exit PITH_GREEN=0"
  "tests/leaks/leak_pool_adoption PITH_GREEN=0"
  tests/leaks/leak_io_text_registry
  tests/leaks/leak_string_buffer_build
  tests/leaks/leak_websocket_session
  tests/leaks/leak_template_markdown
  tests/leaks/leak_io_registry_drop
  tests/leaks/leak_byte_array_drop
  tests/leaks/leak_array_in_struct
  tests/leaks/leak_returned_shell_dtor
  tests/leaks/leak_weak_if_let_shell
  tests/leaks/leak_match_call_subject
  tests/leaks/leak_match_fresh_subject
  tests/leaks/leak_discarded_container
  tests/leaks/leak_generic_builtin_result
  tests/leaks/leak_write_result_box
  "tests/leaks/leak_runtime_result_pair SHAPE=1"
  "tests/leaks/leak_runtime_result_pair SHAPE=2"
  "tests/leaks/leak_runtime_result_pair SHAPE=3"
  "tests/leaks/leak_runtime_result_pair SHAPE=4"
  "tests/leaks/leak_runtime_result_pair SHAPE=5"
  "tests/leaks/leak_runtime_result_pair SHAPE=6"
  "tests/leaks/leak_runtime_result_pair SHAPE=7"
  "tests/leaks/leak_runtime_result_pair SHAPE=8"
  "tests/leaks/leak_runtime_result_pair SHAPE=9"
  "tests/leaks/leak_result_forward SHAPE=1"
  "tests/leaks/leak_result_forward SHAPE=2"
  "tests/leaks/leak_result_forward SHAPE=3"
  "tests/leaks/leak_result_forward SHAPE=4"
  "tests/leaks/leak_result_forward SHAPE=5"
  "tests/leaks/leak_result_forward SHAPE=6"
  "tests/leaks/leak_result_forward SHAPE=7"
  "tests/leaks/leak_result_forward SHAPE=8"
  "tests/leaks/leak_result_forward SHAPE=9"
  "tests/leaks/leak_result_forward_callee SHAPE=1"
  "tests/leaks/leak_result_forward_callee SHAPE=2"
  "tests/leaks/leak_result_forward_callee SHAPE=3"
  "tests/leaks/leak_result_forward_callee SHAPE=4"
  "tests/leaks/leak_result_forward_callee SHAPE=5"
  "tests/leaks/leak_errdefer_returned_result SHAPE=1"
  "tests/leaks/leak_errdefer_returned_result SHAPE=2"
  "tests/leaks/leak_errdefer_returned_result SHAPE=3"
  "tests/leaks/leak_errdefer_returned_result SHAPE=4"
  "tests/leaks/leak_errdefer_returned_result SHAPE=5"
  "tests/leaks/leak_errdefer_returned_result SHAPE=6"
  "tests/leaks/leak_errdefer_returned_result SHAPE=7"
  "tests/leaks/leak_deferred_miss SHAPE=1"
  "tests/leaks/leak_deferred_miss SHAPE=2"
  "tests/leaks/leak_deferred_miss SHAPE=3"
  "tests/leaks/leak_deferred_miss SHAPE=4"
  "tests/leaks/leak_deferred_miss SHAPE=5"
  "tests/leaks/leak_deferred_miss SHAPE=6"
  "tests/leaks/leak_deferred_miss SHAPE=7"
  "tests/leaks/leak_deferred_miss SHAPE=8"
  "tests/leaks/leak_imported_generics SHAPE=1"
  "tests/leaks/leak_imported_generics SHAPE=2"
  "tests/leaks/leak_imported_generics SHAPE=3"
  "tests/leaks/leak_imported_generics SHAPE=4"
  tests/leaks/leak_sort_engine
  tests/leaks/leak_interface_values
  tests/leaks/leak_interface_pair_adapter
  tests/leaks/leak_if_let_payload
  tests/leaks/leak_lambda_if_let
  tests/leaks/leak_lambda_locals
  tests/leaks/leak_generic_body_construction
  tests/leaks/leak_generic_channel_payload
  tests/leaks/leak_channel_lifecycle
  tests/leaks/leak_channel_create_drop
  tests/leaks/leak_channel_in_struct
  tests/leaks/leak_handle_list_copies
  "tests/leaks/leak_channel_shared_tasks PITH_GREEN=0"
  tests/leaks/leak_channel_tuple_payload
  tests/leaks/leak_channel_recv_nested_if_let
  "tests/leaks/leak_sync_primitive_drop SHAPE=1"
  "tests/leaks/leak_sync_primitive_drop SHAPE=2"
  "tests/leaks/leak_sync_primitive_drop SHAPE=3"
  "tests/leaks/leak_sync_primitive_drop SHAPE=4"
  "tests/leaks/leak_sync_primitive_drop SHAPE=5"
  "tests/leaks/leak_sync_primitive_drop SHAPE=5 PITH_GREEN=0"
  tests/leaks/leak_cross_module_struct_return
  "tests/leaks/leak_optional_tuple_return SHAPE=1"
  "tests/leaks/leak_optional_tuple_return SHAPE=2"
  "tests/leaks/leak_optional_tuple_return SHAPE=3"
  "tests/leaks/leak_optional_tuple_return SHAPE=4"
  "tests/leaks/leak_optional_result_payload SHAPE=1"
  "tests/leaks/leak_optional_result_payload SHAPE=2"
  "tests/leaks/leak_optional_result_payload SHAPE=3"
  "tests/leaks/leak_optional_result_payload SHAPE=4"
  "tests/leaks/leak_optional_result_payload SHAPE=5"
  "tests/leaks/leak_optional_result_payload SHAPE=6"
  "tests/leaks/leak_optional_result_payload SHAPE=7"
  tests/leaks/leak_await_optional_shell
  tests/leaks/leak_index_search_shell
  tests/leaks/leak_discarded_optional_result
  tests/leaks/leak_literal_fresh_elements
  tests/leaks/leak_generic_body_locals
  tests/leaks/leak_generic_body_escapes
  tests/leaks/leak_generic_optional_local
  tests/leaks/leak_generic_body_instance
  tests/leaks/leak_generic_fresh_temporaries
  tests/leaks/leak_list_search_widened_arg
  tests/leaks/leak_generic_instance_dtor
  tests/leaks/leak_generic_optional_return
  tests/leaks/leak_string_chars
  tests/leaks/leak_generic_variant_slots
  tests/leaks/leak_generic_body_returned_local
  tests/leaks/leak_generic_field_kinds
  tests/leaks/leak_generic_call_shapes
  tests/leaks/leak_generic_boundary
  tests/leaks/leak_generic_owner_method
  tests/leaks/leak_generic_drop
  tests/leaks/leak_container_rebind
  tests/leaks/leak_optional_string_payload
  tests/leaks/leak_optional_literal_elements
  tests/leaks/leak_unwrap_extract
  tests/leaks/leak_unwrap_container
  tests/leaks/leak_value_extraction
  tests/leaks/leak_owned_temp_field_read
  tests/leaks/leak_enum_bare_variant
  tests/leaks/leak_generic_enum_payload
  "tests/leaks/leak_generic_enum_target SHAPE=qual"
  "tests/leaks/leak_generic_enum_target SHAPE=qual_infer"
  "tests/leaks/leak_generic_enum_target SHAPE=qual_arg"
  "tests/leaks/leak_generic_enum_target SHAPE=nested_return"
  "tests/leaks/leak_generic_enum_target SHAPE=nested_arg"
  "tests/leaks/leak_generic_enum_target SHAPE=nested_assign"
  "tests/leaks/leak_generic_enum_target SHAPE=nested_list"
  "tests/leaks/leak_generic_enum_target SHAPE=right"
  tests/leaks/leak_optional_shell_arg
  tests/leaks/leak_optional_arg_unread_callee
  tests/leaks/leak_container_arg
  tests/leaks/leak_handed_back_arg
  tests/leaks/leak_empty_literal_arg
  tests/leaks/leak_map_value_store
  tests/leaks/leak_list_element_store
  tests/leaks/leak_fn_value
  tests/leaks/leak_task_result_payload
  tests/leaks/leak_result_extraction
  "tests/leaks/leak_result_in_holder SHAPE=1"
  "tests/leaks/leak_result_in_holder SHAPE=2"
  "tests/leaks/leak_result_in_holder SHAPE=3"
  "tests/leaks/leak_result_in_holder SHAPE=4"
  "tests/leaks/leak_result_in_holder SHAPE=5"
  "tests/leaks/leak_result_in_holder SHAPE=6"
  "tests/leaks/leak_result_in_holder SHAPE=7"
  "tests/leaks/leak_result_in_holder SHAPE=8"
  tests/leaks/leak_result_arg_borrow
  tests/leaks/leak_result_arg_box
  tests/leaks/leak_yaml_parse
  tests/leaks/leak_xml
  tests/leaks/leak_sql_numeric
  tests/leaks/leak_none_lowering
  tests/leaks/leak_optional_arg
  tests/leaks/leak_discarded_spawn
  tests/leaks/leak_spawn_rebind
  "tests/leaks/leak_spawn_rebind PITH_GREEN=0"
  tests/leaks/leak_discarded_void_chain
  tests/leaks/leak_discarded_closure
  tests/leaks/leak_discarded_try_value
  tests/leaks/leak_discarded_await_value
  tests/leaks/leak_discarded_shared_result
  "tests/leaks/leak_discarded_branch_value SHAPE=1"
  "tests/leaks/leak_discarded_branch_value SHAPE=2"
  "tests/leaks/leak_discarded_branch_value SHAPE=3"
  "tests/leaks/leak_discarded_branch_value SHAPE=4"
  "tests/leaks/leak_discarded_branch_value SHAPE=5"
  "tests/leaks/leak_discarded_branch_value SHAPE=6"
  tests/leaks/leak_weak_field
  tests/leaks/leak_weak_read_off_temp
  tests/leaks/leak_weak_local
  tests/leaks/leak_weak_read_binding
  tests/leaks/leak_weak_field_reassign
  tests/leaks/leak_weak_read_consumers
  tests/leaks/leak_match_view_pin
  tests/leaks/leak_getter_shell_consumers
  tests/leaks/leak_getter_outlives_container
  tests/leaks/leak_weak_capture_cycle
  tests/leaks/leak_closure_captured_optional
  tests/leaks/leak_loop_variable_capture
  tests/leaks/leak_optional_plain_compare
  tests/leaks/leak_optional_match_payload
  tests/leaks/leak_argument_literal
  tests/leaks/leak_assert_fresh_arg
  tests/leaks/leak_widened_store
  tests/leaks/leak_arena_truncate
  tests/leaks/leak_task_threadlocal
  tests/leaks/leak_stack_result_box
  tests/leaks/leak_wrapped_result_local
  tests/leaks/leak_none_only_branches
  tests/leaks/leak_json_decode_struct
  tests/leaks/leak_json_fill_struct
  tests/leaks/leak_json_fill_nested
  tests/leaks/leak_json_encode_value
  tests/leaks/leak_json_parse_restore
  tests/leaks/leak_json_parse_decode_list
  tests/leaks/leak_toml_parse_restore
  tests/leaks/leak_higher_order_chain
  tests/leaks/leak_pad_result
  tests/leaks/leak_imported_global_store
  tests/leaks/leak_module_global_store
  tests/leaks/leak_shadowed_names
  tests/leaks/leak_result_box_reads
  tests/leaks/leak_generic_nested_results
  tests/leaks/leak_temporary_container_reads
  tests/leaks/leak_interpolated_collection
  tests/leaks/leak_interp_early_exit
  tests/leaks/leak_optional_index_store
  tests/leaks/leak_field_off_indexed_temporary
  tests/leaks/leak_iterator_loop
  tests/leaks/leak_or_pattern_subject
  tests/leaks/leak_pair_unwrap_or
  tests/leaks/leak_alias_rebind
  tests/leaks/leak_same_named_types
  "tests/leaks/leak_select_recv SHAPE=1"
  "tests/leaks/leak_select_recv SHAPE=2"
  "tests/leaks/leak_select_recv SHAPE=3"
  "tests/leaks/leak_select_recv SHAPE=4"
  "tests/leaks/leak_select_send SHAPE=1"
  "tests/leaks/leak_select_send SHAPE=2"
  "tests/leaks/leak_select_send SHAPE=3"
  "tests/leaks/leak_select_send SHAPE=4"
  "tests/leaks/leak_select_send SHAPE=5"
  "tests/leaks/leak_select_send SHAPE=6"
  tests/leaks/leak_threadlocal_fn_value
  tests/leaks/leak_concat_early_exit
  tests/leaks/leak_rebound_result_local
  "tests/leaks/leak_result_local_match SHAPE=1"
  "tests/leaks/leak_result_local_match SHAPE=2"
  "tests/leaks/leak_result_local_match SHAPE=3"
  "tests/leaks/leak_result_local_match SHAPE=4"
  "tests/leaks/leak_result_local_match SHAPE=5"
  tests/leaks/leak_match_fresh_result
  tests/leaks/leak_optional_out_of_fresh
  tests/leaks/leak_match_literal_subject
  tests/leaks/leak_interp_result
  "tests/leaks/leak_decode_missing_field SHAPE=toml"
  "tests/leaks/leak_decode_missing_field SHAPE=json"
  "tests/leaks/leak_json_decode_partial SHAPE=late"
  "tests/leaks/leak_json_decode_partial SHAPE=early"
  tests/leaks/leak_mut_param_rebind
  "tests/leaks/leak_unwrap_fresh_optional SHAPE=try"
  "tests/leaks/leak_unwrap_fresh_optional SHAPE=string"
  "tests/leaks/leak_unwrap_fresh_optional SHAPE=chan"
  "tests/leaks/leak_decode_path_walk SHAPE=ok"
  "tests/leaks/leak_decode_path_walk SHAPE=missing"
  tests/leaks/leak_iflet_return
  tests/leaks/leak_enum_compare_temp
  tests/leaks/leak_compare_fresh_struct
  tests/leaks/leak_compare_fresh_tuple
  tests/leaks/leak_unwrapped_tuple_operand
  tests/leaks/leak_unwrapped_and_branch_values
  "tests/leaks/leak_crosskind_binding SHAPE=1"
  "tests/leaks/leak_crosskind_binding SHAPE=2"
  "tests/leaks/leak_crosskind_binding SHAPE=3"
  "tests/leaks/leak_crosskind_binding SHAPE=4"
  "tests/leaks/leak_crosskind_binding SHAPE=5"
  "tests/leaks/leak_crosskind_binding SHAPE=6"
  "tests/leaks/leak_crosskind_binding SHAPE=7"
  "tests/leaks/leak_crosskind_binding SHAPE=8"
  "tests/leaks/leak_crosskind_binding SHAPE=9"
  "tests/leaks/leak_match_if_expr SHAPE=1"
  "tests/leaks/leak_match_if_expr SHAPE=2"
  "tests/leaks/leak_match_if_expr SHAPE=3"
  "tests/leaks/leak_match_if_expr SHAPE=4"
  "tests/leaks/leak_match_if_expr SHAPE=5"
  "tests/leaks/leak_match_if_expr SHAPE=6"
  "tests/leaks/leak_match_if_expr SHAPE=7"
  "tests/leaks/leak_match_if_expr SHAPE=8"
  tests/leaks/leak_grpc_route_crosskind
  tests/leaks/leak_json_fill_float
  tests/leaks/leak_json_fill_list
  tests/leaks/leak_json_fill_list_fail
  tests/leaks/leak_json_node_list
  "tests/leaks/leak_json_node_nested_optional SHAPE=present"
  "tests/leaks/leak_json_node_nested_optional SHAPE=absent"
  tests/leaks/leak_json_optional_string_present
  "tests/leaks/leak_json_optional_fields SHAPE=flat"
  "tests/leaks/leak_json_optional_fields SHAPE=nested"
  "tests/leaks/leak_json_optional_fields SHAPE=opt_struct"
  "tests/leaks/leak_json_optional_fields SHAPE=opt_lists"
  "tests/leaks/leak_json_optional_fields SHAPE=items"
  "tests/leaks/leak_json_optional_fields SHAPE=opt_items"
  "tests/leaks/leak_json_optional_fields SHAPE=opt_map"
  "tests/leaks/leak_json_optional_fields SHAPE=concat"
  "tests/leaks/leak_json_optional_fields SHAPE=path"
  "tests/leaks/leak_json_optional_fields SHAPE=absent"
  "tests/leaks/leak_decode_optional_present SHAPE=toml"
  "tests/leaks/leak_decode_optional_present SHAPE=toml_nested"
  "tests/leaks/leak_decode_optional_present SHAPE=yaml"
  "tests/leaks/leak_decode_optional_present SHAPE=yaml_nested"
  "tests/leaks/leak_decode_optional_present SHAPE=config"
  tests/leaks/leak_json_decode_fail_after_fields
  tests/leaks/leak_json_fill_collections
  tests/leaks/leak_json_fill_collections_fail
  tests/leaks/leak_json_node_collections
  tests/leaks/leak_closure_spill_capture
  tests/leaks/leak_iter_user_adapters
  tests/leaks/leak_closure_field_string
  tests/leaks/leak_tls_client_config
  tests/leaks/leak_tls12_client_auth
  tests/leaks/leak_tls_config_drop
  tests/leaks/leak_oauth2
  tests/leaks/leak_http_string_head_flood
  tests/leaks/leak_http_head_read
  tests/leaks/leak_http_request_parse
  tests/leaks/leak_http_response_paths
  "tests/leaks/leak_http_client_pool PITH_GREEN_WORKERS=1"
  tests/leaks/leak_csv_encode
  tests/leaks/leak_markdown_render
  tests/leaks/leak_path_clean_count
  tests/leaks/leak_metrics_scrape
  "tests/leaks/leak_owned_receiver_getter SHAPE=1"
  "tests/leaks/leak_owned_receiver_getter SHAPE=2"
  "tests/leaks/leak_owned_receiver_getter SHAPE=3"
  "tests/leaks/leak_owned_receiver_getter SHAPE=4"
  "tests/leaks/leak_owned_receiver_getter SHAPE=5"
  "tests/leaks/leak_owned_receiver_getter SHAPE=6"
  "tests/leaks/leak_temp_result_use SHAPE=1"
  "tests/leaks/leak_temp_result_use SHAPE=2"
  "tests/leaks/leak_temp_result_use SHAPE=3"
  "tests/leaks/leak_temp_result_use SHAPE=4"
  "tests/leaks/leak_temp_result_use SHAPE=5"
  "tests/leaks/leak_temp_result_use SHAPE=6"
  "tests/leaks/leak_temp_result_use SHAPE=7"
  "tests/leaks/leak_temp_result_use SHAPE=8"
  "tests/leaks/leak_temp_result_use SHAPE=9"
  "tests/leaks/leak_temp_result_use SHAPE=10"
  "tests/leaks/leak_temp_result_use SHAPE=11"
  "tests/leaks/leak_temp_result_use SHAPE=12"
  tests/leaks/leak_task_handle_drop
  "tests/leaks/leak_task_handle_drop PITH_GREEN=0"
  tests/leaks/leak_read_all_buffer
  "tests/leaks/leak_std_byte_buffers SHAPE=1"
  "tests/leaks/leak_std_byte_buffers SHAPE=2"
  "tests/leaks/leak_std_byte_buffers SHAPE=3"
  "tests/leaks/leak_std_byte_buffers SHAPE=4"
  "tests/leaks/leak_db_wire_buffers SHAPE=1"
  "tests/leaks/leak_db_wire_buffers SHAPE=2"
  tests/leaks/leak_output_ctx
  "tests/leaks/leak_output_ctx PITH_GREEN=0"
  tests/leaks/leak_list_store_miss
  tests/leaks/leak_isolated_failure
  tests/leaks/leak_struct_tuple_field
  "tests/leaks/leak_unmarked_cycle PITH_CYCLE_GC=1"
  "tests/leaks/leak_map_value_cycle PITH_CYCLE_GC=1"
  tests/leaks/leak_aliased_collection
  tests/leaks/leak_imported_alias
  tests/leaks/leak_exit_paths
  tests/leaks/leak_nested_display
  tests/leaks/leak_result_local_shared_box
  tests/leaks/leak_alias_optional_tuple
  tests/leaks/leak_nested_pattern_payload
  tests/leaks/leak_generics_and_ergonomics
  tests/leaks/leak_if_expr_break_and_lambda_match
  tests/leaks/leak_shadowed_tparam_enum
  tests/leaks/leak_result_or_else_and_iter
  tests/leaks/leak_r2_result_and_default_rc
  tests/leaks/leak_r3_ir_rc
  tests/leaks/leak_c_calls
  tests/leaks/leak_crypto_results
  tests/leaks/leak_whole_files
  "tests/leaks/leak_file_errands PITH_GREEN_WORKERS=1"
  tests/leaks/leak_directories
  tests/leaks/leak_processes
  tests/leaks/leak_sockets
  "tests/leaks/leak_sockets PITH_GREEN=0"
  tests/leaks/leak_text_methods
  tests/leaks/leak_element_of_temporary
  tests/leaks/leak_early_exits
  tests/leaks/leak_unreachable_statements
  tests/leaks/leak_lists
  tests/leaks/leak_empty_collections
  tests/leaks/leak_sets
  tests/leaks/leak_maps
  tests/leaks/leak_start_values
  "tests/leaks/leak_set_cycle PITH_CYCLE_GC=1"
)

# a case file that never made it into the list above measures nothing and says
# so to nobody: two generic cases sat in tests/leaks/ unregistered for a day
# each, written alongside a fix and then never run again. so the list is
# checked against the directory rather than trusted. a reproducer that is
# expected to fail belongs in tests/pending/, which nothing globs.
unregistered=""
for file in tests/leaks/leak_*.pith; do
  base="${file%.pith}"
  found=""
  for entry in "${cases[@]}"; do
    read -r entry_base _ <<<"$entry"
    if [ "$entry_base" = "$base" ]; then
      found=1
      break
    fi
  done
  [ -n "$found" ] || unregistered="$unregistered $base"
done
if [ -n "$unregistered" ]; then
  echo "leak case(s) present but not registered in tooling/leak_check.sh:"
  for base in $unregistered; do
    echo "  $base"
  done
  echo "add them to the cases list, or move a known-failing one to tests/pending/"
  exit 1
fi

echo "--- leak growth (${low_rounds} vs ${high_rounds} rounds, limit ${limit_kb}kb) ---"

# a case prints one number and nothing else. no output, or a zero because
# /proc/self/status could not be read, would make the comparison below
# trivially pass, so neither counts as a measurement.
is_peak() {
  case "$1" in
    "" | 0 | *[!0-9]*) return 1 ;;
  esac
}

# one measurement: peak at the high round count minus peak at the low one.
# prints the growth in kilobytes, or nothing at all if the case did not run.
# arguments past the executable are KEY=VALUE pairs for its environment.
measure() {
  local exe="$1" low high
  shift
  low="$(env "$@" PITH_LEAK_ROUNDS="$low_rounds" "$exe" 2>/dev/null)" || return 1
  high="$(env "$@" PITH_LEAK_ROUNDS="$high_rounds" "$exe" 2>/dev/null)" || return 1
  is_peak "$low" && is_peak "$high" || return 1
  echo $((high - low))
}

# Build each unique leak case once in parallel before measuring RSS
# sequentially. Many entries share one `.pith` source with different `SHAPE=`
# or `PITH_GREEN=` env flags, so deduplicating avoids ~85 redundant compiles,
# while keeping measurements strictly serial so concurrent processes cannot
# perturb peak RSS.
jobs="${PITH_JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}"
case "$jobs" in
  ''|*[!0-9]*|0) jobs=4 ;;
esac

"$pith" run examples/hello.pith > /dev/null 2>&1

declare -A seen_base=()
unique_bases=()
for entry in "${cases[@]}"; do
  read -r base _ <<<"$entry"
  if [ -z "${seen_base[$base]:-}" ]; then
    seen_base["$base"]=1
    unique_bases+=("$base")
  fi
done

build_status_dir="$(mktemp -d "${TMPDIR:-/tmp}/pith-leak-build-XXXXXX")"
trap 'rm -rf "$build_status_dir"' EXIT

build_one() {
  local idx="$1"
  local base="$2"
  if ! "$pith" build "$base.pith" > /dev/null 2>&1; then
    printf '%s\n' "$base" > "$build_status_dir/$idx.fail"
  fi
}

active=0
for idx in "${!unique_bases[@]}"; do
  build_one "$idx" "${unique_bases[$idx]}" &
  active=$((active + 1))
  if [ "$active" -ge "$jobs" ]; then
    wait -n || true
    active=$((active - 1))
  fi
done
wait || true

declare -A build_failed=()
for idx in "${!unique_bases[@]}"; do
  if [ -f "$build_status_dir/$idx.fail" ]; then
    build_failed["${unique_bases[$idx]}"]=1
  fi
done

failed=0
for entry in "${cases[@]}"; do
  # split "path KEY=VALUE..." into the case path and its extra environment
  read -r base extra_env <<<"$entry"
  if [ -n "${build_failed[$base]:-}" ]; then
    echo "FAIL $base (build)"
    failed=1
    continue
  fi

  # a passing case is measured once. a failing one is measured up to four more
  # times before it is called a failure. on a busy machine the peak of some cases
  # is one of two values 3 mb apart, whatever the rounds, so one retry can fail
  # as well. a leak is over the limit each time.
  growth=""
  for _ in 1 2 3 4 5; do
    # $extra_env is deliberately unquoted: zero or more KEY=VALUE words.
    if ! growth="$(measure "./$base" $extra_env)"; then
      growth=""
      break
    fi
    if [ "$growth" -le "$limit_kb" ]; then
      break
    fi
  done

  if [ -z "$growth" ]; then
    echo "FAIL $base (did not run to completion)"
    failed=1
  elif [ "$growth" -le "$limit_kb" ]; then
    echo "ok   $base (grew ${growth}kb)"
  else
    echo "FAIL $base (grew ${growth}kb, limit ${limit_kb}kb)"
    failed=1
  fi
done

if [ "$failed" -ne 0 ]; then
  echo "leak growth gate failed"
  exit 1
fi
echo "all leak cases flat across ${low_rounds} and ${high_rounds} rounds"
