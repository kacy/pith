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

/// An errand can wait for a slow disk, so there is room for many.
static POOL: Pool = Pool::sharded("pith-errand", 16, 16).brief();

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
