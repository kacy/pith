//! Weak references to Pith structs and striped weak-field synchronization.
//!
//! Weak references keep a struct's 32-byte header allocated after its last
//! strong owner runs the destructor and marks the value dead (`STRUCT_DEAD_BIT`),
//! so concurrent weak upgrades observe death atomically without reading freed
//! memory. Shared structs serialize weak-field load+upgrade against stores
//! using [`WEAK_FIELD_LOCKS`].

use super::struct_rc::{
    count_up, free_struct_header_if, with_struct_header_for, StructHeader, STRUCT_DEAD_BIT,
    STRUCT_DTOR_GUARD, STRUCT_SHARED_BIT,
};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const STRUCT_WEAK_HOOKS: u8 =
    crate::switches::PERF_STATS | crate::switches::RC_CHECK | crate::switches::QUARANTINE;

#[inline(always)]
fn struct_weak_retain_impl<const HOOKED: bool>(h: &StructHeader, ptr: i64, switches: u8) {
    let local = h.is_local(switches);
    if HOOKED && local {
        crate::share::check_local(switches, ptr, "weak retain");
    }
    count_up(&h.weak, local);
}

#[inline(always)]
unsafe fn struct_weak_retain<const HOOKED: bool>(ptr: i64, switches: u8) {
    if HOOKED {
        crate::perf::count_rc_op(switches, crate::perf::RC_WEAK_RETAIN);
    }
    // SAFETY: `ptr` is validated by `with_struct_header_for` before bumping its weak count.
    unsafe {
        with_struct_header_for::<HOOKED, _>(ptr, crate::quarantine::Op::Retain, |h| {
            struct_weak_retain_impl::<HOOKED>(h, ptr, switches)
        })
    };
}

#[cold]
#[inline(never)]
unsafe fn struct_weak_retain_hooked(ptr: i64, switches: u8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_retain::<true>(ptr, switches) };
}

/// One more weak (non-owning) reference to this struct. Does not affect the
/// strong count, so it keeps only the header alive, never the value.
///
/// # Safety
/// ptr must be a pith_struct_alloc result or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_weak_retain(ptr: i64) {
    let switches = crate::switches::get();
    if switches & STRUCT_WEAK_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_weak_retain_hooked(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_retain::<false>(ptr, switches) };
}

#[inline(always)]
unsafe fn struct_weak_release<const HOOKED: bool>(ptr: i64, switches: u8) {
    if HOOKED {
        crate::perf::count_rc_op(switches, crate::perf::RC_WEAK_RELEASE);
    }
    // SAFETY: `ptr` is validated by `with_struct_header_for` before dropping its weak count.
    let should_free = unsafe {
        with_struct_header_for::<HOOKED, _>(ptr, crate::quarantine::Op::Release, |h| {
            h.drop_weak_count_for::<HOOKED>(ptr, switches)
        })
    };
    if should_free == Some(true) {
        // SAFETY: Last weak unit was dropped and `&StructHeader` borrow has ended.
        unsafe { free_struct_header_if::<HOOKED>(ptr, switches) };
    }
}

#[cold]
#[inline(never)]
unsafe fn struct_weak_release_hooked(ptr: i64, switches: u8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_release::<true>(ptr, switches) };
}

/// Drop one weak reference; frees the header if this was the last hold on it.
///
/// # Safety
/// ptr must be a pith_struct_alloc result or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_weak_release(ptr: i64) {
    let switches = crate::switches::get();
    if switches & STRUCT_WEAK_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_weak_release_hooked(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_release::<false>(ptr, switches) };
}

#[inline(always)]
fn struct_weak_upgrade_impl(h: &StructHeader, switches: u8) -> bool {
    if h.is_local(switches) {
        // only the task that built it can reach a local struct, so nothing
        // can release it between this check and the increment.
        let count = h.strong.load(Ordering::Relaxed);
        let live = h.flags.load(Ordering::Relaxed) & STRUCT_DEAD_BIT == 0
            && count != 0
            && count < STRUCT_DTOR_GUARD - 1;
        if live {
            h.strong.store(count + 1, Ordering::Relaxed);
        }
        live
    } else {
        weak_upgrade(&h.strong, &h.flags)
    }
}

#[inline(always)]
unsafe fn struct_weak_upgrade<const HOOKED: bool>(ptr: i64, switches: u8) -> i64 {
    // SAFETY: `ptr` is validated by `with_struct_header_for` before upgrading.
    let upgraded = unsafe {
        with_struct_header_for::<HOOKED, _>(ptr, crate::quarantine::Op::Use, |h| {
            struct_weak_upgrade_impl(h, switches)
        })
    }
    .unwrap_or(false);
    if upgraded {
        ptr
    } else {
        0
    }
}

