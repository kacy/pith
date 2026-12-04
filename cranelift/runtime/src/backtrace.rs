//! Native stack trace capture and symbolization.
//!
//! Compiled Pith programs emit read-only symbol, file, and line tables in
//! `.rodata` / `.data.rel.ro` and register a single static descriptor via
//! [`pith_register_symtab`] at the start of `main`.
//!
//! Runtime errors (`failure::fail`), integer-overflow traps (`SIGILL`), and
//! stack-overflow faults (`SIGSEGV`/`SIGBUS`) walk the active stack's frame
//! pointer chain (`rbp` on x86-64, `x29` on aarch64) strictly within the
//! active stack's known `[low, high)` bounds, collapse repeated frames on the
//! fly, and symbolize Pith frames directly against the static tables with zero
//! heap allocations and zero locks (async-signal-safe).

use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

/// `PITH_BACKTRACE=0` — suppress stack traces.
pub(crate) const MODE_OFF: u8 = 0;
/// `PITH_BACKTRACE=1` (default) — print stack traces on fatal errors and
/// capture isolated handler traces up to the isolation boundary.
pub(crate) const MODE_ON: u8 = 1;
/// `PITH_BACKTRACE=full` — walk past `pith_isolate_call` boundaries as well.
pub(crate) const MODE_FULL: u8 = 2;

static BACKTRACE_MODE: AtomicU8 = AtomicU8::new(MODE_ON);

/// Lower 20 bits of `packed_loc` store the 1-based source line (up to 1,048,575).
pub const LOC_LINE_BITS: u32 = 20;
pub const LOC_LINE_MASK: u32 = (1 << LOC_LINE_BITS) - 1;
/// Maximum 1-based file ID representable without colliding with Cranelift's
/// `SourceLoc::default()` (`u32::MAX`).
pub const LOC_MAX_FILE_ID: u32 = 4094;

/// Pack a `(file_id, line)` pair into a 32-bit location word shared between
/// Cranelift `SourceLoc`, [`SymEntry::def_loc`], and [`LineEntry::packed_loc`].
pub const fn pack_loc(file_id: u32, line: u32) -> u32 {
    if file_id == 0 && line == 0 {
        return 0;
    }
    let fid = if file_id <= LOC_MAX_FILE_ID {
        file_id
    } else {
        0
    };
    let ln = if line <= LOC_LINE_MASK {
        line
    } else {
        LOC_LINE_MASK
    };
    (fid << LOC_LINE_BITS) | ln
}

/// Unpack a 32-bit location word into `(file_id, line)`.
pub const fn unpack_loc(packed: u32) -> (u32, u32) {
    (packed >> LOC_LINE_BITS, packed & LOC_LINE_MASK)
}

/// One compiled Pith function in `__pith_symtab` (32 bytes, no padding).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SymEntry {
    pub func_addr: usize,
    pub code_len: u32,
    pub name_off: u32,
    pub name_len: u32,
    pub def_loc: u32,
    pub line_start: u32,
    pub line_count: u32,
}

/// One PC-offset to packed `(file_id, line)` entry in `__pith_linetab` (8 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LineEntry {
    pub pc_offset: u32,
    pub packed_loc: u32,
}

/// One source file path slice in `__pith_filetab` (8 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FileEntry {
    pub path_off: u32,
    pub path_len: u32,
}

/// Static `.data.rel.ro` descriptor tying all four tables together so
/// [`pith_register_symtab`] publishes a consistent snapshot with one atomic store.
#[repr(C)]
pub struct SymtabDesc {
    pub syms: *const SymEntry,
    pub syms_len: usize,
    pub lines: *const LineEntry,
    pub lines_len: usize,
    pub files: *const FileEntry,
    pub files_len: usize,
    pub strs: *const u8,
    pub strs_len: usize,
}

#[derive(Clone, Copy)]
struct SymIndexEntry {
    func_addr: usize,
    end_addr: usize,
    sym_idx: usize,
}

/// Startup-built sorted PC index over [`SymtabDesc::syms`] so stack capture
/// rejects non-Pith PCs in O(1) (`[min_pc, max_pc)`) and resolves Pith PCs in
/// O(log N) with zero locks and zero heap allocations (async-signal-safe).
struct SymIndex {
    desc_ptr: *const SymtabDesc,
    min_pc: usize,
    max_pc: usize,
    entries: Box<[SymIndexEntry]>,
}

static SYMTAB_DESC: AtomicPtr<SymtabDesc> = AtomicPtr::new(std::ptr::null_mut());
static SYMTAB_INDEX: AtomicPtr<SymIndex> = AtomicPtr::new(std::ptr::null_mut());

