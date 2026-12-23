//! Int-keyed maps that keep small structs in the table itself.
//!
//! A struct in a map is normally a box of its own: a 32-byte header and the
//! fields, wherever the allocator had room. Once a map outgrows the cache,
//! every insert, replace, walk and drop then waits on memory for each record.
//! A map *in rows* stores the fields next to the key instead. There is no box,
//! no count and nothing to chase.
//!
//! The compiler asks for it (`passes::map_rows` in the backend) only for a
//! struct type nothing in the program writes to after building one, and only
//! where every read of the map's values reads fields. Then nobody can tell a
//! copy of a record from the record.
//!
//! Rows never have to be understood by the rest of the runtime. A map in rows
//! carries a magic word of its own, so any entry point that does not know
//! about rows misses its magic check, and the miss path ([`leave_rows`]) puts
//! every record in a box of its own and lets the call go ahead. The map stays
//! boxed from then on. A map another thread can reach, and a map in a run that
//! collects cycles or checks counts, is never in rows.

use super::{map_magic_ok, KeyType, MapImpl, MAP_MAGIC};
use crate::collections::key::SeededState;
use crate::collections::list::{list_from_words, ListTypeTag};
use crate::runtime_core::{pith_struct_alloc, pith_struct_set_dtor};
use hashbrown::hash_map::Entry;
use hashbrown::HashMap;
use std::sync::atomic::Ordering;

/// Magic word of a map in rows ("PMRW").
pub(super) const MAP_ROWS_MAGIC: u32 = 0x574d_5250;

/// Widest record kept in a table. A wider one moves too much on every rehash.
pub(super) const MAX_ROW_WORDS: usize = 8;

/// Runs a record's compiled destructor on its fields: a function that drops
/// each counted field it reads from the pointer, and nothing else.
type RowDtor = unsafe extern "C" fn(i64);

/// A table of records `N` words wide.
struct Table<const N: usize>(HashMap<i64, [i64; N], SeededState>);

/// A record that has left the table.
type Taken = [i64; MAX_ROW_WORDS];

/// What the map asks of a table, whatever its width.
trait RowTable {
    fn width(&self) -> usize;
    fn len(&self) -> usize;
    /// Store `words` under `key`; the record that was there comes back.
    fn put(&mut self, key: i64, words: &[i64]) -> Option<Taken>;
    fn get(&self, key: i64) -> Option<*const i64>;
    fn take(&mut self, key: i64) -> Option<Taken>;
    fn each(&self, f: &mut dyn FnMut(i64, &[i64]));
}

#[inline(always)]
fn widen<const N: usize>(row: [i64; N]) -> Taken {
    let mut out = [0; MAX_ROW_WORDS];
    out[..N].copy_from_slice(&row);
    out
}

