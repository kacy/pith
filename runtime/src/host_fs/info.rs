//! What Pith code can't know about files on its own, for `std.runtime.fd`: the numbers of
//! `open`'s flags and the layout of `stat`'s struct are different on every system.

use super::directory::start_of;
use std::ffi::c_char;

/// Why a file is opened, with the name that `std.runtime.fd` has for the place in this list.
const FLAGS: [(&str, libc::c_int); 7] = [
    ("READ", libc::O_RDONLY),
    ("READ_NOW", libc::O_RDONLY | libc::O_NONBLOCK),
    ("WRITE", libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC),
    ("APPEND", libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND),
    ("CREATE", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW),
    ("READ_NO_LINK", libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW),
    ("WRITE_NO_LINK", libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW),
];

/// What `pith_file_info` can look up: the mode of a file, ...
const MODE: i64 = 0;
/// ... its size, ...
const SIZE: i64 = 1;
/// ... when it last changed, in nanoseconds since the start of 1970, ...
const MODIFIED: i64 = 2;
/// ... its owner, and its group.
const OWNER: i64 = 3;
const GROUP: i64 = 4;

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

/// Look up one thing about an open file, or about the one that `path` leads to when it
/// isn't null. Returns -1 with the reason in errno.
///
/// # Safety
/// `path` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_file_info(file: i64, path: *const c_char, what: i64) -> i64 {
    let mut found = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: Caller guarantees `path`, and `found` has room for what C writes.
    let status = unsafe {
        if path.is_null() {
            libc::fstat(file as libc::c_int, found.as_mut_ptr())
        } else {
            libc::stat(path, found.as_mut_ptr())
        }
    };
    if status != 0 {
        return -1;
    }
    // SAFETY: C filled it in, and zeroes are valid for the rest.
    let found = unsafe { found.assume_init() };
    match what {
        MODE => found.st_mode.into(),
        // macos gives a pipe the size of what is in it at the moment
        SIZE if found.st_mode & libc::S_IFMT == libc::S_IFIFO => 0,
        SIZE => found.st_size,
        OWNER => found.st_uid.into(),
        GROUP => found.st_gid.into(),
        MODIFIED => (found.st_mtime as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(found.st_mtime_nsec as i64)
            .max(-1),
        _ => {
            crate::fdio::set_errno(libc::EINVAL);
            -1
        }
    }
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
        let questions = [("MODE", MODE), ("SIZE", SIZE), ("MODIFIED", MODIFIED), ("OWNER", OWNER), ("GROUP", GROUP)];
        for (name, number) in purposes.chain(questions) {
            assert!(source.contains(&format!("\n{name} := {number}\n")), "{name} is {number}");
        }
    }

    #[test]
    fn an_unknown_number_is_refused() {
        // SAFETY: the path ends with a zero.
        unsafe {
            assert!(pith_file_info(-1, c"/".as_ptr(), MODE) > 0);
            for unknown in [-1, GROUP + 1] {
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
}