/// Register the compiled program's static symbol/line table descriptor.
///
/// # Safety
/// `desc` must be null or point to a static/process-lifetime [`SymtabDesc`]
/// whose table pointers and lengths remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn pith_register_symtab(desc: i64) {
    let ptr = desc as *mut SymtabDesc;
    SYMTAB_DESC.store(ptr, Ordering::Release);
    if ptr.is_null() {
        SYMTAB_INDEX.store(std::ptr::null_mut(), Ordering::Release);
        return;
    }
    // SAFETY: caller guarantees `ptr` points to a static/process-lifetime `SymtabDesc`.
    let d = unsafe { &*ptr };
    if d.syms.is_null() || d.syms_len == 0 {
        SYMTAB_INDEX.store(std::ptr::null_mut(), Ordering::Release);
        return;
    }
    // SAFETY: `d.syms` is a valid static slice of `d.syms_len` entries.
    let syms = unsafe { std::slice::from_raw_parts(d.syms, d.syms_len) };
    let mut entries = Vec::with_capacity(syms.len());
    let mut min_pc = usize::MAX;
    let mut max_pc = 0usize;
    for (sym_idx, entry) in syms.iter().enumerate() {
        if entry.code_len == 0 {
            continue;
        }
        let Some(end_addr) = entry.func_addr.checked_add(entry.code_len as usize) else {
            continue;
        };
        if entry.func_addr < min_pc {
            min_pc = entry.func_addr;
        }
        if end_addr > max_pc {
            max_pc = end_addr;
        }
        entries.push(SymIndexEntry {
            func_addr: entry.func_addr,
            end_addr,
            sym_idx,
        });
    }
    entries.sort_unstable_by_key(|e| e.func_addr);
    let idx = Box::new(SymIndex {
        desc_ptr: ptr as *const SymtabDesc,
        min_pc,
        max_pc,
        entries: entries.into_boxed_slice(),
    });
    // Published once at startup and kept for process lifetime so concurrent
    // signal handlers can read it lock-free without reclamation races.
    SYMTAB_INDEX.store(Box::into_raw(idx), Ordering::Release);
}

/// Parse `PITH_BACKTRACE` once during pre-main switch settlement.
pub(crate) fn settle_from_env() {
    let val = std::env::var("PITH_BACKTRACE").ok();
    BACKTRACE_MODE.store(parse_mode(val.as_deref()), Ordering::Relaxed);
}

fn parse_mode(val: Option<&str>) -> u8 {
    match val {
        Some("0" | "off" | "false" | "OFF" | "FALSE") => MODE_OFF,
        Some("full" | "FULL") => MODE_FULL,
        _ => MODE_ON,
    }
}

#[inline]
pub(crate) fn is_enabled() -> bool {
    BACKTRACE_MODE.load(Ordering::Relaxed) != MODE_OFF
}

#[inline]
pub(crate) fn is_full() -> bool {
    BACKTRACE_MODE.load(Ordering::Relaxed) == MODE_FULL
}

/// Maximum number of leading distinct frames retained before middle truncation.
pub(crate) const MAX_HEAD_FRAMES: usize = 48;
/// Maximum number of bottom frames retained when a deep stack overflows the
/// head buffer (e.g. mutual recursion), keeping `main` / task entry visible.
pub(crate) const MAX_TAIL_FRAMES: usize = 8;
/// Upper bound on frame-pointer steps walked per capture (covers deep stacks
/// up to ~64 MiB while staying bounded against corrupted chains).
const MAX_WALK_STEPS: usize = 2_000_000;

/// Fixed-size, stack-allocated captured backtrace (zero heap allocations).
#[derive(Clone, Copy)]
pub(crate) struct CapturedTrace {
    pub head_pcs: [usize; MAX_HEAD_FRAMES],
    pub head_counts: [u32; MAX_HEAD_FRAMES],
    pub head_len: usize,
    pub tail_pcs: [usize; MAX_TAIL_FRAMES],
    pub tail_len: usize,
    pub tail_pos: usize,
    pub omitted: usize,
    pub first_is_exact: bool,
}

impl CapturedTrace {
    pub(crate) const fn empty() -> Self {
        Self {
            head_pcs: [0; MAX_HEAD_FRAMES],
            head_counts: [0; MAX_HEAD_FRAMES],
            head_len: 0,
            tail_pcs: [0; MAX_TAIL_FRAMES],
            tail_len: 0,
            tail_pos: 0,
            omitted: 0,
            first_is_exact: false,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.head_len == 0
    }
}

/// Resolved source information for one PC inside a compiled Pith function.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedFrame<'a> {
    pub name: &'a [u8],
    pub file: Option<&'a [u8]>,
    pub line: u32,
}

