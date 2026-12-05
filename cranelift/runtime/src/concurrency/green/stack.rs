//! coroutine stacks, pooled so a spawn rarely maps a new one.

use super::*;

/// the default coroutine stack size. a green task gets 1 MiB, which is
/// generous for typical task bodies and keeps a large fan-out affordable: the
/// size is reserved address space, and only the pages a task touches are
/// faulted in. a deeply recursive task can still overflow it. the guard page
/// below the stack then faults, and `stack_guard` reports a stack overflow in
/// the task. `PITH_GREEN_STACK_KB` changes the size (see `stack_size`).
pub(super) const DEFAULT_STACK_SIZE: usize = 1024 * 1024;

/// the bounds `PITH_GREEN_STACK_KB` is clamped to: 64 KiB, below which the
/// runtime's own frames leave a task little room, and 1 GiB, past which a
/// few thousand tasks exhaust the address space.
const MIN_STACK_KB: usize = 64;
const MAX_STACK_KB: usize = 1024 * 1024;

/// Cached OS page size for green-stack guard-page exclusion during backtrace
/// unwinding. Populated on the non-signal stack-allocation path so signal
/// handlers and backtrace captures only do an atomic load.
static GUARD_PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Page size (in bytes) of the `PROT_NONE` guard page at the bottom of every
/// `corosensei::stack::DefaultStack`. Async-signal-safe.
pub(super) fn guard_page_size() -> usize {
    let cached = GUARD_PAGE_SIZE.load(AtomicOrdering::Acquire);
    if cached != 0 {
        return cached;
    }
    4096
}

/// Initialize `GUARD_PAGE_SIZE` from `sysconf(_SC_PAGESIZE)` on a non-signal
/// path. Called when allocating a green stack so `guard_page_size()` is always
/// accurate (e.g. 16 KiB on macOS arm64) before any green task runs.
pub(super) fn init_guard_page_size() {
    if GUARD_PAGE_SIZE.load(AtomicOrdering::Acquire) != 0 {
        return;
    }
    // SAFETY: plain `sysconf(_SC_PAGESIZE)` query on a non-signal path.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = if raw > 0 { raw as usize } else { 4096 };
    GUARD_PAGE_SIZE.store(page, AtomicOrdering::Release);
}

/// the coroutine stack size for this process: `PITH_GREEN_STACK_KB` in KiB,
/// clamped to the bounds above, or `DEFAULT_STACK_SIZE` when it is unset or
/// not a number. read once, so every stack the pools hold has this size.
pub(super) fn stack_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("PITH_GREEN_STACK_KB")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .map(|kb| kb.clamp(MIN_STACK_KB, MAX_STACK_KB) * 1024)
            .unwrap_or(DEFAULT_STACK_SIZE)
    })
}

/// finished coroutines donate their stacks here and green_spawn reuses them.
/// a fresh stack is an mmap + a guard-page mprotect, and freeing one is an
/// munmap that costs a TLB shootdown across every core. per task, that made
/// spawn dominated by the kernel's address-space bookkeeping (a 20k spawn/join
/// probe spent 22k page faults where go spends 1.7k). reuse skips all of it,
/// and the already-faulted pages come back warm.
///
/// the pool is capped so a burst cannot hoard address space forever: beyond
/// STACK_POOL_MAX a returned stack just drops (one munmap, as before). stacks
/// keep whatever pages the previous task dirtied: same-process memory, and the
/// coroutine's setup overwrites what it uses, so stale bytes are inert.
pub(super) const STACK_POOL_MAX: usize = 256;
pub(super) static STACK_POOL: CacheLine<Mutex<Vec<corosensei::stack::DefaultStack>>> =
    CacheLine(Mutex::new(Vec::new()));
static STACK_POOL_LEN: CacheLine<AtomicUsize> = CacheLine(AtomicUsize::new(0));

/// how many stacks each worker keeps for itself before returning them to the
/// shared `STACK_POOL`. a spawn takes a stack and a finish returns one, so
/// with only the shared pool every spawn and finish on every worker took its
/// lock. when the shared pool drops below `STACK_POOL_LOW_WATER` (e.g. `main`
/// driving a fan-out without a `WorkerCache`), workers donate returned stacks
/// directly to `STACK_POOL` so producers never fall back to `mmap`/`munmap`.
pub(super) const WORKER_STACK_MAX: usize = 16;
pub(super) const WORKER_STACK_MIN: usize = 2;
pub(super) const STACK_POOL_LOW_WATER: usize = 64;
const WORKER_STACK_REFILL: usize = 4;
const OS_STACK_REFILL: usize = 8;
const WORKER_STACK_SPILL: usize = 8;

