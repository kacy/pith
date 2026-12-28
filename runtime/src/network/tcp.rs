//! TCP listen, connect, accept, peer address, timeout, and deadline builtins.

use super::{
    accept_socket, finish_listener, finish_nonblocking_connect, is_green, open_socket_handle,
    set_nodelay_raw, socket, stream_socket, NO_ADDRESS,
};
use crate::fd_handle;
use crate::ffi_util::{named_result, with_cstr_str_or_empty, ResultPair};

/// fill a zeroed `sockaddr_storage` from a resolved `SocketAddr`, returning the
/// address length for `connect`. handles both v4 and v6; ports and addresses go
/// out in network byte order.
fn fill_sockaddr(
    addr: &std::net::SocketAddr,
    storage: &mut libc::sockaddr_storage,
) -> libc::socklen_t {
    match addr {
        std::net::SocketAddr::V4(a) => {
            // SAFETY: `storage` is zeroed and larger than `sockaddr_in`.
            let sin = storage as *mut libc::sockaddr_storage as *mut libc::sockaddr_in;
            unsafe {
                (*sin).sin_family = libc::AF_INET as libc::sa_family_t;
                (*sin).sin_port = a.port().to_be();
                // octets() is already in network order; laying them out via
                // `from_ne_bytes` puts the same bytes into s_addr's memory.
                (*sin).sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
            }
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
        }
        std::net::SocketAddr::V6(a) => {
            // SAFETY: `storage` is zeroed and larger than `sockaddr_in6`.
            let sin6 = storage as *mut libc::sockaddr_storage as *mut libc::sockaddr_in6;
            unsafe {
                (*sin6).sin6_family = libc::AF_INET6 as libc::sa_family_t;
                (*sin6).sin6_port = a.port().to_be();
                (*sin6).sin6_addr.s6_addr = a.ip().octets();
                (*sin6).sin6_flowinfo = a.flowinfo();
                (*sin6).sin6_scope_id = a.scope_id();
            }
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t
        }
    }
}

/// green-mode connect: a non-blocking socket whose `connect` returns `EINPROGRESS`
/// and completes asynchronously. we yield the task until the socket is writable,
/// then check `SO_ERROR` to distinguish a completed connection from a refusal.
/// returns the handle, or why the connect failed, matching the blocking path.
///
/// the name lookup runs on the resolver pool (see `crate::dns`) so getaddrinfo
/// blocks one of its threads rather than this worker. we try every resolved
/// address in order and keep the first that connects, matching
/// `TcpStream::connect`: a name like `localhost` often resolves to `::1` before
/// `127.0.0.1`, and a server bound only to IPv4 refuses the first before the
/// second succeeds. when none connects, the last one's reason is the answer.
fn green_connect(host: &str, port: i64) -> Result<i64, String> {
    let mut failure = NO_ADDRESS.to_string();
    for addr in crate::dns::resolve(host, port) {
        match green_connect_addr(&addr) {
            Ok(handle) => return Ok(handle),
            Err(reason) => failure = reason,
        }
    }
    Err(failure)
}

/// green-mode connect to a single resolved address.
fn green_connect_addr(addr: &std::net::SocketAddr) -> Result<i64, String> {
    let family = match addr {
        std::net::SocketAddr::V4(_) => libc::AF_INET,
        std::net::SocketAddr::V6(_) => libc::AF_INET6,
    };

    let fd = stream_socket(family);
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    set_nodelay_raw(fd);

    // SAFETY: sockaddr_storage is plain-old-data; zeroing it is a valid start.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let len = fill_sockaddr(addr, &mut storage);
    // SAFETY: connecting a non-blocking socket to a valid sockaddr of `len` bytes.
    let rc = unsafe {
        libc::connect(
            fd,
            &storage as *const libc::sockaddr_storage as *const libc::sockaddr,
            len,
        )
    };
    finish_nonblocking_connect(fd, rc, false)
}
fn tcp_listen_impl(host: &str, port: i64) -> ResultPair {
    use std::net::TcpListener;
    use std::os::unix::io::IntoRawFd;

    let host = if host.is_empty() { "0.0.0.0" } else { host };
    let bind_addr = format!("{}:{}", host, port);
    let listening = TcpListener::bind(&bind_addr)
        .map_err(|err| err.to_string())
        .and_then(|listener| finish_listener(listener.into_raw_fd()));
    named_result("tcp_listen", &bind_addr, listening)
}

/// TCP listen: bind and listen on addr:port, return the listener's handle
#[no_mangle]
pub unsafe extern "C" fn pith_tcp_listen(addr: *const i8, port: i64) -> ResultPair {
    // the first socket of the process is where SIGPIPE stops being fatal: a peer
    // that hangs up mid-response must give this server an EPIPE to handle, not a
    // signal that kills it. see signals::pith_ignore_sigpipe.
    crate::signals::pith_ignore_sigpipe();
    // SAFETY: Caller guarantees `addr` is null or a valid null-terminated C string.
    unsafe { with_cstr_str_or_empty(addr, |host| tcp_listen_impl(host, port)) }
}

