//! List mutation entrypoints: push, insert, set, remove, clear, reverse.

use super::read::strict_index_bad_handle;
#[cfg(test)]
use super::retain_element;
use super::{
    displaced_element, element_tag_from_code, list_magic_ok, release_element,
    release_taken_elements, run_store_barrier, take_elements_for_release, with_list_mut,
    with_list_ref, ListImpl, ListTypeTag, PithList,
};

/// Push element to end of list (internal/test helper).
///
/// # Safety
/// * `elem` must point to valid data of size `elem_size`
#[cfg(test)]
pub(crate) unsafe fn pith_list_push(list: *mut PithList, elem: *const u8, elem_size: i64) {
    if list.is_null() || elem.is_null() {
        return;
    }

    // SAFETY: `list` is non-null per caller contract.
    let list_val = unsafe { *list };
    // SAFETY: Magic check validates `list_val.ptr` before inspecting metadata.
    if !unsafe { list_magic_ok(list_val.ptr as *const ()) } {
        return;
    }
    // SAFETY: Caller guarantees `elem` points to `elem_size` readable bytes.
    let elem_slice = unsafe { std::slice::from_raw_parts(elem, elem_size as usize) };
    let prep = {
        // SAFETY: Magic validated above; short shared borrow ends before retain/share.
        let impl_ref = unsafe { &*(list_val.ptr as *const ListImpl) };
        if impl_ref.elem_size != elem_size as usize {
            eprintln!("pith: list element size mismatch");
            return;
        }
        (impl_ref.type_tag, impl_ref.is_shared(), impl_ref.uses_value_storage())
    };
    if prep.2 {
        // SAFETY: No `&mut ListImpl` is live; value matches `prep.0`.
        unsafe {
            run_store_barrier(
                prep.0,
                ListTypeTag::Primitive,
                prep.1,
                false,
                ListImpl::read_i64_padded(elem_slice),
            );
        }
    } else if prep.0 != ListTypeTag::Primitive {
        // SAFETY: No `&mut ListImpl` is live; value matches `prep.0`.
        unsafe { retain_element(prep.0, ListImpl::read_i64_padded(elem_slice)) };
    }
    // SAFETY: `list_val.ptr` validated above; barrier does not free or resize `list_val`.
    let impl_mut = unsafe { &mut *(list_val.ptr as *mut ListImpl) };
    crate::perf_stats!(PERF_LIST_PUSHES += 1);
    impl_mut.push(elem_slice);
}

/// Push an i64-sized value into a list using the list handle directly.
/// This is a simpler ABI used by generated method calls. The caller keeps
/// its own count and the list takes one of its own.
#[no_mangle]
pub unsafe extern "C" fn pith_list_push_value(list: PithList, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { push_value_inner(list, value, false) };
}

/// Push a value the caller owns and is about to stop tracking: a freshly
/// built string, a collection literal, a transferred call result. The list
/// keeps the count the caller was holding instead of adding a second one,
/// which is what leaves a directly stored temporary with exactly one owner.
///
/// An untagged list holds no counts at all, so there is nothing for it to
/// take: the caller's count stays outstanding, exactly as it did before.
/// That is a leak rather than an element the list cannot keep alive, which
/// is why the ownership decision lives here and not in the emitter.
#[no_mangle]
pub unsafe extern "C" fn pith_list_push_value_owned(list: PithList, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { push_value_inner(list, value, true) };
}

/// Adopt `elem_tag` when the list is empty and untagged, returning the barrier
/// metadata `(list_tag, extra_unadopted_tag, is_shared)` before releasing
/// `&mut ListImpl` so the retain and share barrier run without aliasing UB.
#[inline(always)]
fn prepare_kind_barrier(impl_ref: &mut ListImpl, elem_tag: i64) -> (ListTypeTag, ListTypeTag, bool) {
    let tag = element_tag_from_code(elem_tag as i32);
    let owns = impl_ref.adopt_element_tag(tag);
    let extra = if !owns && tag != ListTypeTag::Primitive {
        tag
    } else {
        ListTypeTag::Primitive
    };
    (impl_ref.type_tag, extra, impl_ref.is_shared())
}

