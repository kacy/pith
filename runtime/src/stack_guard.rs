//! stack overflow reports.
//!
//! a green task runs on a fixed-size coroutine stack with a guard page at its
//! low end, and the main thread and every os thread have a guard region below
//! theirs. running into one raises SIGSEGV (SIGBUS on macos) on a stack with
//! no room left, so without help the process died by a bare signal and said
//! nothing. a server runs every request in a task, so one deeply recursive
//! request took the whole process down that way.
//!
//! the handler here runs on an alternate signal stack, which every thread
//! that runs pith code installs once (`enter_thread`). it checks the fault
//! address against the guard of the green task running on the thread, then
//! against the thread's own guard. a hit writes one line to stderr and exits
//! with `STACK_OVERFLOW_EXIT`. an access near address 0 is a runtime error
//! too, with status 1. anything else is a real crash: the handler puts
//! back the disposition it replaced and returns, the faulting instruction runs
//! again, and the process dies by the original signal (with its core dump) or
//! reaches the handler that was there before.
//!
//! the handler reads only thread-local cells, atomics and the task arena, and
//! calls only `write`, `sigaction`, `raise` and `_exit`, which are all
//! async-signal-safe.
//!
//! sanitizer builds install nothing. asan and tsan handle SIGSEGV themselves
//! and report a stack overflow with a full trace, and a handler of ours in
//! front of theirs would hide it.

use std::cell::Cell;
#[cfg(not(any(pith_asan, pith_tsan)))]
use std::cell::RefCell;
#[cfg(not(any(pith_asan, pith_tsan)))]
use std::sync::atomic::{AtomicUsize, Ordering};

/// the exit status of a process stopped by a stack overflow. it differs from
/// the 1 of every other runtime error so a supervisor can tell the two apart,
/// and it is the status go uses for the same failure.
pub const STACK_OVERFLOW_EXIT: i32 = 2;

/// how far below a guard page a fault still counts as running into it. a
/// frame larger than a page moves the stack pointer past the guard in one
/// step, and its first store lands below the guard rather than in it.
#[cfg(not(any(pith_asan, pith_tsan)))]
const GUARD_SLACK: usize = 64 * 1024;

/// the size of each thread's alternate signal stack. the handler itself needs
/// little; the kernel's signal frame with the full vector register state is
/// what takes room, a few KiB on a machine with avx-512.
#[cfg(not(any(pith_asan, pith_tsan)))]
const ALT_STACK_SIZE: usize = 64 * 1024;

/// the page size, read once at install so the handler need not call
/// `sysconf`.
#[cfg(not(any(pith_asan, pith_tsan)))]
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);

#[cfg(not(any(pith_asan, pith_tsan)))]
#[derive(Clone, Copy)]
struct SavedAction(libc::sigaction);

// SAFETY: `libc::sigaction` is a plain C POD struct written once before handler
// installation and only read by value thereafter.
#[cfg(not(any(pith_asan, pith_tsan)))]
unsafe impl Sync for SavedAction {}

/// the dispositions the handler replaced, for SIGSEGV and SIGBUS. written once
/// by `install_handlers` before `sigaction` installs `on_fault`, then only read
/// via wait-free `OnceLock::get()` (a single Acquire load).
#[cfg(not(any(pith_asan, pith_tsan)))]
static PREVIOUS: [std::sync::OnceLock<SavedAction>; 2] =
    [const { std::sync::OnceLock::new() }; 2];

#[cfg(not(any(pith_asan, pith_tsan)))]
const FAULT_SIGNALS: [libc::c_int; 2] = [libc::SIGSEGV, libc::SIGBUS];

thread_local! {
    /// whether this thread is the one that called `pith_runtime_start`, which
    /// is the process's main thread.
    static IS_MAIN: Cell<bool> = const { Cell::new(false) };

    /// approximate top of `main`'s stack frame recorded in `pith_runtime_start`
    /// so Linux main-thread stack bounds avoid reading `/proc/self/maps` at startup.
    static MAIN_STACK_TOP: Cell<usize> = const { Cell::new(0) };

    /// `[low, high)` usable bounds of this OS thread's stack for bounds-checked
    /// frame-pointer unwinding, `(0, 0)` until `enter_thread` (or lazy query).
    static THREAD_STACK_BOUNDS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };

    /// whether `enter_thread` has run.
    static RUNS_PITH: Cell<bool> = const { Cell::new(false) };
}

