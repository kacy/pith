//! What `std.runtime.socket` needs from the system's headers: the addresses of a host in
//! the system's own layout, and new sockets that never block and that no other program
//! inherits.
//!
//! Connecting, listening, reading and writing are in Pith. It waits for a socket through
//! `fdio::handle`.

use crate::fdio::number_or_code;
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

const TCP_OPEN_LISTEN: i64 = 1;
const TCP_OPEN_REUSE_PORT: i64 = 2;

fn open_tcp(family: i64, flags: i64) -> io::Result<OwnedFd> {
    use std::os::fd::AsRawFd;

    let family = libc::c_int::try_from(family)
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    if family == libc::AF_UNIX && (flags & TCP_OPEN_REUSE_PORT) != 0 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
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
        let fd = socket.as_raw_fd();
        if (flags & TCP_OPEN_LISTEN) != 0 {
            set_option_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
        }
        if (flags & TCP_OPEN_REUSE_PORT) != 0 {
            set_option_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;
        }
    }
    Ok(socket)
}

fn open(family: i64, to_listen: bool) -> io::Result<OwnedFd> {
    let flags = if to_listen { TCP_OPEN_LISTEN } else { 0 };
    open_tcp(family, flags)
}

/// The next connection that waits at a listener. It never blocks.
fn accept(listener: libc::c_int) -> io::Result<OwnedFd> {
    let nobody = std::ptr::null_mut();
    #[cfg(target_os = "linux")]
    // SAFETY: the caller holds the listener open, and nobody wants the peer's address.
    let fd = unsafe { libc::accept4(listener, nobody, std::ptr::null_mut(), NEW_FLAGS) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: As above.
    let fd = unsafe { libc::accept(listener, nobody, std::ptr::null_mut()) };
    made(fd)
}

/// Make a socket for addresses of this family, to connect or to listen. Returns its number,
/// or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_open(family: i64, to_listen: i64) -> i64 {
    number_or_code(open(family, to_listen != 0))
}

/// Make a TCP socket for `family` with optional pre-bind flags (`TCP_OPEN_LISTEN`,
/// `TCP_OPEN_REUSE_PORT`). Returns its descriptor number, or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_open_tcp(family: i64, flags: i64) -> i64 {
    number_or_code(open_tcp(family, flags))
}

/// Accept a connection that waits at the listener with this number, which the caller holds
/// open. Returns the number of the connection, or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_accept(listener: i64) -> i64 {
    number_or_code(accept(listener as libc::c_int))
}

const UDP_OPEN_REUSE_ADDR: i64 = 1;
const UDP_OPEN_REUSE_PORT: i64 = 2;
const UDP_OPEN_IPV6_ONLY: i64 = 4;

const UDP_OPT_BROADCAST: i64 = 1;
const UDP_OPT_TTL: i64 = 2;
const UDP_OPT_HOP_LIMIT: i64 = 3;
const UDP_OPT_RCVBUF: i64 = 4;
const UDP_OPT_SNDBUF: i64 = 5;
const UDP_OPT_MULTICAST_LOOP_V4: i64 = 6;
const UDP_OPT_MULTICAST_TTL_V4: i64 = 7;
const UDP_OPT_MULTICAST_LOOP_V6: i64 = 8;
const UDP_OPT_MULTICAST_HOPS_V6: i64 = 9;

const UDP_MAX_BATCH: usize = 64;
const UDP_MAX_DATAGRAM: usize = 65_535;

#[cfg(target_os = "linux")]
const IPV6_JOIN_OPT: libc::c_int = libc::IPV6_ADD_MEMBERSHIP;
#[cfg(not(target_os = "linux"))]
const IPV6_JOIN_OPT: libc::c_int = libc::IPV6_JOIN_GROUP;

#[cfg(target_os = "linux")]
const IPV6_LEAVE_OPT: libc::c_int = libc::IPV6_DROP_MEMBERSHIP;
#[cfg(not(target_os = "linux"))]
const IPV6_LEAVE_OPT: libc::c_int = libc::IPV6_LEAVE_GROUP;

fn raw_fd_arg(fd: i64) -> Result<libc::c_int, i64> {
    if fd < 0 {
        return Err(-i64::from(libc::EBADF));
    }
    libc::c_int::try_from(fd).map_err(|_| -i64::from(libc::EBADF))
}

