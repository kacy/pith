//! The counters `PITH_PERF_STATS` turns on, and the report printed at exit.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// count operations by kind: the retains and releases of each counted kind
// the strings do not already cover, the struct releases that took the
// sole-owner path, and weak references. indexed by the RC_* constants.
pub const RC_STRUCT_RETAIN: usize = 0;
pub const RC_STRUCT_RELEASE: usize = 1;
pub const RC_STRUCT_SOLE_RELEASE: usize = 2;
pub const RC_WEAK_RETAIN: usize = 3;
pub const RC_WEAK_RELEASE: usize = 4;
pub const RC_LIST_RETAIN: usize = 5;
pub const RC_LIST_RELEASE: usize = 6;
pub const RC_CLOSURE_RETAIN: usize = 7;
pub const RC_CLOSURE_RELEASE: usize = 8;
pub const RC_BYTES_RETAIN: usize = 9;
pub const RC_BYTES_RELEASE: usize = 10;
const RC_OP_NAMES: [&str; 11] = [
    "struct retain",
    "struct release",
    "struct sole-owner release",
    "weak retain",
    "weak release",
    "list retain",
    "list release",
    "closure retain",
    "closure release",
    "bytes retain",
    "bytes release",
];
pub static PERF_RC_OPS: [AtomicUsize; 11] = [const { AtomicUsize::new(0) }; 11];
// struct allocations by field count, the last bucket holding 16 and up. an
// optional shell has two fields and a result box three, so the small buckets
// say how much of the struct traffic is wrappers rather than user types.
pub static PERF_STRUCT_FIELDS: [AtomicUsize; 17] = [const { AtomicUsize::new(0) }; 17];
pub static PERF_STRING_ALLOCS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_STRING_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CSTRING_ALLOCS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CSTRING_FREES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CSTRING_RETAINS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CSTRING_RETAINS_PUSH: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_CASCADE_RELEASES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CSTRING_RELEASES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_STRUCT_ALLOCS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_STRUCT_FREES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_BYTES_ALLOCS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_BYTES_FREES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_BYTES_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
// Channels created, channels successfully closed, the bytes those channels
// asked the allocator for, and the bodies given back. RETAINED_BYTES counts
// every byte ever requested and only grows; FREED_BYTES counts what
// retirement handed back, so the difference is what the process still holds.
// A retired channel leaves its permanent handle stub behind (see
// `docs/channel_ownership.md`), which is why the two never meet.
pub static PERF_CHANNEL_NEWS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CHANNEL_CLOSES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CHANNEL_RETAINED_BYTES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CHANNEL_FREES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_CHANNEL_FREED_BYTES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_REACTOR_WAITS: AtomicUsize = AtomicUsize::new(0);
// green wakes of parked tasks, by where the waker sat relative to the task's
// worker: the same worker (a userspace handoff), a different worker (a
// cross-thread enqueue and, if that worker is parked, a futex), or no worker
// at all (main or a blocking-pool thread). MIGRATIONS counts the cross-worker
// wakes that moved the task to the waker's worker (on unless
// `PITH_GREEN_MIGRATE=0`).
pub static PERF_GREEN_WAKES_SAME: AtomicUsize = AtomicUsize::new(0);
pub static PERF_GREEN_WAKES_CROSS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_GREEN_WAKES_REACTOR: AtomicUsize = AtomicUsize::new(0);
pub static PERF_GREEN_MIGRATIONS: AtomicUsize = AtomicUsize::new(0);
// preemption safe-points. CHECKS counts the safe-points that took the slow path
// (the monitor had set the request flag, so the task called into the runtime to
// find out whether it was the one overrunning), and PREEMPTIONS the calls that
// ended in a park. the gap between them is the cost of the flag being global:
// one task overrunning wakes every running task at its next back-edge.
pub static PERF_GREEN_PREEMPT_CHECKS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_GREEN_PREEMPTIONS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_NEWS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_FREES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_PUSHES: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_GETS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_GET_VALUE_CALLS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_GET_BYTES_CALLS: AtomicUsize = AtomicUsize::new(0);
pub static PERF_LIST_SETS: AtomicUsize = AtomicUsize::new(0);

static PERF_STATS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Whether `PITH_PERF_STATS` asked for the counters.
#[inline(always)]
pub fn perf_stats_enabled() -> bool {
    crate::switches::any(crate::switches::PERF_STATS)
}

