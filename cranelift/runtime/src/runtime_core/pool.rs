//! Per-thread recyclable freelists for small structs, closure shells, and list
//! shells, backed by bounded central batch transfer pools so producer-consumer
//! workloads (`main` spawning closures/structs that workers free) recycle
//! instead of starving into cross-thread `malloc`/`free`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

struct RawBatch(Vec<*mut u8>);
// SAFETY: Pointers in a `RawBatch` are unowned, exclusively held heap
// allocations with their magic scrubbed; moving ownership across threads is
// identical to moving a `Box`.
unsafe impl Send for RawBatch {}

struct CentralBatches {
    batches: Mutex<Vec<RawBatch>>,
    len: AtomicUsize,
}

impl CentralBatches {
    const fn new() -> Self {
        CentralBatches {
            batches: Mutex::new(Vec::new()),
            len: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    fn approx_len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }

    #[cold]
    #[inline(never)]
    fn pop_batch(&self) -> Option<Vec<*mut u8>> {
        if self.len.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut guard = crate::sync::lock(&self.batches);
        let batch = guard.pop().map(|b| b.0);
        self.len.store(guard.len(), Ordering::Relaxed);
        batch
    }

    #[cold]
    #[inline(never)]
    fn spill_from(
        &self,
        local: &mut Vec<*mut u8>,
        batch_size: usize,
        max_batches: usize,
    ) -> bool {
        if self.len.load(Ordering::Relaxed) >= max_batches || local.len() < batch_size {
            return false;
        }
        let mut guard = crate::sync::lock(&self.batches);
        if guard.len() >= max_batches {
            return false;
        }
        let split_at = local.len() - batch_size;
        let batch = local.split_off(split_at);
        guard.push(RawBatch(batch));
        self.len.store(guard.len(), Ordering::Relaxed);
        true
    }
}

// A dead closure's block, kept for the next construction. Fixed size, so a
// single stack rather than the struct pool's size buckets, and a stack of its
// own inside the shared pool slot so the two can never hand each other a
// block laid out for the other. Honours the same switch as the struct pool:
// with it off every block goes back to the allocator, which is what lets
// valgrind see a use after free.
pub(super) const CLOSURE_POOL_CAP: usize = 512;
const CLOSURE_BATCH: usize = 64;
const CENTRAL_CLOSURE_MAX_BATCHES: usize = 64;
const CENTRAL_LOW_WATER: usize = 4;

static CENTRAL_CLOSURES: CentralBatches = CentralBatches::new();

#[inline(always)]
fn with_pool_slot<R>(f: impl FnOnce(&mut PoolSlot) -> R) -> Option<R> {
    if !struct_pool_enabled() {
        return None;
    }
    let slot = pool_slot();
    if slot.is_null() {
        return None;
    }
    // SAFETY: `slot` is non-null and exclusively owned by this thread while active.
    Some(f(unsafe { &mut *slot }))
}

#[inline(always)]
fn take_vec_pool(local: &mut Vec<*mut u8>, central: Option<&CentralBatches>) -> *mut u8 {
    if let Some(ptr) = local.pop() {
        return ptr;
    }
    if let Some(central) = central {
        if central.approx_len() != 0 {
            if let Some(mut batch) = central.pop_batch() {
                if let Some(ptr) = batch.pop() {
                    local.extend(batch);
                    return ptr;
                }
            }
        }
    }
    std::ptr::null_mut()
}

#[inline(always)]
fn return_vec_pool(
    local: &mut Vec<*mut u8>,
    ptr: *mut u8,
    cap: usize,
    central: Option<(&CentralBatches, usize, usize, usize)>,
) -> bool {
    if let Some((central, batch, max_batches, low_water)) = central {
        // Donate a batch proactively when central is running dry so a producer
        // thread (`main` in fan-out workloads) starts recycling immediately.
        if low_water > 0 && local.len() >= batch && central.approx_len() < low_water {
            central.spill_from(local, batch, max_batches);
        }
    }
    if local.len() < cap {
        local.push(ptr);
        return true;
    }
    if let Some((central, batch, max_batches, _)) = central {
        if central.spill_from(local, batch, max_batches) {
            local.push(ptr);
            return true;
        }
    }
    false
}

pub(super) fn closure_pool_take() -> *mut u8 {
    with_pool_slot(|s| take_vec_pool(&mut s.closures, Some(&CENTRAL_CLOSURES)))
        .unwrap_or(std::ptr::null_mut())
}

pub(super) fn closure_pool_return(ptr: *mut u8) -> bool {
    with_pool_slot(|s| {
        return_vec_pool(
            &mut s.closures,
            ptr,
            CLOSURE_POOL_CAP,
            Some((
                &CENTRAL_CLOSURES,
                CLOSURE_BATCH,
                CENTRAL_CLOSURE_MAX_BATCHES,
                CENTRAL_LOW_WATER,
            )),
        )
    })
    .unwrap_or(false)
}

// Recycled `ListImpl` shells (96 bytes each). Short-lived lists (e.g., JSON
// object/array walks) allocate and drop shells constantly; keeping a dedicated
// fixed-size pool mirrors closures and honours `PITH_STRUCT_FREELIST=0`.
pub(super) const LIST_POOL_CAP: usize = 512;
const LIST_BATCH: usize = 64;
const CENTRAL_LIST_MAX_BATCHES: usize = 32;

static CENTRAL_LISTS: CentralBatches = CentralBatches::new();

// Recycled small heap C-string blocks across the 8 fixed size classes
// (`24, 40, 56, 72, 88, 104, 120, 136` bytes — `data_len <= 119`). Short
// temporaries (`"value-" + n`, error strings, decoded JSON strings) recycle
// per-thread without hitting global malloc/free. Honours `PITH_STRUCT_FREELIST=0`.
const CSTRING_POOL_CLASSES: usize = 8;
const CSTRING_POOL_MIN_SIZE: usize = 24;
const CSTRING_POOL_MAX_SIZE: usize = 136;
const CSTRING_POOL_STEP: usize = 16;
const CSTRING_POOL_CAP: usize = 64;
const CSTRING_BATCH: usize = 32;
const CENTRAL_CSTRING_MAX_BATCHES: usize = 16;

static CENTRAL_CSTRINGS: [CentralBatches; CSTRING_POOL_CLASSES] =
    [const { CentralBatches::new() }; CSTRING_POOL_CLASSES];

// Recycled small backing `Vec<i64>` buffers for 8-byte lists (`cap` in 8..=64).
// Every buffer stored here has `len == 0` and `capacity >= 8`, so `pith_list_of`
// (at most 8 elements) and a fresh list's first push pop in O(1) without malloc.
const LIST_BUF_POOL_CAP: usize = 64;
const LIST_BUF_MIN_CAP: usize = 8;
const LIST_BUF_MAX_CAP: usize = 64;

// Recycled `PithByteBuffer` allocations (retaining backing `Vec<u8>` up to
// 4 KiB) and `PithBytes` shells (empty `Vec<u8>`), avoiding per-message
// malloc/free in protobuf, json, gzip, and HTTP pipelines.
const BYTE_BUFFER_POOL_CAP: usize = 64;
const BYTES_SHELL_POOL_CAP: usize = 128;

// Recycled large I/O `Vec<u8>` buffers (64 KiB..=2 MiB) for streaming `pread`
// and range reads so chunk loops reuse warm allocations without mmap/munmap
// page-fault churn. Honours `PITH_STRUCT_FREELIST=0`.
const IO_BUF_MIN_CAP: usize = 64 * 1024;
const IO_BUF_MAX_CAP: usize = 2 * 1024 * 1024;
const IO_BUF_POOL_CAP: usize = 4;

#[inline(always)]
fn cstring_pool_bucket(size: usize) -> Option<usize> {
    if !(CSTRING_POOL_MIN_SIZE..=CSTRING_POOL_MAX_SIZE).contains(&size) {
        return None;
    }
    let off = size - CSTRING_POOL_MIN_SIZE;
    if off % CSTRING_POOL_STEP != 0 {
        return None;
    }
    Some(off / CSTRING_POOL_STEP)
}

#[inline(always)]
pub(super) fn cstring_pool_take(size: usize) -> *mut u8 {
    let Some(bucket) = cstring_pool_bucket(size) else {
        return std::ptr::null_mut();
    };
    with_pool_slot(|s| {
        let Some(stack) = s.cstrings.get_mut(bucket) else {
            return std::ptr::null_mut();
        };
        take_vec_pool(stack, CENTRAL_CSTRINGS.get(bucket))
    })
    .unwrap_or(std::ptr::null_mut())
}

#[inline(always)]
pub(super) fn cstring_pool_return(ptr: *mut u8, size: usize) -> bool {
    let Some(bucket) = cstring_pool_bucket(size) else {
        return false;
    };
    with_pool_slot(|s| {
        let Some(stack) = s.cstrings.get_mut(bucket) else {
            return false;
        };
        let central = CENTRAL_CSTRINGS
            .get(bucket)
            .map(|c| (c, CSTRING_BATCH, CENTRAL_CSTRING_MAX_BATCHES, 0));
        return_vec_pool(stack, ptr, CSTRING_POOL_CAP, central)
    })
    .unwrap_or(false)
}

#[inline(always)]
pub(crate) fn list_buf_pool_take(min_cap: usize) -> Vec<i64> {
    if min_cap <= LIST_BUF_MIN_CAP {
        if let Some(Some(buf)) = with_pool_slot(|s| s.list_bufs.pop()) {
            return buf;
        }
    }
    Vec::with_capacity(min_cap.max(LIST_BUF_MIN_CAP))
}

#[inline(always)]
pub(crate) fn list_buf_pool_return(mut buf: Vec<i64>) {
    let cap = buf.capacity();
    if !(LIST_BUF_MIN_CAP..=LIST_BUF_MAX_CAP).contains(&cap) {
        return;
    }
    with_pool_slot(|s| {
        if s.list_bufs.len() < LIST_BUF_POOL_CAP {
            buf.clear();
            s.list_bufs.push(buf);
        }
    });
}

#[inline(always)]
pub(crate) fn byte_buffer_pool_take() -> *mut u8 {
    with_pool_slot(|s| take_vec_pool(&mut s.byte_buffers, None)).unwrap_or(std::ptr::null_mut())
}

#[inline(always)]
pub(crate) fn byte_buffer_pool_return(ptr: *mut u8) -> bool {
    with_pool_slot(|s| return_vec_pool(&mut s.byte_buffers, ptr, BYTE_BUFFER_POOL_CAP, None))
        .unwrap_or(false)
}

#[inline(always)]
pub(crate) fn bytes_shell_pool_take() -> *mut u8 {
    with_pool_slot(|s| take_vec_pool(&mut s.bytes_shells, None)).unwrap_or(std::ptr::null_mut())
}

#[inline(always)]
pub(crate) fn bytes_shell_pool_return(ptr: *mut u8) -> bool {
    with_pool_slot(|s| return_vec_pool(&mut s.bytes_shells, ptr, BYTES_SHELL_POOL_CAP, None))
        .unwrap_or(false)
}

#[inline(always)]
pub(crate) fn io_buf_pool_take(min_cap: usize) -> Vec<u8> {
    if !(IO_BUF_MIN_CAP..=IO_BUF_MAX_CAP).contains(&min_cap) {
        return Vec::new();
    }
    with_pool_slot(|s| {
        if let Some(pos) = s.io_bufs.iter().rposition(|b| b.capacity() >= min_cap) {
            Some(s.io_bufs.remove(pos))
        } else {
            None
        }
    })
    .flatten()
    .unwrap_or_default()
}

#[inline(always)]
pub(crate) fn io_buf_pool_return(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if !(IO_BUF_MIN_CAP..=IO_BUF_MAX_CAP).contains(&cap) {
        return;
    }
    with_pool_slot(|s| {
        if s.io_bufs.len() < IO_BUF_POOL_CAP {
            buf.clear();
            s.io_bufs.push(buf);
        }
    });
}

#[inline(always)]
pub(crate) fn dents_buf_take() -> Vec<u8> {
    with_pool_slot(|s| std::mem::take(&mut s.dents_buf)).unwrap_or_default()
}

#[inline(always)]
pub(crate) fn dents_buf_return(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if cap == 0 || cap > 64 * 1024 {
        return;
    }
    with_pool_slot(|s| {
        if s.dents_buf.capacity() == 0 {
            buf.clear();
            s.dents_buf = buf;
        }
    });
}

pub(crate) fn list_pool_take() -> *mut u8 {
    with_pool_slot(|s| take_vec_pool(&mut s.lists, Some(&CENTRAL_LISTS)))
        .unwrap_or(std::ptr::null_mut())
}

pub(crate) fn list_pool_return(ptr: *mut u8) -> bool {
    with_pool_slot(|s| {
        return_vec_pool(
            &mut s.lists,
            ptr,
            LIST_POOL_CAP,
            Some((&CENTRAL_LISTS, LIST_BATCH, CENTRAL_LIST_MAX_BATCHES, 0)),
        )
    })
    .unwrap_or(false)
}

// Small structs are allocated and freed constantly (the result box built for
// every `T!` return is the worst offender), and the malloc/free round-trip for
// each one shows up plainly in profiles. These keep a per-thread freelist of
// dead blocks, bucketed by total byte size, so a fresh struct of a common size
// reuses a recycled block instead of hitting the global allocator.
//
// Per-thread means no locking and no cross-thread races on the fast path: a
// block freed on another thread simply lands in that thread's pool, and spills
// in batches to `CENTRAL_STRUCTS` when a bucket fills up.
//
// The pool is disabled when PITH_STRUCT_FREELIST=0 so `make memcheck` runs see
// every real free: valgrind can only track use-after-free if the block is
// actually handed back to the allocator.
pub(super) const STRUCT_POOL_MAX_TOTAL: usize = 256; // total bytes incl the 32-byte header
pub(super) const STRUCT_POOL_BUCKETS: usize = STRUCT_POOL_MAX_TOTAL / 8 + 1;
const STRUCT_BATCH: usize = 64;
const CENTRAL_STRUCT_MAX_BATCHES: usize = 16;

static CENTRAL_STRUCTS: [CentralBatches; STRUCT_POOL_BUCKETS] =
    [const { CentralBatches::new() }; STRUCT_POOL_BUCKETS];

/// What one pool slot may hold in recycled struct blocks, in bytes (1 MiB).
///
/// A thread-local intrusive singly-linked freelist stores each next pointer
/// inside the dead block itself (at byte offset 8, leaving the scrubbed magic
/// word at offset 0 untouched), avoiding any Vec-of-Vec indirection or per-push
/// capacity checks while accommodating recursive tree workloads without spilling.
pub(super) const STRUCT_POOL_MAX_BYTES: usize = 1024 * 1024;
const _: () = assert!(STRUCT_POOL_MAX_BYTES / 40 < u16::MAX as usize);

/// Byte offset inside a dead struct block where the intrusive next pointer lives.
/// Leaves offset 0..4 (`magic == 0`) untouched.
const INTRUSIVE_NEXT_OFFSET: usize = 8;

#[inline(always)]
pub(super) fn struct_pool_enabled() -> bool {
    crate::switches::any(crate::switches::STRUCT_POOL)
}

/// The recycled blocks one thread is using: struct blocks by size bucket,
/// closure shells, and list shells. All pools live in one slot so a thread
/// adopts once.
///
/// A slot is owned by one thread at a time and is **released at thread exit,
/// never freed**. The blocks stay in it for the next thread to adopt. This is
/// what makes the pool pay on the os-thread backend, where every spawned task
/// is a fresh thread: deallocating the retained blocks in the thread's
/// destructor cost more than the pool had saved (8.1M of 33M instructions in
/// a task-per-thread benchmark, a quarter of the run, with glibc consolidating
/// on every one of the burst frees), and the next task then rebuilt the same
/// pool from empty. An adopted slot arrives pre-grown and pre-filled, so a
/// task's first allocation is a reuse. `concurrency/channel/` and `cycle/` keep their
/// per-thread slots the same way for the same reasons.
pub(super) struct PoolSlot {
    /// Intrusive singly-linked freelist heads indexed by `total_size / 8`.
    struct_heads: [*mut u8; STRUCT_POOL_BUCKETS],
    /// Number of blocks currently linked in each size bucket.
    struct_counts: [u16; STRUCT_POOL_BUCKETS],
    /// bytes held across every struct bucket, against STRUCT_POOL_MAX_BYTES.
    struct_bytes: usize,
    closures: Vec<*mut u8>,
    lists: Vec<*mut u8>,
    cstrings: [Vec<*mut u8>; CSTRING_POOL_CLASSES],
    list_bufs: Vec<Vec<i64>>,
    byte_buffers: Vec<*mut u8>,
    bytes_shells: Vec<*mut u8>,
    io_bufs: Vec<Vec<u8>>,
    dents_buf: Vec<u8>,
    /// per-OS-thread cache of recycled green task ids and coroutine stacks for
    /// non-worker spawners/awaiters (such as `main`). flushed back to the
    /// shared pools on thread exit so exited threads never strand stacks.
    green_ids: Vec<usize>,
    green_stacks: Vec<corosensei::stack::DefaultStack>,
    owned: std::sync::atomic::AtomicBool,
}

impl PoolSlot {
    #[inline(always)]
    unsafe fn pop_struct(&mut self, bucket: usize, total: usize) -> *mut u8 {
        let head = self.struct_heads[bucket];
        if !head.is_null() {
            // SAFETY: `head` is an unowned dead struct block (`>= 40` bytes, 8-aligned)
            // whose offset 8 holds the next pointer written by `push_struct`.
            self.struct_heads[bucket] =
                unsafe { (head.add(INTRUSIVE_NEXT_OFFSET) as *const *mut u8).read() };
            self.struct_counts[bucket] -= 1;
            self.struct_bytes -= total;
            return head;
        }
        if CENTRAL_STRUCTS[bucket].approx_len() != 0 {
            // SAFETY: Caller guarantees `bucket` matches `total`.
            return unsafe { self.refill_struct_bucket(bucket, total) };
        }
        std::ptr::null_mut()
    }

