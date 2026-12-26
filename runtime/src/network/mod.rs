//! TCP sockets for the language: listen, connect, accept, read, write, wait,
//! deadlines, close and shutdown, plus the `pith_dns_resolve` builtin.
//!
//! every entry point works on either task backend. under green, sockets are
//! non-blocking and a would-block parks the task on the reactor (`netpoll`)
//! through `fdio`; under os threads, sockets block in the kernel.

use crate::concurrency::scheduler::{backend, Backend};
use crate::fd_handle::{self, FdKind, Guard};
use crate::ffi_util::{path_result, ResultPair};
use crate::netpoll;
use std::os::unix::io::RawFd;

// ---------------------------------------------------------------------------
// handles
//
// what the language holds for a socket is a handle from `fd_handle`, not the
// descriptor: the fd number stamped with a generation, so a connection that
// was closed (and whose number the kernel has since handed to another) is a
// stale handle that every entry point below refuses with an ordinary failure,
// where the raw number would have reached the other connection's syscalls.
// `socket()` takes the hold for one call; `open_socket()` registers a
// descriptor pith just created and returns the handle the caller gets.
// ---------------------------------------------------------------------------

/// the hold on `handle` for one socket call, or `None` for a handle that is
/// not a live socket.
pub(super) fn socket(handle: i64) -> Option<Guard> {
    fd_handle::acquire(handle, FdKind::Socket)
}

/// register a socket pith just created or accepted and return its handle.
/// a descriptor the table cannot hold is closed and reported as a failure.
pub(super) fn open_socket(fd: RawFd) -> i64 {
    let handle = fd_handle::open(fd, FdKind::Socket);
    if handle == 0 {
        close_raw(fd);
    }
    handle
}

// ---------------------------------------------------------------------------
// green-backend helpers
//
// under the green backend socket fds are non-blocking and a would-block
// syscall yields the green task to the epoll reactor (see `netpoll`) instead
// of parking the worker OS thread. on the os-thread backend `is_green()` is
// false, so `pith_tcp_*` take their blocking branches, and a blocking fd never
// returns `WouldBlock` for the retry loops to react to.
// ---------------------------------------------------------------------------

/// true when the green backend is selected. gates non-blocking socket setup and
/// the yield-instead-of-block retry loops.
pub(super) fn is_green() -> bool {
    backend() == Backend::Green
}

/// disable nagle on a raw fd. see the note in the blocking connect path for why
/// request/response protocols want this.
pub(super) fn set_nodelay_raw(fd: RawFd) {
    let one: libc::c_int = 1;
    // SAFETY: setsockopt with a valid fd and an int-sized option value.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            &one as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// read the pending socket error (SO_ERROR), used after a non-blocking connect
/// reports writable to tell a completed connection from a refused one.
pub(super) fn socket_error(fd: RawFd) -> i32 {
    let mut err: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: getsockopt SO_ERROR into an int of the matching size on a valid fd.
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            &mut err as *mut libc::c_int as *mut libc::c_void,
            &mut len,
        );
    }
    err
}
// the green paths create their sockets with raw libc calls, so they set
// close-on-exec themselves (std does it for the os-thread paths): a child
// process spawned later must not inherit a server's connections. linux sets
// it, with non-blocking, in the call that creates the descriptor; macos has no
// `accept4` or `SOCK_CLOEXEC`, so both flags are set right after, which leaves
// a short window where a concurrent spawn can still inherit the descriptor.

/// a non-blocking, close-on-exec stream socket, or a negative value on failure.
#[cfg(target_os = "linux")]
pub(super) fn stream_socket(family: libc::c_int) -> RawFd {
    // SAFETY: creating a socket; the caller checks the result before use.
    unsafe {
        libc::socket(
            family,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    }
}

/// a non-blocking, close-on-exec stream socket, or a negative value on failure.
#[cfg(not(target_os = "linux"))]
pub(super) fn stream_socket(family: libc::c_int) -> RawFd {
    // SAFETY: creating a socket; the caller checks the result before use.
    cloexec_nonblocking(unsafe { libc::socket(family, libc::SOCK_STREAM, 0) })
}

/// accept one connection on `listener` as a close-on-exec descriptor
/// (non-blocking when `nonblocking` is true, blocking when false), or a
/// negative value with errno set.
#[cfg(target_os = "linux")]
pub(super) fn accept_raw(listener: RawFd, nonblocking: bool) -> RawFd {
    let flags = if nonblocking {
        libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK
    } else {
        libc::SOCK_CLOEXEC
    };
    // SAFETY: accept on a listener fd the caller holds open; a null addr/len
    // asks the kernel not to report the peer address, which we don't need.
    unsafe { libc::accept4(listener, std::ptr::null_mut(), std::ptr::null_mut(), flags) }
}

/// accept one connection on `listener` as a close-on-exec descriptor
/// (non-blocking when `nonblocking` is true, explicitly blocking when false
/// because macOS/BSD inherit `O_NONBLOCK` from the listener), or a negative
/// value with errno set.
#[cfg(not(target_os = "linux"))]
pub(super) fn accept_raw(listener: RawFd, nonblocking: bool) -> RawFd {
    // SAFETY: as in the linux version.
    let fd = unsafe { libc::accept(listener, std::ptr::null_mut(), std::ptr::null_mut()) };
    if fd >= 0 {
        // SAFETY: plain fcntl on a descriptor this process just accepted.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        if nonblocking {
            crate::fdio::set_nonblocking(fd);
        } else {
            crate::fdio::clear_nonblocking(fd);
        }
    }
    fd
}

