//! The search for one of a few bytes, and for one or more parts of a text, which looks at up
//! to 64 places at once.
//!
//! LLVM makes most of the vector instructions out of plain loops, for whatever CPU the runtime
//! is built for. On x86-64 each loop is there twice, and the second one is for AVX2.

use std::borrow::Cow;

use crate::bytes::{bytes_if_live, with_bytes3};
use crate::collections::list::{with_list_ref_handle, ListTypeTag};
use crate::ffi_util::{with_cstr_bytes, with_cstr_bytes2};

/// How many parts one loop looks for. More parts take turns, some places at a time.
const PARTS_AT_ONCE: usize = 32;

/// From this many places on, the loop for AVX2 is worth a call.
const MANY_PLACES: usize = 32;

/// How many places a search for 3 or 4 parts looks at before it makes tables.
const NEAR: usize = 2048;

/// How much work can go into places that only look like a part, before `find_slowly` does the
/// rest. A piece of work is a place, or 32 bytes of a longer comparison. There can be one more for
/// every 8 places, and for every 8 bytes of the parts, which `find_slowly` has to go over.
const WRONG_PLACES: usize = 256;

/// How far from the end of a part its second byte can be. Each search looks for that byte.
const NEAR_THE_END: usize = 64;

/// What a loop looks for.
trait Wanted {
    /// 0 for each of `N` places that can't be the right one, and something else for the others.
    /// `bytes_at` has the bytes that are at a distance after the places.
    fn hits<const N: usize>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N];

    /// Whether a place with a hit is the right one. `work` gets what a long comparison takes.
    fn is_at(&self, text: &[u8], place: usize, work: &mut usize) -> bool;
}

/// Bytes, any of which is wanted.
struct Members<const MEMBERS: usize>([u8; MEMBERS]);

impl<const MEMBERS: usize> Members<MEMBERS> {
    /// The first half are from the start of the slice and the others from its end, which gives some
    /// of them twice where it has fewer than `MEMBERS`. It has at least half as many.
    #[inline(always)]
    fn of(members: &[u8]) -> Self {
        Members(std::array::from_fn(|i| if i < MEMBERS / 2 { members[i] } else { members[members.len() + i - MEMBERS] }))
    }
}

impl<const MEMBERS: usize> Wanted for Members<MEMBERS> {
    #[inline(always)]
    fn hits<const N: usize>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        let here = bytes_at(0);
        let mut hits = [0; N];
        for i in 0..N {
            for member in self.0 {
                hits[i] |= if here[i] == member { 0xff } else { 0 };
            }
        }
        hits
    }

    #[inline(always)]
    fn is_at(&self, _text: &[u8], _place: usize, _work: &mut usize) -> bool {
        true
    }
}

/// 1 to `PARTS` parts, and two bytes of each: the first one, and one that is a distance after
/// it. A letter that can have either case is in lower case, and its `cases` is the bit that makes
/// a letter lower case.
struct Parts<'a, const PARTS: usize, const ANY_CASE: bool> {
    parts: &'a [&'a [u8]],
    first: [u8; PARTS],
    second: [u8; PARTS],
    first_cases: [u8; PARTS],
    second_cases: [u8; PARTS],
    distances: [usize; PARTS],
}

impl<'a, const PARTS: usize, const ANY_CASE: bool> Parts<'a, PARTS, ANY_CASE> {
    #[inline(always)]
    fn of(parts: &'a [&'a [u8]]) -> Self {
        let case_of = |byte: u8| if ANY_CASE && byte.is_ascii_alphabetic() { 0x20 } else { 0 };
        let mut all = Parts { parts, first: [0; PARTS], second: [0; PARTS], first_cases: [0; PARTS], second_cases: [0; PARTS], distances: [0; PARTS] };
        for i in 0..PARTS {
            // the last part stands in for the ones that are missing
            let part = parts[i.min(parts.len() - 1)];
            let first = part[0] | case_of(part[0]);
            // equal bytes say little in a row of that byte
            let is_like_first = |at: usize| part[at] | case_of(part[at]) == first;
            let last = part.len() - 1;
            let mut distance = last;
            while distance > last.saturating_sub(NEAR_THE_END) && is_like_first(distance) {
                distance -= 1;
            }
            if is_like_first(distance) {
                distance = last;
            }
            all.first[i] = first;
            all.first_cases[i] = case_of(part[0]);
            all.second[i] = part[distance] | case_of(part[distance]);
            all.second_cases[i] = case_of(part[distance]);
            all.distances[i] = distance;
        }
        all
    }
}

impl<const PARTS: usize, const ANY_CASE: bool> Wanted for Parts<'_, PARTS, ANY_CASE> {
    #[inline(always)]
    fn hits<const N: usize>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        let here = bytes_at(0);
        let mut hits = [0; N];
        for i in 0..PARTS {
            let there = bytes_at(self.distances[i]);
            let (one, two) = if ANY_CASE { (self.first_cases[i], self.second_cases[i]) } else { (0, 0) };
            for at in 0..N {
                hits[at] |= if (here[at] | one == self.first[i]) & (there[at] | two == self.second[i]) { 0xff } else { 0 };
            }
        }
        hits
    }

    #[inline(always)]
    fn is_at(&self, text: &[u8], place: usize, work: &mut usize) -> bool {
        let rest = &text[place..];
        // a loop, since a closure here is a call for LLVM
        for (i, part) in self.parts.iter().enumerate() {
            let cases = if ANY_CASE { self.first_cases[i] } else { 0 };
            if (PARTS == 1 || rest[0] | cases == self.first[i]) && part.len() <= rest.len() && is_same::<ANY_CASE>(&rest[..part.len()], part, work) {
                return true;
            }
        }
        false
    }
}

