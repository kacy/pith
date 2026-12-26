//! Starting operating system threads, and knowing whether the program has.
//!
//! Any thread may hold a string, a bytes value or a container, so an update of
//! its count normally takes a locked instruction. While the process has only
//! the thread it started with there is nobody to share with, and a plain load
//! and store do. Many programs never start a second thread.
//!
//! One flag covers every count, so there is no value to mark and no mark to
//! miss. It holds as long as no thread starts behind its back: [`start`] is the
//! only place the runtime starts one, and `tooling/check_no_panics.sh` fails on
//! any other. A signal handler interrupts a plain update without breaking it as
//! long as it leaves counts alone, and the runtime's handlers do.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

/// Whether the first thread is still the only one there has been. It never goes
/// back to true: most of the runtime's threads live as long as the process, and
/// nothing keeps track of the ones that end. The unit tests run on threads that
/// [`start`] knows nothing about, so there it is false from the beginning.
/// Exported for the string counts generated code updates in place.
#[no_mangle]
pub static PITH_ALONE: AtomicBool = AtomicBool::new(!cfg!(test));

/// Whether counts can be updated without a locked instruction. The answer can
/// only change under a caller that starts a thread itself.
#[inline(always)]
pub(crate) fn alone() -> bool {
    PITH_ALONE.load(Ordering::Relaxed)
}

/// Use locked counts from here on, whether or not a thread is ever started.
pub(crate) fn assume_company() {
    PITH_ALONE.store(false, Ordering::Relaxed);
}

/// Start a thread. Clearing the flag first is enough for both sides: whatever
/// this thread did before the start, plain count updates included, is visible
/// to the new thread, and so is the cleared flag.
pub(crate) fn start<T, F>(name: Option<String>, body: F) -> std::io::Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    assume_company();
    // panic-guard: the one place a thread is started, with the flag cleared.
    let mut builder = std::thread::Builder::new();
    if let Some(name) = name {
        builder = builder.name(name);
    }
    builder.spawn(body)
}
