//! The environment switches the runtime checks on its hot paths, read once
//! before main into a single byte. The count, allocation and release paths
//! load that byte and test bits on it, so with every switch at its default a
//! hooked function pays one relaxed load and a predicted branch, and calls no
//! probe.
//!
//! A clear bit is always the safe default: if the constructor never ran, every
//! count stays atomic and every diagnostic stays off.

use std::sync::atomic::{AtomicU8, Ordering};

/// `PITH_PERF_STATS`: count runtime operations and print them at exit.
pub const PERF_STATS: u8 = 1;
/// `PITH_ALLOC_SITES`: sample where the program allocates.
pub const ALLOC_SITES: u8 = 2;
/// `PITH_CYCLE_GC`: track suspects for the cycle collector.
pub const CYCLE_GC: u8 = 4;
/// Keep a struct only one task can reach on plain counts. On unless
/// `PITH_LOCAL_COUNTS=0`, and off with the cycle collector, which reaches
/// structs through its suspect buffer without a count of its own.
pub const LOCAL_COUNTS: u8 = 8;
/// `PITH_RC_CHECK`: abort when a plain count is updated from a task that did
/// not build the struct. Set only together with `LOCAL_COUNTS`.
pub const RC_CHECK: u8 = 16;
/// Any of the string/map trace debugging switches: `PITH_CSTRING_WATCH`,
/// `PITH_CSTRING_TRACE`, `PITH_CSTRING_NOFREE`, `PITH_SCRUB_LOG`,
/// `PITH_LEAK_SCAN` and `PITH_MAP_TRACE`. Each keeps its own setting; this bit
/// only tells hot paths that one of them needs looking at.
pub const CSTRING_DEBUG: u8 = 32;
/// Alias of `CSTRING_DEBUG` shared by `PITH_MAP_TRACE` so `PITH_RUNTIME_SWITCHES`
/// stays a single byte (`AtomicU8` ABI for generated inline fast paths).
pub const MAP_TRACE: u8 = CSTRING_DEBUG;
/// `PITH_QUARANTINE`: keep freed blocks poisoned and report a use after free
/// (see `quarantine.rs`).
pub const QUARANTINE: u8 = 64;
/// Per-thread struct & closure shell freelists (`runtime_core::pool`).
/// On by default unless `PITH_STRUCT_FREELIST=0` or `PITH_QUARANTINE` is active.
/// Clear (off) is the safe fallback if the pre-main constructor never ran.
pub const STRUCT_POOL: u8 = 128;

/// Bitmask tested by generated code's inline `pith_struct_retain` fast path:
/// the plain non-atomic increment is valid iff `(switches & MASK) == LOCAL_COUNTS`.
pub const STRUCT_RETAIN_FAST_MASK: u8 = LOCAL_COUNTS | PERF_STATS | RC_CHECK | QUARANTINE;

/// Bitmask tested by generated code's inline `pith_struct_release` fast path:
/// the plain non-atomic decrement (`strong > 1`) is valid iff `(switches & MASK) == LOCAL_COUNTS`.
pub const STRUCT_RELEASE_FAST_MASK: u8 =
    LOCAL_COUNTS | PERF_STATS | RC_CHECK | CYCLE_GC | QUARANTINE;

/// The switches that add work to a string allocation, retain or release. With
/// all of them off, those paths call nothing they do not need, and generated
/// code may update a string's count in place.
pub const CSTRING_HOOKS: u8 = PERF_STATS | ALLOC_SITES | CSTRING_DEBUG | QUARANTINE;

/// Process-global settled runtime switch byte, exported so Cranelift inline
/// fast paths can test `LOCAL_COUNTS` and diagnostic hooks with a single byte load.
#[no_mangle]
pub static PITH_RUNTIME_SWITCHES: AtomicU8 = AtomicU8::new(0);

/// Zeroed 192-byte `.rodata` sentinel used by Cranelift inline fast paths as a
/// guaranteed-mapped stand-in address for non-addressable or invalid handles.
/// All magic words are 0 (never matching `LIST_MAGIC`, `BYTES_MAGIC`, or
/// `CSTRING_MAGIC`), and offsets `-32..+160` around `+32` are readable `.rodata`
/// memory (never `.text`, safe under execute-only memory).
#[repr(C, align(64))]
pub struct InvalidHandleSentinel([u64; 24]);

#[no_mangle]
pub static PITH_INVALID_HANDLE_SENTINEL: InvalidHandleSentinel = InvalidHandleSentinel([0; 24]);

// runs before main, the way a C constructor would, so the first allocation
// already sees the settled byte
#[used]
#[cfg_attr(not(target_os = "macos"), link_section = ".init_array")]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
static SETTLE: extern "C" fn() = settle;

extern "C" fn settle() {
    let mut bits = from_env(|name| std::env::var(name).ok());
    if crate::alloc_sites::start() {
        bits |= ALLOC_SITES;
    }
    PITH_RUNTIME_SWITCHES.store(bits, Ordering::Relaxed);
    if bits & LOCAL_COUNTS == 0 {
        crate::threads::assume_company();
    }
    crate::backtrace::settle_from_env();
    crate::cycle::register_main_mutator();
}

