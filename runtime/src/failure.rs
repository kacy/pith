//! failure isolation: a runtime error inside `isolate_call` fails that call
//! instead of the process.
//!
//! `pith_isolate_call` runs a pith closure behind a catch frame. the frame is
//! a few words on the caller's own stack, linked into a chain whose head
//! belongs to the running task (a field of its threadlocal map) or, off the
//! green scheduler, to the os thread. a runtime error that finds a frame
//! records its message there and jumps back into `isolate_enter`, which
//! restores the callee-saved registers it pushed on the way in and returns to
//! `pith_isolate_call` as if the closure had returned. a runtime error that
//! finds no frame prints its message and exits with status 1, as before.
//!
//! the jump skips every frame between the error and the catch frame without
//! running anything in them. those are compiled pith frames, which have no
//! destructors to run, and the runtime's own error paths, which reach `fail`
//! holding nothing that needs a drop. what the pith frames held is lost: the
//! counts they owned leak, and their `defer` blocks do not run. the one thing
//! the runtime recovers is a `Mutex` the call locked and still holds, which
//! is unlocked, since a lock left held would park every later caller for
//! good. docs/failure_isolation.md has the design and the measurements.
//!
//! a frame lives on the stack of the task that set it, and the jump restores
//! a stack pointer into that same stack, so a task that parked and resumed on
//! another worker inside the call is still caught correctly. the chain head
//! is read through the task's map each time, never cached across pith code.

use crate::concurrency::sync_handle::{BlockCount, SyncHeader};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};

/// Number of simultaneously held mutexes stored inline inside a catch `Frame`
/// without heap allocation.
const INLINE_LOCKS: usize = 4;

/// Number of registered cleanup hooks stored inline inside a catch `Frame`
/// without heap allocation (covers typical request handlers holding 1-2 DB pins).
const INLINE_CLEANUPS: usize = 2;

/// Global monotonic token generator for registered isolation cleanup hooks.
/// Starts at 1 so token 0 always represents "no cleanup registered".
static NEXT_CLEANUP_TOKEN: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_cleanup_token() -> i64 {
    loop {
        let raw = NEXT_CLEANUP_TOKEN.fetch_add(1, Ordering::Relaxed);
        // Mask off the sign bit so tokens are always positive i64s; skip 0 on wrap.
        let token = (raw & 0x7fff_ffff_ffff_ffff) as i64;
        if token != 0 {
            return token;
        }
    }
}

/// Captured runtime error from a trapped isolated call or child task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskTrap {
    pub(crate) message: String,
    pub(crate) backtrace: String,
}

/// Log a trapped detached or unawaited isolated child task to stderr once.
#[cold]
#[inline(never)]
pub(crate) fn log_detached_task_trap(trap: &TaskTrap) {
    eprintln!("pith runtime error in detached task: {}", trap.message);
    if !trap.backtrace.is_empty() {
        eprintln!("{}", trap.backtrace);
    }
}

#[derive(Clone, Copy)]
struct CleanupEntry {
    token: i64,
    closure: i64,
}

impl CleanupEntry {
    const EMPTY: Self = Self {
        token: 0,
        closure: 0,
    };
}

/// one catch frame. `sp` is the stack pointer `isolate_enter` saved after
/// pushing the callee-saved registers, and `isolate_resume` restores it.
pub(crate) struct Frame {
    sp: usize,
    prev: *mut Frame,
    /// the runtime error that unwound the call, once there is one.
    /// `Cow<'static, str>` allows static trap messages (e.g. from SIGILL)
    /// to unwind without allocating on the heap inside a signal handler.
    message: Option<Cow<'static, str>>,
    /// pre-formatted stack trace propagated from a trapped child task on `await`.
    propagated_backtrace: Option<String>,
    /// the mutexes the call locked and has not unlocked, oldest first:
    /// `inline_locks[0..inline_len]` followed by `overflow_locks[..]`.
    /// Each entry pairs the mutex handle with a retained `BlockCount` taken
    /// directly from its validated `SyncHeader` (avoiding magic re-validation)
    /// so unwinding can safely unlock it even if the failing code dropped its
    /// last language-level reference to the mutex.
    inline_locks: [usize; INLINE_LOCKS],
    inline_counts: [MaybeUninit<BlockCount>; INLINE_LOCKS],
    inline_len: u8,
    overflow_locks: Vec<(usize, BlockCount)>,
    /// registered cleanup hooks (e.g. DB pinned-connection abandoners), oldest first:
    /// `inline_cleanups[0..inline_cleanup_len]` followed by `overflow_cleanups[..]`.
    inline_cleanups: [CleanupEntry; INLINE_CLEANUPS],
    inline_cleanup_len: u8,
    overflow_cleanups: Vec<CleanupEntry>,
    /// raw captured stack trace written on unwind with zero heap allocations
    /// (safe inside `SIGILL`), symbolized after `isolate_resume` returns.
    trace: MaybeUninit<crate::backtrace::CapturedTrace>,
    has_trace: bool,
    /// true for the inner guard frame used while running a cleanup callback,
    /// preventing recursive cleanup registration.
    is_cleanup_guard: bool,
}

impl Frame {
    #[inline]
    fn new(prev: *mut Frame, is_cleanup_guard: bool) -> Self {
        Self {
            sp: 0,
            prev,
            message: None,
            propagated_backtrace: None,
            inline_locks: [0; INLINE_LOCKS],
            inline_counts: [const { MaybeUninit::uninit() }; INLINE_LOCKS],
            inline_len: 0,
            overflow_locks: Vec::new(),
            inline_cleanups: [CleanupEntry::EMPTY; INLINE_CLEANUPS],
            inline_cleanup_len: 0,
            overflow_cleanups: Vec::new(),
            trace: MaybeUninit::uninit(),
            has_trace: false,
            is_cleanup_guard,
        }
    }

    #[inline]
    fn has_locks(&self) -> bool {
        self.inline_len != 0 || !self.overflow_locks.is_empty()
    }

    #[inline]
    fn push_lock(&mut self, handle: usize, count: BlockCount) {
        let len = self.inline_len as usize;
        // Keep chronological oldest-first order: only append inline while
        // `overflow_locks` is empty and inline capacity remains.
        if self.overflow_locks.is_empty() && len < INLINE_LOCKS {
            self.inline_locks[len] = handle;
            self.inline_counts[len].write(count);
            self.inline_len = (len + 1) as u8;
        } else {
            self.overflow_locks.push((handle, count));
        }
    }

    #[inline]
    fn pop_lock(&mut self, handle: usize) -> Option<BlockCount> {
        if !self.overflow_locks.is_empty() {
            if let Some(&(last_h, _)) = self.overflow_locks.last() {
                if last_h == handle {
                    return self.overflow_locks.pop().map(|(_, c)| c);
                }
            }
            if let Some(i) = self.overflow_locks.iter().rposition(|&(h, _)| h == handle) {
                return Some(self.overflow_locks.remove(i).1);
            }
        }
        let len = self.inline_len as usize;
        if len == 0 {
            return None;
        }
        let last = len - 1;
        // Fast LIFO pop (the common case for scoped `locked mu:` blocks).
        if self.inline_locks[last] == handle {
            self.inline_len = last as u8;
            // SAFETY: `inline_counts[last]` was initialized by `push_lock`.
            return Some(unsafe { self.inline_counts[last].assume_init_read() });
        }
        for i in (0..last).rev() {
            if self.inline_locks[i] == handle {
                // SAFETY: `inline_counts[i..len]` are all initialized.
                let count = unsafe { self.inline_counts[i].assume_init_read() };
                for j in i..last {
                    self.inline_locks[j] = self.inline_locks[j + 1];
                    // SAFETY: shifting initialized `BlockCount` left into vacated slot.
                    let moved = unsafe { self.inline_counts[j + 1].assume_init_read() };
                    self.inline_counts[j].write(moved);
                }
                self.inline_len = last as u8;
                return Some(count);
            }
        }
        None
    }

