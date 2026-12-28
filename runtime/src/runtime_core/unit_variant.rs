//! Values of enum variants without fields.
//!
//! In an enum where some variant has fields, every value is a pointer to a
//! struct with the variant's tag in its first word. A variant without fields has
//! nothing but that tag, so all its values can be one constant. The table here
//! has one for each tag, which any enum can use.
//!
//! Each constant is laid out as a struct, so reading its tag needs no test of
//! what kind of value it is. Its magic word is not a struct's, though. Every
//! count operation checks that word before it touches a count, and leaves a
//! constant alone. So does everything that walks from a value to what it owns.

use super::struct_rc::{pith_struct_alloc, STRUCT_HEADER, STRUCT_MAGIC};

/// What a constant has where a struct has `STRUCT_MAGIC`.
pub const STRUCT_STATIC_MAGIC: u32 = STRUCT_MAGIC | 1;
const _: () = assert!(STRUCT_STATIC_MAGIC != STRUCT_MAGIC);

/// How many tags have a constant.
pub const UNIT_VARIANTS: usize = 256;
/// The distance from one constant to the next.
pub const UNIT_VARIANT_SIZE: usize = std::mem::size_of::<UnitVariant>();

/// A struct's header and its one field, the tag.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UnitVariant {
    magic: u32,
    strong: u32,
    weak: u32,
    flags: u32,
    size: u64,
    dtor: u64,
    tag: i64,
}
const _: () = assert!(std::mem::offset_of!(UnitVariant, tag) == STRUCT_HEADER);

/// The constants. Generated code works out the address of one by itself.
#[no_mangle]
pub static PITH_UNIT_VARIANTS: [UnitVariant; UNIT_VARIANTS] = {
    let mut table = [UnitVariant {
        magic: STRUCT_STATIC_MAGIC,
        strong: 1,
        weak: 1,
        flags: 0,
        size: 8,
        dtor: 0,
        tag: 0,
    }; UNIT_VARIANTS];
    let mut tag = 0;
    while tag < UNIT_VARIANTS {
        table[tag].tag = tag as i64;
        tag += 1;
    }
    table
};

/// The value of a variant without fields. A tag past the end of the table gets a
/// struct of its own, which the caller owns; a count operation on either is right.
#[no_mangle]
pub extern "C" fn pith_unit_variant(tag: i64) -> i64 {
    if let Some(value) = usize::try_from(tag).ok().and_then(|at| PITH_UNIT_VARIANTS.get(at)) {
        return std::ptr::addr_of!(value.tag) as i64;
    }
    // SAFETY: a struct with one field has room for the tag.
    unsafe {
        let value = pith_struct_alloc(1);
        (value as *mut i64).write(tag);
        value
    }
}

#[cfg(test)]
mod tests {
    use super::super::struct_rc::{pith_struct_release, pith_struct_retain, with_struct_header};
    use super::super::struct_weak::{pith_struct_weak_release, pith_struct_weak_retain};
    use super::*;

    #[test]
    fn a_tag_has_one_value() {
        for tag in 0..UNIT_VARIANTS as i64 {
            let value = pith_unit_variant(tag);
            // SAFETY: the value points at its tag.
            assert_eq!(unsafe { (value as *const i64).read() }, tag);
            assert_eq!(value, pith_unit_variant(tag));
            let table = std::ptr::addr_of!(PITH_UNIT_VARIANTS) as i64;
            assert_eq!(value, table + tag * UNIT_VARIANT_SIZE as i64 + STRUCT_HEADER as i64);
        }
    }

    /// The table is in read-only memory, so an operation that wrote to it would
    /// end the test program as well.
    #[test]
    fn a_count_operation_leaves_a_constant_alone() {
        let value = pith_unit_variant(3);
        // SAFETY: every operation here takes any struct value.
        unsafe {
            pith_struct_release(value);
            pith_struct_release(value);
            pith_struct_retain(value);
            pith_struct_weak_retain(value);
            pith_struct_weak_release(value);
            crate::share::pith_share(value, crate::collections::list::ListTypeTag::Struct as i64);
            assert!(with_struct_header(value, |_| ()).is_none());
            assert_eq!((value as *const i64).read(), 3);
        }
        assert_eq!(PITH_UNIT_VARIANTS[3].strong, 1);
    }

    #[test]
    fn a_tag_past_the_table_gets_a_struct() {
        for tag in [UNIT_VARIANTS as i64, 100_000, -1] {
            let value = pith_unit_variant(tag);
            // SAFETY: the value is a struct that nothing else holds.
            unsafe {
                assert_eq!((value as *const i64).read(), tag);
                assert!(with_struct_header(value, |_| ()).is_some());
                pith_struct_release(value);
            }
        }
    }
}
