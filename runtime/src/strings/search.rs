//! The search for one of a few bytes, and for one or more parts of a text, which looks at up
//! to 64 places at once.
//!
//! LLVM makes most of the vector instructions out of plain loops, for whatever CPU the runtime
//! is built for. On x86-64 each loop is there twice, and the second one is for AVX2: without it, a
//! search takes 2 to 4 times as long.

use std::borrow::Cow;

use crate::bytes::{bytes_if_live, with_bytes, with_bytes3};
use crate::collections::list::{with_list_ref_handle, ListTypeTag};
use crate::ffi_util::{with_cstr_bytes, with_cstr_bytes2};

/// How far from the end of a part its second byte can be. Each search looks for that byte.
const NEAR_THE_END: usize = 64;

/// From this size on, a part is a long one. A comparison of a long part is work, see `Scan`.
const LONG: usize = 128;

/// From this many places on, the code for AVX2 is worth a call.
const MANY_PLACES: usize = 32;

/// How much work any search can do.
const SOME_WORK: usize = 256;

/// The work of `ManyParts` for a part that isn't at a place that looks like it. After a few of
/// them it is time to make `Words`, where a wrong place takes much less.
const WRONG_PART: usize = 128;

/// What a search looks for.
trait Wanted: Sized {
    /// Whether `hits` is slow without AVX2, so that the code for it is worth a call for any place.
    const NEEDS_AVX2: bool = false;

    /// What it is made from. The function with the loop makes it, since a vector that is loaded from
    /// fields which were just written one by one has to wait for them.
    type Source: Copy;

    fn of(source: Self::Source) -> Self;

    /// How far after a place the bytes are that `hits` asks for.
    fn reach(&self) -> usize {
        0
    }

    /// How much work can go into wrong places, besides one piece for each place.
    fn work(&self) -> usize {
        SOME_WORK
    }

    /// 0 for each of `N` places that can't be the right one, and something else for the others.
    /// `bytes_at` has the bytes that are at a distance after the places.
    ///
    /// # Safety
    /// The CPU has AVX2 if `AVX2` is true.
    unsafe fn hits<const N: usize, const AVX2: bool>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N];

    /// Whether a place with a hit is the right one.
    fn is_at(&self, text: &[u8], place: usize, work: &mut usize) -> bool;
}

/// 2 to 4 bytes, any of which is wanted.
struct Members<const MEMBERS: usize>([u8; MEMBERS]);

impl<const MEMBERS: usize> Wanted for Members<MEMBERS> {
    type Source = [u8; MEMBERS];

    #[inline(always)]
    fn of(source: [u8; MEMBERS]) -> Self {
        Members(source)
    }

    #[inline(always)]
    unsafe fn hits<const N: usize, const AVX2: bool>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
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

/// 5 to 8 bytes, any of which is wanted. In a long text, a comparison with each of them takes 1.6
/// times as long.
struct ManyMembers(Tables);

impl Wanted for &ManyMembers {
    const NEEDS_AVX2: bool = true;

    type Source = Self;

    #[inline(always)]
    fn of(source: Self) -> Self {
        source
    }

    #[inline(always)]
    unsafe fn hits<const N: usize, const AVX2: bool>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        // SAFETY: the caller's promise.
        unsafe { self.0.bits::<N, AVX2>(bytes_at(0)) }
    }

    #[inline(always)]
    fn is_at(&self, _text: &[u8], _place: usize, _work: &mut usize) -> bool {
        true
    }
}

/// 1 or 2 parts, and two bytes of each: the first one, and one that is a distance after it. A
/// letter that can have either case is in lower case, and its `cases` is the bit that makes a
/// letter lower case.
struct Parts<'a, const PARTS: usize, const ANY_CASE: bool> {
    parts: &'a [&'a [u8]; PARTS],
    first: [u8; PARTS],
    second: [u8; PARTS],
    first_cases: [u8; PARTS],
    second_cases: [u8; PARTS],
    distances: [usize; PARTS],
}

/// The place of the last byte that isn't `first`, or None if there is none near the end of the
/// part. `cases` is the bit that makes `first` lower case, if it is a letter that can have either.
#[inline(always)]
fn last_unlike(part: &[u8], first: u8, cases: u8) -> Option<usize> {
    let last = part.len() - 1;
    if part[last] | cases != first {
        return Some(last);
    }
    let near = &part[part.len().saturating_sub(NEAR_THE_END)..];
    let before = part.len() - near.len();
    // 8 bytes at a time, since a part can be a long row of one byte
    let (rest, words) = near.as_rchunks::<8>();
    for (i, word) in words.iter().enumerate().rev() {
        let unlike = (u64::from_le_bytes(*word) | u64::from_le_bytes([cases; 8])) ^ u64::from_le_bytes([first; 8]);
        if unlike != 0 {
            return Some(before + rest.len() + i * 8 + 7 - unlike.leading_zeros() as usize / 8);
        }
    }
    rest.iter().rposition(|byte| byte | cases != first).map(|at| before + at)
}