impl<const N: usize> RowTable for Table<N> {
    fn width(&self) -> usize {
        N
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn put(&mut self, key: i64, words: &[i64]) -> Option<Taken> {
        let Ok(row) = <[i64; N]>::try_from(words) else {
            // the caller compares widths first
            return None;
        };
        match self.0.entry(key) {
            Entry::Occupied(mut slot) => Some(widen(std::mem::replace(slot.get_mut(), row))),
            Entry::Vacant(slot) => {
                slot.insert(row);
                None
            }
        }
    }

    fn get(&self, key: i64) -> Option<*const i64> {
        self.0.get(&key).map(|row| row.as_ptr())
    }

    fn take(&mut self, key: i64) -> Option<Taken> {
        self.0.remove(&key).map(widen)
    }

    fn each(&self, f: &mut dyn FnMut(i64, &[i64])) {
        for (key, row) in &self.0 {
            f(*key, row);
        }
    }
}

fn table_for(width: usize) -> Option<Box<dyn RowTable>> {
    Some(match width {
        1 => Box::new(Table::<1>(HashMap::default())),
        2 => Box::new(Table::<2>(HashMap::default())),
        3 => Box::new(Table::<3>(HashMap::default())),
        4 => Box::new(Table::<4>(HashMap::default())),
        5 => Box::new(Table::<5>(HashMap::default())),
        6 => Box::new(Table::<6>(HashMap::default())),
        7 => Box::new(Table::<7>(HashMap::default())),
        8 => Box::new(Table::<8>(HashMap::default())),
        _ => return None,
    })
}

/// The records of a map in rows.
pub(in crate::collections) struct Rows {
    table: Box<dyn RowTable>,
    /// The record type's destructor, or 0 when no field holds a count.
    dtor: i64,
}

impl Rows {
    pub(super) fn len(&self) -> usize {
        self.table.len()
    }
}

/// Drop what a record that left its table holds. No borrow of the map may be
/// live: a field's own destructor can reach the map.
#[inline(always)]
unsafe fn drop_row(dtor: i64, row: &[i64]) {
    if dtor != 0 {
        // SAFETY: `dtor` came with the record from generated code.
        // panic-guard: calling a compiler-emitted destructor on a record's fields.
        let f: RowDtor = unsafe { std::mem::transmute(dtor as usize) };
        // SAFETY: the record is no longer in the table, so its counts are ours.
        unsafe { f(row.as_ptr() as i64) };
    }
}

/// `row` as a struct of its own, taking over the counts in it.
unsafe fn box_row(row: &[i64], dtor: i64) -> i64 {
    // SAFETY: a fresh struct of `row.len()` fields, filled before anyone sees it.
    unsafe {
        let boxed = pith_struct_alloc(row.len() as i64);
        std::ptr::copy_nonoverlapping(row.as_ptr(), boxed as *mut i64, row.len());
        if dtor != 0 {
            pith_struct_set_dtor(boxed, dtor);
        }
        boxed
    }
}

/// The map behind `handle` when it is in rows.
#[inline(always)]
unsafe fn in_rows<'a>(handle: i64) -> Option<&'a mut MapImpl> {
    if !crate::handle_registry::plausibly_aligned::<MapImpl>(handle as *const ()) {
        return None;
    }
    let map = handle as *mut MapImpl;
    // SAFETY: aligned and past the null page; the magic decides the rest. A map
    // in rows is reachable from one thread only.
    unsafe {
        if std::ptr::addr_of!((*map).magic).read() != MAP_ROWS_MAGIC {
            return None;
        }
        Some(&mut *map)
    }
}

/// Whether this run may keep records in rows: nothing that walks or audits
/// boxes is on.
#[inline(always)]
fn rows_allowed() -> bool {
    use crate::switches::{ALLOC_SITES, CYCLE_GC, PERF_STATS, QUARANTINE, RC_CHECK};
    crate::switches::get() & (ALLOC_SITES | CYCLE_GC | PERF_STATS | QUARANTINE | RC_CHECK) == 0
}

/// Put every record in a box of its own and make this an ordinary map. The
/// miss path of a magic check: answers whether `ptr` is a valid map now.
#[cold]
#[inline(never)]
pub(super) unsafe fn leave_rows(ptr: *const MapImpl) -> bool {
    // SAFETY: Preconditions forwarded from the magic check.
    let Some(map) = (unsafe { in_rows(ptr as i64) }) else {
        return false;
    };
    if let Some(rows) = map.rows.take() {
        let mut boxed: HashMap<i64, i64, SeededState> =
            HashMap::with_capacity_and_hasher(rows.len(), SeededState);
        rows.table.each(&mut |key, row| {
            // SAFETY: the box takes over the record's counts; the table is dropped below.
            boxed.insert(key, unsafe { box_row(row, rows.dtor) });
        });
        map.int_values8 = Some(boxed);
    }
    map.magic = MAP_MAGIC;
    true
}

/// Store the record at `words` under `key`, taking over the counts in it.
/// `dtor` drops those counts, 0 when there are none.
///
/// # Safety
/// `map_handle` is a map, `words` points at `width` words, and `dtor` is 0 or
/// a compiled destructor that only reads those words.
#[no_mangle]
pub unsafe extern "C" fn pith_map_row_put_ikey(
    map_handle: i64,
    key: i64,
    words: i64,
    width: i64,
    dtor: i64,
) {
    // SAFETY: per this function's contract.
    let row = unsafe { std::slice::from_raw_parts(words as *const i64, width as usize) };
    // SAFETY: Preconditions forwarded from caller.
    if let Some(map) = unsafe { in_rows(map_handle) } {
        if let Some(rows) = &mut map.rows {
            if rows.table.width() == row.len() && rows.dtor == dtor {
                let old = rows.table.put(key, row);
                if let Some(old) = old {
                    // SAFETY: `old` left the table and no borrow of the map is used again.
                    unsafe { drop_row(dtor, &old[..row.len()]) };
                }
                return;
            }
        }
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { row_put_slow(map_handle, key, row, dtor) };
}

#[cold]
#[inline(never)]
unsafe fn row_put_slow(map_handle: i64, key: i64, row: &[i64], dtor: i64) {
    // SAFETY: boxes a map already in rows (of another width) and validates the handle.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        // SAFETY: the record has nowhere to go; give its counts back.
        unsafe { drop_row(dtor, row) };
        return;
    }
    {
        // SAFETY: validated above; the borrow ends before any store runs.
        let map = unsafe { &mut *(map_handle as *mut MapImpl) };
        if map.len() == 0 && map.val_size == 8 && !map.is_shared() && rows_allowed() {
            map.adopt_or_require_key_flavor(KeyType::Int, "map_insert_ikey");
            if map.uses_int_values8() && map.adopt_value_tag(ListTypeTag::Struct) {
                if let Some(mut table) = table_for(row.len()) {
                    table.put(key, row);
                    map.rows = Some(Rows { table, dtor });
                    map.magic = MAP_ROWS_MAGIC;
                    return;
                }
            }
        }
    }
    // SAFETY: the box takes over the record's counts and the map the box.
    unsafe {
        let boxed = box_row(row, dtor);
        super::pith_map_insert_ikey_owned_kind(map_handle, key, boxed, ListTypeTag::Struct as i64);
    }
}

/// Where the fields of the record under `key` are, or 0. Good until the map
/// changes. Works on a boxed map too: a struct handle points at its fields.
///
/// # Safety
/// `map_handle` is a map whose values are structs.
#[no_mangle]
pub unsafe extern "C" fn pith_map_row_get_ikey(map_handle: i64, key: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    if let Some(map) = unsafe { in_rows(map_handle) } {
        return match &map.rows {
            Some(rows) => rows.table.get(key).map_or(0, |row| row as i64),
            None => 0,
        };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { super::ops_int::map_get_ikey(map_handle, key) }.unwrap_or(0)
}

/// The records of a map, as a list of where each one's fields are. For a map
/// in rows the list holds plain words and no counts, and is good until the map
/// changes. A boxed map may be one another task can reach, and that task can
/// run in the middle of the caller's loop, so its list holds the structs the
/// way `pith_map_values_handle` does.
///
/// # Safety
/// `map_handle` is a map whose values are structs.
#[no_mangle]
pub unsafe extern "C" fn pith_map_row_values(map_handle: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    let Some(map) = (unsafe { in_rows(map_handle) }) else {
        // SAFETY: Preconditions forwarded from caller.
        return unsafe { super::pith_map_values_handle(map_handle) };
    };
    let mut words = Vec::with_capacity(map.len());
    if let Some(rows) = &map.rows {
        rows.table.each(&mut |_, row| words.push(row.as_ptr() as i64));
    }
    // SAFETY: a primitive list owns nothing it holds.
    unsafe { list_from_words(words, ListTypeTag::Primitive, false) }.ptr as i64
}

// The operations below are the ordinary entry points' first question: is this
// map in rows? Each answers it without boxing the map.

/// `Some(contains)` when the map is in rows.
#[inline(always)]
pub(super) unsafe fn contains(map_handle: i64, key: i64) -> Option<bool> {
    // SAFETY: Preconditions forwarded from caller.
    let map = unsafe { in_rows(map_handle) }?;
    map.rows.as_ref().map(|rows| rows.table.get(key).is_some())
}

/// Remove `key`; false when the map is not in rows and nothing was done.
#[inline(always)]
pub(super) unsafe fn remove(map_handle: i64, key: i64) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    let Some(map) = (unsafe { in_rows(map_handle) }) else {
        return false;
    };
    let Some(rows) = &mut map.rows else { return false };
    let (dtor, width) = (rows.dtor, rows.table.width());
    if let Some(old) = rows.table.take(key) {
        // SAFETY: `old` left the table and no borrow of the map is used again.
        unsafe { drop_row(dtor, &old[..width]) };
    }
    true
}

/// `Some(len)` when the map is in rows.
#[inline(always)]
pub(super) unsafe fn len(map_handle: i64) -> Option<usize> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { in_rows(map_handle) }.map(|map| map.len())
}

