//! Map reference-counting lifecycle, teardown, sharing, and cycle-GC hooks.

use crate::collections::key::{IntTable, KeyTable};
use super::{with_map_mut_handle, with_map_ref_handle, MapImpl, MapVal, PithMap};
use crate::collections::list::{release_element, ListTypeTag};
use crate::collections::{
    cycle_clear_buffered, cycle_guard_strong, cycle_mark_shared, cycle_strong_count,
    dec_cycle_rc_for_release, retain_rc_handle,
};

/// Detached backing storage taken out of a `MapImpl` in O(1) so callers can
/// drop `&mut MapImpl` (and free the shell on final release) before cascading
/// child-value releases.
pub(super) enum DetachedValues {
    Empty,
    Int8(IntTable),
    General(KeyTable<MapVal>),
}

impl MapImpl {
    /// Detach and clear every stored entry, returning `(val_tag, detached)`
    /// so callers drop `&mut MapImpl` (and, on final release, scrub magic and
    /// free the shell) BEFORE releasing any child values. Primitive maps clear
    /// with zero allocation, and heap-valued maps detach their table in O(1).
    #[must_use]
    pub(super) fn take_values_for_release(&mut self) -> (ListTypeTag, DetachedValues) {
        if !self.val_is_heap() {
            self.clear();
            return (ListTypeTag::Primitive, DetachedValues::Empty);
        }
        let tag = self.val_tag;
        if let Some(fast) = &mut self.int_values8 {
            if fast.is_empty() {
                return (ListTypeTag::Primitive, DetachedValues::Empty);
            }
            return (tag, DetachedValues::Int8(std::mem::take(fast)));
        }
        if self.data.is_empty() {
            return (ListTypeTag::Primitive, DetachedValues::Empty);
        }
        (tag, DetachedValues::General(std::mem::take(&mut self.data)))
    }
}

/// Maps with at least this many heap values release them in memory order.
const ORDERED_RELEASE_MIN: usize = 1024;

/// Release heap values detached by `MapImpl::take_values_for_release`.
///
/// # Safety
/// Every handle in `vals` must hold one count of kind `tag`.
pub(super) unsafe fn release_taken_values(tag: ListTypeTag, vals: DetachedValues) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        match vals {
            DetachedValues::Empty => {}
            DetachedValues::Int8(map) => release_words(tag, map.len(), map.into_values()),
            DetachedValues::General(map) => {
                release_words(tag, map.len(), map.into_values().filter_map(|val| val.word()))
            }
        }
    }
}

/// Release the `len` handles in `words`, in memory order when there are many.
///
/// # Safety
/// Every handle in `words` must hold one count of kind `tag`.
unsafe fn release_words(tag: ListTypeTag, len: usize, words: impl Iterator<Item = i64>) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if len < ORDERED_RELEASE_MIN {
            release_each(tag, words);
        } else {
            release_in_memory_order(tag, words.collect());
        }
    }
}

/// Release the handles in `words`, in memory order.
///
/// # Safety
/// Every handle in `words` must hold one count of kind `tag`.
pub(crate) unsafe fn release_in_memory_order(tag: ListTypeTag, words: Vec<i64>) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { release_each(tag, in_memory_order(words).into_iter()) }
}

/// Release every handle in `words`, choosing the kind once for all of them.
///
/// # Safety
/// Every handle in `words` must hold one count of kind `tag`.
unsafe fn release_each(tag: ListTypeTag, words: impl Iterator<Item = i64>) {
    let handles = words.filter(|&raw| raw != 0);
    // SAFETY: The map owned one count of kind `tag` on each handle.
    unsafe {
        match tag {
            ListTypeTag::Struct => {
                let switches = crate::switches::get();
                handles.for_each(|raw| crate::runtime_core::release_struct_for(raw, switches));
            }
            ListTypeTag::String => handles.for_each(|raw| crate::pith_cstring_release(raw as *const i8)),
            _ => handles.for_each(|raw| release_element(tag, raw)),
        }
    }
}

