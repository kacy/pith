//! What `std.runtime.socket` needs from the system's headers: the addresses of a host in
//! the system's own layout, and new sockets that never block and that no other program
//! inherits.
//!
//! Connecting, listening, reading and writing are in Pith. It waits for a socket through
//! the socket's handle (see `fdio::handle`).

use crate::fdio::handle::register;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

/// An address as `std.runtime.socket` reads it.
#[repr(C)]
pub struct Address {
    length: libc::socklen_t,
    name: libc::sockaddr_storage,
}

/// Look up a host, and store at most `most` of its addresses. Returns how many, which is 0
/// when there are none.
unsafe fn look_up(
    host: *const libc::c_char,
    port: *const libc::c_char,
    flags: libc::c_int,
    into: *mut Address,
    most: i64,
) -> i64 {
    // SAFETY: a zeroed `addrinfo` asks for nothing in particular.
    let mut wanted: libc::addrinfo = unsafe { std::mem::zeroed() };
    wanted.ai_socktype = libc::SOCK_STREAM;
    wanted.ai_flags = flags | libc::AI_NUMERICSERV;
    let mut first = std::ptr::null_mut();
    // SAFETY: the texts are the caller's, and the other two are this frame's.
    if unsafe { libc::getaddrinfo(host, port, &wanted, &mut first) } != 0 {
        return 0;
    }
    let mut count = 0;
    let mut next = first;
    while !next.is_null() && count < most {
        // SAFETY: the list is the system's until `freeaddrinfo`, and the caller has room for
        // `most` addresses. no address is longer than `sockaddr_storage`.
        next = unsafe {
            let found = &*next;
            let slot = &mut *into.add(count as usize);
            slot.length = found.ai_addrlen;
            std::ptr::copy_nonoverlapping(
                found.ai_addr.cast::<u8>(),
                (&raw mut slot.name).cast::<u8>(),
                (found.ai_addrlen as usize).min(size_of::<libc::sockaddr_storage>()),
            );
            found.ai_next
        };
        count += 1;
    }
    // SAFETY: the list is what `getaddrinfo` made, and nothing uses it any more.
    unsafe { libc::freeaddrinfo(first) };
    count
}

/// The address of a host that is given as an address, which asks nobody. Returns 1, or 0
/// when the host is a name.
///
/// # Safety
/// `host` and `port` must be texts, and `into` must be writable for an `Address`.
#[no_mangle]
pub unsafe extern "C" fn pith_net_numeric(
    host: *const libc::c_char,
    port: *const libc::c_char,
    into: *mut Address,
) -> i64 {
    // SAFETY: Guaranteed by the caller.
    unsafe { look_up(host, port, libc::AI_NUMERICHOST, into, 1) }
}

/// The addresses of a host, the ones to try first at the start. This can wait for a name
/// server. Returns how many there are, but at most `most`.
///
/// # Safety
/// `host` and `port` must be texts, and `into` must be writable for `most` of `Address`.
#[no_mangle]
pub unsafe extern "C" fn pith_net_look_up(
    host: *const libc::c_char,
    port: *const libc::c_char,
    into: *mut Address,
    most: i64,
) -> i64 {
    // SAFETY: Guaranteed by the caller.
    unsafe { look_up(host, port, 0, into, most) }
}

/// The address of a unix socket. Returns 0 when the path is too long for one.
///
/// # Safety
/// `path` must be readable for `count` bytes, and `into` must be writable for an `Address`.
#[no_mangle]
pub unsafe extern "C" fn pith_net_unix(path: *const u8, count: i64, into: *mut Address) -> i64 {
    // SAFETY: a zeroed `sockaddr_un` has an empty path, which ends with a zero.
    let mut name: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let count = count as usize;
    if count >= name.sun_path.len() {
        return 0;
    }
    name.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: the path fits, as checked above, and `into` has room for any address.
    unsafe {
        std::ptr::copy_nonoverlapping(path, name.sun_path.as_mut_ptr().cast(), count);
        (*into).length =
            (std::mem::offset_of!(libc::sockaddr_un, sun_path) + count + 1) as libc::socklen_t;
        (&raw mut (*into).name).cast::<libc::sockaddr_un>().write(name);
    }
    1
}

