//! A vector whose pointer, length and capacity sit at known offsets.

use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};

/// A `Vec<T>` held as its three parts. Generated code reads elements and fills
/// spare slots through these fields, which `Vec` gives no fixed place.
///
/// `ptr`, `len` and `cap` are the parts of a `Vec<T>` this value owns, so `ptr`
/// is never null, not even when nothing is allocated.
#[repr(C)]
pub(crate) struct VecParts<T: Copy> {
    pub(crate) ptr: *mut T,
    pub(crate) len: usize,
    pub(crate) cap: usize,
}

impl<T: Copy> VecParts<T> {
    /// Edit the vector as a `Vec`, and keep whatever parts it ends up with,
    /// also when `f` panics.
    #[inline(always)]
    pub(crate) fn with_vec<R>(&mut self, f: impl FnOnce(&mut Vec<T>) -> R) -> R {
        struct PutBack<'a, T: Copy>(&'a mut VecParts<T>, ManuallyDrop<Vec<T>>);

        impl<T: Copy> Drop for PutBack<'_, T> {
            #[inline(always)]
            fn drop(&mut self) {
                self.0.ptr = self.1.as_mut_ptr();
                self.0.len = self.1.len();
                self.0.cap = self.1.capacity();
            }
        }

        // SAFETY: the fields are the parts of a `Vec<T>` that `self` owns, and
        // `self` is borrowed until `PutBack` has stored the new ones.
        let vec = ManuallyDrop::new(unsafe { Vec::from_raw_parts(self.ptr, self.len, self.cap) });
        let mut edited = PutBack(self, vec);
        f(&mut edited.1)
    }

    /// Take the vector out and leave an empty one.
    #[inline(always)]
    pub(crate) fn take(&mut self) -> Vec<T> {
        self.with_vec(std::mem::take)
    }

    /// Forget the elements and keep the buffer.
    #[inline(always)]
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Append `value` if there is a spare slot for it, and say whether there was.
    #[inline(always)]
    pub(crate) fn push_in_place(&mut self, value: T) -> bool {
        if self.len == self.cap {
            return false;
        }
        // SAFETY: `len` is below the capacity, so the slot is inside the buffer,
        // and writing it initializes the element the new length adds.
        unsafe { self.ptr.add(self.len).write(value) };
        self.len += 1;
        true
    }
}

impl<T: Copy> From<Vec<T>> for VecParts<T> {
    #[inline(always)]
    fn from(vec: Vec<T>) -> Self {
        let mut vec = ManuallyDrop::new(vec);
        VecParts { ptr: vec.as_mut_ptr(), len: vec.len(), cap: vec.capacity() }
    }
}

impl<T: Copy> Deref for VecParts<T> {
    type Target = [T];

    #[inline(always)]
    fn deref(&self) -> &[T] {
        // SAFETY: `ptr` and `len` come from the `Vec<T>` that `self` owns.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl<T: Copy> DerefMut for VecParts<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as in `deref`, and `self` is borrowed exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl<T: Copy> Drop for VecParts<T> {
    #[inline(always)]
    fn drop(&mut self) {
        drop(self.take());
    }
}

#[cfg(test)]
mod tests {
    use super::VecParts;

    #[test]
    fn edits_and_appends_agree_on_the_parts() {
        let mut parts = VecParts::from(Vec::<i64>::new());
        assert!(!parts.ptr.is_null());
        assert!(!parts.push_in_place(1), "nothing is allocated yet");
        parts.with_vec(|v| v.reserve_exact(2));
        assert!(parts.push_in_place(1));
        assert!(parts.push_in_place(2));
        while parts.push_in_place(0) {}
        assert_eq!(parts.len, parts.cap);
        assert_eq!(parts[..2], [1, 2]);
        parts.with_vec(|v| v.extend([3, 4, 5]));
        assert_eq!(parts[parts.len - 3..], [3, 4, 5]);
        parts.reverse();
        assert_eq!(parts[..3], [5, 4, 3]);

        let cap = parts.cap;
        parts.clear();
        assert_eq!((parts.len(), parts.cap), (0, cap));
        assert_eq!(parts.take().capacity(), cap);
        assert_eq!((parts.len, parts.cap), (0, 0));
    }

    #[test]
    fn a_panic_during_an_edit_keeps_the_new_buffer() {
        let mut parts = VecParts::from(vec![7_i64]);
        let edit = std::panic::AssertUnwindSafe(|| {
            parts.with_vec(|v| {
                v.extend(0..1000);
                panic!("stop here");
            })
        });
        assert!(std::panic::catch_unwind(edit).is_err());
        assert_eq!((parts.len, parts[0], parts[1000]), (1001, 7, 999));
    }
}