fn tcp_connect_impl(host: &str, port: i64) -> ResultPair {
    use std::net::TcpStream;
    use std::os::unix::io::IntoRawFd;

    let host = if host.is_empty() { "127.0.0.1" } else { host };

    // green mode: a non-blocking connect that yields the task on EINPROGRESS.
    let connect_addr = format!("{}:{}", host, port);
    if is_green() {
        return named_result("tcp_connect", &connect_addr, green_connect(host, port));
    }

    let connected = {
        let _native = crate::cycle::native_bracket();
        TcpStream::connect(&connect_addr)
    };
    let handle = match connected {
        Ok(stream) => {
            // no read deadline: a fresh connection waits indefinitely, exactly as
            // the green path leaves it. a client that wants bounded reads sets
            // one explicitly via tcp.set_timeout.
            // disable nagle's algorithm: request/response protocols (http, grpc,
            // the db drivers) write small frames and then wait for a reply, which
            // otherwise collides with the peer's delayed acks for a ~40ms stall
            // per round-trip.
            let _ = stream.set_nodelay(true);
            open_socket_handle(stream.into_raw_fd())
        }
        Err(err) => Err(err.to_string()),
    };
    named_result("tcp_connect", &connect_addr, handle)
}

/// TCP connect: connect to addr:port, return the connection's handle
#[no_mangle]
pub unsafe extern "C" fn pith_tcp_connect(addr: *const i8, port: i64) -> ResultPair {
    // as in pith_tcp_listen: a client writing to a server that closed first must
    // see EPIPE rather than be killed.
    crate::signals::pith_ignore_sigpipe();
    // SAFETY: Caller guarantees `addr` is null or a valid null-terminated C string.
    unsafe { with_cstr_str_or_empty(addr, |host| tcp_connect_impl(host, port)) }
}

/// TCP accept: accept a connection on a listener handle, return the client's
/// handle. a listener closed while this is parked on it returns a failure,
/// which is how an accept loop learns the listener is gone.
#[no_mangle]
pub extern "C" fn pith_tcp_accept(server: i64) -> i64 {
    accept_socket(server, true)
}
/// The address of the peer of a connected socket, as `ip:port` (`[ip]:port` for
/// ipv6), or an empty string for a stale handle or a socket with no peer.
#[no_mangle]
pub extern "C" fn pith_tcp_peer_address(conn: i64) -> *mut i8 {
    use std::mem::ManuallyDrop;
    use std::net::TcpStream;
    use std::os::unix::io::FromRawFd;

    let address = socket(conn).and_then(|guard| {
        // SAFETY: `guard` keeps `guard.fd()` open and `ManuallyDrop` ensures it is not closed.
        let stream = ManuallyDrop::new(unsafe { TcpStream::from_raw_fd(guard.fd()) });
        stream.peer_addr().ok()
    });
    crate::pith_strdup_string(&address.map(|a| a.to_string()).unwrap_or_default())
}
/// TCP set read timeout in milliseconds (0 = no timeout). a stale handle is
/// left alone.
#[no_mangle]
pub extern "C" fn pith_tcp_set_timeout(conn: i64, ms: i64) {
    let Some(guard) = socket(conn) else {
        return;
    };

    use std::mem::ManuallyDrop;
    use std::net::TcpStream;
    use std::os::unix::io::FromRawFd;

    // SAFETY: `guard` keeps `guard.fd()` open and `ManuallyDrop` prevents closing it.
    let stream = ManuallyDrop::new(unsafe { TcpStream::from_raw_fd(guard.fd()) });
    let dur = (ms > 0).then(|| {
        std::time::Duration::from_millis(ms.min(crate::fdio::MAX_WAIT_MS) as u64)
    });
    let _ = stream.set_read_timeout(dur);
    // the next wait reads the value back, as the kernel rounded it.
    fd_handle::cache_timeout(&guard, false, None);
}

/// set or clear a connection's read or write deadline: `ms` milliseconds from
/// now, or none for `ms <= 0`. a call that would wait past it fails as an
/// expired socket timeout does. a stale handle is left alone.
fn set_deadline(conn: i64, write: bool, ms: i64) {
    let Some(guard) = socket(conn) else {
        return;
    };
    let at = crate::fdio::deadline_after_ms(ms);
    fd_handle::set_deadline(&guard, write, at);
}

/// the read deadline: every read on the connection, however many, must finish
/// waiting by then. it composes with `pith_tcp_set_timeout`, which bounds each
/// read on its own; a wait ends at whichever comes first.
#[no_mangle]
pub extern "C" fn pith_tcp_set_read_deadline(conn: i64, ms: i64) {
    set_deadline(conn, false, ms);
}

/// the write deadline, the counterpart of `pith_tcp_set_read_deadline`.
#[no_mangle]
pub extern "C" fn pith_tcp_set_write_deadline(conn: i64, ms: i64) {
    set_deadline(conn, true, ms);
}
