//! What Pith code can't know about files on its own, for `std.runtime.fd`: the numbers of
//! `open`'s flags and the layout of `stat`'s struct are different on every system.

use super::directory::start_of;
use std::ffi::c_char;

/// Why a file is opened, as `std.runtime.fd` numbers it.
const FLAGS: [libc::c_int; 6] = [
    libc::O_RDONLY,
    libc::O_RDONLY | libc::O_NONBLOCK,
    libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
    libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
    libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW,
];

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
    let Some(flags) = usize::try_from(purpose).ok().and_then(|at| FLAGS.get(at)) else {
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
/// isn't null: 0 for its mode, 1 for its size, 2 for when it last changed, in nanoseconds
/// since the start of 1970, 3 for its owner, and 4 for its group. Returns -1 with the reason
/// in errno.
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
        0 => found.st_mode.into(),
        // macos gives a pipe the size of what is in it at the moment
        1 if found.st_mode & libc::S_IFMT == libc::S_IFIFO => 0,
        1 => found.st_size,
        3 => found.st_uid.into(),
        4 => found.st_gid.into(),
        _ => (found.st_mtime as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(found.st_mtime_nsec as i64)
            .max(-1),
    }
}
