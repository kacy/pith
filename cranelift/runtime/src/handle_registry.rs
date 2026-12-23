//! Handle pointer pre-checks and the sharded registry for page-crossing lists.
//!
//! Almost every runtime heap object carries a magic word verified through
//! [`plausibly_aligned`] + [`crate::quarantine::magic_is`]. Lists also carry a
//! per-process `identity` word so `pith_auto_len` can tell a list apart from a
//! C string that happens to start with `LIST_MAGIC`. On the rare allocation
//! whose `identity` field would cross into the next 4 KiB page, the list is
//! registered here so `is_list_ptr` never reads across a page boundary.

use std::sync::{LazyLock, Mutex};

/// Pre-check before reading a magic word: dereferencing an unverified handle
/// requires at least struct alignment. Misaligned garbage (a common
/// corruption shape, and what the safe-defaults tests throw at us) fails
/// here instead of faulting; stale handles fail the magic compare because
/// free scrubs the word.
#[inline(always)]
pub(crate) fn plausibly_aligned<T>(ptr: *const ()) -> bool {
    let addr = ptr as usize;
    addr >= 4096 && addr % std::mem::align_of::<T>() == 0
}

/// Runtime heap object carrying a `u32` magic word validated via
/// [`plausibly_aligned`] and [`crate::quarantine::magic_is`].
///
/// # Safety
/// Implementors must ensure [`Self::magic_ptr`] points to a `u32` magic word
/// inside `Self` whenever `ptr` is a live aligned allocation of `Self`, and
/// that freeing `Self` scrubs that word to a non-matching value.
pub(crate) unsafe trait MagicHandle: Sized {
    const MAGIC: u32;
    fn magic_ptr(ptr: *const Self) -> *const u32;
    /// `ptr` is aligned but does not carry [`Self::MAGIC`]. A kind with a second
    /// form can turn it into the ordinary one here and answer true.
    ///
    /// # Safety
    /// The same as for any magic check: `ptr` is live, or garbage that is
    /// readable at the magic word.
    #[inline(always)]
    unsafe fn on_miss(_ptr: *const Self) -> bool {
        false
    }
}

/// Validate `ptr` against `T::MAGIC`. When `REPORT` is false, skips the
/// out-of-line quarantine miss probe so unhooked retain/release stay frameless.
#[inline(always)]
pub(crate) unsafe fn magic_ok_mode<T: MagicHandle, const REPORT: bool>(
    ptr: *const (),
    op: crate::quarantine::Op,
) -> bool {
    if !plausibly_aligned::<T>(ptr) {
        return false;
    }
    let at = T::magic_ptr(ptr as *const T);
    let found = if REPORT {
        // SAFETY: Alignment verified above; `magic_is` validates the magic word.
        unsafe { crate::quarantine::magic_is(at, T::MAGIC, op) }
    } else {
        // SAFETY: Alignment verified above; caller opted out of quarantine miss probe.
        unsafe { at.read() == T::MAGIC }
    };
    // SAFETY: Alignment verified above.
    found || unsafe { T::on_miss(ptr as *const T) }
}

/// Validate `ptr` against `T::MAGIC`, naming `op` in any quarantine report.
#[inline(always)]
pub(crate) unsafe fn magic_ok_for<T: MagicHandle>(
    ptr: *const (),
    op: crate::quarantine::Op,
) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { magic_ok_mode::<T, true>(ptr, op) }
}

/// Validate `ptr` against `T::MAGIC` for ordinary use.
#[inline(always)]
pub(crate) unsafe fn magic_ok<T: MagicHandle>(ptr: *const ()) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { magic_ok_for::<T>(ptr, crate::quarantine::Op::Use) }
}

/// Validate `ptr` and expose `*const T` to `f` without holding a `&T` borrow.
#[inline(always)]
pub(crate) unsafe fn with_handle_ptr_mode<T: MagicHandle, const REPORT: bool, R>(
    ptr: *const (),
    op: crate::quarantine::Op,
    f: impl FnOnce(*const T) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { magic_ok_mode::<T, REPORT>(ptr, op) } {
        return None;
    }
    Some(f(ptr as *const T))
}

/// Validate `ptr` for `op` and expose `*const T` to `f`.
#[inline(always)]
pub(crate) unsafe fn with_handle_ptr_for<T: MagicHandle, R>(
    ptr: *const (),
    op: crate::quarantine::Op,
    f: impl FnOnce(*const T) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_handle_ptr_mode::<T, true, R>(ptr, op, f) }
}

