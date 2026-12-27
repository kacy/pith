//! What a signal such as Ctrl-C does to `pith` while it has a temporary
//! directory, or a program of the user's that is running.

use std::ffi::c_void;
use std::io::Read;
use std::os::fd::IntoRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::Duration;

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;
const SIG_ERR: usize = usize::MAX;

unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn raise(sig: i32) -> i32;
    fn write(fd: i32, bytes: *const c_void, count: usize) -> isize;
}

/// The directories to remove when a signal ends this process.
static DIRECTORIES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Where the handler reports a signal to the thread that removes them.
static REPORTS: AtomicI32 = AtomicI32::new(-1);

/// Remove `dir` when a signal ends this process, until `forget` is called.
pub(crate) fn remove_when_interrupted(dir: &Path) {
    static START: Once = Once::new();
    START.call_once(watch);
    DIRECTORIES.lock().unwrap_or_else(PoisonError::into_inner).push(dir.into());
}

pub(crate) fn forget(dir: &Path) {
    DIRECTORIES.lock().unwrap_or_else(PoisonError::into_inner).retain(|known| known != dir);
}

/// A handler may not allocate or take a lock, so it passes the signal on to a
/// thread that may. Without the pipe or the thread, signals work as before.
fn watch() {
    let Ok((mut reports, sender)) = std::io::pipe() else { return };
    let remover = std::thread::Builder::new().spawn(move || {
        let mut sig = [0];
        if reports.read_exact(&mut sig).is_ok() {
            remove_and_end(sig[0].into());
        }
    });
    if remover.is_err() {
        return;
    }
    REPORTS.store(sender.into_raw_fd(), Ordering::Release);
    for sig in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: `report` does only what a signal handler may do. A signal that
        // was ignored, as under `nohup`, stays ignored.
        unsafe {
            if signal(sig, report as *const () as usize) == SIG_IGN {
                signal(sig, SIG_IGN);
            }
        }
    }
}

extern "C" fn report(sig: i32) {
    let byte = sig as u8;
    // SAFETY: `write` may be called from a handler, and `byte` is one byte.
    unsafe { write(REPORTS.load(Ordering::Acquire), (&raw const byte).cast(), 1) };
}

/// Remove the directories, then let the signal end the process as it would have,
/// so that a shell sees the same status. The lock is kept, so no directory is
/// added meanwhile. A tool that is still writing to one can make a removal fail.
fn remove_and_end(sig: i32) {
    let directories = DIRECTORIES.lock().unwrap_or_else(PoisonError::into_inner);
    for dir in directories.iter() {
        for _ in 0..20 {
            if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // SAFETY: restoring the default action and raising a signal are always allowed.
    unsafe {
        signal(sig, SIG_DFL);
        raise(sig);
    }
}

/// While this lives, Ctrl-C interrupts the program that `pith run` started and
/// not `pith`, which then reports how the program ended.
pub(crate) struct IgnoreSigint(usize);

impl IgnoreSigint {
    /// Enter this only after `Command::spawn()`: a child inherits an ignored signal.
    pub(crate) fn enter() -> Self {
        // SAFETY: ignoring a signal is always allowed. `Drop` restores the action.
        Self(unsafe { signal(SIGINT, SIG_IGN) })
    }
}

impl Drop for IgnoreSigint {
    fn drop(&mut self) {
        if self.0 != SIG_ERR {
            // SAFETY: the action is the one that `signal` returned.
            unsafe { signal(SIGINT, self.0) };
        }
    }
}
