//! Pith Runtime — native runtime library linked into compiled Pith programs.
//!
//! # Architecture Map
//!
//! Start with [`abi`] for the complete heap object memory-layout diagram,
//! tag tables, non-function linker hooks, and global lock hierarchy.
//!
//! - **ABI & Core Memory**: [`abi`], [`runtime_core`] (ARC structs, weak refs,
//!   closures, headered cstrings, per-thread object pools, TLS globals, scalar
//!   builtins), [`cycle`] (stop-the-world cycle collector), [`share`],
//!   [`child_kind`], [`quarantine`], [`switches`], [`handle_registry`],
//!   [`failure`], [`stack_guard`], [`overflow_trap`], [`ffi_util`], [`sync`],
//!   [`perf`], [`sampler`], [`alloc_sites`], [`int_hash`].
//! - **Strings, Bytes & Collections**: [`strings`] (length, UTF-8 slicing,
//!   split/replace/trim/case, formatting, SIMD/SWAR search), [`bytes`]
//!   (`Bytes` & `ByteBuffer`), [`collections`] (`List`, `Map`, `Set`).
//! - **Concurrency**: [`concurrency`] (green-thread work-stealing scheduler,
//!   OS-thread tasks, channels, `Mutex`/`WaitGroup`/`Semaphore`/`AtomicInt`,
//!   and `blocking` syscall thread pools).
//! - **OS, I/O & Networking**: [`fd_handle`], [`fdio`], [`netpoll`] (Linux
//!   epoll reactor + non-Linux fallback), [`network`] (TCP, Unix sockets, DNS),
//!   [`host_fs`] (files + `env_overlay`), [`process`], [`signals`],
//!   [`terminal`], [`platform`].
//! - **Stdlib Native Kernels**: [`json`], [`hash_blocks`], [`crypto`],
//!   [`encoding`].
//! - **Test Runner**: [`test_harness`] (`pith test` fork-per-test assertions).
//!
//! Every `#[no_mangle] extern "C"` entrypoint is checked 1:1 against
//! `runtime/abi/runtime_functions.txt` by
//! `abi::tests::abi_exports_match_runtime_functions_txt`.

#![allow(clippy::missing_safety_doc)]
#![deny(unsafe_op_in_unsafe_fn)]

/// Stop the process with a diagnostic, the way every other runtime trap does.
///
/// This is deliberately not a `panic!`. The runtime is linked into user
/// programs, and a panic on a runtime thread does not reliably stop one:
///
/// - a panic raised anywhere the green spawn path reaches runs inside whatever
///   task called it, and `run_task` wraps every task resume in `catch_unwind`.
///   The task dies without ever setting `join.done`, so every awaiter blocks
///   forever: a silent wedge rather than a crash.
/// - a panic inside a `Once::call_once` (worker startup, reactor startup)
///   poisons the `Once`, so every later caller panics too.
/// - neither cargo profile sets `panic = "abort"`, so nothing turns either of
///   those into a process exit.
///
/// Exiting with a message turns all of that into one diagnosable death. Use it
/// for conditions with no recovery: the OS refusing a thread or a stack, a
/// capacity ceiling the runtime cannot grow past.
macro_rules! runtime_fatal {
    ($($arg:tt)*) => {{
        eprintln!("pith runtime error: {}", format_args!($($arg)*));
        $crate::backtrace::write_current_raw();
        // panic-guard: the runtime's fatal-trap idiom; see the doc comment above.
        std::process::exit(1);
    }};
}

/// The acquire half of a last release: `fetch_sub(1, Release)` saw the final
/// count, and this orders every earlier holder's writes before the free.
///
/// ThreadSanitizer does not model a standalone fence, so under it this is an
/// acquire load of the count instead, which pairs with the same release
/// decrements and which TSan does see. Every other build gets the fence.
macro_rules! acquire_last_count {
    ($count:expr) => {{
        #[cfg(not(pith_tsan))]
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        #[cfg(pith_tsan)]
        let _ = $count.load(std::sync::atomic::Ordering::Acquire);
    }};
}

// --- Core ABI, Memory, ARC, Diagnostics & Traps ---
pub mod abi;
pub mod alloc_sites;
pub mod backtrace;
pub mod child_kind;
pub mod cycle;
pub mod failure;
pub mod ffi_util;
pub mod handle_registry;
pub(crate) mod int_hash;
pub(crate) mod overflow_trap;
pub mod perf;
pub mod quarantine;
pub mod runtime_core;
pub mod sampler;
pub mod share;
pub mod stack_guard;
pub mod switches;
mod threads;
pub(crate) mod sync;

// --- Strings, Bytes & Collections ---
pub mod bytes;
pub mod collections;
pub mod strings;

// --- Concurrency ---
pub mod concurrency;

// --- OS, I/O, Networking & Process ---
pub mod fd_handle;
pub mod fdio;
pub mod host_fs;
// the netpoller builds on Linux (epoll) and macOS/BSDs (kqueue). everywhere
// else a fallback with the same entry points keeps `network` compiling, at the
// cost of green tasks parking their worker on socket i/o. see
// `netpoll/fallback.rs` for what that means in practice.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd",
))]
pub mod netpoll;
#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd",
)))]
#[path = "netpoll/fallback.rs"]
pub mod netpoll;
pub mod network;
pub mod platform;
pub mod process;
pub mod signals;
pub mod terminal;

// --- Stdlib Native Kernels ---
pub mod crypto;
pub mod encoding;
pub mod hash_blocks;
pub mod json;
// `std.compress.zstd` calls libzstd from Pith, and this is what puts it into
// the runtime library.
extern crate zstd_sys as _;

// --- Built-in Test Runner ---
pub mod test_harness;

#[cfg(all(test, loom))]
mod loom_models;

// Companion module aliases kept for clean intra-crate paths.
pub use concurrency::blocking;
pub use host_fs::env_overlay;
pub use network::dns;
pub use process::io as process_io;
pub use strings::substring;

// Crate-root FFI re-exports used by codegen, tests, and fuzz targets.
pub use collections::list::{
    pith_list_slice, pith_list_slice_copy, pith_list_sort, pith_list_sort_copy,
    pith_list_sort_floats_copy, pith_list_sort_strings, pith_list_sort_strings_copy,
    pith_list_sort_uints_copy,
};
pub use concurrency::{
    pith_atomic_int_compare_set, pith_atomic_int_fetch_add, pith_atomic_int_fetch_sub,
    pith_atomic_int_get, pith_atomic_int_new, pith_atomic_int_set, pith_mutex_lock,
    pith_mutex_new, pith_mutex_unlock, pith_semaphore_acquire, pith_semaphore_new,
    pith_semaphore_release, pith_sync_release, pith_sync_retain, pith_waitgroup_add,
    pith_waitgroup_done, pith_waitgroup_new, pith_waitgroup_wait,
};
pub use encoding::*;
pub use hash_blocks::pith_fnv1a;
pub use host_fs::*;
pub use network::*;
pub use perf::*;
pub use platform::*;
pub use process::*;
pub use runtime_core::*;
pub use strings::*;
pub use test_harness::*;

pub(crate) use runtime_core::{
    pith_copy_bytes_to_cstring, pith_cstring_empty, pith_strdup_string,
};
