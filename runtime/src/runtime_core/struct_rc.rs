//! 32-byte-header reference-counted structs (strong counts, destructors, and
//! cycle-collector hooks). Weak references and striped weak-field locks live in
//! `struct_weak.rs`.

use super::pool::{struct_pool_pop, struct_pool_return_for, struct_pool_take, struct_pool_take_raw_for, STRUCT_POOL_MAX_TOTAL};
use super::pith_layout;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[cold]
#[inline(never)]
fn struct_invalid_layout_exit() -> ! {
    crate::failure::fail_static("invalid allocation layout");
}

#[cold]
#[inline(never)]
fn struct_alloc_zeroed(total: usize) -> *mut u8 {
    let layout = pith_layout(total, 8);
    // SAFETY: `total >= STRUCT_HEADER + 8 > 0`, so `layout` has non-zero size.
    let allocated = unsafe { std::alloc::alloc_zeroed(layout) };
    if allocated.is_null() {
        crate::failure::fail_static("allocation failed");
    }
    allocated
}

#[inline]
fn struct_alloc_uninit(total: usize) -> *mut u8 {
    let layout = pith_layout(total, 8);
    // SAFETY: `total >= STRUCT_HEADER + 8 > 0`, so `layout` has non-zero size.
    let allocated = unsafe { std::alloc::alloc(layout) };
    if allocated.is_null() {
        crate::failure::fail_static("allocation failed");
    }
    allocated
}

/// Switches that want to see every allocation.
const STRUCT_ALLOC_HOOKS: u8 =
    crate::switches::PERF_STATS | crate::switches::ALLOC_SITES | crate::switches::RC_CHECK;

/// Whether an allocation may take a recycled block and do nothing else.
#[inline(always)]
pub(super) fn allocates_from_pool(switches: u8) -> bool {
    switches & (STRUCT_ALLOC_HOOKS | crate::switches::STRUCT_POOL) == crate::switches::STRUCT_POOL
}

/// Allocate a struct of `num_fields` words, zeroed, with one strong count and
/// no destructor. Null when it has no fields.
///
/// Nearly every call finds a recycled block of its size on this thread's
/// freelist. That path calls nothing, so it saves no registers; the rest of the
/// work is out of line.
#[no_mangle]
pub unsafe extern "C" fn pith_struct_alloc(num_fields: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_alloc::<true>(num_fields) }
}

/// `pith_struct_alloc` for generated code that stores every field right after
/// the call. The fields hold whatever the block held before.
///
/// # Safety
/// The caller must store all `num_fields` fields before anything reads the
/// struct, releases it or can switch tasks.
#[no_mangle]
pub unsafe extern "C" fn pith_struct_alloc_unset(num_fields: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_alloc::<false>(num_fields) }
}

