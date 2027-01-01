//! process-level builtins: exit, sleep, clocks, the arguments, where the
//! environment is, and float formatting.

use std::sync::OnceLock;
use std::time::Instant;

/// Process-start reference point for the monotonic clock.
///
/// `Instant` is guaranteed monotonic (never runs backwards), so measuring
/// against a fixed start gives us a stable nanosecond timeline for the life
/// of the process.
static MONO_START: OnceLock<Instant> = OnceLock::new();

/// Exit the program with given status code
#[no_mangle]
pub extern "C" fn pith_exit(code: i64) {
    // panic-guard: this is pith's own exit builtin, not a trap.
    std::process::exit(code as i32);
}

/// Sleep for given number of milliseconds.
///
/// from inside a green task this parks the *task* on the reactor's timer heap
/// and gives the worker back: a sleeping task must not stall every other task
/// queued on its worker.
/// `current_task()` is `None` on the main thread, on any plain OS thread, and
/// on the whole os-thread backend, and there blocking the thread is exactly
/// right. on non-linux there is no reactor and `netpoll`'s fallback blocks the
/// worker, consistent with how socket waits degrade there.
#[no_mangle]
pub extern "C" fn pith_sleep(ms: i64) {
    // a negative duration is not a very long one: `ms as u64` turns -5 into
    // about 584 million years, which is indistinguishable from a hang. clamp
    // first, so both paths below see a duration that means what it says.
    let ms = ms.max(0);
    if let Some(task) = crate::concurrency::green::current_task() {
        crate::netpoll::sleep_task(ms, task);
        return;
    }
    // the blocking arm sits in the kernel for the whole duration touching no
    // heap handle, so it is a native window for the cycle collector; the
    // bracket's exit re-checks the stop request before pith code resumes.
    let _native = crate::cycle::native_bracket();
    std::thread::sleep(std::time::Duration::from_millis(ms as u64));
}

/// Get current time in milliseconds since epoch
#[no_mangle]
pub extern "C" fn pith_time() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Get a monotonic timestamp in nanoseconds.
///
/// Unlike `pith_time`, this is not wall-clock time: it only ever increases and
/// is unaffected by clock adjustments, so it is safe for measuring durations.
/// The value is relative to a fixed process-start point, not any epoch.
#[no_mangle]
pub extern "C" fn pith_time_nanos() -> i64 {
    let start = MONO_START.get_or_init(Instant::now);
    start.elapsed().as_nanos() as i64
}

/// The variables that this process was started with, as C has them: the address of each
/// entry `NAME=value`, and null after the last. Nothing in the runtime changes them, see
/// `std.runtime.environment`.
#[no_mangle]
pub extern "C" fn pith_environment() -> *const *const libc::c_char {
    #[cfg(target_vendor = "apple")]
    // SAFETY: `_NSGetEnviron` returns the address of the process's `environ`.
    unsafe {
        *libc::_NSGetEnviron() as *const *const libc::c_char
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        extern "C" {
            static environ: *const *const libc::c_char;
        }
        // SAFETY: C sets `environ` before `main`, and nothing here writes to it.
        unsafe { environ }
    }
}

/// Maximum decimal precision accepted by `pith_fmt_float`.
const MAX_FLOAT_PRECISION: i64 = 1024;

/// Format float with given precision
/// Returns C string. Caller must free.
#[no_mangle]
pub unsafe extern "C" fn pith_fmt_float(n: f64, precision: i64) -> *mut i8 {
    let precision = precision.clamp(0, MAX_FLOAT_PRECISION) as usize;
    let s = format!("{:.1$}", n, precision);
    crate::pith_copy_bytes_to_cstring(s.as_bytes())
}

