//! Refcounted 16-byte-header C strings: layout, allocation, retain/release,
//! and leak-scan/watch diagnostics. Concatenation, comparison, and scalar
//! formatters live in `cstring_ops.rs`.

use super::{count_release, count_retain, pith_alloc, pith_layout};
use crate::switches::CSTRING_HOOKS;
use std::alloc::Layout;
use std::sync::atomic::{AtomicU32, Ordering};

pub(crate) fn pith_strdup_string(text: &str) -> *mut i8 {
    // the length is already known, so allocate the headered cstring directly.
    // routing through pith_strdup would probe 16 bytes in front of the rust
    // string's buffer looking for a header no rust allocation has: a read of
    // memory this process does not own whenever the buffer starts its heap
    // block. pith_alloc_cstring writes the nul terminator itself.
    pith_copy_bytes_to_cstring(text.as_bytes())
}

// --- refcounted c strings ---
//
// generated code passes strings around as bare `*const i8`, so ownership
// has to live behind the pointer. every heap cstring carries a 16-byte
// header in front of its data:
//
//   [magic: u32][refcount: u32, atomic][data_len: u64][bytes...][NUL]
//
// static literals (strref data baked into the binary) have no header. the
// magic + alignment check below turns retain/release into no-ops for them,
// so the compiler can emit retain/release for every string register without
// caring where the string came from.

pub const CSTRING_MAGIC: u32 = 0x50435352; // "PCSR"
/// The magic of the header the compiler writes in front of a string literal:
/// [magic: u32][0: u32][data_len: u64], laid out like a heap header so the
/// length sits at the same offset. A literal is never freed or counted, so it
/// carries a magic `cstring_base` rejects, and only `cstring_header_len`
/// accepts it. It differs from the heap magic in the low bit alone, which
/// lets the codegen test for either with one compare.
pub const CSTRING_STATIC_MAGIC: u32 = CSTRING_MAGIC | 1;
pub const CSTRING_HEADER_SIZE: usize = 16;
pub const CSTRING_ALIGN: usize = 8;
/// Byte offset of `data_len` (`u64`) from the returned string data pointer.
pub const CSTRING_LEN_OFFSET: i32 = -8;
/// Byte offset of `magic` (`u32`) from the returned string data pointer.
pub const CSTRING_MAGIC_OFFSET: i32 = -16;

/// A one-byte (or empty) string laid out like a compiled literal: the header
/// `CSTRING_STATIC_MAGIC` marks, then the bytes and NUL.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(super) struct StaticChar {
    pub(super) magic: u32,
    pub(super) zero: u32,
    pub(super) len: u64,
    pub(super) bytes: [u8; 8],
}

/// One shared empty string, laid out like a compiled literal so that every
/// header probe finds the literal magic and leaves it alone. Without a header
/// the probe read the 16 bytes in front of it, which belong to whatever static
/// the linker put there: harmless only while those bytes did not happen to
/// spell a heap magic, at which point a retain would have written into rodata.
pub(super) static CSTRING_EMPTY: StaticChar = StaticChar {
    magic: CSTRING_STATIC_MAGIC,
    zero: 0,
    len: 0,
    bytes: [0; 8],
};

/// The allocation size for a string of `data_len` bytes: the header, the
/// data and its NUL, rounded up to a size class. The size is a function of
/// the length alone, so a free recomputes it from the header, and an append
/// that stays inside the class writes in place (`pith_cstring_append_many`).
/// Up to 136 bytes the classes are 16k + 8, the usable sizes of glibc's
/// smallest chunks, so a short string wastes nothing the allocator would not
/// already round away. Past that there are four classes per power of two,
/// which wastes at most a quarter and keeps repeated appends amortized.
pub(super) fn cstring_alloc_size_checked(data_len: usize) -> Option<usize> {
    let total = CSTRING_HEADER_SIZE.checked_add(data_len)?.checked_add(1)?;
    let size = if total <= 136 {
        (total + 7) / 16 * 16 + 8
    } else {
        let top = usize::BITS - 1 - (total - 1).leading_zeros();
        let step = 1usize << (top - 2);
        total.checked_next_multiple_of(step)?
    };
    if size > (isize::MAX as usize) - (CSTRING_ALIGN - 1) {
        return None;
    }
    Some(size)
}

pub(crate) fn cstring_len_valid(data_len: usize) -> bool {
    cstring_alloc_size_checked(data_len).is_some()
}