#[inline(always)]
unsafe fn struct_alloc<const ZERO: bool>(num_fields: i64) -> i64 {
    let switches = crate::switches::get();
    if allocates_from_pool(switches)
        && (1..=STRUCT_POOL_MAX_FIELDS).contains(&num_fields)
    {
        let size = num_fields as usize * 8;
        let base = struct_pool_pop(size + STRUCT_HEADER);
        if base.is_null() {
            return struct_alloc_miss(size);
        }
        // SAFETY: `base` is an unowned block of `STRUCT_HEADER + size` bytes.
        return unsafe { struct_init::<ZERO>(base, size) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_alloc_slow(num_fields, switches) }
}

/// The rest of the common case when this thread has no block of that size, as
/// in a program that is still building what it works on.
#[inline(never)]
fn struct_alloc_miss(size: usize) -> i64 {
    let total = size + STRUCT_HEADER;
    let mut base = struct_pool_take(total);
    if base.is_null() {
        base = struct_alloc_uninit(total);
    }
    // SAFETY: `base` is an unowned block of `total` bytes.
    unsafe { struct_init::<true>(base, size) }
}

/// Every other case: a switch that watches allocations is on, the pool is off,
/// or the struct is too large for it or has no fields.

#[cold]
#[inline(never)]
unsafe fn struct_alloc_slow(num_fields: i64, switches: u8) -> i64 {
    if switches & (crate::switches::PERF_STATS | crate::switches::ALLOC_SITES) != 0 {
        struct_alloc_diagnostics(num_fields);
    }
    let Some(size) = (num_fields.max(0) as usize).checked_mul(8) else {
        struct_invalid_layout_exit();
    };
    if size == 0 {
        return 0;
    }
    let Some(total) = size.checked_add(STRUCT_HEADER) else {
        struct_invalid_layout_exit();
    };
    let pooled = struct_pool_take_raw_for(total, switches);
    // SAFETY: each block is unowned and `total` bytes long, and only the last
    // one comes zeroed.
    let ptr = unsafe {
        if !pooled.is_null() {
            struct_init::<true>(pooled, size)
        } else if size <= 256 {
            // zeroing the fields alone is cheaper than a `calloc` of a small block
            struct_init::<true>(struct_alloc_uninit(total), size)
        } else {
            struct_init::<false>(struct_alloc_zeroed(total), size)
        }
    };
    crate::share::note_owner_for(ptr, switches);
    ptr
}

/// Make a struct of the block at `base`, and answer the pointer to its fields.
///
/// A 32-byte header precedes the fields so field offsets stay where the codegen
/// baked them (offsets are relative to the returned pointer, so the header size
/// is a pure runtime detail):
///   [magic u32][strong u32][weak u32][dead u32][size u64][dtor u64]
/// This follows Rust's Rc/Weak split. `strong` counts owners; `weak` counts
/// non-owning references plus one implicit unit held collectively by the
/// strong refs. When strong hits 0 the destructor runs, the value is dead,
/// and the implicit weak is dropped; the allocation is freed only when weak
/// also hits 0, so a weak reference can always safely read the header to see
/// whether the target is still alive. dtor is a compiled destructor's
/// address (0 = none).
///
/// # Safety
/// `base` must be an unowned, 8-aligned block of `STRUCT_HEADER + size` bytes,
/// `size` a non-zero multiple of 8. Without `ZERO` the fields must be zero
/// already, or the caller must store all of them.
#[inline(always)]
unsafe fn struct_init<const ZERO: bool>(base: *mut u8, size: usize) -> i64 {
    // SAFETY: Every write stays inside the block the caller hands over.
    unsafe {
        #[cfg(target_endian = "little")]
        {
            // Pack [magic: u32, strong=1: u32] and [weak=1: u32, dead=0: u32] into two u64 stores.
            (base as *mut u64).write((STRUCT_MAGIC as u64) | (1u64 << 32));
            (base.add(STRUCT_OFF_WEAK) as *mut u64).write(1u64);
        }
        #[cfg(not(target_endian = "little"))]
        {
            (base as *mut u32).write(STRUCT_MAGIC);
            (base.add(STRUCT_OFF_STRONG) as *mut u32).write(1);
            // the implicit weak unit the strong refs hold together
            (base.add(STRUCT_OFF_WEAK) as *mut u32).write(1);
            (base.add(STRUCT_OFF_DEAD) as *mut u32).write(0);
        }
        (base.add(STRUCT_OFF_SIZE) as *mut u64).write(size as u64);
        (base.add(STRUCT_OFF_DTOR) as *mut u64).write(0);
        let fields = base.add(STRUCT_HEADER);
        if ZERO {
            // the common small structs, without a call to memset
            match size / 8 {
                1 => (fields as *mut [u64; 1]).write([0; 1]),
                2 => (fields as *mut [u64; 2]).write([0; 2]),
                3 => (fields as *mut [u64; 3]).write([0; 3]),
                4 => (fields as *mut [u64; 4]).write([0; 4]),
                _ => return struct_zero_fields(fields, size),
            }
        }
        fields as i64
    }
}

/// Zero the fields of a struct with more than four. A call of its own so that
/// the allocation fast path ends in a jump to it.
#[inline(never)]
unsafe fn struct_zero_fields(fields: *mut u8, size: usize) -> i64 {
    const FOUR: usize = 32;
    // SAFETY: Caller owns the `size` bytes at `fields`, which are more than `FOUR`.
    unsafe {
        if size <= 2 * FOUR {
            // the first four and the last four, without a call to memset
            (fields as *mut [u64; 4]).write([0; 4]);
            (fields.add(size - FOUR) as *mut [u64; 4]).write([0; 4]);
        } else {
            std::ptr::write_bytes(fields, 0, size);
        }
    }
    fields as i64
}

/// The counters and the allocation census for one struct allocation, kept
/// off the allocation path, which runs once per struct.
#[cold]
#[inline(never)]
fn struct_alloc_diagnostics(num_fields: i64) {
    let bucket = num_fields.clamp(0, 16) as usize;
    if crate::perf_stats_enabled() {
        crate::perf_record2(&crate::PERF_STRUCT_ALLOCS, 1, &crate::perf::PERF_STRUCT_FIELDS[bucket], 1);
    }
    crate::alloc_sites::record(crate::alloc_sites::STRUCT_KINDS[bucket]);
}

pub const STRUCT_MAGIC: u32 = 0x50535452; // "PSTR"
pub const STRUCT_HEADER: usize = 32;
/// The most fields a struct can have for its block to be recycled.
pub const STRUCT_POOL_MAX_FIELDS: i64 = ((STRUCT_POOL_MAX_TOTAL - STRUCT_HEADER) / 8) as i64;
/// The header codegen writes for a box it builds in a stack slot (the ir's
/// `tuple_stack`), the same words `pith_struct_alloc` writes: magic, one strong
/// count, the implicit weak unit, the payload size, and no destructor. The
/// box is never released; its function's cleanup drops what it holds.
pub const STRUCT_STRONG_OFFSET: i32 = STRUCT_OFF_STRONG as i32;
pub const STRUCT_WEAK_OFFSET: i32 = STRUCT_OFF_WEAK as i32;
pub const STRUCT_DEAD_OFFSET: i32 = STRUCT_OFF_DEAD as i32;
pub const STRUCT_SIZE_OFFSET: i32 = STRUCT_OFF_SIZE as i32;
pub const STRUCT_DTOR_OFFSET: i32 = STRUCT_OFF_DTOR as i32;

// header field offsets within the base allocation
pub(super) const STRUCT_OFF_STRONG: usize = 4;
pub(super) const STRUCT_OFF_WEAK: usize = 8;
const STRUCT_OFF_DEAD: usize = 12;
const STRUCT_OFF_SIZE: usize = 16;
const STRUCT_OFF_DTOR: usize = 24;

/// Typed view of the 32-byte header sitting immediately before a struct's fields.
/// Atomic fields allow concurrent access through shared `&StructHeader` borrows
/// scoped tightly to [`with_struct_header_for`].
#[repr(C)]
pub(super) struct StructHeader {
    magic: u32,
    pub(super) strong: AtomicU32,
    pub(super) weak: AtomicU32,
    pub(super) flags: AtomicU32,
    size: u64,
    dtor: AtomicU64,
}

const _: () = {
    assert!(std::mem::size_of::<StructHeader>() == STRUCT_HEADER);
    assert!(std::mem::align_of::<StructHeader>() == 8);
    assert!(std::mem::offset_of!(StructHeader, magic) == 0);
    assert!(std::mem::offset_of!(StructHeader, strong) == STRUCT_OFF_STRONG);
    assert!(std::mem::offset_of!(StructHeader, weak) == STRUCT_OFF_WEAK);
    assert!(std::mem::offset_of!(StructHeader, flags) == STRUCT_OFF_DEAD);
    assert!(std::mem::offset_of!(StructHeader, size) == STRUCT_OFF_SIZE);
    assert!(std::mem::offset_of!(StructHeader, dtor) == STRUCT_OFF_DTOR);
};

// the dead flag must be an atomic like its neighbors: structs cross task (and
// therefore worker-thread) boundaries, so the last strong owner can set it on
// one thread while a weak reference reads it on another. the release store
// pairs with the acquire load in `pith_struct_weak_load`, so a reader that
// observes the value as dead also observes everything the destructor did.
//
// the word is a bitfield now, so every reader and writer must be bit-aware:
// bit 0 is the death flag, bit 1 marks the struct as sitting in the cycle
// collector's suspect buffer. death is fetch_or, not a plain store, so it
// cannot erase a concurrent buffering; the alive test is `& STRUCT_DEAD_BIT`,
// never `!= 0`.
pub(crate) const STRUCT_DEAD_BIT: u32 = 1;
/// the strong count a struct's destructor runs under (see `struct_release`).
/// far above any real count, so `weak_upgrade` reads it as dying: the
/// destructor's own balanced retains and releases move it by a few at most.
pub const STRUCT_DTOR_GUARD: u32 = 1 << 31;
pub(crate) const STRUCT_BUFFERED_BIT: u32 = 2;
/// Set once the struct can be reached from more than one task (see
/// `share.rs`); until then its counts are updated with plain loads and stores.
pub(crate) const STRUCT_SHARED_BIT: u32 = 4;
/// Where codegen finds a struct's header words, from the pointer it holds:
/// magic (`-32`), strong count (`-28`), flags (`-20`), and destructor (`-8`).
/// Inline fast paths test magic/flags/strong directly before falling back.
pub const STRUCT_MAGIC_FROM_DATA: i32 = -(STRUCT_HEADER as i32);
pub const STRUCT_STRONG_FROM_DATA: i32 = STRUCT_OFF_STRONG as i32 - STRUCT_HEADER as i32;
pub const STRUCT_FLAGS_FROM_DATA: i32 = STRUCT_OFF_DEAD as i32 - STRUCT_HEADER as i32;
pub const STRUCT_DTOR_FROM_DATA: i32 = STRUCT_OFF_DTOR as i32 - STRUCT_HEADER as i32;
pub const STRUCT_SHARED_MASK: u32 = STRUCT_SHARED_BIT;
/// The dead bit in the same word, which a quarantine build tests before a
/// field read (see `quarantine.rs`).
pub const STRUCT_DEAD_MASK: u32 = STRUCT_DEAD_BIT;

/// Add one to a struct count. A struct only one task can reach needs no
/// locked instruction.
#[inline(always)]
pub(super) fn count_up(count: &AtomicU32, local: bool) {
    if local {
        count.store(count.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    } else {
        count.fetch_add(1, Ordering::Relaxed);
    }
}

/// Subtract one from a struct count and return what it held before. The
/// shared form releases, so the owner that takes the count to zero sees
/// every earlier owner's writes once it fences.
#[inline(always)]
fn count_down(count: &AtomicU32, local: bool) -> u32 {
    if local {
        let held = count.load(Ordering::Relaxed);
        count.store(held.wrapping_sub(1), Ordering::Relaxed);
        held
    } else {
        count.fetch_sub(1, Ordering::Release)
    }
}

impl StructHeader {
    /// Whether this struct's counts are plain: local counts are on and nothing
    /// has marked the struct shared. `switches` is the caller's copy of
    /// `switches::get()`, so a count path reads the switch byte once.
    #[inline(always)]
    pub(super) fn is_local(&self, switches: u8) -> bool {
        switches & crate::switches::LOCAL_COUNTS != 0
            && self.flags.load(Ordering::Relaxed) & STRUCT_SHARED_BIT == 0
    }

    /// Under quarantine, a count operation on a struct whose value already died
    /// is reported, the same as one on a freed struct.
    #[inline(always)]
    fn quarantine_check_alive(&self, op: crate::quarantine::Op) {
        if crate::quarantine::on() && self.flags.load(Ordering::Acquire) & STRUCT_DEAD_BIT != 0 {
            crate::quarantine::dead_struct(op);
        }
    }

    /// Drop one unit of weak and answer whether this dropped the last hold on
    /// the header. The caller frees the header after the `&StructHeader` borrow
    /// ends so magic scrubbing and deallocation never alias a live reference.
    #[inline(always)]
    pub(super) fn drop_weak_count_for<const HOOKED: bool>(&self, ptr: i64, switches: u8) -> bool {
        if self.is_local(switches) {
            if HOOKED {
                crate::share::check_local(switches, ptr, "weak release");
            }
            return count_down(&self.weak, true) == 1;
        }
        // a count of one is ours alone: a new weak reference is made only from a
        // strong or a weak one, and there is neither, so the drop needs no
        // read-modify-write. the acquire load pairs with the release decrements
        // of the holders that went before.
        if self.weak.load(Ordering::Acquire) != 1 {
            if self.weak.fetch_sub(1, Ordering::Release) != 1 {
                return false;
            }
            acquire_last_count!(self.weak);
        }
        true
    }

    #[inline(always)]
    pub(super) fn drop_weak_count(&self, ptr: i64, switches: u8) -> bool {
        self.drop_weak_count_for::<true>(ptr, switches)
    }
}

/// Validate `ptr` as a struct handle for `op` and borrow its header for the
/// duration of `f`. A count path that already knows quarantine is off passes
/// `REPORT = false` and skips the freed-magic test.
#[inline(always)]
pub(super) unsafe fn with_struct_header_for<const REPORT: bool, R>(
    ptr: i64,
    op: crate::quarantine::Op,
    f: impl FnOnce(&StructHeader) -> R,
) -> Option<R> {
    // Reject the null page (`0..4096`) matching codegen's `handle_is_addressable`
    // floor so small aligned integers in `32..4096` can never dereference unmapped
    // low addresses.
    const MIN_STRUCT_ADDR: usize = if STRUCT_HEADER > 4096 {
        STRUCT_HEADER
    } else {
        4096
    };
    let addr = ptr as usize;
    if addr < MIN_STRUCT_ADDR || addr % 8 != 0 {
        return None;
    }
    let base = (addr - STRUCT_HEADER) as *const StructHeader;
    // SAFETY: `ptr` is outside the null page (`>= 4096.max(STRUCT_HEADER)`) and 8-aligned; read magic at offset 0.
    let magic = unsafe { std::ptr::addr_of!((*base).magic).read() };
    if magic != STRUCT_MAGIC {
        if REPORT {
            // SAFETY: `base` is only used as a lookup key in quarantine reporting.
            unsafe { crate::quarantine::miss(magic, std::ptr::addr_of!((*base).magic), op) };
        }
        return None;
    }
    // SAFETY: Magic matched `STRUCT_MAGIC`; caller keeps the header live for `f`.
    let header = unsafe { &*base };
    Some(f(header))
}

#[inline(always)]
pub(super) unsafe fn with_struct_header<R>(ptr: i64, f: impl FnOnce(&StructHeader) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_struct_header_for::<true, R>(ptr, crate::quarantine::Op::Use, f) }
}

/// Whether the struct at `ptr` is marked shared. False for anything that is
/// not a live struct.
pub(crate) unsafe fn struct_is_shared(ptr: i64) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_struct_header(ptr, |h| h.flags.load(Ordering::Relaxed) & STRUCT_SHARED_BIT != 0) }
        .unwrap_or(false)
}