/// Two tables with a bit for each of up to 8 bytes or parts: one for the low half of a byte, and
/// one for the high half. A bit that both have for a byte is the bit of that very byte.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Default)]
struct Tables {
    low: [u8; 16],
    high: [u8; 16],
}

#[cfg(target_arch = "x86_64")]
impl Tables {
    #[inline(always)]
    fn add(&mut self, byte: u8, bit: usize) {
        // one that goes over all of a table is one instruction, and doesn't wait for the last one
        for half in 0..16 {
            self.low[half] |= if half == usize::from(byte % 16) { 1 << (bit % 8) } else { 0 };
            self.high[half] |= if half == usize::from(byte / 16) { 1 << (bit % 8) } else { 0 };
        }
    }

    #[inline(always)]
    fn bits_of(&self, byte: u8) -> u8 {
        self.low[usize::from(byte % 16)] & self.high[usize::from(byte / 16)]
    }

    /// `bits_of` for each of `N` bytes, of which there are 32 or 64.
    ///
    /// # Safety
    /// The CPU has AVX2.
    #[inline(always)]
    unsafe fn bits<const N: usize>(&self, bytes: [u8; N]) -> [u8; N] {
        use std::arch::x86_64::{__m256i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256, _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256, _mm_loadu_si128};
        let mut bits = [0; N];
        // SAFETY: each load and store is inside of an array, and the CPU has AVX2.
        unsafe {
            let low = _mm256_broadcastsi128_si256(_mm_loadu_si128(self.low.as_ptr().cast()));
            let high = _mm256_broadcastsi128_si256(_mm_loadu_si128(self.high.as_ptr().cast()));
            let half = _mm256_set1_epi8(15);
            for (bytes, bits) in bytes.chunks_exact(32).zip(bits.chunks_exact_mut(32)) {
                let bytes = _mm256_loadu_si256(bytes.as_ptr().cast::<__m256i>());
                let of_low = _mm256_shuffle_epi8(low, _mm256_and_si256(bytes, half));
                let of_high = _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi16::<4>(bytes), half));
                _mm256_storeu_si256(bits.as_mut_ptr().cast(), _mm256_and_si256(of_low, of_high));
            }
        }
        bits
    }
}

/// 5 to 8 bytes, any of which is wanted, for a CPU with AVX2.
#[cfg(target_arch = "x86_64")]
struct ManyMembers(Tables);

#[cfg(target_arch = "x86_64")]
impl Wanted for ManyMembers {
    #[inline(always)]
    fn hits<const N: usize>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        // SAFETY: only `find_members_with_tables` makes one of these.
        unsafe { self.0.bits(bytes_at(0)) }
    }

    #[inline(always)]
    fn is_at(&self, _text: &[u8], _place: usize, _work: &mut usize) -> bool {
        true
    }
}

/// 3 to `PARTS_AT_ONCE` parts, for a CPU with AVX2. All of them have their second byte at one
/// distance. Every eighth part has the same bit in the tables.
#[cfg(target_arch = "x86_64")]
struct ManyParts<'a, const ANY_CASE: bool> {
    parts: &'a [&'a [u8]],
    first: Tables,
    second: Tables,
    distance: usize,
}

#[cfg(target_arch = "x86_64")]
impl<const ANY_CASE: bool> Wanted for ManyParts<'_, ANY_CASE> {
    #[inline(always)]
    fn hits<const N: usize>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        // SAFETY: only `find_parts_with_tables` makes one of these.
        let (here, there) = unsafe { (self.first.bits(bytes_at(0)), self.second.bits(bytes_at(self.distance))) };
        std::array::from_fn(|i| here[i] & there[i])
    }

    #[inline(always)]
    fn is_at(&self, text: &[u8], place: usize, work: &mut usize) -> bool {
        let rest = &text[place..];
        let mut bits = self.first.bits_of(rest[0]) & self.second.bits_of(rest[self.distance]);
        while bits != 0 {
            let mut i = bits.trailing_zeros() as usize;
            while let Some(&part) = self.parts.get(i) {
                let last = part.len() - 1;
                // most of the wrong places differ in the last byte. for the others, `memcmp` does
                // not have to guess the size, which differs between the parts
                if last < rest.len() && is_same_byte::<ANY_CASE>(rest[last], part[last]) {
                    let there = &rest[..=last];
                    let is_right = if ANY_CASE || last >= 128 { is_same::<ANY_CASE>(there, part, work) } else { there == part };
                    if is_right {
                        return true;
                    }
                }
                i += 8;
            }
            bits &= bits - 1;
        }
        false
    }
}