/// whether this thread is one that runs pith code. a thread that a C library started
/// isn't: counts may be plain while the runtime has started no other (see `threads.rs`),
/// and the cycle collector wouldn't wait for it. nor is one that makes a C call for
/// `concurrency::c_call`.
#[inline(never)]
pub(crate) fn runs_pith() -> bool {
    RUNS_PITH.with(|r| r.get())
}

/// run `call`, during which this thread isn't one that runs pith code.
#[inline(never)]
pub(crate) fn without_pith(call: impl FnOnce()) {
    let before = RUNS_PITH.with(|r| r.replace(false));
    call();
    RUNS_PITH.with(|r| r.set(before));
}

#[cfg(not(any(pith_asan, pith_tsan)))]
thread_local! {
    /// the address range below this thread's stack that a fault in means an
    /// overflow, `(0, 0)` until `enter_thread` has run. a const cell with no
    /// destructor, so the handler can read it.
    static THREAD_GUARD: Cell<(usize, usize)> = const { Cell::new((0, 0)) };

    /// the alternate signal stack this thread installed, if it installed one.
    /// dropping it at thread exit disables the stack before freeing it.
    static ALT_STACK: RefCell<Option<AltStack>> = const { RefCell::new(None) };
}

#[cfg(not(any(pith_asan, pith_tsan)))]
struct AltStack {
    buffer: Vec<u8>,
    previous: Option<libc::stack_t>,
}

/// buffers of threads that have exited, for the next thread to take. an
/// os-thread task is a thread of its own, so without this every spawn paid
/// an allocation and a free for its alternate stack.
#[cfg(not(any(pith_asan, pith_tsan)))]
static SPARE_ALT_STACKS: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());

/// how many spare buffers the pool keeps.
#[cfg(not(any(pith_asan, pith_tsan)))]
const SPARE_ALT_STACKS_MAX: usize = 64;

#[cfg(not(any(pith_asan, pith_tsan)))]
impl Drop for AltStack {
    fn drop(&mut self) {
        match self.previous {
            Some(prev) => {
                // SAFETY: restores the prior alternate stack active before `enter_thread`,
                // detaching this buffer before it is handed on or freed.
                unsafe { libc::sigaltstack(&prev, std::ptr::null_mut()) };
            }
            None => {
                // SAFETY: `libc::stack_t` is a C POD struct valid to zero-initialize.
                let mut off: libc::stack_t = unsafe { std::mem::zeroed() };
                off.ss_flags = libc::SS_DISABLE;
                // SAFETY: disables this thread's alternate stack, which is this
                // buffer, before the buffer is handed on or freed.
                unsafe { libc::sigaltstack(&off, std::ptr::null_mut()) };
            }
        }
        let mut spare = crate::sync::lock(&SPARE_ALT_STACKS);
        if spare.len() < SPARE_ALT_STACKS_MAX {
            spare.push(std::mem::take(&mut self.buffer));
        }
    }
}

/// the program's first call: arm the stack overflow report for the main
/// thread. the code generator emits it at the top of `main`, since the
/// runtime is a static library with no startup hook of its own.
#[no_mangle]
pub extern "C" fn pith_runtime_start() {
    crate::overflow_trap::install();
    IS_MAIN.with(|m| m.set(true));
    let local_marker = 0usize;
    let local_addr = &local_marker as *const usize as usize;
    let my_fp = crate::backtrace::current_fp();
    let mut main_top = 0usize;
    if my_fp != 0 && (my_fp & 7) == 0 && my_fp.abs_diff(local_addr) < 65536 {
        // SAFETY: `my_fp` is this function's own frame pointer, so `*my_fp`
        // holds the caller (`main`)'s saved frame pointer.
        let caller_fp = unsafe { *(my_fp as *const usize) };
        if caller_fp > my_fp && (caller_fp & 7) == 0 && caller_fp - my_fp < 16 * 1024 * 1024 {
            main_top = caller_fp.saturating_add(16);
        } else {
            main_top = my_fp.saturating_add(16);
        }
    }
    MAIN_STACK_TOP.with(|t| t.set(main_top));
    enter_thread();
}