    /// Move all remaining locks (and their retained `BlockCount`s) oldest-first
    /// into `target`.
    fn transfer_locks_to(&mut self, target: &mut Frame) {
        let len = self.inline_len as usize;
        self.inline_len = 0;
        for i in 0..len {
            let handle = self.inline_locks[i];
            // SAFETY: `inline_counts[0..len]` were initialized by `push_lock`.
            let count = unsafe { self.inline_counts[i].assume_init_read() };
            target.push_lock(handle, count);
        }
        for (handle, count) in self.overflow_locks.drain(..) {
            target.push_lock(handle, count);
        }
    }

    /// Release all retained `BlockCount`s without unlocking the mutexes (normal
    /// return from the outermost catch frame while still holding locks).
    fn release_locks(&mut self) {
        let len = self.inline_len as usize;
        self.inline_len = 0;
        for i in 0..len {
            // SAFETY: `inline_counts[0..len]` were initialized by `push_lock`.
            unsafe { self.inline_counts[i].assume_init_drop() };
        }
        self.overflow_locks.clear();
    }

    /// Unlock every recorded mutex in reverse acquisition order and then drop
    /// its retained `BlockCount`.
    fn unlock_all_reverse(&mut self) {
        while let Some((handle, count)) = self.overflow_locks.pop() {
            // SAFETY: `count` holds a retained refcount keeping the mutex alive.
            unsafe {
                crate::concurrency::mutex::unlock_raw(
                    handle as *const crate::concurrency::mutex::PithMutexHandle,
                );
            }
            drop(count);
        }
        while self.inline_len > 0 {
            let idx = (self.inline_len - 1) as usize;
            self.inline_len = idx as u8;
            let handle = self.inline_locks[idx];
            // SAFETY: `inline_counts[idx]` was initialized by `push_lock`.
            let count = unsafe { self.inline_counts[idx].assume_init_read() };
            // SAFETY: `count` holds a retained refcount keeping the mutex alive.
            unsafe {
                crate::concurrency::mutex::unlock_raw(
                    handle as *const crate::concurrency::mutex::PithMutexHandle,
                );
            }
            drop(count);
        }
    }

    #[inline]
    fn has_cleanups(&self) -> bool {
        self.inline_cleanup_len != 0 || !self.overflow_cleanups.is_empty()
    }

    #[inline]
    fn push_cleanup(&mut self, entry: CleanupEntry) {
        let len = self.inline_cleanup_len as usize;
        // Keep chronological oldest-first order so LIFO draining matches registration order.
        if self.overflow_cleanups.is_empty() && len < INLINE_CLEANUPS {
            self.inline_cleanups[len] = entry;
            self.inline_cleanup_len = (len + 1) as u8;
        } else {
            self.overflow_cleanups.push(entry);
        }
    }

    #[inline]
    fn pop_cleanup(&mut self, token: i64) -> Option<CleanupEntry> {
        if !self.overflow_cleanups.is_empty() {
            if let Some(last) = self.overflow_cleanups.last() {
                if last.token == token {
                    return self.overflow_cleanups.pop();
                }
            }
            if let Some(i) = self
                .overflow_cleanups
                .iter()
                .rposition(|e| e.token == token)
            {
                return Some(self.overflow_cleanups.remove(i));
            }
        }
        let len = self.inline_cleanup_len as usize;
        if len == 0 {
            return None;
        }
        let last = len - 1;
        if self.inline_cleanups[last].token == token {
            self.inline_cleanup_len = last as u8;
            let entry = self.inline_cleanups[last];
            self.inline_cleanups[last] = CleanupEntry::EMPTY;
            return Some(entry);
        }
        for i in (0..last).rev() {
            if self.inline_cleanups[i].token == token {
                let entry = self.inline_cleanups[i];
                for j in i..last {
                    self.inline_cleanups[j] = self.inline_cleanups[j + 1];
                }
                self.inline_cleanups[last] = CleanupEntry::EMPTY;
                self.inline_cleanup_len = last as u8;
                return Some(entry);
            }
        }
        None
    }

    /// Move all remaining cleanup entries oldest-first into `target`.
    fn transfer_cleanups_to(&mut self, target: &mut Frame) {
        let len = self.inline_cleanup_len as usize;
        self.inline_cleanup_len = 0;
        for i in 0..len {
            let entry = self.inline_cleanups[i];
            self.inline_cleanups[i] = CleanupEntry::EMPTY;
            target.push_cleanup(entry);
        }
        for entry in self.overflow_cleanups.drain(..) {
            target.push_cleanup(entry);
        }
    }

    /// Release all retained cleanup closures without invoking them (normal return
    /// from the outermost catch frame, or panic drop of a `Frame`).
    fn release_cleanups(&mut self) {
        while let Some(entry) = self.overflow_cleanups.pop() {
            release_cleanup_entry(entry);
        }
        while self.inline_cleanup_len > 0 {
            let idx = (self.inline_cleanup_len - 1) as usize;
            self.inline_cleanup_len = idx as u8;
            let entry = self.inline_cleanups[idx];
            self.inline_cleanups[idx] = CleanupEntry::EMPTY;
            release_cleanup_entry(entry);
        }
    }

    /// Invoke every registered cleanup hook in LIFO order (inside a cleanup-guard
    /// frame so a trapping cleanup cannot abort remaining cleanups or recurse),
    /// releasing retained closure handles after each invocation.
    fn run_cleanups_reverse(&mut self) {
        while let Some(entry) = self.overflow_cleanups.pop() {
            invoke_cleanup_entry_guarded(entry);
        }
        while self.inline_cleanup_len > 0 {
            let idx = (self.inline_cleanup_len - 1) as usize;
            self.inline_cleanup_len = idx as u8;
            let entry = self.inline_cleanups[idx];
            self.inline_cleanups[idx] = CleanupEntry::EMPTY;
            invoke_cleanup_entry_guarded(entry);
        }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.release_locks();
        self.release_cleanups();
    }
}

fn release_cleanup_entry(entry: CleanupEntry) {
    if entry.closure != 0 {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `Frame` retained one reference to `entry.closure` on push.
            unsafe { crate::runtime_core::release_closure(entry.closure) };
        }));
    }
}

#[cold]
#[inline(never)]
fn invoke_cleanup_entry_guarded(entry: CleanupEntry) {
    if entry.closure == 0 {
        return;
    }
    // Detach any enclosing catch frames while running a cleanup callback so a
    // trap inside cleanup can never unwind into an outer handler frame.
    let saved = take_frames();
    struct RestoreFrames(*mut Frame);
    impl Drop for RestoreFrames {
        fn drop(&mut self) {
            set_head(self.0);
        }
    }
    let _restore = RestoreFrames(saved);
    // SAFETY: `Frame` retained one reference keeping `entry.closure` alive.
    let func = unsafe { crate::pith_closure_get_fn(entry.closure) };
    if func != 0 {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `func` came from validated `entry.closure`, retained by this entry.
            unsafe { run_isolated_raw(func, entry.closure, true) }
        }));
        if let Ok(Err(trap)) = res {
            eprintln!("pith runtime error in isolation cleanup: {}", trap.message);
        }
    }
    release_cleanup_entry(entry);
}

