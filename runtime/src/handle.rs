//! Checks of a handle before it is read, and borrows of the object behind it.
//!
//! Almost every runtime heap object carries a magic word verified through
//! [`plausibly_aligned`] + [`crate::quarantine::magic_is`].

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
    if REPORT {
        // SAFETY: Alignment verified above; `magic_is` validates the magic word.
        unsafe { crate::quarantine::magic_is(at, T::MAGIC, op) }
    } else {
        // SAFETY: Alignment verified above; caller opted out of quarantine miss probe.
        unsafe { at.read() == T::MAGIC }
    }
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