/// Read the current frame pointer register (`rbp` on x86-64, `x29` on aarch64).
#[inline(always)]
pub(crate) fn current_fp() -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        let fp: usize;
        // SAFETY: Reading `rbp` has no side effects.
        unsafe {
            core::arch::asm!(
                "mov {}, rbp",
                out(reg) fp,
                options(nomem, nostack, preserves_flags)
            );
        }
        fp
    }
    #[cfg(target_arch = "aarch64")]
    {
        let fp: usize;
        // SAFETY: Reading `x29` has no side effects.
        unsafe {
            core::arch::asm!(
                "mov {}, x29",
                out(reg) fp,
                options(nomem, nostack, preserves_flags)
            );
        }
        fp
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        0
    }
}

/// Extract `(pc, fp)` from a signal handler's `ucontext_t` pointer.
///
/// # Safety
/// `ctx` must be null or a valid `libc::ucontext_t` pointer passed by the kernel
/// to an `SA_SIGINFO` signal handler.
pub(crate) unsafe fn extract_ucontext_pc_fp(ctx: *const libc::c_void) -> Option<(usize, usize)> {
    if ctx.is_null() {
        return None;
    }
    let uc = ctx as *const libc::ucontext_t;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // SAFETY: Caller guarantees `uc` is a valid kernel `ucontext_t`.
        let (pc, fp) = unsafe {
            (
                (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                (*uc).uc_mcontext.gregs[libc::REG_RBP as usize] as usize,
            )
        };
        Some((pc, fp))
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        // SAFETY: Caller guarantees `uc` is a valid kernel `ucontext_t`.
        let (pc, fp) = unsafe {
            (
                (*uc).uc_mcontext.pc as usize,
                (*uc).uc_mcontext.regs[29] as usize,
            )
        };
        Some((pc, fp))
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        // SAFETY: Caller guarantees `uc` is a valid kernel `ucontext_t`.
        let mctx = unsafe { (*uc).uc_mcontext };
        if mctx.is_null() {
            return None;
        }
        // SAFETY: Checked non-null `uc_mcontext` pointer from kernel `ucontext_t`.
        let (pc, fp) = unsafe { ((*mctx).__ss.__rip as usize, (*mctx).__ss.__rbp as usize) };
        Some((pc, fp))
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        // SAFETY: Caller guarantees `uc` is a valid kernel `ucontext_t`.
        let mctx = unsafe { (*uc).uc_mcontext };
        if mctx.is_null() {
            return None;
        }
        // SAFETY: Checked non-null `uc_mcontext` pointer from kernel `ucontext_t`.
        let (pc, fp) = unsafe { ((*mctx).__ss.__pc as usize, (*mctx).__ss.__fp as usize) };
        Some((pc, fp))
    }
    #[cfg(not(any(
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64"))
    )))]
    {
        let _ = uc;
        None
    }
}

/// Active stack `[low, high)` bounds for the currently executing green task or
/// OS thread. Async-signal-safe when `allow_lazy_query == false`.
pub(crate) fn active_stack_bounds(allow_lazy_query: bool) -> Option<(usize, usize)> {
    if let Some((_, low, high)) = crate::concurrency::green::running_task_stack_bounds() {
        if low > 0 && low < high {
            return Some((low, high));
        }
    }
    crate::stack_guard::current_thread_stack_bounds(allow_lazy_query)
}

