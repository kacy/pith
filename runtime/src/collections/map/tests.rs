use super::lifecycle::*;
use super::ops::*;
use super::ops_bytes::*;
use super::ops_int::*;
use super::ops_str::*;
use super::*;
use crate::collections::list::ListTypeTag;
use std::hash::{Hash, Hasher};

fn bogus_map() -> PithMap {
    PithMap {
        ptr: 12345usize as *mut (),
    }
}

#[test]
fn invalid_map_handles_return_safe_defaults() {
    unsafe {
        let mut map = bogus_map();
        assert_eq!(pith_map_len_handle(bogus_map().ptr as i64), 0);
        assert_eq!(pith_map_len_handle(12345), 0);
        assert_eq!(pith_map_is_empty_handle(12345), 1);
        pith_map_clear(&mut map);
        pith_map_clear_handle(12345);
        pith_map_release(bogus_map());
    }
}

/// A string-valued int-key map holding one value the caller has already
/// let go of, so the map's count is the only one left.
unsafe fn map_owning_one_value(text: &[u8]) -> (i64, *mut i8) {
    let s = crate::pith_copy_bytes_to_cstring(text);
    let (handle, rc) = unsafe {
        let handle = pith_map_new_int_cstr_val().ptr as i64;
        pith_map_insert_ikey(handle, 1, s as i64);
        crate::pith_cstring_release(s);
        let rc = crate::cstring_refcount_for_tests(s);
        (handle, rc)
    };
    assert_eq!(rc, Some(1));
    (handle, s)
}

#[test]
fn removing_a_key_drops_the_maps_count_on_its_value() {
    unsafe {
        let (handle, s) = map_owning_one_value(b"evicted");
        pith_map_remove_ikey(handle, 1);
        assert_eq!(crate::cstring_refcount_for_tests(s), None);
        pith_map_release_handle(handle);
    }
}

#[test]
fn clearing_drops_the_maps_count_on_every_value() {
    unsafe {
        let (handle, s) = map_owning_one_value(b"cleared");
        pith_map_clear_handle(handle);
        assert_eq!(crate::cstring_refcount_for_tests(s), None);
        assert_eq!(pith_map_len_handle(handle), 0);
        pith_map_release_handle(handle);
    }
}

#[test]
fn overwriting_retains_the_new_value_before_releasing_the_old() {
    unsafe {
        let (handle, s) = map_owning_one_value(b"old");
        let t = crate::pith_copy_bytes_to_cstring(b"new");
        pith_map_insert_ikey(handle, 1, t as i64);
        assert_eq!(crate::cstring_refcount_for_tests(s), None);
        assert_eq!(crate::cstring_refcount_for_tests(t), Some(2));

        // storing a key over itself must not free the value in between
        pith_map_insert_ikey(handle, 1, t as i64);
        assert_eq!(crate::cstring_refcount_for_tests(t), Some(2));
        assert_eq!(pith_map_get_ikey(handle, 1), t as i64);

        pith_map_release_handle(handle);
        assert_eq!(crate::cstring_refcount_for_tests(t), Some(1));
        crate::pith_cstring_release(t);
    }
}

#[test]
fn a_second_owner_survives_the_maps_eviction() {
    unsafe {
        let handle = pith_map_new_cstr_val().ptr as i64;
        let s = crate::pith_copy_bytes_to_cstring(b"held elsewhere");
        let key = b"k\0".as_ptr() as *const i8;
        pith_map_insert_cstr(handle, key, s as i64);
        // the caller keeps its own count, as a binding of `m[k]` would
        assert_eq!(crate::cstring_refcount_for_tests(s), Some(2));

        pith_map_remove_cstr(handle, key);
        assert_eq!(crate::cstring_refcount_for_tests(s), Some(1));

        pith_map_release_handle(handle);
        crate::pith_cstring_release(s);
        assert_eq!(crate::cstring_refcount_for_tests(s), None);
    }
}

#[test]
fn values_returns_a_list_that_owns_what_it_hands_back() {
    unsafe {
        use crate::collections::list::{pith_list_get_value, pith_list_release_handle};

        let (handle, s) = map_owning_one_value(b"handed out");
        let vals = pith_map_values_handle(handle);
        // the list took its own count, so the map is free to evict
        assert_eq!(crate::cstring_refcount_for_tests(s), Some(2));

        pith_map_clear_handle(handle);
        assert_eq!(crate::cstring_refcount_for_tests(s), Some(1));
        assert_eq!(pith_list_get_value(
            crate::collections::list::PithList { ptr: vals as *mut () },
            0
        ), s as i64);

        pith_list_release_handle(vals);
        assert_eq!(crate::cstring_refcount_for_tests(s), None);
        pith_map_release_handle(handle);
    }
}

#[test]
fn plain_int_maps_never_touch_their_values() {
    unsafe {
        // 7 is not a pointer; a value-releasing map would dereference it
        let handle = pith_map_new_int().ptr as i64;
        pith_map_insert_ikey(handle, 1, 7);
        pith_map_insert_ikey(handle, 1, 8);
        assert_eq!(pith_map_get_ikey(handle, 1), 8);
        pith_map_remove_ikey(handle, 1);
        pith_map_clear_handle(handle);
        pith_map_release_handle(handle);
    }
}

/// A one-element list, and a liveness probe for it: a freed list has its
/// magic scrubbed, so its length reads back as 0 rather than 1.
unsafe fn one_element_list() -> i64 {
    use crate::collections::list::{pith_list_new_cstr, pith_list_push_value};
    let s = crate::pith_copy_bytes_to_cstring(b"elem");
    let list = unsafe {
        let list = pith_list_new_cstr();
        pith_list_push_value(list, s as i64);
        crate::pith_cstring_release(s);
        list
    };
    list.ptr as i64
}

fn list_is_alive(handle: i64) -> bool {
    use crate::collections::list::{pith_list_len, PithList};
    pith_list_len(PithList {
        ptr: handle as *mut (),
    }) == 1
}

#[test]
fn a_map_learns_its_value_kind_from_a_borrowed_store() {
    unsafe {
        use crate::collections::list::pith_list_release_handle;

        // built with no value flavor at all, the shape an empty `{}` in a
        // position the checker could not type produces
        let handle = pith_map_new_default().ptr as i64;
        let list = one_element_list();
        let key = b"k\0".as_ptr() as *const i8;
        pith_map_insert_cstr_kind(handle, key, list, ListTypeTag::List as i64);

        // the map took a count of its own, so the caller letting go is not
        // the last release
        pith_list_release_handle(list);
        assert!(list_is_alive(list));
        assert_eq!(pith_map_get_default_cstr(handle, key, 0), list);

        pith_map_release_handle(handle);
        assert!(!list_is_alive(list));
    }
}

#[test]
fn an_owned_value_hands_its_count_to_the_map() {
    unsafe {
        let handle = pith_map_new_default().ptr as i64;
        let list = one_element_list();
        let key = b"k\0".as_ptr() as *const i8;
        // the caller stops tracking the value here and never releases it
        pith_map_insert_cstr_owned_kind(handle, key, list, ListTypeTag::List as i64);
        assert!(list_is_alive(list));

        pith_map_release_handle(handle);
        assert!(!list_is_alive(list));
    }
}

#[test]
fn an_int_keyed_map_keeps_the_fast_path_for_handles_and_manages_refcounts() {
    unsafe {
        use crate::collections::list::pith_list_release_handle;

        let handle = pith_map_new_int().ptr as i64;
        assert!(with_map_ref_handle(handle, MapImpl::uses_int_values8).unwrap());
        let list1 = one_element_list();
        let list2 = one_element_list();
        pith_map_insert_ikey_kind(handle, 7, list1, ListTypeTag::List as i64);
        assert!(with_map_ref_handle(handle, MapImpl::uses_int_values8).unwrap());
        assert_eq!(pith_map_get_ikey(handle, 7), list1);
        assert_eq!(pith_map_len_handle(handle), 1);

        // Overwrite releases displaced handle; copy retains live handle; cycle children visit it.
        pith_list_release_handle(list1);
        assert!(list_is_alive(list1));
        pith_map_insert_ikey_kind(handle, 7, list2, ListTypeTag::List as i64);
        assert!(!list_is_alive(list1));

        let mut children = Vec::new();
        super::cycle_map_children(handle, &mut |raw, code| children.push((raw, code)));
        assert_eq!(
            children,
            vec![(
                list2,
                crate::collections::list::cycle_child_code(ListTypeTag::List).unwrap()
            )]
        );

        let copied = super::pith_map_copy(handle);
        pith_list_release_handle(list2);
        assert!(list_is_alive(list2));

        pith_map_release_handle(handle);
        assert!(list_is_alive(list2));
        pith_map_release_handle(copied);
        assert!(!list_is_alive(list2));
    }
}

#[test]
fn a_map_that_cannot_adopt_leaks_rather_than_frees() {
    unsafe {
        use crate::collections::list::pith_list_release_handle;

        // a value already stored without a kind leaves the map holding no
        // count on it, so adopting a tag now would start releasing counts
        // the map never took. it must refuse, and take the compensating
        // count itself instead.
        let handle = pith_map_new_default().ptr as i64;
        let first = one_element_list();
        pith_map_insert_cstr(handle, b"a\0".as_ptr() as *const i8, first);

        let second = one_element_list();
        pith_map_insert_cstr_kind(
            handle,
            b"b\0".as_ptr() as *const i8,
            second,
            ListTypeTag::List as i64,
        );
        pith_list_release_handle(second);
        assert!(list_is_alive(second));

        pith_map_release_handle(handle);
        // neither value was freed by the map: `first` is still the
        // caller's, `second` is the leak this trades for the dangle
        assert!(list_is_alive(first));
        assert!(list_is_alive(second));
        pith_list_release_handle(first);
        pith_list_release_handle(second);
    }
}

#[test]
fn values_of_a_list_valued_map_come_back_list_tagged() {
    unsafe {
        use crate::collections::list::{pith_list_len, pith_list_release_handle, PithList};

        let handle = pith_map_new_default().ptr as i64;
        let list = one_element_list();
        pith_map_insert_cstr_owned_kind(
            handle,
            b"k\0".as_ptr() as *const i8,
            list,
            ListTypeTag::List as i64,
        );
        let vals = pith_map_values_handle(handle);
        assert_eq!(
            pith_list_len(PithList {
                ptr: vals as *mut ()
            }),
            1
        );
        // the values list took its own count, so evicting the entry does
        // not free what the caller is now holding
        pith_map_clear_handle(handle);
        assert!(list_is_alive(list));

        pith_list_release_handle(vals);
        assert!(!list_is_alive(list));
        pith_map_release_handle(handle);
    }
}