/// Push a borrowed value of a named heap kind. The list adopts the kind when
/// it has none (`ListImpl::adopt_element_tag`) and takes the one count it
/// needs, which is what lets the caller stop adding a compensating one.
///
/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_push_value_kind(list: PithList, value: i64, elem_tag: i64) {
    // SAFETY: Magic check validates `list.ptr` before mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let (tag, extra, is_shared) = {
        // SAFETY: Magic validated above; borrow ends before `run_store_barrier`.
        let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
        prepare_kind_barrier(impl_mut, elem_tag)
    };
    // SAFETY: No `&mut ListImpl` is live; `value` matches `elem_tag`.
    unsafe { run_store_barrier(tag, extra, is_shared, false, value) };
    // SAFETY: `list.ptr` remains valid across `run_store_barrier`.
    let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
    crate::perf_stats!(PERF_LIST_PUSHES += 1);
    impl_mut.push_value(value);
}

/// Insert a borrowed value of a named heap kind at an index.
///
/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_insert_value_kind(
    list: PithList,
    index: i64,
    value: i64,
    elem_tag: i64,
) {
    // SAFETY: Magic check validates `list.ptr` before mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let (tag, extra, is_shared) = {
        // SAFETY: Magic validated above; borrow ends before `run_store_barrier`.
        let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
        prepare_kind_barrier(impl_mut, elem_tag)
    };
    // SAFETY: No `&mut ListImpl` is live; `value` matches `elem_tag`.
    unsafe { run_store_barrier(tag, extra, is_shared, false, value) };
    // SAFETY: `list.ptr` remains valid across `run_store_barrier`.
    let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
    crate::perf_stats!(PERF_LIST_INSERTS += 1);
    impl_mut.insert_value_at(index.max(0) as usize, value);
}

/// Overwrite an element with a borrowed value of a named heap kind. An index
/// store always lands in a non-empty list, so this never adopts; it either
/// finds the kind it was handed or falls back like the others.
///
/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_kind(
    list: PithList,
    index: i64,
    value: i64,
    elem_tag: i64,
) {
    // SAFETY: Magic check validates `list.ptr` before mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let idx = index as usize;
    let prep = {
        // SAFETY: Magic validated above; borrow ends before `run_store_barrier`.
        let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
        crate::perf_stats!(PERF_LIST_SETS += 1);
        if idx >= impl_mut.len() {
            return;
        }
        prepare_kind_barrier(impl_mut, elem_tag)
    };
    // SAFETY: No `&mut ListImpl` is live; `value` matches `elem_tag`.
    unsafe { run_store_barrier(prep.0, prep.1, prep.2, false, value) };
    let displaced = {
        // SAFETY: `list.ptr` remains valid across `run_store_barrier`; `idx` is still in bounds.
        let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
        let displaced = displaced_element(impl_mut, idx);
        impl_mut.set_value(idx, value);
        displaced.map(|raw| (impl_mut.type_tag, raw))
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `list` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
unsafe fn push_value_inner(list: PithList, value: i64, takes_caller_count: bool) {
    // SAFETY: Magic check validates `list.ptr` before inspecting/mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let (tag, is_shared) = {
        // SAFETY: Magic validated above; short shared borrow ends before retain/share.
        let impl_ref = unsafe { &*(list.ptr as *const ListImpl) };
        (impl_ref.type_tag, impl_ref.is_shared())
    };
    // SAFETY: No `&mut ListImpl` is live; `value` matches `tag`.
    unsafe { run_store_barrier(tag, ListTypeTag::Primitive, is_shared, takes_caller_count, value) };
    // SAFETY: `list.ptr` remains valid across `run_store_barrier`.
    let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
    crate::perf_stats!(PERF_LIST_PUSHES += 1);
    impl_mut.push_value(value);
}

/// Insert an element at an index, shifting the tail right. A negative
/// index clamps to the front, past-the-end clamps to a push. The list
/// takes an owner's count for tagged element kinds, like push.
#[no_mangle]
pub unsafe extern "C" fn pith_list_insert_value(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_value_inner(list, index, value, false) };
}

/// Insert a value the caller owns and is about to stop tracking. The list
/// keeps the count the caller was holding instead of adding a second one,
/// the same transfer `pith_list_push_value_owned` performs, and, like it,
/// takes nothing when the list is untagged, so the caller's count stays
/// outstanding rather than leaving the list pointing at a freed element.
#[no_mangle]
pub unsafe extern "C" fn pith_list_insert_value_owned(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_value_inner(list, index, value, true) };
}