/// Return `[low, high)` bounds of the calling OS thread's stack, optionally
/// querying the OS lazily on non-signal paths if `enter_thread` has not run.
#[inline(never)]
pub(crate) fn current_thread_stack_bounds(allow_lazy_query: bool) -> Option<(usize, usize)> {
    let (low, high) = THREAD_STACK_BOUNDS.with(|b| b.get());
    if low > 0 && low < high {
        return Some((low, high));
    }
    if !allow_lazy_query {
        return None;
    }
    let bounds = query_os_thread_stack_bounds()?;
    if bounds.0 > 0 && bounds.0 < bounds.1 {
        THREAD_STACK_BOUNDS.with(|b| b.set(bounds));
        Some(bounds)
    } else {
        None
    }
}

/// arm the stack overflow report on the calling thread: install the process
/// handler on first use, give the thread an alternate signal stack, and
/// record its guard region. called once per thread that runs pith code: the
/// main thread, each green worker and each os-thread task. it runs before
/// the thread resumes any coroutine, so it may hold the address of its
/// thread-locals (tooling/check_tls_barriers.sh lists it), and it is kept
/// out of line so that address never lands in a caller's frame.
#[inline(never)]
pub fn enter_thread() {
    RUNS_PITH.with(|r| r.set(true));
    #[cfg(not(any(pith_asan, pith_tsan)))]
    {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(install_handlers);
        ALT_STACK.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_some() {
                return;
            }
            let (guard, bounds) = thread_guard_and_bounds();
            THREAD_GUARD.with(|g| g.set(guard));
            if bounds.0 > 0 && bounds.0 < bounds.1 {
                THREAD_STACK_BOUNDS.with(|b| b.set(bounds));
            }
            *slot = install_alt_stack();
        });
    }
    #[cfg(any(pith_asan, pith_tsan))]
    {
        let (_, high) = THREAD_STACK_BOUNDS.with(|b| b.get());
        if high == 0 {
            if let Some(bounds) = query_os_thread_stack_bounds() {
                if bounds.0 > 0 && bounds.0 < bounds.1 {
                    THREAD_STACK_BOUNDS.with(|b| b.set(bounds));
                }
            }
        }
    }
}

/// point SIGSEGV and SIGBUS at `on_fault`, on the alternate stack, keeping
/// what was there for faults that are not overflows.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn install_handlers() {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page > 0 {
        PAGE_SIZE.store(page as usize, Ordering::Release);
    }
    for (i, &sig) in FAULT_SIGNALS.iter().enumerate() {
        // Query and publish the existing disposition BEFORE installing
        // `on_fault`, so another thread faulting right after `sigaction`
        // installs `on_fault` never observes an uninitialized `PREVIOUS[i]`.
        // SAFETY: `libc::sigaction` is a C POD struct valid to zero-initialize.
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: Passing NULL `act` queries the current disposition without modifying it.
        if unsafe { libc::sigaction(sig, std::ptr::null(), &mut previous) } == 0 {
            let _ = PREVIOUS[i].set(SavedAction(previous));
        }

        // SAFETY: `libc::sigaction` is a C POD struct valid to zero-initialize.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_fault as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        // SAFETY: plain libc calls on stack-local structs initialized with a valid handler.
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

/// give this thread an alternate signal stack, unless it already has one at
/// least `ALT_STACK_SIZE` bytes (a smaller prior stack, such as Rust's default
/// `SIGSTKSZ` altstack on spawned threads, is replaced and restored on thread
/// exit so `on_fault` always has headroom for AVX-512 signal frames and trace
/// capture). one syscall in the common case: the call that installs the stack
/// also returns the old one.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn install_alt_stack() -> Option<AltStack> {
    let spare = crate::sync::lock(&SPARE_ALT_STACKS).pop();
    let mut buffer = spare.unwrap_or_else(|| Vec::with_capacity(ALT_STACK_SIZE));
    let stack = libc::stack_t {
        ss_sp: buffer.as_mut_ptr().cast(),
        ss_flags: 0,
        ss_size: ALT_STACK_SIZE,
    };
    // SAFETY: `libc::stack_t` is a C POD struct valid to zero-initialize.
    let mut previous: libc::stack_t = unsafe { std::mem::zeroed() };
    // SAFETY: `buffer` has capacity `ALT_STACK_SIZE` and stays pinned in thread-local
    // `ALT_STACK` until `AltStack::drop` disables/restores it.
    if unsafe { libc::sigaltstack(&stack, &mut previous) } != 0 {
        return None;
    }
    if previous.ss_flags & libc::SS_DISABLE == 0 && previous.ss_size >= ALT_STACK_SIZE {
        // SAFETY: Restores the existing alternate stack returned by `sigaltstack`.
        unsafe { libc::sigaltstack(&previous, std::ptr::null_mut()) };
        let mut spare = crate::sync::lock(&SPARE_ALT_STACKS);
        if spare.len() < SPARE_ALT_STACKS_MAX {
            spare.push(buffer);
        }
        return None;
    }
    let prior = if previous.ss_flags & libc::SS_DISABLE == 0 {
        let mut p = previous;
        p.ss_flags &= !libc::SS_ONSTACK;
        Some(p)
    } else {
        None
    };
    Some(AltStack {
        buffer,
        previous: prior,
    })
}

