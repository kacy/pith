//! List[T]: an ordered, reference-counted collection.
//!
//! The storage is a Rust `Vec` behind a `#[repr(C)]` header whose field
//! offsets the codegen reads directly for its inlined fast paths.

use crate::runtime_core::VecParts;
use crate::handle;

mod ctor;
mod lifecycle;
mod read;
mod sort_slice;
mod write;
#[cfg(test)]
mod tests;

pub use ctor::*;
pub use lifecycle::*;
pub use read::*;
pub use sort_slice::*;
pub use write::*;

/// FFI-compatible list handle
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PithList {
    /// Pointer to internal list implementation (pub for cross-module access)
    pub ptr: *mut (),
}

/// The list behind a handle.
///
/// Eight-byte elements (ints, floats, bools and every heap handle) live
/// packed in `values`; any other element size keeps one byte vector per
/// element in `elements`. Heap elements are stored as handles, and
/// `type_tag` says which retain/release pair they take.
#[repr(C)]
pub struct ListImpl {
    /// Magic number to identify ListImpl pointers (0x464F5247 = "FORG")
    pub magic: u32,
    /// Shared-handle refcount: retain on alias, release drops and frees at
    /// zero. Collections are shared handles by default in the language, so
    /// unlike strings they need real counting.
    pub rc: std::sync::atomic::AtomicU32,
    /// Type tag for determining how to handle elements
    pub type_tag: ListTypeTag,
    /// The elements, each a word: a value, or the handle of one. Generated code
    /// reads and appends to them.
    pub(crate) values: VecParts<i64>,
    /// Bit 0: this list sits in the cycle collector's suspect buffer.
    /// Bit 7: shared (`share::CONTAINER_SHARED_FLAG`).
    pub(crate) cycle_flags: std::sync::atomic::AtomicU8,
}

/// Magic number to identify ListImpl pointers
pub const LIST_MAGIC: u32 = 0x464F5247;

/// Type tag for a list's elements, and for the values of a map in
/// `std/runtime/maps.pith`, which is a struct itself. Each value is its code in
/// the IR (`element_tag_from_code`).
#[repr(i64)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ListTypeTag {
    Primitive, // Int, Float, Bool - stored by value
    String,    // PithString - needs retain/release
    List,      // Nested list - needs retain/release
    Struct = 4, // struct handle - needs retain/release (rc-counted, magic-checked)
    Bytes,     // Bytes handle - needs retain/release
    Closure,   // closure handle - needs retain/release
    Channel = 8, // channel handle - needs retain/release
    Sync = 9,  // Mutex, WaitGroup, Semaphore or AtomicInt handle - needs retain/release
}

pub const LIST_IMPL_VALUES_PTR_OFFSET: i32 = std::mem::offset_of!(ListImpl, values.ptr) as i32;
pub const LIST_IMPL_VALUES_LEN_OFFSET: i32 = std::mem::offset_of!(ListImpl, values.len) as i32;
pub const LIST_IMPL_VALUES_CAP_OFFSET: i32 = std::mem::offset_of!(ListImpl, values.cap) as i32;
pub const LIST_IMPL_TYPE_TAG_OFFSET: i32 = std::mem::offset_of!(ListImpl, type_tag) as i32;
// `Values` in std/runtime/lists.pith has these words too, one after another.
const _: () = assert!(
    std::mem::offset_of!(ListImpl, type_tag) == 8
        && LIST_IMPL_VALUES_PTR_OFFSET == 16
        && LIST_IMPL_VALUES_LEN_OFFSET == 24
);

/// The Primitive tag's discriminant, for the codegen fast path: primitive
/// elements carry no counts, so an in-bounds store needs no retain/release.
pub const LIST_TYPE_TAG_PRIMITIVE: i32 = ListTypeTag::Primitive as i32;
/// The alignment `with_list_ref` requires of a handle before it reads the magic
/// word; the codegen's strict `xs[i]` fast path applies the same test.
pub const LIST_HANDLE_ALIGN: i64 = std::mem::align_of::<ListImpl>() as i64;

impl ListImpl {
    #[inline(always)]
    pub(super) fn new(type_tag: ListTypeTag) -> Self {
        crate::perf_count(&crate::PERF_LIST_NEWS, 1);
        crate::alloc_sites::record("list");
        ListImpl {
            magic: LIST_MAGIC,
            rc: std::sync::atomic::AtomicU32::new(1),
            values: Vec::new().into(),
            type_tag,
            cycle_flags: std::sync::atomic::AtomicU8::new(0),
        }
    }