thread_local! {
    /// the chain head of an os thread: the main thread, and every thread of
    /// the os-thread backend. a green task keeps its head in its own map.
    static THREAD_FRAME: Cell<usize> = const { Cell::new(0) };

    /// formatted backtrace of the most recent trapped `pith_isolate_call` on
    /// an OS thread (a green task stores this in `TlsMap::last_backtrace`).
    static THREAD_LAST_BACKTRACE: RefCell<String> = const { RefCell::new(String::new()) };
}

/// the innermost catch frame of the running task or thread, or null.
#[inline]
pub(crate) fn head() -> *mut Frame {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: the running task's own map, which only it touches.
        Some(map) => unsafe { (*map).isolation as *mut Frame },
        None => thread_frame() as *mut Frame,
    }
}

/// whether the running task or thread is currently inside an isolation frame
/// or is itself an isolated child task (so tasks it spawns inherit isolation).
#[inline]
pub(crate) fn is_isolated() -> bool {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: the running task's own map, which only it touches.
        Some(map) => unsafe { (*map).isolation != 0 || (*map).task_isolated },
        None => thread_frame() != 0,
    }
}

/// Return `1` when called inside an active `isolate_call` frame or an isolated
/// child task, and `0` otherwise.
#[no_mangle]
pub extern "C" fn pith_is_isolated() -> i64 {
    i64::from(is_isolated())
}

/// the catch frames of the running task or thread, which has none from here on.
pub(crate) fn take_frames() -> *mut Frame {
    let frame = head();
    set_head(std::ptr::null_mut());
    frame
}

#[inline]
pub(crate) fn set_head(frame: *mut Frame) {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: as in `head`.
        Some(map) => unsafe { (*map).isolation = frame as usize },
        None => set_thread_frame(frame as usize),
    }
}

// the touches of `THREAD_FRAME`, each behind a call the optimizer cannot
// inline, so no frame that runs pith code holds the cell's address (see
// tooling/check_tls_barriers.sh).
#[inline(never)]
fn thread_frame() -> usize {
    THREAD_FRAME.with(|c| c.get())
}

#[inline(never)]
fn set_thread_frame(frame: usize) {
    THREAD_FRAME.with(|c| c.set(frame))
}

#[inline(never)]
fn set_thread_last_backtrace(bt: String) {
    THREAD_LAST_BACKTRACE.with(|c| *c.borrow_mut() = bt);
}

#[inline(never)]
fn get_thread_last_backtrace() -> String {
    THREAD_LAST_BACKTRACE.with(|c| c.borrow().clone())
}

#[inline(never)]
fn clear_thread_last_backtrace() {
    THREAD_LAST_BACKTRACE.with(|c| {
        let mut slot = c.borrow_mut();
        if !slot.is_empty() {
            slot.clear();
        }
    });
}

fn set_last_backtrace(bt: String) {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: the running task's own map, which only it touches.
        Some(map) => unsafe { (*map).last_backtrace = bt },
        None => set_thread_last_backtrace(bt),
    }
}

fn clear_last_backtrace() {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: as in `set_last_backtrace`.
        Some(map) => {
            let slot = unsafe { &mut (*map).last_backtrace };
            if !slot.is_empty() {
                slot.clear();
            }
        }
        None => clear_thread_last_backtrace(),
    }
}

/// Return the formatted stack trace captured by the most recent trapped
/// `pith_isolate_call` on the current task or thread, or `""` when the last
/// isolated call succeeded or backtraces are disabled.
#[no_mangle]
pub extern "C" fn pith_last_error_backtrace() -> *mut i8 {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: the running task's own map, which only it touches.
        Some(map) => {
            let bt = unsafe { &(*map).last_backtrace };
            if bt.is_empty() {
                crate::runtime_core::pith_cstring_empty()
            } else {
                crate::runtime_core::pith_strdup_string(bt)
            }
        }
        None => {
            let bt = get_thread_last_backtrace();
            if bt.is_empty() {
                crate::runtime_core::pith_cstring_empty()
            } else {
                crate::runtime_core::pith_strdup_string(&bt)
            }
        }
    }
}

fn format_trapped_backtrace(
    propagated: Option<String>,
    captured_trace: Option<crate::backtrace::CapturedTrace>,
) -> String {
    let local = captured_trace
        .map(|trace| crate::backtrace::format_trace(&trace))
        .unwrap_or_default();
    let local_trimmed = local.trim_end_matches('\n');
    match propagated {
        Some(child) if !child.is_empty() => {
            if let Some(frames) = local_trimmed.strip_prefix("stack trace:\n") {
                if !frames.is_empty() {
                    return format!("{child}\nawaited from:\n{frames}");
                }
            }
            child
        }
        _ => local_trimmed.to_string(),
    }
}

/// Run `func(arg)` behind a fresh catch frame, returning `Ok(result)` on normal
/// return or `Err(TaskTrap)` on a runtime trap.
///
/// # Safety
/// `func` must be a callable `extern "C" fn(i64) -> i64` entry point accepting `arg`.
pub(crate) unsafe fn run_isolated_raw(
    func: i64,
    arg: i64,
    is_cleanup_guard: bool,
) -> Result<i64, TaskTrap> {
    let mut frame = Frame::new(head(), is_cleanup_guard);
    // Restore the previous isolation frame head even if `run` unwinds via a
    // Rust panic, so neither `THREAD_FRAME` nor a recycled green task's
    // `TlsMap::isolation` can ever retain a dangling stack pointer.
    struct HeadGuard {
        prev: *mut Frame,
    }
    impl Drop for HeadGuard {
        fn drop(&mut self) {
            set_head(self.prev);
        }
    }
    // Read `frame.prev` before creating the raw pointer `fp` so no shared
    // reference to `frame` invalidates `fp` under Stacked Borrows.
    // Every access after `fp` goes through `fp`, so the compiler reloads the
    // frame after the call: a failure writes it from another function.
    let head_guard = HeadGuard { prev: frame.prev };
    let fp: *mut Frame = std::ptr::addr_of_mut!(frame);
    set_head(fp);
    // SAFETY: `fp` points to our live stack frame and `func`/`arg` form a valid call.
    let ret = unsafe { run(fp, func, arg) };
    // SAFETY: `fp` points to our stack-local `frame`.
    let prev = unsafe { (*fp).prev };
    drop(head_guard);
    // SAFETY: `fp` is unlinked from the catch chain and uniquely owned by this stack frame.
    let (message, propagated_bt, captured_trace) = unsafe {
        let trace = if (*fp).has_trace {
            Some((*fp).trace.assume_init_read())
        } else {
            None
        };
        (
            (*fp).message.take(),
            (*fp).propagated_backtrace.take(),
            trace,
        )
    };
    match message {
        None => {
            // a call that returned holding a lock or cleanup hook leaves it
            // live, as any function may. an enclosing frame takes the entries
            // over so a failure further out still cleans them up; the outermost
            // frame drops its retained handles without unlocking or invoking.
            // SAFETY: `fp` is uniquely owned; `prev` (if non-null) is live on this stack.
            unsafe {
                if (*fp).has_locks() {
                    if !prev.is_null() {
                        (*fp).transfer_locks_to(&mut *prev);
                    } else {
                        (*fp).release_locks();
                    }
                }
                if (*fp).has_cleanups() {
                    if !prev.is_null() {
                        (*fp).transfer_cleanups_to(&mut *prev);
                    } else {
                        (*fp).release_cleanups();
                    }
                }
            }
            Ok(ret)
        }
        Some(message) => {
            // SAFETY: `fp` is uniquely owned by this stack frame; every recorded
            // lock carries a retained `BlockCount` keeping it alive across unlock,
            // and cleanup hooks run LIFO after mutexes are unlocked.
            unsafe {
                (*fp).unlock_all_reverse();
                (*fp).run_cleanups_reverse();
            }
            let backtrace = format_trapped_backtrace(propagated_bt, captured_trace);
            Err(TaskTrap {
                message: message.into_owned(),
                backtrace,
            })
        }
    }
}