/// Query `(low, high, guard_size)` of the calling OS thread's stack.
#[cfg(target_os = "linux")]
fn os_thread_stack_info() -> Option<(usize, usize, usize)> {
    // SAFETY: `pthread_attr_t` is an opaque C struct initialized by `pthread_getattr_np`.
    let mut attr: libc::pthread_attr_t = unsafe { std::mem::zeroed() };
    // SAFETY: `pthread_getattr_np` initializes `attr` for the calling thread.
    if unsafe { libc::pthread_getattr_np(libc::pthread_self(), &mut attr) } != 0 {
        return None;
    }
    let mut addr: *mut libc::c_void = std::ptr::null_mut();
    let mut size = 0usize;
    let mut guard = 0usize;
    // SAFETY: `attr` was initialized by `pthread_getattr_np` and is destroyed before returning.
    let ok = unsafe {
        let got = libc::pthread_attr_getstack(&attr, &mut addr, &mut size) == 0
            && libc::pthread_attr_getguardsize(&attr, &mut guard) == 0;
        libc::pthread_attr_destroy(&mut attr);
        got
    };
    if !ok || size == 0 {
        return None;
    }
    let low = addr as usize;
    let high = low.checked_add(size)?;
    Some((low, high, guard))
}

#[cfg(target_os = "macos")]
fn os_thread_stack_info() -> Option<(usize, usize, usize)> {
    // SAFETY: both calls only read the calling thread's own attributes.
    let (top, size) = unsafe {
        let this = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(this) as usize,
            libc::pthread_get_stacksize_np(this),
        )
    };
    if size == 0 || top <= size {
        return None;
    }
    Some((top - size, top, 0))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn os_thread_stack_info() -> Option<(usize, usize, usize)> {
    None
}

/// Query `[low, high)` usable stack bounds of the calling OS thread.
fn query_os_thread_stack_bounds() -> Option<(usize, usize)> {
    os_thread_stack_info().map(|(low, high, _)| (low, high))
}

/// the range of addresses below this thread's stack whose fault means an
/// overflow, paired with the thread's `[low, high)` usable stack bounds.
/// `(0, 0)` when the platform cannot say where the stack is.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn thread_guard_and_bounds() -> ((usize, usize), (usize, usize)) {
    let page = PAGE_SIZE.load(Ordering::Acquire);
    #[cfg(target_os = "linux")]
    if IS_MAIN.with(|m| m.get()) {
        return main_thread_guard_and_bounds(page);
    }
    match os_thread_stack_info() {
        Some((low, high, guard)) if low >= page && page > 0 => {
            let guard_low = low.saturating_sub(guard.max(page).max(GUARD_SLACK)).max(page);
            let guard_range = match low.checked_add(page) {
                Some(guard_high) if guard_low < guard_high => (guard_low, guard_high),
                _ => (0, 0),
            };
            (guard_range, (low, high))
        }
        _ => ((0, 0), (0, 0)),
    }
}