/// set close-on-exec and non-blocking on `fd` if it is a descriptor, and
/// return it unchanged either way.
#[cfg(not(target_os = "linux"))]
pub(super) fn cloexec_nonblocking(fd: RawFd) -> RawFd {
    if fd >= 0 {
        // SAFETY: plain fcntl on a descriptor this process just created.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        crate::fdio::set_nonblocking(fd);
    }
    fd
}

/// close a raw fd that never became a handle, cleaning up any reactor state
/// first. used by the green connect path on its error branches.
pub(super) fn close_raw(fd: RawFd) {
    netpoll::on_close(fd);
    // SAFETY: closing an fd we own.
    unsafe {
        libc::close(fd);
    }
}

// ---------------------------------------------------------------------------
// FFI surface
// ---------------------------------------------------------------------------

/// the accept queue length asked of the kernel. linux and the bsds clamp a
/// larger value to the system maximum (`net.core.somaxconn`, 4096 on current
/// linux), so this means "as long as the system allows", which is what go asks
/// for too.
const LISTEN_BACKLOG: libc::c_int = 65535;

/// raise a listening socket's accept queue to `LISTEN_BACKLOG`. std's
/// `TcpListener::bind` listens with a backlog of 128. when more connections
/// than that arrive in one burst, linux drops the overflow: a client whose
/// final handshake ack was dropped believes it is connected and sends its
/// request, which is dropped too, so its first request waits out a 200 ms or
/// longer retransmit timeout. a load test that opens 1024 connections at once
/// hit this on every run. calling listen again on a listening socket only
/// updates its backlog.
pub(super) fn widen_backlog(fd: RawFd) {
    // SAFETY: `fd` is a listening socket this process just created. a failure
    // leaves the original backlog in place, which still works.
    unsafe {
        libc::listen(fd, LISTEN_BACKLOG);
    }
}

/// Finalize a newly bound listening socket: widen its accept backlog, enable
/// non-blocking mode on both backends (so `accept_socket` never blocks inside
/// kernel `accept(2)` outside `NonGreenWaitGuard`), and register its handle.
pub(super) fn finish_listener(fd: RawFd) -> Result<i64, String> {
    widen_backlog(fd);
    crate::fdio::set_nonblocking(fd);
    open_socket_handle(fd)
}

/// give a connected or listening socket its pith-visible handle, or say why there
/// is none to give.
pub(super) fn open_socket_handle(fd: RawFd) -> Result<i64, String> {
    match open_socket(fd) {
        0 => Err("too many open sockets".to_string()),
        handle => Ok(handle),
    }
}

/// Complete a non-blocking `connect(2)` call: wait for writability and check
/// `SO_ERROR` when the handshake is in progress, closing `fd` on any failure.
pub(super) fn finish_nonblocking_connect(
    fd: RawFd,
    connect_rc: libc::c_int,
    allow_eagain: bool,
) -> Result<i64, String> {
    if connect_rc != 0 {
        let mut err = crate::fdio::errno();
        if err == libc::EINPROGRESS || (allow_eagain && err == libc::EAGAIN) {
            // a refused connect ends the wait as an error, so the socket is asked
            // for the reason either way.
            let waited = crate::fdio::wait_ready(fd as i64, false, -1);
            err = match (socket_error(fd), waited) {
                (0, 1) => 0,
                (0, _) => libc::ECONNABORTED,
                (pending, _) => pending,
            };
        }
        if err != 0 {
            close_raw(fd);
            return Err(std::io::Error::from_raw_os_error(err).to_string());
        }
    }
    open_socket_handle(fd)
}