    /// Learn the element kind a store is carrying.
    ///
    /// A list normally picks its kind at construction from the checked
    /// element type, and that is right nearly everywhere. It is not right
    /// when the checker had no type to give (an empty literal in a position
    /// that supplies none), and the store is the one place the kind is known
    /// for certain. Only an empty list adopts one, since it would release
    /// counts it never took for elements it already has.
    ///
    /// A list that already owns some other heap kind does not adopt, even
    /// when empty. That would be the constructor and the store disagreeing
    /// about the element type, and there is no way to tell which of them is
    /// right: retagging would make every later store of the original kind
    /// retain and release as the wrong one.
    pub(super) fn adopt_element_tag(&mut self, tag: ListTypeTag) {
        if self.type_tag == ListTypeTag::Primitive && self.len() == 0 {
            self.type_tag = tag;
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether another task can reach this list (write-barrier check; callers
    /// must run `share::share_value` outside any `&mut ListImpl` borrow so
    /// cyclic elements never alias `&mut ListImpl`).
    #[inline(always)]
    pub(super) fn is_shared(&self) -> bool {
        self.cycle_flags
            .load(std::sync::atomic::Ordering::Relaxed)
            & crate::share::CONTAINER_SHARED_FLAG
            != 0
    }

    /// Whether this list sits in the cycle collector's suspect buffer.
    fn is_buffered(&self) -> bool {
        self.cycle_flags.load(std::sync::atomic::Ordering::Relaxed) & 1 != 0
    }

    pub(super) fn insert_value_at(&mut self, index: usize, value: i64) {
        let idx = index.min(self.len());
        self.values.with_vec(|v| v.insert(idx, value));
    }

    #[inline(always)]
    pub(super) fn push_value(&mut self, value: i64) {
        if !self.values.push_in_place(value) {
            self.push_and_grow(value);
        }
    }

    #[inline(never)]
    fn push_and_grow(&mut self, value: i64) {
        if self.values.cap == 0 {
            self.values = crate::runtime_core::pool::list_buf_pool_take(8).into();
        }
        self.values.with_vec(|v| v.push(value));
    }

    /// Append a plain word when the buffer has room for it, which is nearly
    /// every push onto a list of numbers. False leaves the list as it was, for
    /// [`Self::push_value`] to handle: a tagged list has a count to take, and a
    /// full one has to grow.
    #[inline(always)]
    pub(super) fn push_word_in_place(&mut self, value: i64) -> bool {
        self.type_tag == ListTypeTag::Primitive && self.values.push_in_place(value)
    }

    fn pop_value(&mut self) -> Option<i64> {
        self.values.with_vec(Vec::pop)
    }

    unsafe fn get_value_unchecked(&self, index: usize) -> i64 {
        // SAFETY: Caller guarantees `index < self.len()`.
        unsafe { *self.values.get_unchecked(index) }
    }

    pub(crate) fn get_value(&self, index: usize) -> Option<i64> {
        self.values.get(index).copied()
    }

    pub(super) fn set_value(&mut self, index: usize, value: i64) {
        if let Some(slot) = self.values.get_mut(index) {
            *slot = value;
        }
    }

    pub(super) fn remove(&mut self, index: usize) -> Option<i64> {
        (index < self.len()).then(|| self.values.with_vec(|v| v.remove(index)))
    }
}

/// Decode the wire form of an element tag. The codes are part of the ir
/// contract: the emitter writes them into `pith_list_of` and into the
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

/// The list owns one count per heap element. These pick the right retain
/// and release operation for the element tag.
pub(crate) unsafe fn retain_element(tag: ListTypeTag, raw: i64) {
    match tag {
        ListTypeTag::String => {
            crate::perf_count(&crate::PERF_CSTRING_RETAINS_PUSH, 1);
            // SAFETY: Caller guarantees `raw` is a valid cstring handle for this tag.
            unsafe { crate::pith_cstring_retain(raw as *const i8) };
        }
        ListTypeTag::List => unsafe { pith_list_retain_handle(raw) },
        ListTypeTag::Struct => unsafe { crate::runtime_core::pith_struct_retain(raw) },
        ListTypeTag::Bytes => unsafe { crate::bytes::pith_bytes_retain(raw) },
        ListTypeTag::Closure => unsafe { crate::runtime_core::pith_closure_retain(raw) },
        ListTypeTag::Channel => unsafe { crate::concurrency::channel::pith_channel_retain(raw) },
        ListTypeTag::Sync => unsafe { crate::concurrency::sync_handle::pith_sync_retain(raw) },
        ListTypeTag::Primitive => {}
    }
}

/// The count the list is about to give up at `index`, or `None` when it owns
/// nothing there. Primitive lists own no counts.
pub(super) fn displaced_element(impl_ref: &ListImpl, index: usize) -> Option<i64> {
    if matches!(impl_ref.type_tag, ListTypeTag::Primitive) {
        return None;
    }
    impl_ref.get_value(index)
}

/// Detach and clear every element the list owns, returning `(tag, raw_handles)`
/// so the caller can drop its `&mut ListImpl` borrow (and, on final release,
/// scrub magic and free the shell) BEFORE releasing any child handles.
/// Primitive lists clear in place with zero allocation.
#[must_use]
pub(super) fn take_elements_for_release(impl_ref: &mut ListImpl) -> (ListTypeTag, Vec<i64>) {
    let tag = impl_ref.type_tag;
    if matches!(tag, ListTypeTag::Primitive) {
        impl_ref.values.clear();
        return (tag, Vec::new());
    }
    (tag, impl_ref.values.take())
}

/// Release the strings a list held.
///
/// # Safety
/// Every handle in `elems` must hold one string count.
unsafe fn release_strings(elems: &[i64]) {
    crate::perf_count(&crate::PERF_LIST_CASCADE_RELEASES, elems.len());
    for &raw in elems {
        // SAFETY: Precondition forwarded; the release skips a null handle.
        unsafe { crate::pith_cstring_release(raw as *const i8) };
    }
}

/// Release elements previously detached by `take_elements_for_release`.
///
/// # Safety
/// Every handle in `elems` must hold one count of kind `tag`.
pub(super) unsafe fn release_taken_elements(tag: ListTypeTag, elems: Vec<i64>) {
    if matches!(tag, ListTypeTag::Primitive) {
        crate::runtime_core::pool::list_buf_pool_return(elems);
        return;
    }
    if matches!(tag, ListTypeTag::String) {
        // SAFETY: List owned one cstring count per element.
        unsafe { release_strings(&elems) };
        crate::runtime_core::pool::list_buf_pool_return(elems);
        return;
    }
    if matches!(tag, ListTypeTag::Struct) {
        crate::perf_count(&crate::PERF_LIST_CASCADE_RELEASES, elems.len());
        let switches = crate::switches::get();
        for &raw in &elems {
            if raw != 0 {
                // SAFETY: List owned one struct count per element.
                unsafe { crate::runtime_core::release_struct_for(raw, switches) };
            }
        }
        crate::runtime_core::pool::list_buf_pool_return(elems);
        return;
    }
    crate::perf_count(&crate::PERF_LIST_CASCADE_RELEASES, elems.len());
    for &raw in &elems {
        if raw != 0 {
            // SAFETY: List owned one count per detached heap element.
            unsafe { release_element(tag, raw) };
        }
    }
    crate::runtime_core::pool::list_buf_pool_return(elems);
}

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

// SAFETY: `magic` is a `u32` field inside `ListImpl` scrubbed to 0 before free.
unsafe impl handle::MagicHandle for ListImpl {
    const MAGIC: u32 = LIST_MAGIC;
    #[inline(always)]
    fn magic_ptr(ptr: *const Self) -> *const u32 {
        // SAFETY: Field projection only; caller verifies alignment before reading.
        unsafe { std::ptr::addr_of!((*ptr).magic) }
    }
}

/// Fast validity check for the hot accessors: one memory read against the
/// magic word. A freed list has its magic scrubbed, so a stale handle fails the
/// compare.
#[inline(always)]
pub(super) unsafe fn list_magic_ok(ptr: *const ()) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle::magic_ok::<ListImpl>(ptr) }
}

/// Validate `list` and borrow its `ListImpl` immutably for the duration of `f`.
#[inline(always)]
pub(super) unsafe fn with_list_ref<R>(list: PithList, f: impl FnOnce(&ListImpl) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle::with_handle_ref::<ListImpl, R>(list.ptr as *const (), f) }
}