/// Pure helper computing the main-thread guard range on Linux, rejecting
/// limits that would underflow to zero and overlap the NULL page.
#[cfg(all(target_os = "linux", not(any(pith_asan, pith_tsan))))]
fn compute_main_thread_guard(here: usize, rlim_cur: libc::rlim_t, page: usize) -> (usize, usize) {
    if rlim_cur == libc::RLIM_INFINITY || rlim_cur == 0 || page == 0 {
        return (0, 0);
    }
    let Ok(size) = usize::try_from(rlim_cur) else {
        return (0, 0);
    };
    if size >= here {
        return (0, 0);
    }
    let low = here - size;
    let guard_low = low.saturating_sub(GUARD_SLACK).max(page);
    let Some(guard_high) = low.checked_add(size / 4).and_then(|v| v.checked_add(page)) else {
        return (0, 0);
    };
    if guard_low >= guard_high || guard_high >= here {
        return (0, 0);
    }
    (guard_low, guard_high)
}

/// the main thread's guard range and stack bounds on linux. `pthread_getattr_np`
/// finds the main stack by reading /proc/self/maps, which added about 40us, a
/// tenth, to the start of a small program, so this estimates from the stack
/// limit and the `main` frame top recorded in `pith_runtime_start` instead.
#[cfg(all(target_os = "linux", not(any(pith_asan, pith_tsan))))]
fn main_thread_guard_and_bounds(page: usize) -> ((usize, usize), (usize, usize)) {
    // SAFETY: `getrlimit` fills a local.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    let got_limit = unsafe { libc::getrlimit(libc::RLIMIT_STACK, &mut limit) } == 0;
    let here = &limit as *const libc::rlimit as usize;
    let guard = if got_limit {
        compute_main_thread_guard(here, limit.rlim_cur, page)
    } else {
        (0, 0)
    };
    let saved_top = MAIN_STACK_TOP.with(|t| t.get());
    let high = if saved_top > here && saved_top - here < 16 * 1024 * 1024 {
        saved_top
    } else {
        here.saturating_add(4096)
    };
    let low = if got_limit && limit.rlim_cur != libc::RLIM_INFINITY && limit.rlim_cur > 0 {
        usize::try_from(limit.rlim_cur)
            .ok()
            .filter(|&sz| sz < here)
            .map(|sz| here - sz)
            .unwrap_or_else(|| here.saturating_sub(64 * 1024 * 1024))
    } else {
        here.saturating_sub(64 * 1024 * 1024)
    };
    (guard, (low.max(page), high))
}

/// whether a signal with this `si_code` may have been sent rather than raised by a
/// fault. macos gives a sent signal the code of a fault, so there it may always be.
/// sending a fault again only ends the process a little earlier.
pub(crate) fn may_be_sent(code: libc::c_int) -> bool {
    code <= 0 || cfg!(target_vendor = "apple")
}

/// Redirect a signal handler's `ucontext_t` to `isolate_resume(saved_sp)` so
/// returning normally from `on_fault` runs a real kernel `sigreturn` (clearing
/// `SS_ONSTACK` on Linux and macOS and restoring `uc_sigmask`) before unwinding
/// to the active isolation frame.
///
/// # Safety
/// `ctx` must be the mutable kernel `ucontext_t` pointer passed to `on_fault`.
#[cfg(not(any(pith_asan, pith_tsan)))]
unsafe fn redirect_ucontext_to_resume(
    ctx: *mut libc::c_void,
    resume_pc: usize,
    saved_sp: usize,
) -> bool {
    if ctx.is_null() {
        return false;
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // SAFETY: `ctx` is a valid kernel `ucontext_t` for this thread.
        let uc = unsafe { &mut *(ctx as *mut libc::ucontext_t) };
        uc.uc_mcontext.gregs[libc::REG_RIP as usize] = resume_pc as libc::greg_t;
        uc.uc_mcontext.gregs[libc::REG_RDI as usize] = saved_sp as libc::greg_t;
        uc.uc_mcontext.gregs[libc::REG_RSP as usize] = saved_sp as libc::greg_t;
        // Clear x86 direction flag (DF, bit 10) for SysV ABI safety.
        uc.uc_mcontext.gregs[libc::REG_EFL as usize] &= !(0x400 as libc::greg_t);
        true
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        // SAFETY: `ctx` is a valid kernel `ucontext_t` for this thread.
        let uc = unsafe { &mut *(ctx as *mut libc::ucontext_t) };
        uc.uc_mcontext.pc = resume_pc as u64;
        uc.uc_mcontext.regs[0] = saved_sp as u64;
        uc.uc_mcontext.sp = saved_sp as u64;
        true
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        // SAFETY: `ctx` is a valid kernel `ucontext_t` for this thread.
        let uc = unsafe { &mut *(ctx as *mut libc::ucontext_t) };
        let mctx = uc.uc_mcontext;
        if mctx.is_null() {
            return false;
        }
        // SAFETY: Checked non-null `uc_mcontext` pointer from kernel `ucontext_t`.
        unsafe {
            (*mctx).__ss.__rip = resume_pc as u64;
            (*mctx).__ss.__rdi = saved_sp as u64;
            (*mctx).__ss.__rsp = saved_sp as u64;
            (*mctx).__ss.__rflags &= !0x400u64;
        }
        true
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        // SAFETY: `ctx` is a valid kernel `ucontext_t` for this thread.
        let uc = unsafe { &mut *(ctx as *mut libc::ucontext_t) };
        let mctx = uc.uc_mcontext;
        if mctx.is_null() {
            return false;
        }
        // SAFETY: Checked non-null `uc_mcontext` pointer from kernel `ucontext_t`.
        unsafe {
            (*mctx).__ss.__pc = resume_pc as u64;
            (*mctx).__ss.__x[0] = saved_sp as u64;
            (*mctx).__ss.__sp = saved_sp as u64;
        }
        true
    }
    #[cfg(not(any(
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64"))
    )))]
    {
        let _ = (resume_pc, saved_sp);
        false
    }
}

