//! List mutation entrypoints: push, insert, set, remove, clear, reverse.

use super::read::strict_index_bad_handle;
use super::{
    displaced_element, element_tag_from_code, list_magic_ok, release_element, release_strings,
    release_taken_elements, retain_element, take_elements_for_release, with_list_mut,
    with_list_ref, ListImpl, ListTypeTag, PithList,
};

/// What a list does with a value it is about to hold: take a count of it, and mark it
/// shared if the list is. This runs while no `&mut` borrow of the list is live, since
/// the value can lead back to the list (`xs.push(xs)`).
#[derive(Clone, Copy)]
struct StoreBarrier {
    tag: ListTypeTag,
    is_shared: bool,
    takes_caller_count: bool,
}

impl StoreBarrier {
    /// The barrier of a store that says nothing about the kind of its value.
    #[inline(always)]
    fn of(list: &ListImpl, takes_caller_count: bool) -> Self {
        StoreBarrier { tag: list.type_tag, is_shared: list.is_shared(), takes_caller_count }
    }

    #[inline(always)]
    unsafe fn run(self, value: i64) {
        if self.tag == ListTypeTag::Primitive {
            return;
        }
        if !self.takes_caller_count {
            // SAFETY: `value` matches `tag` per caller contract.
            unsafe { retain_element(self.tag, value) };
        }
        if self.is_shared {
            // SAFETY: `value` matches `tag` per caller contract.
            unsafe { crate::share::share_value(value, self.tag) };
        }
    }
}

/// Store `value` in three steps: `prepare` says which barrier it needs, the barrier runs
/// with no `&mut` borrow live, and `commit` stores it and returns the element that it took
/// the place of, which is released after the borrow ends.
#[inline(always)]
unsafe fn store(
    list: PithList,
    value: i64,
    prepare: impl FnOnce(&mut ListImpl) -> StoreBarrier,
    commit: impl FnOnce(&mut ListImpl) -> Option<(ListTypeTag, i64)>,
) {
    // SAFETY: `list_magic_ok` validates alignment and magic once up front.
    if !unsafe { list_magic_ok(list.ptr as *const ()) } {
        return;
    }
    let ptr = list.ptr as *mut ListImpl;
    // SAFETY: Validated above; the borrow ends before the barrier runs.
    let barrier = prepare(unsafe { &mut *ptr });
    // SAFETY: No `&mut` is live; `value` matches the barrier's tag.
    unsafe { barrier.run(value) };
    // SAFETY: The list stays live and uniquely borrowed across the barrier.
    let displaced = commit(unsafe { &mut *ptr });
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by the list under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

/// The barrier of a store of a borrowed value whose kind the compiler names. The list
/// adopts the kind when it has none ([`ListImpl::adopt_element_tag`]). One that can't still
/// has a count taken for it, which is a leak and no element that dangles.
#[inline(always)]
fn kind_barrier(list: &mut ListImpl, kind: i64) -> StoreBarrier {
    let tag = element_tag_from_code(kind as i32);
    list.adopt_element_tag(tag);
    StoreBarrier { tag, is_shared: list.is_shared(), takes_caller_count: false }
}

#[inline(always)]
unsafe fn push(list: PithList, value: i64, barrier: impl FnOnce(&mut ListImpl) -> StoreBarrier) {
    let commit = |list: &mut ListImpl| {
        crate::perf_stats!(PERF_LIST_PUSHES += 1);
        list.push_value(value);
        None
    };
    // SAFETY: Preconditions forwarded from caller.
    unsafe { store(list, value, barrier, commit) };
}

/// Push an i64-sized value into a list using the list handle directly.
/// This is a simpler ABI used by generated method calls. The caller keeps
/// its own count and the list takes one of its own.
#[no_mangle]
pub unsafe extern "C" fn pith_list_push_value(list: PithList, value: i64) {
    // SAFETY: Magic check validates `list.ptr` before the exclusive borrow,
    // which ends with the statement.
    unsafe {
        if list_magic_ok(list.ptr as *const ())
            && (*(list.ptr as *mut ListImpl)).push_word_in_place(value)
        {
            crate::perf_stats!(PERF_LIST_PUSHES += 1);
            return;
        }
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { push(list, value, |list| StoreBarrier::of(list, false)) };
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
    unsafe { push(list, value, |list| StoreBarrier::of(list, true)) };
}

/// Push a borrowed value of a named heap kind.
///
/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_push_value_kind(list: PithList, value: i64, kind: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { push(list, value, |list| kind_barrier(list, kind)) };
}

#[inline(always)]
unsafe fn insert(
    list: PithList,
    index: i64,
    value: i64,
    barrier: impl FnOnce(&mut ListImpl) -> StoreBarrier,
) {
    let commit = |list: &mut ListImpl| {
        crate::perf_stats!(PERF_LIST_INSERTS += 1);
        list.insert_value_at(index.max(0) as usize, value);
        None
    };
    // SAFETY: Preconditions forwarded from caller.
    unsafe { store(list, value, barrier, commit) };
}

/// Insert an element at an index, shifting the tail right. A negative
/// index clamps to the front, past-the-end clamps to a push. The list
/// takes an owner's count for tagged element kinds, like push.
#[no_mangle]
pub unsafe extern "C" fn pith_list_insert_value(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert(list, index, value, |list| StoreBarrier::of(list, false)) };
}

/// Insert a value the caller owns, which the list takes over like
/// [`pith_list_push_value_owned`].
#[no_mangle]
pub unsafe extern "C" fn pith_list_insert_value_owned(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert(list, index, value, |list| StoreBarrier::of(list, true)) };
}