#[test]
fn released_map_handles_are_rejected() {
    unsafe {
        let map = pith_map_new(0, 8, 0);
        let handle = map.ptr as i64;
        assert_eq!(pith_map_len_handle(map.ptr as i64), 0);
        pith_map_release(map);
        assert_eq!(pith_map_len_handle(map.ptr as i64), 0);
        assert_eq!(pith_map_len_handle(handle), 0);
        assert_eq!(pith_map_is_empty_handle(handle), 1);
        pith_map_release(map);
    }
}

// this test lives here rather than in cycle.rs because building a map and
// reading its handle needs the private PithMap internals. it serializes
// on the cycle test lock like every test that turns the flag on.
#[test]
#[ignore = "enables the collector flag; run serially via make test-cycle-gc"]
fn buffered_map_dies_into_the_graveyard() {
    let _guard = crate::sync::lock(&crate::cycle::CYCLE_TEST_LOCK);
    crate::cycle::force_enabled_for_tests(true);
    crate::cycle::reset_for_tests();
    unsafe {
        // a struct value observed through a weak reference proves the
        // map's death still cascades into its values.
        let value = crate::runtime_core::pith_struct_alloc(1);
        crate::runtime_core::pith_struct_weak_retain(value);

        let map = pith_map_new_tagged(0, 8, 4); // int keys, struct values
        let handle = map.ptr as i64;
        pith_map_insert_ikey(handle, 1, value); // map retains
        crate::runtime_core::pith_struct_release(value); // map holds the only count
        assert_eq!(crate::runtime_core::pith_struct_weak_upgrade(value), value);
        crate::runtime_core::pith_struct_release(value); // the upgrade's count

        pith_map_retain_handle(handle);
        pith_map_release(map); // 2 -> 1: buffered
        assert_eq!(crate::cycle::suspect_count_for_tests(handle as usize), 1);
        pith_map_release(map); // 1 -> 0: dies buffered

        assert_eq!(crate::cycle::graveyard_count_for_tests(handle as usize), 1);
        assert_eq!(
            crate::runtime_core::pith_struct_weak_upgrade(value),
            0,
            "value was released"
        );
        assert_eq!(
            pith_map_len_handle(map.ptr as i64),
            0,
            "magic scrubbed: handle no longer validates"
        );
        pith_map_retain_handle(handle); // must be a no-op, not a revival

        crate::runtime_core::pith_struct_weak_release(value);
        crate::cycle::force_enabled_for_tests(false);
        crate::cycle::reset_for_tests();
    }
}

/// A bytes-keyed map finds an entry by the key's content: a key built
/// from a string and one built from a byte vector are one entry, two keys
/// that share a prefix and a length are two, the empty key is an entry
/// like any other, and the map's own copy of each key means the caller's
/// count on the handle is untouched. The value side keeps the string
/// contract: one count per stored value, dropped on overwrite, remove and
/// free, transferred by take.
#[test]
fn bytes_keyed_map_is_keyed_by_content() {
    unsafe {
        let map = pith_map_new_bytes_cstr_val().ptr as i64;
        let from_vec = crate::bytes::pith_bytes_from_vec(b"key".to_vec());
        let from_str = crate::bytes::pith_bytes_from_string_utf8(c"key".as_ptr());
        let sibling = crate::bytes::pith_bytes_from_vec(b"kex".to_vec());
        let empty = crate::bytes::pith_bytes_from_vec(Vec::new());

        let v1 = crate::pith_copy_bytes_to_cstring(b"one");
        let v2 = crate::pith_copy_bytes_to_cstring(b"two");
        let v3 = crate::pith_copy_bytes_to_cstring(b"three");
        pith_map_insert_bkey(map, from_vec, v1 as i64);
        pith_map_insert_bkey(map, sibling, v2 as i64);
        pith_map_insert_bkey(map, empty, v3 as i64);
        assert_eq!(pith_map_len_handle(map), 3);
        assert_eq!(
            pith_map_get_bkey(map, from_str) as *mut i8,
            v1,
            "found by content"
        );
        assert_eq!(
            pith_map_get_bkey(map, sibling) as *mut i8,
            v2,
            "shared prefix, distinct"
        );
        assert_eq!(
            pith_map_get_bkey(map, 0) as *mut i8,
            v3,
            "null is the empty key"
        );
        assert_eq!(pith_map_contains_bkey(map, from_str), 1);
        assert_eq!(pith_map_get_default_bkey(map, from_str, 7) as *mut i8, v1);
        let absent = crate::bytes::pith_bytes_from_vec(b"ke".to_vec());
        assert_eq!(
            pith_map_contains_bkey(map, absent),
            0,
            "a prefix is not a key"
        );
        assert_eq!(pith_map_get_default_bkey(map, absent, 7), 7);

        // the map holds one count per value; overwriting through the other
        // spelling of the same key releases the displaced value
        assert_eq!(crate::cstring_refcount_for_tests(v1), Some(2));
        let v4 = crate::pith_copy_bytes_to_cstring(b"four");
        pith_map_insert_bkey_owned(map, from_str, v4 as i64);
        assert_eq!(pith_map_len_handle(map), 3, "same key, one entry");
        assert_eq!(crate::cstring_refcount_for_tests(v1), Some(1), "displaced");
        assert_eq!(
            crate::cstring_refcount_for_tests(v4),
            Some(1),
            "owned: transferred"
        );

        // keys() hands out fresh bytes objects the list owns
        let list = pith_map_keys_bkey(map);
        let list_handle = crate::collections::list::PithList {
            ptr: list as *mut (),
        };
        assert_eq!(crate::collections::list::pith_list_len(list_handle), 3);
        let first = crate::collections::list::pith_list_get_value(list_handle, 0);
        assert!(crate::bytes::with_bytes(first, |_| ()).is_some());
        assert!(first != from_vec && first != sibling && first != empty);
        crate::collections::list::pith_list_release_handle(list);

        // take transfers the value's count; remove releases it
        let taken = pith_map_take_bkey(map, sibling) as *mut i8;
        assert_eq!(taken, v2);
        assert_eq!(
            crate::cstring_refcount_for_tests(v2),
            Some(2),
            "count came with it"
        );
        crate::pith_cstring_release(v2);
        pith_map_remove_bkey(map, from_vec);
        assert_eq!(pith_map_contains_bkey(map, from_str), 0);
        assert_eq!(pith_map_len_handle(map), 1);

        for h in [from_vec, from_str, sibling, empty, absent] {
            let rc = crate::bytes::with_bytes_obj(h, |b| {
                b.rc.load(std::sync::atomic::Ordering::Relaxed)
            })
            .expect("the map never took a count");
            assert_eq!(rc, 1);
            crate::bytes::pith_bytes_release(h);
        }
        for v in [v1, v2, v3] {
            crate::pith_cstring_release(v);
        }
        pith_map_release_handle(map);
    }
}

// --- the borrowed-key contract -----------------------------------------

/// The inputs the hash-equality proof runs over. A key that is empty, one
/// byte, or a single ascii word is the ordinary case; the rest are the ones
/// a naive "hash the bytes" would get wrong. A zero byte cannot reach a
/// c-string key, but it can reach a bytes key, and the two `KeyRef` arms
/// share the impl, so it is covered here where it can be.
fn hash_probe_inputs() -> Vec<Vec<u8>> {
    vec![
        Vec::new(),
        b"a".to_vec(),
        b"ab".to_vec(),
        b"region".to_vec(),
        b"user-1000-region".to_vec(),
        // a prefix and the same bytes with more after them: the length has
        // to enter the hash, or these two collide.
        b"abc".to_vec(),
        // embedded zero bytes (bytes keys can hold them)
        vec![0u8],
        vec![b'a', 0, b'b'],
        vec![0, 0, 0, 0],
        // multi-byte utf-8
        "\u{e9}".as_bytes().to_vec(),
        "\u{65e5}\u{672c}\u{8a9e}".as_bytes().to_vec(),
        "\u{1f600}".as_bytes().to_vec(),
        // long: past every small-buffer boundary in sight
        vec![b'x'; 255],
        vec![b'y'; 4096],
        // the same width as an int key's payload, in case a tag were ever
        // dropped
        vec![0u8; 8],
    ]
}

fn hash_with(state: &std::collections::hash_map::RandomState, value: &impl Hash) -> u64 {
    use std::hash::BuildHasher;
    let mut hasher = state.build_hasher();
    value.hash(&mut hasher);
    hasher.finish()
}

/// The one that would fail silently.
///
/// `KeyRef` is what every probe hashes and `MapKey` is what the table
/// stores, so if the two ever wrote different bytes for the same content
/// the table would stop finding keys it holds: no crash, no diagnostic,
/// just every string-keyed map in every program missing entries. This
/// asserts the two agree under the map's own hasher, for every shape in
/// `hash_probe_inputs`, and that the tag keeps the three flavors apart.
#[test]
fn key_ref_hashes_like_map_key() {
    let state = std::collections::hash_map::RandomState::new();
    for bytes in hash_probe_inputs() {
        assert_eq!(
            hash_with(&state, &KeyRef::Str(&bytes).probe()),
            hash_with(&state, &MapKey::string(&bytes)),
            "string flavor, {} bytes",
            bytes.len()
        );
        assert_eq!(
            hash_with(&state, &KeyRef::Bytes(&bytes).probe()),
            hash_with(&state, &MapKey::bytes(&bytes)),
            "bytes flavor, {} bytes",
            bytes.len()
        );
        // and the tag has to keep the flavors apart, or a Map[Bytes, V]
        // and a Map[String, V] would share entries
        assert_ne!(
            hash_with(&state, &KeyRef::Str(&bytes).probe()),
            hash_with(&state, &KeyRef::Bytes(&bytes).probe()),
            "flavors must not collide, {} bytes",
            bytes.len()
        );
        assert!(KeyRef::Str(&bytes).probe().matches(&MapKey::string(&bytes)));
        assert!(KeyRef::Bytes(&bytes).probe().matches(&MapKey::bytes(&bytes)));
        assert!(!KeyRef::Str(&bytes).probe().matches(&MapKey::bytes(&bytes)));
        assert!(!KeyRef::Bytes(&bytes).probe().matches(&MapKey::string(&bytes)));
        assert_eq!(
            MapKey::from(&KeyRef::Str(&bytes).probe()),
            MapKey::string(&bytes)
        );
        assert_eq!(
            MapKey::from(&KeyRef::Bytes(&bytes).probe()),
            MapKey::bytes(&bytes)
        );
    }
    // a prefix must not hash like the longer key it is a prefix of
    assert_ne!(
        hash_with(&state, &KeyRef::Str(b"ab").probe()),
        hash_with(&state, &KeyRef::Str(b"abc").probe())
    );
    for n in [i64::MIN, -1, 0, 1, 255, i64::MAX] {
        assert_eq!(
            hash_with(&state, &KeyRef::Int(n).probe()),
            hash_with(&state, &MapKey::int(n)),
            "int flavor, {n}"
        );
        assert!(KeyRef::Int(n).probe().matches(&MapKey::int(n)));
    }
}