/// the SIGSEGV and SIGBUS handler. see the module comment for what it
/// decides and why every call in it is async-signal-safe.
#[cfg(not(any(pith_asan, pith_tsan)))]
extern "C" fn on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    // SAFETY: the kernel hands a valid siginfo to an SA_SIGINFO handler. a
    // positive si_code is a fault the kernel raised, the only kind whose
    // si_addr is an address.
    let (code, addr) = unsafe { ((*info).si_code, (*info).si_addr() as usize) };
    let page = PAGE_SIZE.load(Ordering::Acquire);
    // an access near address 0 from pith code is of a value that was never made. an address the
    // cpu can't form also arrives as 0, with another code.
    if is_failed_access(code, context) && is_near_null(addr, page) && raised_by_pith(context, page) {
        report_fault(
            &[b"read of a value that does not exist: a global that has no value yet, or a null Pointer"],
            context,
            current_thread_stack_bounds(false),
            1,
        );
    }
    if code > 0 && addr >= page {
        if let Some((id, bottom, top)) = crate::concurrency::green::running_task_stack_bounds() {
            if bottom >= page
                && addr >= bottom.saturating_sub(GUARD_SLACK).max(page)
                && addr < bottom.saturating_add(page)
            {
                let usable_low = bottom.saturating_add(page);
                let bounds = Some((usable_low, top));
                // SAFETY: `context` is the kernel `ucontext_t` for this fault; returning
                // after redirecting `ucontext` leaves `sigaltstack` cleanly via `sigreturn`.
                if let Some((resume_pc, saved_sp)) = unsafe {
                    crate::failure::try_prepare_signal_recovery(
                        "stack overflow",
                        context,
                        bounds,
                        usable_low.saturating_add(16 * 1024),
                    )
                } {
                    if unsafe { redirect_ucontext_to_resume(context, resume_pc, saved_sp) } {
                        return;
                    }
                }
                report_fault(
                    &[
                        b"stack overflow in task ",
                        digits(id as u64).as_bytes(),
                        b" (green task stacks are ",
                        digits((crate::concurrency::green::task_stack_size() / 1024) as u64)
                            .as_bytes(),
                        b" KiB; PITH_GREEN_STACK_KB sets the size)",
                    ],
                    context,
                    bounds,
                    STACK_OVERFLOW_EXIT,
                );
            }
        }
        let (low, high) = THREAD_GUARD.with(|g| g.get());
        if low < high && addr >= low && addr < high {
            // Clamp the lower unwind bound strictly above the faulted page so
            // walking frames on an estimated Linux main-thread range can never
            // re-fault on the unmapped guard page.
            let min_mapped = (addr & !(page.saturating_sub(1))).saturating_add(page);
            let bounds = current_thread_stack_bounds(false).map(|(lo, hi)| (lo.max(min_mapped), hi));
            // SAFETY: `context` is the kernel `ucontext_t` for this fault; returning
            // after redirecting `ucontext` leaves `sigaltstack` cleanly via `sigreturn`.
            if let Some((resume_pc, saved_sp)) = unsafe {
                crate::failure::try_prepare_signal_recovery(
                    "stack overflow",
                    context,
                    bounds,
                    min_mapped.saturating_add(16 * 1024),
                )
            } {
                if unsafe { redirect_ucontext_to_resume(context, resume_pc, saved_sp) } {
                    return;
                }
            }
            if IS_MAIN.with(|m| m.get()) {
                report_fault(
                    &[b"stack overflow in the main thread"],
                    context,
                    bounds,
                    STACK_OVERFLOW_EXIT,
                );
            }
            report_fault(
                &[b"stack overflow in a task thread"],
                context,
                bounds,
                STACK_OVERFLOW_EXIT,
            );
        }
    }
    // not an overflow: put back what was there and let the fault happen again.
    let index = if sig == libc::SIGSEGV { 0 } else { 1 };
    // `OnceLock::get()` is a single wait-free Acquire load + read (async-signal-safe).
    let previous = PREVIOUS[index].get().map(|saved| saved.0);
    match previous {
        Some(previous) => {
            // SAFETY: `sigaction` is async-signal-safe and `previous` is a saved disposition.
            unsafe { libc::sigaction(sig, &previous, std::ptr::null_mut()) };
        }
        None => {
            // SAFETY: restoring `SIG_DFL` is async-signal-safe.
            unsafe { libc::signal(sig, libc::SIG_DFL) };
        }
    }
    // a fault re-raises itself when the instruction runs again; a signal
    // someone sent does not, so send it again.
    if may_be_sent(code) {
        // SAFETY: `raise` is async-signal-safe.
        unsafe { libc::raise(sig) };
    }
}