fn last_errno_code() -> i64 {
    -i64::from(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
}

fn set_option_int(
    fd: libc::c_int,
    level: libc::c_int,
    option: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: caller holds `fd` open; `value` has size `size_of::<libc::c_int>()`.
    let status = unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn get_option_int(fd: libc::c_int, level: libc::c_int, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: caller holds `fd` open; `value` and `size` live on this frame.
    let status = unsafe { libc::getsockopt(fd, level, option, (&raw mut value).cast(), &mut size) };
    if status == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn set_option_u8(fd: libc::c_int, level: libc::c_int, option: libc::c_int, value: u8) -> io::Result<()> {
    // SAFETY: caller holds `fd` open; `value` has size 1.
    let status = unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&raw const value).cast(),
            size_of::<u8>() as libc::socklen_t,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn get_option_u8(fd: libc::c_int, level: libc::c_int, option: libc::c_int) -> io::Result<u8> {
    let mut value: u8 = 0;
    let mut size = size_of::<u8>() as libc::socklen_t;
    // SAFETY: caller holds `fd` open; `value` and `size` live on this frame.
    let status = unsafe { libc::getsockopt(fd, level, option, (&raw mut value).cast(), &mut size) };
    if status == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_udp(family: i64, flags: i64) -> io::Result<OwnedFd> {
    use std::os::fd::AsRawFd;

    let family = libc::c_int::try_from(family)
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_DGRAM | NEW_FLAGS;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_DGRAM;
    // SAFETY: makes a UDP socket. `made` inspects the return value and sets flags.
    let socket = made(unsafe { libc::socket(family, kind, 0) })?;
    let fd = socket.as_raw_fd();
    if (flags & UDP_OPEN_REUSE_ADDR) != 0 {
        set_option_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    }
    if (flags & UDP_OPEN_REUSE_PORT) != 0 {
        set_option_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;
    }
    if (flags & UDP_OPEN_IPV6_ONLY) != 0 && family == libc::AF_INET6 {
        set_option_int(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 1)?;
    }
    Ok(socket)
}

/// Make a non-blocking, close-on-exec UDP socket for `family` with optional pre-bind flags.
/// Returns its descriptor number, or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_open_udp(family: i64, flags: i64) -> i64 {
    number_or_code(open_udp(family, flags))
}

/// Set a UDP socket option identified by a portable option code. Returns 0 on success,
/// or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_set_udp_option(fd: i64, option: i64, value: i64) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    let result = match option {
        UDP_OPT_BROADCAST => {
            set_option_int(fd, libc::SOL_SOCKET, libc::SO_BROADCAST, i32::from(value != 0))
        }
        UDP_OPT_TTL => {
            if !(1..=255).contains(&value) {
                return -i64::from(libc::EINVAL);
            }
            set_option_int(fd, libc::IPPROTO_IP, libc::IP_TTL, value as libc::c_int)
        }
        UDP_OPT_HOP_LIMIT => {
            if !(1..=255).contains(&value) {
                return -i64::from(libc::EINVAL);
            }
            set_option_int(fd, libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS, value as libc::c_int)
        }
        UDP_OPT_RCVBUF => {
            if value <= 0 {
                return -i64::from(libc::EINVAL);
            }
            let clamped = value.min(i64::from(i32::MAX)) as libc::c_int;
            set_option_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, clamped)
        }
        UDP_OPT_SNDBUF => {
            if value <= 0 {
                return -i64::from(libc::EINVAL);
            }
            let clamped = value.min(i64::from(i32::MAX)) as libc::c_int;
            set_option_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, clamped)
        }
        UDP_OPT_MULTICAST_LOOP_V4 => {
            #[cfg(target_os = "linux")]
            {
                set_option_int(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, i32::from(value != 0))
            }
            #[cfg(not(target_os = "linux"))]
            {
                set_option_u8(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, u8::from(value != 0))
            }
        }
        UDP_OPT_MULTICAST_TTL_V4 => {
            if !(0..=255).contains(&value) {
                return -i64::from(libc::EINVAL);
            }
            #[cfg(target_os = "linux")]
            {
                set_option_int(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, value as libc::c_int)
            }
            #[cfg(not(target_os = "linux"))]
            {
                set_option_u8(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, value as u8)
            }
        }
        UDP_OPT_MULTICAST_LOOP_V6 => {
            let v: libc::c_uint = u32::from(value != 0);
            // SAFETY: caller holds `fd` open; `v` has size `size_of::<libc::c_uint>()`.
            let status = unsafe {
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MULTICAST_LOOP,
                    (&raw const v).cast(),
                    size_of::<libc::c_uint>() as libc::socklen_t,
                )
            };
            if status == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
        UDP_OPT_MULTICAST_HOPS_V6 => {
            if !(0..=255).contains(&value) {
                return -i64::from(libc::EINVAL);
            }
            set_option_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS, value as libc::c_int)
        }
        _ => return -i64::from(libc::EINVAL),
    };
    match result {
        Ok(()) => 0,
        Err(error) => -i64::from(error.raw_os_error().unwrap_or(libc::EIO)),
    }
}