/// Whether the system can set both flags with the call that makes a socket. Elsewhere they
/// are set right after it, and a program that starts in between inherits the socket.
#[cfg(target_os = "linux")]
const NEW_FLAGS: libc::c_int = libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;

/// The socket that a system call just made, or its error.
fn made(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: the descriptor is new, and this sets a flag on it.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        crate::fdio::set_nonblocking(fd);
    }
    // SAFETY: the descriptor is new, and nothing else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn set_option(fd: &OwnedFd, level: libc::c_int, option: libc::c_int) {
    use std::os::fd::AsRawFd;

    let on: libc::c_int = 1;
    // SAFETY: the descriptor is open, and the value has the size that it's given with.
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            option,
            (&raw const on).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

fn open(family: i64, to_listen: bool) -> io::Result<i64> {
    let family = family as libc::c_int;
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | NEW_FLAGS;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: makes a socket. `made` looks at the result.
    let socket = made(unsafe { libc::socket(family, kind, 0) })?;
    if family != libc::AF_UNIX {
        // a request goes out when it's written. waiting for more to send with it would hold
        // it back until the peer acknowledges the last one, which takes up to 40 ms. the
        // connections of a listener start with its options.
        set_option(&socket, libc::IPPROTO_TCP, libc::TCP_NODELAY);
        if to_listen {
            set_option(&socket, libc::SOL_SOCKET, libc::SO_REUSEADDR);
        }
    }
    register(socket)
}

/// The next connection that waits at a listener. It never blocks.
fn accept(listener: libc::c_int) -> io::Result<i64> {
    let nobody = std::ptr::null_mut();
    #[cfg(target_os = "linux")]
    // SAFETY: the caller holds the listener open, and nobody wants the peer's address.
    let fd = unsafe { libc::accept4(listener, nobody, std::ptr::null_mut(), NEW_FLAGS) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: As above.
    let fd = unsafe { libc::accept(listener, nobody, std::ptr::null_mut()) };
    register(made(fd)?)
}

/// A handle, or the error code as a negative number.
fn handle_or_code(made: io::Result<i64>) -> i64 {
    made.unwrap_or_else(|error| -i64::from(error.raw_os_error().unwrap_or(libc::EIO)))
}

/// Make a socket for addresses of this family, to connect or to listen. Returns its handle,
/// or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_open(family: i64, to_listen: i64) -> i64 {
    handle_or_code(open(family, to_listen != 0))
}