/// Run a Pith task closure `closure_handle` (`fn() -> i64`) behind a fresh catch
/// frame. Used by isolated child tasks on both the green and OS-thread backends.
///
/// # Safety
/// `closure_handle` must be a valid Pith closure handle kept alive for the call.
pub(crate) unsafe fn run_isolated_closure(closure_handle: i64) -> Result<i64, TaskTrap> {
    // SAFETY: Caller guarantees `closure_handle` is a live pith closure handle.
    let func = unsafe { crate::pith_closure_get_fn(closure_handle) };
    if func == 0 {
        return Ok(0);
    }
    // SAFETY: `func` came from validated `closure_handle`, kept alive by caller.
    unsafe { run_isolated_raw(func, closure_handle, false) }
}

/// Run the closure `closure` (a pith `fn() -> Int`) behind a catch frame.
/// Returns the empty string when it returned, or the message of the runtime
/// error that stopped it, as an owned string.
///
/// # Safety
/// `closure` must be a pith closure handle the caller keeps alive for the
/// call.
#[no_mangle]
pub unsafe extern "C" fn pith_isolate_call(closure: i64) -> *mut i8 {
    // SAFETY: Caller guarantees `closure` is a live pith closure handle.
    let func = unsafe { crate::pith_closure_get_fn(closure) };
    if func == 0 {
        return crate::runtime_core::pith_cstring_empty();
    }
    // SAFETY: `func` came from validated `closure`, kept alive by caller.
    match unsafe { run_isolated_raw(func, closure, false) } {
        Ok(_) => {
            clear_last_backtrace();
            crate::runtime_core::pith_cstring_empty()
        }
        Err(trap) => {
            if trap.backtrace.is_empty() {
                clear_last_backtrace();
            } else {
                set_last_backtrace(trap.backtrace);
            }
            crate::runtime_core::pith_strdup_string(&trap.message)
        }
    }
}

/// call `func(closure)` behind the frame `fp`.
#[inline(always)]
unsafe fn run(fp: *mut Frame, func: i64, closure: i64) -> i64 {
    // SAFETY: Caller guarantees `fp` is a live catch frame and `func`/`closure` are callable.
    unsafe { isolate_enter(std::ptr::addr_of_mut!((*fp).sp), func, closure) }
}

/// whether this target has a catch frame. without one, `isolate_enter` is a
/// plain call and every runtime error exits.
const CATCHES: bool = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));

/// Write all bytes to stderr using async-signal-safe `libc::write` (no Rust
/// stdio locks, no heap allocations).
pub(crate) fn write_stderr_raw(bytes: &[u8]) {
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: writing a valid borrowed byte slice to STDERR_FILENO.
        let n = unsafe {
            libc::write(
                libc::STDERR_FILENO,
                bytes[written..].as_ptr() as *const libc::c_void,
                bytes.len() - written,
            )
        };
        if n > 0 {
            written += n as usize;
        } else if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        } else {
            break;
        }
    }
}

/// Stop at a runtime error with a static message without allocating on the heap
/// or taking stdio/atexit locks: safe to call from `overflow_trap::on_sigill`.
#[cold]
#[inline(never)]
pub(crate) fn fail_static(message: &'static str) -> ! {
    fail_static_with_context(message, std::ptr::null())
}

/// Capture the active stack trace for a runtime failure, starting from a
/// signal `ucontext_t` when `ctx` is non-null or `fallback_fp` otherwise.
#[cold]
#[inline(never)]
unsafe fn capture_for_failure(
    ctx: *const libc::c_void,
    fallback_fp: usize,
    stop_sp: usize,
) -> crate::backtrace::CapturedTrace {
    // SAFETY: `ctx` is either null or the kernel `ucontext_t` from `on_sigill`.
    let (initial_pc, initial_fp) = match unsafe { crate::backtrace::extract_ucontext_pc_fp(ctx) } {
        Some((pc, fp)) => (Some(pc), fp),
        None => (None, fallback_fp),
    };
    let bounds = crate::backtrace::active_stack_bounds(ctx.is_null());
    crate::backtrace::capture_frames(initial_pc, initial_fp, bounds, stop_sp)
}

/// Record `message` and an optional captured trace onto `frame`, then jump
/// back to `isolate_enter`.
#[cold]
#[inline(never)]
unsafe fn unwind_to_frame(
    frame: *mut Frame,
    message: Cow<'static, str>,
    ctx: *const libc::c_void,
    fallback_fp: usize,
) -> ! {
    // SAFETY: `frame` belongs to a live `pith_isolate_call` below us on this stack.
    unsafe {
        (*frame).message = Some(message);
        if crate::backtrace::is_enabled() {
            let stop_sp = if crate::backtrace::is_full() {
                0
            } else {
                (*frame).sp
            };
            let trace = capture_for_failure(ctx, fallback_fp, stop_sp);
            (*frame).trace.write(trace);
            (*frame).has_trace = true;
        }
        #[cfg(pith_asan)]
        __asan_handle_no_return();
        isolate_resume((*frame).sp)
    }
}

/// Prepare the innermost active isolation frame for signal-handler recovery
/// (used by `stack_guard::on_fault` to contain stack overflows inside isolated
/// server handlers and isolated child tasks).
///
/// Async-signal-safe: reads only thread-local/task state, writes only a static
/// borrowed message and raw PC trace into `frame`, and performs zero heap
/// allocations. Returns `Some((resume_pc, saved_sp))` when `on_fault` may
/// redirect `ucontext_t` to `isolate_resume(saved_sp)` and return cleanly via
/// `sigreturn`; returns `None` when unisolated or when `saved_sp` is not safely
/// above the overflowed guard region.
///
/// # Safety
/// `ctx` must be null or the kernel `ucontext_t` pointer passed to `on_fault`.
#[cfg(not(any(pith_asan, pith_tsan)))]
#[cold]
#[inline(never)]
pub(crate) unsafe fn try_prepare_signal_recovery(
    message: &'static str,
    ctx: *const libc::c_void,
    bounds: Option<(usize, usize)>,
    min_safe_sp: usize,
) -> Option<(usize, usize)> {
    if !CATCHES {
        return None;
    }
    let frame = head();
    if frame.is_null() {
        return None;
    }
    // SAFETY: `frame` belongs to a live `pith_isolate_call` on the active stack.
    let saved_sp = unsafe { (*frame).sp };
    if saved_sp == 0 || saved_sp < min_safe_sp {
        return None;
    }
    if let Some((low, high)) = bounds {
        if saved_sp < low || saved_sp > high {
            return None;
        }
    }
    // Refuse re-entrant recovery if this frame is already unwinding.
    // SAFETY: `frame` is live and exclusively accessed on the current thread.
    if unsafe { (*frame).message.is_some() } {
        return None;
    }
    // Extract faulting PC/FP once. In compiled Pith binaries, only unwind out
    // of a stack-overflow signal when the faulting instruction is inside a
    // compiled Pith function: a fault inside Rust runtime code or libc (such
    // as `malloc`) could hold an internal mutex or be mid-mutation of heap
    // metadata, so jumping past those frames would risk deadlock or corruption.
    // SAFETY: `ctx` is null or the kernel `ucontext_t` passed to `on_fault`.
    let pc_fp = unsafe { crate::backtrace::extract_ucontext_pc_fp(ctx) };
    #[cfg(not(test))]
    {
        let Some((pc, _)) = pc_fp else {
            return None;
        };
        if !crate::backtrace::is_pith_code_pc(pc) {
            return None;
        }
    }
    // SAFETY: `frame` is live; `Cow::Borrowed` does zero heap allocation.
    unsafe {
        (*frame).message = Some(Cow::Borrowed(message));
        if crate::backtrace::is_enabled() {
            let stop_sp = if crate::backtrace::is_full() {
                0
            } else {
                saved_sp
            };
            let (initial_pc, initial_fp) = match pc_fp {
                Some((pc, fp)) => (Some(pc), fp),
                None => (None, 0),
            };
            crate::backtrace::capture_frames_into(
                &mut (*frame).trace,
                initial_pc,
                initial_fp,
                bounds,
                stop_sp,
            );
            (*frame).has_trace = true;
        }
    }
    Some((isolate_resume as *const () as usize, saved_sp))
}