/// Whether two slices of one size are the same. A few bytes don't need a call. The bytes at both
/// ends are compared at once, since a place that is wrong can be so at either end.
#[inline(always)]
fn is_same<const ANY_CASE: bool>(one: &[u8], other: &[u8], work: &mut usize) -> bool {
    let is_same_word = |one: u64, other: u64| if ANY_CASE { in_lower_case(one) == in_lower_case(other) } else { one == other };
    if let (Some(a), Some(b), Some(c), Some(d)) = (one.first_chunk(), other.first_chunk(), one.last_chunk(), other.last_chunk()) {
        let ends_are_same = is_same_word(u64::from_le_bytes(*a), u64::from_le_bytes(*b)) & is_same_word(u64::from_le_bytes(*c), u64::from_le_bytes(*d));
        if !ends_are_same || one.len() <= 16 {
            return ends_are_same;
        }
        let difference = work_to_differ::<ANY_CASE>(one, other);
        *work += difference;
        return difference == 0;
    }
    if let (Some(a), Some(b), Some(c), Some(d)) = (one.first_chunk(), other.first_chunk(), one.last_chunk(), other.last_chunk()) {
        let word = |bytes: [u8; 4]| u64::from(u32::from_le_bytes(bytes));
        return is_same_word(word(*a), word(*b)) & is_same_word(word(*c), word(*d));
    }
    one.iter().zip(other).all(|(&one, &other)| is_same_byte::<ANY_CASE>(one, other))
}

/// 0 if two slices of one size are the same, or else the work it took to find out. The pieces get
/// larger, so that this is at most a few times the work for the bytes before the difference. Most
/// places don't get here, and the loops that search are only fast while they are small.
#[cold]
#[inline(never)]
fn work_to_differ<const ANY_CASE: bool>(one: &[u8], other: &[u8]) -> usize {
    let (mut at, mut end) = (0, 128);
    while at < one.len() {
        end = end.min(one.len());
        let is_same = if ANY_CASE { one[at..end].eq_ignore_ascii_case(&other[at..end]) } else { one[at..end] == other[at..end] };
        if !is_same {
            return 1 + end / 32;
        }
        (at, end) = (end, end * 4);
    }
    0
}

/// Whether two bytes are the same.
#[inline(always)]
fn is_same_byte<const ANY_CASE: bool>(one: u8, other: u8) -> bool {
    if ANY_CASE { one.eq_ignore_ascii_case(&other) } else { one == other }
}

/// Eight bytes with the letters from A to Z in lower case.
#[inline(always)]
fn in_lower_case(word: u64) -> u64 {
    const EACH: u64 = 0x0101_0101_0101_0101;
    let low_bits = word & (EACH * 0x7f);
    // the top bit of a byte says that its low bits are at least `A`, or more than `Z`
    let (from_a, after_z) = (low_bits + EACH * (0x80 - b'A' as u64), low_bits + EACH * (0x7f - b'Z' as u64));
    word | ((from_a & !after_z & !word) & (EACH * 0x80)) >> 2
}

/// The first 8 and the last 8 of fewer than 16 bytes. If there are fewer than 8, each half has all
/// of them, and zeros after them. It reads some of the bytes twice, which takes fewer branches than
/// one at a time.
///
/// # Safety
/// There are `count` bytes to read at `start`.
#[inline(always)]
unsafe fn few_bytes(start: *const u8, count: usize) -> [u8; 16] {
    // SAFETY: each read is inside of the `count` bytes.
    let (low, high) = unsafe {
        let byte = |at: usize| u64::from(*start.add(at)) << (at * 8);
        let half = |at: usize| u64::from(start.add(at).cast::<u32>().read_unaligned().to_le()) << (at * 8);
        let word = |at: usize| start.add(at).cast::<u64>().read_unaligned().to_le();
        let twice = |bytes: u64| (bytes, bytes);
        match count {
            8.. => (word(0), word(count - 8)),
            4.. => twice(half(0) | half(count - 4)),
            1.. => twice(byte(0) | byte(count / 2) | byte(count - 1)),
            0 => (0, 0),
        }
    };
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let mut block = [0; 16];
        // SAFETY: every x86-64 has the instructions, and the block has room for 16 bytes. with one
        // store for each half, the load of a vector would have to wait for both of them.
        unsafe { _mm_storeu_si128(block.as_mut_ptr().cast(), _mm_set_epi64x(high as i64, low as i64)) };
        block
    }
    #[cfg(not(target_arch = "x86_64"))]
    (u128::from(high) << 64 | u128::from(low)).to_le_bytes()
}

/// What a search found.
enum Found {
    At(usize),
    Nowhere,
    /// There were too many wrong places. The last of them is this one.
    TooMany(usize),
}

/// A bit for each of 16, 32 or 64 bytes that isn't 0. On a CPU other than x86-64, such a byte has
/// to be odd. `AVX2` is only for code that a CPU with AVX2 runs.
#[inline(always)]
pub(crate) fn mask_of<const N: usize, const AVX2: bool>(hits: [u8; N]) -> u64 {
    let mut mask = 0;
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: each load has 16 or 32 bytes to read. every x86-64 has the first instructions,
        // and the others are for AVX2.
        unsafe {
            if AVX2 && N >= 32 {
                for some in hits.chunks_exact(32).rev() {
                    let zeros = _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_loadu_si256(some.as_ptr().cast()), _mm256_setzero_si256()));
                    mask = mask << 32 | u64::from(!zeros as u32);
                }
            } else {
                for some in hits.chunks_exact(16).rev() {
                    let zeros = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_loadu_si128(some.as_ptr().cast()), _mm_setzero_si128()));
                    mask = mask << 16 | u64::from(!zeros as u16);
                }
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    for (i, word) in hits.chunks_exact(8).enumerate() {
        let word = u64::from_le_bytes(word.try_into().unwrap_or_default()) & 0x0101_0101_0101_0101;
        mask |= (word.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (i * 8);
    }
    mask
}