/// Accept a connection that waits at a listener. Returns its handle, or the error code as a
/// negative number. A listener that is closed or shut down has no more connections.
#[no_mangle]
pub extern "C" fn pith_net_accept(listener: i64) -> i64 {
    match crate::fd_handle::acquire(listener) {
        Some(guard) if guard.is_active() => handle_or_code(accept(guard.fd())),
        _ => -i64::from(libc::EBADF),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fdio::handle::{pith_handle_close, pith_handle_hold, pith_handle_release, pith_handle_shut_down};
    use std::ffi::CString;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    fn no_addresses(count: usize) -> Vec<Address> {
        // SAFETY: an address is only numbers, and zero is one.
        (0..count).map(|_| unsafe { std::mem::zeroed() }).collect()
    }

    fn flags(handle: i64) -> (bool, bool) {
        let fd = pith_handle_hold(handle) as i32;
        // SAFETY: asks for the flags of a descriptor that is held open.
        let (of_fd, of_file) =
            unsafe { (libc::fcntl(fd, libc::F_GETFD), libc::fcntl(fd, libc::F_GETFL)) };
        pith_handle_release(handle);
        (of_fd & libc::FD_CLOEXEC != 0, of_file & libc::O_NONBLOCK != 0)
    }

    fn sends_at_once(handle: i64) -> bool {
        let fd = pith_handle_hold(handle) as i32;
        let (mut on, mut size) = (0 as libc::c_int, size_of::<libc::c_int>() as libc::socklen_t);
        // SAFETY: the value and its size are this frame's.
        let status = unsafe {
            let value = (&raw mut on).cast();
            libc::getsockopt(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, value, &mut size)
        };
        pith_handle_release(handle);
        status == 0 && on != 0
    }

    /// a listener with a handle, and its port.
    fn new_listener() -> (i64, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let port = listener.local_addr().expect("its address").port();
        crate::fdio::set_nonblocking(listener.as_raw_fd());
        (register(listener.into()).expect("a handle"), port)
    }

    #[test]
    fn an_address_is_as_big_as_pith_expects() {
        assert_eq!(size_of::<Address>(), 136);
        assert_eq!(std::mem::offset_of!(Address, name), 8);
    }

    #[test]
    fn a_new_socket_never_blocks_and_stays_in_this_program() {
        for family in [libc::AF_INET, libc::AF_UNIX] {
            let socket = pith_net_open(family.into(), 0);
            assert!(socket > 0);
            assert_eq!(flags(socket), (true, true));
            pith_handle_close(socket);
        }
        assert!(pith_net_open(-1, 0) < 0);
    }

    #[test]
    fn an_accepted_socket_is_like_a_new_one() {
        let listener = pith_net_open(libc::AF_INET.into(), 1);
        assert!(sends_at_once(listener));
        let mut address = no_addresses(1);
        let fd = pith_handle_hold(listener) as i32;
        // SAFETY: the texts end with a zero, and there is room for one address.
        let port = unsafe {
            assert_eq!(pith_net_numeric(c"127.0.0.1".as_ptr(), c"0".as_ptr(), address.as_mut_ptr()), 1);
            let name = (&raw mut address[0].name).cast::<libc::sockaddr>();
            assert_eq!(libc::bind(fd, name, address[0].length), 0);
            assert_eq!(libc::listen(fd, 5), 0);
            assert_eq!(libc::getsockname(fd, name, &mut address[0].length), 0);
            u16::from_be((*name.cast::<libc::sockaddr_in>()).sin_port)
        };
        pith_handle_release(listener);
        assert_eq!(pith_net_accept(listener), -i64::from(libc::EAGAIN));
        let _client = TcpStream::connect(("127.0.0.1", port)).expect("connected");
        let accepted = pith_net_accept(listener);
        assert!(accepted > 0);
        assert_eq!(flags(accepted), (true, true));
        assert!(sends_at_once(accepted));
        pith_handle_close(accepted);
        pith_handle_close(listener);
    }

    #[test]
    fn nothing_is_accepted_after_a_shutdown_or_a_close() {
        let refused = -i64::from(libc::EBADF);
        let (listener, port) = new_listener();
        let _waits = TcpStream::connect(("127.0.0.1", port)).expect("connected");
        assert_eq!(pith_handle_shut_down(listener), 1);
        assert_eq!(pith_net_accept(listener), refused);
        assert_eq!(pith_handle_close(listener), 1);
        assert_eq!(pith_net_accept(listener), refused);
        assert_eq!(pith_net_accept(0), refused);
    }

    #[test]
    fn a_host_is_looked_up_only_when_asked_to() {
        let mut found = no_addresses(4);
        // SAFETY: the texts end with a zero, and there is room for four addresses.
        unsafe {
            let into = found.as_mut_ptr();
            assert_eq!(pith_net_numeric(c"localhost".as_ptr(), c"80".as_ptr(), into), 0);
            assert_eq!(pith_net_numeric(c"::1".as_ptr(), c"80".as_ptr(), into), 1);
            assert_eq!(i32::from(found[0].name.ss_family), libc::AF_INET6);
            let into = found.as_mut_ptr();
            assert!(pith_net_look_up(c"localhost".as_ptr(), c"80".as_ptr(), into, 4) >= 1);
            assert_eq!(pith_net_look_up(c"127.0.0.1".as_ptr(), c"80".as_ptr(), into, 0), 0);
            assert_eq!(pith_net_look_up(c"".as_ptr(), c"http".as_ptr(), into, 4), 0);
        }
    }

    #[test]
    fn a_unix_path_must_fit() {
        let room = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len();
        let path = CString::new("x".repeat(room)).expect("a path");
        let mut address = no_addresses(1);
        // SAFETY: the path has `room` bytes, and there is room for one address.
        unsafe {
            let into = address.as_mut_ptr();
            assert_eq!(pith_net_unix(path.as_ptr().cast(), room as i64, into), 0);
            assert_eq!(pith_net_unix(path.as_ptr().cast(), room as i64 - 1, into), 1);
        }
        assert_eq!(address[0].length as usize, size_of::<libc::sockaddr_un>());
    }
}