/// The same claim through the table rather than the hasher: a key stored
/// as `MapKey` is found by the `KeyRef` for the same content.
#[test]
fn a_stored_key_is_found_by_its_borrowed_form() {
    for bytes in hash_probe_inputs() {
        let mut table: KeyTable<Vec<u8>> = KeyTable::default();
        assert_eq!(table.insert(&KeyRef::Str(&bytes), vec![1]), None);
        assert_eq!(table.insert(&KeyRef::Bytes(&bytes), vec![2]), None);
        assert_eq!(table.get(&KeyRef::Str(&bytes)), Some(&vec![1]));
        assert_eq!(table.get(&KeyRef::Bytes(&bytes)), Some(&vec![2]));
    }
}

/// A c-string key one byte longer than the one already stored must not
/// find it. The borrowed probe carries its own length, and this is the
/// shape a length mistake in `with_cstr_key` would show up as.
#[test]
fn a_borrowed_cstr_key_carries_its_length() {
    unsafe {
        let map = pith_map_new_default().ptr as i64;
        let ab = b"ab\0".as_ptr() as *const i8;
        let abc = b"abc\0".as_ptr() as *const i8;
        let empty = b"\0".as_ptr() as *const i8;
        pith_map_insert_cstr(map, ab, 1);
        assert_eq!(pith_map_contains_cstr(map, ab), 1);
        assert_eq!(pith_map_contains_cstr(map, abc), 0);
        assert_eq!(pith_map_contains_cstr(map, empty), 0);
        pith_map_insert_cstr(map, empty, 7);
        assert_eq!(pith_map_get_default_cstr(map, empty, 0), 7);
        assert_eq!(pith_map_len_handle(map), 2);
        pith_map_release_handle(map);
    }
}

// --- allocation counts -------------------------------------------------
//
// what the borrowed probes and the inline values buy, stated as the only
// number that can show it: an operation on a key the map already holds
// allocates nothing at all, and a new entry allocates once, for the key.

use crate::collections::alloc_probe::allocations_during;

/// How many allocations a hit makes that returns an optional, once it has used up
/// the shells that this thread's pool got from an earlier test.
fn allocations_past_the_pool(hit: impl Fn()) -> u64 {
    while allocations_during(&hit) == 0 {}
    allocations_during(&hit)
}

#[test]
fn string_key_hits_allocate_nothing_for_the_key() {
    unsafe {
        let map = pith_map_new_default().ptr as i64;
        let key = b"user-1000-region\0".as_ptr() as *const i8;
        let absent = b"user-1001-region\0".as_ptr() as *const i8;
        pith_map_insert_cstr(map, key, 1);

        assert_eq!(allocations_during(|| { pith_map_get_default_cstr(map, key, 0); }), 0);
        assert_eq!(
            allocations_during(|| {
                pith_map_get_cstr_strict(map, key);
            }),
            0
        );
        // `.get(k)` returns an optional. A hit is a Some shell, a heap
        // allocation by construction; it is the caller's value, not a copy
        // of the key, so the claim here is that it is the ONLY allocation.
        // A miss is the null pointer and allocates nothing.
        assert_eq!(
            allocations_past_the_pool(|| {
                pith_map_get_cstr_opt(map, key);
            }),
            1
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_get_cstr_opt(map, absent);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_get_default_cstr(map, key, 0);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_contains_cstr(map, key);
            }),
            0
        );
        // a miss probes and allocates nothing either
        assert_eq!(
            allocations_during(|| {
                pith_map_contains_cstr(map, absent);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_get_default_cstr(map, absent, 0);
            }),
            0
        );
        // an overwrite of a key the map holds: nothing for the key, which
        // the map already has, and nothing for the value, which goes into
        // the table itself
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_cstr(map, key, 2);
            }),
            0
        );
        assert_eq!(pith_map_get_default_cstr(map, key, 0), 2);
        // a remove of a key the map holds frees, and allocates nothing
        assert_eq!(
            allocations_during(|| {
                pith_map_remove_cstr(map, key);
            }),
            0
        );
        assert_eq!(pith_map_len_handle(map), 0);

        pith_map_release_handle(map);
    }
}

#[test]
fn a_new_string_key_allocates_the_key_once() {
    unsafe {
        let map = pith_map_new_default().ptr as i64;
        // insert one first, so the table is past its initial allocation
        // and the count below is the entry's own cost
        pith_map_insert_cstr(map, b"seed\0".as_ptr() as *const i8, 0);
        let fresh = b"a-key-the-map-has-never-seen\0".as_ptr() as *const i8;
        // the map's own copy of the key, and nothing else
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_cstr(map, fresh, 5);
            }),
            1
        );
        assert_eq!(pith_map_get_default_cstr(map, fresh, 0), 5);
        pith_map_release_handle(map);
    }
}

#[test]
fn bytes_key_hits_allocate_nothing_for_the_key() {
    unsafe {
        let map = pith_map_new_bytes().ptr as i64;
        let key = crate::bytes::pith_bytes_from_vec(b"user-1000-region".to_vec());
        let absent = crate::bytes::pith_bytes_from_vec(b"user-1001-region".to_vec());
        pith_map_insert_bkey(map, key, 1);

        assert_eq!(allocations_during(|| { pith_map_get_bkey(map, key); }), 0);
        assert_eq!(
            allocations_during(|| {
                pith_map_get_bkey_strict(map, key);
            }),
            0
        );
        // as in the string test: a hit's Some shell is the one allocation,
        // and it is the returned value rather than a copy of the key; a
        // miss allocates nothing
        assert_eq!(
            allocations_past_the_pool(|| {
                pith_map_get_bkey_opt(map, key);
            }),
            1
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_get_bkey_opt(map, absent);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_get_default_bkey(map, key, 0);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_contains_bkey(map, key);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_contains_bkey(map, absent);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_bkey(map, key, 2);
            }),
            0
        );
        assert_eq!(pith_map_get_bkey(map, key), 2);
        // a short key (<= 22 bytes) the map has never seen stays inline: zero allocations
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_bkey(map, absent, 9);
            }),
            0
        );
        assert_eq!(pith_map_get_bkey(map, absent), 9);
        // a key longer than INLINE_KEY_MAX (22 bytes) allocates once for its heap box
        let long_absent =
            crate::bytes::pith_bytes_from_vec(b"key-longer-than-twenty-two-bytes-heap".to_vec());
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_bkey(map, long_absent, 11);
            }),
            1
        );
        assert_eq!(pith_map_get_bkey(map, long_absent), 11);
        pith_map_remove_bkey(map, long_absent);
        crate::bytes::pith_bytes_release(long_absent);
        assert_eq!(
            allocations_during(|| {
                pith_map_remove_bkey(map, key);
                pith_map_remove_bkey(map, absent);
            }),
            0
        );
        assert_eq!(pith_map_len_handle(map), 0);

        crate::bytes::pith_bytes_release(key);
        crate::bytes::pith_bytes_release(absent);
        pith_map_release_handle(map);
    }
}

/// An int-keyed map that cannot use the scalar fast path (this one owns
/// heap values) goes through the shared table, so it gets the same
/// treatment.
#[test]
fn int_key_hits_allocate_nothing_for_the_key() {
    unsafe {
        let map = pith_map_new_int_cstr_val().ptr as i64;
        let s = crate::pith_copy_bytes_to_cstring(b"value");
        pith_map_insert_ikey(map, 7, s as i64);

        assert_eq!(allocations_during(|| { pith_map_get_ikey(map, 7); }), 0);
        assert_eq!(
            allocations_during(|| {
                pith_map_contains_ikey(map, 7);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_contains_ikey(map, 8);
            }),
            0
        );
        // nothing for the key, nothing for the value
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_ikey(map, 7, s as i64);
            }),
            0
        );
        // and an int key the map has never seen allocates nothing at all:
        // there is no key content to copy and the value goes inline
        assert_eq!(
            allocations_during(|| {
                pith_map_insert_ikey(map, 8, s as i64);
            }),
            0
        );
        assert_eq!(
            allocations_during(|| {
                pith_map_remove_ikey(map, 7);
                pith_map_remove_ikey(map, 8);
            }),
            0
        );

        crate::pith_cstring_release(s);
        pith_map_release_handle(map);
    }
}

// --- the fused update ---------------------------------------------------