/// Looks at the places from `start` to `places` in a text for what is wanted, and counts the work
/// for the wrong ones. `start` is less than `places`, or both are 0. The text has a byte at each
/// distance after each place that `wanted` asks for.
struct Scan<'a, W> {
    wanted: W,
    text: &'a [u8],
    /// how many bytes the parts have, about
    size: usize,
    start: usize,
    places: usize,
}

impl<W: Wanted> Scan<'_, W> {
    /// The first right place among those of a mask, whose first bit is for `base`.
    #[inline(always)]
    fn first_of(&self, mut mask: u64, base: usize, wrong: &mut usize) -> Option<Found> {
        while mask != 0 {
            let place = base + mask.trailing_zeros() as usize;
            if self.wanted.is_at(self.text, place, wrong) {
                return Some(Found::At(place));
            }
            *wrong += 1;
            if *wrong > WRONG_PLACES + (self.size + place - self.start) / 8 {
                return Some(Found::TooMany(place));
            }
            mask &= mask - 1;
        }
        None
    }

    /// The first right place, in blocks of `N`. The last block ends at the last place.
    ///
    /// # Safety
    /// `places` is what the struct says, and at least `N`. The CPU has AVX2 if `AVX2` is true.
    #[inline(always)]
    unsafe fn in_blocks<const N: usize, const AVX2: bool>(&self) -> Found {
        let last = self.places - N;
        let (mut at, mut wrong) = (self.start, 0);
        loop {
            let base = at.min(last);
            // SAFETY: the block ends at `places` or before it, and the text has the bytes that are
            // at a distance after those places.
            let hits = self.wanted.hits(|distance| unsafe { *self.text.as_ptr().add(base + distance).cast::<[u8; N]>() });
            if N <= 32 || hits.iter().fold(0, |any, hit| any | hit) != 0 {
                if let Some(found) = self.first_of(mask_of::<N, AVX2>(hits) & u64::MAX << (at - base), base, &mut wrong) {
                    return found;
                }
            }
            if at >= last {
                return Found::Nowhere;
            }
            at += N;
        }
    }

    /// The first right place of fewer than 64, in one block of `N` at each end of them. A loop would
    /// take a branch that depends on their number, which a CPU can't guess if the texts differ.
    ///
    /// # Safety
    /// `places` is what the struct says, and it is at least `N`. No more than twice `N` of them are
    /// at `start` or after it. The CPU has AVX2 if `AVX2` is true.
    #[inline(always)]
    unsafe fn in_two_blocks<const N: usize, const AVX2: bool>(&self) -> Found {
        let last = self.places - N;
        let base = self.start.min(last);
        // SAFETY: both blocks end at `places` or before it, and the text has the bytes that are at a
        // distance after those places.
        let mask_at = |at: usize| mask_of::<N, AVX2>(self.wanted.hits(|distance| unsafe { *self.text.as_ptr().add(at + distance).cast::<[u8; N]>() }));
        let mask = (mask_at(base) | mask_at(last) << (last - base)) & u64::MAX << (self.start - base);
        self.first_of(mask, base, &mut 0).unwrap_or(Found::Nowhere)
    }

    /// The first right place, in blocks of a size that fits the number of places.
    ///
    /// # Safety
    /// `places` is what the struct says. The CPU has AVX2 if `AVX2` is true.
    #[inline(always)]
    unsafe fn run<const AVX2: bool>(&self) -> Found {
        // SAFETY: the caller's promise, and there are at least as many places as a block has.
        unsafe {
            if self.places - self.start >= 64 {
                self.in_blocks::<64, AVX2>()
            } else if self.places >= 32 {
                self.in_two_blocks::<32, AVX2>()
            } else if self.places >= 16 {
                self.in_two_blocks::<16, AVX2>()
            } else {
                let hits = self.wanted.hits(|distance| few_bytes(self.text.as_ptr().add(distance), self.places));
                let mask = mask_of::<16, AVX2>(hits);
                let mask = (mask & 0xff | mask >> 8 << self.places.saturating_sub(8)) & ((1 << self.places) - 1);
                self.first_of(mask & u64::MAX << self.start, 0, &mut 0).unwrap_or(Found::Nowhere)
            }
        }
    }
}

/// The first place from `start` to `end` where a text has one of the parts, of which there are
/// 1 to `PARTS`. `end` is inside of the text or at its end.
#[inline(always)]
fn find_parts<const PARTS: usize, const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if end - start >= MANY_PLACES && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        return unsafe { find_parts_with_avx2::<PARTS, ANY_CASE>(text, parts, start, end) };
    }
    find_parts_with_baseline::<PARTS, ANY_CASE>(text, parts, start, end)
}

/// `find_parts` for any CPU.
#[inline(never)]
fn find_parts_with_baseline<const PARTS: usize, const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    find_parts_here::<PARTS, ANY_CASE, false>(text, parts, start, end)
}

/// `find_parts` for a CPU with AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_parts_with_avx2<const PARTS: usize, const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    find_parts_here::<PARTS, ANY_CASE, true>(text, parts, start, end)
}

