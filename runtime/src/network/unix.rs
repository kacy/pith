//! Unix domain socket listen, connect, and accept builtins.

use super::{
    accept_socket, close_raw, finish_listener, finish_nonblocking_connect, is_green,
    open_socket_handle, stream_socket,
};
use crate::ffi_util::{path_result, ResultPair};

/// the reason an empty path gives. the system would read it as an unnamed socket.
const EMPTY_PATH: &str = "the socket path is empty";

/// green-mode connect to an AF_UNIX stream socket at `path`. returns the
/// registered socket handle, or why there is none.
fn green_unix_connect(path: &str) -> Result<i64, String> {
    let bytes = path.as_bytes();
    let fd = stream_socket(libc::AF_UNIX);
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: sockaddr_un is plain-old-data; zeroing initializes sun_family,
    // sun_path (including the trailing NUL), and any platform-specific fields.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        close_raw(fd);
        return Err("the socket path is too long".to_string());
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
        as libc::socklen_t;
    // SAFETY: connecting a non-blocking AF_UNIX socket to a valid sockaddr_un.
    let rc = unsafe {
        libc::connect(
            fd,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            len,
        )
    };
    finish_nonblocking_connect(fd, rc, true)
}

fn unix_listen_impl(path_str: &str) -> Result<i64, String> {
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::net::UnixListener;

    if path_str.is_empty() {
        return Err(EMPTY_PATH.to_string());
    }
    let listener = UnixListener::bind(path_str).map_err(|err| err.to_string())?;
    finish_listener(listener.into_raw_fd())
}

/// Unix domain socket listen: bind and listen on `path`, returning a socket
/// handle compatible with `tcp_read*`, `tcp_write*`, `tcp_close`, and deadlines.
#[no_mangle]
pub unsafe extern "C" fn pith_unix_listen(path: *const i8) -> ResultPair {
    crate::signals::pith_ignore_sigpipe();
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe { path_result("unix_listen", path, unix_listen_impl) }
}

fn unix_connect_impl(path_str: &str) -> Result<i64, String> {
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::net::UnixStream;

    if path_str.is_empty() {
        return Err(EMPTY_PATH.to_string());
    }
    if is_green() {
        return green_unix_connect(path_str);
    }
    let connected = {
        let _native = crate::cycle::native_bracket();
        UnixStream::connect(path_str)
    };
    open_socket_handle(connected.map_err(|err| err.to_string())?.into_raw_fd())
}

/// Unix domain socket connect: connect to an AF_UNIX stream socket at `path`,
/// returning a socket handle compatible with `tcp_read*`, `tcp_write*`, and `tcp_close`.
#[no_mangle]
pub unsafe extern "C" fn pith_unix_connect(path: *const i8) -> ResultPair {
    crate::signals::pith_ignore_sigpipe();
    // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
    unsafe { path_result("unix_connect", path, unix_connect_impl) }
}

/// Unix domain socket accept: accept a connection on a Unix listener handle,
/// returning a client socket handle.
#[no_mangle]
pub extern "C" fn pith_unix_accept(server: i64) -> i64 {
    #[cfg(unix)]
    {
        accept_socket(server, false)
    }
    #[cfg(not(unix))]
    {
        let _ = server;
        0
    }
}
