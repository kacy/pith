//! process-level builtins: exit, sleep, clocks, the arguments, where the
//! environment is, and float formatting.

use std::sync::OnceLock;
use std::time::Instant;

/// Process-start reference point for the monotonic clock.
///
/// `Instant` is guaranteed monotonic (never runs backwards), so measuring
/// against a fixed start gives us a stable nanosecond timeline for the life
/// of the process.
static MONO_START: OnceLock<Instant> = OnceLock::new();

/// Exit the program with given status code
#[no_mangle]
pub extern "C" fn pith_exit(code: i64) {
    // panic-guard: this is pith's own exit builtin, not a trap.
    std::process::exit(code as i32);
}

/// Sleep for given number of milliseconds.
///
/// from inside a green task this parks the *task* on the reactor's timer heap
/// and gives the worker back: a sleeping task must not stall every other task
/// queued on its worker.
/// `current_task()` is `None` on the main thread, on any plain OS thread, and
/// on the whole os-thread backend, and there blocking the thread is exactly
/// right. on non-linux there is no reactor and `netpoll`'s fallback blocks the
/// worker, consistent with how socket waits degrade there.
#[no_mangle]
pub extern "C" fn pith_sleep(ms: i64) {
    // a negative duration is not a very long one: `ms as u64` turns -5 into
    // about 584 million years, which is indistinguishable from a hang. clamp
    // first, so both paths below see a duration that means what it says.
    let ms = ms.max(0);
    if let Some(task) = crate::concurrency::green::current_task() {
        crate::netpoll::sleep_task(ms, task);
        return;
    }
    // the blocking arm sits in the kernel for the whole duration touching no
    // heap handle, so it is a native window for the cycle collector; the
    // bracket's exit re-checks the stop request before pith code resumes.
    let _native = crate::cycle::native_bracket();
    std::thread::sleep(std::time::Duration::from_millis(ms as u64));
}

/// Get current time in milliseconds since epoch
#[no_mangle]
pub extern "C" fn pith_time() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Get a monotonic timestamp in nanoseconds.
///
/// Unlike `pith_time`, this is not wall-clock time: it only ever increases and
/// is unaffected by clock adjustments, so it is safe for measuring durations.
/// The value is relative to a fixed process-start point, not any epoch.
#[no_mangle]
pub extern "C" fn pith_time_nanos() -> i64 {
    let start = MONO_START.get_or_init(Instant::now);
    start.elapsed().as_nanos() as i64
}

/// The variables that this process was started with, as C has them: the address of each
/// entry `NAME=value`, and null after the last. Nothing in the runtime changes them, see
/// `std.runtime.environment`.
#[no_mangle]
pub extern "C" fn pith_environment() -> *const *const libc::c_char {
    #[cfg(target_vendor = "apple")]
    // SAFETY: `_NSGetEnviron` returns the address of the process's `environ`.
    unsafe {
        *libc::_NSGetEnviron() as *const *const libc::c_char
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        extern "C" {
            static environ: *const *const libc::c_char;
        }
        // SAFETY: C sets `environ` before `main`, and nothing here writes to it.
        unsafe { environ }
    }
}

/// Maximum decimal precision accepted by `pith_fmt_float`.
const MAX_FLOAT_PRECISION: i64 = 1024;

/// Format float with given precision
/// Returns C string. Caller must free.
#[no_mangle]
pub unsafe extern "C" fn pith_fmt_float(n: f64, precision: i64) -> *mut i8 {
    let precision = precision.clamp(0, MAX_FLOAT_PRECISION) as usize;
    let s = format!("{:.1$}", n, precision);
    crate::pith_copy_bytes_to_cstring(s.as_bytes())
}

/// Get command-line arguments as a Pith list of C string pointers.
#[no_mangle]
pub unsafe extern "C" fn pith_args() -> crate::collections::list::PithList {
    use crate::collections::list::{pith_list_new_cstr, pith_list_push_value};
    use std::env;

    // SAFETY: Allocates a fresh string-tagged list.
    let list = unsafe { pith_list_new_cstr() };

    for arg in env::args_os() {
        let lossy = arg.to_string_lossy();
        let arg_ptr = crate::pith_copy_bytes_to_cstring(lossy.as_bytes());
        // SAFETY: `list` is freshly allocated and `arg_ptr` is a valid heap cstring.
        unsafe {
            pith_list_push_value(list, arg_ptr as i64);
            crate::pith_cstring_release(arg_ptr as *const i8);
        }
    }

    list
}