/// `find_parts`, with instructions for AVX2 if `AVX2` is true.
#[inline(always)]
fn find_parts_here<const PARTS: usize, const ANY_CASE: bool, const AVX2: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    let wanted = Parts::<PARTS, ANY_CASE>::of(parts);
    let reach = wanted.distances.iter().fold(0, |reach, &distance| reach.max(distance));
    let places = end.min(text.len().saturating_sub(reach));
    if start < places {
        let scan = Scan { wanted, text, size: reach, start, places };
        // SAFETY: the text goes on for `reach` bytes after the last place, and each caller with
        // `AVX2` runs on such a CPU.
        match unsafe { scan.run::<AVX2>() } {
            Found::At(place) => return Some(place),
            Found::TooMany(place) => return find_slowly::<ANY_CASE>(text, parts, place + 1, end),
            Found::Nowhere => {}
        }
    }
    if PARTS == 1 || places == end {
        return None;
    }
    // a part that is shorter than the reach of another one can be at the end of the text
    let start = start.max(places);
    parts.iter().filter(|part| part.len() + start <= text.len()).filter_map(|&part| find_alone::<ANY_CASE>(text, part, start, end)).min()
}

/// `find_parts` for one part.
#[inline(never)]
fn find_alone<const ANY_CASE: bool>(text: &[u8], part: &[u8], start: usize, end: usize) -> Option<usize> {
    find_parts::<1, ANY_CASE>(text, &[part], start, end)
}

/// `find_parts` for 3 to `PARTS_AT_ONCE` parts and at least `MANY_PLACES` places, for a CPU with
/// AVX2. One of the parts is short enough to be at each of the first `MANY_PLACES`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_parts_with_tables<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    let add = |tables: &mut Tables, byte: u8, i: usize| {
        tables.add(byte, i);
        if ANY_CASE && byte.is_ascii_alphabetic() {
            tables.add(byte ^ 0x20, i);
        }
    };
    let (mut first, mut second) = (Tables::default(), Tables::default());
    let (mut shortest, mut size) = (usize::MAX, 0);
    for (i, part) in parts.iter().enumerate() {
        add(&mut first, part[0], i);
        shortest = shortest.min(part.len());
        size += part.len();
    }
    // equal bytes say little in a row of that byte
    let differs_at = |&at: &usize| parts.iter().all(|part| !part[at].eq_ignore_ascii_case(&part[0]));
    let distance = (1..shortest).rev().take(NEAR_THE_END).find(differs_at).unwrap_or(shortest - 1);
    for (i, part) in parts.iter().enumerate() {
        add(&mut second, part[distance], i);
    }
    let wanted = ManyParts::<ANY_CASE> { parts, first, second, distance };
    let places = end.min(text.len() - distance);
    // small blocks are faster where a part is near, and larger ones where none is
    let mut scan = Scan { wanted, text, size, start, places: places.min(start + 128) };
    // SAFETY: the distance is less than the size of any part, so that there are 32 places, and the
    // text goes on for that distance after the last one.
    let mut found = unsafe { scan.in_blocks::<32, true>() };
    if scan.places < places && matches!(found, Found::Nowhere) {
        (scan.start, scan.places) = (scan.places, places);
        // SAFETY: as before, and there are more than 128 places.
        found = unsafe { scan.in_blocks::<64, true>() };
    }
    match found {
        Found::At(place) => Some(place),
        Found::TooMany(place) => find_slowly::<ANY_CASE>(text, parts, place + 1, end),
        Found::Nowhere => None,
    }
}

/// `find_parts` for a text that looks like the parts almost everywhere. `memmem` takes linear
/// time for each window of the text. The first window has a few times the size of a part, so that
/// a part that is near is found without a look at much of the text.
#[cold]
#[inline(never)]
fn find_slowly<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    let in_one_case = |bytes| if ANY_CASE { Cow::Owned(<[u8]>::to_ascii_lowercase(bytes)) } else { Cow::Borrowed(bytes) };
    let parts: Vec<Cow<[u8]>> = parts.iter().map(|&part| in_one_case(part)).collect();
    let longest = parts.iter().fold(0, |longest, part| longest.max(part.len()));
    let (mut at, mut size) = (start, longest * 4);
    while at < end {
        let window = in_one_case(&text[at..text.len().min(at + size + longest)]);
        let place = at + parts.iter().filter_map(|part| find_with_memmem(&window, part)).min().unwrap_or(size);
        if place < end.min(at + size) {
            return Some(place);
        }
        at += size;
        size = size.max(4096);
    }
    None
}

fn find_with_memmem(text: &[u8], part: &[u8]) -> Option<usize> {
    // SAFETY: `memmem` reads the text and the part, and no more.
    let found = unsafe { libc::memmem(text.as_ptr().cast(), text.len(), part.as_ptr().cast(), part.len()) };
    place_of(found, text)
}

/// The place of what a C function found in a text, or none for null.
#[inline(always)]
fn place_of(found: *mut libc::c_void, text: &[u8]) -> Option<usize> {
    (!found.is_null()).then(|| found as usize - text.as_ptr() as usize)
}

/// The first place where a text has a byte.
#[inline(always)]
fn find_byte(text: &[u8], byte: u8) -> Option<usize> {
    // SAFETY: `memchr` reads the text, and no more.
    let found = unsafe { libc::memchr(text.as_ptr().cast(), i32::from(byte), text.len()) };
    place_of(found, text)
}