unsafe fn insert_value_inner(list: PithList, index: i64, value: i64, takes_caller_count: bool) {
    // SAFETY: Magic check validates `list.ptr` before inspecting/mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let (tag, is_shared) = {
        // SAFETY: Magic validated above; short shared borrow ends before retain/share.
        let impl_ref = unsafe { &*(list.ptr as *const ListImpl) };
        (impl_ref.type_tag, impl_ref.is_shared())
    };
    // SAFETY: No `&mut ListImpl` is live; `value` matches `tag`.
    unsafe { run_store_barrier(tag, ListTypeTag::Primitive, is_shared, takes_caller_count, value) };
    // SAFETY: `list.ptr` remains valid across `run_store_barrier`.
    let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
    crate::perf_stats!(PERF_LIST_INSERTS += 1);
    impl_mut.insert_value_at(index.max(0) as usize, value);
}

/// Set element at index (value-based API, stores i64).
#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_value_inner(list, index, value, false) };
}

/// Set element at index with a value the caller owns. The list takes the
/// caller's count rather than adding one, the same transfer
/// `pith_list_push_value_owned` performs.
#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_owned(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_value_inner(list, index, value, true) };
}

/// Set an element the compiler knows is a scalar (an Int, Float, Bool or a
/// plain enum tag). A list of scalars is primitive, so the word goes in as
/// is, with nothing to retain or release: the call never frees anything or
/// runs a `drop`. The codegen's loop pass relies on that to treat the call
/// as leaving every list header alone. A list tagged for counted elements,
/// which a scalar never goes into, would still take the counting path.
#[no_mangle]
pub unsafe extern "C" fn pith_list_set_scalar(list: PithList, index: i64, value: i64) {
    // SAFETY: Magic check validates `list.ptr` before inspecting/mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let is_primitive = {
        // SAFETY: Magic validated above; short shared borrow ends before any mutation.
        let impl_ref = unsafe { &*(list.ptr as *const ListImpl) };
        impl_ref.type_tag == ListTypeTag::Primitive
    };
    if !is_primitive {
        // SAFETY: Preconditions forwarded from caller.
        unsafe { set_value_inner(list, index, value, false) };
        return;
    }
    // SAFETY: `list.ptr` validated above and holds primitive elements (no retain/share/release).
    let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
    crate::perf_stats!(PERF_LIST_SETS += 1);
    let idx = index as usize;
    if idx < impl_mut.len() {
        impl_mut.set_value(idx, value);
    }
}

unsafe fn set_value_inner(list: PithList, index: i64, value: i64, takes_caller_count: bool) {
    // SAFETY: Magic check validates `list.ptr` before inspecting/mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let idx = index as usize;
    let (tag, is_shared, in_bounds) = {
        // SAFETY: Magic validated above; short shared borrow ends before retain/share.
        let impl_ref = unsafe { &*(list.ptr as *const ListImpl) };
        (impl_ref.type_tag, impl_ref.is_shared(), idx < impl_ref.len())
    };
    crate::perf_stats!(PERF_LIST_SETS += 1);
    if !in_bounds {
        // an index outside the list stores nothing, so an owned value the
        // caller handed over has nobody else to release it.
        if takes_caller_count && tag != ListTypeTag::Primitive {
            // SAFETY: Caller transferred ownership of `value` under `tag`.
            unsafe { release_element(tag, value) };
        }
        return;
    }
    // retain/share the incoming element before dropping the count on what it
    // displaces, and outside `&mut ListImpl` so cyclic writes never alias.
    // SAFETY: No `&mut ListImpl` is live; `value` matches `tag`.
    unsafe { run_store_barrier(tag, ListTypeTag::Primitive, is_shared, takes_caller_count, value) };
    let displaced = {
        // SAFETY: `list.ptr` remains valid across `run_store_barrier`; `idx` is in bounds.
        let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
        let displaced = displaced_element(impl_mut, idx);
        impl_mut.set_value(idx, value);
        displaced.map(|raw| (impl_mut.type_tag, raw))
    };
    if let Some((dtag, raw)) = displaced {
        // SAFETY: `raw` was owned by `list` under `dtag`.
        unsafe { release_element(dtag, raw) };
    }
}