#[cold]
#[inline(never)]
unsafe fn struct_weak_upgrade_hooked(ptr: i64, switches: u8) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_upgrade::<true>(ptr, switches) }
}

/// Upgrade a weak reference: one more strong owner of the struct if it is
/// still alive, returned to the caller, or 0 once its last owner is gone.
/// The count is the caller's to release. Never dereferences dead field data:
/// the header stays valid while any weak reference holds it.
///
/// Taking the count is what makes the read safe on a struct other threads
/// can release. Checking liveness and retaining later left a window in which
/// the last owner could drop it, and the reader then revived a value whose
/// destructor had already run.
///
/// # Safety
/// ptr must be a pith_struct_alloc result, 0, or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_struct_weak_upgrade(ptr: i64) -> i64 {
    let switches = crate::switches::get();
    if switches & STRUCT_WEAK_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_weak_upgrade_hooked(ptr, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_upgrade::<false>(ptr, switches) }
}

/// Striped locks that pair a weak field's read with a store into the same
/// field. The field holds a weak count on its target, and that count is all
/// that keeps a dead target's header allocated. A reader that loaded the
/// pointer and a store in another task that dropped the field's weak count
/// before the reader's upgrade left the upgrade reading a freed header. Under
/// the lock the store waits until the reader has its strong count. Only a
/// holder another task can reach takes it (see `weak_holder_is_local`).
static WEAK_FIELD_LOCKS: [AtomicBool; 64] = [const { AtomicBool::new(false) }; 64];

pub(super) struct WeakFieldGuard(&'static AtomicBool);

impl WeakFieldGuard {
    #[inline]
    pub(super) fn lock(slot: i64) -> Self {
        let lock = &WEAK_FIELD_LOCKS[((slot as u64 >> 3) % 64) as usize];
        if lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            Self::lock_contended(lock);
        }
        WeakFieldGuard(lock)
    }

    #[cold]
    #[inline(never)]
    fn lock_contended(lock: &AtomicBool) {
        let mut spins = 0u32;
        while lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

impl Drop for WeakFieldGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Whether a weak field of the struct at `holder` can skip
/// `WEAK_FIELD_LOCKS`. It can when nothing has marked the holder shared: only
/// the running task can reach such a holder, so no other task reads or
/// stores its fields. Every route to another task marks a struct, and
/// everything it reaches, before the other task can see it (see `share.rs`),
/// whatever the count switches are set to, and nothing clears the mark. A
/// task that reads the mark clear therefore holds the only path to the
/// holder, and any other task that reaches it reads the mark set and takes
/// the lock. Codegen makes the same test inline (`struct_shared_mark`); this
/// function is the path for a build without fast paths. A pointer that is
/// not a live struct header takes the lock.
#[inline(always)]
pub(super) unsafe fn weak_holder_is_local_for<const HOOKED: bool>(
    holder: i64,
    switches: u8,
    op: &str,
) -> Option<bool> {
    // SAFETY: Caller guarantees `holder` is a live struct or garbage (validated by `with_struct_header_for`).
    let local = unsafe {
        with_struct_header_for::<HOOKED, _>(holder, crate::quarantine::Op::Use, |h| {
            h.flags.load(Ordering::Relaxed) & STRUCT_SHARED_BIT == 0
        })
    }?;
    if HOOKED && local {
        crate::share::check_local(switches, holder, op);
    }
    Some(local)
}

#[inline(always)]
unsafe fn struct_weak_load_field<const HOOKED: bool>(
    holder: i64,
    offset: i64,
    switches: u8,
) -> i64 {
    if offset < 0 || (offset & 7) != 0 {
        return 0;
    }
    // Validate `holder` before dereferencing `holder + offset`.
    let Some(local) = (unsafe { weak_holder_is_local_for::<HOOKED>(holder, switches, "weak field read") }) else {
        return 0;
    };
    let Some(slot) = holder.checked_add(offset) else {
        return 0;
    };
    // SAFETY: `holder` is a validated live struct and `offset` is non-negative and 8-byte aligned.
    let field = unsafe { &*(slot as *const AtomicI64) };
    if local {
        // no other task can store into the field, so the field's weak count
        // keeps the target's header allocated through the upgrade
        // SAFETY: The field's weak count keeps `target`'s header allocated.
        return unsafe { struct_weak_upgrade::<HOOKED>(field.load(Ordering::Relaxed), switches) };
    }
    let _guard = WeakFieldGuard::lock(slot);
    let target = field.load(Ordering::Acquire);
    // SAFETY: Guard keeps the field's weak count alive while upgrading `target`.
    unsafe { struct_weak_upgrade::<HOOKED>(target, switches) }
}

#[cold]
#[inline(never)]
unsafe fn struct_weak_load_field_hooked(holder: i64, offset: i64, switches: u8) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_load_field::<true>(holder, offset, switches) }
}