/// Every switch but `ALLOC_SITES`, whose census also has to be armed, read
/// through `var`.
fn from_env(var: impl Fn(&str) -> Option<String>) -> u8 {
    let is = |name: &str, values: &[&str]| var(name).is_some_and(|v| values.contains(&v.as_str()));
    let mut bits = 0;
    if is("PITH_PERF_STATS", &["1", "true", "yes"]) {
        bits |= PERF_STATS;
    }
    if is("PITH_CYCLE_GC", &["1", "on", "true"]) {
        bits |= CYCLE_GC;
    } else if !is("PITH_LOCAL_COUNTS", &["0", "off", "false"]) {
        bits |= LOCAL_COUNTS;
        if is("PITH_RC_CHECK", &["1", "on", "true"]) {
            bits |= RC_CHECK;
        }
    }
    let cstring_debug = [
        "PITH_CSTRING_WATCH",
        "PITH_CSTRING_TRACE",
        "PITH_CSTRING_NOFREE",
        "PITH_SCRUB_LOG",
        "PITH_LEAK_SCAN",
        "PITH_MAP_TRACE",
    ];
    if cstring_debug.iter().any(|name| var(name).is_some()) {
        bits |= CSTRING_DEBUG;
    }
    if crate::quarantine::enabled_by(var("PITH_QUARANTINE").as_deref()) {
        bits |= QUARANTINE;
    } else if !is("PITH_STRUCT_FREELIST", &["0", "off", "false"]) {
        bits |= STRUCT_POOL;
    }
    bits
}

/// The settled switches. A function that checks several of them loads this
/// once and tests the bits on the copy.
#[inline(always)]
pub fn get() -> u8 {
    PITH_RUNTIME_SWITCHES.load(Ordering::Relaxed)
}

/// Whether any of the switches in `bits` is on.
#[inline(always)]
pub fn any(bits: u8) -> bool {
    get() & bits != 0
}

/// Turn the cycle collector on or off for a test, with the count mode that
/// goes with it.
#[cfg(test)]
pub(crate) fn set_cycle_gc_for_tests(enabled: bool) {
    let rest = get() & !(CYCLE_GC | LOCAL_COUNTS | RC_CHECK);
    let mode = if enabled { CYCLE_GC } else { LOCAL_COUNTS };
    PITH_RUNTIME_SWITCHES.store(rest | mode, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(vars: &[(&str, &str)]) -> u8 {
        from_env(|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn the_defaults_keep_local_counts_and_struct_pool_and_nothing_else() {
        assert_eq!(bits(&[]), LOCAL_COUNTS | STRUCT_POOL);
    }

    #[test]
    fn the_cycle_collector_turns_local_counts_and_their_check_off() {
        assert_eq!(
            bits(&[("PITH_CYCLE_GC", "1"), ("PITH_RC_CHECK", "1")]),
            CYCLE_GC | STRUCT_POOL
        );
    }

    #[test]
    fn the_check_needs_local_counts() {
        assert_eq!(
            bits(&[("PITH_RC_CHECK", "on")]),
            LOCAL_COUNTS | RC_CHECK | STRUCT_POOL
        );
        assert_eq!(
            bits(&[("PITH_LOCAL_COUNTS", "0"), ("PITH_RC_CHECK", "on")]),
            STRUCT_POOL
        );
    }

    #[test]
    fn any_string_debug_switch_sets_its_bit() {
        assert_eq!(
            bits(&[("PITH_LEAK_SCAN", "")]),
            LOCAL_COUNTS | CSTRING_DEBUG | STRUCT_POOL
        );
        assert_eq!(
            bits(&[("PITH_MAP_TRACE", "1")]),
            LOCAL_COUNTS | MAP_TRACE | STRUCT_POOL
        );
        assert_eq!(
            bits(&[("PITH_PERF_STATS", "yes")]),
            LOCAL_COUNTS | PERF_STATS | STRUCT_POOL
        );
        assert_eq!(
            bits(&[("PITH_PERF_STATS", "0")]),
            LOCAL_COUNTS | STRUCT_POOL
        );
    }

    #[test]
    fn quarantine_takes_its_own_bit_and_disables_struct_pool() {
        assert_eq!(
            bits(&[("PITH_QUARANTINE", "1")]),
            LOCAL_COUNTS | QUARANTINE
        );
        assert_eq!(
            bits(&[("PITH_QUARANTINE", "trace")]),
            LOCAL_COUNTS | QUARANTINE
        );
        assert_eq!(
            bits(&[("PITH_QUARANTINE", "0")]),
            LOCAL_COUNTS | STRUCT_POOL
        );
        assert_eq!(
            bits(&[("PITH_STRUCT_FREELIST", "0")]),
            LOCAL_COUNTS
        );
    }
}