/// The fused update has to answer exactly what the read-then-store pair it
/// replaces answers, for every key flavor and whatever the values are
/// doing: negative, zero, and up to the ends of the Int range. A sum past
/// either end stops the program, like `+` on an Int (the abort goldens
/// cover that), so the pairs here are the ones that fit.
#[test]
fn a_fused_update_matches_the_pair_it_replaces() {
    unsafe {
        let deltas = [1i64, 0, -1, -40, i64::MAX, i64::MIN];
        let starts = [0i64, 7, -9, i64::MAX, i64::MIN];
        let key = b"user-1000-region\0".as_ptr() as *const i8;
        let bkey = crate::bytes::pith_bytes_from_vec(b"user-1000-region".to_vec());
        for start in starts {
            for delta in deltas {
                let Some(expected) = start.checked_add(delta) else {
                    continue;
                };

                let smap = pith_map_new_default().ptr as i64;
                pith_map_insert_cstr(smap, key, start);
                assert_eq!(pith_map_upsert_add_cstr(smap, key, delta), expected);
                assert_eq!(pith_map_get_cstr_strict(smap, key), expected);
                assert_eq!(pith_map_len_handle(smap), 1);
                pith_map_release_handle(smap);

                let imap = pith_map_new_int().ptr as i64;
                pith_map_insert_ikey(imap, 7, start);
                assert_eq!(pith_map_upsert_add_ikey(imap, 7, delta), expected);
                assert_eq!(pith_map_get_ikey_strict(imap, 7), expected);
                assert_eq!(pith_map_len_handle(imap), 1);
                pith_map_release_handle(imap);

                let bmap = pith_map_new_bytes().ptr as i64;
                pith_map_insert_bkey(bmap, bkey, start);
                assert_eq!(pith_map_upsert_add_bkey(bmap, bkey, delta), expected);
                assert_eq!(pith_map_get_bkey_strict(bmap, bkey), expected);
                assert_eq!(pith_map_len_handle(bmap), 1);
                pith_map_release_handle(bmap);
            }
        }
        crate::bytes::pith_bytes_release(bkey);
    }
}

/// The counting update answers what the `contains_key` branch it replaces
/// answers: a held key gets the delta, wrapping like `add`, and a missing
/// key gets the initial value, for every key flavor. A miss on an int map
/// whose values are heap-free but not in the scalar fast path (a map built
/// before it learned its value size) takes the shared table, so that path
/// is covered by the string and bytes maps here.
#[test]
fn a_counting_update_adds_to_a_held_key_and_inserts_a_missing_one() {
    unsafe {
        let key = b"user-1000-region\0".as_ptr() as *const i8;
        let other = b"user-1001-region\0".as_ptr() as *const i8;
        let bkey = crate::bytes::pith_bytes_from_vec(b"user-1000-region".to_vec());
        let bother = crate::bytes::pith_bytes_from_vec(b"user-1001-region".to_vec());
        for (start, delta) in [(0i64, 1i64), (7, -9), (i64::MAX, -1), (i64::MIN, 1)] {
            let expected = start + delta;

            let smap = pith_map_new_default().ptr as i64;
            assert_eq!(pith_map_add_or_insert_cstr(smap, key, delta, start), start);
            assert_eq!(pith_map_add_or_insert_cstr(smap, key, delta, 99), expected);
            assert_eq!(pith_map_add_or_insert_cstr(smap, other, delta, 5), 5);
            assert_eq!(pith_map_get_cstr_strict(smap, key), expected);
            assert_eq!(pith_map_len_handle(smap), 2);
            pith_map_release_handle(smap);

            let imap = pith_map_new_int().ptr as i64;
            assert_eq!(pith_map_add_or_insert_ikey(imap, 7, delta, start), start);
            assert_eq!(pith_map_add_or_insert_ikey(imap, 7, delta, 99), expected);
            assert_eq!(pith_map_add_or_insert_ikey(imap, 8, delta, 5), 5);
            assert_eq!(pith_map_get_ikey_strict(imap, 7), expected);
            assert_eq!(pith_map_len_handle(imap), 2);
            pith_map_release_handle(imap);

            let bmap = pith_map_new_bytes().ptr as i64;
            assert_eq!(pith_map_add_or_insert_bkey(bmap, bkey, delta, start), start);
            assert_eq!(pith_map_add_or_insert_bkey(bmap, bkey, delta, 99), expected);
            assert_eq!(pith_map_add_or_insert_bkey(bmap, bother, delta, 5), 5);
            assert_eq!(pith_map_get_bkey_strict(bmap, bkey), expected);
            assert_eq!(pith_map_len_handle(bmap), 2);
            pith_map_release_handle(bmap);
        }
        crate::bytes::pith_bytes_release(bkey);
        crate::bytes::pith_bytes_release(bother);
    }
}

/// A hit allocates nothing, and a miss allocates only the map's own copy
/// of a string or bytes key.
#[test]
fn a_counting_update_allocates_only_for_a_new_key() {
    unsafe {
        let key = b"user-1000-region\0".as_ptr() as *const i8;
        let map = pith_map_new_default().ptr as i64;
        pith_map_add_or_insert_cstr(map, key, 1, 1);
        assert_eq!(allocations_during(|| { pith_map_add_or_insert_cstr(map, key, 1, 1); }), 0);
        pith_map_release_handle(map);

        let imap = pith_map_new_int().ptr as i64;
        pith_map_add_or_insert_ikey(imap, 7, 1, 1);
        assert_eq!(allocations_during(|| { pith_map_add_or_insert_ikey(imap, 7, 1, 1); }), 0);
        pith_map_release_handle(imap);

        // the first key also allocates the table, so one goes in first.
        // short keys (<= 22 bytes) stay inline (0 allocs); long keys allocate once.
        let bfirst = crate::bytes::pith_bytes_from_vec(b"user-999-region".to_vec());
        let bkey = crate::bytes::pith_bytes_from_vec(b"user-1000-region".to_vec());
        let blong = crate::bytes::pith_bytes_from_vec(b"user-1000-region-extended-key".to_vec());
        let bmap = pith_map_new_bytes().ptr as i64;
        pith_map_add_or_insert_bkey(bmap, bfirst, 1, 1);
        assert_eq!(allocations_during(|| { pith_map_add_or_insert_bkey(bmap, bkey, 1, 1); }), 0);
        assert_eq!(allocations_during(|| { pith_map_add_or_insert_bkey(bmap, bkey, 1, 1); }), 0);
        assert_eq!(allocations_during(|| { pith_map_add_or_insert_bkey(bmap, blong, 1, 1); }), 1);
        assert_eq!(allocations_during(|| { pith_map_add_or_insert_bkey(bmap, blong, 1, 1); }), 0);
        pith_map_release_handle(bmap);
        crate::bytes::pith_bytes_release(bfirst);
        crate::bytes::pith_bytes_release(bkey);
        crate::bytes::pith_bytes_release(blong);
    }
}

/// The point of the entry point: an update of a key the map already holds
/// allocates nothing, the same claim the separate read and store each make
/// on their own.
#[test]
fn a_fused_update_allocates_nothing() {
    unsafe {
        let key = b"user-1000-region\0".as_ptr() as *const i8;
        let map = pith_map_new_default().ptr as i64;
        pith_map_insert_cstr(map, key, 1);
        assert_eq!(
            allocations_during(|| {
                pith_map_upsert_add_cstr(map, key, 1);
            }),
            0
        );
        pith_map_release_handle(map);

        let imap = pith_map_new_int().ptr as i64;
        pith_map_insert_ikey(imap, 7, 1);
        assert_eq!(
            allocations_during(|| {
                pith_map_upsert_add_ikey(imap, 7, 1);
            }),
            0
        );
        pith_map_release_handle(imap);

        let bkey = crate::bytes::pith_bytes_from_vec(b"user-1000-region".to_vec());
        let bmap = pith_map_new_bytes().ptr as i64;
        pith_map_insert_bkey(bmap, bkey, 1);
        assert_eq!(
            allocations_during(|| {
                pith_map_upsert_add_bkey(bmap, bkey, 1);
            }),
            0
        );
        pith_map_release_handle(bmap);
        crate::bytes::pith_bytes_release(bkey);
    }
}

/// The propagating fused update updates existing keys with zero
/// allocations, and reports misses by returning 0 without mutating the map
/// or allocating.
#[test]
fn a_try_fused_update_updates_hits_and_reports_misses_without_mutating() {
    unsafe {
        let hit = b"user-1000-region\0".as_ptr() as *const i8;
        let miss = b"user-9999-region\0".as_ptr() as *const i8;
        let map = pith_map_new_default().ptr as i64;
        pith_map_insert_cstr(map, hit, 10);
        assert_eq!(
            allocations_during(|| {
                assert_eq!(pith_map_try_upsert_add_cstr(map, hit, 5), 1);
                assert_eq!(pith_map_try_upsert_add_cstr(map, miss, 5), 0);
                assert_eq!(pith_map_try_upsert_add_cstr(map, std::ptr::null(), 5), 0);
            }),
            0
        );
        assert_eq!(pith_map_get_cstr_strict(map, hit), 15);
        assert_eq!(pith_map_len_handle(map), 1);
        pith_map_release_handle(map);

        let imap = pith_map_new_int().ptr as i64;
        pith_map_insert_ikey(imap, 7, 10);
        assert_eq!(
            allocations_during(|| {
                assert_eq!(pith_map_try_upsert_add_ikey(imap, 7, -3), 1);
                assert_eq!(pith_map_try_upsert_add_ikey(imap, 99, 5), 0);
            }),
            0
        );
        assert_eq!(pith_map_get_ikey_strict(imap, 7), 7);
        assert_eq!(pith_map_len_handle(imap), 1);
        pith_map_release_handle(imap);

        let bhit = crate::bytes::pith_bytes_from_vec(b"user-1000-region".to_vec());
        let bmiss = crate::bytes::pith_bytes_from_vec(b"user-9999-region".to_vec());
        let bmap = pith_map_new_bytes().ptr as i64;
        pith_map_insert_bkey(bmap, bhit, 20);
        assert_eq!(
            allocations_during(|| {
                assert_eq!(pith_map_try_upsert_add_bkey(bmap, bhit, 4), 1);
                assert_eq!(pith_map_try_upsert_add_bkey(bmap, bmiss, 4), 0);
            }),
            0
        );
        assert_eq!(pith_map_get_bkey_strict(bmap, bhit), 24);
        assert_eq!(pith_map_len_handle(bmap), 1);
        pith_map_release_handle(bmap);
        crate::bytes::pith_bytes_release(bhit);
        crate::bytes::pith_bytes_release(bmiss);
    }
}