fn mark_struct_shared_impl(h: &StructHeader) -> bool {
    let prev = h.flags.fetch_or(STRUCT_SHARED_BIT, Ordering::Release);
    // Always set STRUCT_SHARED_BIT (even on a dead weak header so cross-thread
    // weak ops stay atomic), but only return `true` to traverse children when
    // the struct was newly marked AND is still alive (not dead/destroying), so
    // `share.rs` never invokes a tracer on freed or poisoned field slots.
    prev & (STRUCT_SHARED_BIT | STRUCT_DEAD_BIT) == 0
        && h.strong.load(Ordering::Acquire) < STRUCT_DTOR_GUARD
}

/// Mark the struct at `ptr` shared; true when this call set the mark.
pub(crate) unsafe fn struct_mark_shared(ptr: i64) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_struct_header(ptr, mark_struct_shared_impl) }.unwrap_or(false)
}

/// `struct_free_header` with quarantine read from `switches`. The quarantine
/// copy stays out of line, so the free path stays small enough to inline.
pub(super) unsafe fn struct_free_header_for(ptr: i64, switches: u8) {
    if switches & crate::switches::QUARANTINE != 0 {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { struct_free_header_quarantined(ptr) };
    } else {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { struct_free_header::<false>(ptr, switches) };
    }
}