/// Add an owner; false when the map is not in rows.
#[inline(always)]
pub(super) unsafe fn retain(map_handle: i64) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    let Some(map) = (unsafe { in_rows(map_handle) }) else {
        return false;
    };
    map.rc.fetch_add(1, Ordering::Relaxed);
    true
}

/// Drop an owner, and the map with the last one; false when the map is not in
/// rows.
#[inline(always)]
pub(super) unsafe fn release(map_handle: i64) -> bool {
    // SAFETY: Preconditions forwarded from caller.
    let Some(map) = (unsafe { in_rows(map_handle) }) else {
        return false;
    };
    // one thread reaches a map in rows, so the count needs no ordering
    let held = map.rc.load(Ordering::Relaxed);
    if held > 1 {
        map.rc.store(held - 1, Ordering::Relaxed);
        return true;
    }
    let rows = map.rows.take();
    map.magic = 0;
    // SAFETY: last owner, magic scrubbed, and nothing buffers a map in rows.
    unsafe { super::lifecycle::drop_map_shell(map) };
    if let Some(rows) = rows {
        if rows.dtor != 0 {
            // SAFETY: the table is ours alone and is dropped right after.
            rows.table.each(&mut |_, row| unsafe { drop_row(rows.dtor, row) });
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::{
        pith_map_contains_ikey, pith_map_get_ikey_opt_pair, pith_map_len_handle, pith_map_new_int,
        pith_map_release_handle, pith_map_remove_ikey, pith_map_retain_handle,
    };
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static DROPPED: Cell<i64> = const { Cell::new(0) };
    }

    // records here are three words or more: the allocation tests count on
    // finding no freed two-word block, an optional's size, in a pool they adopt

    /// Stands in for a compiled destructor: adds up the records it drops.
    unsafe extern "C" fn count_drop(row: i64) {
        // SAFETY: called on a record, which has a first word.
        let first = unsafe { *(row as *const i64) };
        DROPPED.with(|d| d.set(d.get() + first));
    }

    fn put(map: i64, key: i64, row: &[i64]) {
        let dtor = count_drop as *const () as i64;
        // SAFETY: `row` is live for the call and matches `count_drop`.
        unsafe { pith_map_row_put_ikey(map, key, row.as_ptr() as i64, row.len() as i64, dtor) };
    }

    fn new_map() -> i64 {
        DROPPED.with(|d| d.set(0));
        // SAFETY: a fresh map.
        unsafe { pith_map_new_int() }.ptr as i64
    }

    fn dropped() -> i64 {
        DROPPED.with(Cell::get)
    }

    #[test]
    fn a_map_in_rows_keeps_and_drops_its_records() {
        let map = new_map();
        for key in 0..100 {
            put(map, key, &[1, key * 2, 0]);
        }
        // SAFETY: `map` is live until its last release below.
        unsafe {
            assert!(in_rows(map).is_some());
            assert_eq!(pith_map_len_handle(map), 100);
            let row = pith_map_row_get_ikey(map, 40) as *const i64;
            assert_eq!(*row.add(1), 80);
            assert_eq!(pith_map_row_get_ikey(map, 400), 0);

            put(map, 40, &[1, 7, 0]);
            assert_eq!(dropped(), 1, "the record replaced");
            pith_map_remove_ikey(map, 41);
            pith_map_remove_ikey(map, 41);
            assert_eq!(dropped(), 2, "the record removed, once");
            assert_eq!(pith_map_contains_ikey(map, 41), 0);

            pith_map_retain_handle(map);
            pith_map_release_handle(map);
            assert_eq!(dropped(), 2);
            assert!(in_rows(map).is_some(), "counting owners needs no boxes");
            pith_map_release_handle(map);
            assert_eq!(dropped(), 101, "every record exactly once");
        }
    }

    #[test]
    fn an_operation_that_needs_boxes_gets_them() {
        let map = new_map();
        for key in 0..20 {
            put(map, key, &[1, key, 0]);
        }
        // SAFETY: `map` is live until its release below.
        unsafe {
            let found = pith_map_get_ikey_opt_pair(map, 7);
            assert!(in_rows(map).is_none());
            assert_eq!(pith_map_len_handle(map), 20);
            // the same struct every time from here on, and rows reads see it
            assert_eq!(found.payload, pith_map_get_ikey_opt_pair(map, 7).payload);
            assert_eq!(found.payload, pith_map_row_get_ikey(map, 7));
            assert_eq!(*(found.payload as *const i64).add(1), 7);
            assert_eq!(dropped(), 0, "boxing moves the counts");
            put(map, 7, &[1, 70, 0]);
            assert_eq!(dropped(), 1);
            pith_map_release_handle(map);
            assert_eq!(dropped(), 21);
        }
    }

    #[test]
    fn a_record_of_another_width_sends_the_map_to_boxes() {
        let map = new_map();
        put(map, 1, &[1, 2, 3, 4]);
        put(map, 2, &[1, 2, 3]);
        // SAFETY: `map` is live until its release below.
        unsafe {
            assert!(in_rows(map).is_none());
            assert_eq!(pith_map_len_handle(map), 2);
            pith_map_release_handle(map);
        }
        assert_eq!(dropped(), 2);
        let wide = new_map();
        put(wide, 1, &[1; MAX_ROW_WORDS + 1]);
        // SAFETY: `wide` is live until its release below.
        unsafe {
            assert!(in_rows(wide).is_none());
            pith_map_release_handle(wide);
        }
    }
}