impl<'a, const PARTS: usize, const ANY_CASE: bool> Wanted for Parts<'a, PARTS, ANY_CASE> {
    type Source = &'a [&'a [u8]; PARTS];

    #[inline(always)]
    fn of(parts: &'a [&'a [u8]; PARTS]) -> Self {
        let case_of = |byte: u8| if ANY_CASE && byte.is_ascii_alphabetic() { 0x20 } else { 0 };
        let mut all = Parts { parts, first: [0; PARTS], second: [0; PARTS], first_cases: [0; PARTS], second_cases: [0; PARTS], distances: [0; PARTS] };
        for (i, part) in parts.iter().enumerate() {
            let first = part[0] | case_of(part[0]);
            // equal bytes say little in a row of that byte
            let distance = last_unlike(part, first, case_of(part[0])).unwrap_or(part.len() - 1);
            all.first[i] = first;
            all.first_cases[i] = case_of(part[0]);
            all.second[i] = part[distance] | case_of(part[distance]);
            all.second_cases[i] = case_of(part[distance]);
            all.distances[i] = distance;
        }
        all
    }

    #[inline(always)]
    fn reach(&self) -> usize {
        self.distances.iter().fold(0, |reach, &distance| reach.max(distance))
    }

    #[inline(always)]
    fn work(&self) -> usize {
        SOME_WORK + self.reach()
    }

    #[inline(always)]
    unsafe fn hits<const N: usize, const AVX2: bool>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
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
#[derive(Default)]
struct Tables {
    low: [u8; 16],
    high: [u8; 16],
}

/// A row for each bit, with the bit at 15 and zeros around it.
#[repr(align(64))]
struct Rows([[u8; 32]; 8]);

static ROWS: Rows = {
    let mut rows = [[0; 32]; 8];
    let mut i = 0;
    while i < 8 {
        rows[i][15] = 1 << i;
        i += 1;
    }
    Rows(rows)
};

impl Tables {
    /// Adds a byte with the bit for `i`.
    #[inline(always)]
    fn add(&mut self, byte: u8, i: usize) {
        let row = &ROWS.0[i % 8];
        // 16 bytes of a row that have the bit at `half`. a table that gets all of its bytes stays in
        // a register, so that the next byte doesn't wait for this one
        let add = |table: &mut [u8; 16], half: u8| {
            let bits = &row[15 - usize::from(half)..];
            table.iter_mut().zip(bits).for_each(|(there, bit)| *there |= bit);
        };
        add(&mut self.low, byte % 16);
        add(&mut self.high, byte / 16);
    }

    /// Adds the other case of each letter, with the bit of the letter. Some bytes that are no
    /// letters get one too, for a byte that differs from them in the bit for the case.
    #[inline(always)]
    fn add_other_case(&mut self) {
        let other: [u8; 16] = std::array::from_fn(|half| if half & 4 != 0 { self.high[half ^ 2] } else { 0 });
        self.high.iter_mut().zip(other).for_each(|(there, bits)| *there |= bits);
    }

    #[inline(always)]
    fn bits_of(&self, byte: u8) -> u8 {
        self.low[usize::from(byte % 16)] & self.high[usize::from(byte / 16)]
    }

    /// `bits_of` for each of 16, 32 or 64 bytes.
    ///
    /// # Safety
    /// The CPU has AVX2 if `AVX2` is true.
    #[inline(always)]
    unsafe fn bits<const N: usize, const AVX2: bool>(&self, bytes: [u8; N]) -> [u8; N] {
        #[cfg(target_arch = "x86_64")]
        if AVX2 {
            use std::arch::x86_64::*;
            let mut bits = [0; N];
            // SAFETY: each load and store is inside of an array, and the CPU has AVX2.
            unsafe {
                let (low, high) = (_mm_loadu_si128(self.low.as_ptr().cast()), _mm_loadu_si128(self.high.as_ptr().cast()));
                if N == 16 {
                    let bytes = _mm_loadu_si128(bytes.as_ptr().cast());
                    let of_low = _mm_shuffle_epi8(low, _mm_and_si128(bytes, _mm_set1_epi8(15)));
                    let of_high = _mm_shuffle_epi8(high, _mm_and_si128(_mm_srli_epi16::<4>(bytes), _mm_set1_epi8(15)));
                    _mm_storeu_si128(bits.as_mut_ptr().cast(), _mm_and_si128(of_low, of_high));
                }
                let (low, high) = (_mm256_broadcastsi128_si256(low), _mm256_broadcastsi128_si256(high));
                for (bytes, bits) in bytes.chunks_exact(32).zip(bits.chunks_exact_mut(32)) {
                    let bytes = _mm256_loadu_si256(bytes.as_ptr().cast());
                    let of_low = _mm256_shuffle_epi8(low, _mm256_and_si256(bytes, _mm256_set1_epi8(15)));
                    let of_high = _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi16::<4>(bytes), _mm256_set1_epi8(15)));
                    _mm256_storeu_si256(bits.as_mut_ptr().cast(), _mm256_and_si256(of_low, of_high));
                }
            }
            return bits;
        }
        #[cfg(target_arch = "aarch64")]
        {
            use std::arch::aarch64::*;
            let mut bits = [0; N];
            // SAFETY: each load and store is inside of an array, and every aarch64 has NEON.
            unsafe {
                let (low, high) = (vld1q_u8(self.low.as_ptr()), vld1q_u8(self.high.as_ptr()));
                for (bytes, bits) in bytes.chunks_exact(16).zip(bits.chunks_exact_mut(16)) {
                    let bytes = vld1q_u8(bytes.as_ptr());
                    let of_low = vqtbl1q_u8(low, vandq_u8(bytes, vdupq_n_u8(15)));
                    vst1q_u8(bits.as_mut_ptr(), vandq_u8(of_low, vqtbl1q_u8(high, vshrq_n_u8::<4>(bytes))));
                }
            }
            return bits;
        }
        #[allow(unreachable_code)]
        bytes.map(|byte| self.bits_of(byte))
    }
}

/// 3 or more parts, with tables for the first byte of each, and for the byte at one distance
/// after it. Every eighth part has the same bit. The tables take little time to make, and each
/// place that looks like a part takes some.
struct ManyParts<'a, const ANY_CASE: bool> {
    parts: &'a [&'a [u8]],
    first: Tables,
    second: Tables,
    distance: usize,
}