#[cold]
#[inline(never)]
unsafe fn struct_free_header_quarantined(ptr: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_free_header::<true>(ptr, crate::switches::QUARANTINE) };
}

#[inline(always)]
pub(super) unsafe fn free_struct_header_if<const HOOKED: bool>(ptr: i64, switches: u8) {
    if HOOKED {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { struct_free_header_for(ptr, switches) };
    } else {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { struct_free_header::<false>(ptr, switches) };
    }
}

/// Scrub and free (or pool) a struct header nothing references any more, or
/// keep it poisoned under quarantine. A release that knows quarantine is off
/// takes the `false` copy and pays nothing for it.
#[inline(always)]
unsafe fn struct_free_header<const QUARANTINE: bool>(ptr: i64, switches: u8) {
    if QUARANTINE || switches & crate::switches::RC_CHECK != 0 {
        crate::share::forget_owner(ptr);
    }
    let base = (ptr as usize - STRUCT_HEADER) as *mut u8;
    // SAFETY: Sole owner of `base`; read the recorded field byte size.
    let size = unsafe { (base.add(STRUCT_OFF_SIZE) as *const u64).read() as usize };
    let total = size + STRUCT_HEADER;
    if QUARANTINE {
        // SAFETY: Sole owner; poison and mark the full `total`-byte block.
        unsafe { crate::quarantine::bury_now(base, total, base as *mut u32, crate::quarantine::Kind::Struct) };
        return;
    }
    // scrub the magic so any stale pointer fails the check
    // SAFETY: Sole owner and no `&StructHeader` borrow is live.
    unsafe { (base as *mut u32).write(0) };
    // keep the block on the per-thread freelist when it fits; otherwise free it.
    // SAFETY: Sole owner; `base` was allocated with `pith_layout(total, 8)`.
    if !unsafe { struct_pool_return_for(base, total, switches) } {
        // SAFETY: Matches the allocation layout from `pith_struct_alloc`.
        unsafe { std::alloc::dealloc(base, pith_layout(total, 8)) };
    }
}
/// The struct check generated code makes under quarantine before it touches
/// a field (see `quarantine::pith_quarantine_check_struct`).
pub(crate) unsafe fn quarantine_check_struct(ptr: i64) {
    // SAFETY: Preconditions forwarded from generated code under quarantine.
    let dead = unsafe { with_struct_header(ptr, |h| h.flags.load(Ordering::Acquire) & STRUCT_DEAD_BIT != 0) };
    if dead == Some(true) {
        crate::quarantine::dead_struct(crate::quarantine::Op::Use);
    }
}

/// Attach a compiled destructor to a struct: called with the struct
/// pointer at its final release, before the memory is freed.
///
/// # Safety
/// ptr must be a pith_struct_alloc result; dtor a compiled fn(i64).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_set_dtor(ptr: i64, dtor: i64) {
    // generated code sets the destructor on a struct it has just allocated,
    // or on an optional shell a runtime call has just returned, so the struct
    // cannot have been freed yet. skipping the quarantine report keeps this
    // path free of a stack frame.
    // SAFETY: `ptr` is validated by `with_struct_header_for` before storing `dtor`.
    unsafe { with_struct_header_for::<false, _>(ptr, crate::quarantine::Op::Use, |h| h.dtor.store(dtor as u64, Ordering::Relaxed)) };
}

/// One more owner of this struct.
///
/// # Safety
/// ptr must be a pith_struct_alloc result or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_retain(ptr: i64) {
    let switches = crate::switches::get();
    if switches & STRUCT_RETAIN_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_retain_hooked(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_retain::<false>(ptr, switches) };
}

// the switches that add work to a struct retain. with none of them on, the
// retain calls nothing and needs no stack frame; the copy that counts and
// checks lives out of line, so its calls cost the plain path nothing.
const STRUCT_RETAIN_HOOKS: u8 =
    crate::switches::PERF_STATS | crate::switches::RC_CHECK | crate::switches::QUARANTINE;

#[cold]
#[inline(never)]
unsafe fn struct_retain_hooked(ptr: i64, switches: u8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_retain::<true>(ptr, switches) };
}