pub(super) fn cstring_alloc_size(data_len: usize) -> usize {
    match cstring_alloc_size_checked(data_len) {
        Some(size) => size,
        None => runtime_fatal!("invalid allocation layout"),
    }
}

pub(super) fn cstring_layout(data_len: usize) -> Layout {
    pith_layout(cstring_alloc_size(data_len), CSTRING_ALIGN)
}

/// The length a heap cstring's header records.
#[inline(always)]
pub(super) unsafe fn cstring_data_len(base: *const u8) -> usize {
    // SAFETY: Caller guarantees `base` points to a valid 16-byte cstring header.
    unsafe { (base.add(8) as *const u64).read() as usize }
}

/// Borrow a heap cstring's atomic refcount for the duration of `f`.
///
/// # Safety
/// `base` must point to a live 16-byte heap cstring header that outlives `f`.
#[inline(always)]
pub(super) unsafe fn with_cstring_refcount<R>(base: *mut u8, f: impl FnOnce(&AtomicU32) -> R) -> R {
    // SAFETY: Caller guarantees `base` is an 8-aligned valid cstring header,
    // so `base + 4` is a 4-aligned `AtomicU32` refcount slot.
    let rc = unsafe { &*(base.add(4) as *const AtomicU32) };
    f(rc)
}

/// Borrow a bounded prefix of a heap cstring's bytes for diagnostic logging.
///
/// # Safety
/// `base` must be the live header corresponding to `s`.
#[inline(always)]
unsafe fn with_cstring_preview<R>(
    base: *const u8,
    s: *const i8,
    max_len: usize,
    f: impl FnOnce(&[u8]) -> R,
) -> R {
    // SAFETY: Caller guarantees `base` is the valid header for `s`.
    let data_len = unsafe { cstring_data_len(base) };
    // SAFETY: `s` has `data_len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(s as *const u8, data_len.min(max_len)) };
    f(bytes)
}

pub(super) fn preview_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[inline(always)]
fn acquire_last_u32(rc: &AtomicU32) {
    let _ = rc;
    acquire_last_count!(rc);
}

/// Debug: under PITH_CSTRING_NOFREE + PITH_LEAK_SCAN, every allocation is
/// remembered and the exit hook prints the ones whose count never reached
/// zero, which is the definitive leak list.
pub(super) fn leak_scan_registry() -> Option<&'static std::sync::Mutex<Vec<usize>>> {
    static REG: std::sync::OnceLock<Option<std::sync::Mutex<Vec<usize>>>> = std::sync::OnceLock::new();
    REG.get_or_init(|| {
        if std::env::var("PITH_LEAK_SCAN").is_ok() {
            Some(std::sync::Mutex::new(Vec::new()))
        } else {
            None
        }
    })
    .as_ref()
}

pub fn report_leaked_cstrings() {
    let Some(reg) = leak_scan_registry() else {
        return;
    };
    let ptrs = crate::sync::lock(&reg);
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for &p in ptrs.iter() {
        let s = p as *const i8;
        // SAFETY: `p` came from `alloc_cstring` under `PITH_CSTRING_NOFREE` + `PITH_LEAK_SCAN`.
        let Some(base) = (unsafe { cstring_base(s) }) else {
            continue;
        };
        // SAFETY: `base` was just validated and is never freed under leak scan.
        let rc = unsafe { with_cstring_refcount(base, |r| r.load(Ordering::Relaxed)) };
        if rc == 0 {
            continue;
        }
        // SAFETY: `base` is the validated header for `s`.
        let content = unsafe { with_cstring_preview(base, s, 40, preview_lossy) };
        *counts.entry(format!("rc={} {:?}", rc, content)).or_insert(0) += 1;
    }
    let mut rows: Vec<(usize, String)> = counts.into_iter().map(|(k, v)| (v, k)).collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    eprintln!("leaked cstrings ({} rows):", rows.len());
    for (n, k) in rows.iter().take(40) {
        eprintln!("  {} x {}", n, k);
    }
}

/// Allocate a heap cstring with `data_len` data bytes, refcount 1, and the
/// trailing NUL already written. The caller fills bytes 0..data_len.
pub(crate) unsafe fn pith_alloc_cstring(data_len: usize) -> *mut i8 {
    alloc_cstring_raw(data_len)
}