/// Read a UDP socket option identified by a portable option code. Returns the non-negative
/// value on success, or the error code as a negative number.
#[no_mangle]
pub extern "C" fn pith_net_get_udp_option(fd: i64, option: i64) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    let result: io::Result<i64> = match option {
        UDP_OPT_BROADCAST => {
            get_option_int(fd, libc::SOL_SOCKET, libc::SO_BROADCAST).map(|v| i64::from(v != 0))
        }
        UDP_OPT_TTL => get_option_int(fd, libc::IPPROTO_IP, libc::IP_TTL).map(i64::from),
        UDP_OPT_HOP_LIMIT => get_option_int(fd, libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS)
            .map(|v| if v < 0 { 64 } else { i64::from(v) }),
        UDP_OPT_RCVBUF => get_option_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF).map(i64::from),
        UDP_OPT_SNDBUF => get_option_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF).map(i64::from),
        UDP_OPT_MULTICAST_LOOP_V4 => {
            #[cfg(target_os = "linux")]
            {
                get_option_int(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP)
                    .map(|v| i64::from(v != 0))
            }
            #[cfg(not(target_os = "linux"))]
            {
                get_option_u8(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP)
                    .map(|v| i64::from(v != 0))
            }
        }
        UDP_OPT_MULTICAST_TTL_V4 => {
            #[cfg(target_os = "linux")]
            {
                get_option_int(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL).map(i64::from)
            }
            #[cfg(not(target_os = "linux"))]
            {
                get_option_u8(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL).map(i64::from)
            }
        }
        UDP_OPT_MULTICAST_LOOP_V6 => {
            let mut v: libc::c_uint = 0;
            let mut size = size_of::<libc::c_uint>() as libc::socklen_t;
            // SAFETY: caller holds `fd` open; `v` and `size` live on this frame.
            let status = unsafe {
                libc::getsockopt(
                    fd,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MULTICAST_LOOP,
                    (&raw mut v).cast(),
                    &mut size,
                )
            };
            if status == 0 {
                Ok(i64::from(v != 0))
            } else {
                Err(io::Error::last_os_error())
            }
        }
        UDP_OPT_MULTICAST_HOPS_V6 => {
            get_option_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS).map(i64::from)
        }
        _ => return -i64::from(libc::EINVAL),
    };
    match result {
        Ok(value) => value.max(0),
        Err(error) => -i64::from(error.raw_os_error().unwrap_or(libc::EIO)),
    }
}

/// Join (`join != 0`) or leave an IPv4 multicast group on an interface address.
/// Returns 0 on success, or the error code as a negative number.
///
/// # Safety
/// `group` and `iface` must point to valid `Address` values.
#[no_mangle]
pub unsafe extern "C" fn pith_net_udp_multicast_v4(
    fd: i64,
    join: i64,
    group: *const Address,
    iface: *const Address,
) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    if group.is_null() || iface.is_null() {
        return -i64::from(libc::EINVAL);
    }
    // SAFETY: pointers were checked non-null and are valid `Address` structs per caller contract.
    let (group_len, iface_len, group_name, iface_name) =
        unsafe { ((*group).length, (*iface).length, &(*group).name, &(*iface).name) };
    let min_v4 = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    if group_len < min_v4
        || iface_len < min_v4
        || i32::from(group_name.ss_family) != libc::AF_INET
        || i32::from(iface_name.ss_family) != libc::AF_INET
    {
        return -i64::from(libc::EINVAL);
    }
    // SAFETY: both `ss_family` fields equal `AF_INET`, so casting to `sockaddr_in` is valid.
    let mreq = unsafe {
        let g = *(group_name as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
        let i = *(iface_name as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
        libc::ip_mreq {
            imr_multiaddr: g.sin_addr,
            imr_interface: i.sin_addr,
        }
    };
    let opt = if join != 0 {
        libc::IP_ADD_MEMBERSHIP
    } else {
        libc::IP_DROP_MEMBERSHIP
    };
    // SAFETY: caller holds `fd` open; `mreq` has size `size_of::<libc::ip_mreq>()`.
    let status = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            opt,
            (&raw const mreq).cast(),
            size_of::<libc::ip_mreq>() as libc::socklen_t,
        )
    };
    if status == 0 {
        0
    } else {
        last_errno_code()
    }
}

/// Join (`join != 0`) or leave an IPv6 multicast group on an interface index.
/// Returns 0 on success, or the error code as a negative number.
///
/// # Safety
/// `group` must point to a valid `Address` value.
#[no_mangle]
pub unsafe extern "C" fn pith_net_udp_multicast_v6(
    fd: i64,
    join: i64,
    group: *const Address,
    iface_index: i64,
) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    if group.is_null() {
        return -i64::from(libc::EINVAL);
    }
    let Ok(iface) = u32::try_from(iface_index) else {
        return -i64::from(libc::EINVAL);
    };
    // SAFETY: pointer was checked non-null and is a valid `Address` per caller contract.
    let (group_len, group_name) = unsafe { ((*group).length, &(*group).name) };
    let min_v6 = size_of::<libc::sockaddr_in6>() as libc::socklen_t;
    if group_len < min_v6 || i32::from(group_name.ss_family) != libc::AF_INET6 {
        return -i64::from(libc::EINVAL);
    }
    // SAFETY: `ss_family` equals `AF_INET6`, so casting to `sockaddr_in6` is valid.
    let mreq = unsafe {
        let g = *(group_name as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
        libc::ipv6_mreq {
            ipv6mr_multiaddr: g.sin6_addr,
            ipv6mr_interface: iface,
        }
    };
    let opt = if join != 0 { IPV6_JOIN_OPT } else { IPV6_LEAVE_OPT };
    // SAFETY: caller holds `fd` open; `mreq` has size `size_of::<libc::ipv6_mreq>()`.
    let status = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IPV6,
            opt,
            (&raw const mreq).cast(),
            size_of::<libc::ipv6_mreq>() as libc::socklen_t,
        )
    };
    if status == 0 {
        0
    } else {
        last_errno_code()
    }
}