/// The first place at `start` or after it where a text has a part. An empty part is at `start`.
#[inline(always)]
pub(crate) fn find_from(text: &[u8], part: &[u8], start: usize) -> Option<usize> {
    match part {
        _ if start > text.len() => None,
        [] => Some(start),
        [byte] => find_byte(&text[start..], *byte).map(|at| start + at),
        _ if part.len() > text.len() - start => None,
        _ => find_parts::<1, false>(text, &[part], start, text.len()),
    }
}

/// The first place from `start` to `end` where a text has one of up to `PARTS_AT_ONCE` parts, none
/// of which is empty.
#[inline(always)]
fn find_some<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    match parts.len() {
        0 => None,
        1 => find_parts::<1, ANY_CASE>(text, parts, start, end),
        2 => find_parts::<2, ANY_CASE>(text, parts, start, end),
        3 | 4 => {
            // a loop that has the last byte of each part meets fewer wrong places, and tables are
            // faster in a long text that has almost none
            let near = end.min(start + NEAR);
            let place = find_parts::<4, ANY_CASE>(text, parts, start, near);
            if place.is_some() || near == end { place } else { find_many::<ANY_CASE>(text, parts, near, end) }
        }
        _ => find_many::<ANY_CASE>(text, parts, start, end),
    }
}

/// `find_some` for more than 2 parts.
#[inline(always)]
fn find_many<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if end - start >= MANY_PLACES && std::arch::is_x86_feature_detected!("avx2") && parts.iter().any(|part| part.len() + MANY_PLACES <= text.len() - start) {
        // SAFETY: the CPU has AVX2.
        return unsafe { find_parts_with_tables::<ANY_CASE>(text, parts, start, end) };
    }
    let first = parts.chunks(4).fold(end, |end, some| find_parts::<4, ANY_CASE>(text, some, start, end).unwrap_or(end));
    (first < end).then_some(first)
}

/// The first place at `start` or after it where a text has one of two parts. An empty one
/// doesn't count.
#[inline(always)]
fn find_either<const ANY_CASE: bool>(text: &[u8], one: &[u8], two: &[u8], start: usize) -> Option<usize> {
    let count = usize::from(!one.is_empty()) + usize::from(!two.is_empty());
    let parts = if one.is_empty() { [two, one] } else { [one, two] };
    match count {
        _ if start >= text.len() => None,
        0 => None,
        1 => find_parts::<1, ANY_CASE>(text, &parts[..1], start, text.len()),
        _ => find_parts::<2, ANY_CASE>(text, &parts, start, text.len()),
    }
}

/// The first place at `start` or after it where a text has one of the parts. Empty ones don't
/// count.
fn find_first<'a, const ANY_CASE: bool>(text: &[u8], parts: impl Iterator<Item = &'a [u8]>, start: usize) -> Option<usize> {
    let mut parts = parts.filter(|part| !part.is_empty());
    let mut some: [&[u8]; 8] = [&[]; 8];
    let mut count = 0;
    for (slot, part) in some.iter_mut().zip(&mut parts) {
        *slot = part;
        count += 1;
    }
    if start >= text.len() {
        return None;
    }
    let Some(next) = parts.next() else {
        return find_some::<ANY_CASE>(text, &some[..count], start, text.len());
    };
    let mut many = Vec::with_capacity(64);
    many.extend(some);
    many.push(next);
    many.extend(parts);
    if many.len() <= PARTS_AT_ONCE {
        return find_some::<ANY_CASE>(text, &many, start, text.len());
    }
    // each group of parts looks at a few places before the next one does, so that a part that is
    // near is found without a look at the whole text
    let (mut at, mut size) = (start, 128);
    while at < text.len() {
        let end = text.len().min(at + size);
        let first = many.chunks(PARTS_AT_ONCE).fold(end, |end, group| find_some::<ANY_CASE>(text, group, at, end).unwrap_or(end));
        if first < end {
            return Some(first);
        }
        at = end;
        size *= 4;
    }
    None
}

/// The first place at `start` or after it where a text has one of `members`.
#[inline(always)]
pub(crate) fn find_any_from(text: &[u8], members: &[u8], start: usize) -> Option<usize> {
    let rest = text.get(start..)?;
    let place = match members.len() {
        0 => None,
        1 => find_byte(rest, members[0]),
        2 if rest.len() >= MANY_PLACES => find_member::<2>(members, rest),
        3 => find_member::<3>(members, rest),
        2 | 4 => find_member::<4>(members, rest),
        5..=8 => {
            #[cfg(target_arch = "x86_64")]
            if rest.len() >= MANY_PLACES && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: the CPU has AVX2.
                return unsafe { find_members_with_tables(members, rest) }.map(|at| start + at);
            }
            find_member::<8>(members, rest)
        }
        _ => {
            let mut is_member = [false; 256];
            members.iter().for_each(|&member| is_member[usize::from(member)] = true);
            rest.iter().position(|&byte| is_member[usize::from(byte)])
        }
    };
    place.map(|at| start + at)
}

/// `find_any_from` for 5 to 8 members and at least `MANY_PLACES` bytes, for a CPU with AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_members_with_tables(members: &[u8], text: &[u8]) -> Option<usize> {
    let mut tables = Tables::default();
    for (i, &member) in members.iter().enumerate() {
        tables.add(member, i);
    }
    let scan = Scan { wanted: ManyMembers(tables), text, size: 0, start: 0, places: text.len() };
    // SAFETY: every byte of the text is a place, and there are at least as many as a block has.
    match unsafe { if text.len() >= 64 { scan.in_blocks::<64, true>() } else { scan.in_blocks::<32, true>() } } {
        Found::At(place) => Some(place),
        _ => None,
    }
}