/// Fallible heap cstring allocator: allocates a headered cstring for `data_len`
/// bytes (refcount 1, trailing NUL written), returning `None` instead of
/// aborting the process if `data_len` overflows size-class/layout bounds or if
/// the system allocator rejects the request (OOM).
pub(crate) unsafe fn try_alloc_cstring(data_len: usize) -> Option<*mut i8> {
    if crate::switches::any(CSTRING_HOOKS) {
        return try_alloc_cstring_hooked(data_len);
    }
    try_alloc_cstring_impl::<false>(data_len)
}

#[cold]
#[inline(never)]
fn try_alloc_cstring_hooked(data_len: usize) -> Option<*mut i8> {
    try_alloc_cstring_impl::<true>(data_len)
}

#[inline(always)]
fn try_alloc_cstring_impl<const HOOKED: bool>(data_len: usize) -> Option<*mut i8> {
    let size = cstring_alloc_size_checked(data_len)?;
    let layout = Layout::from_size_align(size, CSTRING_ALIGN).ok()?;
    // SAFETY: `size >= CSTRING_HEADER_SIZE + 1 > 0` (at least 24), so `layout` has non-zero size.
    let base = unsafe {
        let pooled = super::pool::cstring_pool_take(size);
        if !pooled.is_null() {
            pooled
        } else {
            let ptr = std::alloc::alloc(layout);
            if ptr.is_null() {
                return None;
            }
            ptr
        }
    };
    if HOOKED {
        crate::alloc_sites::record("string");
        crate::perf_count(&crate::PERF_CSTRING_ALLOCS, 1);
    }
    // SAFETY: `base` points to an 8-aligned writable block of `size >= CSTRING_HEADER_SIZE + data_len + 1`
    // bytes; initialize header and trailing NUL.
    let data = unsafe {
        (base as *mut u32).write(CSTRING_MAGIC);
        (base.add(4) as *mut u32).write(1);
        (base.add(8) as *mut u64).write(data_len as u64);
        let data = base.add(CSTRING_HEADER_SIZE) as *mut i8;
        *data.add(data_len) = 0;
        data
    };
    if HOOKED {
        if let Some(reg) = leak_scan_registry() {
            crate::sync::lock(reg).push(data as usize);
        }
    }
    Some(data)
}

#[inline(always)]
pub(super) fn alloc_cstring_raw(data_len: usize) -> *mut i8 {
    if crate::switches::any(CSTRING_HOOKS) {
        return alloc_cstring_hooked(data_len);
    }
    alloc_cstring::<false>(data_len)
}

#[cold]
#[inline(never)]
fn alloc_cstring_hooked(data_len: usize) -> *mut i8 {
    alloc_cstring::<true>(data_len)
}

#[inline(always)]
fn alloc_cstring<const HOOKED: bool>(data_len: usize) -> *mut i8 {
    if HOOKED {
        crate::alloc_sites::record("string");
        crate::perf_count(&crate::PERF_CSTRING_ALLOCS, 1);
    }
    let size = cstring_alloc_size(data_len);
    // SAFETY: `base` points to an 8-aligned writable block of `size >= CSTRING_HEADER_SIZE + data_len + 1`
    // bytes from either the per-thread cstring pool or `pith_alloc`; initialize header and trailing NUL.
    let data = unsafe {
        let pooled = super::pool::cstring_pool_take(size);
        let base = if !pooled.is_null() {
            pooled
        } else {
            pith_alloc(super::pith_layout(size, CSTRING_ALIGN))
        };
        (base as *mut u32).write(CSTRING_MAGIC);
        (base.add(4) as *mut u32).write(1);
        (base.add(8) as *mut u64).write(data_len as u64);
        let data = base.add(CSTRING_HEADER_SIZE) as *mut i8;
        *data.add(data_len) = 0;
        data
    };
    if !HOOKED {
        return data;
    }
    if let Some(reg) = leak_scan_registry() {
        crate::sync::lock(&reg)
            .push(data as usize);
    }
    data
}

/// Find the header of a heap cstring, or None for null pointers, static
/// literals, and anything else that never came from pith_alloc_cstring.
/// Heap cstring data is always 8-aligned, which rejects most literals
/// before the header word is ever read; an aligned literal gets one read
/// of the 16 bytes in front of it (mapped binary data) and fails the magic
/// compare. Same practical-guard contract as the collection magic words.
pub(crate) unsafe fn cstring_base(s: *const i8) -> Option<*mut u8> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { cstring_base_for::<true>(s, crate::quarantine::Op::Use) }
}