/// Count one operation of the kind `op` names (an RC_* constant).
#[inline(always)]
pub fn perf_rc_op(op: usize) {
    count_rc_op(crate::switches::get(), op);
}

/// `perf_rc_op` for a caller that already holds a copy of the switches.
#[inline(always)]
pub fn count_rc_op(switches: u8, op: usize) {
    if switches & crate::switches::PERF_STATS != 0 {
        perf_record1(&PERF_RC_OPS[op], 1);
    }
}

#[inline(always)]
pub fn perf_count(counter: &AtomicUsize, delta: usize) {
    if perf_stats_enabled() {
        counter.fetch_add(delta, Ordering::Relaxed);
    }
}

/// Record one, two, or three counters off the hot path.
///
/// These are `#[cold]` and never inlined on purpose. Folding the counter
/// updates into the caller costs far more than the updates themselves: the
/// address materialisation and the atomic add need callee-saved registers, so
/// every hooked entry point, including ones that are otherwise leaf
/// functions, was pushing registers and building a stack frame on every
/// call, whether or not stats were on. Behind a call, the caller keeps its frameless fast
/// path and pays only the enabled-check.
#[cold]
#[inline(never)]
pub fn perf_record1(a: &AtomicUsize, da: usize) {
    ensure_perf_report_registered();
    a.fetch_add(da, Ordering::Relaxed);
}

#[cold]
#[inline(never)]
pub fn perf_record2(a: &AtomicUsize, da: usize, b: &AtomicUsize, db: usize) {
    ensure_perf_report_registered();
    a.fetch_add(da, Ordering::Relaxed);
    b.fetch_add(db, Ordering::Relaxed);
}

#[cold]
#[inline(never)]
pub fn perf_record3(
    a: &AtomicUsize,
    da: usize,
    b: &AtomicUsize,
    db: usize,
    c: &AtomicUsize,
    dc: usize,
) {
    ensure_perf_report_registered();
    a.fetch_add(da, Ordering::Relaxed);
    b.fetch_add(db, Ordering::Relaxed);
    c.fetch_add(dc, Ordering::Relaxed);
}

/// Record one group of perf counters, but only when `PITH_PERF_STATS` asked
/// for them.
///
/// The runtime's counter hooks sit on its hottest entry points, and each one
/// used to pay for its own `perf_stats_enabled()` load: the registration hook
/// plus one per counter, none of which LLVM can merge because they read a
/// relaxed atomic. Grouping them behind a single check leaves the disabled
/// path (every run that is not explicitly profiling) costing one relaxed
/// load and a perfectly predicted branch for the whole group. That matters
/// because of the volumes involved: type-checking the self-hosted compiler
/// indexes lists over 185 million times in about a second, so a couple of
/// redundant loads per index is a measurable slice of the run.
#[macro_export]
macro_rules! perf_stats {
    ($a:ident += $da:expr $(,)?) => {
        if $crate::perf_stats_enabled() {
            $crate::perf_record1(&$crate::$a, $da);
        }
    };
    ($a:ident += $da:expr, $b:ident += $db:expr $(,)?) => {
        if $crate::perf_stats_enabled() {
            $crate::perf_record2(&$crate::$a, $da, &$crate::$b, $db);
        }
    };
    ($a:ident += $da:expr, $b:ident += $db:expr, $c:ident += $dc:expr $(,)?) => {
        if $crate::perf_stats_enabled() {
            $crate::perf_record3(&$crate::$a, $da, &$crate::$b, $db, &$crate::$c, $dc);
        }
    };
}

extern "C" fn pith_perf_dump_stats_at_exit() {
    crate::runtime_core::report_leaked_cstrings();
    dump_perf_stats();
}

/// Arrange for the report to print at exit, on the first counter recorded.
#[cold]
fn ensure_perf_report_registered() {
    if PERF_STATS_REGISTERED.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: `pith_perf_dump_stats_at_exit` is a valid `extern "C" fn()` registered once at exit.
    unsafe {
        libc::atexit(pith_perf_dump_stats_at_exit);
    }
}