#[inline(always)]
fn struct_retain_impl<const HOOKED: bool>(h: &StructHeader, ptr: i64, switches: u8) {
    if HOOKED {
        h.quarantine_check_alive(crate::quarantine::Op::Retain);
    }
    let flags = h.flags.load(Ordering::Relaxed);
    // a backstop: a value already destroyed is never revived. every weak
    // read takes its count through `weak_upgrade`, so nothing should
    // retain a dead struct; one that does gets no count, and its matching
    // release lands on the over-release guard in `struct_release`.
    if flags & STRUCT_DEAD_BIT != 0 {
        return;
    }
    let local = switches & crate::switches::LOCAL_COUNTS != 0 && flags & STRUCT_SHARED_BIT == 0;
    if HOOKED && local {
        crate::share::check_local(switches, ptr, "retain");
    }
    let prev = if local {
        let cur = h.strong.load(Ordering::Relaxed);
        if cur == STRUCT_DTOR_GUARD - 1 || cur == u32::MAX {
            runtime_fatal!("struct strong reference count overflow");
        }
        h.strong.store(cur + 1, Ordering::Relaxed);
        cur
    } else {
        let cur = h.strong.fetch_add(1, Ordering::Relaxed);
        if cur == STRUCT_DTOR_GUARD - 1 || cur == u32::MAX {
            runtime_fatal!("struct strong reference count overflow");
        }
        cur
    };
    let _ = prev;
}

#[inline(always)]
unsafe fn struct_retain<const HOOKED: bool>(ptr: i64, switches: u8) {
    if HOOKED {
        crate::perf::count_rc_op(switches, crate::perf::RC_STRUCT_RETAIN);
    }
    // SAFETY: `ptr` is validated by `with_struct_header_for` before bumping its count.
    unsafe { with_struct_header_for::<HOOKED, _>(ptr, crate::quarantine::Op::Retain, |h| struct_retain_impl::<HOOKED>(h, ptr, switches)) };
}

/// The number of strong owners this struct has right now; 0 for a pointer
/// that is not a live struct. A caller that holds one count and reads 1 is
/// the sole owner: nobody else can retain a value they have no reference
/// to, so the answer stays true until the caller itself hands the value on.
/// A caller that reads more than 1 may already be stale (another owner may
/// release in the meantime), which is the safe direction for the one use
/// this has: deciding whether a destructor-less box's payload may be
/// dropped explicitly before the box is released.
///
/// # Safety
/// ptr must be a pith_struct_alloc result, 0, or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_strong_count(ptr: i64) -> i64 {
    // SAFETY: `ptr` is validated by `with_struct_header` before loading its strong count.
    unsafe { with_struct_header(ptr, |h| h.strong.load(Ordering::Acquire) as i64) }.unwrap_or(0)
}

#[inline(always)]
pub(crate) unsafe fn retain_struct_for(ptr: i64, switches: u8) {
    if switches & STRUCT_RETAIN_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_retain_hooked(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_retain::<false>(ptr, switches) };
}

#[inline(always)]
pub(crate) unsafe fn release_struct_for(ptr: i64, switches: u8) {
    if switches & STRUCT_RELEASE_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_release_hooked::<true>(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_release::<false, true>(ptr, switches) };
}

/// Drop one owner; the last strong release runs the destructor (releasing the
/// struct's rc fields), marks the value dead, and drops the implicit weak
/// unit, which frees the allocation unless a weak reference still holds it.
///
/// Internal Rust entrypoint without an `extern "C"` nounwind barrier so
/// `catch_unwind` around task/TLS teardown can contain panicking destructors.
///
/// # Safety
/// ptr must be a pith_struct_alloc result or garbage (magic-checked).
#[inline(always)]
pub(crate) unsafe fn release_struct(ptr: i64) {
    let switches = crate::switches::get();
    // SAFETY: Preconditions forwarded from caller.
    unsafe { release_struct_for(ptr, switches) };
}

/// Drop one owner; the last strong release runs the destructor (releasing the
/// struct's rc fields), marks the value dead, and drops the implicit weak
/// unit, which frees the allocation unless a weak reference still holds it.
///
/// # Safety
/// ptr must be a pith_struct_alloc result or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_release(ptr: i64) {
    let switches = crate::switches::get();
    if switches & STRUCT_RELEASE_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_release_hooked::<false>(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_release::<false, false>(ptr, switches) };
}

/// Finish the last strong release of a struct after its destructor has already
/// run, or when a sole-owner release without a destructor cannot push the block
/// back into the thread-local pool. Never restores `strong = 1`, so live weak
/// references cannot transiently upgrade a dying struct.
///
/// # Safety
/// `ptr` must be a `pith_struct_alloc` result whose last strong owner has
/// already run any destructor (or 0/garbage, magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_release_after_dtor(ptr: i64) {
    let switches = crate::switches::get();
    if switches & STRUCT_RELEASE_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_release_after_dtor_hooked(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_release_after_dtor::<false>(ptr, switches) };
}

#[cold]
#[inline(never)]
unsafe fn struct_release_after_dtor_hooked(ptr: i64, switches: u8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_release_after_dtor::<true>(ptr, switches) };
}

#[inline(always)]
unsafe fn struct_release_after_dtor<const HOOKED: bool>(ptr: i64, switches: u8) {
    // SAFETY: `ptr` is validated by `with_struct_header_for` before finishing the release,
    // and the caller already relinquished the last strong count and ran any destructor.
    let should_free = unsafe {
        with_struct_header_for::<HOOKED, _>(ptr, crate::quarantine::Op::Release, |h| {
            struct_release_finish::<HOOKED>(h, ptr, switches)
        })
    };
    if should_free == Some(true) {
        // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
        unsafe { free_struct_header_if::<HOOKED>(ptr, switches) };
    }
}

// the switches that add work to a struct release, kept out of line for the
// same reason as the retain's
const STRUCT_RELEASE_HOOKS: u8 = crate::switches::PERF_STATS
    | crate::switches::RC_CHECK
    | crate::switches::CYCLE_GC
    | crate::switches::QUARANTINE;

#[cold]
#[inline(never)]
unsafe fn struct_release_hooked<const UNWINDABLE: bool>(ptr: i64, switches: u8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_release::<true, UNWINDABLE>(ptr, switches) };
}

enum StructReleaseStep {
    Keep,
    FreeNow,
    RunDtor(u64),
}

