//! The terminal's mode and size, for `std.term.tty`.
//!
//! The rest of the terminal is Pith code. This is what depends on the platform's headers,
//! and what has to work while the program is ending. Every runtime error exits through
//! `std::process::exit`, which runs the `libc::atexit` handlers. Entering raw mode arms a
//! hook that puts the saved mode back and writes a fixed reset string, so an error in the
//! middle of a frame still hands back a working shell. SIGKILL and a segfault bypass
//! `exit` and aren't covered.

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

/// save `fd`'s termios and enter raw mode (`cfmakeraw`, `VMIN=1`/`VTIME=0`).
/// arms the atexit restore hook the first time. 1 on success, 0 on failure or
/// a non-tty. entering twice is idempotent: the first saved state is kept.
#[no_mangle]
pub extern "C" fn pith_term_raw_enter(fd: i64) -> i64 {
    let fd = fd as i32;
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
    // one byte at a time, no read timeout: `std.runtime.standard` waits before each read,
    // which then returns at once with at least one byte.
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

/// restore the termios saved by `pith_term_raw_enter`. 1 when the terminal is
/// back in its original state (including when nothing was saved), 0 when the
/// restore syscall itself failed. idempotent.
#[no_mangle]
pub extern "C" fn pith_term_restore() -> i64 {
    i64::from(restore_saved())
}

/// the terminal size as `(rows << 16) | cols`, or -1 when `fd` is not a tty
/// or the query fails. packed so the result stays one plain integer; the pith
/// wrapper unpacks it.
#[no_mangle]
pub extern "C" fn pith_term_size(fd: i64) -> i64 {
    // SAFETY: `winsize` is POD; filled by `TIOCGWINSZ` ioctl before any read.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: ioctl writing a winsize of exactly the size we declare.
    if unsafe { libc::ioctl(fd as i32, libc::TIOCGWINSZ, &mut ws) } != 0 {
        return -1;
    }
    if ws.ws_col == 0 && ws.ws_row == 0 {
        return -1;
    }
    ((ws.ws_row as i64) << 16) | (ws.ws_col as i64)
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

    #[test]
    fn raw_enter_and_restore_round_trip() {
        let _guard = crate::sync::lock(&RAW_LOCK);
        let (master, slave) = open_pty();
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { assert_eq!(libc::tcgetattr(slave, &mut before), 0) };
        assert_eq!(pith_term_raw_enter(slave.into()), 1);
        let mut raw: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { assert_eq!(libc::tcgetattr(slave, &mut raw), 0) };
        // raw mode turned canonical processing and echo off.
        assert_eq!(raw.c_lflag & libc::ICANON, 0);
        assert_eq!(raw.c_lflag & libc::ECHO, 0);
        // and ISIG: ctrl-c must arrive as a byte, not a signal.
        assert_eq!(raw.c_lflag & libc::ISIG, 0);
        assert_eq!(raw.c_cc[libc::VMIN], 1);
        assert_eq!(raw.c_cc[libc::VTIME], 0);
        assert_eq!(pith_term_restore(), 1);
        let mut after: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { assert_eq!(libc::tcgetattr(slave, &mut after), 0) };
        // macOS/BSD kernels may set kernel-managed PENDIN when switching back
        // from non-canonical to canonical mode; compare all user-controlled bits.
        assert_eq!(after.c_lflag & !libc::PENDIN, before.c_lflag & !libc::PENDIN);
        // restoring again with nothing saved is a clean no-op.
        assert_eq!(pith_term_restore(), 1);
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
        let packed = pith_term_size(slave.into());
        assert_eq!(packed >> 16, 40);
        assert_eq!(packed & 0xffff, 120);
        close_pair(master, slave);
    }

    #[test]
    fn size_fails_on_a_pipe() {
        let mut fds = [0i32; 2];
        unsafe { assert_eq!(libc::pipe(fds.as_mut_ptr()), 0) };
        assert_eq!(pith_term_size(fds[0].into()), -1);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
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