    #[cold]
    #[inline(never)]
    unsafe fn refill_struct_bucket(&mut self, bucket: usize, total: usize) -> *mut u8 {
        let Some(mut batch) = CENTRAL_STRUCTS[bucket].pop_batch() else {
            return std::ptr::null_mut();
        };
        let Some(first) = batch.pop() else {
            return std::ptr::null_mut();
        };
        let mut head = self.struct_heads[bucket];
        let mut added_count = 0u16;
        for ptr in batch {
            // SAFETY: Each `ptr` in `batch` is a dead struct block (`>= 40` bytes, 8-aligned).
            unsafe { (ptr.add(INTRUSIVE_NEXT_OFFSET) as *mut *mut u8).write(head) };
            head = ptr;
            added_count += 1;
        }
        self.struct_heads[bucket] = head;
        self.struct_counts[bucket] += added_count;
        self.struct_bytes += (added_count as usize) * total;
        first
    }

    #[inline(always)]
    unsafe fn push_struct(&mut self, bucket: usize, base: *mut u8, total: usize) -> bool {
        if self.struct_bytes + total > STRUCT_POOL_MAX_BYTES {
            // SAFETY: Preconditions forwarded from caller.
            return unsafe { self.spill_struct_bucket(bucket, base, total) };
        }
        let prev = self.struct_heads[bucket];
        // SAFETY: `base` is an unowned dead struct block (`>= 40` bytes, 8-aligned)
        // with magic already scrubbed at offset 0.
        unsafe { (base.add(INTRUSIVE_NEXT_OFFSET) as *mut *mut u8).write(prev) };
        self.struct_heads[bucket] = base;
        self.struct_counts[bucket] += 1;
        self.struct_bytes += total;
        true
    }