/// Validate `ptr` for `op` and borrow `&T` for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_handle_ref_mode<T: MagicHandle, const REPORT: bool, R>(
    ptr: *const (),
    op: crate::quarantine::Op,
    f: impl FnOnce(&T) -> R,
) -> Option<R> {
    // SAFETY: `magic_ok_mode` validated alignment and magic; caller guarantees `T` stays live for `f`.
    unsafe { with_handle_ptr_mode::<T, REPORT, R>(ptr, op, |p| f(&*p)) }
}

/// Validate `ptr` and borrow `&T` for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_handle_ref<T: MagicHandle, R>(
    ptr: *const (),
    f: impl FnOnce(&T) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_handle_ref_mode::<T, true, R>(ptr, crate::quarantine::Op::Use, f) }
}

/// Validate `ptr` and borrow `&mut T` for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_handle_mut<T: MagicHandle, R>(
    ptr: *const (),
    f: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { magic_ok::<T>(ptr) } {
        return None;
    }
    // SAFETY: Magic validated; caller guarantees exclusive access for `f`.
    let obj = unsafe { &mut *(ptr as *mut T) };
    Some(f(obj))
}

/// Validate two pointers and borrow both as `&T` for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_handle_ref2<T: MagicHandle, R>(
    a: *const (),
    b: *const (),
    f: impl FnOnce(&T, &T) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { magic_ok::<T>(a) } || !unsafe { magic_ok::<T>(b) } {
        return None;
    }
    // SAFETY: Both pointers passed validation; shared borrows allow aliasing `a == b`.
    let a_ref = unsafe { &*(a as *const T) };
    let b_ref = unsafe { &*(b as *const T) };
    Some(f(a_ref, b_ref))
}

/// Validate `dst` and `src`, calling `distinct(&mut T, &T)` when `dst != src`
/// or `same(&mut T)` when `dst == src`, preventing aliasing `&mut T` + `&T` UB.
#[cfg(test)]
#[inline(always)]
pub(crate) unsafe fn with_handle_mut_and_ref<T: MagicHandle, R>(
    dst: *const (),
    src: *const (),
    distinct: impl FnOnce(&mut T, &T) -> R,
    same: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { magic_ok::<T>(dst) } {
        return None;
    }
    if dst == src {
        // SAFETY: Validated above; single exclusive borrow.
        return Some(same(unsafe { &mut *(dst as *mut T) }));
    }
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { magic_ok::<T>(src) } {
        return None;
    }
    // SAFETY: Both validated and proven distinct (`dst != src`).
    let dst_mut = unsafe { &mut *(dst as *mut T) };
    let src_ref = unsafe { &*(src as *const T) };
    Some(distinct(dst_mut, src_ref))
}

/// The live page-crossing list set, split into independently locked shards.
/// Every list allocation used to register here and every free unregister (only
/// the few lists that cross a page boundary do now; see `is_list_ptr`), and a
/// single lock put all of a program's threads in one queue. 256 cache-line-
/// padded shards spread aligned addresses with a single Fibonacci hash.
const SHARDS: usize = 256;

/// One shard, padded to a cache line so neighbouring locks do not share one.
#[repr(align(64))]
struct Shard(Mutex<HandleSet>);

/// Keys are allocation addresses hashed with the runtime's integer hasher.
type HandleSet = crate::int_hash::IntSet<usize>;

static HANDLES: LazyLock<[Shard; SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| Shard(Mutex::new(HandleSet::default()))));

fn shard(key: usize) -> std::sync::MutexGuard<'static, HandleSet> {
    let index = (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - SHARDS.trailing_zeros());
    crate::sync::lock(&HANDLES[index as usize].0)
}

pub(crate) fn register(ptr: *const ()) {
    if ptr.is_null() {
        return;
    }
    shard(ptr as usize).insert(ptr as usize);
}

pub(crate) fn unregister(ptr: *const ()) -> bool {
    if ptr.is_null() {
        return false;
    }
    shard(ptr as usize).remove(&(ptr as usize))
}

pub(crate) fn is_valid(ptr: *const ()) -> bool {
    if ptr.is_null() {
        return false;
    }
    shard(ptr as usize).contains(&(ptr as usize))
}