/// Tail of the last strong release after any destructor has run. Returns `true`
/// when the caller must free the header once the `&StructHeader` borrow ends.
#[inline(always)]
unsafe fn struct_release_finish<const HOOKED: bool>(h: &StructHeader, ptr: i64, switches: u8) -> bool {
    if HOOKED {
        crate::perf_count(&crate::PERF_STRUCT_FREES, 1);
    }
    // with only the implicit weak unit left, nothing can read the dead flag,
    // so the header is freed without setting it. a destructor that made a
    // weak reference, or a suspect buffer holding one, keeps the full path.
    if h.weak.load(Ordering::Acquire) == 1 {
        return true;
    }
    // the value is now dead; a weak read after this returns none. the release
    // ordering publishes the destructor's writes to any thread whose weak load
    // sees the flag. fetch_or rather than a store so a concurrently-set
    // buffered bit survives. then drop the implicit weak unit, which frees the
    // header if no weak refs remain. for a buffered struct the suspect
    // buffer's weak count keeps the header alive past this point.
    if HOOKED && crate::quarantine::on() {
        // a weak reference keeps the header, but the fields were released:
        // poison them so a read through a stale pointer cannot pass for data
        // SAFETY: Fields at `ptr..ptr+h.size` sit after `StructHeader` and have no strong owners left.
        unsafe { std::ptr::write_bytes(ptr as *mut u8, crate::quarantine::POISON, h.size as usize) };
    }
    h.flags.fetch_or(STRUCT_DEAD_BIT, Ordering::Release);
    h.drop_weak_count(ptr, switches)
}

#[inline(always)]
unsafe fn struct_release_step<const HOOKED: bool>(
    h: &StructHeader,
    ptr: i64,
    switches: u8,
) -> StructReleaseStep {
    if HOOKED {
        h.quarantine_check_alive(crate::quarantine::Op::Release);
    }
    // Only a thread-local struct can take the lock-free `sole` shortcut: for a
    // shared struct, `strong` and `weak` are separate AtomicU32 words, so a
    // concurrent `weak_upgrade` (strong 1->2) + `weak_release` (weak 2->1)
    // between the two loads would let this thread free a live struct.
    let local = h.is_local(switches);
    if HOOKED && local {
        crate::share::check_local(switches, ptr, "release");
    }
    let sole = local
        && h.strong.load(Ordering::Relaxed) == 1
        && h.weak.load(Ordering::Relaxed) == 1;
    if HOOKED && sole {
        crate::perf::count_rc_op(switches, crate::perf::RC_STRUCT_SOLE_RELEASE);
    }
    if !sole {
        // cycle-gc suspect hook, placed before our count is given up rather
        // than in the prev > 1 arm below. the ordering is load-bearing: while
        // we still hold a strong count the header cannot be freed, so the
        // buffered bit and the buffer's weak retain land on live memory.
        // after the fetch_sub a concurrent owner can finish the whole death
        // path, including the weak drop that frees the header, under the
        // hook's feet. if other owners release between this load and our
        // decrement, the struct simply dies buffered, which the death path
        // below already supports.
        if HOOKED && switches & crate::switches::CYCLE_GC != 0 && h.strong.load(Ordering::Relaxed) > 1 {
            // SAFETY: Caller still holds a strong count on `ptr`, matching `h`.
            unsafe { maybe_suspect_struct(ptr, h) };
        }
        let prev = count_down(&h.strong, local);
        if prev > 1 {
            return StructReleaseStep::Keep;
        }
        if prev == 0 {
            if HOOKED {
                crate::quarantine::over_release(crate::quarantine::Kind::Struct);
            }
            // over-release: restore and leave the object alone
            h.strong.fetch_add(1, Ordering::Relaxed);
            return StructReleaseStep::Keep;
        }
        acquire_last_count!(h.strong);
    }
    let dtor = h.dtor.load(Ordering::Relaxed);
    if dtor != 0 {
        // a destructor may run user code: a `Drop` method that binds `self`
        // or passes it along, which retains and releases the value. with the
        // count sitting at zero, that release would come back through here
        // and run the destructor a second time. so the body runs under a
        // guard count, as the cycle collector's teardown does: every pair
        // inside it balances back to the guard, and no release inside can
        // reach zero. the value is freed below whatever the count reads
        // afterwards, which is sound because the checker refuses a `drop`
        // that lets `self` escape (E318).
        //
        // the guard is `STRUCT_DTOR_GUARD` rather than one, so a weak upgrade
        // racing the destructor can tell it from a live count and refuse it.
        // the release store pairs with the acquire loads in `weak_upgrade`.
        h.strong.store(STRUCT_DTOR_GUARD, Ordering::Release);
        return StructReleaseStep::RunDtor(dtor);
    }
    if !HOOKED && sole {
        // `sole` already proved local && strong == 1 && weak == 1, with no dtor.
        return StructReleaseStep::FreeNow;
    }
    // SAFETY: Last strong release on `ptr`, matching `h`, with no destructor.
    if unsafe { struct_release_finish::<HOOKED>(h, ptr, switches) } {
        StructReleaseStep::FreeNow
    } else {
        StructReleaseStep::Keep
    }
}

