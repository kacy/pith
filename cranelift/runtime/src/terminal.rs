//! terminal builtins: raw mode, window size, and byte-level i/o on a tty.
//!
//! everything above these six calls (escape parsing, cell rendering, the
//! session object) is pure pith in `std/term/`. this file owns exactly the
//! parts that need a syscall: `isatty`, termios save/raw/restore, `TIOCGWINSZ`,
//! a readiness-gated byte read, and a complete-write loop.
//!
//! two invariants the design leans on:
//!
//! - **stdin's fd flags are never touched.** fd 0's open file description is
//!   shared with the parent shell, and an `O_NONBLOCK` left behind would break
//!   it after we exit. reads instead poll first (parking a green task on the
//!   reactor) and then issue one blocking `read` that cannot stall: raw mode
//!   sets `VMIN=1`/`VTIME=0` and poll just said a byte is there.
//! - **restore runs even when the runtime traps.** every runtime trap exits
//!   through `std::process::exit`, and `libc::atexit` handlers run on `exit`
//!   (the same mechanism `perf.rs` uses for its stats dump). entering raw mode
//!   arms a hook that puts the saved termios back and writes a fixed reset
//!   string, so a trap mid-frame still hands back a working shell. SIGKILL and
//!   a segfault bypass `exit` and are not covered.

use crate::bytes::{pith_bytes_from_vec, with_bytes};
use crate::fdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// the termios state `pith_term_raw_enter` saved, keyed by the fd it came
/// from. one terminal per process is the supported shape; entering raw mode
/// twice keeps the first (cooked) state so restore returns to it.
static SAVED: Mutex<Option<(i32, libc::termios)>> = Mutex::new(None);

/// whether the atexit restore hook is armed. armed once, on the first raw
/// enter; atexit registration is append-only, so once is enough.
static ATEXIT_ARMED: AtomicBool = AtomicBool::new(false);

/// leave the alternate screen, show the cursor, disable mouse/paste/focus
/// reporting, and reset styling. every sequence here is a no-op on a terminal
/// that never turned the feature on, so writing the whole string blind is
/// safe: cheap insurance against a session that died between enter and
/// restore.
const RESET_SEQ: &[u8] = b"\x1b[?1049l\x1b[?25h\x1b[?1006l\x1b[?1002l\x1b[?2004l\x1b[?1004l\x1b[0m";

/// put the saved termios back, if any. returns true when the terminal is in
/// its original state afterwards, including the case where nothing was ever
/// saved, which is already that state.
fn restore_saved() -> bool {
    let mut saved = crate::sync::lock(&SAVED);
    match saved.take() {
        Some((fd, termios)) => {
            // SAFETY: writing back a termios we read from this same fd.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) == 0 }
        }
        None => true,
    }
}

/// the atexit hook: restore cooked mode and un-wedge the screen. runs on every
/// `exit`, including the `exit(1)` inside runtime traps.
extern "C" fn restore_at_exit() {
    if restore_saved() {
        // only a raw enter registers this hook, so a session did enter raw
        // mode at some point; the reset string undoes whatever screen modes it
        // turned on, unless putting the termios back failed.
        // SAFETY: one plain write to stdout at process exit.
        unsafe {
            libc::write(1, RESET_SEQ.as_ptr() as *const libc::c_void, RESET_SEQ.len());
        }
    }
}

/// Only standard process descriptors (stdin=0, stdout=1, stderr=2) are exposed
/// through the `pith_term_*` FFI surface so safe Pith code cannot bypass
/// `fd_handle` generational guards or tamper with internal runtime FDs (such as
/// the signal pipe or epoll/kqueue eventfd), and cannot truncate `i64 -> i32`.
#[inline]
fn stdio_fd(fd: i64) -> Option<i32> {
    if (0..=2).contains(&fd) {
        Some(fd as i32)
    } else {
        None
    }
}

fn term_is_tty_fd(fd: i32) -> i64 {
    if fd < 0 {
        return 0;
    }
    // SAFETY: isatty on any fd is a read-only query.
    i64::from(unsafe { libc::isatty(fd) } == 1)
}

/// is `fd` a terminal? 1 or 0. Restricted to stdio descriptors (0..=2).
#[no_mangle]
pub extern "C" fn pith_term_is_tty(fd: i64) -> i64 {
    let Some(fd) = stdio_fd(fd) else {
        return 0;
    };
    term_is_tty_fd(fd)
}