impl<const ANY_CASE: bool> ManyParts<'_, ANY_CASE> {
    /// Fills the tables, which are where they stay. `shortest` is the size of the shortest part.
    #[inline(always)]
    fn fill(&mut self, shortest: usize) {
        self.distance = shortest.min(NEAR_THE_END) - 1;
        let mut equal = None;
        for (i, part) in self.parts.iter().enumerate() {
            self.first.add(part[0], i);
            self.second.add(part[self.distance], i);
            if is_almost_same(part[0], part[self.distance]) {
                equal = Some(part);
            }
        }
        if let Some(part) = equal {
            self.step_back(part);
        }
        if ANY_CASE {
            self.first.add_other_case();
            self.second.add_other_case();
        }
    }

    /// Looks for a distance at which no part has its first byte again, as `equal` has now. Equal
    /// bytes say little in a row of that byte.
    #[cold]
    #[inline(never)]
    fn step_back(&mut self, equal: &[u8]) {
        let differs = |part: &[u8], at: usize| !is_almost_same(part[0], part[at]);
        if let Some(distance) = (1..self.distance).rev().find(|&at| differs(equal, at) && self.parts.iter().all(|part| differs(part, at))) {
            self.distance = distance;
            self.second = Tables::default();
            for (i, part) in self.parts.iter().enumerate() {
                self.second.add(part[distance], i);
            }
        }
    }
}

impl<const ANY_CASE: bool> Wanted for &ManyParts<'_, ANY_CASE> {
    const NEEDS_AVX2: bool = true;

    type Source = Self;

    #[inline(always)]
    fn of(source: Self) -> Self {
        source
    }

    #[inline(always)]
    fn reach(&self) -> usize {
        self.distance
    }

    #[inline(always)]
    fn work(&self) -> usize {
        WRONG_PART * (4 + self.parts.len())
    }

    #[inline(always)]
    unsafe fn hits<const N: usize, const AVX2: bool>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        // SAFETY: the caller's promise.
        let (here, there) = unsafe { (self.first.bits::<N, AVX2>(bytes_at(0)), self.second.bits::<N, AVX2>(bytes_at(self.distance))) };
        std::array::from_fn(|i| here[i] & there[i])
    }

    #[inline(always)]
    fn is_at(&self, text: &[u8], place: usize, work: &mut usize) -> bool {
        let rest = &text[place..];
        let mut bits = self.first.bits_of(rest[0]) & self.second.bits_of(rest[self.distance]);
        while bits != 0 {
            let mut i = bits.trailing_zeros() as usize;
            while let Some(part) = self.parts.get(i) {
                if starts_with::<ANY_CASE>(rest, part, work) {
                    return true;
                }
                *work += WRONG_PART;
                i += 8;
            }
            bits &= bits - 1;
        }
        false
    }
}

/// 3 or more parts and the first 8 bytes of each, for a text with many places that look like a part.
/// A place takes less time than with the tables only, but the words take some time to make.
struct Words<'a, const ANY_CASE: bool> {
    tables: &'a ManyParts<'a, ANY_CASE>,
    /// The size of all long parts together.
    long: usize,
    groups: &'a [Group],
}

/// The first 8 bytes of each of 8 parts. All of them are compared with a place at once.
#[derive(Clone, Copy)]
struct Group {
    /// A shorter part has zeros after its end.
    words: [u64; 8],
    /// Every bit of a word that is in the part.
    masks: [u64; 8],
}

impl<const ANY_CASE: bool> Wanted for &Words<'_, ANY_CASE> {
    const NEEDS_AVX2: bool = true;

    type Source = Self;

    #[inline(always)]
    fn of(source: Self) -> Self {
        source
    }

    #[inline(always)]
    fn reach(&self) -> usize {
        self.tables.distance
    }

    #[inline(always)]
    fn work(&self) -> usize {
        SOME_WORK + self.long
    }

    #[inline(always)]
    unsafe fn hits<const N: usize, const AVX2: bool>(&self, bytes_at: impl Fn(usize) -> [u8; N]) -> [u8; N] {
        // SAFETY: the caller's promise.
        unsafe { self.tables.hits::<N, AVX2>(bytes_at) }
    }

    #[inline(always)]
    fn is_at(&self, text: &[u8], place: usize, work: &mut usize) -> bool {
        let word = word_at::<ANY_CASE>(text, place);
        for (group, parts) in self.groups.iter().zip(self.tables.parts.chunks(8)) {
            let mut differ = [0; 8];
            for i in 0..8 {
                differ[i] = (word ^ group.words[i]) & group.masks[i];
            }
            if differ.iter().fold(true, |all, &differ| all & (differ != 0)) {
                continue;
            }
            for (&differ, part) in differ.iter().zip(parts) {
                if differ == 0 && starts_with::<ANY_CASE>(&text[place..], part, work) {
                    return true;
                }
            }
        }
        false
    }
}

/// 8 bytes of a text, or fewer and then zeros at its end. With `ANY_CASE` they are in lower case.
#[inline(always)]
fn word_at<const ANY_CASE: bool>(text: &[u8], place: usize) -> u64 {
    let rest = &text[place..];
    let word = match rest.first_chunk() {
        Some(word) => u64::from_le_bytes(*word),
        // SAFETY: the bytes are there.
        None => unsafe { few_bytes(rest.as_ptr(), rest.len()) }.0,
    };
    if ANY_CASE { in_lower_case(word) } else { word }
}

/// Whether a text starts with a part. Most of the wrong places differ in the last byte. For the
/// others, `memcmp` does not have to guess the size, which differs between the parts.
#[inline(always)]
fn starts_with<const ANY_CASE: bool>(text: &[u8], part: &[u8], work: &mut usize) -> bool {
    note_work(1);
    let last = part.len() - 1;
    if last >= text.len() || !(if ANY_CASE { is_almost_same(text[last], part[last]) } else { text[last] == part[last] }) {
        return false;
    }
    let there = &text[..=last];
    if ANY_CASE || part.len() >= LONG { is_same::<ANY_CASE>(there, part, work) } else { there == part }
}