#[inline(always)]
unsafe fn struct_release<const HOOKED: bool, const UNWINDABLE: bool>(ptr: i64, switches: u8) {
    if HOOKED {
        crate::perf::count_rc_op(switches, crate::perf::RC_STRUCT_RELEASE);
    }
    // SAFETY: `ptr` is validated by `with_struct_header_for` before decrementing its count.
    let Some(step) = (unsafe { with_struct_header_for::<HOOKED, _>(ptr, crate::quarantine::Op::Release, |h| struct_release_step::<HOOKED>(h, ptr, switches)) }) else {
        return;
    };
    match step {
        StructReleaseStep::Keep => {}
        StructReleaseStep::FreeNow => {
            // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
            unsafe { free_struct_header_if::<HOOKED>(ptr, switches) };
        }
        StructReleaseStep::RunDtor(dtor) => {
            if UNWINDABLE {
                // Only runs on panic unwind; the normal return path forgets the
                // guard and finishes inline, avoiding a `drop_in_place` call on
                // every struct destruction.
                struct FinishGuard<const HOOKED: bool> {
                    ptr: i64,
                    switches: u8,
                }
                impl<const HOOKED: bool> Drop for FinishGuard<HOOKED> {
                    #[cold]
                    #[inline(never)]
                    fn drop(&mut self) {
                        let base = (self.ptr as usize - STRUCT_HEADER) as *const StructHeader;
                        // SAFETY: The implicit weak unit keeps the header alive across `f(ptr)`.
                        let should_free = unsafe {
                            struct_release_finish::<HOOKED>(&*base, self.ptr, self.switches)
                        };
                        if should_free {
                            // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
                            unsafe { free_struct_header_if::<HOOKED>(self.ptr, self.switches) };
                        }
                    }
                }
                let finish = FinishGuard::<HOOKED> { ptr, switches };
                // SAFETY: Header's `dtor` slot was written by `pith_struct_set_dtor` with a compiled `extern "C"` fn(i64).
                // panic-guard: calling a compiler-emitted struct destructor from its header slot.
                let f: unsafe extern "C-unwind" fn(i64) = unsafe { std::mem::transmute(dtor as usize) };
                // SAFETY: `dtor` is the compiled destructor for `ptr`, running under `STRUCT_DTOR_GUARD`.
                unsafe { f(ptr) };
                // panic-guard: guard only owns unwind cleanup; normal return runs the exact same header release inline immediately below.
                std::mem::forget(finish);
                let base = (ptr as usize - STRUCT_HEADER) as *const StructHeader;
                // SAFETY: The implicit weak unit keeps the header alive across `f(ptr)`.
                let should_free = unsafe { struct_release_finish::<HOOKED>(&*base, ptr, switches) };
                if should_free {
                    // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
                    unsafe { free_struct_header_if::<HOOKED>(ptr, switches) };
                }
            } else {
                // SAFETY: Header's `dtor` slot was written by `pith_struct_set_dtor` with a compiled `extern "C"` fn(i64).
                // panic-guard: calling a compiler-emitted struct destructor from its header slot.
                let f: unsafe extern "C" fn(i64) = unsafe { std::mem::transmute(dtor as usize) };
                // SAFETY: `dtor` is the compiled destructor for `ptr`, running under `STRUCT_DTOR_GUARD`.
                unsafe { f(ptr) };
                let base = (ptr as usize - STRUCT_HEADER) as *const StructHeader;
                // SAFETY: The implicit weak unit keeps the header alive across `f(ptr)`.
                let should_free = unsafe { struct_release_finish::<HOOKED>(&*base, ptr, switches) };
                if should_free {
                    // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
                    unsafe { free_struct_header_if::<HOOKED>(ptr, switches) };
                }
            }
        }
    }
}

/// Mark a struct as a cycle suspect: set the buffered bit, take the weak
/// count the buffer owns, and hand the pointer to the buffer. Only the
/// thread that flips the bit pushes, so many racing releases buffer once.
/// The caller still holds a strong count, so the header is alive throughout.
#[cold]
#[inline(never)]
unsafe fn maybe_suspect_struct(ptr: i64, h: &StructHeader) {
    if h.flags.fetch_or(STRUCT_BUFFERED_BIT, Ordering::Relaxed) & STRUCT_BUFFERED_BIT != 0 {
        return; // already buffered
    }
    h.weak.fetch_add(1, Ordering::Relaxed);
    // SAFETY: Caller holds a strong count on `ptr`, buffered bit is set, and buffer owns a weak count.
    unsafe { crate::cycle::cycle_suspect(ptr as usize, crate::child_kind::STRUCT) };
}

/// Drop a struct's buffered mark (overflow, or a collector drain). The
/// caller drops the buffer's weak count separately; magic-checked so a
/// header that is already gone is a no-op.
pub(crate) unsafe fn cycle_clear_struct_buffered(ptr: i64) {
    // SAFETY: Preconditions forwarded from cycle collector.
    unsafe { with_struct_header(ptr, |h| h.flags.fetch_and(!STRUCT_BUFFERED_BIT, Ordering::Relaxed)) };
}

// --- collector-facing struct accessors --------------------------------------
//
// like the closure accessors above: the collection pass holds the world
// stopped, so these use relaxed reads, and every one magic-checks so a bad
// pointer degrades to None or a no-op.

/// `Some(true)` for a live struct, `Some(false)` for one whose value died
/// (or is mid-destructor under `STRUCT_DTOR_GUARD`) while its header is still
/// held, `None` when the pointer is not a struct header at all.
pub(crate) unsafe fn cycle_struct_alive(ptr: i64) -> Option<bool> {
    // SAFETY: Preconditions forwarded from cycle collector.
    unsafe {
        with_struct_header(ptr, |h| {
            if h.flags.load(Ordering::Relaxed) & STRUCT_DEAD_BIT != 0 {
                return false;
            }
            let s = h.strong.load(Ordering::Relaxed);
            s > 0 && s < STRUCT_DTOR_GUARD
        })
    }
}

fn live_struct_strong_count(h: &StructHeader) -> Option<u32> {
    if h.flags.load(Ordering::Relaxed) & STRUCT_DEAD_BIT != 0 {
        return None;
    }
    let s = h.strong.load(Ordering::Relaxed);
    if s == 0 || s >= STRUCT_DTOR_GUARD {
        return None;
    }
    Some(s)
}

/// The struct's current strong count, or `None` for a dead value or a
/// non-struct pointer. The collector must never seed a graph node from a
/// dead value.
pub(crate) unsafe fn cycle_struct_strong_count(ptr: i64) -> Option<u32> {
    // SAFETY: Preconditions forwarded from cycle collector.
    unsafe { with_struct_header(ptr, live_struct_strong_count) }.flatten()
}

/// The compiled destructor in the header's dtor slot, or 0 for none (a
/// dtor-less box is a leaf to the collector: no rc children to walk).
pub(crate) unsafe fn cycle_struct_dtor_slot(ptr: i64) -> u64 {
    // SAFETY: Preconditions forwarded from cycle collector / share walk.
    unsafe { with_struct_header(ptr, |h| h.dtor.load(Ordering::Relaxed)) }.unwrap_or(0)
}

/// Add `delta` to the strong count: the collector's teardown guard.
pub(crate) unsafe fn cycle_struct_guard_strong(ptr: i64, delta: u32) {
    // SAFETY: Preconditions forwarded from cycle collector.
    unsafe { with_struct_header(ptr, |h| h.strong.fetch_add(delta, Ordering::Relaxed)) };
}