/// Insert a borrowed value of a named heap kind at an index.
///
/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_insert_value_kind(list: PithList, index: i64, value: i64, kind: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert(list, index, value, |list| kind_barrier(list, kind)) };
}

/// Set the element at an index inside the list.
#[inline(always)]
unsafe fn set(
    list: PithList,
    index: i64,
    value: i64,
    barrier: impl FnOnce(&mut ListImpl) -> StoreBarrier,
) {
    let commit = |list: &mut ListImpl| {
        crate::perf_stats!(PERF_LIST_SETS += 1);
        let displaced = displaced_element(list, index as usize).map(|raw| (list.type_tag, raw));
        list.set_value(index as usize, value);
        displaced
    };
    // SAFETY: Preconditions forwarded from caller.
    unsafe { store(list, value, barrier, commit) };
}

unsafe fn set_value(list: PithList, index: i64, value: i64, takes_caller_count: bool) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set(list, index, value, |list| StoreBarrier::of(list, takes_caller_count)) };
}

/// Set an element the compiler knows is a scalar (an Int, Float, Bool or a
/// plain enum tag). A list of scalars is primitive, so the word goes in as
/// is, with nothing to retain or release: the call never frees anything or
/// runs a `drop`. The codegen's loop pass relies on that to treat the call
/// as leaving every list header alone. A list tagged for counted elements,
/// which a scalar never goes into, would still take the counting path.
unsafe fn set_scalar(list: PithList, index: i64, value: i64) {
    let set_word = |list: &mut ListImpl| {
        let is_plain = list.type_tag == ListTypeTag::Primitive;
        if is_plain {
            crate::perf_stats!(PERF_LIST_SETS += 1);
            list.set_value(index as usize, value);
        }
        is_plain
    };
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if with_list_mut(list, set_word) == Some(false) {
            set_value(list, index, value, false);
        }
    }
}

// The strict stores behind `xs[i] = v`. An index outside the list stops the
// program with the same error a read gives. The codegen inlines the in-bounds
// store of a primitive list and only calls these on its slow path, so the
// extra check costs nothing on the hot path.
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
        set_value(list, index, value, false);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_owned_strict(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        set_value(list, index, value, true);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_scalar_strict(list: PithList, index: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        set_scalar(list, index, value);
    }
}

/// # Safety
/// * `list` must be a valid list handle.
#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_kind_strict(list: PithList, index: i64, value: i64, kind: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        check_store_index(list, index);
        set(list, index, value, |list| kind_barrier(list, kind));
    }
}

// The checked stores behind `xs[i] = v` inside a fallible function, where a
// bad index fails the function instead of stopping the process. Each returns
// 1 when it stored and 0 for an index outside the list (or a dead handle),
// and on 0 it leaves the value with the caller, whose miss arm releases an
// owned one before it fails. The codegen inlines the in-bounds store of a
// primitive list and hands back its own bounds test as the flag, so the store
// and the check are one compare.

