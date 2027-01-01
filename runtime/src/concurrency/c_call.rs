//! Calls of the C functions that a program declares as `blocking`.
//!
//! The compiler makes a function for each of them. It takes the address of some words in
//! the caller's stack frame, loads the arguments from there, makes the C call, and
//! writes the result to the first word. It touches no other value of the program, so a
//! pool thread can run it (see `blocking`), and the frame stays where it is while the
//! task waits.

use super::blocking::{self, Pool};
use crate::fdio::{errno, set_errno};
use crate::stack_guard;

/// A C call can wait for something that another one has to do first, so there is room
/// for many. Most of them answer at once.
static POOL: Pool = Pool::sharded("pith-c", 16, 64).brief().quick();

/// Would the next call of this task go to a pool thread? Then a few calls in a row are
/// better made there together, as an errand.
#[no_mangle]
pub extern "C" fn pith_calls_go_to_pool() -> i64 {
    POOL.takes_next() as i64
}

/// Run a quick blocking native operation on `c_call::POOL`, borrowing caller
/// data on the inline fast path and copying only when offloading to a pool thread.
pub(crate) fn run_borrowed<T, FHere, FMake, FPool>(here: FHere, make_pool_job: FMake) -> T
where
    T: Default + Send + 'static,
    FHere: FnOnce() -> T,
    FMake: FnOnce() -> FPool,
    FPool: FnOnce() -> T + Send + 'static,
{
    blocking::run_borrowed(&POOL, here, make_pool_job)
}

/// Make a C call that may take a while, without holding up the other tasks. Its errno
/// becomes the one of the calling thread, and is 0 if C left it alone.
///
/// # Safety
/// `call` must be the address of a function that takes `words` and runs no Pith code,
/// and `words` must stay valid until this returns.
#[no_mangle]
pub unsafe extern "C" fn pith_call_blocking(call: i64, words: i64) {
    // SAFETY: Caller guarantees it is a function of this type.
    // panic-guard: the emitter passes the address of a caller that it made with this type.
    let call = unsafe { std::mem::transmute::<i64, unsafe extern "C" fn(i64)>(call) };
    let code = blocking::run(&POOL, move || {
        set_errno(0);
        // SAFETY: Caller guarantees that `words` is what it takes. This thread waits for
        // the job, so they are still valid.
        stack_guard::without_pith(|| unsafe { call(words) });
        errno()
    });
    set_errno(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn add(words: i64) {
        // SAFETY: the tests pass the address of two words.
        let words = unsafe { &mut *(words as *mut [i64; 2]) };
        assert!(!stack_guard::runs_pith(), "C can't call the program back from here");
        words[0] += words[1];
        if words[0] < 0 {
            set_errno(libc::ERANGE);
        }
    }

    #[test]
    fn a_call_gives_its_result_and_errno() {
        stack_guard::enter_thread();
        for (mut words, sum, code) in [([2i64, 3], 5, 0), ([2, -3], -1, libc::ERANGE)] {
            set_errno(libc::EBADF);
            // SAFETY: `words` outlives the call.
            unsafe { pith_call_blocking(add as *const () as i64, words.as_mut_ptr() as i64) };
            assert_eq!((words[0], errno()), (sum, code));
        }
        assert!(stack_guard::runs_pith());
    }
}
