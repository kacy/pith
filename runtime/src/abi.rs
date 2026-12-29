//! Runtime <-> Backend ABI contract hub.
//!
//! This module is the single landing page for everything the backends
//! assumes about `libpith_runtime.a`: heap object layouts, reference-count
//! headers, child/element tag spaces, trap error codes, non-function linker
//! symbols, and the global lock hierarchy.
//!
//! # Heap Object Memory Layouts
//!
//! All compiled Pith values cross function boundaries in 64-bit registers (`i64`,
//! or `f64` where typed). Heap pointers point either **past** a negative-offset
//! header (for C-string compatibility and direct field indexing at offset 0) or
//! **at** a `#[repr(C)]` struct whose fields codegen may inspect directly:
//!
//! ```text
//! CString (ptr points to utf8[0]):
//!   [-16] magic: u32  ("PCSR" = 0x50435352 heap, | 1 static literal)
//!   [-12] rc: AtomicU32 (0 for static literals)
//!   [ -8] data_len: u64
//!   [  0] utf8 bytes ... NUL
//!
//! Struct / Tuple / Some(T) (ptr points to field[0]):
//!   [-32] strong: AtomicU32 (bit 31 = shared flag, bit 30 = cycle-buffered)
//!   [-28] weak: AtomicU32   (1 + live weak refs)
//!   [-24] num_fields: u32 | flags: u32
//!   [-16] dtor: usize       (0 or fn(*mut u8))
//!   [ -8] owner / magic     (task owner id when local-counted)
//!   [  0] field[0]: i64, field[1]: i64, ...
//!   (Optional `none` is null 0; `Some(v)` is a 2-field struct [1, v].)
//!
//! Closure (ptr points to Closure):
//!   [  0] func_ptr: usize   [  8] magic: u32 / env_len: u32
//!   [ 16] rc: AtomicI64     [ 24] flags: AtomicU8 ...
//!   [ ..] env: [i64; N], env_tags: [u8; N] (tagged via `child_kind::*`)
//!
//! ListImpl (ptr points to ListImpl; field offsets exported in `collections::list`):
//!   [  0] magic: u32 ("PLST"), rc: AtomicU32, identity: u64, ...
//!   [ ..] values8: VecParts<i64> (ptr, len, cap: for inlined `xs[i]` and `push`)
//!   [ ..] elem_size, type_tag (`ListTypeTag`), cycle_flags
//!
//! MapImpl / SetImpl (ptr points to MapImpl / SetImpl):
//!   [  0] magic: u32 ("PMAP"/"PSET"), rc: AtomicU32, hashbrown table, tags, cycle_flags
//!
//! PithBytes (ptr points to PithBytes; data_ptr/len pinned at 0/8 for inlined `b[i]`):
//!   [  0] data_ptr: *const u8   [  8] data_len: usize
//!   [ 16] data: Vec<u8>         [ ..] rc: AtomicU32, magic: u32 ("PBYT")
//!
//! PithByteBuffer (`#[repr(C)]`, single-owner mutable buffer; inline `write_word`):
//!   [  0] data: VecParts<u8> (ptr, len, cap)   [ 24] magic: u32 ("PBUF")
//!
//! SyncHeader / TaggedChannel (ptr points to header):
//!   [  0] magic: u32, rc: AtomicUsize, payload
//! ```
//!
//! # Two ABI Tag Spaces (Do Not Confuse or Renumber)
//!
//! | Code | `ListTypeTag` (containers, `share.rs`) | `child_kind` (closures, `pith_cc_visit`) |
//! |---:|---|---|
//! | 0 | Primitive | (uncounted / plain word) |
//! | 1 | String | STRING |
//! | 2 | List | LIST |
//! | 3 | Map | MAP |
//! | 4 | Struct | SET |
//! | 5 | Bytes | BYTES |
//! | 6 | Closure | STRUCT |
//! | 7 | Set | CLOSURE |
//! | 8 | Channel | WEAK |
//! | 9 | Sync | CHANNEL |
//! | 10 | — | SYNC |
//!
//! # Non-Function Linker Contract
//!
//! - `PITH_PREEMPT_REQUESTED: AtomicU32` (`concurrency::green::preempt`): polled
//!   at loop back-edges by generated code when green preemption is enabled. Low
//!   31 bits count armed workers; bit 31 is reserved for cycle-GC STW stops.
//! - `PITH_RUNTIME_SWITCHES: AtomicU8` (`switches`): settled once before `main`;
//!   read by generated inline struct retain/release fast paths to verify
//!   `LOCAL_COUNTS` is enabled and no diagnostic/GC hook is active.
//! - `PITH_ALONE: AtomicBool` (`threads`): true until the runtime starts a second
//!   thread, and never again after that; read by generated string retains and
//!   releases, which update the count in place while it holds.
//! - `PITH_UNIT_VARIANTS: [UnitVariant; 256]` (`runtime_core::unit_variant`): the
//!   value of an enum variant without fields, for each tag. Generated code uses the
//!   address of an entry's tag as the value.
//! - `PITH_STRUCT_POOL` (`runtime_core::pool`, x86-64 Linux only): a thread-local
//!   pointer to this thread's recycled struct blocks, or null. LLVM code takes a
//!   block from it in place and calls `pith_struct_alloc_unset` when there is none.
//! - `pith_runtime_start` (`stack_guard`): emitted at the start of `main` to
//!   arm stack-overflow guards and signal handlers.
//! - `ResultPair` (`ffi_util`): `#[repr(C)] { is_ok: i64, payload: i64 }`
//!   returned in two integer registers (`rax:rdx` on x86-64 SysV, `x0:x1` on
//!   AAPCS64) for `I64,I64` rows in `runtime/abi/runtime_functions.txt`.
//! - `+1` sentinel results: `result_int`/`result_bool` builtins return `0` for
//!   error and `value + 1` for ok.
//!
//! # Global Lock Hierarchy
//!
//! To prevent deadlocks (especially under 1 green worker):
//! 1. **Never hold a runtime lock across a coroutine park, blocking syscall, or
//!    arbitrary user `Drop` call.** Detach owned values/pipes/handles under the
//!    lock, drop the guard, then close/release/park.
//! 2. **Leaf locks** (never acquire another lock while held):
//!    - `handle_registry::HANDLES` shards (page-crossing lists)
//!    - `host_fs::handles::FILE_HANDLES`
//!    - `runtime_core::pool::POOL_REGISTRY`
//!    - `runtime_core::struct_weak` striped weak-field locks
//! 3. **Task & channel locks**:
//!    - `concurrency::task::TASKS` is never nested with `TaskShared` mutexes.
//!    - `concurrency::channel` queue/waiter lock is dropped before waking green
//!      tasks or blocking on condvars.
//! 4. **Green scheduler & netpoll**:
//!    - Worker run-queue locks and epoll reactor locks follow the order
//!      documented in `concurrency/green/mod.rs` and `netpoll/mod.rs`.
//! 5. **Cycle collector (`cycle/`)**:
//!    - Stop-the-world rendezvous (`stw.rs`) runs outside mutator locks; while
//!      mutators are parked in `native_bracket()` or at safepoints, the
//!      collector thread never acquires mutator handle/process/channel locks.

