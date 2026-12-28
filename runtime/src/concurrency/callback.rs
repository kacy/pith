//! Pith functions that C calls.
//!
//! C can hold locks and per-thread state while it calls back, so a green task must not
//! park or move to another thread until the function has returned. For that long the
//! thread looks like one without a task, as the main thread does: everything that waits
//! blocks the thread, and nothing preempts it. A runtime error in the function stops the
//! program, since C stands between it and an `isolate_call` further out.
//!
//! C has to call from the thread that called C. One from a thread of its own stops the
//! program, and so does one from a `blocking` C function: see `stack_guard::runs_pith`.

use super::green;
use crate::failure::{self, Frame};

/// What a callback puts aside while it runs, in its caller's stack frame.
#[repr(C)]
pub struct Interrupted {
    suspended: green::Suspended,
    frame: *mut Frame,
}

/// How many words the code in front of a callback keeps for an `Interrupted`.
const WORDS: usize = 5;
const _: () = assert!(size_of::<Interrupted>() == WORDS * 8);

/// Start running a function that C called.
///
/// # Safety
/// `interrupted` must be the address of 5 words that stay until `pith_callback_leave`.
#[no_mangle]
pub unsafe extern "C" fn pith_callback_enter(interrupted: i64) {
    if !crate::stack_guard::runs_pith() {
        runtime_fatal!(
            "C called a Pith function from a thread that Pith didn't start, or from a blocking call"
        );
    }
    let frame = failure::take_frames();
    let suspended = green::suspend();
    // SAFETY: Caller guarantees room for the struct there.
    unsafe { (interrupted as *mut Interrupted).write(Interrupted { suspended, frame }) };
}

/// Go back to C.
///
/// # Safety
/// `interrupted` must be what `pith_callback_enter` was given on this thread, last.
#[no_mangle]
pub unsafe extern "C" fn pith_callback_leave(interrupted: i64) {
    // SAFETY: `pith_callback_enter` wrote it.
    let Interrupted { suspended, frame } = unsafe { (interrupted as *mut Interrupted).read() };
    green::resume(suspended);
    failure::set_head(frame);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_core::tls::TlsMap;

    #[test]
    fn a_task_is_put_aside_while_c_runs_a_function() {
        crate::stack_guard::enter_thread();
        let mut map = TlsMap::new();
        let map: *mut TlsMap = &mut map;
        let (task, before) = green::swap_task_identity(Some(7), map);
        let mut outer = [0i64; WORDS];
        let mut inner = [0i64; WORDS];
        // SAFETY: both arrays have room and outlive the calls.
        unsafe {
            pith_callback_enter(outer.as_mut_ptr() as i64);
            assert_eq!(green::current_task(), None, "the task can't park");
            assert_eq!(green::current_task_tls(), Some(map), "its thread-locals are still its own");
            pith_callback_enter(inner.as_mut_ptr() as i64);
            assert_eq!(green::current_task_tls(), Some(map));
            pith_callback_leave(inner.as_ptr() as i64);
            assert_eq!((green::current_task(), green::running_task()), (None, Some(7)));
            pith_callback_leave(outer.as_ptr() as i64);
        }
        assert_eq!(green::current_task(), Some(7));
        green::swap_task_identity(task, before);
        assert_eq!(green::running_task(), None);
    }
}