/// The short path of an update and the slow one behind it have to agree on
/// every key: strings with a header and without one, bytes, and ints, at each
/// length around the one up to which a key is stored inline. Most keys share
/// their first bytes, so a search that compares too little is likely to change
/// the wrong count.
#[test]
fn an_update_finds_the_keys_of_every_length() {
    let text = b"0123456789abcdefghijklmnopqrstuv";
    let mut keys = vec![Vec::new()];
    for len in 1..=text.len() {
        keys.push(text[..len].to_vec());
        keys.push([&text[..len - 1], b"!"].concat());
    }
    unsafe {
        let smap = pith_map_new_default().ptr as i64;
        let bmap = pith_map_new_bytes().ptr as i64;
        let imap = pith_map_new_int().ptr as i64;
        for (n, content) in keys.iter().enumerate() {
            let n = n as i64;
            let headed = crate::pith_copy_bytes_to_cstring(content) as *const i8;
            // one byte past an aligned address, where a header is not looked for
            let mut bare = vec![0u64; content.len() / 8 + 2];
            let bare = (bare.as_mut_ptr() as *mut u8).add(1);
            std::ptr::copy_nonoverlapping(content.as_ptr(), bare, content.len());
            let bytes = crate::bytes::pith_bytes_from_vec(content.clone());

            for key in [headed, bare as *const i8] {
                assert_eq!(pith_map_try_upsert_add_cstr(smap, key, 1), i64::from(key != headed));
                pith_map_add_or_insert_cstr(smap, key, 1, n);
                assert_eq!(pith_map_upsert_add_cstr(smap, key, 10), pith_map_get_cstr_strict(smap, headed));
                assert_eq!(pith_map_try_upsert_add_cstr(smap, key, 100), 1);
            }
            assert_eq!(pith_map_get_cstr_strict(smap, headed), n + 222);

            assert_eq!(pith_map_try_upsert_add_bkey(bmap, bytes, 1), 0);
            assert_eq!(pith_map_add_or_insert_bkey(bmap, bytes, 1, n), n);
            assert_eq!(pith_map_add_or_insert_bkey(bmap, bytes, 1, 99), n + 1);
            assert_eq!(pith_map_upsert_add_bkey(bmap, bytes, 10), n + 11);
            assert_eq!(pith_map_try_upsert_add_bkey(bmap, bytes, 100), 1);
            assert_eq!(pith_map_get_bkey_strict(bmap, bytes), n + 111);

            assert_eq!(pith_map_try_upsert_add_ikey(imap, !n, 1), 0);
            assert_eq!(pith_map_add_or_insert_ikey(imap, !n, 1, n), n);
            assert_eq!(pith_map_add_or_insert_ikey(imap, !n, 1, 99), n + 1);
            assert_eq!(pith_map_upsert_add_ikey(imap, !n, 10), n + 11);
            assert_eq!(pith_map_try_upsert_add_ikey(imap, !n, 100), 1);
            assert_eq!(pith_map_get_ikey_strict(imap, !n), n + 111);

            crate::pith_cstring_release(headed);
            crate::bytes::pith_bytes_release(bytes);
        }
        for map in [smap, bmap, imap] {
            assert_eq!(pith_map_len_handle(map), keys.len() as i64);
        }
        // nothing that came later touched an earlier key's count
        for (n, content) in keys.iter().enumerate() {
            let n = n as i64;
            let key = crate::pith_copy_bytes_to_cstring(content);
            assert_eq!(pith_map_get_cstr_strict(smap, key), n + 222);
            assert_eq!(pith_map_get_ikey_strict(imap, !n), n + 111);
            crate::pith_cstring_release(key);
        }
        for map in [smap, bmap, imap] {
            pith_map_release_handle(map);
        }
    }
}

// --- what the collector and the wide writer see -------------------------

/// The collector reaches a map's values only through `cycle_map_children`,
/// so a ring through a map's value side is collectable exactly when every
/// value the map owns a count on is reported there once. A value missing
/// from the report leaks its ring and nothing says so; a value reported
/// twice has its count dropped further than the map ever raised it.
#[test]
fn the_collector_sees_every_value_the_map_owns_exactly_once() {
    unsafe {
        // list values, because strings and primitives are not graph nodes
        // and the collector is told nothing about them (cycle_child_code)
        let map = pith_map_new_default().ptr as i64;
        let mut stored: Vec<i64> = Vec::new();
        for i in 0..8 {
            let key = format!("key-{i}\0");
            let value = one_element_list();
            pith_map_insert_cstr_owned_kind(
                map,
                key.as_ptr() as *const i8,
                value,
                ListTypeTag::List as i64,
            );
            stored.push(value);
        }

        let mut seen: Vec<(i64, u8)> = Vec::new();
        cycle_map_children(map, &mut |child, code| seen.push((child, code)));

        assert_eq!(seen.len(), stored.len());
        for value in &stored {
            assert_eq!(seen.iter().filter(|(child, _)| child == value).count(), 1);
        }
        let code = crate::collections::list::cycle_child_code(ListTypeTag::List).unwrap();
        assert!(seen.iter().all(|(_, reported)| *reported == code));

        pith_map_release_handle(map);
        for value in &stored {
            assert!(!list_is_alive(*value));
        }
    }
}

/// `pith_map_insert_int` is the one writer that can hand a map a value
/// that is not a word, and a map constructed for one is the only way to
/// reach the boxed arm. Nothing the emitter produces gets here: every map
/// constructor above passes a value size of 8, and the emitter calls only
/// those. The arm is kept for the raw FFI, so it is tested through it.
#[test]
fn a_map_of_wide_values_reads_its_first_word_back() {
    unsafe {
        let mut map = pith_map_new(0, 16, 0);
        let handle = map.ptr as i64;
        let wide: [u8; 16] = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x08, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
            0x01, 0x02,
        ];
        pith_map_insert_int(&mut map, 42, wide.as_ptr(), 16);
        assert_eq!(pith_map_len_handle(map.ptr as i64), 1);
        assert_eq!(
            pith_map_get_ikey(handle, 42),
            i64::from_le_bytes(wide[..8].try_into().unwrap())
        );
        // a value of the wrong size is still refused rather than stored
        pith_map_insert_int(&mut map, 43, wide.as_ptr(), 8);
        assert_eq!(pith_map_len_handle(map.ptr as i64), 1);
        pith_map_release(map);
    }
}

