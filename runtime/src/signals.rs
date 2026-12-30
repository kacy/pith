//! The part of signals that has to run inside a signal handler, for
//! `std.runtime.signals`.
//!
//! A handler runs on whatever thread the kernel picks, at whatever instruction that
//! thread is. It may only call functions that are safe there: no allocation and no locks,
//! which nearly everything else in the runtime has. So the handler here writes the number
//! of the signal to a pipe, and Pith code reads the other end.
//!
//! `signalfd` would also work on Linux, but it needs the signals blocked in every thread,
//! and the threads that run tasks start at different times. A handler counts for the whole
//! process, and a pipe can be waited for on every system.

use crate::fdio::{errno_location, set_nonblocking};
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Once, OnceLock};

/// The end of the pipe that the handler writes to, or -1 before there is one. The handler
/// can load an atomic, but not take a lock.
static WRITER: AtomicI32 = AtomicI32::new(-1);

/// Runs on any thread at any instruction, so everything here must be safe in a handler.
///
/// A full pipe drops the number, which is fine: a program that has thousands of signals
/// waiting for it learns nothing from another one.
extern "C" fn handle_signal(signal: libc::c_int) {
    let writer = WRITER.load(Ordering::Relaxed);
    if writer < 0 {
        return;
    }
    let number = signal as u8;
    // SAFETY: a write of one byte to our own pipe, which never waits, is allowed in a
    // handler. The code that was interrupted may be about to read `errno`, so it's put back.
    unsafe {
        let errno = *errno_location();
        libc::write(writer, &number as *const u8 as *const libc::c_void, 1);
        *errno_location() = errno;
    }
}

/// The end of the pipe to read, or -1 if there can't be one. No other program gets the
/// ends, and neither of them ever waits.
fn reader() -> i32 {
    static READER: OnceLock<i32> = OnceLock::new();
    *READER.get_or_init(|| {
        let Ok((reader, writer)) = std::io::pipe() else {
            return -1;
        };
        let (reader, writer): (OwnedFd, OwnedFd) = (reader.into(), writer.into());
        set_nonblocking(reader.as_raw_fd());
        set_nonblocking(writer.as_raw_fd());
        WRITER.store(writer.into_raw_fd(), Ordering::Release);
        reader.into_raw_fd()
    })
}

/// stop SIGPIPE from killing this process, once, for the life of it.
///
/// writing to a socket whose peer has gone raises SIGPIPE, whose default
/// disposition is to terminate, so a server that answers a client which hung up
/// a moment early dies, silently, with no diagnostic and no chance to log. every
/// server runtime turns this off (rust's own `lang_start` does it, and go and
/// nginx do the equivalent); pith never saw that, because a pith binary's `main`
/// is generated code that links this runtime as a static library and never runs
/// rust's startup path.
///
/// with the signal ignored the failing `write` returns `EPIPE` instead, which
/// every caller in the runtime already treats as "the connection is gone", the
/// same answer it gets from a reset. a process that genuinely wants to die on a
/// broken pipe can still say so: `std.signal` replaces this disposition, since it
/// runs later.
///
/// called from the socket entry points, and by `std.runtime.process` when it starts a
/// child, rather than at startup: a program that never opens a socket or a child's stdin
/// pipe cannot raise SIGPIPE there. a child that has exited is the other peer that a write
/// can miss (#1153).
#[no_mangle]
pub extern "C" fn pith_ignore_sigpipe() {
    static SIGPIPE_ONCE: Once = Once::new();
    SIGPIPE_ONCE.call_once(|| {
        // SAFETY: `signal` with SIG_IGN on a catchable signal, before any thread
        // of ours can be writing to a socket: this runs on the path that
        // creates the first one.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    });
}

/// Whether a signal belongs to the kernel or to the runtime: the ones that nothing can
/// catch, and the ones for a fault, which would only happen again after the handler.
#[no_mangle]
pub extern "C" fn pith_signal_is_reserved(signal: i64) -> i64 {
    let reserved = [
        libc::SIGKILL,
        libc::SIGSTOP,
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGABRT,
        libc::SIGTRAP,
        libc::SIGSYS,
    ];
    (signal < 1 || reserved.contains(&(signal as libc::c_int))).into()
}

/// Have the handler write a signal's number to the pipe from now on. Returns the end of
/// the pipe to read, or -1 when the system refuses.
#[no_mangle]
pub extern "C" fn pith_signal_catch(signal: i64) -> i64 {
    let reader = reader();
    if reader < 0 || !(1..=255).contains(&signal) {
        return -1;
    }
    // SAFETY: zero is valid for every field, and the ones that matter are set.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_signal as *const () as usize;
    // system calls that the signal interrupts go on afterwards
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: `action` is a local with a handler that may run at any time.
    let is_set = unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signal as libc::c_int, &action, std::ptr::null_mut()) == 0
    };
    if is_set {
        reader.into()
    } else {
        -1
    }
}

/// The process that gets the signals which end this one, or 0.
static HEIR: AtomicI32 = AtomicI32::new(0);

/// Pass a signal on, and then let it end this process.
extern "C" fn pass_on(signal: libc::c_int) {
    let heir = HEIR.load(Ordering::Relaxed);
    // SAFETY: a handler may call these three. The signal is blocked until this returns.
    unsafe {
        if heir > 0 {
            libc::kill(heir, signal);
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Have the signals that ask this process to stop go to one that it waits for as well, so
/// that this one doesn't stay behind. 0 ends that. A signal that the program catches or
/// ignores is left alone. So is SIGINT, which a terminal sends to both.
#[no_mangle]
pub extern "C" fn pith_signals_pass_on(process: i64) {
    HEIR.store(process as i32, Ordering::Relaxed);
    let handler = pass_on as *const () as libc::sighandler_t;
    let (from, to) = match process {
        0 => (handler, libc::SIG_DFL),
        _ => (libc::SIG_DFL, handler),
    };
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: zero is valid for every field, and both actions may run at any time.
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut current);
            if current.sa_sigaction == from {
                libc::signal(signal, to);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // std.signal has these numbers itself
    #[test]
    fn the_numbers_in_std_signal_are_the_ones_of_this_system() {
        let of_std = [1, 2, 3, 15, 28];
        let of_libc = [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGWINCH,
        ];
        assert_eq!(of_std, of_libc);
    }

    #[test]
    fn a_fault_is_reserved() {
        assert_eq!(pith_signal_is_reserved(libc::SIGSEGV.into()), 1);
        assert_eq!(pith_signal_is_reserved(libc::SIGKILL.into()), 1);
        assert_eq!(pith_signal_is_reserved(libc::SIGTERM.into()), 0);
    }

    #[test]
    fn a_signal_writes_its_number() {
        assert_eq!(pith_signal_catch(0), -1);
        assert_eq!(pith_signal_catch(100), -1);
        assert_eq!(pith_signal_catch(libc::SIGKILL.into()), -1);
        let reader = pith_signal_catch(libc::SIGUSR1.into()) as i32;
        assert!(reader > 2);
        let mut number = 0u8;
        // SAFETY: the handler for the signal is set, it runs before `raise` returns, and
        // the pipe never waits.
        let read = unsafe {
            libc::raise(libc::SIGUSR1);
            libc::read(reader, &mut number as *mut u8 as *mut libc::c_void, 1)
        };
        assert_eq!((read, i32::from(number)), (1, libc::SIGUSR1));
    }
}