/// Capture Pith frames starting from `(initial_pc, initial_fp)` within `[low, high)`.
///
/// - When `initial_pc` is `Some(pc)` (from a signal `ucontext_t`), `pc` is
///   treated as an exact faulting instruction address rather than a return
///   address.
/// - When `stop_sp != 0`, walking stops as soon as `fp >= stop_sp` (the
///   enclosing `isolate_enter` boundary).
///
/// Async-signal-safe: performs no heap allocations and acquires no locks.
pub(crate) fn capture_frames(
    initial_pc: Option<usize>,
    initial_fp: usize,
    bounds: Option<(usize, usize)>,
    stop_sp: usize,
) -> CapturedTrace {
    let mut trace = CapturedTrace::empty();
    let desc_ptr = SYMTAB_DESC.load(Ordering::Acquire);
    if desc_ptr.is_null() {
        return trace;
    }
    // SAFETY: `pith_register_symtab` registers a static/process-lifetime descriptor.
    let desc = unsafe { &*desc_ptr };
    if desc.syms.is_null() || desc.syms_len == 0 {
        return trace;
    }

    let mut known_pith = [0usize; 64];
    let mut last_raw_pc = 0usize;

    if let Some(pc) = initial_pc {
        if pc != 0 && find_sym_entry(desc, pc, false).is_some() {
            trace.head_pcs[0] = pc;
            trace.head_counts[0] = 1;
            trace.head_len = 1;
            trace.first_is_exact = true;
        }
    }

    let Some((low, high)) = bounds else {
        return trace;
    };
    if low == 0 || low >= high {
        return trace;
    }

    let mut fp = initial_fp;
    let mut steps = 0usize;
    while steps < MAX_WALK_STEPS {
        if fp == 0 || (fp & 7) != 0 {
            break;
        }
        if stop_sp != 0 && fp >= stop_sp {
            break;
        }
        let Some(fp_end) = fp.checked_add(16) else {
            break;
        };
        if fp < low || fp_end > high {
            break;
        }
        // SAFETY: `fp` is 8-byte aligned and `[fp, fp + 16)` lies strictly
        // inside the active stack's mapped bounds `[low, high)`.
        let (next_fp, ret_pc) = unsafe {
            let slot = fp as *const usize;
            (*slot, *slot.add(1))
        };
        if ret_pc != 0 {
            if ret_pc == last_raw_pc {
                record_pith_pc(&mut trace, ret_pc);
            } else {
                let slot_idx = (ret_pc >> 4) & (known_pith.len() - 1);
                let is_pith = known_pith[slot_idx] == ret_pc
                    || find_sym_entry(desc, ret_pc, true).is_some();
                if is_pith {
                    last_raw_pc = ret_pc;
                    known_pith[slot_idx] = ret_pc;
                    record_pith_pc(&mut trace, ret_pc);
                }
            }
        }
        if next_fp <= fp {
            break;
        }
        fp = next_fp;
        steps += 1;
    }

    trace
}

/// Append one confirmed Pith return-address PC into `trace`, collapsing
/// consecutive identical PCs and retaining the bottommost frames on overflow.
fn record_pith_pc(trace: &mut CapturedTrace, pc: usize) {
    // Only collapse into a previous return-address frame (never merge a return
    // address into slot 0 if slot 0 holds an exact signal faulting PC).
    if trace.head_len > 0 && trace.tail_len == 0 && trace.omitted == 0 {
        let last = trace.head_len - 1;
        if !(last == 0 && trace.first_is_exact) && trace.head_pcs[last] == pc {
            trace.head_counts[last] = trace.head_counts[last].saturating_add(1);
            return;
        }
    }
    if trace.head_len < MAX_HEAD_FRAMES {
        let idx = trace.head_len;
        trace.head_pcs[idx] = pc;
        trace.head_counts[idx] = 1;
        trace.head_len = idx + 1;
    } else {
        if trace.tail_len < MAX_TAIL_FRAMES {
            trace.tail_pcs[trace.tail_len] = pc;
            trace.tail_len += 1;
        } else {
            trace.omitted = trace.omitted.saturating_add(1);
            trace.tail_pcs[trace.tail_pos] = pc;
            trace.tail_pos = (trace.tail_pos + 1) % MAX_TAIL_FRAMES;
        }
    }
}

/// Look up the [`SymEntry`] containing `pc` (or `pc - 1` for return addresses).
fn find_sym_entry(desc: &SymtabDesc, pc: usize, is_return_addr: bool) -> Option<&SymEntry> {
    let lookup_pc = if is_return_addr {
        pc.saturating_sub(1)
    } else {
        pc
    };
    if lookup_pc == 0 || desc.syms.is_null() || desc.syms_len == 0 {
        return None;
    }
    // SAFETY: `desc.syms` is a static array of `desc.syms_len` `SymEntry` values.
    let syms = unsafe { std::slice::from_raw_parts(desc.syms, desc.syms_len) };

    let idx_ptr = SYMTAB_INDEX.load(Ordering::Acquire);
    if !idx_ptr.is_null() {
        // SAFETY: published with Release in `pith_register_symtab` and kept for
        // the lifetime of the process.
        let idx = unsafe { &*idx_ptr };
        if std::ptr::eq(idx.desc_ptr, desc as *const SymtabDesc) {
            if lookup_pc < idx.min_pc || lookup_pc >= idx.max_pc || idx.entries.is_empty() {
                return None;
            }
            let pos = idx.entries.partition_point(|e| e.func_addr <= lookup_pc);
            if pos == 0 {
                return None;
            }
            let cand = idx.entries[pos - 1];
            if lookup_pc < cand.end_addr {
                return syms.get(cand.sym_idx);
            }
            return None;
        }
    }

    for entry in syms {
        if entry.code_len == 0 {
            continue;
        }
        let Some(end) = entry.func_addr.checked_add(entry.code_len as usize) else {
            continue;
        };
        if lookup_pc >= entry.func_addr && lookup_pc < end {
            return Some(entry);
        }
    }
    None
}