/// Run a garbage struct's destructor: the same body the last strong release
/// would have run, releasing every field the struct owns.
pub(crate) unsafe fn cycle_struct_run_dtor(ptr: i64) {
    // SAFETY: Preconditions forwarded from cycle collector.
    let Some(dtor) = (unsafe { with_struct_header(ptr, |h| h.dtor.load(Ordering::Relaxed)) }) else {
        return;
    };
    if dtor != 0 {
        // SAFETY: Header's `dtor` slot was written by `pith_struct_set_dtor` with a compiled `extern "C" fn(i64)`.
        // panic-guard: calling a compiler-emitted struct destructor from its header slot.
        let f: unsafe extern "C" fn(i64) = unsafe { std::mem::transmute(dtor as usize) };
        // SAFETY: `dtor` is the compiled destructor for `ptr`, invoked under collector guard.
        unsafe { f(ptr) };
    }
}

fn mark_dead_and_drop_weak(h: &StructHeader, ptr: i64, switches: u8) -> bool {
    crate::perf_count(&crate::PERF_STRUCT_FREES, 1);
    h.flags.fetch_or(STRUCT_DEAD_BIT, Ordering::Release);
    h.drop_weak_count(ptr, switches)
}

/// Free a garbage struct's shell: the tail of `pith_struct_release` minus
/// the destructor, which `cycle_struct_run_dtor` already ran. Marks the
/// value dead (weak reads answer none from here on) and drops the implicit
/// weak unit, so outstanding weak references keep holding the header exactly
/// as they would after a normal death.
pub(crate) unsafe fn cycle_struct_free_dead(ptr: i64) {
    let switches = crate::switches::get();
    // SAFETY: Preconditions forwarded from cycle collector.
    let should_free = unsafe { with_struct_header(ptr, |h| mark_dead_and_drop_weak(h, ptr, switches)) };
    if should_free == Some(true) {
        // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
        unsafe { struct_free_header_for(ptr, switches) };
    }
}

#[cfg(test)]
pub(crate) unsafe fn struct_dead_word_for_tests(ptr: i64) -> u32 {
    // SAFETY: Preconditions forwarded from test caller.
    unsafe { with_struct_header(ptr, |h| h.flags.load(Ordering::Relaxed)) }.unwrap_or(u32::MAX)
}

#[cfg(test)]
pub(crate) unsafe fn struct_weak_count_for_tests(ptr: i64) -> u32 {
    // SAFETY: Preconditions forwarded from test caller.
    unsafe { with_struct_header(ptr, |h| h.weak.load(Ordering::Relaxed)) }.unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_core::struct_weak::{
        pith_struct_weak_release, pith_struct_weak_retain, pith_struct_weak_upgrade,
    };

    #[test]
    fn release_after_dtor_with_live_weak_ref_never_upgrades_and_frees_on_weak_drop() {
        unsafe {
            let s = pith_struct_alloc(4);
            assert_ne!(s, 0);
            pith_struct_weak_retain(s);
            assert_eq!(struct_weak_count_for_tests(s), 2);

            // Simulate `@pith.struct_release_last` after `run_dtor`: `strong == STRUCT_DTOR_GUARD`.
            let base = (s as usize - STRUCT_HEADER) as *const StructHeader;
            (*base).strong.store(STRUCT_DTOR_GUARD, Ordering::Release);
            assert_eq!(pith_struct_weak_upgrade(s), 0);

            // Finishing the release marks the struct dead and drops the implicit weak unit
            // without restoring `strong = 1`.
            pith_struct_release_after_dtor(s);
            assert_ne!(struct_dead_word_for_tests(s) & STRUCT_DEAD_BIT, 0);
            assert_eq!(struct_weak_count_for_tests(s), 1);
            assert_eq!(pith_struct_weak_upgrade(s), 0);

            // Dropping the last live weak ref frees the header and scrubs magic.
            pith_struct_weak_release(s);
            assert_eq!(struct_weak_count_for_tests(s), u32::MAX);
            assert_eq!(pith_struct_weak_upgrade(s), 0);
        }
    }

    #[test]
    fn release_after_dtor_frees_large_unpooled_struct_and_ignores_invalid_pointers() {
        unsafe {
            let large_fields = STRUCT_POOL_MAX_FIELDS + 4;
            let s = pith_struct_alloc(large_fields);
            assert_ne!(s, 0);
            pith_struct_release_after_dtor(s);
            assert_eq!(struct_weak_count_for_tests(s), u32::MAX);

            for bad in [0i64, 8, 64, 4088] {
                pith_struct_release_after_dtor(bad);
            }
        }
    }

    #[test]
    fn release_after_dtor_blocks_concurrent_weak_upgrades_across_threads() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        for _ in 0..64 {
            unsafe {
                let s = pith_struct_alloc(2);
                assert_ne!(s, 0);
                // Mark shared so cross-thread weak operations use atomic paths.
                assert!(struct_mark_shared(s));
                pith_struct_weak_retain(s);

                // Install the destructor guard before the reader begins hammering upgrades.
                let base = (s as usize - STRUCT_HEADER) as *const StructHeader;
                (*base).strong.store(STRUCT_DTOR_GUARD, Ordering::Release);

                let stop = Arc::new(AtomicBool::new(false));
                let stop_reader = Arc::clone(&stop);
                let reader = std::thread::spawn(move || {
                    while !stop_reader.load(Ordering::Acquire) {
                        assert_eq!(
                            pith_struct_weak_upgrade(s),
                            0,
                            "weak upgrade must never succeed during or after pith_struct_release_after_dtor"
                        );
                    }
                    assert_eq!(pith_struct_weak_upgrade(s), 0);
                });

                pith_struct_release_after_dtor(s);
                stop.store(true, Ordering::Release);
                reader.join().unwrap();

                assert_ne!(struct_dead_word_for_tests(s) & STRUCT_DEAD_BIT, 0);
                assert_eq!(struct_weak_count_for_tests(s), 1);
                pith_struct_weak_release(s);
                assert_eq!(struct_weak_count_for_tests(s), u32::MAX);
            }
        }
    }
}