pub fn dump_perf_stats() {
    if !perf_stats_enabled() {
        return;
    }
    eprintln!("pith perf stats");
    let ops: Vec<String> = RC_OP_NAMES
        .iter()
        .zip(PERF_RC_OPS.iter())
        .map(|(name, count)| (name, count.load(Ordering::Relaxed)))
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| format!("{name}={count}"))
        .collect();
    eprintln!("  rc ops: {}", ops.join(" "));
    eprintln!(
        "  cstrings: alloc={} free={} live={} retain={} release={}",
        PERF_CSTRING_ALLOCS.load(Ordering::Relaxed),
        PERF_CSTRING_FREES.load(Ordering::Relaxed),
        PERF_CSTRING_ALLOCS.load(Ordering::Relaxed) as i64
            - PERF_CSTRING_FREES.load(Ordering::Relaxed) as i64,
        PERF_CSTRING_RETAINS.load(Ordering::Relaxed),
        PERF_CSTRING_RELEASES.load(Ordering::Relaxed),
    );
    eprintln!(
        "  cstring retains from container pushes: {} cascade releases: {}",
        PERF_CSTRING_RETAINS_PUSH.load(Ordering::Relaxed),
        PERF_LIST_CASCADE_RELEASES.load(Ordering::Relaxed),
    );
    eprintln!(
        "  string allocs: {} bytes={}",
        PERF_STRING_ALLOCS.load(Ordering::Relaxed),
        PERF_STRING_ALLOC_BYTES.load(Ordering::Relaxed)
    );
    eprintln!(
        "  structs: alloc={} free={}",
        PERF_STRUCT_ALLOCS.load(Ordering::Relaxed),
        PERF_STRUCT_FREES.load(Ordering::Relaxed),
    );
    let fields: Vec<String> = PERF_STRUCT_FIELDS
        .iter()
        .enumerate()
        .map(|(n, count)| (n, count.load(Ordering::Relaxed)))
        .filter(|(_, count)| *count > 0)
        .map(|(n, count)| if n == 16 { format!("16+={count}") } else { format!("{n}={count}") })
        .collect();
    eprintln!("  struct allocs by field count: {}", fields.join(" "));
    eprintln!(
        "  bytes allocs: {} frees={} bytes={}",
        PERF_BYTES_ALLOCS.load(Ordering::Relaxed),
        PERF_BYTES_FREES.load(Ordering::Relaxed),
        PERF_BYTES_ALLOC_BYTES.load(Ordering::Relaxed)
    );
    eprintln!(
        "  channels: new={} closed={} freed={} retained_bytes={} freed_bytes={}",
        PERF_CHANNEL_NEWS.load(Ordering::Relaxed),
        PERF_CHANNEL_CLOSES.load(Ordering::Relaxed),
        PERF_CHANNEL_FREES.load(Ordering::Relaxed),
        PERF_CHANNEL_RETAINED_BYTES.load(Ordering::Relaxed),
        PERF_CHANNEL_FREED_BYTES.load(Ordering::Relaxed),
    );
    eprintln!(
        "  reactor: waits={}",
        PERF_REACTOR_WAITS.load(Ordering::Relaxed)
    );
    eprintln!(
        "  green wakes: same_worker={} cross_worker={} reactor={} migrated={}",
        PERF_GREEN_WAKES_SAME.load(Ordering::Relaxed),
        PERF_GREEN_WAKES_CROSS.load(Ordering::Relaxed),
        PERF_GREEN_WAKES_REACTOR.load(Ordering::Relaxed),
        PERF_GREEN_MIGRATIONS.load(Ordering::Relaxed)
    );
    eprintln!(
        "  green preemption: safepoint_slow_path={} preempted={}",
        PERF_GREEN_PREEMPT_CHECKS.load(Ordering::Relaxed),
        PERF_GREEN_PREEMPTIONS.load(Ordering::Relaxed)
    );
    eprintln!(
        "  lists: new={} free={} live={}",
        PERF_LIST_NEWS.load(Ordering::Relaxed),
        PERF_LIST_FREES.load(Ordering::Relaxed),
        PERF_LIST_NEWS.load(Ordering::Relaxed) as i64
            - PERF_LIST_FREES.load(Ordering::Relaxed) as i64,
    );
    eprintln!(
        "  list ops: push={} get={} get_value={} get_bytes={} set={}",
        PERF_LIST_PUSHES.load(Ordering::Relaxed),
        PERF_LIST_GETS.load(Ordering::Relaxed),
        PERF_LIST_GET_VALUE_CALLS.load(Ordering::Relaxed),
        PERF_LIST_GET_BYTES_CALLS.load(Ordering::Relaxed),
        PERF_LIST_SETS.load(Ordering::Relaxed)
    );
}

