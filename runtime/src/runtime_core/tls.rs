//! Per-task / per-thread storage for `threadlocal` module globals.

// Thread-local storage for `threadlocal` module globals. Each os thread gets its
// own value per slot; the compiler assigns each threadlocal global a unique i64
// slot and generates a `() -> i64` init thunk that builds the correctly-typed
// initial value. A slot is materialized lazily the first time a thread touches
// it. Each value carries the element tag of its type, so the counts a task's
// or an os thread's values hold are dropped when that task or thread finishes
// (release_finished_tls); the main thread's live for the process.
//
// The compiler numbers the slots densely from zero, so a thread's values live
// in a vector indexed by slot. std.json reads its parser state from
// threadlocals on every byte, and a hash probe per read was a quarter of a
// node-pool parse.
#[derive(Clone, Copy, Default)]
struct TlsSlot {
    value: i64,
    tag: u8,
    init: bool,
}

const _: () = assert!(std::mem::size_of::<TlsSlot>() == 16);

#[derive(Default)]
pub(crate) struct TlsMap {
    values: Vec<TlsSlot>,
    /// the innermost failure-isolation frame of the task that owns the map
    /// (see `failure`), or 0. only a green task's map uses it.
    pub(crate) isolation: usize,
    /// formatted stack trace captured by the most recent trapped
    /// `pith_isolate_call` on this task (empty on normal return).
    pub(crate) last_backtrace: String,
    /// whether this green task was spawned from an isolated context and runs
    /// its body inside a root catch frame (so its own spawns inherit isolation).
    pub(crate) task_isolated: bool,
}

impl TlsMap {
    pub(crate) const fn new() -> Self {
        TlsMap {
            values: Vec::new(),
            isolation: 0,
            last_backtrace: String::new(),
            task_isolated: false,
        }
    }

    #[inline(always)]
    pub(crate) fn get(&self, slot: &i64) -> Option<i64> {
        let entry = self.values.get(*slot as usize)?;
        if entry.init {
            Some(entry.value)
        } else {
            None
        }
    }

    #[cold]
    #[inline(never)]
    fn grow_slots(&mut self, len: usize) {
        self.values.resize(len, TlsSlot::default());
    }

    #[inline]
    pub(crate) fn insert(&mut self, slot: i64, value: i64, tag: i64) {
        if slot < 0 {
            return;
        }
        let i = slot as usize;
        if i >= self.values.len() {
            self.grow_slots(i + 1);
        }
        self.values[i] = TlsSlot {
            value,
            tag: tag.clamp(0, 255) as u8,
            init: true,
        };
    }

    /// Every value, with its tag, leaving the map empty.
    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty() || self.values.iter().all(|s| !s.init)
    }

    pub(crate) fn take_values(&mut self) -> Vec<(i64, u8)> {
        self.isolation = 0;
        self.last_backtrace.clear();
        self.task_isolated = false;
        std::mem::take(&mut self.values)
            .into_iter()
            .filter(|s| s.init)
            .map(|s| (s.value, s.tag))
            .collect()
    }
}

/// Maximum number of re-drain passes when releasing per-task or per-thread
/// `threadlocal` values, so a `Drop` that populates another `threadlocal` slot
/// is cleaned up without risking an infinite loop from a pathological `Drop`.
pub(crate) const MAX_TLS_TEARDOWN_PASSES: usize = 16;

/// Drop the counts a finished task's or thread's threadlocal values held.
/// Each slot release is wrapped in `catch_unwind` so a panicking destructor
/// cannot skip remaining slots or prevent task completion from publishing.
pub(crate) fn release_finished_tls(values: Vec<(i64, u8)>) {
    for (value, tag) in values {
        let tag = crate::collections::list::element_tag_from_code(tag);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: Task/thread is finishing; mark value shared and drop the
            // slot's owned refcount.
            unsafe {
                crate::share::share_value(value, tag);
                crate::collections::list::release_element(tag, value);
            }
        }));
    }
}

/// The os-thread backend's half: a task's thread is about to exit, and its
/// threadlocal map would be dropped with the counts still held. Loops in
/// bounded passes so a `Drop` that re-populates a `threadlocal` slot is also
/// cleaned up.
pub(crate) fn release_thread_tls() {
    for _ in 0..MAX_TLS_TEARDOWN_PASSES {
        let values = take_thread_tls();
        if values.is_empty() {
            break;
        }
        release_finished_tls(values);
    }
    let _ = take_thread_tls();
}

