//! Pipes to the programs that this one starts, for `std.runtime.pipe`.
//!
//! Reading and writing is in Pith. What is here depends on the system's headers or on the
//! reactor: a new pipe that no other program inherits, and its `fd_handle`, which ends a
//! wait when another task closes the pipe.

use super::set_nonblocking;
use super::wait::{wait_guarded, wait_guarded_level};
use crate::fd_handle::{self, FdKind};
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

/// A handle for a descriptor, or 0 when there are too many. The handle closes it.
fn register(file: OwnedFd) -> i64 {
    let handle = fd_handle::open(file.as_raw_fd(), FdKind::Pipe);
    if handle != 0 {
        let _ = file.into_raw_fd();
    }
    handle
}

fn open(to_read: bool) -> io::Result<(i64, OwnedFd)> {
    let (reader, writer) = io::pipe()?;
    let (reader, writer) = (above_standard(reader.into())?, above_standard(writer.into())?);
    let (ours, theirs) = if to_read { (reader, writer) } else { (writer, reader) };
    set_nonblocking(ours.as_raw_fd());
    Ok((register(ours), theirs))
}

/// Create a pipe. Returns a handle for this program's end, to read from or to write to, and
/// stores the number of the other one. Returns 0 and sets `errno` when that fails.
///
/// # Safety
/// `other` must be writable for an `i64`.
#[no_mangle]
pub unsafe extern "C" fn pith_pipe_open(to_read: i64, other: *mut i64) -> i64 {
    match open(to_read != 0) {
        Ok((handle, theirs)) if handle != 0 => {
            // SAFETY: Guaranteed by the caller.
            unsafe { *other = theirs.into_raw_fd().into() };
            handle
        }
        Ok(_) => {
            super::set_errno(libc::EMFILE);
            0
        }
        Err(_) => 0,
    }
}

/// The number behind a handle, which stays the pipe's until `pith_pipe_release`. -1 when
/// the pipe is closed.
#[no_mangle]
pub extern "C" fn pith_pipe_hold(handle: i64) -> i64 {
    fd_handle::acquire(handle, FdKind::Pipe).map_or(-1, |guard| guard.keep().into())
}

/// End one `pith_pipe_hold`. `errno` stays as it is.
#[no_mangle]
pub extern "C" fn pith_pipe_release(handle: i64) {
    fd_handle::release(handle);
}

/// Wait until a pipe that a call just found not to be ready can be read or written. Returns
/// 1 then, and -1 when it's closed.
#[no_mangle]
pub extern "C" fn pith_pipe_wait(handle: i64, to_read: i64) -> i64 {
    fd_handle::acquire(handle, FdKind::Pipe)
        .map_or(-1, |guard| wait_guarded(&guard, to_read != 0, -1))
}

/// Wait until a pipe can be read or written, but for at most `timeout_ms`. Returns 1 then, 0
/// once the time is up, and -1 when it's closed.
#[no_mangle]
pub extern "C" fn pith_pipe_ready(handle: i64, to_read: i64, timeout_ms: i64) -> i64 {
    fd_handle::acquire(handle, FdKind::Pipe)
        .map_or(-1, |guard| wait_guarded_level(&guard, to_read != 0, timeout_ms))
}

/// Close a pipe, and end the calls that wait for it. Returns 0 when it was closed already.
#[no_mangle]
pub extern "C" fn pith_pipe_close(handle: i64) -> i64 {
    fd_handle::close(handle).into()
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
            return register(unsafe { OwnedFd::from_raw_fd(file as i32) });
        }
    }
    let _ = child;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// a handle for this program's end, and the other end.
    fn open_pipe(to_read: bool) -> (i64, OwnedFd) {
        let (handle, theirs) = open(to_read).expect("a pipe");
        assert_ne!(handle, 0);
        (handle, theirs)
    }

    fn flags(fd: i32, what: i32) -> i32 {
        // SAFETY: asks for the flags of a descriptor that the test holds open.
        unsafe { libc::fcntl(fd, what) }
    }

    #[test]
    fn a_new_program_gets_only_the_end_that_it_is_given() {
        let (handle, theirs) = open_pipe(true);
        let ours = pith_pipe_hold(handle) as i32;
        for fd in [ours, theirs.as_raw_fd()] {
            assert!(fd > libc::STDERR_FILENO);
            assert_eq!(flags(fd, libc::F_GETFD) & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
        // the program's end waits as usual, and this one never does
        assert_eq!(flags(theirs.as_raw_fd(), libc::F_GETFL) & libc::O_NONBLOCK, 0);
        assert_ne!(flags(ours, libc::F_GETFL) & libc::O_NONBLOCK, 0);
        pith_pipe_release(handle);
        assert_eq!(pith_pipe_close(handle), 1);
    }

    #[test]
    fn a_closed_pipe_keeps_its_number_until_the_last_release() {
        let (handle, _theirs) = open_pipe(false);
        let fd = pith_pipe_hold(handle) as i32;
        assert_eq!(pith_pipe_close(handle), 1);
        assert_eq!(pith_pipe_close(handle), 0);
        assert_eq!(pith_pipe_hold(handle), -1);
        assert_eq!(pith_pipe_wait(handle, 0), -1);
        assert!(flags(fd, libc::F_GETFD) >= 0, "the number is still the pipe's");
        pith_pipe_release(handle);
    }

    #[test]
    fn a_close_ends_a_wait() {
        let (handle, _theirs) = open_pipe(true);
        let waiter = std::thread::spawn(move || pith_pipe_wait(handle, 1));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(pith_pipe_close(handle), 1);
        assert_eq!(waiter.join().expect("the waiter panicked"), -1);
    }

    #[test]
    fn a_wait_ends_when_the_other_end_writes_or_closes() {
        use std::io::Write;

        let (handle, theirs) = open_pipe(true);
        let mut writer = std::fs::File::from(theirs);
        writer.write_all(b"x").expect("written");
        assert_eq!(pith_pipe_wait(handle, 1), 1);
        drop(writer);
        assert_eq!(pith_pipe_wait(handle, 1), 1);
        pith_pipe_close(handle);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_can_be_waited_for() {
        let mut child = std::process::Command::new("true").spawn().expect("started");
        let handle = pith_pipe_to_child(child.id().into());
        if handle != 0 {
            assert_eq!(pith_pipe_wait(handle, 1), 1);
            assert!(child.try_wait().expect("asked").is_some());
            assert_eq!(pith_pipe_close(handle), 1);
        }
        assert_eq!(pith_pipe_to_child(-1), 0);
    }
}