/// Decide whether a worker keeps a recycled stack locally, donates it directly
/// to `STACK_POOL` (leaving `*stack` as `Some`), or spills a batch to the
/// shared pool. `shared_len` is only queried once the worker's local floor
/// (`WORKER_STACK_MIN`) is met so worker-local spawn/await loops never touch
/// the shared pool's cache line.
pub(super) fn recycle_into_cache(
    cache: &mut WorkerCache,
    stack: &mut Option<corosensei::stack::DefaultStack>,
    shared_len: impl FnOnce() -> usize,
) -> Vec<corosensei::stack::DefaultStack> {
    if cache.stacks.len() < WORKER_STACK_MIN {
        cache.stacks.extend(stack.take());
        return Vec::new();
    }
    if shared_len() < STACK_POOL_LOW_WATER {
        // Donate in pairs once the worker already holds `WORKER_STACK_MIN`,
        // halving `STACK_POOL` lock traffic when workers feed an off-worker
        // spawner (`main`).
        if cache.stacks.len() > WORKER_STACK_MIN {
            let mut donated = Vec::with_capacity(2);
            if let Some(extra) = cache.stacks.pop() {
                donated.push(extra);
            }
            if let Some(cur) = stack.take() {
                donated.push(cur);
            }
            return donated;
        }
        return Vec::new();
    }
    if cache.stacks.len() < WORKER_STACK_MAX {
        cache.stacks.extend(stack.take());
        return Vec::new();
    }
    let split_at = cache.stacks.len().saturating_sub(WORKER_STACK_SPILL);
    let spilled = cache.stacks.split_off(split_at);
    cache.stacks.extend(stack.take());
    spilled
}

/// a pooled stack if one is free (this worker's own first, then a non-worker
/// OS thread's local cache, then the shared pool), otherwise a fresh allocation.
pub(super) fn take_stack() -> corosensei::stack::DefaultStack {
    if let Some(Some(stack)) = with_own_cache(|cache| cache.stacks.pop()) {
        return stack;
    }
    let os_eligible = cache_owner().is_none() && current_worker().is_none();
    if os_eligible {
        if let Some(Some(stack)) =
            crate::runtime_core::pool::with_os_green_cache(|_, stacks| stacks.pop())
        {
            return stack;
        }
    }
    if STACK_POOL_LEN.load(AtomicOrdering::Relaxed) > 0 {
        let mut extra: Vec<corosensei::stack::DefaultStack> = Vec::new();
        let is_worker = cache_owner().is_some();
        let refill = if is_worker {
            WORKER_STACK_REFILL
        } else if os_eligible {
            OS_STACK_REFILL
        } else {
            1
        };
        let taken = {
            let mut pool = crate::sync::lock(&STACK_POOL);
            let first = pool.pop();
            if first.is_some() && refill > 1 {
                let want = (refill - 1).min(pool.len());
                if want > 0 {
                    let split_at = pool.len() - want;
                    extra = pool.split_off(split_at);
                }
            }
            STACK_POOL_LEN.store(pool.len(), AtomicOrdering::Relaxed);
            first
        };
        if !extra.is_empty() {
            if is_worker {
                with_own_cache(|cache| cache.stacks.extend(extra));
            } else if os_eligible {
                crate::runtime_core::pool::with_os_green_cache(|_, stacks| stacks.extend(extra));
            }
        }
        if let Some(stack) = taken {
            return stack;
        }
    }
    init_guard_page_size();
    let size = stack_size();
    match corosensei::stack::DefaultStack::new(size) {
        Ok(stack) => stack,
        Err(err) => {
            runtime_fatal!("could not allocate a {size}-byte green task stack: {err}")
        }
    }
}

/// Return stacks held by an exiting OS thread back to `STACK_POOL`, dropping
/// any excess past `STACK_POOL_MAX` outside the lock.
pub(super) fn return_stacks_to_shared(stacks: &mut Vec<corosensei::stack::DefaultStack>) {
    if stacks.is_empty() {
        return;
    }
    let mut returned = std::mem::take(stacks);
    {
        let mut pool = crate::sync::lock(&STACK_POOL);
        let room = STACK_POOL_MAX.saturating_sub(pool.len());
        if room > 0 {
            let take = room.min(returned.len());
            pool.extend(returned.drain(..take));
            STACK_POOL_LEN.store(pool.len(), AtomicOrdering::Relaxed);
        }
    }
    drop(returned);
}

/// recycle a finished coroutine's stack. `into_stack` requires the coroutine to
/// be complete, which both a clean return and an unwound panic guarantee; the
/// defensive `done()` check drops a hypothetical incomplete coroutine instead
/// of aborting.
pub(super) fn recycle_stack(coro: SendCoroutine) {
    if !coro.0.done() {
        return;
    }
    let mut stack = Some(coro.0.into_stack());
    let mut spilled: Vec<corosensei::stack::DefaultStack> = Vec::new();
    with_own_cache(|cache| {
        spilled = recycle_into_cache(cache, &mut stack, || {
            STACK_POOL_LEN.load(AtomicOrdering::Relaxed)
        });
    });
    return_stacks_to_shared(&mut spilled);
    let Some(stack) = stack else {
        return;
    };
    let excess = {
        let mut pool = crate::sync::lock(&STACK_POOL);
        if pool.len() < STACK_POOL_MAX {
            pool.push(stack);
            STACK_POOL_LEN.store(pool.len(), AtomicOrdering::Relaxed);
            None
        } else {
            Some(stack)
        }
    };
    // Drop excess outside the lock so `munmap` never holds `STACK_POOL`.
    drop(excess);
}