    #[cold]
    #[inline(never)]
    unsafe fn spill_struct_bucket(&mut self, bucket: usize, base: *mut u8, total: usize) -> bool {
        let central = &CENTRAL_STRUCTS[bucket];
        if central.approx_len() >= CENTRAL_STRUCT_MAX_BATCHES {
            return false;
        }
        if (self.struct_counts[bucket] as usize) < STRUCT_BATCH {
            return false;
        }
        let mut guard = crate::sync::lock(&central.batches);
        if guard.len() >= CENTRAL_STRUCT_MAX_BATCHES {
            return false;
        }
        let mut batch = Vec::with_capacity(STRUCT_BATCH);
        let mut head = self.struct_heads[bucket];
        for _ in 0..STRUCT_BATCH {
            if head.is_null() {
                break;
            }
            // SAFETY: `head` is an unowned dead struct block in this bucket's freelist.
            let next = unsafe { (head.add(INTRUSIVE_NEXT_OFFSET) as *const *mut u8).read() };
            batch.push(head);
            head = next;
        }
        self.struct_heads[bucket] = head;
        let spilled = batch.len();
        self.struct_counts[bucket] -= spilled as u16;
        self.struct_bytes -= spilled * total;
        guard.push(RawBatch(batch));
        central.len.store(guard.len(), Ordering::Relaxed);
        drop(guard);
        if self.struct_bytes + total <= STRUCT_POOL_MAX_BYTES {
            let prev = self.struct_heads[bucket];
            // SAFETY: `base` is an unowned dead struct block (`>= 40` bytes, 8-aligned).
            unsafe { (base.add(INTRUSIVE_NEXT_OFFSET) as *mut *mut u8).write(prev) };
            self.struct_heads[bucket] = base;
            self.struct_counts[bucket] += 1;
            self.struct_bytes += total;
            true
        } else {
            false
        }
    }
}

struct PoolRegistry {
    slots: Vec<*mut PoolSlot>,
}
unsafe impl Send for PoolRegistry {}

/// every pool slot ever created. bounded by the peak number of concurrently
/// live threads, not the total ever spawned, because an exited thread's slot
/// is adopted by the next one.
static POOL_REGISTRY: std::sync::Mutex<PoolRegistry> =
    std::sync::Mutex::new(PoolRegistry { slots: Vec::new() });

/// the fast cache holds this after the owning handle has been dropped: a
/// struct freed late in thread teardown, by another thread-local's destructor,
/// must fall back to the allocator rather than push into a slot that another
/// thread may already have adopted. any non-null value that is not a slot
/// would do.
const POOL_SLOT_RELEASED: *mut PoolSlot = 1 as *mut PoolSlot;

/// releases this thread's pool slot at thread exit, leaving its blocks in the
/// registry for the next thread. deliberately not freed: see `PoolSlot`.
struct PoolHandle(*mut PoolSlot);

impl Drop for PoolHandle {
    fn drop(&mut self) {
        // the cache has no drop glue, so it is always reachable here; marking
        // it released turns every later pool access on this thread into an
        // allocator call.
        let _ = POOL_SLOT_FAST.try_with(|c| c.set(POOL_SLOT_RELEASED));
        // SAFETY: `self.0` is a leaked `'static` `PoolSlot` owned exclusively by
        // this thread until `owned.store(false, Release)` below.
        unsafe {
            let slot = &mut *self.0;
            if !slot.green_ids.is_empty() || !slot.green_stacks.is_empty() {
                crate::concurrency::green::flush_os_cache(
                    &mut slot.green_ids,
                    &mut slot.green_stacks,
                );
            }
            slot.io_bufs.clear();
            slot.dents_buf = Vec::new();
            slot.owned.store(false, Ordering::Release);
        }
    }
}

thread_local! {
    // the fast cache: a const-initialized cell compiles to a direct
    // tls-relative load with no lazy-init machinery on the access path. null
    // until this thread's first pool use adopts a slot.
    static POOL_SLOT_FAST: std::cell::Cell<*mut PoolSlot> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };

