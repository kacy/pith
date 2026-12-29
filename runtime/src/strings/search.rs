//! The search for a part of a text, and for one of a few bytes, which looks at up to 64 places
//! at once. `std/runtime/search.pith` has the search for several parts, and for letters in
//! either case.
//!
//! LLVM makes the vector instructions out of plain loops, for whatever CPU the runtime is
//! built for. On x86-64 each loop is there twice, and the second one is for AVX2.

use crate::ffi_util::with_cstr_bytes2;

/// With fewer places than this, `memmem` is as fast as a pair, and a set of 8 bytes is as fast
/// as a smaller one.
const FEW_PLACES: usize = 32;

/// How many places can have the pair without the part, before `memmem` does the rest. There
/// can be one more for every 8 places.
const WRONG_PLACES: usize = 64;

/// A byte of `first`, and one of `second` that is `distance` bytes after it. Without `BOTH`
/// the second doesn't matter. The members of a set are the first bytes of a word.
#[derive(Clone, Copy)]
struct Pair<const MEMBERS: usize, const BOTH: bool> {
    first: u64,
    second: u64,
    distance: usize,
}

/// Whether a set has a byte. It looks at every member, since a loop with one way out is what
/// LLVM can make vectors of.
#[inline(always)]
fn contains<const MEMBERS: usize>(set: u64, byte: u8) -> bool {
    let mut found = false;
    for &member in &set.to_le_bytes()[..MEMBERS] {
        found |= member == byte;
    }
    found
}

/// The place of every byte that is 0xff, as bits. The others are 0. There are 8, 16, 32 or 64
/// bytes.
#[inline(always)]
pub(crate) fn bits_of(hits: &[u8]) -> u64 {
    let mut bits = 0;
    #[cfg(target_arch = "x86_64")]
    if hits.len() >= 16 {
        for (i, group) in hits.chunks_exact(16).enumerate() {
            use std::arch::x86_64::{_mm_loadu_si128, _mm_movemask_epi8};
            // SAFETY: a group has 16 bytes, and every x86-64 CPU has these instructions.
            let group = unsafe { _mm_movemask_epi8(_mm_loadu_si128(group.as_ptr().cast())) };
            bits |= u64::from(group as u16) << (i * 16);
        }
        return bits;
    }
    for (i, word) in hits.chunks_exact(8).enumerate() {
        let ones = u64::from_le_bytes(word.try_into().unwrap_or_default()) & 0x0101_0101_0101_0101;
        // the product has the lowest bit of every byte in its highest byte
        bits |= (ones.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (i * 8);
    }
    bits
}

/// Fewer than 8 bytes, and zeros after them. It reads some of them twice, which takes fewer
/// branches than one at a time.
///
/// # Safety
/// There are `count` bytes to read at `start`.
#[inline(always)]
unsafe fn few_bytes(start: *const u8, count: usize) -> [u8; 8] {
    // SAFETY: each read is inside of the `count` bytes.
    let word = unsafe {
        let byte = |at: usize| u64::from(*start.add(at)) << (at * 8);
        let half = |at: usize| u64::from(start.add(at).cast::<u32>().read_unaligned().to_le()) << (at * 8);
        match count {
            4.. => half(0) | half(count - 4),
            1.. => byte(0) | byte(count / 2) | byte(count - 1),
            0 => 0,
        }
    };
    word.to_le_bytes()
}

impl<const MEMBERS: usize, const BOTH: bool> Pair<MEMBERS, BOTH> {
    /// The first of `N` places that has the pair. `there` has the bytes at the distance after
    /// each place.
    #[inline(always)]
    fn find_in_block<const N: usize>(self, here: &[u8; N], there: &[u8; N]) -> Option<usize> {
        let mut hits = [0; N];
        let mut any = 0;
        for i in 0..N {
            let hit = contains::<MEMBERS>(self.first, here[i]) & (!BOTH | contains::<MEMBERS>(self.second, there[i]));
            hits[i] = if hit { 0xff } else { 0 };
            any |= hits[i];
        }
        if any == 0 {
            return None;
        }
        hits.chunks(32).enumerate().find_map(|(i, half)| {
            let bits = bits_of(half);
            (bits != 0).then(|| i * 32 + bits.trailing_zeros() as usize)
        })
    }

    /// The first of `count` places, in blocks of `N`. There are at least that many: the last
    /// block starts early enough to be a whole one.
    ///
    /// # Safety
    /// There are `count` bytes to read at `start`, and at `distance` bytes after it.
    #[inline(always)]
    unsafe fn find_in_blocks<const N: usize>(self, start: *const u8, count: usize) -> Option<usize> {
        let last = count - N;
        let mut at = 0;
        loop {
            // SAFETY: `at + N` is `count` at most.
            let (here, there) = unsafe { (&*start.add(at).cast(), &*start.add(at + self.distance).cast()) };
            if let Some(place) = self.find_in_block::<N>(here, there) {
                return Some(at + place);
            }
            if at == last {
                return None;
            }
            at = last.min(at + N);
        }
    }

    /// The first of `count` places, which are 32 or more.
    ///
    /// # Safety
    /// As for `find_in_blocks`.
    #[inline(always)]
    unsafe fn find_in_many(self, start: *const u8, count: usize) -> Option<usize> {
        // SAFETY: the caller's promise.
        unsafe {
            if count >= 64 {
                self.find_in_blocks::<64>(start, count)
            } else {
                self.find_in_blocks::<32>(start, count)
            }
        }
    }

    /// The first of `count` places, which are fewer than 32.
    ///
    /// # Safety
    /// As for `find_in_blocks`.
    #[inline(always)]
    unsafe fn find_in_few(self, start: *const u8, count: usize) -> Option<usize> {
        // SAFETY: the caller's promise.
        unsafe {
            match count {
                16.. => self.find_in_blocks::<16>(start, count),
                8.. => self.find_in_blocks::<8>(start, count),
                _ => {
                    let there = if BOTH { few_bytes(start.add(self.distance), count) } else { [0; 8] };
                    self.find_in_block(&few_bytes(start, count), &there).filter(|&at| at < count)
                }
            }
        }
    }

    /// The first of `count` places, with the best loop for this CPU.
    ///
    /// # Safety
    /// As for `find_in_blocks`.
    #[inline(always)]
    unsafe fn first_place(self, start: *const u8, count: usize) -> Option<usize> {
        let Pair { first, second, distance } = self;
        // SAFETY: the caller's promise, and the CPU was asked for AVX2.
        unsafe {
            if count < FEW_PLACES {
                return self.find_in_few(start, count);
            }
            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2") {
                return find_with_avx2::<MEMBERS, BOTH>(start, count, distance, first, second);
            }
            find_with_baseline::<MEMBERS, BOTH>(start, count, distance, first, second)
        }
    }
}