/// Whether two slices of one size are the same. A few bytes don't need a call. The bytes at both
/// ends are compared at once, since a place that is wrong can be so at either end.
#[inline(always)]
fn is_same<const ANY_CASE: bool>(one: &[u8], other: &[u8], work: &mut usize) -> bool {
    let is_same_word = |one: u64, other: u64| if ANY_CASE { in_lower_case(one) == in_lower_case(other) } else { one == other };
    if one.len() >= LONG {
        let difference = work_to_differ::<ANY_CASE>(one, other);
        *work += difference.unwrap_or(0);
        return difference.is_none();
    }
    if let (Some(a), Some(b), Some(c), Some(d)) = (one.first_chunk(), other.first_chunk(), one.last_chunk(), other.last_chunk()) {
        let ends_are_same = is_same_word(u64::from_le_bytes(*a), u64::from_le_bytes(*b)) & is_same_word(u64::from_le_bytes(*c), u64::from_le_bytes(*d));
        if !ends_are_same || one.len() <= 16 {
            return ends_are_same;
        }
        return if ANY_CASE { one.eq_ignore_ascii_case(other) } else { one == other };
    }
    if let (Some(a), Some(b), Some(c), Some(d)) = (one.first_chunk(), other.first_chunk(), one.last_chunk(), other.last_chunk()) {
        let word = |bytes: [u8; 4]| u64::from(u32::from_le_bytes(bytes));
        return is_same_word(word(*a), word(*b)) & is_same_word(word(*c), word(*d));
    }
    one.iter().zip(other).all(|(&one, &other)| is_same_byte::<ANY_CASE>(one, other))
}

/// None if two slices of one size are the same, which is at least `LONG`, or else the work it took
/// to find out. Most of those that differ do so at one of their ends. For the others, the pieces
/// get larger, so that this is at most a few times the work for the bytes before the difference.
#[cold]
#[inline(never)]
fn work_to_differ<const ANY_CASE: bool>(one: &[u8], other: &[u8]) -> Option<usize> {
    let is_same = |one: &[u8; 32], other: &[u8; 32]| (0..32).fold(0, |differ, i| differ | in_case::<ANY_CASE>(one[i]) ^ in_case::<ANY_CASE>(other[i])) == 0;
    if let (Some(a), Some(b), Some(c), Some(d)) = (one.first_chunk(), other.first_chunk(), one.last_chunk(), other.last_chunk()) {
        if !is_same(a, b) || !is_same(c, d) {
            return Some(1);
        }
    }
    let (mut at, mut end) = (0, 256);
    while at < one.len() {
        end = end.min(one.len());
        let is_same = if ANY_CASE { one[at..end].eq_ignore_ascii_case(&other[at..end]) } else { one[at..end] == other[at..end] };
        if !is_same {
            note_work(end / 256);
            return Some(1 + end / 256);
        }
        (at, end) = (end, end * 4);
    }
    None
}

/// Whether two bytes are the same, or differ in the bit for the case only.
#[inline(always)]
fn is_almost_same(one: u8, other: u8) -> bool {
    (one ^ other) & !0x20 == 0
}

/// Whether two bytes are the same.
#[inline(always)]
fn is_same_byte<const ANY_CASE: bool>(one: u8, other: u8) -> bool {
    in_case::<ANY_CASE>(one) == in_case::<ANY_CASE>(other)
}

/// A byte, in lower case if `ANY_CASE` is true.
#[inline(always)]
fn in_case<const ANY_CASE: bool>(byte: u8) -> u8 {
    if ANY_CASE { byte.to_ascii_lowercase() } else { byte }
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

/// The first 8 and the last 8 of fewer than 16 bytes. If there are fewer than 8, each word has all
/// of them, and zeros after them. It reads some of the bytes twice, which takes fewer branches than
/// one at a time.
///
/// # Safety
/// There are `count` bytes to read at `start`.
#[inline(always)]
unsafe fn few_bytes(start: *const u8, count: usize) -> (u64, u64) {
    // SAFETY: each read is inside of the `count` bytes.
    unsafe {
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
    }
}

/// The bytes of two words. With one store for each word, the load of a vector would have to wait
/// for both of them.
#[inline(always)]
fn block_of((low, high): (u64, u64)) -> [u8; 16] {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let mut block = [0; 16];
        // SAFETY: every x86-64 has the instructions, and the block has room for 16 bytes.
        unsafe { _mm_storeu_si128(block.as_mut_ptr().cast(), _mm_set_epi64x(high as i64, low as i64)) };
        block
    }
    #[cfg(not(target_arch = "x86_64"))]
    (u128::from(high) << 64 | u128::from(low)).to_le_bytes()
}

/// What a search found.
enum Found {
    At(usize),
    /// The place is the first one that it didn't look at.
    Nowhere(usize),
    /// There was too much work. The last place it looked at is this one.
    TooMuch(usize),
}

/// A bit for each of 16, 32 or 64 bytes that isn't 0. `AVX2` is only for code that a CPU with AVX2
/// runs.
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
    for (i, word) in hits.map(|hit| u8::from(hit != 0)).chunks_exact(8).enumerate() {
        let word = u64::from_le_bytes(word.try_into().unwrap_or_default());
        mask |= (word.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (i * 8);
    }
    mask
}