    // the owning handle: created once per thread, releases at thread exit.
    // touched only on the first use; every later access goes through the
    // cache above.
    static POOL_SLOT: PoolHandle = PoolHandle(adopt_pool_slot());
}

/// take over a slot an exited thread released, or add one if every slot is
/// owned. the claim runs under the registry lock. a released slot keeps its
/// blocks, which is the point.
fn adopt_pool_slot() -> *mut PoolSlot {
    let mut registry = crate::sync::lock(&POOL_REGISTRY);
    for &slot in registry.slots.iter() {
        // SAFETY: Every `slot` in `POOL_REGISTRY` is a leaked `'static` `PoolSlot`.
        let owned = unsafe { &(*slot).owned };
        if owned
            .compare_exchange(
                false,
                true,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            return slot;
        }
    }
    let slot = Box::into_raw(Box::new(PoolSlot {
        struct_heads: [std::ptr::null_mut(); STRUCT_POOL_BUCKETS],
        struct_counts: [0; STRUCT_POOL_BUCKETS],
        struct_bytes: 0,
        closures: Vec::new(),
        lists: Vec::new(),
        cstrings: [const { Vec::new() }; CSTRING_POOL_CLASSES],
        list_bufs: Vec::new(),
        byte_buffers: Vec::new(),
        bytes_shells: Vec::new(),
        io_bufs: Vec::new(),
        dents_buf: Vec::new(),
        green_ids: Vec::new(),
        green_stacks: Vec::new(),
        owned: std::sync::atomic::AtomicBool::new(true),
    }));
    registry.slots.push(slot);
    slot
}

