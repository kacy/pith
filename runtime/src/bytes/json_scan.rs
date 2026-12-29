//! Where the punctuation of a JSON text is, for `scan_json_structural` of `std.bytes`.
//!
//! The scan makes masks of 64 bytes at a time, with a bit for each byte. The masks say which
//! bytes are inside of a string, without a branch for every byte. LLVM makes the vector
//! instructions out of plain loops. The scan is in Rust because `pjq` takes 18 to 48% longer
//! with the same scan in Pith.

use super::with_bytes;
use crate::collections::list::{with_list_mut_handle, ListTypeTag};

/// How many bytes a mask is for.
const BLOCK: usize = 64;

/// Why there is no list of places.
enum Problem {
    /// A string that has a control character or no end, or a backslash outside of a string.
    Syntax,
    Memory,
}

/// The bytes of a block that pass a test, as bits.
#[inline(always)]
fn mask_of(block: &[u8; BLOCK], test: impl Fn(u8) -> bool) -> u64 {
    let mut hits = [0u8; BLOCK];
    for (hit, &byte) in hits.iter_mut().zip(block) {
        *hit = if test(byte) { 0xff } else { 0 };
    }
    let mut mask = 0;
    #[cfg(target_arch = "x86_64")]
    for (i, group) in hits.chunks_exact(16).enumerate() {
        use std::arch::x86_64::{_mm_loadu_si128, _mm_movemask_epi8};
        // SAFETY: a group has 16 bytes, and every x86-64 CPU has these instructions.
        let bits = unsafe { _mm_movemask_epi8(_mm_loadu_si128(group.as_ptr().cast())) };
        mask |= u64::from(bits as u16) << (i * 16);
    }
    #[cfg(not(target_arch = "x86_64"))]
    for (i, word) in hits.chunks_exact(8).enumerate() {
        let ones = u64::from_le_bytes(word.try_into().unwrap_or_default()) & 0x0101_0101_0101_0101;
        // the product has the lowest bit of every byte in its highest byte
        mask |= (ones.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (i * 8);
    }
    mask
}

/// What a block has to know about the ones before it.
#[derive(Default)]
struct Before {
    /// 1 when the last byte was a backslash for the first byte of this block.
    escaped: u64,
    /// Every bit when the block starts in a string, or none.
    inside: u64,
}

/// The punctuation in a block, as bits. Only the bytes in `used` count.
#[inline(always)]
fn punctuation(block: &[u8; BLOCK], used: u64, before: &mut Before) -> Result<u64, Problem> {
    let backslashes = mask_of(block, |byte| byte == b'\\') & used;
    let mut escaped = before.escaped;
    before.escaped = 0;
    // a backslash is for the byte after it, which can be a backslash too
    let mut left = backslashes & !escaped;
    while left != 0 {
        let backslash = left & left.wrapping_neg();
        escaped |= backslash << 1;
        before.escaped = backslash >> 63;
        left &= !(backslash | backslash << 1);
    }
    let quotes = mask_of(block, |byte| byte == b'"') & used & !escaped;
    // every bit from the first quote up to the second, from the third up to the fourth, ...
    let mut inside = quotes;
    for step in [1, 2, 4, 8, 16, 32] {
        inside ^= inside << step;
    }
    inside ^= before.inside;
    before.inside = if inside >> 63 == 1 { u64::MAX } else { 0 };
    let controls = mask_of(block, |byte| byte < b' ') & used;
    if (controls & inside) | (backslashes & !inside) != 0 {
        return Err(Problem::Syntax);
    }
    // `[` and `]` are `{` and `}` without the bit 0x20
    let marks = mask_of(block, |byte| {
        (byte | 0x20 == b'{') | (byte | 0x20 == b'}') | (byte == b':') | (byte == b',')
    });
    Ok(marks & used & !inside | quotes)
}

/// Add `at` and the number of each bit that is set to `places`.
#[inline(always)]
fn push_places(places: &mut Vec<i64>, mut found: u64, at: usize) -> Result<(), Problem> {
    places.try_reserve(BLOCK).map_err(|_| Problem::Memory)?;
    let mut len = places.len();
    for place in places.spare_capacity_mut() {
        if found == 0 {
            break;
        }
        place.write((at + found.trailing_zeros() as usize) as i64);
        found &= found - 1;
        len += 1;
    }
    // SAFETY: the loop wrote every number from the old length up to `len`.
    unsafe { places.set_len(len) };
    Ok(())
}

/// Add the places of the punctuation in `data[start..end]` to `places`. Inlined
/// into its caller, it takes up to 10% longer.
#[inline(never)]
fn scan(data: &[u8], start: usize, end: usize, places: &mut Vec<i64>) -> Result<(), Problem> {
    let mut before = Before::default();
    let (blocks, rest) = data[start..end].as_chunks::<BLOCK>();
    let mut at = start;
    for block in blocks {
        push_places(places, punctuation(block, u64::MAX, &mut before)?, at)?;
        at += BLOCK;
    }
    let mut last = [0; BLOCK];
    last[..rest.len()].copy_from_slice(rest);
    push_places(places, punctuation(&last, (1 << rest.len()) - 1, &mut before)?, at)?;
    if before.inside == 0 { Ok(()) } else { Err(Problem::Syntax) }
}

/// Put the places of `{`, `}`, `[`, `]`, `:` and `,` outside of the strings, and of the quotes
/// around the strings, in `out_list`. It returns how many there are, -1 when a string has a
/// control character or no end or when a backslash is outside of a string, and -2 when an
/// argument is not the `Bytes` or the `List[Int]` that it has to be.
///
/// # Safety
/// `handle` is a `Bytes` handle or garbage, and `out_list` is a list handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_scan_json_structural(handle: i64, start: i64, end: i64, out_list: i64) -> i64 {
    // SAFETY: both helpers check the handle before they use it.
    let result = unsafe {
        with_bytes(handle, |data| {
            with_list_mut_handle(out_list, |list| {
                if list.type_tag != ListTypeTag::Primitive || !list.uses_value_storage() {
                    return None;
                }
                let start = start.clamp(0, data.len() as i64) as usize;
                let end = end.clamp(start as i64, data.len() as i64) as usize;
                list.values8.clear();
                let done = list.values8.with_vec(|places| scan(data, start, end, places));
                if done.is_err() {
                    list.values8.clear();
                }
                Some(done.map(|()| list.values8.len() as i64))
            })
        })
    };
    match result.flatten().flatten() {
        Some(Ok(count)) => count,
        Some(Err(Problem::Syntax)) => -1,
        Some(Err(Problem::Memory)) => crate::failure::fail_static("json structural scan allocation failed"),
        None => -2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::{pith_bytes_from_slice, pith_bytes_release};
    use crate::collections::list::{
        pith_list_get_value, pith_list_len, pith_list_new_cstr, pith_list_new_default,
        pith_list_push_value, pith_list_release_handle,
    };

    /// The same result from a loop that looks at one byte after the other.
    fn simple_scan(data: &[u8], start: usize, end: usize) -> Option<Vec<i64>> {
        let mut places = Vec::new();
        let mut inside = false;
        let mut escaped = false;
        for (at, &byte) in data.iter().enumerate().take(end).skip(start) {
            match byte {
                0..=0x1f if inside => return None,
                _ if escaped => escaped = false,
                b'\\' if inside => escaped = true,
                b'\\' => return None,
                b'"' => {
                    inside = !inside;
                    places.push(at as i64);
                }
                b'{' | b'}' | b'[' | b']' | b':' | b',' if !inside => places.push(at as i64),
                _ => {}
            }
        }
        (!inside).then_some(places)
    }

    fn check(data: &[u8], start: usize, end: usize) {
        let mut places = Vec::new();
        let found = scan(data, start, end, &mut places).is_ok().then_some(places);
        assert_eq!(found, simple_scan(data, start, end), "{:?} from {start} to {end}", data.escape_ascii().to_string());
    }

    #[test]
    fn the_scan_agrees_with_a_simple_loop() {
        let alphabet = b"{}[]:,\"\"\"\\\\\\ab \xc3\xa9\n\0\x1f";
        let mut state = 20_261_229u32;
        let mut below = |limit: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % limit
        };
        for round in 0..if cfg!(miri) { 100 } else { 60_000 } {
            // most texts have no control characters, so that more of them are valid
            let letters = if round % 8 == 0 { alphabet.len() } else { alphabet.len() - 3 };
            let mut data: Vec<u8> = (0..round % 211).map(|_| alphabet[below(letters)]).collect();
            if round % 3 == 0 {
                // inside of a string everything but quotes and pairs of backslashes is plain
                data.retain(|&byte| byte != b'"');
                data.insert(0, b'"');
                data.push(b'"');
            }
            let start = below(data.len() + 1);
            check(&data, 0, data.len());
            check(&data, start, start + below(data.len() - start + 1));
        }
    }

    #[test]
    fn strings_and_escapes_can_cross_a_block() {
        for before in 0..BLOCK + 2 {
            for backslashes in 0..5 {
                let text = format!("[{}\"{}\", 1]", " ".repeat(before), "\\".repeat(backslashes));
                check(text.as_bytes(), 0, text.len());
                let text = format!("[{}\"{}\"\", 1]", " ".repeat(before), "\\".repeat(backslashes));
                check(text.as_bytes(), 0, text.len());
            }
        }
    }

    #[test]
    fn the_export_checks_its_handles_and_replaces_what_was_in_the_list() {
        unsafe {
            let data = pith_bytes_from_slice(b"{\"a\":[1,2],\"b\":\"x\\\"y\"}");
            let places = pith_list_new_default();
            pith_list_push_value(places, 999);
            let expected = [0, 1, 3, 4, 5, 7, 9, 10, 11, 13, 14, 15, 20, 21];
            assert_eq!(pith_bytes_scan_json_structural(data, -5, 1000, places.ptr as i64), expected.len() as i64);
            for (i, &place) in expected.iter().enumerate() {
                assert_eq!(pith_list_get_value(places, i as i64), place);
            }

            let without_end = pith_bytes_from_slice(b"{\"a");
            assert_eq!(pith_bytes_scan_json_structural(without_end, 0, 3, places.ptr as i64), -1);
            assert_eq!(pith_list_len(places), 0);

            let texts = pith_list_new_cstr();
            assert_eq!(pith_bytes_scan_json_structural(0, 0, 10, places.ptr as i64), -2);
            assert_eq!(pith_bytes_scan_json_structural(data, 0, 10, 0), -2);
            assert_eq!(pith_bytes_scan_json_structural(data, 0, 10, texts.ptr as i64), -2);

            pith_list_release_handle(texts.ptr as i64);
            pith_list_release_handle(places.ptr as i64);
            pith_bytes_release(without_end);
            pith_bytes_release(data);
        }
    }
}