/// Receive one datagram into `into[..count]`, recording the sender address when `from` is
/// non-null and setting `*truncated_out` to 1 when the kernel discarded trailing bytes.
/// Returns the byte count copied into `into`, or the error code as a negative number.
///
/// # Safety
/// `into` must be writable for `count` bytes (when `count > 0`), `from` must be null or
/// writable for one `Address`, and `truncated_out` must be null or writable for one `i64`.
#[no_mangle]
pub unsafe extern "C" fn pith_net_udp_recvmsg(
    fd: i64,
    into: *mut u8,
    count: i64,
    from: *mut Address,
    truncated_out: *mut i64,
) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    if count < 0 || (count > 0 && into.is_null()) {
        return -i64::from(libc::EINVAL);
    }
    let cap = (count as usize).min(UDP_MAX_DATAGRAM);
    let mut dummy: u8 = 0;
    let mut iov = libc::iovec {
        iov_base: if cap == 0 {
            (&raw mut dummy).cast()
        } else {
            into.cast()
        },
        iov_len: cap,
    };
    // SAFETY: a zeroed `msghdr` has empty control and name fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    if !from.is_null() {
        // SAFETY: `from` is writable per caller contract.
        msg.msg_name = unsafe { (&raw mut (*from).name).cast() };
        msg.msg_namelen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    }
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    // SAFETY: `fd` is held open by caller; `msg` and `iov` point to valid buffers.
    let got = unsafe { libc::recvmsg(fd, &raw mut msg, 0) };
    if got < 0 {
        return last_errno_code();
    }
    if !from.is_null() {
        // SAFETY: `from` is writable per caller contract.
        unsafe {
            (*from).length = msg.msg_namelen;
        }
    }
    if !truncated_out.is_null() {
        // SAFETY: `truncated_out` is writable per caller contract.
        unsafe {
            *truncated_out = i64::from((msg.msg_flags & libc::MSG_TRUNC) != 0);
        }
    }
    (got as usize).min(cap) as i64
}

/// Receive up to `count` (at most 64) datagrams in a single call using `recvmmsg` on Linux
/// and a non-blocking drain loop on other Unix platforms. Each slot in `slab` is `max(stride, 1)`
/// bytes wide; `meta` receives `(bytes_read, truncated)` pairs of `i64`.
/// Returns the number of datagrams received, or the error code as a negative number.
///
/// # Safety
/// `slab` must be writable for `count * max(stride, 1)` bytes, `from` for `count` `Address`
/// entries, and `meta` for `2 * count` `i64` values.
#[no_mangle]
pub unsafe extern "C" fn pith_net_udp_recv_batch(
    fd: i64,
    slab: *mut u8,
    stride: i64,
    from: *mut Address,
    meta: *mut i64,
    count: i64,
) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    if count <= 0
        || count > UDP_MAX_BATCH as i64
        || stride < 0
        || stride > UDP_MAX_DATAGRAM as i64
        || slab.is_null()
        || from.is_null()
        || meta.is_null()
    {
        return -i64::from(libc::EINVAL);
    }
    let n_req = count as usize;
    let cap = stride as usize;
    let slot_stride = cap.max(1);

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    {
        // SAFETY: zero-initialized `mmsghdr` and `iovec` arrays are valid C structs.
        let mut msgs: [libc::mmsghdr; UDP_MAX_BATCH] = unsafe { std::mem::zeroed() };
        let mut iovs: [libc::iovec; UDP_MAX_BATCH] = unsafe { std::mem::zeroed() };
        for i in 0..n_req {
            // SAFETY: caller guarantees `slab` and `from` cover `n_req` slots.
            unsafe {
                iovs[i].iov_base = slab.add(i * slot_stride).cast();
                iovs[i].iov_len = cap;
                msgs[i].msg_hdr.msg_name = (&raw mut (*from.add(i)).name).cast();
                msgs[i].msg_hdr.msg_namelen =
                    size_of::<libc::sockaddr_storage>() as libc::socklen_t;
                msgs[i].msg_hdr.msg_iov = &raw mut iovs[i];
                msgs[i].msg_hdr.msg_iovlen = 1;
            }
        }
        // SAFETY: `fd` is held open by caller; `msgs[..n_req]` reference valid buffers.
        let got = unsafe {
            libc::recvmmsg(
                fd,
                msgs.as_mut_ptr(),
                n_req as libc::c_uint,
                libc::MSG_DONTWAIT,
                std::ptr::null_mut(),
            )
        };
        if got < 0 {
            return last_errno_code();
        }
        let received = (got as usize).min(n_req);
        for (i, entry) in msgs.iter().take(received).enumerate() {
            let copied = (entry.msg_len as usize).min(cap) as i64;
            let truncated = i64::from((entry.msg_hdr.msg_flags & libc::MSG_TRUNC) != 0);
            // SAFETY: caller guarantees `from` and `meta` cover `n_req` entries.
            unsafe {
                (*from.add(i)).length = entry.msg_hdr.msg_namelen;
                *meta.add(i * 2) = copied;
                *meta.add(i * 2 + 1) = truncated;
            }
        }
        received as i64
    }

    #[cfg(not(all(target_os = "linux", not(target_env = "musl"))))]
    {
        let mut received: usize = 0;
        for i in 0..n_req {
            let mut truncated: i64 = 0;
            // SAFETY: caller guarantees `slab`, `from`, and `meta` cover `n_req` entries.
            let got = unsafe {
                pith_net_udp_recvmsg(
                    i64::from(fd),
                    slab.add(i * slot_stride),
                    cap as i64,
                    from.add(i),
                    &raw mut truncated,
                )
            };
            if got < 0 {
                return if received == 0 { got } else { received as i64 };
            }
            // On macOS/BSD, shutdown(SHUT_RDWR) on a connected UDP socket makes recvmsg
            // return 0 with msg_namelen == 0 (EOF) rather than EAGAIN. Stop instead of
            // fabricating empty datagrams for the remaining batch slots.
            // SAFETY: `from` covers `n_req` entries.
            let name_len = unsafe { (*from.add(i)).length };
            if got == 0 && name_len == 0 && truncated == 0 {
                return if received == 0 {
                    -i64::from(libc::EBADF)
                } else {
                    received as i64
                };
            }
            // SAFETY: `meta` has room for `2 * n_req` i64 values.
            unsafe {
                *meta.add(i * 2) = got;
                *meta.add(i * 2 + 1) = truncated;
            }
            received += 1;
        }
        received as i64
    }
}