/// this thread's pool slot: one tls load on every call after the first. null
/// when the pool cannot be used (before the thread-local machinery is up, or
/// after this thread released its slot), and the caller then goes to the
/// allocator, which is always correct.
///
/// the fast path is a single `%fs:`-relative load of the cached pointer and
/// may be inlined anywhere: the runtime is compiled for the executable it
/// lives in, so the access carries no thread-local base a frame could keep
/// across a park (see the accessor block in `concurrency/green/mod.rs`). the
/// first-use path is different: the lazily initialized handle's address has
/// to exist as a value, and a struct release runs the value's destructor
/// (pith code, which under the green backend can park) right before it
/// returns the block here. so that path stays behind a call the optimizer
/// may not inline, where the address is computed and consumed on whichever
/// thread is running, never hoisted above the destructor.
#[cfg_attr(any(pith_asan, pith_tsan, not(target_os = "linux")), inline(never))]
#[cfg_attr(not(any(pith_asan, pith_tsan, not(target_os = "linux"))), inline)]
pub(super) fn pool_slot() -> *mut PoolSlot {
    let cached = POOL_SLOT_FAST
        .try_with(|c| c.get())
        .unwrap_or(POOL_SLOT_RELEASED);
    if cached == POOL_SLOT_RELEASED {
        return std::ptr::null_mut();
    }
    if !cached.is_null() {
        return cached;
    }
    pool_slot_slow()
}