/// Put handles in memory order, highest first.
///
/// A table holds its values in hash order. Releasing them in that order visits
/// the heap at random, and it leaves the struct pool's free list in that order
/// too, so whatever the program builds next is scattered as well. The free list
/// hands out the last block it was given, so the highest block goes first and
/// the next structs are laid out upwards.
///
/// This is one counting pass with a bucket for every few handles. Handles that
/// share a bucket are close together and keep the order they came in.
pub(super) fn in_memory_order(handles: Vec<i64>) -> Vec<i64> {
    let bounds = |(low, high): (i64, i64), &at: &i64| (low.min(at), high.max(at));
    let (low, high) = handles.iter().fold((i64::MAX, i64::MIN), bounds);
    // two at least, so that `shift` stays below the width of the span
    let buckets = (handles.len() / 4).next_power_of_two().max(2);
    let span_bits = u64::BITS - (high.wrapping_sub(low) as u64).leading_zeros();
    let shift = span_bits.saturating_sub(buckets.trailing_zeros());
    let bucket = |at: i64| (high.wrapping_sub(at) as u64 >> shift) as usize;

    let mut next = vec![0usize; buckets];
    for &at in &handles {
        next[bucket(at)] += 1;
    }
    // turn each count into the place of the bucket's first handle
    let mut start = 0;
    for slot in &mut next {
        start += std::mem::replace(slot, start);
    }
    let mut ordered = vec![0; handles.len()];
    for &at in &handles {
        let slot = &mut next[bucket(at)];
        ordered[*slot] = at;
        *slot += 1;
    }
    ordered
}

/// Release map and free memory
pub(crate) unsafe fn pith_map_release(map: PithMap) {
    // SAFETY: `dec_cycle_rc_for_release` validates magic, runs the suspect hook
    // while our strong count is still held, and returns `Some(buffered)` only
    // after observing the final strong count with acquire synchronization.
    let Some(buffered) = (unsafe { dec_cycle_rc_for_release::<MapImpl>(map.ptr as *const ()) })
    else {
        return;
    };

    // Detach values, scrub magic, and retire/free the shell BEFORE releasing
    // child values so a child's `Drop` hitting a GC safepoint can never observe
    // this dying map as a live root (and an `isolate_call` longjmp cannot leak
    // the shell).
    // SAFETY: Last strong count observed with acquire; no `&MapImpl` borrow is
    // live so exclusive `&mut MapImpl` access cannot alias.
    let (tag, vals) = unsafe {
        let impl_mut = &mut *(map.ptr as *mut MapImpl);
        let taken = impl_mut.take_values_for_release();
        impl_mut.magic = 0;
        taken
    };
    if buffered {
        crate::cycle::graveyard_defer(map.ptr as usize, crate::cycle::CYCLE_KIND_MAP);
    } else {
        // SAFETY: Last owner, magic scrubbed, not deferred to graveyard.
        unsafe { drop_map_shell(map.ptr as *mut MapImpl) };
    }
    // SAFETY: Detached handles were owned by this map under `tag`.
    unsafe { release_taken_values(tag, vals) };
}

/// Drop a map's buffered mark (overflow, or a collector drain). Magic-
/// checked, so a map that already died and was freed is a no-op.
pub(crate) unsafe fn cycle_clear_map_buffered(handle: i64) {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_clear_buffered::<MapImpl>(handle) };
}

// --- collector-facing accessors ---------------------------------------------
//
// mirrors the list accessors: the collection pass holds the world stopped,
// and every entry point magic-checks so a bad edge degrades to None or a
// no-op rather than a wild read.

/// The map's current reference count, or `None` when the handle no longer
/// validates (the map died into the graveyard).
pub(crate) unsafe fn cycle_map_strong_count(handle: i64) -> Option<u32> {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_strong_count::<MapImpl>(handle) }
}

/// Add `delta` to the reference count: the collector's teardown guard.
pub(crate) unsafe fn cycle_map_guard_strong(handle: i64, delta: u32) {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_guard_strong::<MapImpl>(handle, delta) };
}

/// Mark the map shared (see `share.rs`); true when this call set the mark.
pub(crate) unsafe fn map_mark_shared(handle: i64) -> bool {
    // SAFETY: Forwarded to magic-checked shared helper.
    unsafe { cycle_mark_shared::<MapImpl>(handle) }
}