/// Looks at the places from `start` to `places` in a text for what is wanted. `start` is less than
/// `places`.
///
/// It counts the work that goes into wrong places. A comparison of a long part counts 1, and 1
/// more for each 256 bytes that it read. `ManyParts` counts `WRONG_PART` for each wrong part, which
/// is more than it takes, since `Words` is so much faster at those.
struct Scan<'a, W> {
    wanted: &'a W,
    text: &'a [u8],
    start: usize,
    places: usize,
}

impl<W: Wanted> Scan<'_, W> {
    /// The first right place among those of a mask, whose first bit is for `base`.
    #[inline(always)]
    fn first_of(&self, mut mask: u64, base: usize, work: &mut usize) -> Option<Found> {
        while mask != 0 {
            let place = base + mask.trailing_zeros() as usize;
            if self.wanted.is_at(self.text, place, work) {
                return Some(Found::At(place));
            }
            note_work(1);
            if *work > self.wanted.work() + place - self.start {
                return Some(Found::TooMuch(place));
            }
            mask &= mask - 1;
        }
        None
    }

    /// The first right place, in blocks of `N`. The last block ends at the last place.
    ///
    /// # Safety
    /// As for `run`, and there are at least `N` places.
    #[inline(always)]
    unsafe fn in_blocks<const N: usize, const AVX2: bool>(&self) -> Found {
        let last = self.places - N;
        let (mut at, mut work) = (self.start, 0);
        loop {
            let base = at.min(last);
            // SAFETY: the block ends at `places` or before it, and the text has the bytes that are
            // at a distance after those places.
            let hits = unsafe { self.wanted.hits::<N, AVX2>(|distance| *self.text.as_ptr().add(base + distance).cast::<[u8; N]>()) };
            if hits.iter().fold(0, |any, hit| any | hit) != 0 {
                if let Some(found) = self.first_of(mask_of::<N, AVX2>(hits), base, &mut work) {
                    return found;
                }
            }
            if at >= last {
                return Found::Nowhere(self.places);
            }
            at += N;
        }
    }

    /// The first right place of fewer than 64, in one block of `N` at each end of them. A loop would
    /// take a branch that depends on their number, which a CPU can't guess if the texts differ.
    ///
    /// # Safety
    /// As for `run`, and there are at least `N` places. No more than twice `N` of them are at
    /// `start` or after it.
    #[inline(always)]
    unsafe fn in_two_blocks<const N: usize, const AVX2: bool>(&self) -> Found {
        let last = self.places - N;
        let base = self.start.min(last);
        // SAFETY: both blocks end at `places` or before it, and the text has the bytes that are at a
        // distance after those places.
        let mask_at = |at: usize| mask_of::<N, AVX2>(unsafe { self.wanted.hits::<N, AVX2>(|distance| *self.text.as_ptr().add(at + distance).cast::<[u8; N]>()) });
        let mask = (mask_at(base) | mask_at(last) << (last - base)) & u64::MAX << (self.start - base);
        self.first_of(mask, base, &mut 0).unwrap_or(Found::Nowhere(self.places))
    }

    /// The first right place, in blocks of a size that fits the number of places.
    ///
    /// # Safety
    /// `start` and `places` are what the struct says, and the text has a byte at each distance after
    /// each place that `wanted` asks for. The CPU has AVX2 if `AVX2` is true.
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
                let hits = self.wanted.hits::<16, AVX2>(|distance| block_of(few_bytes(self.text.as_ptr().add(distance), self.places)));
                let mask = mask_of::<16, AVX2>(hits);
                let mask = (mask & 0xff | mask >> 8 << self.places.saturating_sub(8)) & ((1 << self.places) - 1);
                self.first_of(mask & u64::MAX << self.start, 0, &mut 0).unwrap_or(Found::Nowhere(self.places))
            }
        }
    }
}

/// Looks at the places from `start` to `end` in a text for what is wanted. `start` is not after
/// `end`, which is inside of the text or at its end.
#[inline(always)]
fn search<W: Wanted>(source: W::Source, text: &[u8], start: usize, end: usize) -> Found {
    #[cfg(target_arch = "x86_64")]
    if (W::NEEDS_AVX2 || end - start >= MANY_PLACES) && has_avx2() {
        // SAFETY: the CPU has AVX2.
        return unsafe { search_with_avx2::<W>(source, text, start, end) };
    }
    search_with_baseline::<W>(source, text, start, end)
}

/// `search`, for a CPU with AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn search_with_avx2<W: Wanted>(source: W::Source, text: &[u8], start: usize, end: usize) -> Found {
    // SAFETY: the CPU has AVX2.
    unsafe { search_here::<W, true>(source, text, start, end) }
}

/// `search`, for any CPU.
#[inline(never)]
fn search_with_baseline<W: Wanted>(source: W::Source, text: &[u8], start: usize, end: usize) -> Found {
    // SAFETY: this is not the code for AVX2.
    unsafe { search_here::<W, false>(source, text, start, end) }
}

/// `search`, as a part of both.
///
/// # Safety
/// The CPU has AVX2 if `AVX2` is true.
#[inline(always)]
unsafe fn search_here<W: Wanted, const AVX2: bool>(source: W::Source, text: &[u8], start: usize, end: usize) -> Found {
    let wanted = W::of(source);
    let places = end.min(text.len().saturating_sub(wanted.reach()));
    if start >= places {
        return Found::Nowhere(start);
    }
    // SAFETY: the caller's promise, and the text goes on for the reach after the last place.
    unsafe { Scan { wanted: &wanted, text, start, places }.run::<AVX2>() }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn has_avx2() -> bool {
    #[cfg(test)]
    if tests::WITHOUT_AVX2.get() {
        return false;
    }
    std::arch::is_x86_feature_detected!("avx2")
}

/// Tells the tests about work that depends on the text: a wrong place, a part that is compared, or
/// 256 bytes of a long one.
#[inline(always)]
fn note_work(_work: usize) {
    #[cfg(test)]
    tests::WORK.set(tests::WORK.get() + _work);
}

/// The first place from `start` to `end` where a text has one of `PARTS` parts, none of which is
/// empty. `start` is before `end`, which is inside of the text or at its end.
#[inline(always)]
fn find_parts<const PARTS: usize, const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]; PARTS], start: usize, end: usize) -> Option<usize> {
    let rest = match search::<Parts<PARTS, ANY_CASE>>(parts, text, start, end) {
        Found::At(place) => return Some(place),
        Found::TooMuch(place) => return find_slowly::<ANY_CASE>(text, parts, place + 1, end),
        Found::Nowhere(rest) => rest,
    };
    if PARTS == 1 || rest >= end {
        return None;
    }
    // a part that is shorter than the reach of another one can be at the end of the text
    parts.iter().filter(|part| part.len() + rest <= text.len()).filter_map(|part| find_alone::<ANY_CASE>(text, part, rest, end)).min()
}