/// Shared non-blocking accept loop for TCP and Unix listening sockets across
/// both backends. Always uses non-blocking `accept_raw` + `wait_guarded_active`
/// so a peer RST, multi-acceptor contention, or shutdown/close race can never
/// wedge a non-green thread inside a blocking `accept(2)` outside
/// `NonGreenWaitGuard`. Accepted client sockets are non-blocking under the
/// green backend and blocking under `PITH_GREEN=0`.
///
/// a failure means the listener itself is gone. running out of descriptors or
/// memory is not that: it passes when a connection closes, so this waits and
/// tries again, with the client in the kernel's queue meanwhile. reporting it
/// made every accept loop choose between spinning and giving up, and the
/// servers gave up after about 13 seconds, which one client holding
/// connections open could arrange.
pub(super) fn accept_socket(server: i64, set_nodelay: bool) -> i64 {
    let Some(listener) = socket(server) else {
        return 0;
    };
    let server_fd = listener.fd();
    let client_nonblocking = is_green();
    let mut wait_ms = ACCEPT_RETRY_MIN_MS;
    loop {
        if !listener.is_active() {
            return 0;
        }
        let fd = accept_raw(server_fd, client_nonblocking);
        if fd >= 0 {
            if set_nodelay {
                set_nodelay_raw(fd);
            }
            return open_socket(fd);
        }
        let err = crate::fdio::errno();
        if crate::fdio::is_would_block(err) {
            if crate::fdio::wait_guarded_active(&listener, true, -1) != 1 {
                return 0;
            }
            continue;
        }
        match err {
            // the last two are one connection that failed before it was accepted.
            libc::EINTR | libc::ECONNABORTED | libc::EPROTO => {}
            libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM => {
                report_accept_pressure(err);
                crate::platform::pith_sleep(wait_ms);
                wait_ms = (wait_ms * 2).min(ACCEPT_RETRY_MAX_MS);
            }
            _ => return 0,
        }
    }
}

/// how long an accept that found no descriptor or memory left waits before it
/// tries again, doubling from the first to the second.
const ACCEPT_RETRY_MIN_MS: i64 = 5;
const ACCEPT_RETRY_MAX_MS: i64 = 200;

/// say on stderr that connections are waiting for a descriptor, at most every
/// 10 seconds. the server is up and answers no one new, which is hard to work
/// out from outside.
fn report_accept_pressure(err: i32) {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut last = crate::sync::lock(&LAST);
    if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(10)) {
        return;
    }
    *last = Some(std::time::Instant::now());
    let reason = std::io::Error::from_raw_os_error(err);
    eprintln!("pith: new connections are waiting: {reason}");
}
/// TCP close: retire the handle and close its descriptor.
///
/// the close is exactly once per handle: a second call, or a call on a handle
/// that was never open, does nothing, where a raw `close(2)` would have landed
/// on whatever now holds the number. a call still inside on this handle
/// (parked in the reactor, or blocked in the kernel on the os-thread backend)
/// is returned with an error, and the descriptor itself is closed once the last
/// such call is out (see `fd_handle::close`).
#[no_mangle]
pub extern "C" fn pith_tcp_close(conn: i64) {
    fd_handle::close(conn);
}

/// shut a socket down for both directions without closing it: the graceful
/// shutdown primitive for a *listening* socket. returns 1 on success, 0 if the
/// kernel refuses (a stale handle, or a socket already shut down).
///
/// this is how a loop is stopped without taking its socket away from it. a
/// blocked `accept` returns `EINVAL`, a poll/epoll wait reports `HUP`, and a
/// blocked read returns end of stream, whichever backend and whichever thread
/// the loop runs on; the handle stays open, so the loop that owns it closes it
/// itself, once, on its own way out. closing from another task is safe as
/// well (`pith_tcp_close` wakes a call still inside the same way and the
/// handle refuses every call after), but a shutdown leaves the close where the
/// ownership is, and a reader told to stop can tell that apart from a
/// connection that is gone.
#[no_mangle]
pub extern "C" fn pith_tcp_shutdown(conn: i64) -> i64 {
    let Some(guard) = socket(conn) else {
        return 0;
    };
    // SAFETY: `shutdown` on an fd the guard holds open. it does not free the
    // descriptor, so it is safe to call while another task is blocked on the
    // same fd, which is the entire point.
    let rc = unsafe { libc::shutdown(guard.fd(), libc::SHUT_RDWR) };
    let err = if rc == 0 { 0 } else { crate::fdio::errno() };
    // Always mark the handle shut down and wake any green reactor or non-green
    // `poll` waiters on this fd. On macOS and BSDs, POSIX `shutdown(2)` fails
    // with `ENOTCONN` on passive listening sockets without delivering a kqueue
    // or poll event; marking SHUTDOWN + waking waiters ensures accept loops
    // exit cleanly during graceful shutdown.
    crate::fd_handle::mark_shutdown(&guard);
    if rc == 0 || err == libc::ENOTCONN {
        1
    } else {
        0
    }
}

/// the reason a lookup gives when it has no address to answer with, whether the
/// resolver failed or found nothing (see `dns::resolve`).
pub(super) const NO_ADDRESS: &str = "no address found for this host name";

/// DNS resolve: resolve hostname to IP address string
///
/// under the green backend the lookup runs on the resolver pool and this task
/// parks, so the worker stays free; under os threads it blocks here.
#[no_mangle]
pub unsafe extern "C" fn pith_dns_resolve(hostname: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `hostname` is null or a valid null-terminated C string.
    unsafe {
        path_result("dns_resolve", hostname, |host| {
            match crate::dns::resolve(host, 0).first() {
                Some(addr) => Ok(crate::pith_strdup_string(&addr.ip().to_string()) as i64),
                None => Err(NO_ADDRESS.to_string()),
            }
        })
    }
}

pub mod dns;
mod io;
mod tcp;
mod unix;
#[cfg(test)]
mod tests;

pub use io::*;
pub use tcp::*;
pub use unix::*;
