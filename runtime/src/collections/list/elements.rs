//! The counts that a list has of its elements, a map of its values, and a channel of what
//! waits in it.

use super::{release_list, ListTypeTag};

/// Decode the wire form of an element tag. The codes are part of the ir
/// contract: the emitter writes them into `pith_list_new`, `pith_list_of` and the
/// kind-carrying map stores, so they must not be renumbered.
pub(crate) fn element_tag_from_code(code: i32) -> ListTypeTag {
    match code {
        1 => ListTypeTag::String,
        2 => ListTypeTag::List,
        4 => ListTypeTag::Struct,
        5 => ListTypeTag::Bytes,
        6 => ListTypeTag::Closure,
        8 => ListTypeTag::Channel,
        9 => ListTypeTag::Sync,
        _ => ListTypeTag::Primitive,
    }
}

/// Take a count of a value of the kind `tag`.
pub(crate) unsafe fn retain_element(tag: ListTypeTag, raw: i64) {
    match tag {
        ListTypeTag::String => {
            crate::perf_count(&crate::PERF_CSTRING_RETAINS_PUSH, 1);
            // SAFETY: Caller guarantees `raw` is a valid cstring handle for this tag.
            unsafe { crate::pith_cstring_retain(raw as *const i8) };
        }
        ListTypeTag::List => unsafe { super::pith_list_retain_handle(raw) },
        ListTypeTag::Struct => unsafe { crate::runtime_core::pith_struct_retain(raw) },
        ListTypeTag::Bytes => unsafe { crate::bytes::pith_bytes_retain(raw) },
        ListTypeTag::Closure => unsafe { crate::runtime_core::pith_closure_retain(raw) },
        ListTypeTag::Channel => unsafe { crate::concurrency::channel::pith_channel_retain(raw) },
        ListTypeTag::Sync => unsafe { crate::concurrency::sync_handle::pith_sync_retain(raw) },
        ListTypeTag::Primitive => {}
    }
}

/// Give up a count of a value of the kind `tag`.
pub(crate) unsafe fn release_element(tag: ListTypeTag, raw: i64) {
    match tag {
        ListTypeTag::String => unsafe { crate::pith_cstring_release(raw as *const i8) },
        ListTypeTag::List => unsafe { release_list(raw) },
        ListTypeTag::Struct => unsafe { crate::runtime_core::release_struct(raw) },
        ListTypeTag::Bytes => unsafe { crate::bytes::pith_bytes_release(raw) },
        ListTypeTag::Closure => unsafe { crate::runtime_core::release_closure(raw) },
        ListTypeTag::Channel => unsafe { crate::concurrency::channel::release_channel(raw) },
        ListTypeTag::Sync => unsafe { crate::concurrency::sync_handle::pith_sync_release(raw) },
        ListTypeTag::Primitive => {}
    }
}

// The two below choose the kind once for all of the values, which matters for the kinds that
// are in most lists.

/// Take a count of each of `values`.
///
/// # Safety
/// Each must be 0 or a live value of the kind `tag`.
pub(crate) unsafe fn retain_elements(tag: ListTypeTag, values: &[i64]) {
    let counted = values.iter().copied().filter(|&value| value != 0);
    // SAFETY: Forwarded from the caller.
    unsafe {
        match tag {
            ListTypeTag::Primitive => {}
            ListTypeTag::Struct => {
                let switches = crate::switches::get();
                for value in counted {
                    crate::runtime_core::retain_struct_for(value, switches);
                }
            }
            ListTypeTag::String => {
                for value in counted {
                    retain_element(ListTypeTag::String, value);
                }
            }
            _ => {
                for value in counted {
                    retain_element(tag, value);
                }
            }
        }
    }
}

/// Give up a count of each of `values`.
///
/// # Safety
/// Each must be 0, or a value of the kind `tag` that the caller has a count of.
// a call of its own costs a list of a few elements 2 to 3% of its release
#[inline(always)]
pub(crate) unsafe fn release_elements(tag: ListTypeTag, values: &[i64]) {
    let counted = values.iter().copied().filter(|&value| value != 0);
    // SAFETY: Forwarded from the caller.
    unsafe {
        match tag {
            ListTypeTag::Primitive => {}
            ListTypeTag::Struct => {
                let switches = crate::switches::get();
                for value in counted {
                    crate::runtime_core::release_struct_for(value, switches);
                }
            }
            // the release of a String has the test for 0 itself
            ListTypeTag::String => {
                for &value in values {
                    release_element(ListTypeTag::String, value);
                }
            }
            _ => {
                for value in counted {
                    release_element(tag, value);
                }
            }
        }
    }
}

/// Give up a count of each of `values`, which a list has let go of, and keep the buffer for
/// another list.
///
/// # Safety
/// As for [`release_elements`].
pub(super) unsafe fn release_buffer(tag: ListTypeTag, values: Vec<i64>) {
    if tag != ListTypeTag::Primitive {
        crate::perf_count(&crate::PERF_LIST_CASCADE_RELEASES, values.len());
    }
    // SAFETY: Forwarded from the caller.
    unsafe { release_elements(tag, &values) };
    crate::runtime_core::pool::list_buf_pool_return(values);
}