fn slice_strtab(desc: &SymtabDesc, off: u32, len: u32) -> Option<&[u8]> {
    if len == 0 || desc.strs.is_null() {
        return None;
    }
    let start = off as usize;
    let end = start.checked_add(len as usize)?;
    if end > desc.strs_len {
        return None;
    }
    // SAFETY: `desc.strs` is a static byte array of length `desc.strs_len`, bounds-checked above.
    Some(unsafe { std::slice::from_raw_parts(desc.strs.add(start), len as usize) })
}

/// Resolve `pc` to function name, optional file path, and optional 1-based line.
pub(crate) fn resolve_pc_in(
    desc: &SymtabDesc,
    pc: usize,
    is_return_addr: bool,
) -> Option<ResolvedFrame<'_>> {
    let entry = find_sym_entry(desc, pc, is_return_addr)?;
    let name = slice_strtab(desc, entry.name_off, entry.name_len)?;
    let lookup_pc = if is_return_addr {
        pc.saturating_sub(1)
    } else {
        pc
    };
    let rel_off = lookup_pc.saturating_sub(entry.func_addr) as u32;

    let (def_fid, def_line) = unpack_loc(entry.def_loc);
    let mut file_id = def_fid;
    let mut line = def_line;

    if entry.line_count > 0 && !desc.lines.is_null() {
        let lstart = entry.line_start as usize;
        let lcount = entry.line_count as usize;
        if let Some(lend) = lstart.checked_add(lcount) {
            if lend <= desc.lines_len {
                // SAFETY: `desc.lines` has `desc.lines_len` entries, bounds-checked above.
                let lines = unsafe { std::slice::from_raw_parts(desc.lines.add(lstart), lcount) };
                // Binary search for the last entry with `pc_offset <= rel_off`.
                let mut lo = 0usize;
                let mut hi = lines.len();
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if lines[mid].pc_offset <= rel_off {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo > 0 {
                    let packed = lines[lo - 1].packed_loc;
                    if packed != 0 {
                        let (lfid, lline) = unpack_loc(packed);
                        if lfid != 0 {
                            file_id = lfid;
                        }
                        if lline != 0 {
                            line = lline;
                        }
                    }
                }
            }
        }
    }

    let file = if file_id >= 1 && !desc.files.is_null() {
        let fidx = (file_id - 1) as usize;
        if fidx < desc.files_len {
            // SAFETY: `desc.files` has `desc.files_len` entries and `fidx < desc.files_len`.
            let fentry = unsafe { &*desc.files.add(fidx) };
            slice_strtab(desc, fentry.path_off, fentry.path_len)
        } else {
            None
        }
    } else {
        None
    };

    Some(ResolvedFrame { name, file, line })
}

/// Sink abstraction so the same formatter drives both async-signal-safe raw
/// stderr output and heap `String` formatting for server logs / `std.debug`.
trait Sink {
    fn write_bytes(&mut self, bytes: &[u8]);

    fn write_usize(&mut self, mut n: usize) {
        let mut buf = [0u8; 20];
        let mut i = buf.len();
        if n == 0 {
            self.write_bytes(b"0");
            return;
        }
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        self.write_bytes(&buf[i..]);
    }
}

struct RawStderrSink {
    buf: [u8; 512],
    len: usize,
}

impl RawStderrSink {
    fn new() -> Self {
        Self {
            buf: [0u8; 512],
            len: 0,
        }
    }