/// `find_in_many` for a CPU with AVX2. The pair is not one argument, because it would go
/// through memory then.
///
/// # Safety
/// As for `find_in_blocks`, and the CPU has AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_with_avx2<const MEMBERS: usize, const BOTH: bool>(start: *const u8, count: usize, distance: usize, first: u64, second: u64) -> Option<usize> {
    // SAFETY: the caller's promise.
    unsafe { Pair::<MEMBERS, BOTH> { first, second, distance }.find_in_many(start, count) }
}

/// `find_in_many` for any CPU.
///
/// # Safety
/// As for `find_in_blocks`.
#[inline(never)]
unsafe fn find_with_baseline<const MEMBERS: usize, const BOTH: bool>(start: *const u8, count: usize, distance: usize, first: u64, second: u64) -> Option<usize> {
    // SAFETY: the caller's promise.
    unsafe { Pair::<MEMBERS, BOTH> { first, second, distance }.find_in_many(start, count) }
}

/// The first place at `start` or after it where a text has a part. An empty part is at `start`.
#[inline(always)]
pub(crate) fn find_from(text: &[u8], part: &[u8], start: usize) -> Option<usize> {
    find(text.get(start..)?, part).map(|at| start + at)
}

#[inline(always)]
fn find(text: &[u8], part: &[u8]) -> Option<usize> {
    let last = match part {
        [] => return Some(0),
        [byte] => {
            // SAFETY: `memchr` reads the text, and no more.
            let found = unsafe { libc::memchr(text.as_ptr().cast(), i32::from(*byte), text.len()) };
            return place_of(found, text);
        }
        _ => part.len() - 1,
    };
    if last >= text.len() {
        return None;
    }
    let places = text.len() - last;
    // a last byte that is the same as the first says little in a row of that byte
    let distance = if last > 1 && part[last] == part[0] { last - 1 } else { last };
    let pair = Pair::<1, true> { first: u64::from(part[0]), second: u64::from(part[distance]), distance };
    let mut at = 0;
    let mut wrong_places = 0;
    while places - at >= FEW_PLACES && wrong_places < WRONG_PLACES + at / 8 {
        // SAFETY: the text has `last` bytes after the last of its places.
        at += unsafe { pair.first_place(text.as_ptr().add(at), places - at) }?;
        if text[at..].starts_with(part) {
            return Some(at);
        }
        at += 1;
        wrong_places += 1;
    }
    let rest = &text[at..];
    // SAFETY: `memmem` reads the rest and the part, and no more.
    let found = unsafe { libc::memmem(rest.as_ptr().cast(), rest.len(), part.as_ptr().cast(), part.len()) };
    place_of(found, text)
}

