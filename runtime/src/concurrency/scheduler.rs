//! task backend selection (the green-thread seam)
//!
//! spawn and await funnel through here so the backend choice is made in exactly
//! one place and the codegen-facing FFI never has to know which one it got.
//! there are two: os threads, one kernel thread per task, and green, M:N
//! coroutines on a worker pool.
//!
//! green is the default on linux (epoll) and macos/bsds (kqueue), because that
//! is where the reactor lives and where green threads yield socket waits
//! without holding a worker. everywhere else the default is os threads:
//! `netpoll_fallback` has no reactor, so a green task waiting on a socket would
//! hold its worker for the whole wait. `PITH_GREEN` overrides the choice in
//! either direction on any platform.

use super::{green, task};
use std::sync::OnceLock;

/// Which task backend spawn/await use. Chosen once from the environment and
/// cached for the life of the process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Backend {
    /// One OS thread per task (`std::thread::spawn`), joined on await. The
    /// default on every platform but linux, and the opt-out on linux via
    /// `PITH_GREEN=0`.
    OsThread,
    /// M:N green threads on a worker pool: tasks run as stackful coroutines on
    /// a fixed set of workers. The default on linux; available elsewhere with
    /// `PITH_GREEN=1`, but without a reactor to yield socket waits to.
    Green,
}

/// The backend used when `PITH_GREEN` says nothing.
///
/// Linux (epoll) and macOS/BSDs (kqueue) get green: the reactor in `netpoll`
/// yields socket/pipe/timer waits, and looking up a host runs on a blocking pool,
/// so the operations that used to hold a worker for an unbounded time no longer
/// do. Other platforms compile `netpoll_fallback`, which has no reactor at all,
/// so green there would turn every socket wait into a stalled worker.
const fn platform_default() -> Backend {
    if cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd",
    )) {
        Backend::Green
    } else {
        Backend::OsThread
    }
}

/// Map a `PITH_GREEN` value to a backend. `None` is the variable being unset (or
/// unreadable), which means the caller expressed no preference.
///
/// Unrecognized values fall to the platform default rather than to os threads,
/// so the only values that move the backend are the ones spelled out here. A
/// typo like `PITH_GREEN=maybe` then behaves exactly like not setting the
/// variable, which is easier to reason about than a rule where some unknown
/// values mean "off" and the absent one means "default".
///
/// The off spellings are deliberately generous. `PITH_GREEN=0` is the escape
/// hatch for anyone the linux default hurts, and someone reaching for it who
/// writes `no` or `NO` must not silently get green instead: that is the one
/// misreading with a real cost. Values are trimmed and lowercased for the same
/// reason.
fn backend_from_env(value: Option<&str>) -> Backend {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1") | Some("on") | Some("true") | Some("yes") | Some("y") => Backend::Green,
        Some("0") | Some("off") | Some("false") | Some("no") | Some("n") => Backend::OsThread,
        _ => platform_default(),
    }
}

/// Read `PITH_GREEN` once and cache the choice. Follows the same env-flag
/// pattern as the struct freelist toggle in `runtime_core`: parse on first
/// use, store in a `OnceLock`, never look again.
pub(crate) fn backend() -> Backend {
    static BACKEND: OnceLock<Backend> = OnceLock::new();
    *BACKEND.get_or_init(|| backend_from_env(std::env::var("PITH_GREEN").ok().as_deref()))
}

/// A generation keeps its low 31 bits. It lives in bits 32..62 of a task
/// handle, leaving the sign bit clear so a handle is always a positive `i64`
/// (0 stays "no task").
pub(super) const GEN_MASK: u32 = 0x7fff_ffff;

/// Pack a slot index and its generation into the pith-facing task handle, the
/// encoding both backends share. The low 32 bits hold `index + 1`, so index 0
/// still yields a nonzero handle and 0 stays reserved for "no task"; the
/// generation sits above. Each backend bumps a slot's generation when it
/// reuses the slot, so a stale handle stops resolving.
pub(super) fn make_handle(index: usize, generation: u32) -> i64 {
    (((generation & GEN_MASK) as u64) << 32 | ((index as u64) + 1)) as i64
}

/// Split a task handle back into `(index, generation)`, or `None` for 0 or
/// garbage.
pub(super) fn split_handle(handle: i64) -> Option<(usize, u32)> {
    if handle <= 0 {
        return None;
    }
    let bits = handle as u64;
    let low = bits & 0xffff_ffff;
    if low == 0 {
        return None;
    }
    Some(((low - 1) as usize, (bits >> 32) as u32 & GEN_MASK))
}