/// A value too short to carry a word reads back as absent, the way a
/// short box did. Only the raw FFI can build such a map.
#[test]
fn a_value_shorter_than_a_word_carries_none() {
    unsafe {
        let mut map = pith_map_new(0, 4, 0);
        let handle = map.ptr as i64;
        let narrow: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];
        pith_map_insert_int(&mut map, 7, narrow.as_ptr(), 4);
        assert_eq!(pith_map_len_handle(map.ptr as i64), 1);
        assert_eq!(pith_map_get_ikey(handle, 7), 0);
        // the Optional says absent (the null pointer) rather than
        // "present, zero"
        assert_eq!(pith_map_get_ikey_opt(handle, 7), 0);
        pith_map_release(map);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn strict_int_key_miss_is_caught_by_isolate_call() {
    extern "C" fn miss(closure: i64) -> i64 {
        unsafe {
            let handle = crate::pith_closure_get_env(closure, 0);
            pith_map_get_ikey_strict(handle, 99)
        }
    }
    unsafe {
        let map = pith_map_new_int().ptr as i64;
        pith_map_insert_ikey(map, 1, 42);
        let closure = crate::pith_closure_new(miss as *const () as usize as i64);
        crate::pith_closure_set_env(closure, 0, map);
        let msg_ptr = crate::failure::pith_isolate_call(closure);
        let msg = std::ffi::CStr::from_ptr(msg_ptr).to_string_lossy().into_owned();
        crate::pith_cstring_release(msg_ptr);
        crate::pith_closure_release(closure);
        pith_map_release_handle(map);
        assert!(
            msg.contains("map key not found: 99"),
            "expected missing int key diagnostic, got: {msg}"
        );
    }
}

#[test]
fn with_map_mut_and_ref_handles_self_aliasing_and_distinct_maps() {
    unsafe {
        let a = pith_map_new_int();
        let b = pith_map_new_int();
        pith_map_insert_ikey(a.ptr as i64, 1, 10);
        pith_map_insert_ikey(b.ptr as i64, 2, 20);

        // distinct maps merge via `on_distinct`
        let distinct = with_map_mut_and_ref(
            a,
            b,
            |dst, src| {
                if let Some(src_fast) = &src.int_values8 {
                    for (&k, &v) in src_fast.iter() {
                        dst.insert_int_value(k, v);
                    }
                }
                "distinct"
            },
            |_| "same",
        );
        assert_eq!(distinct, Some("distinct"));
        assert_eq!(pith_map_len_handle(a.ptr as i64), 2);
        assert_eq!(pith_map_get_ikey(a.ptr as i64, 2), 20);

        // self-aliasing takes `on_same` with a single `&mut MapImpl`
        let same = with_map_mut_and_ref(
            a,
            a,
            |_, _| "distinct",
            |map| {
                map.insert_int_value(3, 30);
                "same"
            },
        );
        assert_eq!(same, Some("same"));
        assert_eq!(pith_map_get_ikey(a.ptr as i64, 3), 30);

        // invalid handles return None
        assert!(with_map_mut_and_ref(bogus_map(), a, |_, _| (), |_| ()).is_none());
        assert!(with_map_mut_and_ref(a, bogus_map(), |_, _| (), |_| ()).is_none());

        // shared ref2 handles both distinct and aliased maps
        assert_eq!(with_map_ref2(a, b, |x, y| (x.len(), y.len())), Some((3, 1)));
        assert_eq!(with_map_ref2(a, a, |x, y| x.len() + y.len()), Some(6));
        assert!(with_map_ref2(a, bogus_map(), |_, _| ()).is_none());

        pith_map_release(a);
        pith_map_release(b);
    }
}

#[test]
fn map_clear_empties_storage_before_releasing_values() {
    use std::sync::atomic::{AtomicI64, Ordering};
    static OBSERVED_MAP: AtomicI64 = AtomicI64::new(0);
    static OBSERVED_LEN: AtomicI64 = AtomicI64::new(-1);

    extern "C" fn observe_map_dtor(_ptr: i64) {
        let h = OBSERVED_MAP.load(Ordering::Relaxed);
        let len = unsafe { pith_map_len_handle(h) };
        OBSERVED_LEN.store(len, Ordering::Relaxed);
    }

    unsafe {
        let map = pith_map_new_default().ptr as i64;
        OBSERVED_MAP.store(map, Ordering::Relaxed);
        OBSERVED_LEN.store(-1, Ordering::Relaxed);

        let s = crate::runtime_core::pith_struct_alloc(1);
        crate::runtime_core::pith_struct_set_dtor(
            s,
            observe_map_dtor as *const () as usize as i64,
        );
        let key = b"k\0".as_ptr() as *const i8;
        pith_map_insert_cstr_owned_kind(map, key, s, 4); // Struct
        assert_eq!(pith_map_len_handle(map), 1);

        pith_map_clear_handle(map);
        assert_eq!(
            OBSERVED_LEN.load(Ordering::Relaxed),
            0,
            "map storage must be emptied before value destructors run"
        );
        assert_eq!(pith_map_len_handle(map), 0);
        pith_map_release_handle(map);
    }
}

#[test]
fn map_pop_get_or_insert_entries_and_copy() {
    unsafe {
        // get_or_insert on string -> int: zero allocations on hit
        let smap = pith_map_new_default().ptr as i64;
        let k1 = c"alpha".as_ptr();
        let k2 = c"beta".as_ptr();
        assert_eq!(pith_map_get_or_insert_cstr(smap, k1, 10), 10);
        assert_eq!(
            allocations_during(|| {
                assert_eq!(pith_map_get_or_insert_cstr(smap, k1, 99), 10);
            }),
            0
        );
        assert_eq!(pith_map_get_or_insert_cstr(smap, k2, 0), 0);

        // entries snapshot returns 2-slot [keys, vals] struct with matching lengths
        let pair = pith_map_entries(smap);
        assert_ne!(pair, 0);
        let keys_h = *(pair as *const i64);
        let vals_h = *((pair as *const i64).add(1));
        assert_eq!(
            crate::collections::list::pith_list_len(crate::collections::list::PithList {
                ptr: keys_h as *mut ()
            }),
            2
        );
        assert_eq!(
            crate::collections::list::pith_list_len(crate::collections::list::PithList {
                ptr: vals_h as *mut ()
            }),
            2
        );
        crate::runtime_core::pith_struct_release(pair);

        // copy clones independently
        let scopy = pith_map_copy(smap);
        assert_eq!(pith_map_len_handle(scopy), 2);
        // pop distinguishes Some(0) from None
        let pop_zero = pith_map_pop_cstr_opt(smap, k2);
        assert_ne!(pop_zero, 0);
        assert_eq!(*(pop_zero as *const i64), 1);
        assert_eq!(*((pop_zero as *const i64).add(1)), 0);
        crate::runtime_core::pith_struct_release(pop_zero);
        assert_eq!(pith_map_pop_cstr_opt(smap, k2), 0);
        assert_eq!(pith_map_len_handle(smap), 1);
        assert_eq!(pith_map_len_handle(scopy), 2);
        pith_map_release_handle(smap);
        pith_map_release_handle(scopy);

        // int fast-path map: get_or_insert + pop + copy + entries
        let imap = pith_map_new_int().ptr as i64;
        assert_eq!(pith_map_get_or_insert_ikey(imap, 7, 100), 100);
        assert_eq!(
            allocations_during(|| {
                assert_eq!(pith_map_get_or_insert_ikey(imap, 7, 200), 100);
            }),
            0
        );
        let icopy = pith_map_copy(imap);
        let ipop = pith_map_pop_ikey_opt(imap, 7);
        assert_ne!(ipop, 0);
        assert_eq!(*(ipop as *const i64), 1);
        assert_eq!(*((ipop as *const i64).add(1)), 100);
        crate::runtime_core::pith_struct_release(ipop);
        assert_eq!(pith_map_pop_ikey_opt(imap, 7), 0);
        assert_eq!(pith_map_get_ikey(icopy, 7), 100);
        pith_map_release_handle(imap);
        pith_map_release_handle(icopy);

        // heap-valued get_or_insert_kind retains only on miss and adopts tag
        let hmap = pith_map_new_default().ptr as i64;
        let v1 = crate::pith_copy_bytes_to_cstring(b"first");
        let v2 = crate::pith_copy_bytes_to_cstring(b"second");
        assert_eq!(pith_map_get_or_insert_cstr_kind(hmap, k1, v1 as i64, 1), v1 as i64);
        assert_eq!(pith_map_get_or_insert_cstr_kind(hmap, k1, v2 as i64, 1), v1 as i64);
        let hcopy = pith_map_copy(hmap);
        pith_map_release_handle(hmap);
        let hpop = pith_map_pop_cstr_opt(hcopy, k1);
        assert_ne!(hpop, 0);
        assert_eq!(*(hpop as *const i64), 1);
        let popped_s = *((hpop as *const i64).add(1)) as *const i8;
        assert_eq!(popped_s, v1);
        crate::pith_cstring_release(popped_s);
        crate::runtime_core::pith_struct_release(hpop);
        pith_map_release_handle(hcopy);
        crate::pith_cstring_release(v1);
        crate::pith_cstring_release(v2);

        // bytes-key map: get_or_insert + pop + copy
        let bmap = pith_map_new_bytes().ptr as i64;
        let bk = crate::bytes::pith_bytes_from_vec(b"k".to_vec());
        assert_eq!(pith_map_get_or_insert_bkey(bmap, bk, 55), 55);
        assert_eq!(pith_map_get_or_insert_bkey(bmap, bk, 66), 55);
        let bpop = pith_map_pop_bkey_opt(bmap, bk);
        assert_ne!(bpop, 0);
        assert_eq!(*(bpop as *const i64), 1);
        assert_eq!(*((bpop as *const i64).add(1)), 55);
        crate::runtime_core::pith_struct_release(bpop);
        assert_eq!(pith_map_pop_bkey_opt(bmap, bk), 0);
        crate::bytes::pith_bytes_release(bk);
        pith_map_release_handle(bmap);
    }
}

#[test]
fn get_or_insert_ikey_kind_retains_and_shares_on_non_empty_untagged_int_map() {
    unsafe {
        // Non-empty untagged int map keeps `int_values8 == Some` and cannot adopt.
        let imap = pith_map_new_int().ptr as i64;
        pith_map_insert_ikey(imap, 1, 42);
        crate::share::pith_share(imap, ListTypeTag::Map as i64);
        let s = crate::pith_copy_bytes_to_cstring(b"unadopted_int_map_val");
        let rc_before = crate::runtime_core::cstring_refcount_for_tests(s).unwrap();
        let got = pith_map_get_or_insert_ikey_kind(imap, 2, s as i64, 1);
        assert_eq!(got, s as i64);
        // Must retain under `val_tag` on miss even though `adopt_value_tag` returned false.
        let rc_after = crate::runtime_core::cstring_refcount_for_tests(s).unwrap();
        assert_eq!(rc_after, rc_before + 1);
        // Hit must not retain again.
        let s2 = crate::pith_copy_bytes_to_cstring(b"unused_default");
        let rc2_before = crate::runtime_core::cstring_refcount_for_tests(s2).unwrap();
        assert_eq!(
            pith_map_get_or_insert_ikey_kind(imap, 2, s2 as i64, 1),
            s as i64
        );
        assert_eq!(
            crate::runtime_core::cstring_refcount_for_tests(s2).unwrap(),
            rc2_before
        );
        // Clean up caller counts (plus the intentional unadopted fallback count).
        crate::pith_cstring_release(s);
        crate::pith_cstring_release(s);
        crate::pith_cstring_release(s2);
        pith_map_release_handle(imap);
    }
}

#[test]
fn map_rejects_mismatched_key_flavor_without_pointer_dereference() {
    if std::env::var_os("PITH_TEST_MAP_FLAVOR_MISMATCH_CHILD").is_some() {
        unsafe {
            let imap = pith_map_new_int().ptr as i64;
            pith_map_insert_ikey(imap, 42, 100);
            let k = crate::pith_copy_bytes_to_cstring(b"hello");
            // Must terminate cleanly with a flavor-mismatch diagnostic rather than
            // reinterpreting raw integer key `42` as a C-string pointer.
            let _ = pith_map_contains_cstr(imap, k);
        }
        return;
    }

    let exe = std::env::current_exe().expect("current test binary path");
    let out = std::process::Command::new(exe)
        .arg("--exact")
        .arg("collections::map::tests::map_rejects_mismatched_key_flavor_without_pointer_dereference")
        .arg("--nocapture")
        .env("PITH_TEST_MAP_FLAVOR_MISMATCH_CHILD", "1")
        .output()
        .expect("spawn child test");
    assert_eq!(out.status.code(), Some(1), "expected clean exit(1), got {:?}", out.status);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("whose keys are Int, not String"),
        "expected key flavor mismatch diagnostic, got: {stderr}"
    );

    unsafe {
        // An empty default map can safely adopt int-key flavor on first insert.
        let m = pith_map_new(0, 8, 0).ptr as i64;
        pith_map_insert_ikey(m, 7, 77);
        assert_eq!(pith_map_get_ikey(m, 7), 77);
        pith_map_release_handle(m);
    }
}

#[test]
fn cyclic_shared_map_inserts_and_get_or_insert_maintain_counts() {
    unsafe {
        // String-keyed shared map storing itself via `*_kind`, plain insert, and `get_or_insert`.
        let smap = pith_map_new_default().ptr as i64;
        crate::share::share_value(smap, ListTypeTag::Map);
        let k1 = b"self1\0".as_ptr() as *const i8;
        let k2 = b"self2\0".as_ptr() as *const i8;
        pith_map_insert_cstr_kind(smap, k1, smap, ListTypeTag::Map as i64);
        pith_map_insert_cstr(smap, k1, smap);
        assert_eq!(pith_map_get_or_insert_cstr(smap, k2, smap), smap);
        assert_eq!(pith_map_get_or_insert_cstr(smap, k2, smap), smap);
        assert_eq!(pith_map_len_handle(smap), 2);
        assert_eq!(
            with_map_ref_handle(smap, |r| r.rc.load(std::sync::atomic::Ordering::Relaxed)),
            Some(3) // 1 caller + 2 self-entries
        );
        pith_map_clear_handle(smap);
        pith_map_release_handle(smap);

        // Int-keyed shared map storing itself.
        let imap = pith_map_new_int().ptr as i64;
        crate::share::share_value(imap, ListTypeTag::Map);
        pith_map_insert_ikey_kind(imap, 1, imap, ListTypeTag::Map as i64);
        assert_eq!(pith_map_get_or_insert_ikey(imap, 2, imap), imap);
        assert_eq!(
            with_map_ref_handle(imap, |r| r.rc.load(std::sync::atomic::Ordering::Relaxed)),
            Some(3)
        );
        pith_map_clear_handle(imap);
        pith_map_release_handle(imap);
    }
}

