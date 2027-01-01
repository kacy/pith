//! What Pith code can't know about files on its own, for `std.runtime.fd`: the numbers of
//! `open`'s flags and the layout of `stat`'s struct are different on every system.

use super::directory::start_of;
use std::ffi::c_char;

/// Why a file is opened, with the name that `std.runtime.fd` has for the place in this list.
const FLAGS: [(&str, libc::c_int); 11] = [
    ("READ", libc::O_RDONLY),
    ("READ_NOW", libc::O_RDONLY | libc::O_NONBLOCK),
    ("WRITE", libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC),
    ("APPEND", libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND),
    ("CREATE", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW),
    ("READ_NO_LINK", libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW),
    ("WRITE_NO_LINK", libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW),
    ("DIRECTORY", libc::O_RDONLY | libc::O_DIRECTORY),
    ("READ_WRITE", libc::O_RDWR | libc::O_CREAT),
    ("APPEND_NO_LINK", libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW),
    ("APPEND_EXISTING_NO_LINK", libc::O_WRONLY | libc::O_APPEND | libc::O_NOFOLLOW),
];

/// What `pith_file_info` can look up: the mode of a file, ...
const MODE: i64 = 0;
/// ... its size, ...
const SIZE: i64 = 1;
/// ... when its content last changed, in nanoseconds since the start of 1970, ...
const MODIFIED: i64 = 2;
/// ... its owner, ...
const OWNER: i64 = 3;
/// ... its group, ...
const GROUP: i64 = 4;
/// ... its own number on the disk, ...
const INODE: i64 = 5;
/// ... and when anything about it last changed, which no program can set.
const CHANGED: i64 = 6;

fn nanos(seconds: i64, rest: i64) -> i64 {
    seconds.saturating_mul(1_000_000_000).saturating_add(rest).max(-1)
}

fn stat_size(found: &libc::stat) -> i64 {
    // macos gives a pipe the size of what is in it at the moment
    if found.st_mode & libc::S_IFMT == libc::S_IFIFO {
        0
    } else {
        found.st_size
    }
}

