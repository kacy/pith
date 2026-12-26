use super::io::*;
use super::unix::*;
use super::*;
use crate::ffi_util::unbox_result;

/// whether `fd` has close-on-exec and non-blocking set.
fn cloexec_and_nonblocking(fd: RawFd) -> (bool, bool) {
    // SAFETY: reading the flags of a descriptor the test owns.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    // SAFETY: as above.
    let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    (
        fd_flags & libc::FD_CLOEXEC != 0,
        fl_flags & libc::O_NONBLOCK != 0,
    )
}

#[test]
fn green_accept_and_connect_sockets_are_cloexec() {
    use std::os::unix::io::AsRawFd;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let accepted = accept_raw(listener.as_raw_fd(), true);
    assert!(accepted >= 0, "accept: {}", std::io::Error::last_os_error());
    assert_eq!(cloexec_and_nonblocking(accepted), (true, true));

    let _client2 = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let accepted_blocking = accept_raw(listener.as_raw_fd(), false);
    assert!(
        accepted_blocking >= 0,
        "blocking accept: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(cloexec_and_nonblocking(accepted_blocking), (true, false));

    let created = stream_socket(libc::AF_INET);
    assert!(created >= 0);
    assert_eq!(cloexec_and_nonblocking(created), (true, true));

    // SAFETY: closing the descriptors this test created.
    unsafe {
        libc::close(accepted);
        libc::close(accepted_blocking);
        libc::close(created);
    }
}

#[test]
fn dns_resolve_rejects_null_and_invalid_utf8() {
    let invalid = [0xffu8, 0x00];

    unsafe {
        assert!(unbox_result(pith_dns_resolve(std::ptr::null())).is_err());
        assert!(unbox_result(pith_dns_resolve(invalid.as_ptr() as *const i8)).is_err());
    }
}

/// the first failure most servers meet is a port that is taken, and the first
/// most clients meet is a server that is not up. each names its address.
#[test]
fn a_failed_listen_or_connect_names_the_address_and_the_reason() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port() as i64;
    let host = c"127.0.0.1".as_ptr();
    let reason = |code| std::io::Error::from_raw_os_error(code);
    unsafe {
        assert_eq!(
            unbox_result(pith_tcp_listen(host, port)),
            Err(format!("tcp_listen failed: 127.0.0.1:{port}: {}", reason(libc::EADDRINUSE)))
        );
        drop(taken);
        assert_eq!(
            unbox_result(pith_tcp_connect(host, port)),
            Err(format!("tcp_connect failed: 127.0.0.1:{port}: {}", reason(libc::ECONNREFUSED)))
        );
        let path = c"/nonexistent/pith.sock".as_ptr();
        assert_eq!(
            unbox_result(pith_unix_connect(path)),
            Err(format!("unix_connect failed: /nonexistent/pith.sock: {}", reason(libc::ENOENT)))
        );
        assert_eq!(
            unbox_result(pith_unix_listen(c"".as_ptr())),
            Err("unix_listen failed: \"\": the socket path is empty".to_string())
        );
    }
}

// a burst of connections larger than std's default backlog of 128 must
// all complete their handshakes while nothing is accepting yet. with the
// default backlog the kernel drops the SYNs past the queue limit and the
// connects below time out.
#[test]
fn listener_queues_a_burst_past_the_default_backlog() {
    use std::os::unix::io::AsRawFd;
    const BURST: usize = 300;
    let max = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if max <= BURST {
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    widen_backlog(listener.as_raw_fd());
    let addr = listener.local_addr().unwrap();
    let clients: Vec<_> = (0..BURST)
        .map(|i| {
            std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500))
                .unwrap_or_else(|e| panic!("connect {i} of {BURST} failed: {e}"))
        })
        .collect();
    assert_eq!(clients.len(), BURST);
}

#[cfg(unix)]
#[test]
fn unix_socket_listen_connect_accept_roundtrip() {
    let dir = std::env::temp_dir().join(format!(
        "pith-unix-rt-test-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let sock_path = dir.join("test.sock");
    let _ = std::fs::remove_file(&sock_path);
    let cpath = std::ffi::CString::new(sock_path.to_str().unwrap()).unwrap();

    let listener = unsafe { unbox_result(pith_unix_listen(cpath.as_ptr())) }.unwrap();
    let client = unsafe { unbox_result(pith_unix_connect(cpath.as_ptr())) }.unwrap();
    let server = pith_unix_accept(listener);
    assert!(server != 0, "pith_unix_accept failed");

    let payload = b"hello unix";
    let written = socket_write(client, payload).unwrap();
    assert_eq!(written, payload.len());
    let received = socket_read(server, 64).unwrap();
    assert_eq!(received, payload);

    pith_tcp_close(server);
    pith_tcp_close(client);
    pith_tcp_close(listener);
    let _ = std::fs::remove_file(&sock_path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn tcp_shutdown_wakes_non_green_accept_immediately() {
    let host = std::ffi::CString::new("127.0.0.1").unwrap();
    let listener = unsafe { unbox_result(pith_tcp_listen(host.as_ptr(), 0)) }.unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let accepted = pith_tcp_accept(listener);
        let _ = tx.send(accepted);
    });

    // Give the accept thread time to block in poll(2).
    std::thread::sleep(std::time::Duration::from_millis(50));
    let shut = pith_tcp_shutdown(listener);
    assert_eq!(shut, 1, "pith_tcp_shutdown must return 1 on a listening socket");

    let accepted = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("pith_tcp_accept did not wake after pith_tcp_shutdown");
    assert_eq!(accepted, 0, "accept on a shut-down listener must return 0");
    handle.join().unwrap();
    pith_tcp_close(listener);
}

#[test]
fn tcp_write_all_buf_roundtrips_and_rejects_invalid_handles() {
    use std::io::Read;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port() as i64;
    let host = std::ffi::CString::new("127.0.0.1").unwrap();

    let reader = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).unwrap();
        got
    });

    let client = unsafe { unbox_result(pith_tcp_connect(host.as_ptr(), port)) }.unwrap();

    unsafe {
        // Empty buffer succeeds with 0 bytes written.
        let empty = crate::bytes::pith_byte_buffer_new();
        let res = unbox_result(pith_tcp_write_all_buf(client, empty));
        assert_eq!(res, Ok(0));
        crate::bytes::pith_byte_buffer_free(empty);

        // Invalid buffer handle returns an error cleanly.
        let bad = unbox_result(pith_tcp_write_all_buf(client, 0));
        assert!(bad.is_err());

        // Multi-chunk 128 KiB payload round-trips intact.
        let payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
        let bytes = crate::bytes::pith_bytes_from_slice(&payload);
        let buf = crate::bytes::pith_byte_buffer_with_capacity(payload.len() as i64);
        let _ = unbox_result(crate::bytes::pith_byte_buffer_write(buf, bytes));
        let sent = unbox_result(pith_tcp_write_all_buf(client, buf));
        assert_eq!(sent, Ok(payload.len() as i64));

        crate::bytes::pith_bytes_release(bytes);
        crate::bytes::pith_byte_buffer_free(buf);
        pith_tcp_close(client);

        let received = reader.join().unwrap();
        assert_eq!(received, payload);
    }
}
