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

/// Create a list of plain words: Int, Float or Bool.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_default() -> PithList {
    new_list(ListTypeTag::Primitive)
}

/// Create a list that owns cstring elements: push/insert retain, remove and
/// free release. The emitter uses this for List[String].
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_cstr() -> PithList {
    new_list(ListTypeTag::String)
}

/// List of list handles (List[List[T]]): elements retain/release recursively.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_nested_list() -> PithList {
    new_list(ListTypeTag::List)
}

/// List that owns struct-handle elements (List[SomeStruct]): push/insert
/// retain, and the free-time cascade releases each element so the struct
/// headers don't leak. rc-counted and magic-checked, so a struct shared with
/// a variable or another list is not double-freed.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_struct() -> PithList {
    new_list(ListTypeTag::Struct)
}

/// List that owns Bytes elements (List[Bytes]): push/insert retain, and the
/// free-time cascade releases each element. without this a List[Bytes] was
/// created untagged, so a literal like `[buf]` stored a handle the list did
/// not own and the element was freed out from under it at scope exit.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_bytes() -> PithList {
    new_list(ListTypeTag::Bytes)
}

/// List that owns closure elements (List[fn(...) -> T]): push/insert retain,
/// and the free-time cascade releases each element. a route table or a
/// middleware chain is exactly this shape, and untagged it held handles it
/// did not own -- so an owned closure handed to a function that stored one
/// was freed at the call site while the list still pointed at it.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_closure() -> PithList {
    new_list(ListTypeTag::Closure)
}

/// a list of channel handles owns one count per element, like a list of any
/// other counted handle; without the tag it held handles it did not own.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_channel() -> PithList {
    new_list(ListTypeTag::Channel)
}

/// a list of sync primitive handles (Mutex, WaitGroup, Semaphore, AtomicInt)
/// owns one count per element, like a list of channels.
#[no_mangle]
pub unsafe extern "C" fn pith_list_new_sync() -> PithList {
    new_list(ListTypeTag::Sync)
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

/// Take a count of each of `words`, for a new list with them. The kind is chosen once for
/// all of them.
///
/// # Safety
/// Each word must be 0 or a live value of the kind `tag`.
pub(crate) unsafe fn retain_words(words: &[i64], tag: ListTypeTag) {
    let values = words.iter().copied().filter(|&word| word != 0);
    match tag {
        ListTypeTag::Primitive => {}
        ListTypeTag::Struct => {
            let switches = crate::switches::get();
            // SAFETY: Forwarded from the caller.
            values.for_each(|word| unsafe { crate::runtime_core::retain_struct_for(word, switches) });
        }
        ListTypeTag::String => values.for_each(|word| {
            crate::perf_count(&crate::PERF_CSTRING_RETAINS_PUSH, 1);
            // SAFETY: Forwarded from the caller.
            unsafe { crate::pith_cstring_retain(word as *const i8) };
        }),
        // SAFETY: Forwarded from the caller.
        _ => values.for_each(|word| unsafe { super::retain_element(tag, word) }),
    }
}