/// the thread-local touch behind its own call, like `tls_globals_get`: no
/// frame that runs pith code may hold the address of `TLS_GLOBALS`
#[inline(never)]
fn take_thread_tls() -> Vec<(i64, u8)> {
    TLS_GLOBALS
        .try_with(|t| t.borrow_mut().take_values())
        .unwrap_or_default()
}

thread_local! {
    static TLS_GLOBALS: std::cell::RefCell<TlsMap> = const { std::cell::RefCell::new(TlsMap::new()) };
}

thread_local! {
    /// The active `TlsMap` on this OS thread right now: the currently running
    /// green task's map (installed by `green::run_task` via `swap_active_tls`),
    /// or this OS thread's `TLS_GLOBALS` map once `thread_tls_install` has
    /// recorded it, or null before first use. A single plain cell so every
    /// `pith_tls_get_or_init*` and `pith_tls_set*` fast path pays one
    /// `%fs:`-relative load with no branch on `CURRENT_TASK` and no `RefCell`
    /// bookkeeping. Read afresh on every access and never kept across pith
    /// code, so a task that resumes on another thread reads that thread's cell.
    static ACTIVE_TLS: std::cell::Cell<*mut TlsMap> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Swap the active `TlsMap` pointer for the calling OS thread, returning the
/// previous pointer. Used by the green scheduler around coroutine `resume`.
#[inline]
pub(crate) fn swap_active_tls(next: *mut TlsMap) -> *mut TlsMap {
    ACTIVE_TLS.with(|c| c.replace(next))
}

/// The map a threadlocal access goes to right now: one `%fs:`-relative load on
/// x86-64 Linux, and a call on other targets, where a frame could keep the address
/// of the cell while its task waits (see the accessor block in
/// `concurrency/green/mod.rs`).
#[cfg_attr(not(pith_direct_tls), inline(never))]
#[cfg_attr(pith_direct_tls, inline(always))]
pub(crate) fn active_tls_map() -> *mut TlsMap {
    ACTIVE_TLS.with(|c| c.get())
}

/// Record this thread's map for `active_tls_map`. The address of
/// `TLS_GLOBALS` is taken here, behind a call the optimizer cannot inline,
/// like the other touches of it.
#[inline(never)]
fn thread_tls_install() {
    let map = TLS_GLOBALS.with(|t| t.as_ptr());
    ACTIVE_TLS.with(|c| c.set(map));
}

/// Under the green backend, the map backing the currently-running task's
/// `threadlocal` globals, or `None` on the os-thread path (and on any green
/// worker moment with no task active). Returning `None` means the caller falls
/// back to the per-OS-thread `TLS_GLOBALS`.
fn green_task_tls() -> Option<*mut TlsMap> {
    crate::concurrency::green::current_task_tls()
}

#[cfg(test)]
pub(crate) fn thread_tls_get_for_tests(slot: i64) -> Option<i64> {
    tls_globals_get(slot)
}

#[cfg(test)]
pub(crate) fn thread_tls_clear_for_tests() {
    let _ = take_thread_tls();
}

/// Read this thread's value for a threadlocal global, initializing it on first
/// access by calling the compiler-generated init thunk. The thunk runs outside
/// the map borrow so it may touch other threadlocal globals without a re-entrant
/// borrow panic.
///
/// # Safety
/// `init_thunk` must be the address of a compiled `extern "C" fn() -> i64`.
#[no_mangle]
pub unsafe extern "C" fn pith_tls_get_or_init(slot: i64, init_thunk: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { pith_tls_get_or_init_tagged(slot, init_thunk, 0) }
}

/// `pith_tls_get_or_init` for a slot whose values carry counts: `tag` is the
/// element tag of the global's type, kept with the value so a finished task's
/// count can be dropped (0 for a plain value).
///
/// # Safety
/// as `pith_tls_get_or_init`.
#[no_mangle]
pub unsafe extern "C" fn pith_tls_get_or_init_tagged(slot: i64, init_thunk: i64, tag: i64) -> i64 {
    // the common read: the slot already holds a value. std.json reads its
    // parser state through here on every byte, so this path is a cell load
    // and a vector index, and everything else is out of line.
    let map = active_tls_map();
    if !map.is_null() {
        // SAFETY: a task's map is owned by the running task and the thread's
        // map by this thread; nothing else holds a borrow of either while
        // pith code runs.
        if let Some(v) = unsafe { (*map).get(&slot) } {
            return v;
        }
    }
    // SAFETY: Preconditions on `init_thunk` forwarded from caller.
    unsafe { tls_get_or_init_slow(slot, init_thunk, tag) }
}

/// The first read of a slot, which runs its initializer, and any read made
/// before this thread's map is recorded.
#[cold]
#[inline(never)]
unsafe fn tls_get_or_init_slow(slot: i64, init_thunk: i64, tag: i64) -> i64 {
    if let Some(map) = green_task_tls() {
        // SAFETY: `map` points into the `Box<TlsMap>` owned by the green task
        // currently running on this worker thread. `green` installs it around
        // `resume` and clears it after, so it is valid for the whole synchronous
        // duration of this pith call, and only this worker thread touches it. we
        // take only short-lived borrows: the read borrow ends before we call the
        // thunk, and the write borrow is created fresh afterward. that mirrors
        // the `TLS_GLOBALS` path: the thunk may itself touch other threadlocal
        // slots on the same map without a live borrow being held across it.
        if let Some(v) = unsafe { (*map).get(&slot) } {
            return v;
        }
        // SAFETY: Caller guarantees `init_thunk` is a compiled `extern "C" fn() -> i64`.
        // panic-guard: calling a compiler-emitted threadlocal initializer thunk.
        let thunk: extern "C" fn() -> i64 = unsafe { std::mem::transmute(init_thunk as usize) };
        let value = thunk();
        // SAFETY: Short-lived write borrow after the thunk returns.
        unsafe { (*map).insert(slot, value, tag) };
        return value;
    }

    if let Some(v) = tls_globals_get(slot) {
        return v;
    }
    // SAFETY: Caller guarantees `init_thunk` is a compiled `extern "C" fn() -> i64`.
    // panic-guard: calling a compiler-emitted threadlocal initializer thunk.
    let thunk: extern "C" fn() -> i64 = unsafe { std::mem::transmute(init_thunk as usize) };
    let value = thunk();
    // another access on this thread during the thunk can't have run (single
    // thread), so a plain insert is correct.
    tls_globals_set(slot, value, tag);
    thread_tls_install();
    value
}

/// the two touches of the per-os-thread map, each behind a call the optimizer
/// cannot inline. a `RefCell<HashMap>` has to be addressed as a value, and
/// inlined into `pith_tls_get_or_init` that address was computed once and
/// kept in a register across the initializer thunk, which is pith code. the branch
/// is only taken off a green task, where the thunk cannot suspend a
/// coroutine, but the rule that no frame spanning pith code holds a
/// thread-local address is kept without exceptions, so that coupling is not
/// load-bearing. see the accessor block in `concurrency/green/mod.rs`.
#[inline(never)]
fn tls_globals_get(slot: i64) -> Option<i64> {
    TLS_GLOBALS.with(|t| t.borrow().get(&slot))
}

#[inline(never)]
fn tls_globals_set(slot: i64, value: i64, tag: i64) {
    TLS_GLOBALS.with(|t| {
        t.borrow_mut().insert(slot, value, tag);
    });
}

/// Set this thread's value for a threadlocal global (a reassignment). The old
/// value's refcount is dropped by the compiler-emitted release before this call,
/// the same as a plain global assignment.
#[no_mangle]
pub unsafe extern "C" fn pith_tls_set(slot: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { pith_tls_set_tagged(slot, value, 0) }
}

/// `pith_tls_set` with the value's element tag (see
/// `pith_tls_get_or_init_tagged`).
///
/// # Safety
/// as `pith_tls_set`.
#[no_mangle]
pub unsafe extern "C" fn pith_tls_set_tagged(slot: i64, value: i64, tag: i64) {
    let map = active_tls_map();
    if !map.is_null() {
        // SAFETY: as in `pith_tls_get_or_init_tagged`: the running task's own
        // map, or this thread's, with no other borrow live.
        unsafe { (*map).insert(slot, value, tag) };
        return;
    }
    tls_globals_set(slot, value, tag);
    thread_tls_install();
}