/// whether the signal comes from an access to an address with nothing mapped at it, and wasn't
/// sent. most systems say so in `si_code`. macos on arm gives every SIGSEGV the same code, and
/// address 0 to one that was sent, so there the answer is in the exception that the kernel saved.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn is_failed_access(code: libc::c_int, context: *const libc::c_void) -> bool {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let _ = code;
        // the top 6 bits of the syndrome are the kind of exception
        const JUMP_FAILED: u32 = 0x20;
        const READ_OR_WRITE_FAILED: u32 = 0x24;
        // SAFETY: `context` is the kernel `ucontext_t` passed to `on_fault`.
        let machine = unsafe { (*context.cast::<libc::ucontext_t>()).uc_mcontext };
        if machine.is_null() {
            return false;
        }
        // SAFETY: the kernel's pointer to the saved state, which isn't null.
        let syndrome = unsafe { (*machine).__es.__esr };
        matches!(syndrome >> 26, JUMP_FAILED | READ_OR_WRITE_FAILED)
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        const SEGV_MAPERR: libc::c_int = 1;
        let _ = context;
        code == SEGV_MAPERR
    }
}

/// whether `addr` is in the first page or, for the header in front of an object, in the last one
/// of the address space. a program can't have anything mapped at either.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn is_near_null(addr: usize, page: usize) -> bool {
    addr < page || addr > usize::MAX - page
}

/// whether a fault comes from the program and not from a c library's code. a call of a null
/// function has the address of the function as its pc.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn raised_by_pith(context: *const libc::c_void, page: usize) -> bool {
    // SAFETY: `context` is the kernel `ucontext_t` passed to `on_fault`.
    match unsafe { crate::backtrace::extract_ucontext_pc_fp(context) } {
        Some((pc, _)) => pc < page || crate::overflow_trap::pc_in_main_executable(pc),
        None => false,
    }
}