/// The first place where a text has one of 2 to 8 members.
#[inline(always)]
fn find_member<const MEMBERS: usize>(members: &[u8], text: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if text.len() >= MANY_PLACES && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        return unsafe { find_member_with_avx2::<MEMBERS>(members, text) };
    }
    find_member_with_baseline::<MEMBERS>(members, text)
}

/// `find_member` for any CPU.
#[inline(never)]
fn find_member_with_baseline<const MEMBERS: usize>(members: &[u8], text: &[u8]) -> Option<usize> {
    find_member_here::<MEMBERS, false>(members, text)
}

/// `find_member` for a CPU with AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_member_with_avx2<const MEMBERS: usize>(members: &[u8], text: &[u8]) -> Option<usize> {
    find_member_here::<MEMBERS, true>(members, text)
}

/// `find_member`, with instructions for AVX2 if `AVX2` is true.
#[inline(always)]
fn find_member_here<const MEMBERS: usize, const AVX2: bool>(members: &[u8], text: &[u8]) -> Option<usize> {
    let scan = Scan { wanted: Members::<MEMBERS>::of(members), text, size: 0, start: 0, places: text.len() };
    // SAFETY: every byte of the text is a place, and each caller with `AVX2` runs on such a CPU.
    match unsafe { scan.run::<AVX2>() } {
        Found::At(place) => Some(place),
        _ => None,
    }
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

/// The first place at `start` or after it where some bytes have one of two parts, or -1. The parts
/// can be the same one. An empty part doesn't count. With `any_case`, a letter from A to Z is the
/// same as its other case.
///
/// # Safety
/// `text`, `one` and `two` are `Bytes` handles or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_alt_pair_from(text: i64, one: i64, two: i64, start: i64, any_case: i64) -> i64 {
    let start = start.max(0) as usize;
    let find = |text: &[u8], first: &[u8], second: &[u8]| {
        let second = if one == two { &[] } else { second };
        if any_case == 0 { find_either::<false>(text, first, second, start) } else { find_either::<true>(text, first, second, start) }
    };
    // SAFETY: the helper checks each handle.
    place_or_minus_one(unsafe { with_bytes3(text, one, two, find) }.flatten())
}

/// `pith_bytes_index_of_alt_pair_from` for the parts of a `List[Bytes]`.
///
/// # Safety
/// There are `count` bytes at `text`, and `parts` is a list handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_find_first(text: *const u8, count: i64, parts: i64, start: i64, any_case: i64) -> i64 {
    // SAFETY: the caller's promise.
    place_or_minus_one(unsafe { find_first_of_list(bytes_at(text, count), parts, start, any_case) })
}

/// The bytes that a caller in Pith has at an address, which can be null for none.
///
/// # Safety
/// There are `count` bytes at `start`, and they do not change while the slice is used.
#[inline(always)]
unsafe fn bytes_at<'a>(start: *const u8, count: i64) -> &'a [u8] {
    // SAFETY: the caller's promise.
    if start.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(start, count as usize) } }
}

/// The first place at `start` or after it where a text has a part of a list, or -1. An empty
/// part doesn't count.
///
/// # Safety
/// `text` is null or a string, and `parts` is a list handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_string_find_first(text: *const i8, parts: i64, start: i64) -> i64 {
    // SAFETY: the caller's promise.
    place_or_minus_one(unsafe { with_cstr_bytes(text, |text| find_first_of_list(text, parts, start, 0)) }.flatten())
}

/// The first place where a text has a part of a `List[String]` or a `List[Bytes]`.
///
/// # Safety
/// `parts` is a list handle or garbage.
#[inline(always)]
unsafe fn find_first_of_list(text: &[u8], parts: i64, start: i64, any_case: i64) -> Option<usize> {
    // SAFETY: the list keeps its elements alive during the call.
    unsafe {
        with_list_ref_handle(parts, |list| {
            let bytes_of = |&element: &i64| match list.type_tag {
                ListTypeTag::String => with_cstr_bytes(element as *const i8, |part| std::slice::from_raw_parts(part.as_ptr(), part.len())),
                ListTypeTag::Bytes => bytes_if_live(element),
                _ => None,
            };
            find_first_in_case(text, list.values8.iter().filter_map(bytes_of), start, any_case)
        })
    }
    .flatten()
}