    fn flush(&mut self) {
        if self.len > 0 {
            crate::failure::write_stderr_raw(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl Sink for RawStderrSink {
    fn write_bytes(&mut self, bytes: &[u8]) {
        let mut rem = bytes;
        while !rem.is_empty() {
            let space = self.buf.len() - self.len;
            if space == 0 {
                self.flush();
                continue;
            }
            let take = rem.len().min(space);
            self.buf[self.len..self.len + take].copy_from_slice(&rem[..take]);
            self.len += take;
            rem = &rem[take..];
        }
    }
}

struct StringSink {
    out: String,
}

impl Sink for StringSink {
    fn write_bytes(&mut self, bytes: &[u8]) {
        match std::str::from_utf8(bytes) {
            Ok(s) => self.out.push_str(s),
            Err(_) => self.out.push_str(&String::from_utf8_lossy(bytes)),
        }
    }
}

fn format_frame_line(sink: &mut impl Sink, frame: ResolvedFrame<'_>) {
    sink.write_bytes(b"  at ");
    sink.write_bytes(frame.name);
    if let Some(file) = frame.file {
        sink.write_bytes(b" (");
        sink.write_bytes(file);
        if frame.line > 0 {
            sink.write_bytes(b":");
            sink.write_usize(frame.line as usize);
        }
        sink.write_bytes(b")");
    } else if frame.line > 0 {
        sink.write_bytes(b" (<unknown>:");
        sink.write_usize(frame.line as usize);
        sink.write_bytes(b")");
    }
    sink.write_bytes(b"\n");
}

fn emit_trace<S: Sink>(desc: &SymtabDesc, trace: &CapturedTrace, sink: &mut S) {
    if trace.is_empty() {
        return;
    }
    let mut header_written = false;
    let mut pending: Option<(ResolvedFrame<'_>, usize)> = None;
    let flush_pending = |pending: &mut Option<(ResolvedFrame<'_>, usize)>,
                         header_written: &mut bool,
                         sink: &mut S| {
        if let Some((frame, count)) = pending.take() {
            if !*header_written {
                sink.write_bytes(b"stack trace:\n");
                *header_written = true;
            }
            if count <= 3 {
                for _ in 0..count {
                    format_frame_line(sink, frame);
                }
            } else {
                format_frame_line(sink, frame);
                sink.write_bytes(b"  ... ");
                sink.write_usize(count - 1);
                sink.write_bytes(b" identical frames omitted ...\n");
            }
        }
    };
    for i in 0..trace.head_len {
        let is_ret = !(i == 0 && trace.first_is_exact);
        let Some(frame) = resolve_pc_in(desc, trace.head_pcs[i], is_ret) else {
            continue;
        };
        let count = trace.head_counts[i] as usize;
        match pending {
            Some((prev, prev_count)) if prev == frame => {
                pending = Some((prev, prev_count.saturating_add(count)));
            }
            _ => {
                flush_pending(&mut pending, &mut header_written, sink);
                pending = Some((frame, count));
            }
        }
    }
    flush_pending(&mut pending, &mut header_written, sink);
    if trace.omitted > 0 && header_written {
        sink.write_bytes(b"  ... ");
        sink.write_usize(trace.omitted);
        sink.write_bytes(b" frames omitted ...\n");
    }
    if trace.tail_len > 0 {
        for k in 0..trace.tail_len {
            let idx = (trace.tail_pos + k) % trace.tail_len;
            let pc = trace.tail_pcs[idx];
            let Some(frame) = resolve_pc_in(desc, pc, true) else {
                continue;
            };
            if !header_written {
                sink.write_bytes(b"stack trace:\n");
                header_written = true;
            }
            format_frame_line(sink, frame);
        }
    }
}

/// Write a formatted backtrace directly to `STDERR_FILENO` without heap
/// allocations or locks. Safe to call from `SIGILL`, `SIGSEGV`, and `SIGBUS`
/// handlers as well as `failure::fail`.
pub(crate) fn write_backtrace_raw(trace: &CapturedTrace) {
    if trace.is_empty() || !is_enabled() {
        return;
    }
    let desc_ptr = SYMTAB_DESC.load(Ordering::Acquire);
    if desc_ptr.is_null() {
        return;
    }
    // SAFETY: `pith_register_symtab` registers a static/process-lifetime descriptor.
    let desc = unsafe { &*desc_ptr };
    let mut sink = RawStderrSink::new();
    emit_trace(desc, trace, &mut sink);
    sink.flush();
}

/// Capture and write the caller's live stack trace directly to `STDERR_FILENO`
/// without heap allocations or locks (no-op when `PITH_BACKTRACE=0` or no
/// symbol table is registered). Safe on OOM and fatal runtime exit paths.
#[cold]
#[inline(never)]
pub(crate) fn write_current_raw() {
    if !is_enabled() {
        return;
    }
    let fp = current_fp();
    let bounds = active_stack_bounds(true);
    let trace = capture_frames(None, fp, bounds, 0);
    write_backtrace_raw(&trace);
}

/// Format a captured trace into a heap `String` (for non-signal callers such
/// as post-unwind isolated handler logging and `std.debug.backtrace`).
pub(crate) fn format_trace(trace: &CapturedTrace) -> String {
    if trace.is_empty() {
        return String::new();
    }
    let desc_ptr = SYMTAB_DESC.load(Ordering::Acquire);
    if desc_ptr.is_null() {
        return String::new();
    }
    // SAFETY: `pith_register_symtab` registers a static/process-lifetime descriptor.
    let desc = unsafe { &*desc_ptr };
    let mut sink = StringSink {
        out: String::with_capacity(256),
    };
    emit_trace(desc, trace, &mut sink);
    sink.out
}

/// Capture and format the caller's live stack trace as a freshly owned Pith
/// string (or the empty string literal if no symbols are available).
#[no_mangle]
pub extern "C" fn pith_backtrace_current() -> *mut i8 {
    let fp = current_fp();
    let bounds = active_stack_bounds(true);
    let trace = capture_frames(None, fp, bounds, 0);
    let formatted = format_trace(&trace);
    let trimmed = formatted.trim_end_matches('\n');
    if trimmed.is_empty() {
        crate::runtime_core::pith_cstring_empty()
    } else {
        crate::runtime_core::pith_strdup_string(trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_loc_round_trips() {
        assert_eq!(pack_loc(0, 0), 0);
        assert_eq!(unpack_loc(0), (0, 0));

        let p = pack_loc(42, 12345);
        assert_ne!(p, u32::MAX);
        assert_eq!(unpack_loc(p), (42, 12345));

        let max_p = pack_loc(LOC_MAX_FILE_ID, LOC_LINE_MASK);
        assert_ne!(max_p, u32::MAX);
        assert_eq!(unpack_loc(max_p), (LOC_MAX_FILE_ID, LOC_LINE_MASK));

        // Out-of-range file ID clamps to 0 instead of colliding with u32::MAX.
        let overflow_fid = pack_loc(LOC_MAX_FILE_ID + 10, 99);
        assert_ne!(overflow_fid, u32::MAX);
        assert_eq!(unpack_loc(overflow_fid), (0, 99));
    }

    #[test]
    fn parse_mode_defaults_to_on() {
        assert_eq!(parse_mode(None), MODE_ON);
        assert_eq!(parse_mode(Some("1")), MODE_ON);
        assert_eq!(parse_mode(Some("true")), MODE_ON);
        assert_eq!(parse_mode(Some("0")), MODE_OFF);
        assert_eq!(parse_mode(Some("off")), MODE_OFF);
        assert_eq!(parse_mode(Some("false")), MODE_OFF);
        assert_eq!(parse_mode(Some("full")), MODE_FULL);
    }

    #[test]
    fn resolve_pc_handles_return_addr_at_function_end_and_line_binary_search() {
        let strs = b"mainleafapp.pith";
        let files = [FileEntry {
            path_off: 8,
            path_len: 8,
        }];
        let lines = [
            LineEntry {
                pc_offset: 0,
                packed_loc: pack_loc(1, 10),
            },
            LineEntry {
                pc_offset: 16,
                packed_loc: pack_loc(1, 12),
            },
            LineEntry {
                pc_offset: 28,
                packed_loc: pack_loc(1, 15),
            },
        ];
        let syms = [
            SymEntry {
                func_addr: 0x1000,
                code_len: 0x40,
                name_off: 0,
                name_len: 4,
                def_loc: pack_loc(1, 1),
                line_start: 0,
                line_count: 0,
            },
            SymEntry {
                func_addr: 0x2000,
                code_len: 0x20,
                name_off: 4,
                name_len: 4,
                def_loc: pack_loc(1, 9),
                line_start: 0,
                line_count: 3,
            },
        ];
        let desc = SymtabDesc {
            syms: syms.as_ptr(),
            syms_len: syms.len(),
            lines: lines.as_ptr(),
            lines_len: lines.len(),
            files: files.as_ptr(),
            files_len: files.len(),
            strs: strs.as_ptr(),
            strs_len: strs.len(),
        };

        // Return address right at `func_addr + code_len` resolves to the last line of `leaf`.
        let f = resolve_pc_in(&desc, 0x2020, true).expect("return addr at end of leaf");
        assert_eq!(f.name, b"leaf");
        assert_eq!(f.file, Some(&b"app.pith"[..]));
        assert_eq!(f.line, 15);

        // Exact PC at offset 16 resolves to line 12, while return addr at 16 resolves to line 10.
        let exact = resolve_pc_in(&desc, 0x2010, false).expect("exact pc at offset 16");
        assert_eq!(exact.line, 12);
        let ret = resolve_pc_in(&desc, 0x2010, true).expect("ret pc at offset 16");
        assert_eq!(ret.line, 10);

        // Function without line entries falls back to `def_loc`.
        let m = resolve_pc_in(&desc, 0x1010, true).expect("main");
        assert_eq!(m.name, b"main");
        assert_eq!(m.file, Some(&b"app.pith"[..]));
        assert_eq!(m.line, 1);
    }

    #[test]
    fn record_pith_pc_collapses_recursion_and_preserves_tail() {
        let mut trace = CapturedTrace::empty();
        // Simulate exact faulting PC at 0x2000, then 500 identical recursive return PCs at 0x2010,
        // then caller at 0x1010.
        trace.head_pcs[0] = 0x2000;
        trace.head_counts[0] = 1;
        trace.head_len = 1;
        trace.first_is_exact = true;

        for _ in 0..500 {
            record_pith_pc(&mut trace, 0x2010);
        }
        record_pith_pc(&mut trace, 0x1010);

        assert_eq!(trace.head_len, 3);
        assert_eq!(trace.head_pcs[0], 0x2000);
        assert_eq!(trace.head_counts[0], 1);
        assert_eq!(trace.head_pcs[1], 0x2010);
        assert_eq!(trace.head_counts[1], 500);
        assert_eq!(trace.head_pcs[2], 0x1010);
        assert_eq!(trace.head_counts[2], 1);

        // Simulate mutual recursion overflowing MAX_HEAD_FRAMES and keeping tail.
        let mut mutual = CapturedTrace::empty();
        for i in 0..200 {
            record_pith_pc(&mut mutual, if i % 2 == 0 { 0x3000 } else { 0x4000 });
        }
        record_pith_pc(&mut mutual, 0x1010);
        assert_eq!(mutual.head_len, MAX_HEAD_FRAMES);
        assert_eq!(mutual.tail_len, MAX_TAIL_FRAMES);
        assert!(mutual.omitted > 100);
        let last_tail_idx = (mutual.tail_pos + mutual.tail_len - 1) % mutual.tail_len;
        assert_eq!(mutual.tail_pcs[last_tail_idx], 0x1010);
    }

    #[test]
    fn symtab_index_binary_search_resolves_unsorted_symbols_and_rejects_gaps() {
        static STRS: &[u8] = b"alpha\0beta\0gamma\0delta\0test.pith";
        static FILES: [FileEntry; 1] = [FileEntry {
            path_off: 23,
            path_len: 9,
        }];
        // Deliberately unsorted func_addr order, plus a zero-length entry.
        static SYMS: [SymEntry; 5] = [
            SymEntry {
                func_addr: 0x5000,
                code_len: 0x30,
                name_off: 17,
                name_len: 5,
                def_loc: pack_loc(1, 40),
                line_start: 0,
                line_count: 0,
            },
            SymEntry {
                func_addr: 0x2000,
                code_len: 0x20,
                name_off: 0,
                name_len: 5,
                def_loc: pack_loc(1, 10),
                line_start: 0,
                line_count: 0,
            },
            SymEntry {
                func_addr: 0x3000,
                code_len: 0,
                name_off: 6,
                name_len: 4,
                def_loc: pack_loc(1, 20),
                line_start: 0,
                line_count: 0,
            },
            SymEntry {
                func_addr: 0x4000,
                code_len: 0x40,
                name_off: 11,
                name_len: 5,
                def_loc: pack_loc(1, 30),
                line_start: 0,
                line_count: 0,
            },
            SymEntry {
                func_addr: 0x2100,
                code_len: 0x10,
                name_off: 6,
                name_len: 4,
                def_loc: pack_loc(1, 25),
                line_start: 0,
                line_count: 0,
            },
        ];
        let desc = SymtabDesc {
            syms: SYMS.as_ptr(),
            syms_len: SYMS.len(),
            lines: std::ptr::null(),
            lines_len: 0,
            files: FILES.as_ptr(),
            files_len: FILES.len(),
            strs: STRS.as_ptr(),
            strs_len: STRS.len(),
        };

        let prev_symtab = SYMTAB_DESC.load(Ordering::Acquire);
        let prev_index = SYMTAB_INDEX.load(Ordering::Acquire);
        unsafe {
            pith_register_symtab(&desc as *const SymtabDesc as i64);
        }
        let installed_idx = SYMTAB_INDEX.load(Ordering::Acquire);
        assert!(!installed_idx.is_null(), "expected sorted SymIndex to be installed");

        let a = resolve_pc_in(&desc, 0x2010, true).expect("alpha");
        assert_eq!(a.name, b"alpha");
        let b = resolve_pc_in(&desc, 0x2108, true).expect("beta");
        assert_eq!(b.name, b"beta");
        let g = resolve_pc_in(&desc, 0x4040, true).expect("gamma end");
        assert_eq!(g.name, b"gamma");
        let d = resolve_pc_in(&desc, 0x5000, false).expect("delta start");
        assert_eq!(d.name, b"delta");

        // Out-of-range and gap PCs must return None via O(1)/O(log N) reject.
        assert!(resolve_pc_in(&desc, 0x1fff, false).is_none());
        assert!(resolve_pc_in(&desc, 0x2050, false).is_none());
        assert!(resolve_pc_in(&desc, 0x3000, false).is_none());
        assert!(resolve_pc_in(&desc, 0x5030, false).is_none());

        // Restore previous globals so other tests in the process are unaffected.
        SYMTAB_DESC.store(prev_symtab, Ordering::Release);
        SYMTAB_INDEX.store(prev_index, Ordering::Release);
        unsafe {
            drop(Box::from_raw(installed_idx));
        }
    }
}