pub use crate::bytes::{
    BYTES_DATA_LEN_OFFSET, BYTES_DATA_PTR_OFFSET, BYTES_HANDLE_ALIGN, BYTES_MAGIC,
    BYTES_MAGIC_OFFSET, BYTE_BUFFER_DATA_CAP_OFFSET, BYTE_BUFFER_DATA_LEN_OFFSET,
    BYTE_BUFFER_DATA_PTR_OFFSET, BYTE_BUFFER_HANDLE_ALIGN, BYTE_BUFFER_MAGIC,
    BYTE_BUFFER_MAGIC_OFFSET,
};
pub use crate::child_kind;
pub use crate::collections::list::{
    LIST_HANDLE_ALIGN, LIST_IMPL_ELEM_SIZE_OFFSET, LIST_IMPL_TYPE_TAG_OFFSET,
    LIST_IMPL_VALUES8_CAP_OFFSET, LIST_IMPL_VALUES8_LEN_OFFSET, LIST_IMPL_VALUES8_PTR_OFFSET, LIST_MAGIC,
    LIST_TYPE_TAG_PRIMITIVE,
};
pub use crate::runtime_core::{
    APPEND_MANY_MAX, CLOSURE_CYCLE_FLAGS_OFFSET, CLOSURE_ENV_OFFSET, CLOSURE_ENV_TAGS_OFFSET,
    CLOSURE_FUNC_PTR_OFFSET, CLOSURE_HANDLE_ALIGN, CLOSURE_MAGIC, CLOSURE_MAGIC_OFFSET,
    CLOSURE_OVERFLOW_OFFSET, CLOSURE_REF_COUNT_OFFSET, CLOSURE_SIZE, CONCAT_MANY_MAX,
    CSTRING_ALIGN, CSTRING_HEADER_SIZE, CSTRING_LEN_OFFSET, CSTRING_MAGIC, CSTRING_MAGIC_OFFSET,
    CSTRING_STATIC_MAGIC, ERR_ALLOC_FAILED, ERR_DIV_OVERFLOW, ERR_DIV_ZERO, ERR_INT_OVERFLOW,
    ERR_INVALID_LAYOUT, ERR_UNRESOLVED_CALL, ERR_VALUE_ON_NONE, JOIN_INT_SHIFT,
    PITH_CLOSURE_ENV_SLOTS, STRUCT_DEAD_MASK, STRUCT_DEAD_OFFSET, STRUCT_DTOR_FROM_DATA,
    STRUCT_DTOR_GUARD, STRUCT_DTOR_OFFSET, STRUCT_FLAGS_FROM_DATA, STRUCT_HEADER, STRUCT_MAGIC,
    STRUCT_MAGIC_FROM_DATA, STRUCT_POOL_BYTES_OFFSET, STRUCT_POOL_HEADS_OFFSET,
    STRUCT_POOL_MAX_FIELDS, STRUCT_POOL_NEXT_OFFSET, STRUCT_SHARED_MASK, STRUCT_SIZE_OFFSET, STRUCT_STRONG_FROM_DATA,
    STRUCT_STRONG_OFFSET, STRUCT_WEAK_OFFSET, UNIT_VARIANTS, UNIT_VARIANT_SIZE,
};
pub use crate::switches::{
    CSTRING_HOOKS as SWITCH_CSTRING_HOOKS, LOCAL_COUNTS as SWITCH_LOCAL_COUNTS,
    STRUCT_RELEASE_FAST_MASK as SWITCH_STRUCT_RELEASE_FAST_MASK,
    STRUCT_RETAIN_FAST_MASK as SWITCH_STRUCT_RETAIN_FAST_MASK,
};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    fn collect_files(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_files(&path, extension, out);
            } else if path.extension().is_some_and(|e| e == extension) {
                out.push(path);
            }
        }
    }

    /// Count top-level comma-separated parameters inside `fn name( ... )`.
    fn count_params(param_list: &str) -> usize {
        let trimmed = param_list.trim();
        if trimmed.is_empty() {
            return 0;
        }
        let mut count = 1usize;
        let mut depth = 0i32;
        for ch in trimmed.chars() {
            match ch {
                '(' | '[' | '<' | '{' => depth += 1,
                ')' | ']' | '>' | '}' => depth -= 1,
                ',' if depth == 0 => count += 1,
                _ => {}
            }
        }
        // Ignore a trailing comma after the last parameter.
        if trimmed.ends_with(',') {
            count = count.saturating_sub(1);
        }
        count
    }

    /// Extract every `#[no_mangle] ... extern "C" fn NAME(PARAMS)` in `src/`.
    fn scan_runtime_exports(src_dir: &Path) -> BTreeMap<String, (String, usize)> {
        let mut files = Vec::new();
        collect_files(src_dir, "rs", &mut files);
        files.sort();

        let mut exports = BTreeMap::new();
        for file in files {
            let rel = file
                .strip_prefix(src_dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&file).expect("read runtime source file");
            let lines: Vec<&str> = text.lines().collect();
            let mut i = 0;
            while i < lines.len() {
                if ["#[no_mangle]", "#[cfg_attr(not(loom), no_mangle)]"].contains(&lines[i].trim()) {
                    // Skip `#[no_mangle] pub static ...` exports (non-function data symbols).
                    let next_item = lines[i + 1..]
                        .iter()
                        .map(|l| l.trim())
                        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("//"));
                    if next_item.is_some_and(|l| l.starts_with("pub static ") || l.starts_with("static ")) {
                        i += 1;
                        continue;
                    }
                    // Join enough lines to cover multi-line signatures.
                    let end = (i + 20).min(lines.len());
                    let joined = lines[i + 1..end].join(" ");
                    if let Some(pos) = joined.find("extern \"C\" fn ") {
                        let rest = &joined[pos + "extern \"C\" fn ".len()..];
                        if let Some(open) = rest.find('(') {
                            let name = rest[..open].trim().to_string();
                            // Find the matching closing ')' for the parameter list.
                            let mut depth = 0i32;
                            let mut close_idx = None;
                            for (idx, ch) in rest[open..].char_indices() {
                                match ch {
                                    '(' => depth += 1,
                                    ')' => {
                                        depth -= 1;
                                        if depth == 0 {
                                            close_idx = Some(open + idx);
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(close) = close_idx {
                                let arity = count_params(&rest[open + 1..close]);
                                exports.insert(name, (rel.clone(), arity));
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        exports
    }

    /// The functions that the `extern "pith"` blocks of a Pith source declare, with the
    /// number of their parameters.
    fn declared_in_pith(source: &str) -> Vec<(&str, usize)> {
        let mut found = Vec::new();
        let mut in_block = false;
        for line in source.lines() {
            if !line.is_empty() && !line.starts_with(' ') {
                in_block = line == "extern \"pith\":";
            }
            let signature = line.trim().trim_start_matches("pub ").trim_start_matches("blocking ");
            let Some(rest) = signature.strip_prefix("fn ").filter(|_| in_block) else {
                continue;
            };
            if let Some((name, params)) = rest.split_once('(') {
                let params = params.split_once(')').map_or(params, |(params, _)| params);
                found.push((name, count_params(params)));
            }
        }
        found
    }

    /// Every symbol in `runtime_functions.txt` must exist as a `#[no_mangle] extern "C" fn`
    /// in `runtime/src/` with matching arity, and every `#[no_mangle] extern "C" fn`
    /// in `runtime/src/` must be accounted for in `runtime_functions.txt`, a `declare` in
    /// the llvm backend's prelude, an `extern "pith"` block in `std/`, or the explicit
    /// test-only allowlist below.
    #[test]
    fn abi_exports_match_runtime_functions_txt() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let src_dir = manifest_dir.join("src");
        let abi_dir = manifest_dir.join("abi");
        let funcs_txt =
            std::fs::read_to_string(abi_dir.join("runtime_functions.txt")).expect("read abi");
        let prelude =
            std::fs::read_to_string(manifest_dir.join("../backend/llvm/src/prelude.ll"))
                .expect("read prelude");
        let exports = scan_runtime_exports(&src_dir);
        // each declared symbol, its arity and where it is declared
        let mut declared: Vec<(&str, usize, String)> = Vec::new();

        for (lineno, raw) in funcs_txt.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('|').map(str::trim).collect();
            assert_eq!(
                parts.len(),
                4,
                "malformed runtime_functions.txt line {}: {line}",
                lineno + 1
            );
            let sym = parts[1];
            let abi_arity = if parts[2].is_empty() {
                0
            } else {
                parts[2].split(',').count()
            };
            declared.push((sym, abi_arity, format!("line {}", lineno + 1)));
        }
        for line in prelude.lines().filter(|l| l.starts_with("declare ")) {
            let Some((sym, rest)) = line.split_once('@').and_then(|(_, l)| l.split_once('(')) else {
                continue;
            };
            if !sym.starts_with("pith_") {
                continue; // an llvm intrinsic
            }
            let params = rest.split_once(')').map_or(rest, |(params, _)| params);
            declared.push((sym, count_params(params), "prelude.ll".into()));
        }

        let mut std_files = Vec::new();
        collect_files(&manifest_dir.join("../std"), "pith", &mut std_files);
        let std_sources: Vec<(String, String)> = std_files
            .iter()
            .map(|file| (file.display().to_string(), std::fs::read_to_string(file).expect("read std")))
            .collect();
        for (file, source) in &std_sources {
            for (sym, arity) in declared_in_pith(source) {
                declared.push((sym, arity, file.clone()));
            }
        }

        let mut missing = Vec::new();
        let mut arity_mismatch = Vec::new();
        for (sym, abi_arity, at) in &declared {
            match exports.get(*sym) {
                None => missing.push(format!("{sym} ({at})")),
                Some((file, rust_arity)) if rust_arity != abi_arity => {
                    arity_mismatch.push(format!(
                        "{sym} ({file}): rust arity={rust_arity}, abi arity={abi_arity}"
                    ));
                }
                Some(_) => {}
            }
        }

        // Test-only `extern "C"` exports, which nothing declares.
        let allowlist: BTreeSet<&str> = ["pith_green_cross_thread_probe"].into_iter().collect();
        let undeclared: Vec<String> = exports
            .iter()
            .filter(|(sym, _)| {
                !declared.iter().any(|(name, ..)| name == sym) && !allowlist.contains(sym.as_str())
            })
            .map(|(sym, (file, _))| format!("{sym} ({file})"))
            .collect();

        assert!(
            missing.is_empty(),
            "symbols declared for generated code but missing in runtime/src:\n  {}",
            missing.join("\n  ")
        );
        assert!(
            arity_mismatch.is_empty(),
            "arity mismatch between a declaration and runtime/src:\n  {}",
            arity_mismatch.join("\n  ")
        );
        assert!(
            undeclared.is_empty(),
            "#[no_mangle] extern \"C\" fns in runtime/src that nothing declares:\n  {}",
            undeclared.join("\n  ")
        );
    }

    /// Every `file.rs[:line]` evidence pointer in `runtime_ownership.txt` must
    /// point to an existing source file under `runtime/src/` (and a
    /// valid line number when specified) so file reorganizations cannot leave
    /// stale audit pointers behind.
    #[test]
    fn runtime_ownership_evidence_paths_exist() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let src_dir = manifest_dir.join("src");
        let abi_dir = manifest_dir.join("abi");
        let ownership_txt =
            std::fs::read_to_string(abi_dir.join("runtime_ownership.txt")).expect("read ownership");

        let mut broken = Vec::new();
        for (lineno, raw) in ownership_txt.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('|').map(str::trim).collect();
            assert_eq!(
                parts.len(),
                5,
                "malformed runtime_ownership.txt line {}: {line}",
                lineno + 1
            );
            let evidence = parts[3];
            if evidence == "-" {
                continue;
            }
            let (rel_path, line_num) = match evidence.split_once(':') {
                Some((p, n)) => (p, n.parse::<usize>().ok()),
                None => (evidence, None),
            };
            let full = src_dir.join(rel_path);
            if !full.is_file() {
                broken.push(format!(
                    "line {} ({}): missing file `{rel_path}`",
                    lineno + 1,
                    parts[0]
                ));
                continue;
            }
            if let Some(n) = line_num {
                let total_lines = std::fs::read_to_string(&full)
                    .expect("read evidence file")
                    .lines()
                    .count();
                if n == 0 || n > total_lines {
                    broken.push(format!(
                        "line {} ({}): `{evidence}` out of range (file has {total_lines} lines)",
                        lineno + 1,
                        parts[0]
                    ));
                }
            }
        }

        assert!(
            broken.is_empty(),
            "stale evidence paths in runtime_ownership.txt:\n  {}",
            broken.join("\n  ")
        );
    }
}
