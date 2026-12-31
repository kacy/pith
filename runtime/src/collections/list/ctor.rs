//! List constructors and literal builders.

use super::{element_tag_from_code, ListImpl, ListTypeTag, PithList};

/// A new list without any elements yet, of the kind `tag`.
#[inline(always)]
pub(crate) fn new_list(tag: ListTypeTag) -> PithList {
    // written straight into the allocation (reusing a pooled shell when one is
    // available). building the struct on the stack and moving it into a box
    // copies it in 16-byte pieces, each read back while the field stores it
    // covers are still in flight.
    let pooled = crate::runtime_core::pool::list_pool_take();
    let slot = if !pooled.is_null() {
        pooled as *mut ListImpl
    } else {
        Box::into_raw(Box::<ListImpl>::new_uninit()) as *mut ListImpl
    };
    // SAFETY: `slot` is freshly allocated or recycled and exclusively owned; writing initializes it.
    unsafe { slot.write(ListImpl::new(tag)) };
    PithList { ptr: slot as *mut () }
}

/// A new list without any elements yet. `kind` is the code of an element tag. The list has a
/// count of each element of a counted kind: a push takes one, and the list's release gives
/// all of them up.
#[no_mangle]
pub extern "C" fn pith_list_new(kind: i64) -> PithList {
    new_list(element_tag_from_code(kind as i32))
}

/// The most elements one `pith_list_of` call takes.
pub const LIST_OF_MAX: usize = 8;

/// A new list holding the first `count` of up to eight values, for a list
/// literal: `["a", "b", label]` is one call instead of a constructor and a
/// push per element. `type_tag` is the code of an element tag. The storage is
/// allocated once at its final size. For a counted element kind the list
/// takes over the count the caller holds on each value, the way
/// `pith_list_push_value_owned` does, so the caller must not release them
/// afterwards.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn pith_list_of(
    type_tag: i64,
    count: i64,
    v0: i64,
    v1: i64,
    v2: i64,
    v3: i64,
    v4: i64,
    v5: i64,
    v6: i64,
    v7: i64,
) -> PithList {
    let count = (count.max(0) as usize).min(LIST_OF_MAX);
    let list = new_list(element_tag_from_code(type_tag as i32));
    crate::perf_stats!(PERF_LIST_PUSHES += count);
    let mut values: Vec<i64> = crate::runtime_core::pool::list_buf_pool_take(count);
    // one store per value, from the register it arrived in. gathering them
    // into an array and copying that reads the array back in wider pieces
    // than it was written in, which stalls on every literal.
    let slots = values.as_mut_ptr();
    for (i, value) in [v0, v1, v2, v3, v4, v5, v6, v7]
        .into_iter()
        .enumerate()
        .take(count)
    {
        // SAFETY: `values` has capacity `count` and `i < count`.
        unsafe { std::ptr::write_volatile(slots.add(i), value) };
    }
    // SAFETY: The first `count` elements were initialized above.
    unsafe { values.set_len(count) };
    // SAFETY: `list` was freshly allocated above and is exclusively owned.
    let impl_ref = unsafe { &mut *(list.ptr as *mut ListImpl) };
    impl_ref.values = values.into();
    list
}

/// A list of the kind `tag` with the words in `words`, which have the counts for it.
pub(crate) fn list_from_words(words: Vec<i64>, tag: ListTypeTag) -> PithList {
    let list = new_list(tag);
    crate::perf_stats!(PERF_LIST_PUSHES += words.len());
    // SAFETY: `list` was freshly allocated above and is exclusively owned.
    unsafe { (*(list.ptr as *mut ListImpl)).values = words.into() };
    list
}