/// Same as [`fail_static`], accepting an optional signal `ucontext_t` pointer
/// so a `SIGILL` handler unwinds from the faulting instruction and frame.
#[cold]
#[inline(never)]
pub(crate) fn fail_static_with_context(message: &'static str, ctx: *const libc::c_void) -> ! {
    let frame = head();
    let fp = crate::backtrace::current_fp();
    if frame.is_null() || !CATCHES {
        write_stderr_raw(b"pith runtime error: ");
        write_stderr_raw(message.as_bytes());
        write_stderr_raw(b"\n");
        if crate::backtrace::is_enabled() {
            // SAFETY: `ctx` is either null or the kernel `ucontext_t` from `on_sigill`.
            let trace = unsafe { capture_for_failure(ctx, fp, 0) };
            crate::backtrace::write_backtrace_raw(&trace);
        }
        // SAFETY: `_exit` is async-signal-safe and avoids atexit/stdio mutex deadlocks.
        unsafe { libc::_exit(1) };
    }
    // SAFETY: a frame on the chain belongs to a `pith_isolate_call` that is
    // still running below us on this same stack.
    unsafe { unwind_to_frame(frame, Cow::Borrowed(message), ctx, fp) }
}

/// Stop at a runtime error: unwind to the innermost catch frame with
/// `message`, or print it and exit with status 1 when there is none.
///
/// The caller must hold nothing that needs a drop: the jump skips its frame.
#[cold]
#[inline(never)]
pub(crate) fn fail(message: String) -> ! {
    let frame = head();
    let fp = crate::backtrace::current_fp();
    if frame.is_null() || !CATCHES {
        eprintln!("pith runtime error: {message}");
        if crate::backtrace::is_enabled() {
            // SAFETY: null `ctx` captures from `fp`.
            let trace = unsafe { capture_for_failure(std::ptr::null(), fp, 0) };
            crate::backtrace::write_backtrace_raw(&trace);
        }
        // panic-guard: a runtime error outside an isolated call stops the program.
        std::process::exit(1);
    }
    // SAFETY: a frame on the chain belongs to a `pith_isolate_call` that is
    // still running below us on this same stack.
    unsafe { unwind_to_frame(frame, Cow::Owned(message), std::ptr::null(), fp) }
}

/// Re-raise a runtime error captured from a trapped child task on `await`.
/// Preserves the child's error message and formatted stack trace (appending the
/// awaiter's stack trace when backtraces are enabled).
///
/// The caller must hold nothing that needs a drop: the jump skips its frame.
#[cold]
#[inline(never)]
pub(crate) fn fail_propagated(trap: TaskTrap) -> ! {
    let frame = head();
    let fp = crate::backtrace::current_fp();
    if frame.is_null() || !CATCHES {
        eprintln!("pith runtime error: {}", trap.message);
        if !trap.backtrace.is_empty() {
            eprintln!("{}", trap.backtrace);
        } else if crate::backtrace::is_enabled() {
            // SAFETY: null `ctx` captures from `fp`.
            let trace = unsafe { capture_for_failure(std::ptr::null(), fp, 0) };
            crate::backtrace::write_backtrace_raw(&trace);
        }
        // panic-guard: a propagated runtime error outside an isolated call stops the program.
        std::process::exit(1);
    }
    let TaskTrap { message, backtrace } = trap;
    let propagated = if backtrace.is_empty() {
        drop(backtrace);
        None
    } else {
        Some(backtrace)
    };
    // SAFETY: a frame on the chain belongs to a live isolation call below us on this stack.
    unsafe {
        (*frame).propagated_backtrace = propagated;
        unwind_to_frame(frame, Cow::Owned(message), std::ptr::null(), fp)
    }
}

#[cfg(pith_asan)]
extern "C" {
    fn __asan_handle_no_return();
}

#[inline(never)]
unsafe fn note_lock_slow(frame: *mut Frame, header: *const SyncHeader, handle: usize) {
    let count = BlockCount::new(header);
    count.take();
    // SAFETY: Caller guarantees `frame` is the running task's live catch frame.
    unsafe {
        (*frame).push_lock(handle, count);
    }
}

#[inline(never)]
unsafe fn note_unlock_slow(mut frame: *mut Frame, handle: usize) -> Option<BlockCount> {
    while !frame.is_null() {
        // SAFETY: frames on the chain are live, as in `fail`.
        if let Some(count) = unsafe { (*frame).pop_lock(handle) } {
            return Some(count);
        }
        // SAFETY: frames on the chain are live, as in `fail`.
        frame = unsafe { (*frame).prev };
    }
    None
}

/// A mutex the running task just locked. Inside an isolated call it is
/// recorded, so a failure can unlock it.
///
/// # Safety
/// `header` must point to the live `SyncHeader` of the already-validated mutex
/// at `handle`, kept alive for this call.
#[inline(always)]
pub(crate) unsafe fn note_lock(header: *const SyncHeader, handle: usize) {
    let frame = head();
    if !frame.is_null() {
        // SAFETY: the running task's own frame; caller guarantees `header` is live.
        unsafe { note_lock_slow(frame, header, handle) };
    }
}

/// A mutex the running task just unlocked: forget the newest record of it on
/// the chain, if any, returning its retained `BlockCount` so the caller can
/// keep the mutex alive across the unlock store before releasing the count.
#[inline(always)]
pub(crate) fn note_unlock(handle: usize) -> Option<BlockCount> {
    let frame = head();
    if !frame.is_null() {
        // SAFETY: frames on the chain are live, as in `fail`.
        unsafe { note_unlock_slow(frame, handle) }
    } else {
        None
    }
}

#[inline(never)]
unsafe fn push_pith_cleanup_slow(frame: *mut Frame, closure: i64) -> i64 {
    // SAFETY: Caller guarantees `frame` is the running task's live catch frame.
    if unsafe { (*frame).is_cleanup_guard } {
        return 0;
    }
    // SAFETY: Validate the closure before retaining so garbage handles are ignored.
    if unsafe { crate::pith_closure_get_fn(closure) } == 0 {
        return 0;
    }
    // SAFETY: `closure` was just validated as a live Pith closure handle.
    unsafe { crate::pith_closure_retain(closure) };
    let token = next_cleanup_token();
    // SAFETY: `frame` is the running task's own live catch frame.
    unsafe {
        (*frame).push_cleanup(CleanupEntry { token, closure });
    }
    token
}