/// Capture an optional stack trace and report a fatal fault. Kept out of line
/// so `on_fault`'s own stack frame does not allocate `CapturedTrace` slots on
/// the alternate signal stack when taking the isolated recovery path.
#[cfg(not(any(pith_asan, pith_tsan)))]
#[cold]
#[inline(never)]
fn report_fault(
    parts: &[&[u8]],
    context: *mut libc::c_void,
    bounds: Option<(usize, usize)>,
    status: i32,
) -> ! {
    let mut trace_buf = std::mem::MaybeUninit::uninit();
    let trace = if crate::backtrace::is_enabled() {
        // SAFETY: `context` is the kernel `ucontext_t` passed to `on_fault`.
        unsafe { crate::backtrace::extract_ucontext_pc_fp(context) }.map(|(pc, fp)| {
            crate::backtrace::capture_frames_into(&mut trace_buf, Some(pc), fp, bounds, 0);
            // SAFETY: `capture_frames_into` initialized `trace_buf`.
            unsafe { trace_buf.assume_init_ref() }
        })
    } else {
        None
    };
    report(parts, trace, status)
}

/// write `pith runtime error: <parts>` and a newline to stderr (plus an
/// optional async-signal-safe stack trace), then exit with `status`
/// without running atexit handlers or destructors, none of which is safe from
/// a signal.
#[cfg(not(any(pith_asan, pith_tsan)))]
fn report(parts: &[&[u8]], trace: Option<&crate::backtrace::CapturedTrace>, status: i32) -> ! {
    let write = |bytes: &[u8]| {
        // SAFETY: `write` is async-signal-safe and the slice is valid. a short
        // or failed write loses part of the message, which nothing can fix
        // from here.
        unsafe { libc::write(2, bytes.as_ptr().cast(), bytes.len()) };
    };
    write(b"pith runtime error: ");
    for part in parts {
        write(part);
    }
    write(b"\n");
    if let Some(trace) = trace {
        crate::backtrace::write_backtrace_raw(trace);
    }
    // SAFETY: `_exit` is async-signal-safe and ends the process.
    unsafe { libc::_exit(status) }
}

/// a number's decimal digits in a fixed buffer, formatted without allocating.
#[cfg(not(any(pith_asan, pith_tsan)))]
struct Digits {
    buf: [u8; 20],
    start: usize,
}

#[cfg(not(any(pith_asan, pith_tsan)))]
impl Digits {
    fn as_bytes(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

#[cfg(not(any(pith_asan, pith_tsan)))]
fn digits(mut n: u64) -> Digits {
    let mut out = Digits {
        buf: [0; 20],
        start: 20,
    };
    loop {
        out.start -= 1;
        out.buf[out.start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    #![cfg(not(any(pith_asan, pith_tsan)))]
    use super::*;

    #[test]
    fn digits_format_without_allocating() {
        assert_eq!(digits(0).as_bytes(), b"0");
        assert_eq!(digits(7).as_bytes(), b"7");
        assert_eq!(digits(1024).as_bytes(), b"1024");
        assert_eq!(digits(u64::MAX).as_bytes(), b"18446744073709551615");
    }

    // a thread's guard sits just below the stack it runs on: a local's
    // address is above the range, and the range is not empty.
    #[test]
    fn a_thread_guard_lies_below_its_stack() {
        std::thread::spawn(|| {
            enter_thread();
            let (low, high) = THREAD_GUARD.with(|g| g.get());
            let local = 0u8;
            let here = &local as *const u8 as usize;
            assert!(low < high, "empty guard range");
            assert!(
                high <= here,
                "guard {low:#x}..{high:#x} not below {here:#x}"
            );
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn main_thread_guard_rejects_huge_rlimit_and_null_page() {
        let page = 4096usize;
        let here = 0x7fff_0000_0000usize;
        // Normal 8 MiB stack limit produces a bounded range well above page 0
        // and strictly below `here`.
        let (low, high) = compute_main_thread_guard(here, 8 * 1024 * 1024, page);
        assert!(low >= page && low < high && high < here);

        // Huge finite RLIMIT_STACK >= `here` must NOT saturate down to 0 and
        // swallow NULL-pointer dereferences.
        assert_eq!(compute_main_thread_guard(here, (here as libc::rlim_t) + 4096, page), (0, 0));
        assert_eq!(compute_main_thread_guard(here, libc::RLIM_INFINITY - 1, page), (0, 0));
        assert_eq!(compute_main_thread_guard(here, libc::RLIM_INFINITY, page), (0, 0));
        assert_eq!(compute_main_thread_guard(here, 0, page), (0, 0));
    }
}