/// Number of `i64` slots populated by [`pith_runtime_memory_counters`].
pub const RUNTIME_MEMORY_COUNTER_SLOTS: usize = 17;

#[inline(always)]
fn clamp_u64_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

#[inline(always)]
fn clamp_usize_i64(value: usize) -> i64 {
    clamp_u64_i64(value as u64)
}

/// Snapshot runtime memory and cycle-GC counters into `out[..len]` using
/// relaxed atomic loads only (never acquires any mutex).
///
/// Slot layout:
/// - `[0]`  `perf_stats_enabled` (0 or 1)
/// - `[1]`  `cycle_gc_enabled` (0 or 1)
/// - `[2]`  `struct_allocs`, `[3]` `struct_frees`
/// - `[4]`  `cstring_allocs`, `[5]` `cstring_frees`
/// - `[6]`  `list_allocs`, `[7]` `list_frees`
/// - `[8]`  `bytes_allocs`, `[9]` `bytes_frees`, `[10]` `bytes_allocated`
/// - `[11]` `channel_allocs`, `[12]` `channel_frees`
/// - `[13]` `cycle_collections`, `[14]` `cycle_whites_freed`
/// - `[15]` `cycle_suspects_buffered`, `[16]` `cycle_suspects_overflowed`
///
/// Returns the number of slots written, or `0` when `out` is null or `len <= 0`.
///
/// # Safety
/// When `out` is non-null and `len > 0`, `out` must be valid for writes of at
/// least `min(len, 17)` `i64` elements.
#[no_mangle]
pub unsafe extern "C" fn pith_runtime_memory_counters(out: *mut i64, len: i64) -> i64 {
    if out.is_null() || len <= 0 {
        return 0;
    }
    let values: [i64; RUNTIME_MEMORY_COUNTER_SLOTS] = [
        i64::from(perf_stats_enabled()),
        i64::from(crate::cycle::cycle_gc_enabled()),
        clamp_usize_i64(PERF_STRUCT_ALLOCS.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_STRUCT_FREES.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_CSTRING_ALLOCS.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_CSTRING_FREES.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_LIST_NEWS.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_LIST_FREES.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_BYTES_ALLOCS.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_BYTES_FREES.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_BYTES_ALLOC_BYTES.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_CHANNEL_NEWS.load(Ordering::Relaxed)),
        clamp_usize_i64(PERF_CHANNEL_FREES.load(Ordering::Relaxed)),
        clamp_u64_i64(crate::cycle::CYCLE_COLLECTIONS.load(Ordering::Relaxed)),
        clamp_u64_i64(crate::cycle::CYCLE_WHITES_FREED.load(Ordering::Relaxed)),
        clamp_u64_i64(crate::cycle::CYCLE_SUSPECTS_BUFFERED.load(Ordering::Relaxed)),
        clamp_u64_i64(crate::cycle::CYCLE_SUSPECTS_OVERFLOWED.load(Ordering::Relaxed)),
    ];
    let count = (len as usize).min(values.len());
    for (idx, &val) in values.iter().take(count).enumerate() {
        // SAFETY: Caller guarantees `out` is writable for `count` `i64` elements.
        unsafe {
            std::ptr::write_unaligned(out.add(idx), val);
        }
    }
    count as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SwitchRestore {
        saved: u8,
    }

    impl Drop for SwitchRestore {
        fn drop(&mut self) {
            crate::switches::PITH_RUNTIME_SWITCHES.store(self.saved, Ordering::Relaxed);
        }
    }

    #[test]
    fn runtime_memory_counters_bounds_checks_null_and_lengths() {
        let mut buf = [-1i64; 20];
        // SAFETY: Testing null/non-positive lengths and valid stack buffer writes.
        unsafe {
            assert_eq!(pith_runtime_memory_counters(std::ptr::null_mut(), 17), 0);
            assert_eq!(pith_runtime_memory_counters(buf.as_mut_ptr(), 0), 0);
            assert_eq!(pith_runtime_memory_counters(buf.as_mut_ptr(), -4), 0);
            assert_eq!(buf[0], -1);

            assert_eq!(pith_runtime_memory_counters(buf.as_mut_ptr(), 5), 5);
            assert!(buf[0] == 0 || buf[0] == 1);
            assert!(buf[1] == 0 || buf[1] == 1);
            assert_eq!(buf[5], -1);

            assert_eq!(pith_runtime_memory_counters(buf.as_mut_ptr(), 20), 17);
            assert_eq!(buf[17], -1);
            assert_eq!(buf[18], -1);
            assert_eq!(buf[19], -1);
        }
    }

    #[test]
    fn runtime_memory_counters_clamps_u64_to_i64_max() {
        assert_eq!(clamp_u64_i64(0), 0);
        assert_eq!(clamp_u64_i64(42), 42);
        assert_eq!(clamp_u64_i64(i64::MAX as u64), i64::MAX);
        assert_eq!(clamp_u64_i64(u64::MAX), i64::MAX);
    }

    #[test]
    fn runtime_memory_counters_snapshots_flags_and_counter_deltas() {
        let _lock = crate::sync::lock(&crate::cycle::CYCLE_TEST_LOCK);
        let saved = crate::switches::PITH_RUNTIME_SWITCHES.load(Ordering::Relaxed);
        let _restore = SwitchRestore { saved };

        crate::switches::PITH_RUNTIME_SWITCHES.store(
            saved | crate::switches::PERF_STATS,
            Ordering::Relaxed,
        );
        crate::cycle::force_enabled_for_tests(true);

        let mut before = [0i64; RUNTIME_MEMORY_COUNTER_SLOTS];
        // SAFETY: `before` holds `RUNTIME_MEMORY_COUNTER_SLOTS` writable `i64`s.
        let n_before = unsafe {
            pith_runtime_memory_counters(before.as_mut_ptr(), RUNTIME_MEMORY_COUNTER_SLOTS as i64)
        };
        assert_eq!(n_before, RUNTIME_MEMORY_COUNTER_SLOTS as i64);
        assert_eq!(before[0], 1);
        assert_eq!(before[1], 1);

        PERF_STRUCT_ALLOCS.fetch_add(11, Ordering::Relaxed);
        PERF_STRUCT_FREES.fetch_add(5, Ordering::Relaxed);
        PERF_CSTRING_ALLOCS.fetch_add(13, Ordering::Relaxed);
        PERF_CSTRING_FREES.fetch_add(7, Ordering::Relaxed);
        PERF_LIST_NEWS.fetch_add(3, Ordering::Relaxed);
        PERF_LIST_FREES.fetch_add(2, Ordering::Relaxed);
        PERF_BYTES_ALLOCS.fetch_add(4, Ordering::Relaxed);
        PERF_BYTES_FREES.fetch_add(1, Ordering::Relaxed);
        PERF_BYTES_ALLOC_BYTES.fetch_add(256, Ordering::Relaxed);
        PERF_CHANNEL_NEWS.fetch_add(6, Ordering::Relaxed);
        PERF_CHANNEL_FREES.fetch_add(2, Ordering::Relaxed);
        crate::cycle::CYCLE_COLLECTIONS.fetch_add(1, Ordering::Relaxed);
        crate::cycle::CYCLE_WHITES_FREED.fetch_add(9, Ordering::Relaxed);
        crate::cycle::CYCLE_SUSPECTS_BUFFERED.fetch_add(10, Ordering::Relaxed);
        crate::cycle::CYCLE_SUSPECTS_OVERFLOWED.fetch_add(2, Ordering::Relaxed);

        let mut after = [0i64; RUNTIME_MEMORY_COUNTER_SLOTS];
        // SAFETY: `after` holds `RUNTIME_MEMORY_COUNTER_SLOTS` writable `i64`s.
        let n_after = unsafe {
            pith_runtime_memory_counters(after.as_mut_ptr(), RUNTIME_MEMORY_COUNTER_SLOTS as i64)
        };
        assert_eq!(n_after, RUNTIME_MEMORY_COUNTER_SLOTS as i64);
        assert!(after[2] - before[2] >= 11);
        assert!(after[3] - before[3] >= 5);
        assert!(after[4] - before[4] >= 13);
        assert!(after[5] - before[5] >= 7);
        assert!(after[6] - before[6] >= 3);
        assert!(after[7] - before[7] >= 2);
        assert!(after[8] - before[8] >= 4);
        assert!(after[9] - before[9] >= 1);
        assert!(after[10] - before[10] >= 256);
        assert!(after[11] - before[11] >= 6);
        assert!(after[12] - before[12] >= 2);
        assert!(after[13] - before[13] >= 1);
        assert!(after[14] - before[14] >= 9);
        assert!(after[15] - before[15] >= 10);
        assert!(after[16] - before[16] >= 2);
    }
}