/// `find_parts` for one part.
#[inline(never)]
fn find_alone<const ANY_CASE: bool>(text: &[u8], part: &[u8], start: usize, end: usize) -> Option<usize> {
    find_parts::<1, ANY_CASE>(text, &[part], start, end)
}

/// `find_parts` for 3 or more parts.
#[inline(always)]
fn find_many<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    let shortest = parts.iter().fold(usize::MAX, |shortest, part| shortest.min(part.len()));
    if shortest > text.len() - start {
        return None;
    }
    let mut tables = ManyParts::<ANY_CASE> { parts, first: Tables::default(), second: Tables::default(), distance: 0 };
    tables.fill(shortest);
    match search::<&ManyParts<ANY_CASE>>(&tables, text, start, end) {
        Found::At(place) => Some(place),
        Found::TooMuch(place) => find_with_words(text, &tables, place + 1, end),
        Found::Nowhere(_) => None,
    }
}

/// `find_many` for a text that looks like the parts at many places. It compares the first 8 bytes of
/// a part as one word.
#[inline(never)]
fn find_with_words<const ANY_CASE: bool>(text: &[u8], tables: &ManyParts<ANY_CASE>, start: usize, end: usize) -> Option<usize> {
    // a word that is for no part has bytes that hardly any text has, so that few places look like it
    let unused = Group { words: [u64::MAX; 8], masks: [u64::MAX; 8] };
    let (mut one, mut many) = ([unused], Vec::new());
    let groups = if tables.parts.len() <= 8 {
        &mut one[..]
    } else {
        many.resize(tables.parts.len().div_ceil(8), unused);
        &mut many[..]
    };
    let mut long = 0;
    for (group, parts) in groups.iter_mut().zip(tables.parts.chunks(8)) {
        for (i, part) in parts.iter().enumerate() {
            group.words[i] = word_at::<ANY_CASE>(part, 0);
            group.masks[i] = u64::MAX >> (64 - 8 * part.len().min(8));
            long += if part.len() >= LONG { part.len() } else { 0 };
        }
    }
    match search::<&Words<ANY_CASE>>(&Words { tables, long, groups }, text, start, end) {
        Found::At(place) => Some(place),
        Found::TooMuch(place) => find_slowly::<ANY_CASE>(text, tables.parts, place + 1, end),
        Found::Nowhere(_) => None,
    }
}

/// `find_some` for a text that looks like the long parts almost everywhere. `memmem` takes linear
/// time for each window of the text. The first window has the size of the longest part, and the
/// next ones get larger, so that a part that is near is found without a look at much of the text.
#[cold]
#[inline(never)]
fn find_slowly<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    let in_one_case = |bytes| if ANY_CASE { Cow::Owned(<[u8]>::to_ascii_lowercase(bytes)) } else { Cow::Borrowed(bytes) };
    let (long, short): (Vec<&[u8]>, Vec<&[u8]>) = parts.iter().partition(|part| part.len() >= LONG);
    let long: Vec<Cow<[u8]>> = long.into_iter().map(in_one_case).collect();
    let longest = long.iter().fold(LONG, |longest, part| longest.max(part.len()));
    let (mut at, mut size) = (start, longest);
    while at < end {
        let limit = end.min(at + size);
        // the short parts are no work for the other searches, and they can make the window smaller
        let mut first = find_some::<ANY_CASE>(text, &short, at, limit).unwrap_or(limit);
        let window = in_one_case(&text[at..text.len().min(first + longest)]);
        for part in &long {
            // only a part that begins before the first one so far
            let there = &window[..window.len().min(first - at + part.len() - 1)];
            note_work(there.len() / 256);
            first = find_with_memmem(there, part).map_or(first, |place| at + place);
        }
        if first < limit {
            return Some(first);
        }
        at = limit;
        size *= 2;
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

/// The first place from `start` to `end` where a text has one of the parts, none of which is
/// empty. `start` is before `end`, which is inside of the text or at its end.
#[inline(always)]
fn find_some<const ANY_CASE: bool>(text: &[u8], parts: &[&[u8]], start: usize, end: usize) -> Option<usize> {
    if let Ok(part) = parts.try_into() {
        find_parts::<1, ANY_CASE>(text, part, start, end)
    } else if let Ok(both) = parts.try_into() {
        find_parts::<2, ANY_CASE>(text, both, start, end)
    } else if parts.is_empty() {
        None
    } else {
        find_many::<ANY_CASE>(text, parts, start, end)
    }
}

/// The first place at `start` or after it where a text has one of two parts. An empty one doesn't
/// count.
#[inline(always)]
fn find_either<const ANY_CASE: bool>(text: &[u8], one: &[u8], two: &[u8], start: usize) -> Option<usize> {
    let (part, end) = (if one.is_empty() { two } else { one }, text.len());
    if part.is_empty() || start >= end {
        None
    } else if one.is_empty() || two.is_empty() {
        find_parts::<1, ANY_CASE>(text, &[part], start, end)
    } else {
        find_parts::<2, ANY_CASE>(text, &[one, two], start, end)
    }
}

/// `find_either` for any number of parts.
#[inline(always)]
fn find_first<'a, const ANY_CASE: bool>(text: &[u8], parts: impl Iterator<Item = &'a [u8]>, start: usize) -> Option<usize> {
    let mut few: [&[u8]; 8] = [&[]; 8];
    let mut many = Vec::new();
    let mut count = 0;
    for part in parts.filter(|part| !part.is_empty()) {
        if let Some(slot) = few.get_mut(count) {
            *slot = part;
        } else {
            if many.is_empty() {
                many.reserve(64);
                many.extend(few);
            }
            many.push(part);
        }
        count += 1;
    }
    if start >= text.len() {
        return None;
    }
    find_some::<ANY_CASE>(text, if many.is_empty() { &few[..count] } else { &many }, start, text.len())
}