#[inline(never)]
unsafe fn pop_cleanup_slow(mut frame: *mut Frame, token: i64) {
    while !frame.is_null() {
        // SAFETY: frames on the chain are live, as in `fail`.
        if let Some(entry) = unsafe { (*frame).pop_cleanup(token) } {
            release_cleanup_entry(entry);
            return;
        }
        // SAFETY: frames on the chain are live, as in `fail`.
        frame = unsafe { (*frame).prev };
    }
}

/// Register a Pith `fn()` cleanup closure on the active isolation frame.
/// Returns a positive token to pass to [`pith_isolate_pop_cleanup`] on normal
/// teardown, or `0` when no isolation frame is active (or inside a cleanup guard).
///
/// The frame retains one reference to `closure` while registered and releases
/// it on pop, normal outermost return, or after running it on a trap.
///
/// # Safety
/// `closure` must be a valid Pith `fn()` closure handle (or 0).
#[no_mangle]
pub unsafe extern "C" fn pith_isolate_push_cleanup(closure: i64) -> i64 {
    if closure == 0 {
        return 0;
    }
    let frame = head();
    if frame.is_null() {
        return 0;
    }
    // SAFETY: `frame` is the running task's live catch frame.
    unsafe { push_pith_cleanup_slow(frame, closure) }
}

/// Remove a previously registered cleanup hook from the active isolation frame
/// chain (releasing its retained closure handle if any). No-op when `token == 0`
/// or no matching entry is found.
#[no_mangle]
pub extern "C" fn pith_isolate_pop_cleanup(token: i64) {
    if token == 0 {
        return;
    }
    let frame = head();
    if !frame.is_null() {
        // SAFETY: frames on the chain are live, as in `fail`.
        unsafe { pop_cleanup_slow(frame, token) };
    }
}