/// first use on this thread: adopt, then cache. `try_with` because a struct
/// freed during thread teardown, after the handle's turn in the destructor
/// list has passed, must not re-create the thread-local.
#[cold]
#[inline(never)]
fn pool_slot_slow() -> *mut PoolSlot {
    let slot = POOL_SLOT.try_with(|h| h.0).unwrap_or(std::ptr::null_mut());
    if !slot.is_null() {
        let _ = POOL_SLOT_FAST.try_with(|c| c.set(slot));
    }
    slot
}

#[inline]
pub(super) fn struct_pool_bucket(total: usize) -> Option<usize> {
    if total == 0 || total > STRUCT_POOL_MAX_TOTAL || total % 8 != 0 {
        return None;
    }
    Some(total / 8)
}

/// Reuse a recycled block of exactly `total` bytes WITHOUT zeroing it; caller
/// initializes the header and zeroes the field bytes. Returns null on miss.
#[inline(always)]
pub(super) fn struct_pool_take_raw_for(total: usize, switches: u8) -> *mut u8 {
    if switches & crate::switches::STRUCT_POOL == 0 {
        return std::ptr::null_mut();
    }
    let Some(bucket) = struct_pool_bucket(total) else {
        return std::ptr::null_mut();
    };
    let slot = pool_slot();
    if slot.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `slot` is non-null and exclusively owned by this thread while active.
    unsafe { (*slot).pop_struct(bucket, total) }
}

