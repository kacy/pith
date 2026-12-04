//! Unix domain socket listen, connect, and accept builtins.

use super::{
    accept_socket, close_raw, finish_listener, finish_nonblocking_connect, is_green, open_socket,
    stream_socket,
};
use crate::ffi_util::with_cstr_str;

/// green-mode connect to an AF_UNIX stream socket at `path`. returns the
/// registered socket handle on success or `0` on failure.
#[cfg(unix)]
fn green_unix_connect(path: &str) -> i64 {
    let bytes = path.as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return 0;
    }
    let fd = stream_socket(libc::AF_UNIX);
    if fd < 0 {
        return 0;
    }
    // SAFETY: sockaddr_un is plain-old-data; zeroing initializes sun_family,
    // sun_path (including the trailing NUL), and any platform-specific fields.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        close_raw(fd);
        return 0;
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

#[cfg(unix)]
fn unix_listen_impl(path_str: &str) -> i64 {
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::net::UnixListener;

    if path_str.is_empty() {
        return 0;
    }
    match UnixListener::bind(path_str) {
        Ok(listener) => finish_listener(listener.into_raw_fd()),
        Err(_) => 0,
    }
}

/// Unix domain socket listen: bind and listen on `path`, returning a socket
/// handle compatible with `tcp_read*`, `tcp_write*`, `tcp_close`, and deadlines.
#[no_mangle]
pub unsafe extern "C" fn pith_unix_listen(path: *const i8) -> i64 {
    #[cfg(unix)]
    {
        crate::signals::ignore_sigpipe();
        // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
        unsafe { with_cstr_str(path, unix_listen_impl) }.unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

#[cfg(unix)]
fn unix_connect_impl(path_str: &str) -> i64 {
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::net::UnixStream;

    if path_str.is_empty() {
        return 0;
    }
    if is_green() {
        return green_unix_connect(path_str);
    }
    let connected = {
        let _native = crate::cycle::native_bracket();
        UnixStream::connect(path_str)
    };
    match connected {
        Ok(stream) => open_socket(stream.into_raw_fd()),
        Err(_) => 0,
    }
}

/// Unix domain socket connect: connect to an AF_UNIX stream socket at `path`,
/// returning a socket handle compatible with `tcp_read*`, `tcp_write*`, and `tcp_close`.
#[no_mangle]
pub unsafe extern "C" fn pith_unix_connect(path: *const i8) -> i64 {
    #[cfg(unix)]
    {
        crate::signals::ignore_sigpipe();
        // SAFETY: Caller guarantees `path` is null or a valid null-terminated C string.
        unsafe { with_cstr_str(path, unix_connect_impl) }.unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

/// Unix domain socket accept: accept a connection on a Unix listener handle,
/// returning a client socket handle.
#[no_mangle]
pub extern "C" fn pith_unix_accept(server: i64) -> i64 {
    #[cfg(unix)]
    {
        use std::mem::ManuallyDrop;
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        use std::os::unix::net::UnixListener;

        accept_socket(server, false, |server_fd| {
            // SAFETY: `accept_socket` holds the handle guard open; `ManuallyDrop`
            // prevents closing `server_fd`.
            let listener = ManuallyDrop::new(unsafe { UnixListener::from_raw_fd(server_fd) });
            listener.accept().ok().map(|(stream, _)| stream.into_raw_fd())
        })
    }
    #[cfg(not(unix))]
    {
        let _ = server;
        0
    }
}