/// The first place at `start` or after it where a text has one of `members`.
#[inline(always)]
pub(crate) fn find_any_from(text: &[u8], members: &[u8], start: usize) -> Option<usize> {
    let rest = text.get(start..)?;
    let place = match *members {
        [] => None,
        [one] => find_byte(rest, one),
        [one, two] => find_member::<Members<2>>([one, two], rest),
        [one, two, three] => find_member::<Members<3>>([one, two, three], rest),
        [one, two, three, four] => find_member::<Members<4>>([one, two, three, four], rest),
        _ if members.len() <= 8 => {
            let mut tables = Tables::default();
            members.iter().enumerate().for_each(|(i, &member)| tables.add(member, i));
            find_member::<&ManyMembers>(&ManyMembers(tables), rest)
        }
        _ => {
            let mut is_member = [false; 256];
            members.iter().for_each(|&member| is_member[usize::from(member)] = true);
            rest.iter().position(|&byte| is_member[usize::from(byte)])
        }
    };
    place.map(|at| start + at)
}

/// The first place where a text has one of the members.
#[inline(always)]
fn find_member<W: Wanted>(members: W::Source, text: &[u8]) -> Option<usize> {
    match search::<W>(members, text, 0, text.len()) {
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
    let find = |text: &[u8], first: &[u8], second: &[u8]| {
        let (second, start) = (if one == two { &[] } else { second }, start.max(0) as usize);
        if any_case == 0 { find_either::<false>(text, first, second, start) } else { find_either::<true>(text, first, second, start) }
    };
    // SAFETY: the helper checks each handle.
    place_or_minus_one(unsafe { with_bytes3(text, one, two, find) }.flatten())
}

/// `pith_bytes_index_of_alt_pair_from` for the parts of a `List[Bytes]`.
///
/// # Safety
/// `text` is a `Bytes` handle and `parts` a list handle, or they are garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_multi_from(text: i64, parts: i64, start: i64, any_case: i64) -> i64 {
    // SAFETY: the helpers check each handle.
    place_or_minus_one(unsafe { with_bytes(text, |text| find_first_of_list(text, parts, start, any_case)) }.flatten())
}