fn visit_map_children(impl_ref: &MapImpl, f: &mut dyn FnMut(i64, u8)) {
    let Some(code) = crate::collections::list::cycle_child_code(impl_ref.val_tag) else {
        return;
    };
    if let Some(fast) = &impl_ref.int_values8 {
        for &raw in fast.values() {
            if raw != 0 {
                f(raw, code);
            }
        }
        return;
    }
    for val in impl_ref.data.values() {
        match val.word() {
            Some(raw) if raw != 0 => f(raw, code),
            _ => {}
        }
    }
}

pub(crate) unsafe fn cycle_map_children(handle: i64, f: &mut dyn FnMut(i64, u8)) {
    // SAFETY: `with_map_ref_handle` validates `handle` before iterating its values.
    unsafe { with_map_ref_handle(handle, |impl_ref| visit_map_children(impl_ref, f)) };
}

/// The destruction body of a garbage map: detach and clear storage while
/// holding `&mut`, then release every value after the borrow ends so cyclic
/// back-edges cannot alias `&mut MapImpl`.
pub(crate) unsafe fn cycle_map_release_values(handle: i64) {
    // SAFETY: Collector holds the world stopped; `with_map_mut_handle` validates `handle`.
    let taken = unsafe { with_map_mut_handle(handle, MapImpl::take_values_for_release) };
    if let Some((tag, vals)) = taken {
        // SAFETY: Detached handles were owned by `handle` under `tag`.
        unsafe { release_taken_values(tag, vals) };
    }
}

/// Free a garbage map's shell: the tail of `pith_map_release` minus the value
/// cascade, which `cycle_map_release_values` already ran. A shell re-buffered
/// during teardown parks in the graveyard so the fresh suspect entry never
/// dangles.
pub(crate) unsafe fn cycle_map_free_dead(handle: i64) {
    let read_buffered = |impl_ref: &MapImpl| {
        impl_ref
            .cycle_flags
            .load(std::sync::atomic::Ordering::Relaxed)
            & 1
            != 0
    };
    // SAFETY: `with_map_ref_handle` validates `handle` and scopes the borrow before free.
    let Some(buffered) = (unsafe { with_map_ref_handle(handle, read_buffered) }) else {
        return;
    };
    // SAFETY: Borrow ended above; collector owns this dead map exclusively.
    unsafe { (*(handle as *mut MapImpl)).magic = 0 };
    if buffered && crate::cycle::cycle_gc_enabled() {
        crate::cycle::graveyard_defer(handle as usize, crate::cycle::CYCLE_KIND_MAP);
        return;
    }
    // SAFETY: Magic scrubbed and not deferred to graveyard.
    unsafe { drop_map_shell(handle as *mut MapImpl) };
}

/// Drop a map shell the graveyard parked: values already released, magic
/// already scrubbed, registry entry already gone; only the box remains.
pub(crate) unsafe fn cycle_drop_map_shell(ptr: usize) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { drop_map_shell(ptr as *mut MapImpl) };
}

/// Free a dead map's box, or quarantine it.
unsafe fn drop_map_shell(ptr: *mut MapImpl) {
    // SAFETY: Caller passes a valid `Box::into_raw` `MapImpl` pointer to free or quarantine.
    unsafe {
        let magic = std::ptr::addr_of_mut!((*ptr).magic);
        crate::quarantine::free_box(ptr, magic, crate::quarantine::Kind::Map);
    }
}
/// Retain a map handle: one more owner of this shared handle.
#[no_mangle]
pub unsafe extern "C" fn pith_map_retain_handle(handle: i64) {
    crate::perf::perf_rc_op(crate::perf::RC_MAP_RETAIN);
    // SAFETY: `retain_rc_handle` validates magic before atomic increment.
    unsafe { retain_rc_handle::<MapImpl>(handle) };
}

/// Release a map handle (internal Rust entrypoint without an `extern "C"`
/// nounwind barrier so `catch_unwind` around task/TLS teardown can contain
/// panicking value destructors).
pub(crate) unsafe fn release_map(handle: i64) {
    crate::perf::perf_rc_op(crate::perf::RC_MAP_RELEASE);
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        pith_map_release(PithMap {
            ptr: handle as *mut (),
        });
    }
}

/// Release a map handle; frees the map and its owned values at zero.
#[no_mangle]
pub unsafe extern "C" fn pith_map_release_handle(handle: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { release_map(handle) };
}
