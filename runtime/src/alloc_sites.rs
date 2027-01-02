//! Where a program allocates. `PITH_ALLOC_SITES=<n>` records, for one heap
//! allocation in every n (`1` records all of them), the compiled function that
//! asked for it, and prints the busiest functions by kind at exit. A struct
//! allocation's kind carries its field count, since an optional shell (two
//! fields) and a result box (three) are the wrappers worth finding. Each
//! sample walks the stack with `std::backtrace`, which costs microseconds, so
//! a large n keeps a long run usable. Build the program with
//! `PITH_KEEP_SYMBOLS=1`, or every site prints as unknown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static PERIOD: AtomicU64 = AtomicU64::new(1);
static TICK: AtomicU64 = AtomicU64::new(0);
static SITES: Mutex<Option<HashMap<(&'static str, String), u64>>> = Mutex::new(None);

pub const STRUCT_KINDS: [&str; 17] = [
    "struct/0", "struct/1", "struct/2", "struct/3", "struct/4", "struct/5", "struct/6",
    "struct/7", "struct/8", "struct/9", "struct/10", "struct/11", "struct/12", "struct/13",
    "struct/14", "struct/15", "struct/16+",
];

/// Read `PITH_ALLOC_SITES` and arm the census. Runs once before main, while
/// the switches settle; returns whether the census is on.
pub(crate) fn start() -> bool {
    let period = std::env::var("PITH_ALLOC_SITES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if period == 0 {
        return false;
    }
    PERIOD.store(period, Ordering::Relaxed);
    // SAFETY: `report` is a valid `extern "C" fn()` registered once at startup.
    unsafe {
        libc::atexit(report);
    }
    true
}

/// Note one allocation of `kind`.
#[inline(always)]
pub fn record(kind: &'static str) {
    if crate::switches::any(crate::switches::ALLOC_SITES) {
        record_slow(kind);
    }
}

#[cold]
#[inline(never)]
fn record_slow(kind: &'static str) {
    let period = PERIOD.load(Ordering::Relaxed);
    if TICK.fetch_add(1, Ordering::Relaxed) % period != 0 {
        return;
    }
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let site = first_compiled_frame(&trace);
    let mut sites = crate::sync::lock(&SITES);
    *sites.get_or_insert_with(HashMap::new).entry((kind, site)).or_insert(0) += period;
}

/// The first frame that belongs to compiled pith code: the runtime's own
/// frames are Rust paths (`a::b`, `<T as U>`), its entry points are named
/// `pith_*`, and the rest of the stack below main is libc and std.
fn first_compiled_frame(trace: &str) -> String {
    for line in trace.lines() {
        let line = line.trim();
        let Some((index, name)) = line.split_once(": ") else {
            continue;
        };
        if index.parse::<u32>().is_err() {
            continue;
        }
        let name = name.trim();
        let skip = name.contains("::")
            || name.starts_with('<')
            || name.starts_with("pith_")
            || name.starts_with("__rust")
            || name.starts_with("__libc")
            || name.starts_with("_start")
            || name == "<unknown>";
        if !skip {
            return name.to_string();
        }
    }
    "<unknown>".to_string()
}

extern "C" fn report() {
    let rows = snapshot_rows();
    if rows.is_empty() {
        return;
    }
    let text = format_snapshot(rows, PERIOD.load(Ordering::Relaxed), 40);
    eprintln!("{text}");
}

const ALLOC_SITES_REPORT_MIN: i64 = 1;
const ALLOC_SITES_REPORT_MAX: i64 = 200;

/// Whether `PITH_ALLOC_SITES` armed allocation-site sampling at startup.
#[inline(always)]
pub fn alloc_sites_enabled() -> bool {
    crate::switches::any(crate::switches::ALLOC_SITES)
}

/// Copy recorded `(kind, site, count)` entries out of `SITES` so sorting,
/// formatting, and Pith string allocation never run while holding the mutex.
fn snapshot_rows() -> Vec<(&'static str, String, u64)> {
    let sites = crate::sync::lock(&SITES);
    let Some(sites) = sites.as_ref() else {
        return Vec::new();
    };
    sites
        .iter()
        .map(|(&(kind, ref site), &count)| (kind, site.clone(), count))
        .collect()
}

fn format_snapshot(mut rows: Vec<(&'static str, String, u64)>, period: u64, limit: usize) -> String {
    use std::fmt::Write;
    rows.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.cmp(b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    let total = rows
        .iter()
        .map(|(_, _, count)| *count)
        .fold(0u64, u64::saturating_add);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "pith allocation sites (about {total} allocations, one in {period} sampled)"
    );
    for (kind, site, count) in rows.into_iter().take(limit) {
        let _ = writeln!(out, "  {count:>12}  {kind:<11} {site}");
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Return a multiline snapshot of the top sampled allocation sites as an owned
/// Pith string, or an empty Pith string when `PITH_ALLOC_SITES` is off or no
/// sites have been recorded. `limit` is clamped to `1..=200`.
#[no_mangle]
pub unsafe extern "C" fn pith_alloc_sites_snapshot_text(limit: i64) -> *mut i8 {
    if !alloc_sites_enabled() {
        return crate::pith_cstring_empty();
    }
    let rows = snapshot_rows();
    if rows.is_empty() {
        return crate::pith_cstring_empty();
    }
    let limit = limit.clamp(ALLOC_SITES_REPORT_MIN, ALLOC_SITES_REPORT_MAX) as usize;
    let text = format_snapshot(rows, PERIOD.load(Ordering::Relaxed), limit);
    crate::pith_copy_bytes_to_cstring(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AllocSitesRestore {
        switches: u8,
        period: u64,
        sites: Option<HashMap<(&'static str, String), u64>>,
    }

    impl Drop for AllocSitesRestore {
        fn drop(&mut self) {
            crate::switches::PITH_RUNTIME_SWITCHES.store(self.switches, Ordering::Relaxed);
            PERIOD.store(self.period, Ordering::Relaxed);
            *crate::sync::lock(&SITES) = self.sites.take();
        }
    }

    unsafe fn read_and_release_pith_string(ptr: *mut i8) -> String {
        assert!(!ptr.is_null());
        // SAFETY: `ptr` is a NUL-terminated Pith C-string returned by the runtime.
        let s = unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_str()
            .unwrap()
            .to_owned();
        // SAFETY: Caller owns the single reference to `ptr`.
        unsafe { crate::pith_cstring_release(ptr) };
        s
    }

    #[test]
    fn format_snapshot_sorts_descending_and_applies_limit() {
        let rows = vec![
            ("string", "alpha".to_string(), 10),
            ("struct/2", "beta".to_string(), 50),
            ("list", "gamma".to_string(), 50),
            ("bytes", "delta".to_string(), 5),
        ];
        let text = format_snapshot(rows, 10, 2);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            "pith allocation sites (about 115 allocations, one in 10 sampled)"
        );
        // Tie on count 50 breaks alphabetically by kind: "list" < "struct/2".
        assert!(lines[1].contains("50") && lines[1].contains("list") && lines[1].contains("gamma"));
        assert!(
            lines[2].contains("50") && lines[2].contains("struct/2") && lines[2].contains("beta")
        );
    }

    #[test]
    fn snapshot_text_returns_empty_when_disabled_or_unpopulated() {
        let _lock = crate::sync::lock(&crate::cycle::CYCLE_TEST_LOCK);
        let saved_switches = crate::switches::PITH_RUNTIME_SWITCHES.load(Ordering::Relaxed);
        let saved_period = PERIOD.load(Ordering::Relaxed);
        let saved_sites = crate::sync::lock(&SITES).take();
        let _restore = AllocSitesRestore {
            switches: saved_switches,
            period: saved_period,
            sites: saved_sites,
        };

        crate::switches::PITH_RUNTIME_SWITCHES.store(
            saved_switches & !crate::switches::ALLOC_SITES,
            Ordering::Relaxed,
        );
        // SAFETY: Reading and releasing the returned Pith string.
        let disabled = unsafe { read_and_release_pith_string(pith_alloc_sites_snapshot_text(20)) };
        assert_eq!(disabled, "");

        crate::switches::PITH_RUNTIME_SWITCHES.store(
            saved_switches | crate::switches::ALLOC_SITES,
            Ordering::Relaxed,
        );
        // SAFETY: Reading and releasing the returned Pith string when no sites exist.
        let empty = unsafe { read_and_release_pith_string(pith_alloc_sites_snapshot_text(20)) };
        assert_eq!(empty, "");
    }

    #[test]
    fn snapshot_text_clamps_limit_and_avoids_reentrant_lock_deadlock() {
        let _lock = crate::sync::lock(&crate::cycle::CYCLE_TEST_LOCK);
        let saved_switches = crate::switches::PITH_RUNTIME_SWITCHES.load(Ordering::Relaxed);
        let saved_period = PERIOD.load(Ordering::Relaxed);
        let saved_sites = crate::sync::lock(&SITES).take();
        let _restore = AllocSitesRestore {
            switches: saved_switches,
            period: saved_period,
            sites: saved_sites,
        };

        // Arm ALLOC_SITES with PERIOD=1 so allocating the returned Pith string
        // exercises `alloc_sites::record("string")` after `SITES` is dropped.
        PERIOD.store(1, Ordering::Relaxed);
        let mut map = HashMap::new();
        for i in 0..210u64 {
            map.insert(("struct/2", format!("fn_{i:03}")), i + 1);
        }
        *crate::sync::lock(&SITES) = Some(map);
        crate::switches::PITH_RUNTIME_SWITCHES.store(
            saved_switches | crate::switches::ALLOC_SITES,
            Ordering::Relaxed,
        );

        // SAFETY: Valid C ABI calls returning owned Pith C-strings.
        let clamped_low =
            unsafe { read_and_release_pith_string(pith_alloc_sites_snapshot_text(0)) };
        let low_lines: Vec<&str> = clamped_low.lines().collect();
        assert_eq!(low_lines.len(), 2); // header + 1 clamped entry
        assert!(low_lines[1].contains("fn_209"));

        // SAFETY: Valid C ABI calls returning owned Pith C-strings.
        let clamped_high =
            unsafe { read_and_release_pith_string(pith_alloc_sites_snapshot_text(500)) };
        let high_lines: Vec<&str> = clamped_high.lines().collect();
        assert_eq!(high_lines.len(), 201); // header + 200 clamped entries
        assert!(high_lines[1].contains("fn_209"));
    }
}