#[test]
fn map_entries_preserves_ownership_and_refcounts_across_key_flavors() {
    use crate::collections::list::{pith_list_get_value, pith_list_len, PithList};

    unsafe {
        // 1. Int-keyed map (int_values8) with cstring heap values.
        let imap = pith_map_new_int_cstr_val().ptr as i64;
        let v1 = crate::pith_copy_bytes_to_cstring(b"one");
        let v2 = crate::pith_copy_bytes_to_cstring(b"two");
        pith_map_insert_ikey(imap, 10, v1 as i64);
        pith_map_insert_ikey(imap, 20, v2 as i64);
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v1), Some(2));
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v2), Some(2));

        let pair = pith_map_entries(imap);
        let keys = PithList { ptr: *(pair as *const i64) as *mut () };
        let vals = PithList { ptr: *((pair as *const i64).add(1)) as *mut () };
        assert_eq!(pith_list_len(keys), 2);
        assert_eq!(pith_list_len(vals), 2);
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v1), Some(3));
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v2), Some(3));
        let mut seen = std::collections::BTreeMap::new();
        for i in 0..2 {
            let k = pith_list_get_value(keys, i);
            let v = pith_list_get_value(vals, i) as *const i8;
            seen.insert(k, std::ffi::CStr::from_ptr(v).to_str().unwrap().to_string());
        }
        assert_eq!(seen.get(&10).map(String::as_str), Some("one"));
        assert_eq!(seen.get(&20).map(String::as_str), Some("two"));
        crate::runtime_core::pith_struct_release(pair);
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v1), Some(2));
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v2), Some(2));

        // Clear int_values8 heap map via O(1) detached table and verify reuse stays on fast path.
        pith_map_clear_handle(imap);
        assert_eq!(pith_map_len_handle(imap), 0);
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v1), Some(1));
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v2), Some(1));
        assert_eq!(with_map_ref_handle(imap, |m| m.uses_int_values8()), Some(true));
        pith_map_insert_ikey(imap, 30, v1 as i64);
        assert_eq!(pith_map_get_ikey(imap, 30), v1 as i64);
        pith_map_release_handle(imap);
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v1), Some(1));

        // 2. String-keyed map with cstring heap values: freshly minted keys have rc == 1.
        let smap = pith_map_new_cstr_val().ptr as i64;
        pith_map_insert_cstr(smap, c"k1".as_ptr(), v1 as i64);
        pith_map_insert_cstr(smap, c"k2-long-key-over-twenty-two-bytes".as_ptr(), v2 as i64);
        let spair = pith_map_entries(smap);
        let skeys = PithList { ptr: *(spair as *const i64) as *mut () };
        let svals = PithList { ptr: *((spair as *const i64).add(1)) as *mut () };
        assert_eq!(pith_list_len(skeys), 2);
        assert_eq!(pith_list_len(svals), 2);
        let mut sseen = std::collections::BTreeMap::new();
        for i in 0..2 {
            let k = pith_list_get_value(skeys, i) as *const i8;
            assert_eq!(crate::runtime_core::cstring_refcount_for_tests(k), Some(1));
            let v = pith_list_get_value(svals, i) as *const i8;
            sseen.insert(
                std::ffi::CStr::from_ptr(k).to_str().unwrap().to_string(),
                std::ffi::CStr::from_ptr(v).to_str().unwrap().to_string(),
            );
        }
        assert_eq!(sseen.get("k1").map(String::as_str), Some("one"));
        assert_eq!(
            sseen.get("k2-long-key-over-twenty-two-bytes").map(String::as_str),
            Some("two")
        );
        crate::runtime_core::pith_struct_release(spair);
        pith_map_release_handle(smap);

        // 3. Bytes-keyed map with cstring heap values.
        let bmap = pith_map_new_bytes_cstr_val().ptr as i64;
        let bk1 = crate::bytes::pith_bytes_from_slice(b"\x00ab");
        let bk2 = crate::bytes::pith_bytes_from_slice(b"bytes-key-exceeding-inline-22-bytes");
        pith_map_insert_bkey(bmap, bk1, v1 as i64);
        pith_map_insert_bkey(bmap, bk2, v2 as i64);
        let bpair = pith_map_entries(bmap);
        let bkeys = PithList { ptr: *(bpair as *const i64) as *mut () };
        let bvals = PithList { ptr: *((bpair as *const i64).add(1)) as *mut () };
        assert_eq!(pith_list_len(bkeys), 2);
        let mut bseen = std::collections::BTreeMap::new();
        for i in 0..2 {
            let k = pith_list_get_value(bkeys, i);
            let v = pith_list_get_value(bvals, i) as *const i8;
            let kbytes = crate::bytes::with_bytes(k, <[u8]>::to_vec).unwrap();
            bseen.insert(kbytes, std::ffi::CStr::from_ptr(v).to_str().unwrap().to_string());
        }
        assert_eq!(bseen.get(b"\x00ab".as_slice()).map(String::as_str), Some("one"));
        assert_eq!(
            bseen.get(b"bytes-key-exceeding-inline-22-bytes".as_slice()).map(String::as_str),
            Some("two")
        );
        crate::runtime_core::pith_struct_release(bpair);
        pith_map_release_handle(bmap);
        crate::bytes::pith_bytes_release(bk1);
        crate::bytes::pith_bytes_release(bk2);
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v1), Some(1));
        assert_eq!(crate::runtime_core::cstring_refcount_for_tests(v2), Some(1));
        crate::pith_cstring_release(v1);
        crate::pith_cstring_release(v2);
    }
}