/// Get command-line arguments as a Pith list of C string pointers.
#[no_mangle]
pub unsafe extern "C" fn pith_args() -> crate::collections::list::PithList {
    use crate::collections::list::{new_list, pith_list_push_value, ListTypeTag};
    use std::env;

    let list = new_list(ListTypeTag::String);

    for arg in env::args_os() {
        let lossy = arg.to_string_lossy();
        let arg_ptr = crate::pith_copy_bytes_to_cstring(lossy.as_bytes());
        // SAFETY: `list` is freshly allocated and `arg_ptr` is a valid heap cstring.
        unsafe {
            pith_list_push_value(list, arg_ptr as i64);
            crate::pith_cstring_release(arg_ptr as *const i8);
        }
    }

    list
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_statm(statm: &str, page_size: i64) -> Option<(i64, i64)> {
    if page_size <= 0 {
        return None;
    }
    let page_size = page_size as u64;
    let mut fields = statm.split_whitespace();
    let virt_pages: u64 = fields.next()?.parse().ok()?;
    let rss_pages: u64 = fields.next()?.parse().ok()?;
    let virt = virt_pages.saturating_mul(page_size).min(i64::MAX as u64) as i64;
    let rss = rss_pages.saturating_mul(page_size).min(i64::MAX as u64) as i64;
    Some((rss, virt))
}

#[cfg(target_os = "linux")]
fn process_memory_bytes() -> Option<(i64, i64)> {
    // SAFETY: `_SC_PAGESIZE` is a valid `sysconf` name and takes no pointers.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_linux_statm(&statm, page_size)
}

#[cfg(target_os = "macos")]
fn process_memory_bytes() -> Option<(i64, i64)> {
    const KERN_SUCCESS: libc::c_int = 0;
    const MACH_TASK_BASIC_INFO: u32 = 20;

    #[repr(C)]
    #[allow(dead_code)]
    struct MachTimeValue {
        seconds: i32,
        microseconds: i32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct MachTaskBasicInfo {
        virtual_size: u64,
        resident_size: u64,
        resident_size_max: u64,
        user_time: MachTimeValue,
        system_time: MachTimeValue,
        policy: i32,
        suspend_count: i32,
    }

    extern "C" {
        static mach_task_self_: u32;
        fn task_info(
            target_task: u32,
            flavor: u32,
            task_info_out: *mut i32,
            task_info_out_cnt: *mut u32,
        ) -> libc::c_int;
    }

    // SAFETY: `MachTaskBasicInfo` contains only plain integers; zeroing is valid.
    let mut info: MachTaskBasicInfo = unsafe { std::mem::zeroed() };
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<u32>()) as u32;
    // SAFETY: `mach_task_self_` is initialized by libSystem before `main`, and `info`
    // has `count` 32-bit words of writable storage for `MACH_TASK_BASIC_INFO`.
    let status = unsafe {
        task_info(
            mach_task_self_,
            MACH_TASK_BASIC_INFO,
            (&raw mut info).cast::<i32>(),
            &raw mut count,
        )
    };
    if status != KERN_SUCCESS {
        return None;
    }
    let rss = info.resident_size.min(i64::MAX as u64) as i64;
    let virt = info.virtual_size.min(i64::MAX as u64) as i64;
    Some((rss, virt))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_memory_bytes() -> Option<(i64, i64)> {
    None
}

/// Snapshot current process resident set size (RSS) and virtual memory size
/// in bytes in a single OS query, writing them to `out_rss` and `out_virt`.
/// Returns 0 on success, or -1 if either output pointer is null or the metrics
/// are unavailable.
///
/// # Safety
/// When non-null, `out_rss` and `out_virt` must each point to a writable `i64`.
#[no_mangle]
pub unsafe extern "C" fn pith_process_memory_stats(
    out_rss: *mut i64,
    out_virt: *mut i64,
) -> i64 {
    if out_rss.is_null() || out_virt.is_null() {
        return -1;
    }
    let Some((rss, virt)) = process_memory_bytes() else {
        // SAFETY: Both pointers are non-null and caller guarantees writable `i64`s.
        unsafe {
            std::ptr::write_unaligned(out_rss, 0);
            std::ptr::write_unaligned(out_virt, 0);
        }
        return -1;
    };
    // SAFETY: Both pointers are non-null and caller guarantees writable `i64`s.
    unsafe {
        std::ptr::write_unaligned(out_rss, rss);
        std::ptr::write_unaligned(out_virt, virt);
    }
    0
}

/// Return the path to the currently running executable as an owned Pith string,
/// or an empty string if unavailable or non-UTF-8.
#[no_mangle]
pub extern "C" fn pith_process_exe_path() -> *mut i8 {
    let path = std::env::current_exe()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_default();
    crate::pith_copy_bytes_to_cstring(path.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_linux_statm_handles_valid_malformed_and_overflow_inputs() {
        assert_eq!(parse_linux_statm("100 25 10 1 0 15 0\n", 4096), Some((102_400, 409_600)));
        assert_eq!(parse_linux_statm("", 4096), None);
        assert_eq!(parse_linux_statm("100", 4096), None);
        assert_eq!(parse_linux_statm("abc 25", 4096), None);
        assert_eq!(parse_linux_statm("100 25", 0), None);
        assert_eq!(parse_linux_statm("100 25", -4096), None);
        assert_eq!(
            parse_linux_statm("18446744073709551615 18446744073709551615", 4096),
            Some((i64::MAX, i64::MAX))
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_memory_stats_report_positive_rss_and_virt() {
        let mut rss = -1i64;
        let mut virt = -1i64;
        // SAFETY: `rss` and `virt` are valid writable stack locals.
        unsafe {
            assert_eq!(pith_process_memory_stats(&mut rss, &mut virt), 0);
            assert_eq!(pith_process_memory_stats(std::ptr::null_mut(), &mut virt), -1);
            assert_eq!(pith_process_memory_stats(&mut rss, std::ptr::null_mut()), -1);
            assert_eq!(
                pith_process_memory_stats(std::ptr::null_mut(), std::ptr::null_mut()),
                -1
            );
        }
        assert!(rss > 0, "expected positive rss, got {rss}");
        assert!(virt >= rss, "expected virt ({virt}) >= rss ({rss})");
    }

    #[test]
    fn process_exe_path_returns_existing_executable() {
        let ptr = pith_process_exe_path();
        assert!(!ptr.is_null());
        // SAFETY: `ptr` is an owned Pith C-string returned by `pith_process_exe_path`.
        let path = unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_str()
            .unwrap()
            .to_owned();
        // SAFETY: `ptr` is uniquely owned here.
        unsafe { crate::pith_cstring_release(ptr) };
        assert!(!path.is_empty());
        assert!(std::path::Path::new(&path).exists());
    }
}
