//! Pipes to the programs that this one starts, for `std.runtime.pipe`.
//!
//! This program's end of a pipe has a handle, like a socket (see `handle`). What is here
//! depends on the system's headers: a new pipe that no other program inherits, and a
//! descriptor that tells when a child ends.

use super::handle::register;
use super::{set_errno, set_nonblocking};
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};

/// The pipe's end under a number that isn't a standard stream's, where a new program would
/// get its own.
fn above_standard(end: OwnedFd) -> io::Result<OwnedFd> {
    if end.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(end);
    }
    end.try_clone()
}

fn open(to_read: bool) -> io::Result<(i64, OwnedFd)> {
    let (reader, writer) = io::pipe()?;
    let (reader, writer) = (above_standard(reader.into())?, above_standard(writer.into())?);
    let (ours, theirs) = if to_read { (reader, writer) } else { (writer, reader) };
    set_nonblocking(ours.as_raw_fd());
    Ok((register(ours)?, theirs))
}

/// Create a pipe. Returns a handle for this program's end, to read from or to write to, and
/// stores the number of the other one. Returns 0 and sets `errno` when that fails.
///
/// # Safety
/// `other` must be writable for an `i64`.
#[no_mangle]
pub unsafe extern "C" fn pith_pipe_open(to_read: i64, other: *mut i64) -> i64 {
    match open(to_read != 0) {
        Ok((handle, theirs)) => {
            // SAFETY: Guaranteed by the caller.
            unsafe { *other = theirs.into_raw_fd().into() };
            handle
        }
        Err(error) => {
            set_errno(error.raw_os_error().unwrap_or(0));
            0
        }
    }
}

/// A handle that can be read once a child has ended, or 0 when there is no such thing: only
/// Linux has it, from version 5.3 on. The child must not have been waited for, or its
/// number may be another program's.
#[no_mangle]
pub extern "C" fn pith_pipe_to_child(child: i64) -> i64 {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::FromRawFd;

        // SAFETY: `pidfd_open` takes a process id and flags, and returns a new descriptor or -1.
        let file = unsafe { libc::syscall(libc::SYS_pidfd_open, child as libc::pid_t, 0) };
        if file >= 0 {
            // SAFETY: nothing else has the new descriptor.
            return register(unsafe { OwnedFd::from_raw_fd(file as i32) }).unwrap_or(0);
        }
    }
    let _ = child;
    0
}

#[cfg(test)]
mod tests {
    use super::super::handle::*;
    use super::*;

    fn flags(fd: i32, what: i32) -> i32 {
        // SAFETY: asks for the flags of a descriptor that the test holds open.
        unsafe { libc::fcntl(fd, what) }
    }

    #[test]
    fn a_new_program_gets_only_the_end_that_it_is_given() {
        let (handle, theirs) = open(true).expect("a pipe");
        let ours = pith_handle_hold(handle) as i32;
        for fd in [ours, theirs.as_raw_fd()] {
            assert!(fd > libc::STDERR_FILENO);
            assert_eq!(flags(fd, libc::F_GETFD) & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
        // the program's end waits as usual, and this one never does
        assert_eq!(flags(theirs.as_raw_fd(), libc::F_GETFL) & libc::O_NONBLOCK, 0);
        assert_ne!(flags(ours, libc::F_GETFL) & libc::O_NONBLOCK, 0);
        assert_eq!(pith_handle_release(handle), 1);
        assert_eq!(pith_handle_close(handle), 1);
    }

    #[test]
    fn a_close_ends_a_wait_for_a_pipe() {
        let (handle, _theirs) = open(true).expect("a pipe");
        let waiter = std::thread::spawn(move || pith_handle_wait(handle, 1, -1));
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(pith_handle_close(handle), 1);
        assert_eq!(waiter.join().expect("the waiter panicked"), -1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_can_be_waited_for() {
        let mut child = std::process::Command::new("true").spawn().expect("started");
        let handle = pith_pipe_to_child(child.id().into());
        if handle != 0 {
            assert_eq!(pith_handle_wait(handle, 1, -1), 1);
            assert!(child.try_wait().expect("asked").is_some());
            assert_eq!(pith_handle_close(handle), 1);
        }
        assert_eq!(pith_pipe_to_child(-1), 0);
    }
}