#[test]
fn zero_copy_substring_and_byte_buffer_map_lookups() {
    unsafe {
        let map = pith_map_new(1, 8, 0).ptr as i64;
        pith_map_insert_cstr(map, c"bar".as_ptr(), 42);
        pith_map_insert_cstr(map, c"".as_ptr(), 7);
        let nul_key = crate::pith_copy_bytes_to_cstring(b"a\0b");
        pith_map_insert_cstr(map, nul_key, 99);

        let hay = crate::pith_copy_bytes_to_cstring(b"foo bar baz");
        // Substring hit and miss via tuple, pair, and contains_key.
        let opt_hit = pith_map_get_cstr_substr_opt(map, hay, 4, 7);
        assert_eq!(*(opt_hit as *const i64), 1);
        assert_eq!(*((opt_hit as *const i64).add(1)), 42);
        crate::runtime_core::pith_struct_release(opt_hit);

        let pair_hit = pith_map_get_cstr_substr_opt_pair(map, hay, 4, 7);
        assert_eq!((pair_hit.is_ok, pair_hit.payload), (1, 42));
        assert_eq!(pith_map_contains_cstr_substr(map, hay, 4, 7), 1);

        let pair_miss = pith_map_get_cstr_substr_opt_pair(map, hay, 0, 2);
        assert_eq!((pair_miss.is_ok, pair_miss.payload), (0, 0));
        assert_eq!(pith_map_contains_cstr_substr(map, hay, 0, 2), 0);

        // Clamping: negative start, oversized end, and inverted bounds -> "".
        let clamped_empty = pith_map_get_cstr_substr_opt_pair(map, hay, 6, 4);
        assert_eq!((clamped_empty.is_ok, clamped_empty.payload), (1, 7));
        assert_eq!(pith_map_contains_cstr_substr(map, hay, 6, 4), 1);

        let exact = crate::pith_copy_bytes_to_cstring(b"bar");
        let clamped_full = pith_map_get_cstr_substr_opt_pair(map, exact, -5, 99);
        assert_eq!((clamped_full.is_ok, clamped_full.payload), (1, 42));

        // Interior NUL bytes must be preserved by substring slicing.
        let nul_hay = crate::pith_copy_bytes_to_cstring(b"a\0b\0c");
        let nul_hit = pith_map_get_cstr_substr_opt_pair(map, nul_hay, 0, 3);
        assert_eq!((nul_hit.is_ok, nul_hit.payload), (1, 99));
        assert_eq!(pith_map_contains_cstr_substr(map, nul_hay, 0, 3), 1);
        let nul_miss = pith_map_get_cstr_substr_opt_pair(map, nul_hay, 0, 1);
        assert_eq!((nul_miss.is_ok, nul_miss.payload), (0, 0));

        // Null string returns None / 0 (matches pith_cstring_substring(null) -> null).
        let null_pair = pith_map_get_cstr_substr_opt_pair(map, std::ptr::null(), 0, 0);
        assert_eq!((null_pair.is_ok, null_pair.payload), (0, 0));
        assert_eq!(pith_map_contains_cstr_substr(map, std::ptr::null(), 0, 0), 0);

        // ByteBuffer lookups: empty, hit, miss, interior NUL, invalid & freed fallback to "".
        let buf = crate::bytes::pith_byte_buffer_new();
        let buf_empty = pith_map_get_cstr_buf_opt_pair(map, buf);
        assert_eq!((buf_empty.is_ok, buf_empty.payload), (1, 7));
        assert_eq!(pith_map_contains_cstr_buf(map, buf), 1);

        crate::bytes::pith_byte_buffer_write_byte(buf, b'b' as i64);
        crate::bytes::pith_byte_buffer_write_byte(buf, b'a' as i64);
        crate::bytes::pith_byte_buffer_write_byte(buf, b'r' as i64);
        let buf_opt = pith_map_get_cstr_buf_opt(map, buf);
        assert_eq!(*(buf_opt as *const i64), 1);
        assert_eq!(*((buf_opt as *const i64).add(1)), 42);
        crate::runtime_core::pith_struct_release(buf_opt);
        assert_eq!(pith_map_contains_cstr_buf(map, buf), 1);

        crate::bytes::pith_byte_buffer_clear(buf);
        crate::bytes::pith_byte_buffer_write_byte(buf, b'a' as i64);
        crate::bytes::pith_byte_buffer_write_byte(buf, 0);
        crate::bytes::pith_byte_buffer_write_byte(buf, b'b' as i64);
        let buf_nul = pith_map_get_cstr_buf_opt_pair(map, buf);
        assert_eq!((buf_nul.is_ok, buf_nul.payload), (1, 99));
        assert_eq!(pith_map_contains_cstr_buf(map, buf), 1);

        crate::bytes::pith_byte_buffer_write_byte(buf, b'x' as i64);
        let buf_miss = pith_map_get_cstr_buf_opt_pair(map, buf);
        assert_eq!((buf_miss.is_ok, buf_miss.payload), (0, 0));
        assert_eq!(pith_map_contains_cstr_buf(map, buf), 0);

        // Invalid and freed ByteBuffer handles fall back to probing "".
        let bogus_pair = pith_map_get_cstr_buf_opt_pair(map, 0);
        assert_eq!((bogus_pair.is_ok, bogus_pair.payload), (1, 7));
        assert_eq!(pith_map_contains_cstr_buf(map, 12345), 1);

        crate::bytes::pith_byte_buffer_free(buf);
        let freed_pair = pith_map_get_cstr_buf_opt_pair(map, buf);
        assert_eq!((freed_pair.is_ok, freed_pair.payload), (1, 7));

        crate::pith_cstring_release(nul_key);
        crate::pith_cstring_release(hay);
        crate::pith_cstring_release(exact);
        crate::pith_cstring_release(nul_hay);
        pith_map_release_handle(map);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn zero_copy_substr_map_lookup_traps_on_utf8_split() {
    extern "C" fn bad_utf8_get_opt(closure: i64) -> i64 {
        unsafe {
            let map = crate::pith_closure_get_env(closure, 0);
            let s = crate::pith_closure_get_env(closure, 1) as *const i8;
            // "h\xc3\xa9llo": byte 2 cuts U+00E9 in half.
            pith_map_get_cstr_substr_opt(map, s, 0, 2)
        }
    }
    extern "C" fn bad_utf8_get_pair(closure: i64) -> i64 {
        unsafe {
            let map = crate::pith_closure_get_env(closure, 0);
            let s = crate::pith_closure_get_env(closure, 1) as *const i8;
            pith_map_get_cstr_substr_opt_pair(map, s, 0, 2).is_ok
        }
    }
    extern "C" fn bad_utf8_contains(closure: i64) -> i64 {
        unsafe {
            let map = crate::pith_closure_get_env(closure, 0);
            let s = crate::pith_closure_get_env(closure, 1) as *const i8;
            pith_map_contains_cstr_substr(map, s, 0, 2)
        }
    }
    extern "C" fn bad_utf8_invalid_map(closure: i64) -> i64 {
        unsafe {
            let s = crate::pith_closure_get_env(closure, 1) as *const i8;
            // Must still validate UTF-8 bounds before checking map handle,
            // matching unfused `s.substring(0, 2)` evaluated before `map.get`.
            pith_map_get_cstr_substr_opt_pair(0, s, 0, 2).is_ok
        }
    }

    unsafe {
        let smap = pith_map_new(1, 8, 0).ptr as i64;
        let utf8 = crate::pith_copy_bytes_to_cstring("héllo".as_bytes());
        for f in [
            bad_utf8_get_opt,
            bad_utf8_get_pair,
            bad_utf8_contains,
            bad_utf8_invalid_map,
        ] {
            let closure = crate::pith_closure_new(f as *const () as usize as i64);
            crate::pith_closure_set_env(closure, 0, smap);
            crate::pith_closure_set_env(closure, 1, utf8 as i64);
            let msg_ptr = crate::failure::pith_isolate_call(closure);
            let msg = std::ffi::CStr::from_ptr(msg_ptr)
                .to_string_lossy()
                .into_owned();
            crate::pith_cstring_release(msg_ptr);
            crate::pith_closure_release(closure);
            assert!(
                msg.contains("utf-8") || msg.contains("UTF-8") || msg.contains("character"),
                "expected UTF-8 split diagnostic, got: {msg}"
            );
        }

        crate::pith_cstring_release(utf8);
        pith_map_release_handle(smap);
    }
}

#[test]
fn zero_copy_map_remove_and_bkey_slice_ops_work_and_release_displaced() {
    unsafe {
        // String-keyed map holding owned CString values: verify zero-copy substr & buf removes.
        let smap = pith_map_new_cstr_val().ptr as i64;
        let k1 = crate::pith_copy_bytes_to_cstring(b"alpha");
        let k2 = crate::pith_copy_bytes_to_cstring(b"beta");
        let k3 = crate::pith_copy_bytes_to_cstring(b"");
        let v1 = crate::pith_copy_bytes_to_cstring(b"val1");
        let v2 = crate::pith_copy_bytes_to_cstring(b"val2");
        let v3 = crate::pith_copy_bytes_to_cstring(b"val3");
        pith_map_insert_cstr(smap, k1, v1 as i64);
        pith_map_insert_cstr(smap, k2, v2 as i64);
        pith_map_insert_cstr(smap, k3, v3 as i64);
        assert_eq!(pith_map_len_handle(smap), 3);

        let hay = crate::pith_copy_bytes_to_cstring(b"xx_alpha_yy");
        pith_map_remove_cstr_substr(smap, hay, 3, 8);
        assert_eq!(pith_map_len_handle(smap), 2);
        assert_eq!(pith_map_contains_cstr(smap, k1), 0);
        // Miss and inverted range are safe no-ops.
        pith_map_remove_cstr_substr(smap, hay, 5, 2);
        assert_eq!(pith_map_len_handle(smap), 1); // inverted -> "", removes k3
        assert_eq!(pith_map_contains_cstr(smap, k3), 0);

        let buf = crate::bytes::pith_byte_buffer_new();
        let _ = crate::bytes::pith_byte_buffer_write_string_utf8(buf, k2);
        pith_map_remove_cstr_buf(smap, buf);
        assert_eq!(pith_map_len_handle(smap), 0);
        assert_eq!(pith_map_contains_cstr(smap, k2), 0);

        // Invalid buffer handle falls back to "" without crashing.
        pith_map_insert_cstr(smap, k3, v3 as i64);
        pith_map_remove_cstr_buf(smap, 0);
        assert_eq!(pith_map_len_handle(smap), 0);

        crate::bytes::pith_byte_buffer_free(buf);
        for s in [k1, k2, k3, v1, v2, v3, hay] {
            crate::pith_cstring_release(s);
        }
        pith_map_release_handle(smap);

        // Bytes-keyed map with zero-copy slice get/contains/remove.
        let bmap = pith_map_new_bytes().ptr as i64;
        let bk1 = crate::bytes::pith_bytes_from_slice(b"key\x00one");
        let bk2 = crate::bytes::pith_bytes_from_slice(b"");
        pith_map_insert_bkey(bmap, bk1, 101);
        pith_map_insert_bkey(bmap, bk2, 202);

        let frame = crate::bytes::pith_bytes_from_slice(b"hdr:key\x00one:tail");
        let opt_hit = pith_map_get_bkey_slice_opt(bmap, frame, 4, 11);
        assert_ne!(opt_hit, 0);
        assert_eq!(*(opt_hit as *const i64), 1);
        assert_eq!(*((opt_hit as *const i64).add(1)), 101);
        crate::runtime_core::pith_struct_release(opt_hit);

        let pair_hit = pith_map_get_bkey_slice_opt_pair(bmap, frame, 4, 11);
        assert_eq!(pair_hit.is_ok, 1);
        assert_eq!(pair_hit.payload, 101);

        let pair_miss = pith_map_get_bkey_slice_opt_pair(bmap, frame, 0, 3);
        assert_eq!(pair_miss.is_ok, 0);

        // Clamped inverted range matches empty Bytes key "".
        let pair_empty = pith_map_get_bkey_slice_opt_pair(bmap, frame, 8, 2);
        assert_eq!(pair_empty.is_ok, 1);
        assert_eq!(pair_empty.payload, 202);
        assert_eq!(pith_map_contains_bkey_slice(bmap, frame, 4, 11), 1);
        assert_eq!(pith_map_contains_bkey_slice(bmap, frame, 0, 3), 0);

        // Invalid bytes handle misses safely without crashing.
        assert_eq!(pith_map_get_bkey_slice_opt_pair(bmap, 0, 0, 4).is_ok, 0);
        assert_eq!(pith_map_contains_bkey_slice(bmap, 12345, 0, 4), 0);
        pith_map_remove_bkey_slice(bmap, 0, 0, 4);
        assert_eq!(pith_map_len_handle(bmap), 2);

        pith_map_remove_bkey_slice(bmap, frame, 4, 11);
        assert_eq!(pith_map_contains_bkey_slice(bmap, frame, 4, 11), 0);
        assert_eq!(pith_map_len_handle(bmap), 1);

        crate::bytes::pith_bytes_release(bk1);
        crate::bytes::pith_bytes_release(bk2);
        crate::bytes::pith_bytes_release(frame);
        pith_map_release_handle(bmap);
    }
}

/// Ordering a large map's handles loses and repeats none of them, and the
/// result goes down through memory, apart from handles a few lines apart.
#[test]
fn handles_are_put_in_memory_order() {
    let scattered = |count: i64, step: i64| (0..count).map(move |i| 0x5555_0000_0000 + (i * 7919) % count * step);
    for (count, step) in [(1, 64), (2, 64), (1024, 48), (5000, 80), (5000, 1 << 30)] {
        let handles: Vec<i64> = scattered(count, step).collect();
        let ordered = in_memory_order(handles.clone());
        let near = step * 16;
        assert!(ordered.windows(2).all(|pair| pair[1] < pair[0] + near), "{count} by {step}");
        let sorted = |mut list: Vec<i64>| {
            list.sort_unstable();
            list
        };
        assert_eq!(sorted(ordered), sorted(handles));
    }
    assert_eq!(in_memory_order(vec![]), []);
    assert_eq!(in_memory_order(vec![4096; 3]), [4096; 3]);
    assert_eq!(in_memory_order(vec![i64::MIN, i64::MAX, 0]), [i64::MAX, 0, i64::MIN]);
}

/// A map large enough to order its values still releases each of them once.
#[test]
fn a_large_map_releases_every_value_once() {
    let struct_code = ListTypeTag::Struct as i64;
    unsafe {
        let map = pith_map_new_int().ptr as i64;
        let held: Vec<i64> = (0..5000).map(|_| crate::runtime_core::pith_struct_alloc(2)).collect();
        for (key, &value) in held.iter().enumerate() {
            crate::runtime_core::pith_struct_retain(value);
            pith_map_insert_ikey_owned_kind(map, key as i64, value, struct_code);
        }
        pith_map_insert_ikey_owned_kind(map, -1, 0, struct_code);
        pith_map_release_handle(map);
        for value in held {
            assert_eq!(crate::runtime_core::pith_struct_strong_count(value), 1);
            crate::runtime_core::pith_struct_release(value);
        }
    }
}