/// Hand a dead block back to this thread's pool. Returns false (caller should
/// dealloc) when the block is too large, the bucket is full, or the slot has
/// reached its byte budget.
#[inline(always)]
pub(super) unsafe fn struct_pool_return_for(base: *mut u8, total: usize, switches: u8) -> bool {
    if switches & crate::switches::STRUCT_POOL == 0 {
        return false;
    }
    let Some(bucket) = struct_pool_bucket(total) else {
        return false;
    };
    let slot = pool_slot();
    if slot.is_null() {
        return false;
    }
    // SAFETY: `slot` is non-null and exclusively owned by this thread while active.
    unsafe { (*slot).push_struct(bucket, base, total) }
}

/// Reuse a recycled block of exactly `total` bytes WITHOUT zeroing it.
#[inline]
#[allow(dead_code)]
pub(super) fn struct_pool_take_raw(total: usize) -> *mut u8 {
    struct_pool_take_raw_for(total, crate::switches::get())
}

/// Hand a dead block back to this thread's pool.
#[allow(dead_code)]
pub(super) unsafe fn struct_pool_return(base: *mut u8, total: usize) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_pool_return_for(base, total, crate::switches::get()) }
}

/// Access this non-worker OS thread's cached green task ids and coroutine
/// stacks via the already-adopted `PoolSlot` (zero extra TLS machinery).
#[inline]
pub(crate) fn with_os_green_cache<R>(
    f: impl FnOnce(&mut Vec<usize>, &mut Vec<corosensei::stack::DefaultStack>) -> R,
) -> Option<R> {
    let slot = pool_slot();
    if slot.is_null() {
        return None;
    }
    // SAFETY: `slot` is non-null and exclusively owned by this thread while active;
    // callers do not re-enter `with_os_green_cache` from `f`.
    let slot_ref = unsafe { &mut *slot };
    Some(f(&mut slot_ref.green_ids, &mut slot_ref.green_stacks))
}