// The strict stores behind `xs[i] = v`. The stores above ignore an index
// outside the list, which `.set(i, v)` and std internals rely on; an index
// assignment is a program bug there and stops with the same error a read
// gives. The codegen inlines the in-bounds store of a primitive list and only
// calls these on its slow path, so the extra check costs nothing on the hot
// path.
#[cold]
#[inline(never)]
fn strict_store_out_of_bounds(index: i64, len: i64) -> ! {
    crate::failure::fail(format!(
        "list index out of bounds: {} for list of length {}",
        index, len
    ))
}

#[inline]
unsafe fn check_store_index(list: PithList, index: i64) {
    // SAFETY: `with_list_ref` validates `list` before reading its length.
    let Some(len) = (unsafe { with_list_ref(list, |impl_ref| impl_ref.len() as i64) }) else {
        strict_index_bad_handle();
    };
    if index < 0 || index >= len {
        strict_store_out_of_bounds(index, len);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_strict(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        set_value_inner(list, index, value, false);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_owned_strict(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        set_value_inner(list, index, value, true);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_scalar_strict(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        pith_list_set_scalar(list, index, value);
    }
}

// The checked stores behind `xs[i] = v` inside a fallible function, where a
// bad index fails the function instead of stopping the process. Each returns
// 1 when it stored and 0 for an index outside the list (or a dead handle),
// and on 0 it leaves the value with the caller, whose miss arm releases an
// owned one before it fails. The codegen inlines the in-bounds store of a
// primitive list and hands back its own bounds test as the flag, so the store
// and the check are one compare.

/// Whether `index` is inside the list behind `list`; false for a dead handle.
unsafe fn store_index_in_bounds(list: PithList, index: i64) -> bool {
    // SAFETY: `with_list_ref` validates `list` before checking bounds.
    unsafe { with_list_ref(list, |impl_ref| index >= 0 && (index as usize) < impl_ref.len()) }
        .unwrap_or(false)
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_checked(list: PithList, index: i64, value: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { store_index_in_bounds(list, index) } {
        return 0;
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_value_inner(list, index, value, false) };
    1
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_owned_checked(
    list: PithList,
    index: i64,
    value: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { store_index_in_bounds(list, index) } {
        return 0;
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_value_inner(list, index, value, true) };
    1
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_scalar_checked(list: PithList, index: i64, value: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    if !unsafe { store_index_in_bounds(list, index) } {
        return 0;
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { pith_list_set_scalar(list, index, value) };
    1
}

/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_kind_strict(
    list: PithList,
    index: i64,
    value: i64,
    elem_tag: i64,
) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        pith_list_set_value_kind(list, index, value, elem_tag);
    }
}
/// Set element at index (copies from elem buffer; test-only legacy helper).
///
/// Returns true if successful, false if index out of bounds
#[cfg(test)]
pub(super) unsafe fn pith_list_set(
    list: PithList,
    index: i64,
    elem: *const u8,
    elem_size: i64,
) -> bool {
    if elem.is_null() {
        return false;
    }
    // SAFETY: Magic check validates `list.ptr` before inspecting/mutating it.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return false;
    }
    let prep = {
        // SAFETY: Magic validated above; short shared borrow ends before retain/share.
        let impl_ref = unsafe { &*(list.ptr as *const ListImpl) };
        crate::perf_stats!(PERF_LIST_SETS += 1);
        if index < 0 || index >= impl_ref.len() as i64 {
            return false;
        }
        if impl_ref.elem_size != elem_size as usize {
            eprintln!("pith: list element size mismatch");
            return false;
        }
        (impl_ref.type_tag, impl_ref.is_shared(), impl_ref.uses_value_storage())
    };
    // SAFETY: Caller guarantees `elem` points to `elem_size` readable bytes.
    let elem_slice = unsafe { std::slice::from_raw_parts(elem, elem_size as usize) };
    let word = ListImpl::read_i64_padded(elem_slice);
    // retain/share the incoming element before dropping the count on what it
    // displaces, outside `&mut ListImpl` so `l[i] = l` cannot alias.
    if prep.2 {
        // SAFETY: No `&mut ListImpl` is live; value matches `prep.0`.
        unsafe { run_store_barrier(prep.0, ListTypeTag::Primitive, prep.1, false, word) };
    } else if prep.0 != ListTypeTag::Primitive {
        // SAFETY: No `&mut ListImpl` is live; value matches `prep.0`.
        unsafe { retain_element(prep.0, word) };
    }
    let displaced = {
        // SAFETY: `list.ptr` remains valid across the barrier; `index` is still in bounds.
        let impl_mut = unsafe { &mut *(list.ptr as *mut ListImpl) };
        let displaced = displaced_element(impl_mut, index as usize);
        impl_mut.set(index as usize, elem_slice);
        displaced.map(|raw| (impl_mut.type_tag, raw))
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `list` under `tag`; `&mut ListImpl` borrow has ended.
        unsafe { release_element(tag, raw) };
    }
    true
}

#[inline(always)]
unsafe fn list_remove_value_impl(
    impl_ref: &mut ListImpl,
    index: i64,
) -> (i64, Option<(ListTypeTag, i64)>) {
    crate::perf_stats!(PERF_LIST_REMOVES += 1);

    if index < 0 || index >= impl_ref.len() as i64 {
        return (0, None);
    }

    let displaced = displaced_element(impl_ref, index as usize);
    impl_ref.remove(index as usize);
    (1, displaced.map(|raw| (impl_ref.type_tag, raw)))
}

/// Remove the element at `index`, with the list handle passed by value
/// rather than through a pointer to it. Returns 1 when an element was
/// removed and 0 otherwise.
#[no_mangle]
pub unsafe extern "C" fn pith_list_remove_value(list: PithList, index: i64) -> i64 {
    // SAFETY: `with_list_mut` validates `list`; release displaced element after borrow ends.
    let res = unsafe { with_list_mut(list, |impl_ref| list_remove_value_impl(impl_ref, index)) };
    let Some((ok, displaced)) = res else {
        return 0;
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `list` under `tag`.
        unsafe { release_element(tag, raw) };
    }
    ok
}

/// Clear all elements from list (by-value variant)
#[no_mangle]
pub unsafe extern "C" fn pith_list_clear_value(list: PithList) {
    // Detach storage while holding `&mut`, then release elements after the
    // borrow ends so re-entrant `Drop` methods or `isolate_call` aborts can
    // never observe freed handles or alias `&mut ListImpl`.
    // SAFETY: `with_list_mut` validates `list` before detaching its storage.
    let taken = unsafe { with_list_mut(list, take_elements_for_release) };
    if let Some((tag, elems)) = taken {
        // SAFETY: Detached handles were owned by `list` under `tag`.
        unsafe { release_taken_elements(tag, elems) };
    }
}

/// Reverse the list in place, with the handle passed by value.
#[no_mangle]
pub unsafe extern "C" fn pith_list_reverse_value(list: PithList) {
    // SAFETY: Delegates directly to `pith_list_reverse`.
    unsafe { pith_list_reverse(list) };
}

fn list_reverse_impl(impl_ref: &mut ListImpl) {
    if impl_ref.uses_value_storage() {
        impl_ref.values8.reverse();
        impl_ref.sync_value_view();
    } else {
        impl_ref.elements.reverse();
    }
}

/// Reverse list elements in-place (internal helper behind `pith_list_reverse_value`).
pub(crate) unsafe fn pith_list_reverse(list: PithList) {
    // SAFETY: `with_list_mut` validates `list` before reversing it.
    unsafe { with_list_mut(list, list_reverse_impl) };
}

/// Append every element of `src` onto `dst`, retaining heap elements under
/// `dst`'s element tag (and adopting `src`'s tag if `dst` is empty and
/// untagged). Safely handles `dst == src` self-extension and cyclic graphs
/// without aliasing `&mut ListImpl`.
#[no_mangle]
pub unsafe extern "C" fn pith_list_extend(dst: PithList, src: PithList) {
    // SAFETY: Magic checks validate `dst` and `src` before dereferencing them.
    if !unsafe { list_magic_ok(dst.ptr as *const ()) } {
        return;
    }
    if dst.ptr == src.ptr {
        let (uses_vals, n, tag, is_shared) = {
            // SAFETY: Magic validated above; short shared borrow ends before mutation.
            let same = unsafe { &*(dst.ptr as *const ListImpl) };
            let uses_vals = same.uses_value_storage();
            let n = if uses_vals { same.values8.len() } else { same.elements.len() };
            (uses_vals, n, same.type_tag, same.is_shared())
        };
        if n == 0 {
            return;
        }
        if uses_vals {
            crate::perf_stats!(PERF_LIST_PUSHES += n);
            if tag != ListTypeTag::Primitive {
                // SAFETY: Hold only `&ListImpl` (never `&mut`) across retain/share so
                // cyclic self-references (`xs.push(xs); xs.extend(xs)`) are sound.
                let same = unsafe { &*(dst.ptr as *const ListImpl) };
                for &val in &same.values8 {
                    // SAFETY: Elements in `same` match `tag`, and no `&mut ListImpl` is live.
                    unsafe { run_store_barrier(tag, ListTypeTag::Primitive, is_shared, false, val) };
                }
            }
            // SAFETY: Shared borrow ended above; no retain/share runs under `&mut`.
            let same = unsafe { &mut *(dst.ptr as *mut ListImpl) };
            same.values8.extend_from_within(..);
            same.sync_value_view();
        } else {
            // SAFETY: Non-value byte-vec elements hold no counted handles.
            let same = unsafe { &mut *(dst.ptr as *mut ListImpl) };
            let copy = same.elements.clone();
            same.elements.extend(copy);
        }
        return;
    }

    if !unsafe { list_magic_ok(src.ptr as *const ()) } {
        return;
    }
    let (elem_size_match, uses_vals, n, src_tag) = {
        // SAFETY: Both pointers validated above; shared borrows cannot conflict.
        let dst_ref = unsafe { &*(dst.ptr as *const ListImpl) };
        let src_ref = unsafe { &*(src.ptr as *const ListImpl) };
        let uses_vals = dst_ref.uses_value_storage();
        let n = if uses_vals { src_ref.values8.len() } else { src_ref.elements.len() };
        (dst_ref.elem_size == src_ref.elem_size, uses_vals, n, src_ref.type_tag)
    };
    if !elem_size_match || n == 0 {
        return;
    }
    if !uses_vals {
        // SAFETY: `dst` and `src` are validated, distinct, and hold raw byte vecs.
        let dst_mut = unsafe { &mut *(dst.ptr as *mut ListImpl) };
        let src_ref = unsafe { &*(src.ptr as *const ListImpl) };
        dst_mut.elements.extend(src_ref.elements.iter().cloned());
        return;
    }
    // Adopt `src_tag` under a short `&mut dst` borrow that ends before retain/share.
    let (retain_tag, is_shared) = {
        // SAFETY: `dst` validated above; no other reference to `dst` exists here.
        let dst_mut = unsafe { &mut *(dst.ptr as *mut ListImpl) };
        let _ = dst_mut.adopt_element_tag(src_tag);
        // If `dst` could not adopt `src_tag` (e.g. non-empty untagged list),
        // still retain and share under `src_tag` so copied heap elements
        // never dangle or race (leak rather than UAF).
        let retain_tag = if dst_mut.type_tag != ListTypeTag::Primitive {
            dst_mut.type_tag
        } else {
            src_tag
        };
        (retain_tag, dst_mut.is_shared())
    };
    crate::perf_stats!(PERF_LIST_PUSHES += n);
    if retain_tag != ListTypeTag::Primitive {
        // SAFETY: Only `&src` is live here (no `&mut dst`), so `src` containing `dst`
        // (directly or transitively) cannot alias `&mut ListImpl`.
        let src_ref = unsafe { &*(src.ptr as *const ListImpl) };
        for &val in &src_ref.values8 {
            // SAFETY: Elements in `src_ref` match `retain_tag`.
            unsafe { run_store_barrier(retain_tag, ListTypeTag::Primitive, is_shared, false, val) };
        }
    }
    // SAFETY: `dst` and `src` are validated and distinct; no retain/share runs here.
    let dst_mut = unsafe { &mut *(dst.ptr as *mut ListImpl) };
    let src_ref = unsafe { &*(src.ptr as *const ListImpl) };
    dst_mut.values8.extend_from_slice(&src_ref.values8);
    dst_mut.sync_value_view();
}