/// The first place at `start` or after it where a text has a part of a list, or -1. An empty
/// part doesn't count.
///
/// # Safety
/// `text` is null or a string, and `parts` is a list handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_multi_from(text: *const i8, parts: i64, start: i64) -> i64 {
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
            let (parts, start) = (list.values8.iter().filter_map(bytes_of), start.max(0) as usize);
            if any_case == 0 { find_first::<false>(text, parts, start) } else { find_first::<true>(text, parts, start) }
        })
    }
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// What the searches of this thread told `note_work`.
        pub static WORK: Cell<usize> = const { Cell::new(0) };
        /// Whether searches do what they would on a CPU without AVX2.
        pub static WITHOUT_AVX2: Cell<bool> = const { Cell::new(false) };
    }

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
            WITHOUT_AVX2.set(round % 2 == 0);
            let kinds = [2, 5, 13][round % 3];
            let (count, size, start) = (texts.below(300), texts.below(24), texts.below(100));
            let text = texts.text(count, kinds);
            let part = if texts.below(2) == 0 || count < 100 { texts.text(size, kinds) } else { text[count - size..].to_vec() };
            let expected = (start..=count).find(|&at| text[at..].starts_with(&part));
            assert_eq!(find_from(&text, &part, start), expected, "{text:?} {part:?} {start}");
            let members = &BYTES[12 - texts.below(12)..];
            let expected_any = (start..count).find(|&at| members.contains(&text[at]));
            assert_eq!(find_any_from(&text, members, start), expected_any, "{text:?} {members:?} {start}");
            found += usize::from(expected.is_some());
        }
        assert!((10_000..50_000).contains(&found), "{found} of the texts have the part");
    }

    fn check_parts<const ANY_CASE: bool>(texts: &mut Texts, round: usize) -> bool {
        let kinds = [2, 6, 13][round % 3];
        let count = [20, 100, 700][texts.below(3)];
        // every second text repeats a few bytes, and looks like its long parts at many places
        let text = if round / 2 % 2 == 0 { texts.text(count, kinds) } else { [texts.text(7, kinds)].concat().repeat(count / 7) };
        let parts: Vec<Vec<u8>> = (0..[1, 2, 4, 9, 40][texts.below(5)])
            .map(|_| {
                let size = [3, 9, 60, 300][texts.below(4)];
                let size = texts.below(size);
                if texts.below(3) == 0 || text.len() < size + 100 {
                    return texts.text(size.min(60), kinds);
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
        let parts: Vec<&[u8]> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        if !parts.is_empty() && start < text.len() {
            // the same up to some place, and what is left to `memmem`
            let end = start + 1 + texts.below(text.len() - start);
            let expected = expected.filter(|&at| at < end);
            assert_eq!(find_some::<ANY_CASE>(&text, &parts, start, end), expected, "{text:?} {parts:?} {start} {end}");
            assert_eq!(find_slowly::<ANY_CASE>(&text, &parts, start, end), expected, "{text:?} {parts:?} {start} {end}");
        }
        expected.is_some()
    }

    #[test]
    fn several_parts_agree_with_a_simple_loop() {
        let mut texts = Texts(3);
        let mut found = 0;
        for round in 0..60_000 {
            WITHOUT_AVX2.set(round % 5 < 2);
            found += usize::from(if round % 2 == 0 { check_parts::<false>(&mut texts, round) } else { check_parts::<true>(&mut texts, round) });
        }
        assert!((12_000..48_000).contains(&found), "{found} of the texts have a part");
    }

    /// Checks what a search finds, and that it takes at most `limit` pieces of work.
    fn check_work(text: &[u8], parts: &[&[u8]], any_case: bool, expected: Option<usize>, limit: usize) {
        WORK.set(0);
        let parts = parts.iter().copied();
        let found = if any_case { find_first::<true>(text, parts, 0) } else { find_first::<false>(text, parts, 0) };
        assert_eq!(found, expected);
        assert!(WORK.get() <= limit, "{} pieces of work, and not {limit}", WORK.get());
    }

    #[test]
    fn a_long_part_that_almost_fits_at_many_places_takes_linear_work() {
        // both ends of the part are at every tenth place, and its middle is at none of them. the
        // comparisons at all of them would be 20 million pieces of work for each search
        let mut text = b"aaaaaaaaac".repeat(100_000);
        let mut part = text[..50_000].to_vec();
        part[25_000] = b'b';
        let limit = 2 * text.len();
        let other = b"not there".as_slice();
        let lists: [&[&[u8]]; 4] = [&[&part], &[&part, other], &[other, other, &part], &[&part, other, other, other, other, other, other, other, other]];
        for parts in lists {
            check_work(&text, parts, false, None, limit);
            check_work(&text, parts, true, None, limit);
        }
        let place = text.len() - part.len();
        text[place..].copy_from_slice(&part.to_ascii_uppercase());
        for parts in lists {
            check_work(&text, parts, false, None, limit);
            check_work(&text, parts, true, Some(place), limit);
        }
    }

    #[test]
    fn a_search_for_long_parts_does_not_look_far_after_the_first_one() {
        // one part almost fits at every tenth place, and the other one is there 400 times. with a
        // look at the rest of the text for each of them, this would be 16 million pieces of work
        let row = b"aaaaaaaaac".repeat(1500);
        let text = [&row[..], b"z"].concat().repeat(400);
        let (mut wrong, right) = (row[..6000].to_vec(), [&row[..6000], b"z"].concat());
        wrong[5000] = b'b';
        let find_all = |find: fn(&[u8], &[&[u8]], usize) -> Option<usize>| {
            WORK.set(0);
            let places = std::iter::successors(find(&text, &[&wrong, &right], 0), |place| find(&text, &[&wrong, &right], place + 1));
            assert_eq!(places.count(), 400);
            assert!(WORK.get() < 2 * text.len(), "{} pieces of work", WORK.get());
        };
        find_all(|text, parts, start| find_first::<false>(text, parts.iter().copied(), start));
        find_all(|text, parts, start| find_first::<true>(text, parts.iter().copied(), start));
    }

    #[test]
    fn the_last_unlike_byte_agrees_with_a_simple_loop() {
        for (first, cases, others) in [(b'-', 0, *b"a\x0d"), (b'm', 0x20, *b"n-"), (b'm', 0, *b"M\0")] {
            for size in 1..=NEAR_THE_END + 9 {
                for at in 1..=size {
                    for other in others {
                        let mut part = vec![first; size];
                        if at < size {
                            part[at] = other;
                        }
                        part[size / 2] &= !cases;
                        let near = size.saturating_sub(NEAR_THE_END)..size;
                        let simple = near.rev().find(|&at| part[at] | cases != first);
                        assert_eq!(last_unlike(&part, first, cases), simple, "{part:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn no_place_in_a_row_of_one_byte_looks_like_a_part_with_another_one() {
        let text = vec![b'a'; 10_000];
        let long = [&text[..900], b"b", &text[..30]].concat();
        for any_case in [false, true] {
            check_work(&text, &[b"aaaabaaa"], any_case, None, 0);
            check_work(&text, &[&long], any_case, None, 0);
            check_work(&text, &[&long, b"aba"], any_case, None, 0);
            check_work(&text, &[b"abca", b"acab", b"abbb"], any_case, None, 0);
            check_work(&text, &[b"aba", b"aca", b"ada"], any_case, None, 0);
            check_work(&text, &[b"aabaaa", b"aacaa", b"aadaaaaa", &long[898..]], any_case, None, 0);
        }
    }

    #[test]
    fn many_parts_that_almost_fit_everywhere_are_compared_at_a_few_places_only() {
        // each part has its other byte somewhere else, so that every place looks like most of them
        let text = [vec![b'a'; 10_000], b"zz".to_vec()].concat();
        let mut parts: Vec<Vec<u8>> = (0..40).map(|i| [vec![b'a'; i % 7 + 1], vec![b'A' + i as u8 % 26], vec![b'a'; 7]].concat()).collect();
        parts.retain(|part| !part.contains(&b'A'));
        parts.push(b"zz".to_vec());
        let parts: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        for any_case in [false, true] {
            check_work(&text, &parts, any_case, Some(10_000), 11_000);
        }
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