/// Run `set` if `index` is inside the list behind `list`, which it isn't for a dead handle.
#[inline(always)]
unsafe fn set_in_bounds(list: PithList, index: i64, set: impl FnOnce()) -> i64 {
    // SAFETY: `with_list_ref` validates `list` before checking bounds.
    let is_inside = unsafe { with_list_ref(list, |list| (index as usize) < list.len()) }.unwrap_or(false);
    if is_inside {
        set();
    }
    is_inside.into()
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_checked(list: PithList, index: i64, value: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_in_bounds(list, index, || set_value(list, index, value, false)) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_value_owned_checked(list: PithList, index: i64, value: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_in_bounds(list, index, || set_value(list, index, value, true)) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_set_scalar_checked(list: PithList, index: i64, value: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { set_in_bounds(list, index, || set_scalar(list, index, value)) }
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

/// The longest buffer that a list of strings keeps when it is cleared, in elements. It is
/// 4 KiB, as much as a recycled byte buffer keeps. A list that was long once and lives on
/// would hold the memory of its longest time otherwise.
pub(super) const CLEARED_BUF_MAX_CAP: usize = 512;

/// Clear all elements from list (by-value variant)
#[no_mangle]
pub unsafe extern "C" fn pith_list_clear_value(list: PithList) {
    // Detach storage while holding `&mut`, then release elements after the
    // borrow ends so re-entrant `Drop` methods or `isolate_call` aborts can
    // never observe freed handles or alias `&mut ListImpl`.
    // SAFETY: `with_list_mut` validates `list` before detaching its storage.
    let taken = unsafe {
        with_list_mut(list, |impl_ref| {
            if impl_ref.type_tag == ListTypeTag::String
                && impl_ref.values.cap <= CLEARED_BUF_MAX_CAP
            {
                // releasing a string runs no pith code, so the list keeps its buffer
                let held = impl_ref.values.len();
                impl_ref.values.clear();
                // SAFETY: the buffer still has the strings the list let go of.
                release_strings(std::slice::from_raw_parts(impl_ref.values.ptr, held));
                return None;
            }
            Some(take_elements_for_release(impl_ref))
        })
    };
    if let Some((tag, elems)) = taken.flatten() {
        // SAFETY: Detached handles were owned by `list` under `tag`.
        unsafe { release_taken_elements(tag, elems) };
    }
}

/// Reverse the list in place, with the handle passed by value.
#[no_mangle]
pub unsafe extern "C" fn pith_list_reverse_value(list: PithList) {
    // SAFETY: `with_list_mut` validates `list` before reversing it.
    unsafe { with_list_mut(list, |impl_ref| impl_ref.values.reverse()) };
}

/// Append every element of `src` onto `dst`, which may be the same list. An
/// empty `dst` without a kind learns that of `src`. One that has elements but
/// no kind still has a count taken for each element of a counted kind, which
/// is a leak and no element that dangles.
#[no_mangle]
pub unsafe extern "C" fn pith_list_extend(dst: PithList, src: PithList) {
    // SAFETY: `with_list_ref` validates `src` before reading it.
    let Some((count, kind)) = (unsafe { with_list_ref(src, |src| (src.len(), src.type_tag)) }) else {
        return;
    };
    if count == 0 {
        return;
    }
    let prepare = |dst: &mut ListImpl| {
        dst.adopt_element_tag(kind);
        let barrier = StoreBarrier::of(dst, false);
        if barrier.tag == ListTypeTag::Primitive { StoreBarrier { tag: kind, ..barrier } } else { barrier }
    };
    // SAFETY: `with_list_mut` validates `dst` before changing it.
    let Some(barrier) = (unsafe { with_list_mut(dst, prepare) }) else {
        return;
    };
    crate::perf_stats!(PERF_LIST_PUSHES += count);
    if barrier.tag != ListTypeTag::Primitive {
        // SAFETY: Validated above. No `&mut` is live while the barriers run, since
        // `src` can lead back to `dst`.
        for &value in unsafe { &*(src.ptr as *const ListImpl) }.values.iter() {
            // SAFETY: The elements match the barrier's tag.
            unsafe { barrier.run(value) };
        }
    }
    // SAFETY: Both are validated, and no barrier runs here.
    unsafe {
        let words = &mut (*(dst.ptr as *mut ListImpl)).values;
        if dst.ptr == src.ptr {
            words.with_vec(|words| words.extend_from_within(..));
        } else {
            words.with_vec(|words| words.extend_from_slice(&(*(src.ptr as *const ListImpl)).values));
        }
    }
}