/// `cstring_base`, naming what the caller does with the string in a
/// quarantine report. A count path that already knows quarantine is off
/// passes `REPORT = false` and skips the freed-magic test.
#[inline(always)]
unsafe fn cstring_base_for<const REPORT: bool>(s: *const i8, op: crate::quarantine::Op) -> Option<*mut u8> {
    let addr = s as usize;
    if addr < 4096 || addr % CSTRING_ALIGN != 0 {
        return None;
    }
    // volatile, because for a literal this reads memory outside the literal.
    // once the compiler can see the pointer (a runtime literal, inlined into
    // a caller), a plain read lets it assume the magic matched and write a
    // count into read-only data.
    // SAFETY: `addr >= CSTRING_HEADER_SIZE` and 8-aligned; probe the header magic.
    let (base, magic) = unsafe {
        let base = (s as *const u8).sub(CSTRING_HEADER_SIZE) as *mut u8;
        let magic = std::ptr::read_volatile(base as *const u32);
        (base, magic)
    };
    if magic != CSTRING_MAGIC {
        if REPORT {
            // SAFETY: `base` is only used as a lookup key in quarantine reporting.
            unsafe { crate::quarantine::miss(magic, base as *const u32, op) };
        }
        return None;
    }
    Some(base)
}

/// Bump the refcount of a heap cstring. No-op for literals and null.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_retain(s: *const i8) {
    if crate::switches::any(CSTRING_HOOKS) {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { cstring_retain_hooked(s) };
    }
    // SAFETY: `s` is validated by `cstring_base_for` before bumping its refcount.
    if let Some(base) = unsafe { cstring_base_for::<false>(s, crate::quarantine::Op::Retain) } {
        // SAFETY: `base` was just validated as a live heap cstring header.
        unsafe { with_cstring_refcount(base, count_retain) };
    }
}

#[cold]
#[inline(never)]
unsafe fn cstring_retain_hooked(s: *const i8) {
    // SAFETY: Preconditions forwarded from caller.
    if let Some(base) = unsafe { cstring_base_for::<true>(s, crate::quarantine::Op::Retain) } {
        crate::perf_count(&crate::PERF_CSTRING_RETAINS, 1);
        // SAFETY: `base` was just validated as a live heap cstring header.
        let prev = unsafe { with_cstring_refcount(base, count_retain) };
        // SAFETY: `base` is the validated header for `s` and remains live.
        unsafe { cstring_watch(base, s, "retain", prev as i64, 1) };
    }
}

fn cstring_watch_log(bytes: &[u8], needle: &str, s: *const i8, op: &str, prev: i64, delta: i64) {
    let content = String::from_utf8_lossy(bytes);
    // a trailing '*' makes the needle a prefix match
    let hit = match needle.strip_suffix('*') {
        Some(prefix) => content.starts_with(prefix),
        None => content == needle,
    };
    if hit {
        eprintln!("watch {:p} {} {} -> {}", s, op, prev, prev + delta);
    }
}

/// Debug: PITH_CSTRING_WATCH=<content> logs every rc operation on strings
/// with that exact content, with the count before the op.
#[inline(always)]
unsafe fn cstring_watch(base: *const u8, s: *const i8, op: &str, prev: i64, delta: i64) {
    let Some(needle) = debug_watch_needle() else {
        return;
    };
    // SAFETY: Caller guarantees `base` is the live header for `s`.
    unsafe { with_cstring_preview(base, s, 64, |b| cstring_watch_log(b, needle, s, op, prev, delta)) };
}