/// The place of what a C function found in a text, or none for null.
fn place_of(found: *mut libc::c_void, text: &[u8]) -> Option<usize> {
    (!found.is_null()).then(|| found as usize - text.as_ptr() as usize)
}

/// The first place at `start` or after it where a text has one of `members`.
#[inline(always)]
pub(crate) fn find_any_from(text: &[u8], members: &[u8], start: usize) -> Option<usize> {
    let rest = text.get(start..)?;
    let is_long = rest.len() >= FEW_PLACES;
    let place = match members.len() {
        0 => None,
        1 => find(rest, members),
        2 if is_long => find_member::<2>(members, rest),
        2..=4 => find_member::<4>(members, rest),
        5..=8 => find_member::<8>(members, rest),
        _ => {
            let mut is_member = [false; 256];
            members.iter().for_each(|&member| is_member[usize::from(member)] = true);
            rest.iter().position(|&byte| is_member[usize::from(byte)])
        }
    };
    place.map(|at| start + at)
}

/// The first place where a text has one of 2 to 8 members.
#[inline(always)]
fn find_member<const MEMBERS: usize>(members: &[u8], text: &[u8]) -> Option<usize> {
    let pair = Pair::<MEMBERS, false> { first: set_of(members), second: 0, distance: 0 };
    // SAFETY: the whole text can be read, and there is no second byte.
    unsafe { pair.first_place(text.as_ptr(), text.len()) }
}

/// A word with 2 to 8 members. It has the bytes at both ends, which are the same ones for a
/// few members: then the first 2 or 4 bytes of the word have all of them.
#[inline(always)]
fn set_of(members: &[u8]) -> u64 {
    if let (Some(&head), Some(&tail)) = (members.first_chunk(), members.last_chunk()) {
        return u64::from(u32::from_le_bytes(head)) | u64::from(u32::from_le_bytes(tail)) << 32;
    }
    let last = u64::from(members[members.len() - 1]);
    u64::from(members[0]) | u64::from(members[1]) << 8 | (last | last << 8) * 0x0001_0001_0001_0000
}

/// A place for Pith, which has -1 for none.
fn place_or_minus_one(place: Option<usize>) -> i64 {
    place.map_or(-1, |at| at as i64)
}

/// The first place at `start` or after it where a text has a part, or -1. An empty part is at
/// `start`.
///
/// # Safety
/// `text` and `part` are null or strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_from(text: *const i8, part: *const i8, start: i64) -> i64 {
    // SAFETY: the caller's promise.
    let place = unsafe { with_cstr_bytes2(text, part, |text, part| find_from(text, part, start.max(0) as usize)) };
    place_or_minus_one(place.flatten())
}

/// The first place at `start` or after it where a text has a byte of `members`, or -1.
///
/// # Safety
/// `text` and `members` are null or strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_any_from(text: *const i8, members: *const i8, start: i64) -> i64 {
    // SAFETY: the caller's promise.
    let place = unsafe { with_cstr_bytes2(text, members, |text, members| find_any_from(text, members, start.max(0) as usize)) };
    place_or_minus_one(place.flatten())
}

/// The first of `count` places from `start` on that has a byte of `first`, and a byte of
/// `second` at `distance` bytes after it, or -1. A set is the 8 bytes of a word. It is faster
/// with 1, 2 or 4 bytes that repeat until the word is full.
///
/// # Safety
/// There are `count` bytes to read at `start`, and at `distance` bytes after it.
#[no_mangle]
pub unsafe extern "C" fn pith_find_pair(start: *const u8, count: i64, distance: i64, first: u64, second: u64) -> i64 {
    let (count, distance) = (count as usize, distance as usize);
    let repeats_after = |bytes: u32| [first, second].iter().all(|set| set.rotate_right(bytes * 8) == *set);
    // SAFETY: the caller's promise.
    let place = unsafe {
        if count < FEW_PLACES {
            Pair::<8, true> { first, second, distance }.first_place(start, count)
        } else if repeats_after(1) {
            Pair::<1, true> { first, second, distance }.first_place(start, count)
        } else if repeats_after(2) {
            Pair::<2, true> { first, second, distance }.first_place(start, count)
        } else if repeats_after(4) {
            Pair::<4, true> { first, second, distance }.first_place(start, count)
        } else {
            Pair::<8, true> { first, second, distance }.first_place(start, count)
        }
    };
    place_or_minus_one(place)
}