/// Send up to `count` (at most 64) datagrams in a single call using `sendmmsg` on Linux
/// and a `sendto` loop on other Unix platforms. `slices` holds `count` pairs of
/// `(pointer, length)` as `i64`. Returns the number of datagrams accepted, or the error
/// code as a negative number.
///
/// # Safety
/// `slices` must be readable for `2 * count` `i64` values, each referenced payload must
/// remain readable for its length, and `to` must be readable for `count` `Address` entries.
#[no_mangle]
pub unsafe extern "C" fn pith_net_udp_send_batch(
    fd: i64,
    slices: *const i64,
    to: *const Address,
    count: i64,
) -> i64 {
    let fd = match raw_fd_arg(fd) {
        Ok(fd) => fd,
        Err(code) => return code,
    };
    if count <= 0 || count > UDP_MAX_BATCH as i64 || slices.is_null() || to.is_null() {
        return -i64::from(libc::EINVAL);
    }
    let n_req = count as usize;
    let max_addr_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    for i in 0..n_req {
        // SAFETY: caller guarantees `slices` and `to` cover `n_req` entries.
        let (ptr, len, addr_len) =
            unsafe { (*slices.add(i * 2), *slices.add(i * 2 + 1), (*to.add(i)).length) };
        if len < 0 || len > UDP_MAX_DATAGRAM as i64 || (len > 0 && ptr == 0) {
            return -i64::from(libc::EINVAL);
        }
        if addr_len == 0 || addr_len > max_addr_len {
            return -i64::from(libc::EINVAL);
        }
    }

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    {
        let mut dummy: u8 = 0;
        // SAFETY: zero-initialized `mmsghdr` and `iovec` arrays are valid C structs.
        let mut msgs: [libc::mmsghdr; UDP_MAX_BATCH] = unsafe { std::mem::zeroed() };
        let mut iovs: [libc::iovec; UDP_MAX_BATCH] = unsafe { std::mem::zeroed() };
        for i in 0..n_req {
            // SAFETY: pointers and lengths were validated above.
            unsafe {
                let ptr = *slices.add(i * 2);
                let len = *slices.add(i * 2 + 1) as usize;
                iovs[i].iov_base = if len == 0 {
                    (&raw mut dummy).cast()
                } else {
                    ptr as *mut libc::c_void
                };
                iovs[i].iov_len = len;
                msgs[i].msg_hdr.msg_name = (&raw const (*to.add(i)).name).cast_mut().cast();
                msgs[i].msg_hdr.msg_namelen = (*to.add(i)).length;
                msgs[i].msg_hdr.msg_iov = &raw mut iovs[i];
                msgs[i].msg_hdr.msg_iovlen = 1;
            }
        }
        // SAFETY: `fd` is held open by caller; `msgs[..n_req]` reference valid buffers.
        let sent = unsafe { libc::sendmmsg(fd, msgs.as_mut_ptr(), n_req as libc::c_uint, 0) };
        if sent < 0 {
            return last_errno_code();
        }
        (sent as usize).min(n_req) as i64
    }

    #[cfg(not(all(target_os = "linux", not(target_env = "musl"))))]
    {
        let dummy: u8 = 0;
        let mut sent: usize = 0;
        for i in 0..n_req {
            // SAFETY: pointers and lengths were validated above.
            let n = unsafe {
                let ptr = *slices.add(i * 2);
                let len = *slices.add(i * 2 + 1) as usize;
                let data = if len == 0 {
                    (&raw const dummy).cast()
                } else {
                    ptr as *const libc::c_void
                };
                let name = (&raw const (*to.add(i)).name).cast::<libc::sockaddr>();
                libc::sendto(fd, data, len, 0, name, (*to.add(i)).length)
            };
            if n < 0 {
                return if sent == 0 { last_errno_code() } else { sent as i64 };
            }
            sent += 1;
        }
        sent as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    fn no_addresses(count: usize) -> Vec<Address> {
        // SAFETY: an address is only numbers, and zero is one.
        (0..count).map(|_| unsafe { std::mem::zeroed() }).collect()
    }

    /// the socket with a number that a call returned.
    fn socket(number: i64) -> OwnedFd {
        assert!(number >= 0);
        // SAFETY: the call returned a new descriptor.
        unsafe { OwnedFd::from_raw_fd(number as i32) }
    }

    fn flags(socket: &OwnedFd) -> (bool, bool) {
        let fd = socket.as_raw_fd();
        // SAFETY: asks for the flags of an open descriptor.
        let (of_fd, of_file) =
            unsafe { (libc::fcntl(fd, libc::F_GETFD), libc::fcntl(fd, libc::F_GETFL)) };
        (of_fd & libc::FD_CLOEXEC != 0, of_file & libc::O_NONBLOCK != 0)
    }

    fn sends_at_once(socket: &OwnedFd) -> bool {
        let fd = socket.as_raw_fd();
        let (mut on, mut size) = (0 as libc::c_int, size_of::<libc::c_int>() as libc::socklen_t);
        // SAFETY: the value and its size are this frame's.
        let status = unsafe {
            let value = (&raw mut on).cast();
            libc::getsockopt(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, value, &mut size)
        };
        status == 0 && on != 0
    }

    #[test]
    fn an_address_is_as_big_as_pith_expects() {
        assert_eq!(size_of::<Address>(), 136);
        assert_eq!(std::mem::offset_of!(Address, name), 8);
    }

    #[test]
    fn a_new_socket_never_blocks_and_stays_in_this_program() {
        for family in [libc::AF_INET, libc::AF_UNIX] {
            assert_eq!(flags(&socket(pith_net_open(family.into(), 0))), (true, true));
        }
        assert!(pith_net_open(-1, 0) < 0);
    }

    #[test]
    fn an_accepted_socket_is_like_a_new_one() {
        let listener = socket(pith_net_open(libc::AF_INET.into(), 1));
        assert!(sends_at_once(&listener));
        let mut address = no_addresses(1);
        let fd = listener.as_raw_fd();
        // SAFETY: the texts end with a zero, and there is room for one address.
        let port = unsafe {
            assert_eq!(pith_net_numeric(c"127.0.0.1".as_ptr(), c"0".as_ptr(), address.as_mut_ptr()), 1);
            let name = (&raw mut address[0].name).cast::<libc::sockaddr>();
            assert_eq!(libc::bind(fd, name, address[0].length), 0);
            assert_eq!(libc::listen(fd, 5), 0);
            assert_eq!(libc::getsockname(fd, name, &mut address[0].length), 0);
            u16::from_be((*name.cast::<libc::sockaddr_in>()).sin_port)
        };
        assert_eq!(pith_net_accept(fd.into()), -i64::from(libc::EAGAIN));
        let _client = TcpStream::connect(("127.0.0.1", port)).expect("connected");
        // on macOS the client can be connected before the listener has the connection
        let mut arrived = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: poll gets the one entry it is told of.
        assert_eq!(unsafe { libc::poll(&raw mut arrived, 1, 10_000) }, 1);
        let accepted = socket(pith_net_accept(fd.into()));
        assert_eq!(flags(&accepted), (true, true));
        assert!(sends_at_once(&accepted));
        assert!(pith_net_accept(-1) < 0);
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

    #[test]
    fn udp_open_sets_flags_and_options_round_trip() {
        let sock = socket(pith_net_open_udp(
            libc::AF_INET.into(),
            UDP_OPEN_REUSE_ADDR | UDP_OPEN_REUSE_PORT,
        ));
        assert_eq!(flags(&sock), (true, true));
        assert!(pith_net_open_udp(-1, 0) < 0);

        let fd = i64::from(sock.as_raw_fd());
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_BROADCAST, 1), 0);
        assert_eq!(pith_net_get_udp_option(fd, UDP_OPT_BROADCAST), 1);
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_BROADCAST, 0), 0);
        assert_eq!(pith_net_get_udp_option(fd, UDP_OPT_BROADCAST), 0);

        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_TTL, 42), 0);
        assert_eq!(pith_net_get_udp_option(fd, UDP_OPT_TTL), 42);
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_TTL, 0), -i64::from(libc::EINVAL));
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_TTL, 256), -i64::from(libc::EINVAL));

        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_MULTICAST_TTL_V4, 2), 0);
        assert_eq!(pith_net_get_udp_option(fd, UDP_OPT_MULTICAST_TTL_V4), 2);
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_MULTICAST_LOOP_V4, 0), 0);
        assert_eq!(pith_net_get_udp_option(fd, UDP_OPT_MULTICAST_LOOP_V4), 0);

        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_RCVBUF, 65_536), 0);
        assert!(pith_net_get_udp_option(fd, UDP_OPT_RCVBUF) > 0);
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_SNDBUF, 65_536), 0);
        assert!(pith_net_get_udp_option(fd, UDP_OPT_SNDBUF) > 0);
        assert_eq!(pith_net_set_udp_option(fd, UDP_OPT_RCVBUF, 0), -i64::from(libc::EINVAL));
        assert_eq!(pith_net_set_udp_option(fd, 99, 1), -i64::from(libc::EINVAL));
        assert_eq!(pith_net_get_udp_option(-1, UDP_OPT_TTL), -i64::from(libc::EBADF));
    }

    #[test]
    fn udp_recvmsg_reports_truncation_and_zero_length_packets() {
        let rx = socket(pith_net_open_udp(libc::AF_INET.into(), 0));
        let tx = socket(pith_net_open_udp(libc::AF_INET.into(), 0));
        let mut bind_addr = no_addresses(1);
        let rx_fd = rx.as_raw_fd();
        let tx_fd = tx.as_raw_fd();
        unsafe {
            assert_eq!(
                pith_net_numeric(c"127.0.0.1".as_ptr(), c"0".as_ptr(), bind_addr.as_mut_ptr()),
                1
            );
            let name = (&raw mut bind_addr[0].name).cast::<libc::sockaddr>();
            assert_eq!(libc::bind(rx_fd, name, bind_addr[0].length), 0);
            bind_addr[0].length = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            assert_eq!(libc::getsockname(rx_fd, name, &mut bind_addr[0].length), 0);

            // Send a 9-byte packet and receive into a 4-byte buffer: must flag truncated.
            let payload = b"123456789";
            assert_eq!(
                libc::sendto(
                    tx_fd,
                    payload.as_ptr().cast(),
                    payload.len(),
                    0,
                    name,
                    bind_addr[0].length,
                ),
                9
            );
            let mut pfd = libc::pollfd { fd: rx_fd, events: libc::POLLIN, revents: 0 };
            assert_eq!(libc::poll(&raw mut pfd, 1, 5_000), 1);
            let mut buf = [0u8; 4];
            let mut from = no_addresses(1);
            let mut truncated = 0i64;
            let got = pith_net_udp_recvmsg(
                i64::from(rx_fd),
                buf.as_mut_ptr(),
                buf.len() as i64,
                from.as_mut_ptr(),
                &raw mut truncated,
            );
            assert_eq!(got, 4);
            assert_eq!(&buf, b"1234");
            assert_eq!(truncated, 1);
            assert!(from[0].length > 0);

            // Send a 0-byte datagram: must succeed with 0 bytes and truncated = 0.
            let dummy = 0u8;
            assert_eq!(
                libc::sendto(tx_fd, (&raw const dummy).cast(), 0, 0, name, bind_addr[0].length),
                0
            );
            pfd.revents = 0;
            assert_eq!(libc::poll(&raw mut pfd, 1, 5_000), 1);
            truncated = 1;
            let empty_got = pith_net_udp_recvmsg(
                i64::from(rx_fd),
                buf.as_mut_ptr(),
                buf.len() as i64,
                from.as_mut_ptr(),
                &raw mut truncated,
            );
            assert_eq!(empty_got, 0);
            assert_eq!(truncated, 0);
        }
    }

    #[test]
    fn udp_multicast_validates_arguments() {
        let v4 = socket(pith_net_open_udp(libc::AF_INET.into(), 0));
        let v4_fd = i64::from(v4.as_raw_fd());
        let mut addr_v4 = no_addresses(1);
        let mut addr_v6 = no_addresses(1);
        unsafe {
            assert_eq!(
                pith_net_numeric(c"224.0.0.251".as_ptr(), c"0".as_ptr(), addr_v4.as_mut_ptr()),
                1
            );
            assert_eq!(
                pith_net_numeric(c"ff02::1".as_ptr(), c"0".as_ptr(), addr_v6.as_mut_ptr()),
                1
            );
            // Null and family-mismatch arguments must fail with EINVAL.
            assert_eq!(
                pith_net_udp_multicast_v4(v4_fd, 1, std::ptr::null(), addr_v4.as_ptr()),
                -i64::from(libc::EINVAL)
            );
            assert_eq!(
                pith_net_udp_multicast_v4(v4_fd, 1, addr_v6.as_ptr(), addr_v4.as_ptr()),
                -i64::from(libc::EINVAL)
            );
            assert_eq!(
                pith_net_udp_multicast_v6(v4_fd, 1, addr_v4.as_ptr(), 0),
                -i64::from(libc::EINVAL)
            );
            assert_eq!(
                pith_net_udp_multicast_v6(v4_fd, 1, addr_v6.as_ptr(), -1),
                -i64::from(libc::EINVAL)
            );
        }
    }

    #[test]
    fn udp_batch_send_and_recv_round_trip() {
        let rx = socket(pith_net_open_udp(libc::AF_INET.into(), 0));
        let tx = socket(pith_net_open_udp(libc::AF_INET.into(), 0));
        let mut target = no_addresses(3);
        let rx_fd = rx.as_raw_fd();
        let tx_fd = tx.as_raw_fd();
        unsafe {
            assert_eq!(
                pith_net_numeric(c"127.0.0.1".as_ptr(), c"0".as_ptr(), target.as_mut_ptr()),
                1
            );
            let name = (&raw mut target[0].name).cast::<libc::sockaddr>();
            assert_eq!(libc::bind(rx_fd, name, target[0].length), 0);
            target[0].length = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            assert_eq!(libc::getsockname(rx_fd, name, &mut target[0].length), 0);
            let addr0 = std::ptr::read(&target[0]);
            std::ptr::write(&mut target[1], std::ptr::read(&addr0));
            std::ptr::write(&mut target[2], addr0);

            let p0 = b"alpha";
            let p2 = b"0123456789";
            let slices: [i64; 6] = [
                p0.as_ptr() as i64,
                p0.len() as i64,
                0,
                0,
                p2.as_ptr() as i64,
                p2.len() as i64,
            ];
            let sent = pith_net_udp_send_batch(
                i64::from(tx_fd),
                slices.as_ptr(),
                target.as_ptr(),
                3,
            );
            assert_eq!(sent, 3);

            let mut pfd = libc::pollfd { fd: rx_fd, events: libc::POLLIN, revents: 0 };
            assert_eq!(libc::poll(&raw mut pfd, 1, 5_000), 1);

            let mut slab = [0u8; 3 * 6];
            let mut from = no_addresses(3);
            let mut meta = [0i64; 6];
            let mut total = 0usize;
            let mut payloads: Vec<(Vec<u8>, i64)> = Vec::new();
            while total < 3 {
                let got = pith_net_udp_recv_batch(
                    i64::from(rx_fd),
                    slab.as_mut_ptr(),
                    6,
                    from.as_mut_ptr(),
                    meta.as_mut_ptr(),
                    (3 - total) as i64,
                );
                if got == -i64::from(libc::EAGAIN) {
                    pfd.revents = 0;
                    assert_eq!(libc::poll(&raw mut pfd, 1, 5_000), 1);
                    continue;
                }
                assert!(got > 0);
                for i in 0..(got as usize) {
                    let len = meta[i * 2] as usize;
                    let trunc = meta[i * 2 + 1];
                    payloads.push((slab[i * 6..i * 6 + len].to_vec(), trunc));
                }
                total += got as usize;
            }
            assert_eq!(payloads.len(), 3);
            assert_eq!(payloads[0], (b"alpha".to_vec(), 0));
            assert_eq!(payloads[1], (Vec::new(), 0));
            assert_eq!(payloads[2], (b"012345".to_vec(), 1));

            // Invalid arguments fail cleanly.
            assert_eq!(
                pith_net_udp_recv_batch(
                    i64::from(rx_fd),
                    slab.as_mut_ptr(),
                    6,
                    from.as_mut_ptr(),
                    meta.as_mut_ptr(),
                    0,
                ),
                -i64::from(libc::EINVAL)
            );
            assert_eq!(
                pith_net_udp_send_batch(i64::from(tx_fd), slices.as_ptr(), target.as_ptr(), 65),
                -i64::from(libc::EINVAL)
            );
        }
    }

    #[test]
    fn tcp_open_reuse_port_allows_two_listeners_on_same_port() {
        let l1 = socket(pith_net_open_tcp(
            libc::AF_INET.into(),
            TCP_OPEN_LISTEN | TCP_OPEN_REUSE_PORT,
        ));
        let l2 = socket(pith_net_open_tcp(
            libc::AF_INET.into(),
            TCP_OPEN_LISTEN | TCP_OPEN_REUSE_PORT,
        ));
        assert_eq!(flags(&l1), (true, true));
        assert_eq!(flags(&l2), (true, true));
        assert!(sends_at_once(&l1));
        assert!(sends_at_once(&l2));
        assert_ne!(
            get_option_int(l1.as_raw_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR)
                .expect("getsockopt SO_REUSEADDR"),
            0
        );
        assert_ne!(
            get_option_int(l1.as_raw_fd(), libc::SOL_SOCKET, libc::SO_REUSEPORT)
                .expect("getsockopt SO_REUSEPORT"),
            0
        );
        assert!(pith_net_open_tcp(-1, TCP_OPEN_LISTEN) < 0);
        assert_eq!(
            pith_net_open_tcp(libc::AF_UNIX.into(), TCP_OPEN_REUSE_PORT),
            -i64::from(libc::EINVAL)
        );

        let mut address = no_addresses(1);
        let fd1 = l1.as_raw_fd();
        let fd2 = l2.as_raw_fd();
        // SAFETY: numeric address fits in `address`, and both descriptors are open.
        unsafe {
            assert_eq!(
                pith_net_numeric(c"127.0.0.1".as_ptr(), c"0".as_ptr(), address.as_mut_ptr()),
                1
            );
            let name = (&raw mut address[0].name).cast::<libc::sockaddr>();
            assert_eq!(libc::bind(fd1, name, address[0].length), 0);
            assert_eq!(libc::listen(fd1, 8), 0);
            address[0].length = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            assert_eq!(libc::getsockname(fd1, name, &mut address[0].length), 0);
            assert_eq!(libc::bind(fd2, name, address[0].length), 0);
            assert_eq!(libc::listen(fd2, 8), 0);
        }
    }
}