/// Drop one count; free the allocation when the last count dies. The magic
/// is scrubbed before the free so a stale pointer fails the header check
/// instead of double-freeing. No-op for literals and null.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_release(s: *const i8) {
    if crate::switches::any(CSTRING_HOOKS) {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { cstring_release_hooked(s) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { cstring_release::<false>(s) };
}

#[cold]
#[inline(never)]
unsafe fn cstring_release_hooked(s: *const i8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { cstring_release::<true>(s) };
}

#[inline(always)]
unsafe fn cstring_release<const HOOKED: bool>(s: *const i8) {
    // SAFETY: `s` is validated by `cstring_base_for` before decrementing its refcount.
    let Some(base) = (unsafe { cstring_base_for::<HOOKED>(s, crate::quarantine::Op::Release) }) else {
        return;
    };
    if HOOKED {
        crate::perf_count(&crate::PERF_CSTRING_RELEASES, 1);
    }
    // SAFETY: `base` was just validated and the caller holds a count on it.
    let prev = unsafe { with_cstring_refcount(base, count_release) };
    if HOOKED {
        // SAFETY: `base` is still valid until deallocated below.
        unsafe { cstring_watch(base, s, "release", prev as i64, -1) };
    }
    if prev == 0 {
        // an over-release means the emitter's ownership accounting is
        // wrong somewhere; report it loudly in debug runs instead of
        // corrupting the heap.
        if HOOKED {
            crate::quarantine::over_release(crate::quarantine::Kind::String);
        }
        if HOOKED && cstring_debug_no_free() {
            // SAFETY: `base` is the validated header for `s` and is kept alive under no-free.
            let content = unsafe { with_cstring_preview(base, s, 60, preview_lossy) };
            eprintln!("pith debug: cstring over-release: {:?}", content);
        }
        // SAFETY: Restore zero refcount on over-release without freeing.
        unsafe { with_cstring_refcount(base, |rc| rc.store(0, Ordering::Relaxed)) };
        return;
    }
    if prev == 1 {
        // SAFETY: Last release; synchronize prior releases before freeing.
        unsafe { with_cstring_refcount(base, acquire_last_u32) };
        let needle = if HOOKED { debug_trace_needle() } else { None };
        if let Some(needle) = needle {
            // SAFETY: Sole owner; `base` is still live before free.
            let content = unsafe { with_cstring_preview(base, s, 40, preview_lossy) };
            if content == needle {
                eprintln!("pith trace: final release of {:?} at {:p}", content, s);
            }
        }
        // SAFETY: Sole owner; read recorded byte length from header.
        let data_len = unsafe { cstring_data_len(base) };
        if HOOKED && cstring_debug_no_free() {
            // scrub instead of freeing: a read-after-release shows up
            // as '!' runs in program output instead of silent reuse
            if debug_scrub_log() {
                // SAFETY: Sole owner; preview bytes before scrubbing.
                let content = unsafe { with_cstring_preview(base, s, 24, preview_lossy) };
                eprintln!("scrub {:p} len={} {:?}", s, data_len, content);
            }
            // SAFETY: Sole owner; `s` has `data_len` writable bytes.
            unsafe { std::ptr::write_bytes(s as *mut u8, b'!', data_len) };
            return;
        }
        if HOOKED {
            crate::perf_count(&crate::PERF_CSTRING_FREES, 1);
            let size = cstring_alloc_size(data_len);
            // SAFETY: Sole owner; `base..base+size` is writable and magic is at `base`.
            if unsafe { crate::quarantine::bury(base, size, base as *mut u32, crate::quarantine::Kind::String) } {
                return;
            }
        }
        // SAFETY: Sole owner of the live string at `base`.
        unsafe { cstring_free(base, data_len) };
    }
}

/// Give a string's block back to the per-thread pool or the allocator.
///
/// # Safety
/// `base` must be the header of a live heap string of `data_len` bytes that
/// nothing else owns.
#[inline(always)]
unsafe fn cstring_free(base: *mut u8, data_len: usize) {
    let size = cstring_alloc_size(data_len);
    // SAFETY: Sole owner; the layout is the one `base` was allocated with.
    unsafe {
        (base as *mut u32).write(0);
        if !super::pool::cstring_pool_return(base, size) {
            std::alloc::dealloc(base, super::pith_layout(size, CSTRING_ALIGN));
        }
    }
}

/// The last step of a release that generated code has done the checks of.
///
/// # Safety
/// `s` must be a live heap string with a count of one, held by the caller, with
/// no `CSTRING_HOOKS` switch on.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_release_last(s: *const i8) {
    // SAFETY: A heap string has its header in front of its data.
    unsafe {
        let base = (s as *mut u8).sub(CSTRING_HEADER_SIZE);
        cstring_free(base, cstring_data_len(base));
    }
}

/// `PITH_CSTRING_WATCH`: the content whose rc operations `cstring_watch` logs.
#[inline(always)]
fn debug_watch_needle() -> Option<&'static str> {
    static NEEDLE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NEEDLE
        .get_or_init(|| std::env::var("PITH_CSTRING_WATCH").ok())
        .as_deref()
}

/// `PITH_CSTRING_TRACE`: the content whose final release is reported.
fn debug_trace_needle() -> Option<&'static str> {
    static NEEDLE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NEEDLE
        .get_or_init(|| std::env::var("PITH_CSTRING_TRACE").ok())
        .as_deref()
}

fn debug_scrub_log() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("PITH_SCRUB_LOG").is_ok())
}

