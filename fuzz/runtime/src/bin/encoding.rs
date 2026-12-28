//! Number parsing (parse_int, parse_float), the sha-256 block function, and the
//! utf-8 conversions between strings and bytes, each checked against a std or
//! ring oracle.
#![no_main]

use pith_runtime::bytes::{pith_bytes_from_string_utf8, pith_bytes_substring_utf8, pith_bytes_to_string_utf8};
use pith_runtime::collections::list::{
    pith_list_get_value, pith_list_new_default, pith_list_push_value, pith_list_release_handle,
};
use pith_runtime::ffi_util::ResultPair;
use pith_runtime::hash_blocks::pith_sha256_blocks;
use pith_runtime_fuzz::{fuzz_target, take_bytes, take_cstr, Input, PBytes, PStr};

/// Take a fallible builtin's pair: the ok value, or None after releasing
/// the owned error message.
unsafe fn take_pair(pair: ResultPair) -> Option<i64> {
    if pair.is_ok == 1 {
        return Some(pair.payload);
    }
    assert_eq!(pair.is_ok, 0);
    let message = take_cstr(pair.payload as *mut i8).expect("error message");
    assert!(!message.is_empty());
    None
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(start, |i| i + 1);
    &bytes[start..end.max(start)]
}

/// The sha-256 of `content` through the runtime's block function, padded here
/// the way std.hash pads it. None when the CPU lacks the instructions.
unsafe fn sha256_by_blocks(content: &[u8]) -> Option<Vec<u8>> {
    const START: [i64; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut padded = content.to_vec();
    padded.push(0x80);
    padded.resize((padded.len() + 8).next_multiple_of(64) - 8, 0);
    padded.extend((content.len() as u64 * 8).to_be_bytes());
    let input = PBytes::new(&padded);
    let state = pith_list_new_default();
    for word in START {
        pith_list_push_value(state, word);
    }
    let handle = state.ptr as i64;
    let done = pith_sha256_blocks(handle, input.0, (padded.len() / 64) as i64);
    let words: Vec<i64> = (0..8).map(|i| pith_list_get_value(state, i)).collect();
    pith_list_release_handle(handle);
    if done == 0 {
        assert_eq!(words, START, "a refused call must leave the state alone");
        return None;
    }
    Some(words.iter().flat_map(|&word| (word as u32).to_be_bytes()).collect())
}

/// The clamped byte range bytes_substring_utf8 documents.
fn clamp_range(len: usize, start: i64, end: i64) -> (usize, usize) {
    let len = len as i64;
    let lo = start.max(0).min(len);
    let hi = end.max(lo).min(len);
    (lo as usize, hi as usize)
}

fuzz_target!(|data| {
    let mut input = Input::new(data);
    let op = input.byte();
    let kind = input.byte();
    unsafe {
        match op % 5 {
            0 => {
                let text = PStr::new(input.rest(), kind);
                let content = text.content();
                let got = take_pair(pith_runtime::pith_parse_int(text.ptr()));
                let want = std::str::from_utf8(trim_ascii(&content)).ok().and_then(|t| t.parse::<i64>().ok());
                assert_eq!(got, want, "parse_int({content:?})");
            }
            1 => {
                let text = PStr::new(input.rest(), kind);
                let content = text.content();
                let got = take_pair(pith_runtime::pith_parse_float(text.ptr()));
                let want = std::str::from_utf8(&content)
                    .ok()
                    .and_then(|t| t.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v.to_bits() as i64);
                assert_eq!(got, want, "parse_float({content:?})");
            }
            2 => {
                let content = input.rest();
                if let Some(got) = sha256_by_blocks(content) {
                    assert_eq!(got, ring::digest::digest(&ring::digest::SHA256, content).as_ref());
                }
            }
            3 => {
                // string -> bytes -> string
                let text = PStr::new(input.rest(), kind);
                let content = text.content();
                let handle = pith_bytes_from_string_utf8(text.ptr());
                let back = take_cstr(pith_bytes_to_string_utf8(handle));
                assert_eq!(take_bytes(handle), Some(content.clone()));
                match std::str::from_utf8(&content) {
                    Ok(_) => assert_eq!(back, Some(content)),
                    Err(_) => assert!(back.is_none()),
                }
            }
            _ => {
                let start = input.int();
                let end = input.int();
                let raw = input.rest();
                let value = PBytes::new(raw);
                let got = take_cstr(pith_bytes_substring_utf8(value.0, start, end));
                let (lo, hi) = clamp_range(raw.len(), start, end);
                match std::str::from_utf8(&raw[lo..hi]) {
                    Ok(_) => assert_eq!(got.as_deref(), Some(&raw[lo..hi])),
                    Err(_) => assert!(got.is_none()),
                }
            }
        }
    }
});