/// Validate `list` and borrow its `ListImpl` mutably for the duration of `f`.
#[inline(always)]
pub(super) unsafe fn with_list_mut<R>(list: PithList, f: impl FnOnce(&mut ListImpl) -> R) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle::with_handle_mut::<ListImpl, R>(list.ptr as *const (), f) }
}

/// Validate `handle` and borrow its `ListImpl` immutably for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_list_ref_handle<R>(
    handle: i64,
    f: impl FnOnce(&ListImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle::with_handle_ref::<ListImpl, R>(handle as *const (), f) }
}

/// Validate `handle` and borrow its `ListImpl` mutably for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_list_mut_handle<R>(
    handle: i64,
    f: impl FnOnce(&mut ListImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle::with_handle_mut::<ListImpl, R>(handle as *const (), f) }
}

/// Validate two list handles and borrow both immutably for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_list_ref2_handle<R>(
    a: i64,
    b: i64,
    f: impl FnOnce(&ListImpl, &ListImpl) -> R,
) -> Option<R> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { handle::with_handle_ref2::<ListImpl, R>(a as *const (), b as *const (), f) }
}

/// Borrow the elements of a primitive list mutably for the duration of `f`.
#[inline(always)]
pub(crate) unsafe fn with_primitive_words_mut<R>(
    handle: i64,
    f: impl FnOnce(&mut [i64]) -> R,
) -> Option<R> {
    let body = |list: &mut ListImpl| {
        if list.type_tag != ListTypeTag::Primitive {
            return None;
        }
        Some(f(&mut list.values[..]))
    };
    // SAFETY: Preconditions forwarded from caller.
    unsafe { with_list_mut_handle(handle, body) }.flatten()
}
/// Get list length
#[no_mangle]
pub extern "C" fn pith_list_len(list: PithList) -> i64 {
    // SAFETY: `with_list_ref` validates `list` before reading its length.
    unsafe { with_list_ref(list, |impl_ref| impl_ref.len() as i64) }.unwrap_or(0)
}