#[inline(always)]
fn find_first_in_case<'a>(text: &[u8], parts: impl Iterator<Item = &'a [u8]>, start: i64, any_case: i64) -> Option<usize> {
    let start = start.max(0) as usize;
    if any_case == 0 {
        find_first::<false>(text, parts, start)
    } else {
        find_first::<true>(text, parts, start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Letters in both cases, bytes that differ in the bit for the case but are no letters, and
    /// a zero.
    const BYTES: &[u8] = b"aAbBzZ@`[{\xc1\xe1\0";

    /// Texts of a few different bytes, so that every kind of place comes up often.
    struct Texts(u32);

    impl Texts {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (self.0 >> 16) as usize % limit
        }

        fn text(&mut self, count: usize, kinds: usize) -> Vec<u8> {
            (0..count).map(|_| BYTES[self.below(kinds)]).collect()
        }
    }

    fn has(text: &[u8], part: &[u8], at: usize, any_case: bool) -> bool {
        !part.is_empty() && text[at..].get(..part.len()).is_some_and(|there| if any_case { there.eq_ignore_ascii_case(part) } else { there == part })
    }

    #[test]
    fn a_part_and_a_set_agree_with_a_simple_loop() {
        let mut texts = Texts(2);
        let mut found = 0;
        for round in 0..60_000 {
            let kinds = [2, 5, 13][round % 3];
            let (count, size, start) = (texts.below(300), texts.below(24), texts.below(100));
            let text = texts.text(count, kinds);
            let part = if texts.below(2) == 0 || count < 100 { texts.text(size, kinds) } else { text[count - size..].to_vec() };
            let expected = (start..=count).find(|&at| text[at..].starts_with(&part));
            assert_eq!(find_from(&text, &part, start), expected, "{text:?} {part:?} {start}");
            let members = &BYTES[12 - texts.below(12)..];
            let expected_any = (start..count).find(|&at| members.contains(&text[at]));
            assert_eq!(find_any_from(&text, members, start), expected_any, "{text:?} {members:?} {start}");
            if let 4..=8 = members.len() {
                assert_eq!(find_member_here::<8, false>(members, &text), text.iter().position(|byte| members.contains(byte)), "{text:?} {members:?}");
            }
            found += usize::from(expected.is_some());
        }
        assert!((10_000..50_000).contains(&found), "{found} of the texts have the part");
    }

    fn check_parts<const ANY_CASE: bool>(texts: &mut Texts, round: usize) -> bool {
        let kinds = [2, 6, 13][round % 3];
        let count = [20, 100, 700][texts.below(3)];
        let text = texts.text(count, kinds);
        let parts: Vec<Vec<u8>> = (0..[1, 2, 4, 9, 40][texts.below(5)])
            .map(|_| {
                let size = [3, 9, 60][texts.below(3)];
                let size = texts.below(size);
                if texts.below(3) > 0 || text.len() < 100 {
                    return texts.text(size, kinds);
                }
                // one that is in the text, or almost
                let at = texts.below(text.len() - size);
                let mut part = text[at..at + size].to_vec();
                if size > 0 && texts.below(3) > 0 {
                    part[texts.below(size)] ^= 0x20;
                }
                part
            })
            .collect();
        let parts: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        let start = texts.below(text.len() + 3);
        let expected = (start..text.len()).find(|&at| parts.iter().any(|part| has(&text, part, at, ANY_CASE)));
        assert_eq!(find_first::<ANY_CASE>(&text, parts.iter().copied(), start), expected, "{text:?} {parts:?} {start}");
        if let [one, two, ..] = parts[..] {
            let expected = (start..text.len()).find(|&at| has(&text, one, at, ANY_CASE) || has(&text, two, at, ANY_CASE));
            assert_eq!(find_either::<ANY_CASE>(&text, one, two, start), expected, "{text:?} {one:?} {two:?} {start}");
        }
        let parts: Vec<&[u8]> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        if !parts.is_empty() && start < text.len() {
            // what a CPU without AVX2 does, and what is left to `memmem`, up to some place
            let end = start + 1 + texts.below(text.len() - start);
            let expected = expected.filter(|&at| at < end);
            let few = &parts[..parts.len().min(4)];
            let expected_few = (start..end).find(|&at| few.iter().any(|part| has(&text, part, at, ANY_CASE)));
            assert_eq!(find_parts_here::<4, ANY_CASE, false>(&text, few, start, end), expected_few, "{text:?} {few:?} {start} {end}");
            assert_eq!(find_slowly::<ANY_CASE>(&text, &parts, start, end), expected, "{text:?} {parts:?} {start} {end}");
        }
        expected.is_some()
    }

    #[test]
    fn several_parts_agree_with_a_simple_loop() {
        let mut texts = Texts(3);
        let found = (0..40_000).filter(|&round| if round % 2 == 0 { check_parts::<false>(&mut texts, round) } else { check_parts::<true>(&mut texts, round) }).count();
        assert!((8_000..32_000).contains(&found), "{found} of the texts have a part");
    }

    #[test]
    fn a_text_that_looks_like_the_part_almost_everywhere_does_not_take_long() {
        // both ends of the part are at every tenth place, and its middle is at none of them. a
        // comparison at each one would need billions of steps for a search
        let mut text = b"aaaaaaaaac".repeat(100_000);
        let mut part = text[..50_000].to_vec();
        part[25_000] = b'b';
        let other = b"not there".as_slice();
        assert_eq!(find_from(&text, &part, 0), None);
        assert_eq!(find_either::<true>(&text, &part, b"", 0), None);
        assert_eq!(find_first::<true>(&text, [other, other, &part].into_iter(), 0), None);
        assert_eq!(find_first::<true>(&text, [&part[..]; 9].into_iter(), 0), None);
        let place = text.len() - part.len();
        text[place..].copy_from_slice(&part.to_ascii_uppercase());
        assert_eq!(find_from(&text, &part, 0), None);
        assert_eq!(find_either::<true>(&text, &part, b"", 0), Some(place));
        assert_eq!(find_first::<true>(&text, [other, other, &part].into_iter(), 0), Some(place));
        assert_eq!(find_first::<true>(&text, [&part[..]; 9].into_iter(), 0), Some(place));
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
