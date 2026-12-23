//! Set[T]: a reference-counted collection of unique ints, strings or bytes.
//!
//! The table is a `hashbrown::HashMap` with unit values, used directly rather
//! than through `std` so membership tests can probe with a borrowed element
//! (`ElemRef`) and never build an owned one.

pub use crate::collections::key::{KeyFlavor as ElemType, KeyRef as ElemRef, OwnedKey as SetElement};
use crate::collections::key::{require_flavor, SeededState};
use crate::handle_registry;
use hashbrown::hash_map::EntryRef;
use hashbrown::HashMap;

mod lifecycle;
mod ops;
#[cfg(test)]
mod tests;

pub use lifecycle::*;
pub use ops::*;

#[inline(always)]
pub(super) fn require_set_flavor(actual: ElemType, wanted: ElemType, entry: &str) {
    require_flavor("set", "elements", actual, wanted, entry);
}

/// FFI-compatible set handle
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PithSet {
    /// Pointer to internal set implementation (pub for cross-module access)
    pub ptr: *mut (),
}

/// The set behind a handle.
/// `#[repr(C)]` pins `magic` at offset 0 for raw-pointer validation.
#[repr(C)]
pub struct SetImpl {
    /// Magic word for the fast validity check (see set_magic_ok)
    pub(super) magic: u32,
    /// Shared-handle refcount (see ListImpl.rc)
    pub(super) rc: std::sync::atomic::AtomicU32,
    /// The actual hash table storing unique elements.
    ///
    /// A map with unit values rather than a `HashSet` because only the map has
    /// `entry_ref`: it probes with the caller's own bytes and builds the set's
    /// copy of the element only when the add misses. `HashSet` is that same
    /// table with the values fixed at `()`, so this costs nothing per element.
    pub(super) data: HashMap<SetElement, (), SeededState>,
    /// Type tag for elements (0=int, 1=string, 2=bytes)
    pub(super) elem_type: ElemType,
}

impl SetImpl {
    pub(super) fn new(elem_type: ElemType, _elem_size: usize) -> Self {
        SetImpl {
            magic: SET_MAGIC,
            rc: std::sync::atomic::AtomicU32::new(1),
            data: HashMap::default(),
            elem_type,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.data.len()
    }

    /// Add a borrowed element, reporting whether it was new.
    ///
    /// The probe runs against the caller's own bytes; the set materialises its
    /// own copy of the element only on the vacant arm, so adding an element the
    /// set already holds allocates nothing.
    fn insert(&mut self, elem: &ElemRef<'_>) -> bool {
        match self.data.entry_ref(elem) {
            EntryRef::Occupied(_) => false,
            EntryRef::Vacant(entry) => {
                entry.insert(());
                true
            }
        }
    }

    pub(super) fn contains(&self, elem: &ElemRef<'_>) -> bool {
        self.data.contains_key(elem)
    }

    pub(super) fn remove(&mut self, elem: &ElemRef<'_>) -> bool {
        self.data.remove(elem).is_some()
    }

    pub(super) fn clear(&mut self) {
        self.data.clear();
    }

    fn iter(&self) -> impl Iterator<Item = &SetElement> {
        self.data.keys()
    }
}

/// Magic word for SetImpl ("PSET"). Distinct per collection kind so a list
/// handle passed where a set is expected still fails validation.
pub(super) const SET_MAGIC: u32 = 0x50534554;

// SAFETY: `magic` is a `u32` field inside `SetImpl` scrubbed to 0 before free.
unsafe impl handle_registry::MagicHandle for SetImpl {
    const MAGIC: u32 = SET_MAGIC;
    #[inline(always)]
    fn magic_ptr(ptr: *const Self) -> *const u32 {
        // SAFETY: Field projection only; caller verifies alignment before reading.
        unsafe { std::ptr::addr_of!((*ptr).magic) }
    }
}

impl super::RefCountedHandle for SetImpl {
    const QUARANTINE_KIND: crate::quarantine::Kind = crate::quarantine::Kind::Set;
    #[inline(always)]
    fn rc(&self) -> &std::sync::atomic::AtomicU32 {
        &self.rc
    }
}

/// Fast validity check: one memory read instead of a global registry lock
/// per access. Freed sets get their magic scrubbed in pith_set_free.
#[inline(always)]
pub(super) unsafe fn set_magic_ok(ptr: *const ()) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle_registry::magic_ok::<SetImpl>(ptr) }
}

/// Validate `set` and borrow its `SetImpl` immutably for the duration of `f`.
#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn with_set_ref<R>(set: PithSet, f: impl FnOnce(&SetImpl) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle_registry::with_handle_ref::<SetImpl, R>(set.ptr as *const (), f) }
}

/// Validate `set` and borrow its `SetImpl` mutably for the duration of `f`.
#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn with_set_mut<R>(set: PithSet, f: impl FnOnce(&mut SetImpl) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle_registry::with_handle_mut::<SetImpl, R>(set.ptr as *const (), f) }
}

/// Validate `handle` and borrow its `SetImpl` immutably for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_set_ref_handle<R>(
    handle: i64,
    f: impl FnOnce(&SetImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle_registry::with_handle_ref::<SetImpl, R>(handle as *const (), f) }
}

/// Validate `handle` and borrow its `SetImpl` mutably for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_set_mut_handle<R>(
    handle: i64,
    f: impl FnOnce(&mut SetImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle_registry::with_handle_mut::<SetImpl, R>(handle as *const (), f) }
}

#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn with_set_ref2_handle<R>(
    a: i64,
    b: i64,
    f: impl FnOnce(&SetImpl, &SetImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle_registry::with_handle_ref2::<SetImpl, R>(a as *const (), b as *const (), f) }
}

#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn with_set_mut_and_ref<R>(
    dst: PithSet,
    src: PithSet,
    distinct: impl FnOnce(&mut SetImpl, &SetImpl) -> R,
    same: impl FnOnce(&mut SetImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        handle_registry::with_handle_mut_and_ref::<SetImpl, R>(
            dst.ptr as *const (),
            src.ptr as *const (),
            distinct,
            same,
        )
    }
}

/// Borrow a non-null C-string element as `ElemRef::Str` for the duration of `f`.
#[inline(always)]
pub(super) unsafe fn with_cstr_elem<R>(s: *const i8, f: impl FnOnce(&ElemRef<'_>) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller; borrow is scoped to `f`.
    unsafe { crate::ffi_util::with_cstr_bytes(s, |bytes| f(&ElemRef::Str(bytes))) }
}

/// Borrow a bytes handle's content as `ElemRef::Bytes` for the duration of `f`.
/// A null handle is the empty value, matching `pith_bytes_eq`.
#[inline(always)]
pub(super) unsafe fn with_bytes_elem<R>(handle: i64, f: impl FnOnce(&ElemRef<'_>) -> R) -> Option<R> {
    if handle == 0 {
        return Some(f(&ElemRef::Bytes(&[])));
    }
    // SAFETY: `with_bytes` validates `handle` and scopes the borrowed slice to `f`.
    unsafe { crate::bytes::with_bytes(handle, |bytes| f(&ElemRef::Bytes(bytes))) }
}