/// Read a weak field of the struct at `holder`, `offset` bytes into it, and
/// upgrade it: the target with one new strong count, or 0. See
/// `WEAK_FIELD_LOCKS` for why the load and the upgrade are one step.
///
/// # Safety
/// holder must be a live struct with a weak field at offset.
#[no_mangle]
pub unsafe extern "C" fn pith_struct_weak_load_field(holder: i64, offset: i64) -> i64 {
    let switches = crate::switches::get();
    if switches & STRUCT_WEAK_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_weak_load_field_hooked(holder, offset, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_load_field::<false>(holder, offset, switches) }
}

#[inline(always)]
unsafe fn struct_weak_store_field<const HOOKED: bool>(
    holder: i64,
    offset: i64,
    target: i64,
    switches: u8,
) {
    if offset < 0 || (offset & 7) != 0 {
        unsafe { struct_weak_release::<HOOKED>(target, switches) };
        return;
    }
    // Validate `holder` before dereferencing `holder + offset`.
    let Some(local) = (unsafe { weak_holder_is_local_for::<HOOKED>(holder, switches, "weak field store") }) else {
        unsafe { struct_weak_release::<HOOKED>(target, switches) };
        return;
    };
    let Some(slot) = holder.checked_add(offset) else {
        unsafe { struct_weak_release::<HOOKED>(target, switches) };
        return;
    };
    // SAFETY: `holder` is a validated live struct and `offset` is non-negative and 8-byte aligned.
    let field = unsafe { &*(slot as *const AtomicI64) };
    let old = if local {
        // no reader in another task can sit between its load and its
        // upgrade, so the swap needs neither the lock nor a locked
        // instruction
        let old = field.load(Ordering::Relaxed);
        field.store(target, Ordering::Relaxed);
        old
    } else {
        let _guard = WeakFieldGuard::lock(slot);
        field.swap(target, Ordering::AcqRel)
    };
    // SAFETY: The field previously owned one weak count on `old`.
    unsafe { struct_weak_release::<HOOKED>(old, switches) };
}

#[cold]
#[inline(never)]
unsafe fn struct_weak_store_field_hooked(holder: i64, offset: i64, target: i64, switches: u8) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_store_field::<true>(holder, offset, target, switches) };
}

/// Store `target`, on which the caller took a weak count, into the weak field
/// of the struct at `holder`, `offset` bytes into it, and drop the weak count
/// the field held on its old target.
///
/// # Safety
/// holder must be a live struct with a weak field at offset; target a struct
/// or 0.
#[no_mangle]
pub unsafe extern "C" fn pith_struct_weak_store_field(holder: i64, offset: i64, target: i64) {
    let switches = crate::switches::get();
    if switches & STRUCT_WEAK_HOOKS != 0 {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { struct_weak_store_field_hooked(holder, offset, target, switches) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { struct_weak_store_field::<false>(holder, offset, target, switches) };
}

/// The upgrade itself, on a struct's strong count and flag word: add one to
/// the count only while it is a live one, in a single compare-and-swap, so a
/// last release cannot slip between the check and the increment. 0 means the
/// last owner is gone, `STRUCT_DTOR_GUARD` and above that the destructor is
/// running, and the dead bit that the value is destroyed (the cycle
/// collector frees a value whose count never reached 0). Generic over the
/// atomic so the loom model runs this same function.
#[inline]
pub(crate) fn weak_upgrade<C: crate::sync::Count32>(strong: &C, flags: &C) -> bool {
    // acquire on both: a load that sees the guard or the dead bit also sees
    // the release that set it, and the struct's fields as its last owner
    // left them. test the death bit specifically: a live struct sitting in
    // the cycle collector's suspect buffer has bit 1 set and stays alive.
    if flags.load(Ordering::Acquire) & STRUCT_DEAD_BIT != 0 {
        return false;
    }
    let mut count = strong.load(Ordering::Acquire);
    loop {
        if count == 0 || count >= STRUCT_DTOR_GUARD - 1 {
            return false;
        }
        match strong.compare_exchange_weak(count, count + 1, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => return true,
            Err(current) => count = current,
        }
    }
}
