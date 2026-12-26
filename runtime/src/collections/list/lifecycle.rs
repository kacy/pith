//! List reference-counting lifecycle, teardown, sharing, and cycle-GC hooks.

use super::{
    release_taken_elements, retire_identity, take_elements_for_release, with_list_mut_handle,
    with_list_ref_handle, ListImpl, ListTypeTag, PithList,
};
use crate::child_kind;
use crate::collections::{
    cycle_clear_buffered, cycle_guard_strong, cycle_mark_shared, cycle_strong_count,
    dec_cycle_rc_for_release, retain_rc_handle,
};

/// Release list and free memory
pub(crate) unsafe fn pith_list_release(list: PithList) {
    // SAFETY: `dec_cycle_rc_for_release` validates magic, runs the suspect hook
    // while our strong count is still held, and returns `Some(buffered)` only
    // after observing the final strong count with acquire synchronization.
    let Some(buffered) = (unsafe { dec_cycle_rc_for_release::<ListImpl>(list.ptr as *const ()) })
    else {
        return;
    };

    // Detach owned elements, scrub magic, and retire/free the shell BEFORE
    // releasing child handles so a child's `Drop` hitting a GC safepoint can
    // never observe this dying list as a live root (and an `isolate_call`
    // longjmp cannot leak the shell).
    // SAFETY: Last strong count observed with acquire; no `&ListImpl` borrow is
    // live so exclusive `&mut ListImpl` access cannot alias.
    let (tag, elems, prim_buf) = unsafe {
        let impl_mut = &mut *(list.ptr as *mut ListImpl);
        let (tag, elems) = take_elements_for_release(impl_mut);
        let prim_buf = if matches!(tag, ListTypeTag::Primitive) && impl_mut.values8.capacity() > 0 {
            Some(std::mem::take(&mut impl_mut.values8))
        } else {
            None
        };
        impl_mut.magic = 0;
        retire_identity(list.ptr);
        (tag, elems, prim_buf)
    };
    if let Some(buf) = prim_buf {
        crate::runtime_core::pool::list_buf_pool_return(buf);
    }
    crate::perf_count(&crate::PERF_LIST_FREES, 1);
    if buffered {
        crate::cycle::graveyard_defer(list.ptr as usize, crate::cycle::CYCLE_KIND_LIST);
    } else {
        // SAFETY: Last owner, magic scrubbed, identity retired, not deferred to graveyard.
        unsafe { drop_list_shell(list.ptr as *mut ListImpl) };
    }
    // SAFETY: Detached handles were owned by this list under `tag`.
    unsafe { release_taken_elements(tag, elems) };
}

/// Drop a list's buffered mark (overflow, or a collector drain). Magic-
/// checked, so a list that already died and was freed is a no-op.
pub(crate) unsafe fn cycle_clear_list_buffered(handle: i64) {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_clear_buffered::<ListImpl>(handle) };
}

// --- collector-facing accessors ---------------------------------------------
//
// the collection pass runs with the world stopped; these keep the field
// layout private to this file and magic-check every handle so a bad edge
// degrades to None or a no-op.

/// Mark the list shared (see `share.rs`); true when this call set the mark.
pub(crate) unsafe fn list_mark_shared(handle: i64) -> bool {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_mark_shared::<ListImpl>(handle) }
}

/// The `pith_cc_visit` child code for an element kind, or `None` when the
/// elements are not graph nodes: primitives carry no counts, and strings and
/// bytes are leaves the free-time cascade releases (they cannot sit in a
/// cycle). The codes are the closure env tag codes, the one child-kind
/// numbering the collector speaks.
pub(crate) fn cycle_child_code(tag: ListTypeTag) -> Option<u8> {
    match tag {
        ListTypeTag::List => Some(child_kind::LIST),
        ListTypeTag::Map => Some(child_kind::MAP),
        ListTypeTag::Set => Some(child_kind::SET),
        ListTypeTag::Struct => Some(child_kind::STRUCT),
        ListTypeTag::Closure => Some(child_kind::CLOSURE),
        ListTypeTag::Channel => Some(child_kind::CHANNEL),
        _ => None,
    }
}

/// The list's current reference count, or `None` when the handle no longer
/// validates (the list died into the graveyard).
pub(crate) unsafe fn cycle_list_strong_count(handle: i64) -> Option<u32> {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_strong_count::<ListImpl>(handle) }
}

/// Add `delta` to the reference count: the collector's teardown guard.
pub(crate) unsafe fn cycle_list_guard_strong(handle: i64, delta: u32) {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_guard_strong::<ListImpl>(handle, delta) };
}

