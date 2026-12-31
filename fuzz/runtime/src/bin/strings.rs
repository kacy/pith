//! The string entry points in `strings/` and the substring search behind them,
//! called with arbitrary bytes and arbitrary (negative, huge, off-by-one)
//! indexes, each checked against a plain slice-based model.
#![no_main]

use pith_runtime::collections::list::{
    pith_list_get_value, pith_list_len, pith_list_new, pith_list_push_value_owned,
    pith_list_release_handle, PithList,
};
use pith_runtime_fuzz::{cstr_vec, fuzz_target, take_cstr, Input, PStr};

fn find_from(h: &[u8], n: &[u8], start: usize) -> Option<usize> {
    if start > h.len() {
        return None;
    }
    if n.is_empty() {
        return Some(start);
    }
    h[start..].windows(n.len()).position(|w| w == n).map(|at| start + at)
}

/// The strings in a string list, read in place.
unsafe fn list_strings(handle: i64) -> Vec<Vec<u8>> {
    let list = PithList { ptr: handle as *mut () };
    (0..pith_list_len(list))
        .map(|i| cstr_vec(pith_list_get_value(list, i) as *const i8).expect("list element"))
        .collect()
}

unsafe fn take_list(handle: i64) -> Vec<Vec<u8>> {
    let strings = list_strings(handle);
    pith_list_release_handle(handle);
    strings
}

fuzz_target!(|data| {
    let mut input = Input::new(data);
    let op = input.byte();
    let kind = input.byte();
    unsafe {
        match op % 5 {
            0 => {
                let text = input.chunk();
                let i = input.index(text.len());
                let s = PStr::new(text, kind);
                let content = s.content();
                let want = usize::try_from(i).ok().and_then(|i| content.get(i)).copied();
                assert_eq!(pith_runtime::pith_cstring_byte_at(s.ptr(), i), want.map_or(-1, |b| b as i64));
                if let Some(b) = want {
                    assert_eq!(pith_runtime::pith_cstring_byte_at_strict(s.ptr(), i), b as i64);
                }
            }
            1 => {
                let list = pith_list_new(1);
                let mut sorted = Vec::new();
                for _ in 0..8 {
                    let chunk = input.chunk();
                    let s = pith_runtime::pith_string_copy(chunk.as_ptr(), chunk.len() as i64);
                    pith_list_push_value_owned(list, s as i64);
                    sorted.push(chunk.to_vec());
                }
                sorted.sort();
                pith_runtime::pith_sort_texts(list);
                assert_eq!(take_list(list.ptr as i64), sorted);
            }
            2 => {
                let h = PStr::new(input.chunk(), kind);
                let n = PStr::new(input.rest(), kind >> 2);
                let (hc, nc) = (h.content(), n.content());
                let first = find_from(&hc, &nc, 0);
                assert_eq!(pith_runtime::pith_cstring_index_of_from(h.ptr(), n.ptr(), 0), first.map_or(-1, |i| i as i64));
                let any = hc.iter().position(|b| nc.contains(b)).map_or(-1, |i| i as i64);
                assert_eq!(pith_runtime::pith_cstring_index_of_any_from(h.ptr(), n.ptr(), 0), any);
            }
            3 => {
                let a = PStr::new(input.chunk(), kind);
                let b = PStr::new(input.rest(), kind >> 2);
                let (ac, bc) = (a.content(), b.content());
                let mut joined = ac.clone();
                joined.extend_from_slice(&bc);
                assert_eq!(take_cstr(pith_runtime::pith_concat_cstr(a.ptr(), b.ptr())), Some(joined));
                assert_eq!(pith_runtime::pith_cstring_eq(a.ptr(), b.ptr()), (ac == bc) as i64);
            }
            _ => {
                let s = PStr::new(input.rest(), kind);
                let c = s.content();
                assert_eq!(pith_runtime::pith_cstring_len(s.ptr()), c.len() as i64);
            }
        }
    }
});
