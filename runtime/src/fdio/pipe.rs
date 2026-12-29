//! Pipes to the programs that this one starts, for `std.runtime.pipe`.
//!
//! What is here depends on the system's headers: a new pipe that no other program inherits,
//! and a descriptor that tells when a child ends.

use super::{number_or_code, set_nonblocking};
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

/// a new pipe: this program's end, and the other one.
fn open(to_read: bool) -> io::Result<(OwnedFd, OwnedFd)> {
    let (reader, writer) = io::pipe()?;
    let (reader, writer) = (above_standard(reader.into())?, above_standard(writer.into())?);
    let (ours, theirs) = if to_read { (reader, writer) } else { (writer, reader) };
    set_nonblocking(ours.as_raw_fd());
    Ok((ours, theirs))
}

/// Create a pipe. Returns the number of this program's end, to read from or to write to, and
/// stores the number of the other one. Returns the error code as a negative number when that
/// fails.
///
/// # Safety
/// `other` must be writable for an `i64`.
#[no_mangle]
pub unsafe extern "C" fn pith_pipe_open(to_read: i64, other: *mut i64) -> i64 {
    number_or_code(open(to_read != 0).map(|(ours, theirs)| {
        // SAFETY: Guaranteed by the caller.
        unsafe { *other = theirs.into_raw_fd().into() };
        ours
    }))
}

/// The number of a file that can be read once a child has ended, or the error code as a
/// negative number when there is no such thing: only Linux has it, from version 5.3 on. The
/// child must not have been waited for, or its number may be another program's.
#[no_mangle]
pub extern "C" fn pith_pipe_to_child(child: i64) -> i64 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `pidfd_open` takes a process id and flags, and returns a new descriptor or -1.
        let file = unsafe { libc::syscall(libc::SYS_pidfd_open, child as libc::pid_t, 0) };
        if file >= 0 {
            file
        } else {
            -i64::from(super::errno())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = child;
        -i64::from(libc::ENOSYS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(fd: i32, what: i32) -> i32 {
        // SAFETY: asks for the flags of a descriptor that the test holds open.
        unsafe { libc::fcntl(fd, what) }
    }

    #[test]
    fn a_new_program_gets_only_the_end_that_it_is_given() {
        let (ours, theirs) = open(true).expect("a pipe");
        for end in [&ours, &theirs] {
            assert!(end.as_raw_fd() > libc::STDERR_FILENO);
            assert_eq!(flags(end.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
        // the program's end waits as usual, and this one never does
        assert_eq!(flags(theirs.as_raw_fd(), libc::F_GETFL) & libc::O_NONBLOCK, 0);
        assert_ne!(flags(ours.as_raw_fd(), libc::F_GETFL) & libc::O_NONBLOCK, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_can_be_waited_for() {
        let mut child = std::process::Command::new("true").spawn().expect("started");
        let end = pith_pipe_to_child(child.id().into());
        if end >= 0 {
            assert_eq!(super::super::poll_wait_any_fd(end, libc::POLLIN, -1), 1);
            assert!(child.try_wait().expect("asked").is_some());
            // SAFETY: closing the descriptor that this test just got.
            unsafe { libc::close(end as i32) };
        }
        assert!(pith_pipe_to_child(-1) < 0);
    }
}