/// Invoke a compiler-emitted Pith closure body through the closure ABI
/// (`extern "C" fn(i64) -> i64`). Returns `0` if the handle is invalid.
///
/// Shared by both the OS-thread and green-thread task backends so the ABI
/// transmute lives in exactly one place.
///
/// # Safety
/// `closure_handle` must be a valid Pith closure handle kept alive for the call.
pub(crate) unsafe fn invoke_closure(closure_handle: i64) -> i64 {
    // SAFETY: `pith_closure_get_fn` validates `closure_handle` and returns 0 for anything invalid.
    let func_ptr = unsafe { crate::pith_closure_get_fn(closure_handle) };
    if func_ptr == 0 {
        return 0;
    }
    // SAFETY: `func_ptr` came from a valid Pith closure header matching `extern "C" fn(i64) -> i64`.
    // panic-guard: calling a compiler-emitted closure body through the pith closure abi.
    let func: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(func_ptr as *const ()) };
    func(closure_handle)
}

/// Spawn a task running `closure_handle`, returning its task handle.
///
/// # Safety
/// `closure_handle` must be a valid closure handle or 0 (validated downstream).
pub(crate) unsafe fn spawn(closure_handle: i64) -> i64 {
    match backend() {
        // SAFETY: Preconditions forwarded from caller.
        Backend::OsThread => unsafe { task::os_thread_spawn(closure_handle) },
        // SAFETY: Preconditions forwarded from caller.
        Backend::Green => unsafe { green::green_spawn(closure_handle) },
    }
}

/// Await a task and take its result, or `None` when an earlier await took it or
/// the task was detached.
pub(crate) fn await_task(task_handle: i64) -> Option<i64> {
    match backend() {
        Backend::OsThread => task::os_thread_await(task_handle),
        // an os-thread caller blocks on the task's condvar; a green task
        // parks its coroutine instead (see `green_await`).
        Backend::Green => green::green_await(task_handle),
    }
}

/// Is a task finished? Routed through the seam so it consults whichever backend
/// actually owns the task (the green slab or the os-thread table).
pub(crate) fn task_is_done(task_handle: i64) -> i64 {
    match backend() {
        Backend::OsThread => task::os_thread_is_done(task_handle),
        Backend::Green => green::green_is_done(task_handle),
    }
}

/// Detach a task (drop the join side). Routed through the seam for the same
/// reason as `task_is_done`.
pub(crate) fn task_detach(task_handle: i64) {
    match backend() {
        Backend::OsThread => task::os_thread_detach(task_handle),
        Backend::Green => green::green_detach(task_handle),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `backend()` caches in a `OnceLock` and reads the ambient process env, so
    // it cannot be exercised more than once per test binary. The parsing lives
    // in `backend_from_env`, which is pure, and that is what these cover.

    // generation 0 is `index + 1`, a generation rides above, and the sign bit
    // stays clear so 0 means "no task".
    #[test]
    fn handle_codec_round_trips() {
        assert_eq!(make_handle(0, 0), 1);
        assert_eq!(make_handle(41, 0), 42);
        assert_eq!(split_handle(42), Some((41, 0)));

        let h = make_handle(41, 7);
        assert_eq!(split_handle(h), Some((41, 7)));
        assert!(h > 0);

        assert_eq!(split_handle(0), None);
        assert_eq!(split_handle(-5), None);

        // the top generation bit is masked off, so the handle never goes negative.
        let hi = make_handle(3, GEN_MASK);
        assert!(hi > 0);
        assert_eq!(split_handle(hi), Some((3, GEN_MASK)));
    }

    #[test]
    fn unset_falls_to_the_platform_default() {
        assert_eq!(backend_from_env(None), platform_default());
    }

    #[test]
    fn platform_default_is_green_on_reactor_platforms() {
        if cfg!(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "openbsd",
            target_os = "netbsd",
        )) {
            assert_eq!(platform_default(), Backend::Green);
        } else {
            assert_eq!(platform_default(), Backend::OsThread);
        }
    }

    #[test]
    fn on_spellings_force_green() {
        for value in ["1", "on", "true", "yes", "y", "ON", "True", " on "] {
            assert_eq!(backend_from_env(Some(value)), Backend::Green, "{value:?}");
        }
    }

    #[test]
    fn off_spellings_force_os_threads() {
        for value in ["0", "off", "false", "no", "n", "OFF", "False", " off ", "NO"] {
            assert_eq!(backend_from_env(Some(value)), Backend::OsThread, "{value:?}");
        }
    }

    #[test]
    fn unrecognized_values_behave_like_unset() {
        for value in ["", "maybe", "2", "green", "osthread"] {
            assert_eq!(backend_from_env(Some(value)), platform_default(), "{value:?}");
        }
    }

    #[test]
    fn the_cached_backend_agrees_with_the_ambient_env() {
        // Whatever the harness was launched with, the cached choice has to be
        // the one the parser would make for it.
        let expected = backend_from_env(std::env::var("PITH_GREEN").ok().as_deref());
        assert_eq!(backend(), expected);
    }
}