/// `PITH_CSTRING_NOFREE`: keep freed cstrings alive (scrubbed) and report
/// over-releases, so an accounting bug in emitted code shows up as a
/// message, not corruption.
pub(super) fn cstring_debug_no_free() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("PITH_CSTRING_NOFREE").is_ok())
}

/// Test-only view of a heap cstring's refcount (None for literals/null).
#[cfg(test)]
pub(crate) unsafe fn cstring_refcount_for_tests(s: *const i8) -> Option<u32> {
    // SAFETY: Preconditions forwarded from test caller.
    let base = unsafe { cstring_base(s) }?;
    // SAFETY: `base` was just validated as a live cstring header.
    Some(unsafe { with_cstring_refcount(base, |rc| rc.load(Ordering::Relaxed)) })
}

/// O(1) length from the header of a heap cstring or a compiled literal; None
/// for anything without one. The same practical guard as `cstring_base`.
#[inline(always)]
pub(crate) unsafe fn cstring_header_len(s: *const i8) -> Option<i64> {
    let addr = s as usize;
    if addr < 4096 || addr % CSTRING_ALIGN != 0 {
        return None;
    }
    // SAFETY: `addr >= CSTRING_HEADER_SIZE` and 8-aligned; probe the header magic.
    let (base, magic) = unsafe {
        let base = (s as *const u8).sub(CSTRING_HEADER_SIZE);
        let magic = std::ptr::read_volatile(base as *const u32);
        (base, magic)
    };
    if magic != CSTRING_MAGIC && magic != CSTRING_STATIC_MAGIC {
        return None;
    }
    // SAFETY: Magic matched a valid heap or static cstring header.
    Some(unsafe { cstring_data_len(base) } as i64)
}

/// Under quarantine, report `s` if it is a freed heap string. A reader whose
/// header lookup failed calls this before it falls back to counting bytes,
/// which keeps the test off the header path every heap string takes.
#[cold]
#[inline(never)]
pub(crate) unsafe fn cstring_check_freed(s: *const i8) {
    if crate::quarantine::on() {
        // SAFETY: Preconditions forwarded from caller; reports freed heap strings under quarantine.
        unsafe { cstring_base(s) };
    }
}

pub(crate) fn pith_copy_bytes_to_cstring(bytes: &[u8]) -> *mut i8 {
    let ptr = alloc_cstring_raw(bytes.len());
    // SAFETY: `alloc_cstring_raw` returns a fresh writable buffer of at least `bytes.len() + 1` bytes
    // that does not alias `bytes`, with the trailing NUL already written.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len()) };
    ptr
}

/// Safe sequential writer into a freshly allocated heap cstring buffer.
pub(crate) struct CStringWriter<'a> {
    buf: &'a mut [std::mem::MaybeUninit<u8>],
    pos: usize,
}

impl<'a> CStringWriter<'a> {
    #[inline(always)]
    pub(crate) fn push(&mut self, byte: u8) {
        if let Some(slot) = self.buf.get_mut(self.pos) {
            slot.write(byte);
            self.pos += 1;
        }
    }
}

/// Allocate a headered heap cstring of `data_len` bytes (refcount 1, trailing
/// NUL written), populate it via `fill`, and zero-fill any unwritten tail so
/// the returned buffer is always fully initialized without `unsafe` in callers.
#[inline]
pub(crate) fn alloc_cstring_with(data_len: usize, fill: impl FnOnce(&mut CStringWriter<'_>)) -> *mut i8 {
    let ptr = alloc_cstring_raw(data_len);
    // SAFETY: `alloc_cstring_raw(data_len)` returns a fresh uniquely owned
    // writable buffer of `data_len` bytes plus trailing NUL.
    let out = unsafe {
        std::slice::from_raw_parts_mut(ptr.cast::<std::mem::MaybeUninit<u8>>(), data_len)
    };
    let mut writer = CStringWriter { buf: out, pos: 0 };
    fill(&mut writer);
    let written = writer.pos;
    if written < data_len {
        zero_uninit_tail(&mut out[written..]);
    }
    ptr
}

#[cold]
#[inline(never)]
fn zero_uninit_tail(tail: &mut [std::mem::MaybeUninit<u8>]) {
    for slot in tail {
        slot.write(0);
    }
}

pub(crate) fn pith_cstring_empty() -> *mut i8 {
    CSTRING_EMPTY.bytes.as_ptr() as *mut i8
}