fn term_raw_enter_fd(fd: i32) -> i64 {
    if fd < 0 {
        return 0;
    }
    // SAFETY: `termios` is POD; filled by `tcgetattr` below before any read.
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `tcgetattr` initializes `termios` on this stack.
    if unsafe { libc::tcgetattr(fd, &mut termios) } != 0 {
        return 0;
    }
    let saved_state = termios;
    let mut raw = termios;
    // SAFETY: `cfmakeraw` modifies our local `termios` in place.
    unsafe { libc::cfmakeraw(&mut raw) };
    // one byte at a time, no read timeout: the poll in `pith_term_read`
    // owns all waiting, so a read issued after a successful poll returns
    // immediately with at least one byte.
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    // SAFETY: `tcsetattr` applies our initialized raw `termios` to `fd`.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
        return 0;
    }
    {
        let mut saved = crate::sync::lock(&SAVED);
        if saved.is_none() {
            *saved = Some((fd, saved_state));
        }
    }
    if !ATEXIT_ARMED.swap(true, Ordering::SeqCst) {
        // SAFETY: registering a plain extern "C" hook; atexit accepts exactly
        // this (see concurrency/green/mod.rs and perf.rs for the precedent).
        unsafe { libc::atexit(restore_at_exit) };
    }
    1
}

/// save `fd`'s termios and enter raw mode (`cfmakeraw`, `VMIN=1`/`VTIME=0`).
/// arms the atexit restore hook the first time. 1 on success, 0 on failure or
/// a non-tty. entering twice is idempotent: the first saved state is kept.
/// Restricted to stdio descriptors (0..=2).
#[no_mangle]
pub extern "C" fn pith_term_raw_enter(fd: i64) -> i64 {
    let Some(fd) = stdio_fd(fd) else {
        return 0;
    };
    term_raw_enter_fd(fd)
}

/// restore the termios saved by `pith_term_raw_enter`. 1 when the terminal is
/// back in its original state (including when nothing was saved), 0 when the
/// restore syscall itself failed. idempotent.
#[no_mangle]
pub extern "C" fn pith_term_restore(_fd: i64) -> i64 {
    i64::from(restore_saved())
}

fn term_size_fd(fd: i32) -> i64 {
    if fd < 0 {
        return -1;
    }
    // SAFETY: `winsize` is POD; filled by `TIOCGWINSZ` ioctl before any read.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: ioctl writing a winsize of exactly the size we declare.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } != 0 {
        return -1;
    }
    if ws.ws_col == 0 && ws.ws_row == 0 {
        return -1;
    }
    ((ws.ws_row as i64) << 16) | (ws.ws_col as i64)
}

/// the terminal size as `(rows << 16) | cols`, or -1 when `fd` is not a tty
/// or the query fails. packed so the ABI stays one plain integer; the pith
/// wrapper unpacks with shifts. Restricted to stdio descriptors (0..=2).
#[no_mangle]
pub extern "C" fn pith_term_size(fd: i64) -> i64 {
    let Some(fd) = stdio_fd(fd) else {
        return -1;
    };
    term_size_fd(fd)
}

fn term_read_fd(fd: i32, max: i64, timeout_ms: i64) -> i64 {
    if fd < 0 || max <= 0 {
        return 0;
    }
    match fdio::wait_ready_level(fd as i64, true, timeout_ms) {
        0 => return pith_bytes_from_vec(Vec::new()),
        1 => {}
        _ => return 0,
    }
    let size = std::cmp::min(max, 65536) as usize;
    let mut buf = vec![0u8; size];
    loop {
        let n = {
            let _native = crate::cycle::native_bracket();
            // SAFETY: reading up to `size` bytes into a buffer we own, on an fd
            // poll just reported readable.
            unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, size) }
        };
        if n > 0 {
            buf.truncate(n as usize);
            return pith_bytes_from_vec(buf);
        }
        if n == 0 {
            // EOF: the terminal went away.
            return 0;
        }
        let err = fdio::errno();
        if err == libc::EINTR {
            continue;
        }
        return 0;
    }
}

/// read up to `max` bytes from `fd`, waiting at most `timeout_ms` (-1 waits
/// forever) for the first byte. returns a `Bytes` handle: non-empty on data,
/// **empty on timeout** (normal: the escape-sequence parser uses short
/// timeouts constantly), and `0` (the failure sentinel) on EOF or a hard
/// error, both of which mean the terminal session is over.
///
/// Restricted to stdio descriptors (0..=2).
#[no_mangle]
pub extern "C" fn pith_term_read(fd: i64, max: i64, timeout_ms: i64) -> i64 {
    let Some(fd) = stdio_fd(fd) else {
        return 0;
    };
    term_read_fd(fd, max, timeout_ms)
}