/// Open a file for one of the reasons in `FLAGS`, where a path without a leading slash
/// starts from `parent` (see `start_of`). Returns its number, or -1 with the reason in
/// errno.
///
/// # Safety
/// `path` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_file_open(
    parent: i64,
    path: *const c_char,
    purpose: i64,
    permissions: i64,
) -> i64 {
    let Some((_, flags)) = usize::try_from(purpose).ok().and_then(|at| FLAGS.get(at)) else {
        crate::fdio::set_errno(libc::EINVAL);
        return -1;
    };
    // SAFETY: Caller guarantees `path`.
    let file = unsafe {
        libc::openat(start_of(parent), path, flags | libc::O_CLOEXEC, permissions as libc::c_uint)
    };
    #[cfg(target_os = "linux")]
    if file >= 0 && flags & libc::O_NONBLOCK != 0 && parent < 0 {
        // these are read in order, one part after the other. the many small files of one
        // directory have no second part. a hint that isn't taken is no error.
        // SAFETY: `file` is open.
        unsafe { libc::posix_fadvise(file, 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
    }
    file.into()
}

fn valid_raw_fd(fd: i64) -> Option<libc::c_int> {
    let raw_fd = libc::c_int::try_from(fd).ok()?;
    (raw_fd >= 0).then_some(raw_fd)
}

/// Look up one thing about an open file, or about the one that `path` leads to when it
/// isn't null. Returns -1 with the reason in errno.
///
/// # Safety
/// `path` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_file_info(file: i64, path: *const c_char, what: i64) -> i64 {
    let mut found = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let status = if path.is_null() {
        let Some(raw_fd) = valid_raw_fd(file) else {
            crate::fdio::set_errno(libc::EBADF);
            return -1;
        };
        // SAFETY: `raw_fd` is a non-negative descriptor and `found` is valid for writes.
        unsafe { libc::fstat(raw_fd, found.as_mut_ptr()) }
    } else {
        // SAFETY: Caller guarantees `path`, and `found` has room for what C writes.
        unsafe { libc::stat(path, found.as_mut_ptr()) }
    };
    if status != 0 {
        return -1;
    }
    // SAFETY: C filled it in, and zeroes are valid for the rest.
    let found = unsafe { found.assume_init() };
    match what {
        MODE => found.st_mode.into(),
        SIZE => stat_size(&found),
        MODIFIED => nanos(found.st_mtime as i64, found.st_mtime_nsec as i64),
        OWNER => found.st_uid.into(),
        GROUP => found.st_gid.into(),
        // only for a comparison, so a number above the largest `i64` may be negative
        INODE => found.st_ino as i64,
        CHANGED => nanos(found.st_ctime as i64, found.st_ctime_nsec as i64),
        _ => {
            crate::fdio::set_errno(libc::EINVAL);
            -1
        }
    }
}

/// Read `st_mode`, `st_size`, `st_uid`, `st_ino`, modified time, and status-change time
/// (both in nanoseconds since 1970) in a single `fstat(2)`, `stat(2)`, or `lstat(2)` call
/// into `out[0..6]`. When `path` is null, queries the open file descriptor `file`; otherwise
/// queries `path`, following symlinks when `follow != 0`. Returns 0, or -1 with errno set.
///
/// # Safety
/// `path` must be null or a valid null-terminated C string, and `out` must point to 6 writable `i64`s.
#[no_mangle]
pub unsafe extern "C" fn pith_file_stat(
    file: i64,
    path: *const c_char,
    follow: i64,
    out: *mut i64,
) -> i64 {
    if out.is_null() {
        crate::fdio::set_errno(libc::EINVAL);
        return -1;
    }
    let mut found = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let status = if path.is_null() {
        let Some(raw_fd) = valid_raw_fd(file) else {
            crate::fdio::set_errno(libc::EBADF);
            return -1;
        };
        // SAFETY: `raw_fd` is a non-negative descriptor and `found` is valid for writes.
        unsafe { libc::fstat(raw_fd, found.as_mut_ptr()) }
    } else if follow != 0 {
        // SAFETY: Caller guarantees `path` and `found` is valid for writes.
        unsafe { libc::stat(path, found.as_mut_ptr()) }
    } else {
        // SAFETY: Caller guarantees `path` and `found` is valid for writes.
        unsafe { libc::lstat(path, found.as_mut_ptr()) }
    };
    if status != 0 {
        return -1;
    }
    // SAFETY: C filled it in, and caller guarantees 6 writable `i64`s at `out`.
    let found = unsafe { found.assume_init() };
    unsafe {
        *out = found.st_mode.into();
        *out.add(1) = stat_size(&found);
        *out.add(2) = found.st_uid.into();
        *out.add(3) = found.st_ino as i64;
        *out.add(4) = nanos(found.st_mtime as i64, found.st_mtime_nsec as i64);
        *out.add(5) = nanos(found.st_ctime as i64, found.st_ctime_nsec as i64);
    }
    0
}

/// Read `st_mode`, `st_uid`, and `st_gid` of `path` with a single `lstat(2)` call
/// (without following symlinks) into `out[0..3]`. Returns 0, or -1 with errno set.
///
/// # Safety
/// `path` must be a valid null-terminated C string and `out` must point to 3 writable `i64`s.
#[no_mangle]
pub unsafe extern "C" fn pith_file_lstat(path: *const c_char, out: *mut i64) -> i64 {
    if path.is_null() || out.is_null() {
        crate::fdio::set_errno(libc::EINVAL);
        return -1;
    }
    let mut found = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: Caller guarantees `path` and `found` is valid for writes.
    if unsafe { libc::lstat(path, found.as_mut_ptr()) } != 0 {
        return -1;
    }
    // SAFETY: `lstat` succeeded and caller guarantees 3 writable `i64`s at `out`.
    let found = unsafe { found.assume_init() };
    unsafe {
        *out = found.st_mode.into();
        *out.add(1) = found.st_uid.into();
        *out.add(2) = found.st_gid.into();
    }
    0
}

/// Flush buffered writes for `fd` to storage, retrying on `EINTR`.
/// Uses `fdatasync(2)` on Linux when `data_only != 0` and `fsync(2)` otherwise.
/// Returns 0 on success, or -1 with errno preserved on error.
///
/// # Safety
/// `fd` must refer to an open file descriptor owned by the caller (invalid descriptors fail with `EBADF`).
#[no_mangle]
pub unsafe extern "C" fn pith_file_sync(fd: i64, data_only: i64) -> i64 {
    let Some(raw_fd) = valid_raw_fd(fd) else {
        crate::fdio::set_errno(libc::EBADF);
        return -1;
    };
    loop {
        // SAFETY: `raw_fd` is a non-negative file descriptor; the OS validates ownership and kind.
        let rc = unsafe {
            #[cfg(target_os = "linux")]
            {
                if data_only != 0 {
                    libc::fdatasync(raw_fd)
                } else {
                    libc::fsync(raw_fd)
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = data_only;
                libc::fsync(raw_fd)
            }
        };
        if rc == 0 {
            return 0;
        }
        if crate::fdio::errno() != libc::EINTR {
            return -1;
        }
    }
}

/// Return the number of logical CPU cores available to this process (at least 1).
#[no_mangle]
pub extern "C" fn pith_cpu_count() -> i64 {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(i64::MAX as usize) as i64)
}

/// Thread-safe system error text for `code`, returned as a fresh Pith string.
#[no_mangle]
pub extern "C" fn pith_error_text(code: i64) -> *mut i8 {
    let mut buf = [0u8; 256];
    let rc = i32::try_from(code)
        .map(|c| {
            // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
            unsafe { libc::strerror_r(c, buf.as_mut_ptr() as *mut c_char, buf.len()) }
        })
        .unwrap_or(-1);
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if std::str::from_utf8(&buf[..len]).is_ok() {
            return crate::pith_copy_bytes_to_cstring(&buf[..len]);
        }
    }
    let fallback = format!("error {code}");
    crate::pith_copy_bytes_to_cstring(fallback.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Pith module has these numbers too, because it can't ask for them.
    #[test]
    fn std_has_the_same_numbers() {
        let source = include_str!("../../../std/runtime/fd.pith").replace("\npub ", "\n");
        let purposes = FLAGS.iter().zip(0..).map(|((name, _), number)| (*name, number));
        let questions = [
            ("MODE", MODE),
            ("SIZE", SIZE),
            ("MODIFIED", MODIFIED),
            ("OWNER", OWNER),
            ("GROUP", GROUP),
            ("INODE", INODE),
            ("CHANGED", CHANGED),
        ];
        for (name, number) in purposes.chain(questions) {
            assert!(source.contains(&format!("\n{name} := {number}\n")), "{name} is {number}");
        }
    }

    #[test]
    fn an_unknown_number_is_refused() {
        // SAFETY: the path ends with a zero.
        unsafe {
            assert!(pith_file_info(-1, c"/".as_ptr(), MODE) > 0);
            for unknown in [-1, CHANGED + 1] {
                assert_eq!(pith_file_info(-1, c"/".as_ptr(), unknown), -1);
            }
            assert_eq!(pith_file_open(-1, c"/".as_ptr(), FLAGS.len() as i64, 0), -1);
        }
    }

    #[test]
    fn pith_error_text_is_thread_safe_and_handles_unknown_codes() {
        let handles: Vec<_> = (0..4)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..200 {
                        let code = if i % 2 == 0 { libc::ENOENT as i64 } else { 99000 + t * 100 + i };
                        let p = pith_error_text(code);
                        assert!(!p.is_null());
                        // SAFETY: `p` is a valid owned Pith C-string returned by `pith_error_text`.
                        let text = unsafe { std::ffi::CStr::from_ptr(p) }.to_str().unwrap().to_owned();
                        if code == libc::ENOENT as i64 {
                            assert!(text.to_lowercase().contains("no such file"));
                        } else {
                            assert!(!text.is_empty());
                        }
                        // SAFETY: `p` is uniquely owned by this iteration.
                        unsafe { crate::pith_cstring_release(p) };
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn pith_file_lstat_reports_regular_and_symlink_without_following() {
        let dir = std::env::temp_dir().join(format!("pith-lstat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = dir.join("reg.txt");
        let link = dir.join("link.txt");
        std::fs::write(&reg, b"hi").unwrap();
        std::os::unix::fs::symlink(&reg, &link).unwrap();

        let reg_c = std::ffi::CString::new(reg.to_str().unwrap()).unwrap();
        let link_c = std::ffi::CString::new(link.to_str().unwrap()).unwrap();
        let mut reg_out = [0i64; 3];
        let mut link_out = [0i64; 3];
        // SAFETY: valid C strings and 3-element output arrays.
        unsafe {
            assert_eq!(pith_file_lstat(reg_c.as_ptr(), reg_out.as_mut_ptr()), 0);
            assert_eq!(pith_file_lstat(link_c.as_ptr(), link_out.as_mut_ptr()), 0);
        }
        assert_eq!((reg_out[0] as libc::mode_t) & libc::S_IFMT, libc::S_IFREG);
        assert_eq!((link_out[0] as libc::mode_t) & libc::S_IFMT, libc::S_IFLNK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pith_file_stat_and_inode_changed_match() {
        let dir = std::env::temp_dir().join(format!("pith-stat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = dir.join("reg.txt");
        let link = dir.join("link.txt");
        std::fs::write(&reg, b"hello").unwrap();
        std::os::unix::fs::symlink(&reg, &link).unwrap();

        let reg_c = std::ffi::CString::new(reg.to_str().unwrap()).unwrap();
        let link_c = std::ffi::CString::new(link.to_str().unwrap()).unwrap();
        let mut reg_out = [0i64; 6];
        let mut follow_out = [0i64; 6];
        let mut nofollow_out = [0i64; 6];
        let mut fd_out = [0i64; 6];
        // SAFETY: valid C strings, valid open fd, and 6-element output arrays.
        unsafe {
            assert_eq!(pith_file_stat(-1, reg_c.as_ptr(), 1, reg_out.as_mut_ptr()), 0);
            assert_eq!(pith_file_stat(-1, link_c.as_ptr(), 1, follow_out.as_mut_ptr()), 0);
            assert_eq!(pith_file_stat(-1, link_c.as_ptr(), 0, nofollow_out.as_mut_ptr()), 0);
            let fd = pith_file_open(-1, reg_c.as_ptr(), 0, 0);
            assert!(fd >= 0);
            assert_eq!(pith_file_stat(fd, std::ptr::null(), 1, fd_out.as_mut_ptr()), 0);
            assert_eq!(pith_file_info(fd, std::ptr::null(), INODE), fd_out[3]);
            assert_eq!(pith_file_info(fd, std::ptr::null(), CHANGED), fd_out[5]);
            libc::close(fd as libc::c_int);
        }
        assert_eq!(reg_out, follow_out);
        assert_eq!(reg_out, fd_out);
        assert_eq!(reg_out[1], 5);
        assert_eq!((reg_out[0] as libc::mode_t) & libc::S_IFMT, libc::S_IFREG);
        assert_eq!((nofollow_out[0] as libc::mode_t) & libc::S_IFMT, libc::S_IFLNK);
        assert!(reg_out[5] >= 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pith_file_stat_and_info_reject_truncated_and_negative_fds() {
        let mut out = [0i64; 6];
        // SAFETY: null path queries fd; `out` has 6 writable `i64`s.
        unsafe {
            for bad_fd in [-1i64, 1i64 << 32, (1i64 << 32) | 1] {
                assert_eq!(pith_file_stat(bad_fd, std::ptr::null(), 1, out.as_mut_ptr()), -1);
                assert_eq!(crate::fdio::errno(), libc::EBADF);
                assert_eq!(pith_file_info(bad_fd, std::ptr::null(), MODE), -1);
                assert_eq!(crate::fdio::errno(), libc::EBADF);
            }
        }
    }

    #[test]
    fn pith_file_open_append_nofollow_flags() {
        let dir = std::env::temp_dir().join(format!("pith-append-nf-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.txt");
        let missing = dir.join("missing.txt");
        let link = dir.join("link.txt");
        std::fs::write(&target, b"a").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let target_c = std::ffi::CString::new(target.to_str().unwrap()).unwrap();
        let missing_c = std::ffi::CString::new(missing.to_str().unwrap()).unwrap();
        let link_c = std::ffi::CString::new(link.to_str().unwrap()).unwrap();

        // SAFETY: valid C strings and fds closed before exit.
        unsafe {
            // APPEND_EXISTING_NO_LINK (10) refuses missing paths without creating them.
            assert_eq!(pith_file_open(-1, missing_c.as_ptr(), 10, 0o600), -1);
            assert!(!missing.exists());

            // Both APPEND_NO_LINK (9) and APPEND_EXISTING_NO_LINK (10) refuse symlinks.
            assert_eq!(pith_file_open(-1, link_c.as_ptr(), 9, 0o600), -1);
            assert_eq!(pith_file_open(-1, link_c.as_ptr(), 10, 0o600), -1);

            // APPEND_EXISTING_NO_LINK succeeds on an existing regular file.
            let fd = pith_file_open(-1, target_c.as_ptr(), 10, 0o600);
            assert!(fd >= 0);
            assert_eq!(libc::write(fd as libc::c_int, b"b".as_ptr().cast(), 1), 1);
            libc::close(fd as libc::c_int);

            // APPEND_NO_LINK creates a new non-symlink file.
            let fd2 = pith_file_open(-1, missing_c.as_ptr(), 9, 0o600);
            assert!(fd2 >= 0);
            assert_eq!(libc::write(fd2 as libc::c_int, b"c".as_ptr().cast(), 1), 1);
            libc::close(fd2 as libc::c_int);
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"ab");
        assert_eq!(std::fs::read(&missing).unwrap(), b"c");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pith_file_sync_flushes_files_dirs_and_rejects_bad_fds() {
        let dir = std::env::temp_dir().join(format!("pith-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("data.bin");
        std::fs::write(&file_path, b"payload").unwrap();

        let file_c = std::ffi::CString::new(file_path.to_str().unwrap()).unwrap();
        let dir_c = std::ffi::CString::new(dir.to_str().unwrap()).unwrap();

        // SAFETY: valid C strings and open fds closed before returning.
        unsafe {
            let fd = pith_file_open(-1, file_c.as_ptr(), 8, 0o600);
            assert!(fd >= 0);
            assert_eq!(pith_file_sync(fd, 0), 0);
            assert_eq!(pith_file_sync(fd, 1), 0);
            libc::close(fd as libc::c_int);

            // Closed fd fails with EBADF.
            assert_eq!(pith_file_sync(fd, 0), -1);
            assert_eq!(crate::fdio::errno(), libc::EBADF);

            // Directory descriptor syncs cleanly.
            let dir_fd = pith_file_open(-1, dir_c.as_ptr(), 7, 0);
            assert!(dir_fd >= 0);
            assert_eq!(pith_file_sync(dir_fd, 0), 0);
            libc::close(dir_fd as libc::c_int);

            // Negative and out-of-range fds fail with EBADF without truncation.
            assert_eq!(pith_file_sync(-1, 0), -1);
            assert_eq!(crate::fdio::errno(), libc::EBADF);
            assert_eq!(pith_file_sync((1i64 << 32) | 1, 0), -1);
            assert_eq!(crate::fdio::errno(), libc::EBADF);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pith_file_open_read_write_preserves_existing_content() {
        let dir = std::env::temp_dir().join(format!("pith-rw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("rw.bin");
        let file_c = std::ffi::CString::new(file_path.to_str().unwrap()).unwrap();

        // SAFETY: valid C string, valid fd, and valid stack buffers.
        unsafe {
            let fd = pith_file_open(-1, file_c.as_ptr(), 8, 0o600);
            assert!(fd >= 0);
            let msg = b"abcdef";
            assert_eq!(libc::pwrite(fd as libc::c_int, msg.as_ptr().cast(), msg.len(), 0), 6);
            libc::close(fd as libc::c_int);

            // Re-opening with READ_WRITE must not truncate existing bytes.
            let fd2 = pith_file_open(-1, file_c.as_ptr(), 8, 0o600);
            assert!(fd2 >= 0);
            let mut buf = [0u8; 6];
            assert_eq!(libc::pread(fd2 as libc::c_int, buf.as_mut_ptr().cast(), buf.len(), 0), 6);
            assert_eq!(&buf, b"abcdef");
            libc::close(fd2 as libc::c_int);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pith_cpu_count_is_positive() {
        let count = pith_cpu_count();
        assert!(count >= 1);
        assert_eq!(count, pith_cpu_count());
    }
}
