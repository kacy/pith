//! Pith code that makes many system calls in a row, such as a walk through a directory.
//!
//! `std` hands it over as a closure (`std/runtime/errand.pith`), which then runs on a pool
//! thread, or right here when this worker has no other task. That's one trip for all of
//! the calls, where a `blocking` C function makes one trip each.
//!
//! For that long the task is put aside as in a callback from C: it can't park or move,
//! what waits blocks the thread, and a runtime error stops the program.

use super::{blocking, blocking::Pool, scheduler};
use crate::failure;

/// An errand can wait for a slow disk or for the other end of a named pipe, so there is
/// room for as many as there is for C calls. `.quick()` allows the last green worker to
/// run brief page-cache errands inline after consecutive quick calls, matching `c_call`.
static POOL: Pool = Pool::sharded("pith-errand", 16, 64).brief().quick();

/// Whether the calling thread is running a green task (`1`) or not (`0`).
/// Lets `std.runtime.errand` run work directly on `main` and OS-thread tasks
/// without allocating an errand closure or result `List`.
#[no_mangle]
pub extern "C" fn pith_errand_in_task() -> i64 {
    (scheduler::backend() == scheduler::Backend::Green && super::green::current_task().is_some())
        as i64
}

/// Run a closure that takes nothing and returns nothing.
///
/// # Safety
/// `work` must be a live closure of that type.
#[no_mangle]
pub unsafe extern "C" fn pith_run_errand(work: i64) {
    let frame = failure::take_frames();
    blocking::run_program(&POOL, move || {
        // SAFETY: Caller guarantees the closure, and keeps it until this returns.
        unsafe { scheduler::invoke_closure(work) };
    });
    failure::set_head(frame);
}