fn write_all_fd(fd: i32, buf: &[u8]) -> i64 {
    let mut written = 0usize;
    while written < buf.len() {
        let rest = &buf[written..];
        let n = {
            let _native = crate::cycle::native_bracket();
            // SAFETY: writing from a slice we borrow for the duration of the call.
            unsafe { libc::write(fd, rest.as_ptr() as *const libc::c_void, rest.len()) }
        };
        if n > 0 {
            written += n as usize;
            continue;
        }
        let err = fdio::errno();
        if err == libc::EINTR {
            continue;
        }
        if fdio::is_would_block(err) {
            // stdout stays blocking under this design, but a caller pointing
            // this at a non-blocking fd still deserves progress, not a lie.
            if fdio::wait_ready_unguarded(fd as i64, false, -1) == 1 {
                continue;
            }
            return -1;
        }
        return -1;
    }
    written as i64
}

fn term_write_fd(fd: i32, data: i64) -> i64 {
    if fd < 0 {
        return -1;
    }
    // SAFETY: `with_bytes` validates `data` before borrowing its slice.
    unsafe { with_bytes(data, |buf| write_all_fd(fd, buf)) }.unwrap_or(-1)
}

/// write all of a `Bytes` value to `fd`, looping over partial writes. returns
/// the byte count on success, -1 on a bad handle or an error mid-write. no
/// newline is appended: that is the point. Restricted to stdio descriptors (0..=2).
#[no_mangle]
pub extern "C" fn pith_term_write(fd: i64, data: i64) -> i64 {
    let Some(fd) = stdio_fd(fd) else {
        return -1;
    };
    term_write_fd(fd, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};

    /// tests that enter raw mode share the process-wide SAVED slot, so they
    /// take this lock to keep their save/restore pairs from interleaving.
    static RAW_LOCK: Mutex<()> = Mutex::new(());

    /// a pty pair: master fd for the "terminal side", slave fd for the
    /// process side. built from posix_openpt so the tests need no real tty.
    fn open_pty() -> (i32, i32) {
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master >= 0, "posix_openpt failed");
        assert_eq!(unsafe { libc::grantpt(master) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master) }, 0);
        let name = pty_name(master);
        let slave = unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        assert!(slave >= 0, "open slave failed");
        (master, slave)
    }

    /// the slave device path for a pty master. uses ptsname_r on Linux and a
    /// mutex-serialized ptsname on macOS/BSDs where ptsname_r is unavailable.
    #[cfg(target_os = "linux")]
    fn pty_name(master: i32) -> CString {
        let mut buf = [0 as libc::c_char; 128];
        let rc = unsafe { libc::ptsname_r(master, buf.as_mut_ptr(), buf.len()) };
        assert_eq!(rc, 0, "ptsname_r failed");
        unsafe { CStr::from_ptr(buf.as_ptr()) }.to_owned()
    }

    #[cfg(not(target_os = "linux"))]
    fn pty_name(master: i32) -> CString {
        static PTSNAME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = crate::sync::lock(&PTSNAME_LOCK);
        let ptr = unsafe { libc::ptsname(master) };
        assert!(!ptr.is_null(), "ptsname failed");
        unsafe { CStr::from_ptr(ptr) }.to_owned()
    }

    fn close_pair(master: i32, slave: i32) {
        unsafe {
            libc::close(slave);
            libc::close(master);
        }
    }

    fn bytes_slice(handle: i64) -> Vec<u8> {
        unsafe { with_bytes(handle, <[u8]>::to_vec) }.expect("valid bytes handle")
    }

    #[test]
    fn is_tty_distinguishes_pty_from_pipe() {
        let (master, slave) = open_pty();
        assert_eq!(term_is_tty_fd(slave), 1);
        let mut fds = [0i32; 2];
        unsafe { assert_eq!(libc::pipe(fds.as_mut_ptr()), 0) };
        assert_eq!(term_is_tty_fd(fds[0]), 0);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        close_pair(master, slave);
    }

    #[test]
    fn raw_enter_and_restore_round_trip() {
        let _guard = crate::sync::lock(&RAW_LOCK);
        let (master, slave) = open_pty();
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { assert_eq!(libc::tcgetattr(slave, &mut before), 0) };
        assert_eq!(term_raw_enter_fd(slave), 1);
        let mut raw: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { assert_eq!(libc::tcgetattr(slave, &mut raw), 0) };
        // raw mode turned canonical processing and echo off.
        assert_eq!(raw.c_lflag & libc::ICANON, 0);
        assert_eq!(raw.c_lflag & libc::ECHO, 0);
        // and ISIG: ctrl-c must arrive as a byte, not a signal.
        assert_eq!(raw.c_lflag & libc::ISIG, 0);
        assert_eq!(raw.c_cc[libc::VMIN], 1);
        assert_eq!(raw.c_cc[libc::VTIME], 0);
        assert_eq!(pith_term_restore(slave as i64), 1);
        let mut after: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { assert_eq!(libc::tcgetattr(slave, &mut after), 0) };
        // macOS/BSD kernels may set kernel-managed PENDIN when switching back
        // from non-canonical to canonical mode; compare all user-controlled bits.
        assert_eq!(after.c_lflag & !libc::PENDIN, before.c_lflag & !libc::PENDIN);
        // restoring again with nothing saved is a clean no-op.
        assert_eq!(pith_term_restore(slave as i64), 1);
        close_pair(master, slave);
    }

    #[test]
    fn size_reports_what_the_pty_was_set_to() {
        let (master, slave) = open_pty();
        let ws = libc::winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe { assert_eq!(libc::ioctl(slave, libc::TIOCSWINSZ, &ws), 0) };
        let packed = term_size_fd(slave);
        assert_eq!(packed >> 16, 40);
        assert_eq!(packed & 0xffff, 120);
        close_pair(master, slave);
    }

    #[test]
    fn size_fails_on_a_pipe() {
        let mut fds = [0i32; 2];
        unsafe { assert_eq!(libc::pipe(fds.as_mut_ptr()), 0) };
        assert_eq!(term_size_fd(fds[0]), -1);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn read_returns_data_timeout_and_eof() {
        let _guard = crate::sync::lock(&RAW_LOCK);
        let (master, slave) = open_pty();
        // raw mode, or the pty's canonical line buffer holds bytes until a
        // newline and the first read below times out instead of seeing data.
        assert_eq!(term_raw_enter_fd(slave), 1);
        // data waiting: read returns it.
        let sent = b"ab";
        unsafe {
            assert_eq!(
                libc::write(master, sent.as_ptr() as *const libc::c_void, sent.len()),
                2
            )
        };
        let handle = term_read_fd(slave, 4096, 1000);
        assert_ne!(handle, 0);
        assert_eq!(bytes_slice(handle), sent);
        // nothing waiting: a short timeout yields an empty Bytes, not a fail.
        let handle = term_read_fd(slave, 4096, 30);
        assert_ne!(handle, 0);
        assert!(bytes_slice(handle).is_empty());
        // master closed: EOF is the 0 sentinel.
        assert_eq!(pith_term_restore(slave as i64), 1);
        unsafe { libc::close(master) };
        let handle = term_read_fd(slave, 4096, 1000);
        assert_eq!(handle, 0);
        unsafe { libc::close(slave) };
    }

    #[test]
    fn ctrl_c_is_a_byte_under_raw_mode() {
        let _guard = crate::sync::lock(&RAW_LOCK);
        let (master, slave) = open_pty();
        assert_eq!(term_raw_enter_fd(slave), 1);
        unsafe {
            let b = [0x03u8];
            assert_eq!(libc::write(master, b.as_ptr() as *const libc::c_void, 1), 1);
        }
        let handle = term_read_fd(slave, 16, 1000);
        assert_ne!(handle, 0);
        assert_eq!(bytes_slice(handle), vec![0x03]);
        assert_eq!(pith_term_restore(slave as i64), 1);
        close_pair(master, slave);
    }

    #[test]
    fn write_moves_every_byte_and_appends_nothing() {
        let (master, slave) = open_pty();
        let payload = b"abc".to_vec();
        let handle = pith_bytes_from_vec(payload.clone());
        assert_eq!(term_write_fd(slave, handle), 3);
        let mut buf = [0u8; 16];
        let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, 16) };
        assert_eq!(n, 3);
        assert_eq!(&buf[..3], payload.as_slice());
        close_pair(master, slave);
    }

    #[test]
    fn write_rejects_a_garbage_handle_and_non_stdio_fds() {
        assert_eq!(pith_term_write(1, 12345), -1);
        let handle = pith_bytes_from_vec(b"x".to_vec());
        for bad_fd in [-1i64, 3, 42, (1i64 << 32) | 1, 1i64 << 31, i64::MAX] {
            assert_eq!(pith_term_is_tty(bad_fd), 0);
            assert_eq!(pith_term_raw_enter(bad_fd), 0);
            assert_eq!(pith_term_size(bad_fd), -1);
            assert_eq!(pith_term_read(bad_fd, 16, 0), 0);
            assert_eq!(pith_term_write(bad_fd, handle), -1);
        }
        unsafe { crate::bytes::pith_bytes_release(handle) };
    }

    #[test]
    fn ptsname_smoke() {
        // proves the pty path yields a real device name.
        let (master, slave) = open_pty();
        let name = pty_name(master);
        let text = name.to_string_lossy();
        assert!(
            text.starts_with("/dev/pts/") || text.starts_with("/dev/ttys"),
            "unexpected pty path: {text}"
        );
        close_pair(master, slave);
    }
}
