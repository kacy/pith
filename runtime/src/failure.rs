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

/// Number of simultaneously held mutexes stored inline inside a catch `Frame`
/// without heap allocation.
const INLINE_LOCKS: usize = 4;

/// one catch frame. `sp` is the stack pointer `isolate_enter` saved after
/// pushing the callee-saved registers, and `isolate_resume` restores it.
pub(crate) struct Frame {
    sp: usize,
    prev: *mut Frame,
    /// the runtime error that unwound the call, once there is one.
    /// `Cow<'static, str>` allows static trap messages (e.g. from SIGILL)
    /// to unwind without allocating on the heap inside a signal handler.
    message: Option<Cow<'static, str>>,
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
    /// raw captured stack trace written on unwind with zero heap allocations
    /// (safe inside `SIGILL`), symbolized after `isolate_resume` returns.
    trace: MaybeUninit<crate::backtrace::CapturedTrace>,
    has_trace: bool,
}

impl Frame {
    #[inline]
    fn new(prev: *mut Frame) -> Self {
        Self {
            sp: 0,
            prev,
            message: None,
            inline_locks: [0; INLINE_LOCKS],
            inline_counts: [const { MaybeUninit::uninit() }; INLINE_LOCKS],
            inline_len: 0,
            overflow_locks: Vec::new(),
            trace: MaybeUninit::uninit(),
            has_trace: false,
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
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.release_locks();
    }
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
fn head() -> *mut Frame {
    match crate::concurrency::green::current_task_tls() {
        // SAFETY: the running task's own map, which only it touches.
        Some(map) => unsafe { (*map).isolation as *mut Frame },
        None => thread_frame() as *mut Frame,
    }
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
    let mut frame = Frame::new(head());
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
    // SAFETY: `fp` points to our live stack frame and `func`/`closure` form a valid pith closure.
    unsafe { run(fp, func, closure) };
    // SAFETY: `fp` points to our stack-local `frame`.
    let prev = unsafe { (*fp).prev };
    drop(head_guard);
    // SAFETY: `fp` is unlinked from the catch chain and uniquely owned by this stack frame.
    let (message, captured_trace) = unsafe {
        let trace = if (*fp).has_trace {
            Some((*fp).trace.assume_init_read())
        } else {
            None
        };
        ((*fp).message.take(), trace)
    };
    match message {
        None => {
            clear_last_backtrace();
            // a call that returned holding a lock leaves it held, as any
            // function may. an enclosing frame takes the entries (and their
            // retained counts) over, so a failure further out still finds them.
            // SAFETY: `fp` is uniquely owned; `prev` (if non-null) is live on this stack.
            unsafe {
                if (*fp).has_locks() {
                    if !prev.is_null() {
                        (*fp).transfer_locks_to(&mut *prev);
                    } else {
                        (*fp).release_locks();
                    }
                }
            }
            crate::runtime_core::pith_cstring_empty()
        }
        Some(message) => {
            // SAFETY: `fp` is uniquely owned by this stack frame; every recorded
            // lock carries a retained `BlockCount` keeping it alive across unlock.
            unsafe {
                (*fp).unlock_all_reverse();
            }
            if let Some(trace) = captured_trace {
                let formatted = crate::backtrace::format_trace(&trace);
                let trimmed = formatted.trim_end_matches('\n');
                set_last_backtrace(trimmed.to_string());
            } else {
                clear_last_backtrace();
            }
            crate::runtime_core::pith_strdup_string(&message)
        }
    }
}

/// call `func(closure)` behind the frame `fp`.
#[inline(always)]
unsafe fn run(fp: *mut Frame, func: i64, closure: i64) {
    // SAFETY: Caller guarantees `fp` is a live catch frame and `func`/`closure` are callable.
    unsafe { isolate_enter(std::ptr::addr_of_mut!((*fp).sp), func, closure) };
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

// `isolate_enter(sp_slot, func, closure)` pushes the callee-saved registers,
// stores the stack pointer in `*sp_slot` and calls `func(closure)`. it returns
// normally when the call does. `isolate_resume(sp)` is the other way out: it
// sets the stack pointer back to a saved `sp` and runs the same epilogue, so
// `isolate_enter` returns to its caller with every callee-saved register as
// it was on entry, whatever the skipped frames did with them.

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn isolate_enter(sp_slot: *mut usize, func: i64, closure: i64) {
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
        "ret",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn isolate_enter(sp_slot: *mut usize, func: i64, closure: i64) {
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
        "ret",
    )
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe extern "C" fn isolate_enter(_sp_slot: *mut usize, func: i64, closure: i64) {
    // SAFETY: Caller guarantees `func` is a valid closure entry point for the pith closure ABI.
    // panic-guard: calling a compiler-emitted closure body through the pith closure abi.
    let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(func as usize) };
    f(closure);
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
        let mut inner = Frame::new(fp);
        let ip: *mut Frame = &mut inner;
        set_head(ip);
        unsafe { run(ip, fails as *const () as usize as i64, 0) };
        set_head(fp);
        assert_eq!(unsafe { (*ip).message.take() }.as_deref(), Some("boom"));
        fail(String::from("outer"))
    }

    fn call(func: extern "C" fn(i64) -> i64) -> Option<String> {
        let mut frame = Frame::new(head());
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
        let mut frame = Frame::new(head());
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
        let mut outer = Frame::new(head());
        let op: *mut Frame = &mut outer;
        set_head(op);
        unsafe { pith_mutex_lock(mutexes[0]) };

        let mut inner = Frame::new(op);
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
}