// `isolate_enter(sp_slot, func, closure)` pushes the callee-saved registers,
// stores the stack pointer in `*sp_slot` and calls `func(closure)`. it returns
// normally when the call does. `isolate_resume(sp)` is the other way out: it
// sets the stack pointer back to a saved `sp` and runs the same epilogue, so
// `isolate_enter` returns to its caller with every callee-saved register as
// it was on entry, whatever the skipped frames did with them.

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn isolate_enter(sp_slot: *mut usize, func: i64, closure: i64) -> i64 {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // six pushes after the return address: one more word aligns the call
        "sub rsp, 8",
        "mov [rdi], rsp",
        "mov rdi, rdx",
        "call rsi",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn isolate_resume(sp: usize) -> ! {
    core::arch::naked_asm!(
        "mov rsp, rdi",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "xor eax, eax",
        "ret",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn isolate_enter(sp_slot: *mut usize, func: i64, closure: i64) -> i64 {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-160]!",
        "mov x29, sp",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        "stp d8, d9, [sp, #96]",
        "stp d10, d11, [sp, #112]",
        "stp d12, d13, [sp, #128]",
        "stp d14, d15, [sp, #144]",
        "mov x9, sp",
        "str x9, [x0]",
        "mov x0, x2",
        "blr x1",
        "ldp d14, d15, [sp, #144]",
        "ldp d12, d13, [sp, #128]",
        "ldp d10, d11, [sp, #112]",
        "ldp d8, d9, [sp, #96]",
        "ldp x27, x28, [sp, #80]",
        "ldp x25, x26, [sp, #64]",
        "ldp x23, x24, [sp, #48]",
        "ldp x21, x22, [sp, #32]",
        "ldp x19, x20, [sp, #16]",
        "ldp x29, x30, [sp], #160",
        "ret",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn isolate_resume(sp: usize) -> ! {
    core::arch::naked_asm!(
        "mov sp, x0",
        "ldp d14, d15, [sp, #144]",
        "ldp d12, d13, [sp, #128]",
        "ldp d10, d11, [sp, #112]",
        "ldp d8, d9, [sp, #96]",
        "ldp x27, x28, [sp, #80]",
        "ldp x25, x26, [sp, #64]",
        "ldp x23, x24, [sp, #48]",
        "ldp x21, x22, [sp, #32]",
        "ldp x19, x20, [sp, #16]",
        "ldp x29, x30, [sp], #160",
        "mov x0, #0",
        "ret",
    )
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe extern "C" fn isolate_enter(_sp_slot: *mut usize, func: i64, closure: i64) -> i64 {
    // SAFETY: Caller guarantees `func` is a valid closure entry point for the pith closure ABI.
    // panic-guard: calling a compiler-emitted closure body through the pith closure abi.
    let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(func as usize) };
    f(closure)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe extern "C" fn isolate_resume(_sp: usize) -> ! {
    // unreachable: `fail` exits instead on a target without a catch frame.
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn returns(_closure: i64) -> i64 {
        7
    }

    extern "C" fn fails(_closure: i64) -> i64 {
        fail(String::from("boom"))
    }

    extern "C" fn nested(_closure: i64) -> i64 {
        let fp = head();
        assert!(!fp.is_null());
        let mut inner = Frame::new(fp, false);
        let ip: *mut Frame = &mut inner;
        set_head(ip);
        unsafe { run(ip, fails as *const () as usize as i64, 0) };
        set_head(fp);
        assert_eq!(unsafe { (*ip).message.take() }.as_deref(), Some("boom"));
        fail(String::from("outer"))
    }

    fn call(func: extern "C" fn(i64) -> i64) -> Option<String> {
        let mut frame = Frame::new(head(), false);
        let fp: *mut Frame = &mut frame;
        set_head(fp);
        unsafe { run(fp, func as usize as i64, 0) };
        let prev = unsafe { (*fp).prev };
        set_head(prev);
        let msg = unsafe { (*fp).message.take() }.map(Cow::into_owned);
        if msg.is_some() {
            unsafe { (*fp).unlock_all_reverse() };
        } else if !prev.is_null() && unsafe { (*fp).has_locks() } {
            unsafe { (*fp).transfer_locks_to(&mut *prev) };
        }
        msg
    }

    #[test]
    fn a_returning_call_reports_nothing() {
        assert_eq!(call(returns), None);
        assert!(head().is_null());
    }

    #[test]
    fn a_failure_returns_to_the_innermost_frame() {
        assert_eq!(call(fails).as_deref(), Some("boom"));
        assert_eq!(call(nested).as_deref(), Some("outer"));
        assert!(head().is_null());
    }

    #[test]
    fn a_failure_keeps_the_callers_registers() {
        // values live across the call sit in callee-saved registers; a jump
        // that lost them would change the sum.
        let mut sum = 0u64;
        for i in 0..1000u64 {
            let a = i.wrapping_mul(31);
            let b = i ^ 0x55;
            assert!(call(fails).is_some());
            sum = sum.wrapping_add(a + b);
        }
        let expected: u64 = (0..1000u64).map(|i| i.wrapping_mul(31) + (i ^ 0x55)).sum();
        assert_eq!(sum, expected);
    }

    #[test]
    fn inline_and_overflow_locks_track_refs_and_unlock_on_unwind() {
        use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
        use crate::concurrency::sync_handle::pith_sync_release;

        let mutexes: Vec<_> = (0..6).map(|_| pith_mutex_new()).collect();
        let mut frame = Frame::new(head(), false);
        let fp: *mut Frame = &mut frame;
        set_head(fp);

        // Lock 4 inline mutexes — overflow Vec must stay unallocated.
        for &m in &mutexes[..4] {
            unsafe { pith_mutex_lock(m) };
            assert_eq!(unsafe { (*(m as *const SyncHeader)).refs_for_tests() }, 2);
        }
        assert_eq!(unsafe { (*fp).inline_len }, 4);
        assert_eq!(unsafe { (*fp).overflow_locks.capacity() }, 0);

        // Fast LIFO unlock on #3 and out-of-order unlock on #1.
        unsafe {
            pith_mutex_unlock(mutexes[3]);
            pith_mutex_unlock(mutexes[1]);
        }
        assert_eq!(unsafe { (*fp).inline_len }, 2);
        assert_eq!(unsafe { (*(mutexes[3] as *const SyncHeader)).refs_for_tests() }, 1);
        assert_eq!(unsafe { (*(mutexes[1] as *const SyncHeader)).refs_for_tests() }, 1);

        // Re-lock #1, #3, #4, #5 to spill into overflow_locks (6 held total).
        for &idx in &[1, 3, 4, 5] {
            unsafe { pith_mutex_lock(mutexes[idx]) };
        }
        assert_eq!(unsafe { (*fp).inline_len }, 4);
        assert_eq!(unsafe { (*fp).overflow_locks.len() }, 2);

        // Drop the last language-level owner of mutexes[5] before unwind so
        // Frame's retained BlockCount is the sole count keeping it alive across unlock.
        unsafe { pith_sync_release(mutexes[5] as i64) };

        // Simulate unwind: unlock_all_reverse unlocks all 6 and releases counts.
        set_head(std::ptr::null_mut());
        unsafe { (*fp).unlock_all_reverse() };
        assert!(!unsafe { (*fp).has_locks() });

        // Every remaining mutex is unlocked (can be locked again) and has refcount 1.
        for &m in &mutexes[..5] {
            assert_eq!(unsafe { (*(m as *const SyncHeader)).refs_for_tests() }, 1);
            unsafe {
                pith_mutex_lock(m);
                pith_mutex_unlock(m);
                pith_sync_release(m as i64);
            }
        }
    }

    #[test]
    fn nested_frame_transfers_inline_and_overflow_locks_to_outer() {
        use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
        use crate::concurrency::sync_handle::pith_sync_release;

        let mutexes: Vec<_> = (0..5).map(|_| pith_mutex_new()).collect();
        let mut outer = Frame::new(head(), false);
        let op: *mut Frame = &mut outer;
        set_head(op);
        unsafe { pith_mutex_lock(mutexes[0]) };

        let mut inner = Frame::new(op, false);
        let ip: *mut Frame = &mut inner;
        set_head(ip);
        for &m in &mutexes[1..5] {
            unsafe { pith_mutex_lock(m) };
        }
        // Normal return from inner: transfer its 4 locks to outer (which already holds 1).
        set_head(op);
        unsafe { (*ip).transfer_locks_to(&mut *op) };
        assert!(!unsafe { (*ip).has_locks() });
        assert_eq!(unsafe { (*op).inline_len }, 4);
        assert_eq!(unsafe { (*op).overflow_locks.len() }, 1);

        // Outer unwinds and unlocks all 5.
        set_head(std::ptr::null_mut());
        unsafe { (*op).unlock_all_reverse() };
        for &m in &mutexes {
            assert_eq!(unsafe { (*(m as *const SyncHeader)).refs_for_tests() }, 1);
            unsafe {
                pith_mutex_lock(m);
                pith_mutex_unlock(m);
                pith_sync_release(m as i64);
            }
        }
    }

    extern "C" fn record_order_cleanup(closure: i64) -> i64 {
        let log_ptr = unsafe { crate::pith_closure_get_env(closure, 0) } as *const std::sync::Mutex<Vec<i64>>;
        let id = unsafe { crate::pith_closure_get_env(closure, 1) };
        let mutex_handle = unsafe { crate::pith_closure_get_env(closure, 2) } as *mut crate::concurrency::mutex::PithMutexHandle;
        if !mutex_handle.is_null() {
            // Proves held mutexes were unlocked BEFORE cleanup hooks run.
            unsafe {
                crate::concurrency::mutex::pith_mutex_lock(mutex_handle);
                crate::concurrency::mutex::pith_mutex_unlock(mutex_handle);
            }
        }
        unsafe { (*log_ptr).lock().unwrap().push(id) };
        0
    }

    fn make_cleanup_closure(
        log: &std::sync::Mutex<Vec<i64>>,
        id: i64,
        mutex: *mut crate::concurrency::mutex::PithMutexHandle,
    ) -> i64 {
        let c = crate::pith_closure_new(record_order_cleanup as *const () as usize as i64);
        unsafe {
            crate::pith_closure_set_env(c, 0, (log as *const std::sync::Mutex<Vec<i64>>) as i64);
            crate::pith_closure_set_env(c, 1, id);
            crate::pith_closure_set_env(c, 2, mutex as i64);
        }
        c
    }

    #[test]
    fn cleanup_hooks_run_lifo_after_mutex_unlock_and_pop_works() {
        use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
        use crate::concurrency::sync_handle::pith_sync_release;

        let log = std::sync::Mutex::new(Vec::<i64>::new());
        let mu = pith_mutex_new();

        extern "C" fn body(closure: i64) -> i64 {
            let log_ptr = unsafe { crate::pith_closure_get_env(closure, 0) } as *const std::sync::Mutex<Vec<i64>>;
            let mu = unsafe { crate::pith_closure_get_env(closure, 1) } as *mut crate::concurrency::mutex::PithMutexHandle;
            let log = unsafe { &*log_ptr };
            unsafe { pith_mutex_lock(mu) };
            // Push 4 hooks (2 inline + 2 overflow), pop #2 before trapping.
            let c1 = make_cleanup_closure(log, 1, mu);
            let c2 = make_cleanup_closure(log, 2, std::ptr::null_mut());
            let c3 = make_cleanup_closure(log, 3, std::ptr::null_mut());
            let c4 = make_cleanup_closure(log, 4, std::ptr::null_mut());
            let t1 = unsafe { pith_isolate_push_cleanup(c1) };
            let t2 = unsafe { pith_isolate_push_cleanup(c2) };
            let t3 = unsafe { pith_isolate_push_cleanup(c3) };
            let t4 = unsafe { pith_isolate_push_cleanup(c4) };
            assert!(t1 > 0 && t2 > t1 && t3 > t2 && t4 > t3);
            // Release caller's references so Frame owns the sole reference to each.
            unsafe {
                crate::pith_closure_release(c1);
                crate::pith_closure_release(c2);
                crate::pith_closure_release(c3);
                crate::pith_closure_release(c4);
            }
            pith_isolate_pop_cleanup(t2);
            fail(String::from("cleanup-trap"))
        }

        let c = crate::pith_closure_new(body as *const () as usize as i64);
        unsafe {
            crate::pith_closure_set_env(c, 0, (&log as *const std::sync::Mutex<Vec<i64>>) as i64);
            crate::pith_closure_set_env(c, 1, mu as i64);
        }
        let err = unsafe { run_isolated_closure(c) }.unwrap_err();
        unsafe { crate::pith_closure_release(c) };
        assert_eq!(err.message, "cleanup-trap");
        assert_eq!(*log.lock().unwrap(), vec![4, 3, 1]);

        unsafe {
            pith_mutex_lock(mu);
            pith_mutex_unlock(mu);
            pith_sync_release(mu as i64);
        }
    }

    #[test]
    fn nested_cleanups_transfer_on_normal_return_and_outermost_releases_without_running() {
        let log = std::sync::Mutex::new(Vec::<i64>::new());

        extern "C" fn inner_registers(closure: i64) -> i64 {
            let log = unsafe { &*(crate::pith_closure_get_env(closure, 0) as *const std::sync::Mutex<Vec<i64>>) };
            let hook = make_cleanup_closure(log, 99, std::ptr::null_mut());
            let tok = unsafe { pith_isolate_push_cleanup(hook) };
            assert!(tok > 0);
            unsafe { crate::pith_closure_release(hook) };
            0
        }

        extern "C" fn outer_traps(closure: i64) -> i64 {
            let log_addr = unsafe { crate::pith_closure_get_env(closure, 0) };
            let inner = crate::pith_closure_new(inner_registers as *const () as usize as i64);
            unsafe { crate::pith_closure_set_env(inner, 0, log_addr) };
            assert!(unsafe { run_isolated_closure(inner) }.is_ok());
            unsafe { crate::pith_closure_release(inner) };
            fail(String::from("outer-boom"))
        }

        let outer = crate::pith_closure_new(outer_traps as *const () as usize as i64);
        unsafe { crate::pith_closure_set_env(outer, 0, (&log as *const std::sync::Mutex<Vec<i64>>) as i64) };
        let err = unsafe { run_isolated_closure(outer) }.unwrap_err();
        unsafe { crate::pith_closure_release(outer) };
        assert_eq!(err.message, "outer-boom");
        assert_eq!(*log.lock().unwrap(), vec![99]);

        // Outermost normal return must release the closure without calling it.
        log.lock().unwrap().clear();
        let ok_outer = crate::pith_closure_new(inner_registers as *const () as usize as i64);
        unsafe { crate::pith_closure_set_env(ok_outer, 0, (&log as *const std::sync::Mutex<Vec<i64>>) as i64) };
        assert!(unsafe { run_isolated_closure(ok_outer) }.is_ok());
        unsafe { crate::pith_closure_release(ok_outer) };
        assert!(log.lock().unwrap().is_empty());

        // Unisolated push returns 0 and does not retain.
        assert_eq!(pith_is_isolated(), 0);
        let uniso = make_cleanup_closure(&log, 7, std::ptr::null_mut());
        assert_eq!(unsafe { pith_isolate_push_cleanup(uniso) }, 0);
        unsafe { crate::pith_closure_release(uniso) };
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn trapping_cleanup_cannot_recurse_or_skip_remaining_cleanups() {
        let log = std::sync::Mutex::new(Vec::<i64>::new());

        extern "C" fn bad_cleanup(closure: i64) -> i64 {
            let log = unsafe { &*(crate::pith_closure_get_env(closure, 0) as *const std::sync::Mutex<Vec<i64>>) };
            // Attempting to push another cleanup inside a cleanup guard must be rejected.
            let nested = make_cleanup_closure(log, 777, std::ptr::null_mut());
            let tok = unsafe { pith_isolate_push_cleanup(nested) };
            assert_eq!(tok, 0);
            unsafe { crate::pith_closure_release(nested) };
            fail(String::from("bad-cleanup-boom"))
        }

        extern "C" fn body(closure: i64) -> i64 {
            let log_addr = unsafe { crate::pith_closure_get_env(closure, 0) };
            let log = unsafe { &*(log_addr as *const std::sync::Mutex<Vec<i64>>) };
            let good = make_cleanup_closure(log, 10, std::ptr::null_mut());
            let bad = crate::pith_closure_new(bad_cleanup as *const () as usize as i64);
            unsafe { crate::pith_closure_set_env(bad, 0, log_addr) };
            let _ = unsafe { pith_isolate_push_cleanup(good) };
            let _ = unsafe { pith_isolate_push_cleanup(bad) };
            unsafe {
                crate::pith_closure_release(good);
                crate::pith_closure_release(bad);
            }
            fail(String::from("primary-boom"))
        }

        let c = crate::pith_closure_new(body as *const () as usize as i64);
        unsafe { crate::pith_closure_set_env(c, 0, (&log as *const std::sync::Mutex<Vec<i64>>) as i64) };
        let err = unsafe { run_isolated_closure(c) }.unwrap_err();
        unsafe { crate::pith_closure_release(c) };
        assert_eq!(err.message, "primary-boom");
        // Even though `bad` trapped, `good` (registered earlier) still ran and `777` never did.
        assert_eq!(*log.lock().unwrap(), vec![10]);
    }

    #[test]
    fn fail_propagated_preserves_message_and_backtrace() {
        extern "C" fn reraiser(_closure: i64) -> i64 {
            fail_propagated(TaskTrap {
                message: String::from("child trap"),
                backtrace: String::from("stack trace:\n  at child_worker (app.pith:42)"),
            })
        }

        let c = crate::pith_closure_new(reraiser as *const () as usize as i64);
        let msg_ptr = unsafe { pith_isolate_call(c) };
        unsafe { crate::pith_closure_release(c) };
        let msg = unsafe { std::ffi::CStr::from_ptr(msg_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe { crate::runtime_core::pith_cstring_release(msg_ptr) };
        assert_eq!(msg, "child trap");

        let bt_ptr = pith_last_error_backtrace();
        let bt = unsafe { std::ffi::CStr::from_ptr(bt_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe { crate::runtime_core::pith_cstring_release(bt_ptr) };
        assert!(bt.contains("at child_worker (app.pith:42)"), "got bt: {bt}");
    }

    #[test]
    fn isolated_allocation_errors_are_contained() {
        extern "C" fn alloc_fail(_closure: i64) -> i64 {
            // SAFETY: runtime error trap is caught by the enclosing isolation frame.
            unsafe { crate::runtime_core::pith_runtime_error(crate::runtime_core::ERR_ALLOC_FAILED) }
        }
        extern "C" fn layout_fail(_closure: i64) -> i64 {
            // SAFETY: runtime error trap is caught by the enclosing isolation frame.
            unsafe {
                crate::runtime_core::pith_runtime_error(crate::runtime_core::ERR_INVALID_LAYOUT)
            }
        }

        let c1 = crate::pith_closure_new(alloc_fail as *const () as usize as i64);
        let err1 = unsafe { run_isolated_closure(c1) }.unwrap_err();
        unsafe { crate::pith_closure_release(c1) };
        assert_eq!(err1.message, "allocation failed");

        let c2 = crate::pith_closure_new(layout_fail as *const () as usize as i64);
        let err2 = unsafe { run_isolated_closure(c2) }.unwrap_err();
        unsafe { crate::pith_closure_release(c2) };
        assert_eq!(err2.message, "invalid allocation layout");
    }

    #[cfg(all(
        not(any(pith_asan, pith_tsan)),
        any(
            all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
            all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64"))
        )
    ))]
    #[test]
    fn isolated_stack_overflow_recovers_repeatedly_on_os_thread() {
        #[inline(never)]
        fn burn_stack(depth: usize) -> usize {
            if depth == 0 {
                return 0;
            }
            let mut buf = [0u8; 4096];
            std::hint::black_box(&mut buf);
            let sum = buf[0] as usize + depth;
            std::hint::black_box(burn_stack(sum + 1)) + 1
        }

        extern "C" fn overflow_body(_closure: i64) -> i64 {
            burn_stack(1) as i64
        }

        std::thread::Builder::new()
            .name(String::from("pith-iso-so-test"))
            .stack_size(256 * 1024)
            .spawn(|| {
                crate::stack_guard::enter_thread();
                for _ in 0..4 {
                    let c = crate::pith_closure_new(overflow_body as *const () as usize as i64);
                    let err = unsafe { run_isolated_closure(c) }.unwrap_err();
                    unsafe { crate::pith_closure_release(c) };
                    assert_eq!(err.message, "stack overflow");
                }
            })
            .expect("spawn test thread")
            .join()
            .expect("join test thread");
    }
}