fn visit_list_children(impl_ref: &ListImpl, f: &mut dyn FnMut(i64, u8)) {
    let Some(code) = cycle_child_code(impl_ref.type_tag) else {
        return;
    };
    for i in 0..impl_ref.len() {
        if let Some(raw) = impl_ref.get_value(i) {
            if raw != 0 {
                f(raw, code);
            }
        }
    }
}

/// Report every element the list owns a count on, as (value, child code).
pub(crate) unsafe fn cycle_list_children(handle: i64, f: &mut dyn FnMut(i64, u8)) {
    // SAFETY: `with_list_ref_handle` validates `handle` before iterating its elements.
    unsafe { with_list_ref_handle(handle, |impl_ref| visit_list_children(impl_ref, f)) };
}

/// The destruction body of a garbage list: detach and clear storage while
/// holding `&mut`, then release every element after the borrow ends so cyclic
/// back-edges cannot alias `&mut ListImpl`.
pub(crate) unsafe fn cycle_list_release_elements(handle: i64) {
    // SAFETY: Collector holds the world stopped; `with_list_mut_handle` validates `handle`.
    let taken = unsafe { with_list_mut_handle(handle, take_elements_for_release) };
    if let Some((tag, elems)) = taken {
        // SAFETY: Detached handles were owned by `handle` under `tag`.
        unsafe { release_taken_elements(tag, elems) };
    }
}

/// Free a garbage list's shell: the tail of `pith_list_release` minus the
/// element cascade, which `cycle_list_release_elements` already ran. A shell
/// re-buffered during teardown parks in the graveyard so the fresh suspect
/// entry never dangles.
pub(crate) unsafe fn cycle_list_free_dead(handle: i64) {
    let read_buffered = |impl_ref: &ListImpl| {
        impl_ref
            .cycle_flags
            .load(std::sync::atomic::Ordering::Relaxed)
            & 1
            != 0
    };
    // SAFETY: `with_list_ref_handle` validates `handle` and scopes the borrow before free.
    let Some(buffered) = (unsafe { with_list_ref_handle(handle, read_buffered) }) else {
        return;
    };
    // SAFETY: Borrow ended above; collector owns this dead list exclusively.
    unsafe {
        (*(handle as *mut ListImpl)).magic = 0;
        retire_identity(handle as *mut ());
    }
    crate::perf_count(&crate::PERF_LIST_FREES, 1);
    if buffered && crate::cycle::cycle_gc_enabled() {
        crate::cycle::graveyard_defer(handle as usize, crate::cycle::CYCLE_KIND_LIST);
        return;
    }
    // SAFETY: Magic scrubbed, identity retired, and not deferred to graveyard.
    unsafe { drop_list_shell(handle as *mut ListImpl) };
}

/// Drop a list shell the graveyard parked: elements already released, magic
/// already scrubbed, registry entry already gone; only the box remains.
pub(crate) unsafe fn cycle_drop_list_shell(ptr: usize) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { drop_list_shell(ptr as *mut ListImpl) };
}

/// Free a dead list's box, recycle its shell into the per-thread pool, or
/// quarantine it.
unsafe fn drop_list_shell(ptr: *mut ListImpl) {
    // SAFETY: Caller passes a valid, solely owned `ListImpl` pointer whose
    // magic is already scrubbed and whose elements have been detached/cleared.
    unsafe {
        std::ptr::drop_in_place(ptr);
        let magic = std::ptr::addr_of_mut!((*ptr).magic);
        if crate::quarantine::bury(
            ptr as *mut u8,
            std::mem::size_of::<ListImpl>(),
            magic,
            crate::quarantine::Kind::List,
        ) {
            return;
        }
        if crate::runtime_core::pool::list_pool_return(ptr as *mut u8) {
            return;
        }
        std::alloc::dealloc(ptr as *mut u8, std::alloc::Layout::new::<ListImpl>());
    }
}

/// Retain a list handle: one more owner of this shared handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_retain_handle(handle: i64) {
    crate::perf::perf_rc_op(crate::perf::RC_LIST_RETAIN);
    // SAFETY: `retain_rc_handle` validates magic before atomic increment.
    unsafe { retain_rc_handle::<ListImpl>(handle) };
}

/// Release a list handle (internal Rust entrypoint without an `extern "C"`
/// nounwind barrier so `catch_unwind` around task/TLS teardown can contain
/// panicking element destructors).
pub(crate) unsafe fn release_list(handle: i64) {
    crate::perf::perf_rc_op(crate::perf::RC_LIST_RELEASE);
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        pith_list_release(PithList {
            ptr: handle as *mut (),
        });
    }
}

/// Release a list handle; frees the list and its owned elements at zero.
#[no_mangle]
pub unsafe extern "C" fn pith_list_release_handle(handle: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { release_list(handle) };
}