// A compiler from before `std/runtime/text.pith` had these methods calls the functions below.

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of(a: *const i8, b: *const i8) -> i64 {
    unsafe { pith_cstring_index_of_from(a, b, 0) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_contains(a: *const i8, b: *const i8) -> i64 {
    unsafe { i64::from(pith_cstring_index_of_from(a, b, 0) >= 0) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_any(a: *const i8, b: *const i8) -> i64 {
    unsafe { pith_cstring_index_of_any_from(a, b, 0) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_starts_with(s: *const i8, prefix: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    let res = unsafe { with_cstr_bytes2(s, prefix, |bytes, p| bytes.starts_with(p)) }.unwrap_or(false);
    i64::from(res)
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_ends_with(s: *const i8, suffix: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    let res = unsafe { with_cstr_bytes2(s, suffix, |bytes, suf| bytes.ends_with(suf)) }.unwrap_or(false);
    i64::from(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Texts of a few different bytes, so that every kind of place comes up often.
    struct Texts(u32);

    impl Texts {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (self.0 >> 16) as usize % limit
        }

        fn text(&mut self, count: usize, kinds: usize) -> Vec<u8> {
            (0..count).map(|_| self.below(kinds) as u8 ^ 0x80).collect()
        }
    }

    #[test]
    fn every_block_size_and_set_size_agrees_with_a_simple_loop() {
        let mut texts = Texts(1);
        let mut found = 0;
        for round in 0..30_000 {
            let kinds = [3, 40, 256][round % 3];
            let (distance, count, size) = (texts.below(20), texts.below(200), 2 + texts.below(7));
            let text = texts.text(count + distance, kinds);
            let (mut first, mut second) = (texts.text(size, kinds), texts.text(size, kinds));
            if texts.below(4) == 0 {
                first = vec![first[0]; 2];
                second = vec![second[0]; 2];
            }
            let expected = (0..count).find(|&at| first.contains(&text[at]) && second.contains(&text[at + distance]));
            let (one, other) = (set_of(&first), set_of(&second));
            // SAFETY: the text has `distance` bytes after the last place.
            unsafe {
                assert_eq!(pith_find_pair(text.as_ptr(), count as i64, distance as i64, one, other), place_or_minus_one(expected), "{text:?} {first:?} {second:?} {distance}");
                if count >= FEW_PLACES {
                    assert_eq!(find_with_baseline::<8, true>(text.as_ptr(), count, distance, one, other), expected);
                }
            }
            found += usize::from(expected.is_some());
        }
        assert!((5_000..25_000).contains(&found), "{found} of the texts have the pair");
    }

    #[test]
    fn a_part_and_a_set_agree_with_a_simple_loop() {
        let mut texts = Texts(2);
        let mut found = 0;
        for round in 0..60_000 {
            let kinds = [2, 5, 256][round % 3];
            let (count, size, start) = (texts.below(300), texts.below(12), texts.below(100));
            let text = texts.text(count, kinds);
            let part = if texts.below(2) == 0 || count < 100 { texts.text(size, kinds) } else { text[count - size..].to_vec() };
            let expected = (start..=count).find(|&at| text[at..].starts_with(&part));
            let expected_any = (start..count).find(|&at| part.contains(&text[at]));
            assert_eq!(find_from(&text, &part, start), expected, "{text:?} {part:?} {start}");
            assert_eq!(find_any_from(&text, &part, start), expected_any, "{text:?} {part:?} {start}");
            found += usize::from(expected.is_some());
        }
        assert!((10_000..50_000).contains(&found), "{found} of the texts have the part");
    }

    #[test]
    fn a_part_that_almost_matches_everywhere_is_found() {
        // more wrong places than the pair allows, so `memmem` does the rest
        let mut text = b"aabaaaab".repeat(400);
        text.extend_from_slice(b"aabbaaab");
        assert_eq!(find(&text, b"aabbaaab"), Some(3200));
        assert_eq!(find(&text, b"aabbbaab"), None);
        assert_eq!(find(&[b'a'; 5000], b"aaaab"), None);
        assert_eq!(find(&[0; 100], &[0; 100]), Some(0));
    }

    #[test]
    fn a_null_string_has_nothing_and_a_negative_start_is_0() {
        let text = c"0123456789abcdef_ERROR".as_ptr();
        // SAFETY: each pointer is null or a string.
        unsafe {
            assert_eq!(pith_cstring_index_of_from(text, c"ERROR".as_ptr(), -10), 17);
            assert_eq!(pith_cstring_index_of_from(text, c"ERROR".as_ptr(), 9999), -1);
            assert_eq!(pith_cstring_index_of_from(std::ptr::null(), c"a".as_ptr(), 0), -1);
            assert_eq!(pith_cstring_index_of_any_from(text, c"_E".as_ptr(), -10), 16);
            assert_eq!(pith_cstring_index_of_any_from(std::ptr::null(), c"a".as_ptr(), 0), -1);
        }
    }
}
