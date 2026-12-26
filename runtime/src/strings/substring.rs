//! substring search shared by the c-string primitives.
//!
//! `contains`, `index_of`, `replace` and `split` used to compare a
//! needle-length slice at every position of the haystack, which is a
//! `bcmp` call per byte of haystack whether or not that byte could start a
//! match. on the std pipeline that made `pith_cstring_contains` alone 10.5
//! percent of the workload by self instruction count, and on the event
//! ledger `pith_string_split_to_list` was 10.9 percent (#1099).
//!
//! the search is libc's `memmem`. two candidates were measured against the
//! naive loop on `bench/substring_search.pith`, the std pipeline and the
//! event ledger: `memchr` for the needle's first byte followed by a compare
//! of the rest, and `memmem`. on the shapes the workloads have (a one-byte
//! delimiter or quote in a field of a few dozen bytes) the two are within
//! 40 instructions of each other per call and both are 3 to 20 times
//! cheaper than the naive loop; on the std pipeline as a whole `memmem`
//! reads 0.6 percent fewer instructions. where they part is the long
//! haystack: a 7-byte needle absent from 4000 bytes costs `memmem` 8.4k
//! instructions and the first-byte scan 25.6k, and a haystack made of the
//! needle's first byte costs it 72k against 262k, since the first-byte
//! scan then compares the needle at every position, exactly as the naive
//! loop did. `memmem` has no such cliff, and it is the one that stays.
//! docs/performance.md has the per-cell numbers.
//!
//! on x86_64 a haystack of 32 bytes or more now goes through a packed-pair
//! prefilter first, the method Rust's own `str::find` and the memchr crate
//! use: sixteen positions at a time are tested for the needle's first byte
//! and, at the right distance, its last byte, with SSE2 (part of the x86_64
//! baseline), and only positions where both match are compared in full.
//! that tests the 7-byte needle whose first byte is common at sixteen
//! positions per step instead of following each first byte, and the
//! adversarial haystack of the needle's first byte produces no candidates
//! at all, since its last byte differs. a haystack that does produce many
//! false candidates hands the rest of the search to `memmem`, so the old
//! cliff stays closed. a one-byte needle is `memchr`.

use std::ffi::c_void;

/// the first position at or after `start` where `needle` occurs in
/// `haystack`. an empty needle matches at `start` when `start` is within
/// the haystack (its end included), which is what the callers' old loops
/// did; a needle longer than the remaining haystack never matches.
pub fn find_from(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    let h_len = haystack.len();
    let n_len = needle.len();
    if start > h_len {
        return None;
    }
    if n_len == 0 {
        return Some(start);
    }
    if h_len - start < n_len {
        return None;
    }
    let rest = &haystack[start..];
    if n_len == 1 {
        // SAFETY: `memchr` reads only within `rest`'s valid length `rest.len()`.
        let found =
            unsafe { libc::memchr(rest.as_ptr() as *const c_void, needle[0] as i32, rest.len()) };
        return if found.is_null() {
            None
        } else {
            Some(start + (found as usize - rest.as_ptr() as usize))
        };
    }
    #[cfg(target_arch = "x86_64")]
    if rest.len() >= PAIR_MIN_HAYSTACK {
        return packed_pair(rest, needle).map(|at| start + at);
    }
    memmem(rest, needle).map(|at| start + at)
}

/// libc's `memmem` over two non-empty slices, as an offset into `haystack`.
fn memmem(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    // SAFETY: `memmem` reads only within the lengths of the two valid slices.
    let found = unsafe {
        libc::memmem(
            haystack.as_ptr() as *const c_void,
            haystack.len(),
            needle.as_ptr() as *const c_void,
            needle.len(),
        )
    };
    if found.is_null() {
        None
    } else {
        Some(found as usize - haystack.as_ptr() as usize)
    }
}

/// below this many bytes the prefilter's setup costs more than it saves
#[cfg(target_arch = "x86_64")]
const PAIR_MIN_HAYSTACK: usize = 32;

/// the packed-pair prefilter described at the top of the module, for a
/// needle of two bytes or more and a haystack at least as long. returns the
/// first match as an offset into `haystack`.
#[cfg(target_arch = "x86_64")]
fn packed_pair(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let second = pair_second_offset(needle);
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 availability was just verified on this CPU.
        return unsafe { packed_pair_avx2::<false>(haystack, needle, second, memmem) };
    }
    // SAFETY: SSE2 is part of the x86_64 baseline.
    unsafe { packed_pair_sse2::<false>(haystack, needle, second, memmem) }
}

/// Choose the second prefilter byte offset in `needle` (always in `1..needle.len()`).
/// Prefers the last byte, stepping back one slot if the first and last bytes match
/// (e.g. `"timeout"`) so runs of a single repeated byte produce fewer false hits.
#[inline(always)]
pub(crate) fn pair_second_offset_case(needle: &[u8], ascii_case: bool) -> usize {
    let last = needle.len() - 1;
    let same = |a: u8, b: u8| {
        if ascii_case {
            a.eq_ignore_ascii_case(&b)
        } else {
            a == b
        }
    };
    if last >= 2 && same(needle[last], needle[0]) && !same(needle[last - 1], needle[0]) {
        last - 1
    } else {
        last
    }
}

/// Exact-byte variant of [`pair_second_offset_case`].
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn pair_second_offset(needle: &[u8]) -> usize {
    pair_second_offset_case(needle, false)
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn fold_byte_params(b: u8) -> (u8, u8) {
    if b.is_ascii_alphabetic() {
        (0x20, b | 0x20)
    } else {
        (0x00, b)
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn packed_pair_eq<const ASCII_CASE: bool>(a: &[u8], b: &[u8]) -> bool {
    if ASCII_CASE {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(crate) fn packed_pair_avx2<const ASCII_CASE: bool>(
    haystack: &[u8],
    needle: &[u8],
    second: usize,
    mut fallback: impl FnMut(&[u8], &[u8]) -> Option<usize>,
) -> Option<usize> {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
        _mm256_or_si256, _mm256_set1_epi8,
    };
    let n_len = needle.len();
    let last = n_len - 1;
    let Some(end) = (haystack.len() - last).checked_sub(32) else {
        return packed_pair_sse2::<ASCII_CASE>(haystack, needle, second, fallback);
    };
    let (m0_b, t0_b) = if ASCII_CASE {
        fold_byte_params(needle[0])
    } else {
        (0, needle[0])
    };
    let (m1_b, t1_b) = if ASCII_CASE {
        fold_byte_params(needle[second])
    } else {
        (0, needle[second])
    };
    let m0 = _mm256_set1_epi8(m0_b as i8);
    let t0 = _mm256_set1_epi8(t0_b as i8);
    let m1 = _mm256_set1_epi8(m1_b as i8);
    let t1 = _mm256_set1_epi8(t1_b as i8);
    let ptr = haystack.as_ptr();
    let mut misses = 0usize;
    let mut at = 0usize;

    let cmp_block = |off: usize| -> __m256i {
        // SAFETY: Caller ensures `off + second + 32 <= haystack.len()`.
        let (a, b) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(off) as *const __m256i),
                _mm256_loadu_si256(ptr.add(off + second) as *const __m256i),
            )
        };
        let (eq0, eq1) = if ASCII_CASE {
            (
                _mm256_cmpeq_epi8(_mm256_or_si256(a, m0), t0),
                _mm256_cmpeq_epi8(_mm256_or_si256(b, m1), t1),
            )
        } else {
            (_mm256_cmpeq_epi8(a, t0), _mm256_cmpeq_epi8(b, t1))
        };
        _mm256_and_si256(eq0, eq1)
    };

    while at + 32 <= end {
        let c0 = cmp_block(at);
        let c1 = cmp_block(at + 32);
        if _mm256_movemask_epi8(_mm256_or_si256(c0, c1)) != 0 {
            let mut m0_mask = _mm256_movemask_epi8(c0) as u32;
            while m0_mask != 0 {
                let pos = at + m0_mask.trailing_zeros() as usize;
                if packed_pair_eq::<ASCII_CASE>(&haystack[pos..pos + n_len], needle) {
                    return Some(pos);
                }
                misses += 1;
                m0_mask &= m0_mask - 1;
            }
            let mut m1_mask = _mm256_movemask_epi8(c1) as u32;
            while m1_mask != 0 {
                let pos = at + 32 + m1_mask.trailing_zeros() as usize;
                if packed_pair_eq::<ASCII_CASE>(&haystack[pos..pos + n_len], needle) {
                    return Some(pos);
                }
                misses += 1;
                m1_mask &= m1_mask - 1;
            }
            if misses > 64 + (at + 64) / 8 {
                return fallback(&haystack[at + 64..], needle).map(|found| at + 64 + found);
            }
        }
        at += 64;
    }
    while at <= end {
        let mut mask = _mm256_movemask_epi8(cmp_block(at)) as u32;
        if mask != 0 {
            while mask != 0 {
                let pos = at + mask.trailing_zeros() as usize;
                if packed_pair_eq::<ASCII_CASE>(&haystack[pos..pos + n_len], needle) {
                    return Some(pos);
                }
                misses += 1;
                mask &= mask - 1;
            }
            if misses > 64 + (at + 32) / 8 {
                return fallback(&haystack[at + 32..], needle).map(|found| at + 32 + found);
            }
        }
        at += 32;
    }
    let total_starts = end + 32;
    if at < total_starts {
        let skip = at - end;
        let mut mask = (_mm256_movemask_epi8(cmp_block(end)) as u32) >> skip;
        while mask != 0 {
            let pos = at + mask.trailing_zeros() as usize;
            if packed_pair_eq::<ASCII_CASE>(&haystack[pos..pos + n_len], needle) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
pub(crate) fn packed_pair_sse2<const ASCII_CASE: bool>(
    haystack: &[u8],
    needle: &[u8],
    second: usize,
    mut fallback: impl FnMut(&[u8], &[u8]) -> Option<usize>,
) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128,
        _mm_set1_epi8,
    };
    let n_len = needle.len();
    let last = n_len - 1;
    // a start position `at` is tested when its sixteen-byte window, read
    // at `at` and at `at + last`, stays inside the haystack
    let Some(end) = (haystack.len() - last).checked_sub(16) else {
        return fallback(haystack, needle);
    };
    let (m0_b, t0_b) = if ASCII_CASE {
        fold_byte_params(needle[0])
    } else {
        (0, needle[0])
    };
    let (m1_b, t1_b) = if ASCII_CASE {
        fold_byte_params(needle[second])
    } else {
        (0, needle[second])
    };
    let m0 = _mm_set1_epi8(m0_b as i8);
    let t0 = _mm_set1_epi8(t0_b as i8);
    let m1 = _mm_set1_epi8(m1_b as i8);
    let t1 = _mm_set1_epi8(t1_b as i8);
    let ptr = haystack.as_ptr();
    // every false candidate costs a compare. once they outnumber one per
    // eight bytes scanned (after a small allowance), the haystack is the
    // kind the fallback handles better, and it takes over from where we are.
    let mut misses = 0usize;
    let mut at = 0usize;

    let cmp_mask = |off: usize| -> u32 {
        // SAFETY: Caller ensures `off + second + 16 <= haystack.len()`.
        let (a, b) = unsafe {
            (
                _mm_loadu_si128(ptr.add(off) as *const __m128i),
                _mm_loadu_si128(ptr.add(off + second) as *const __m128i),
            )
        };
        let (eq0, eq1) = if ASCII_CASE {
            (
                _mm_cmpeq_epi8(_mm_or_si128(a, m0), t0),
                _mm_cmpeq_epi8(_mm_or_si128(b, m1), t1),
            )
        } else {
            (_mm_cmpeq_epi8(a, t0), _mm_cmpeq_epi8(b, t1))
        };
        _mm_movemask_epi8(_mm_and_si128(eq0, eq1)) as u32
    };

    while at <= end {
        let mut mask = cmp_mask(at);
        if mask != 0 {
            while mask != 0 {
                let pos = at + mask.trailing_zeros() as usize;
                if packed_pair_eq::<ASCII_CASE>(&haystack[pos..pos + n_len], needle) {
                    return Some(pos);
                }
                misses += 1;
                mask &= mask - 1;
            }
            if misses > 64 + (at + 16) / 8 {
                return fallback(&haystack[at + 16..], needle).map(|found| at + 16 + found);
            }
        }
        at += 16;
    }
    let total_starts = end + 16;
    if at < total_starts {
        let skip = at - end;
        let mut mask = cmp_mask(end) >> skip;
        while mask != 0 {
            let pos = at + mask.trailing_zeros() as usize;
            if packed_pair_eq::<ASCII_CASE>(&haystack[pos..pos + n_len], needle) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
    }
    None
}

/// the first position where `needle` occurs in `haystack`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    find_from(haystack, needle, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
        if start > haystack.len() {
            return None;
        }
        if needle.is_empty() {
            return Some(start);
        }
        if haystack.len() - start < needle.len() {
            return None;
        }
        (start..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
    }

    #[test]
    fn empty_needle_matches_at_start() {
        assert_eq!(find(b"", b""), Some(0));
        assert_eq!(find(b"abc", b""), Some(0));
        assert_eq!(find_from(b"abc", b"", 3), Some(3));
        assert_eq!(find_from(b"abc", b"", 4), None);
    }

    #[test]
    fn needle_longer_than_haystack_never_matches() {
        assert_eq!(find(b"", b"a"), None);
        assert_eq!(find(b"ab", b"abc"), None);
        assert_eq!(find_from(b"abcd", b"cde", 2), None);
    }

    #[test]
    fn needle_at_either_end() {
        assert_eq!(find(b"needle in a haystack", b"needle"), Some(0));
        assert_eq!(find(b"a haystack ends in a needle", b"needle"), Some(21));
        assert_eq!(find(b"x", b"x"), Some(0));
        assert_eq!(find(b"abc", b"abc"), Some(0));
        assert_eq!(find(b"abc", b"c"), Some(2));
    }

    #[test]
    fn repeated_first_bytes() {
        assert_eq!(find(b"aaaaaaab", b"ab"), Some(6));
        assert_eq!(find(b"aaaaaaaa", b"ab"), None);
        assert_eq!(find(b"aaaa", b"aa"), Some(0));
        assert_eq!(find_from(b"aaaa", b"aa", 1), Some(1));
        assert_eq!(find_from(b"aaaa", b"aa", 3), None);
    }

    #[test]
    fn shared_prefix_with_an_earlier_non_match() {
        assert_eq!(find(b"abcabd", b"abd"), Some(3));
        assert_eq!(find(b"ababac", b"abac"), Some(2));
        assert_eq!(find(b"ababab", b"abac"), None);
        assert_eq!(find(b"xxabcxxabcdxx", b"abcd"), Some(7));
    }

    #[test]
    fn non_ascii_bytes() {
        let hay = "héllo wörld".as_bytes();
        assert_eq!(find(hay, "ö".as_bytes()), Some(8));
        assert_eq!(find(hay, "wörld".as_bytes()), Some(7));
        assert_eq!(find(hay, &[0xff]), None);
        assert_eq!(find(&[0x00, 0xff, 0xfe], &[0xff, 0xfe]), Some(1));
    }

    #[test]
    fn start_past_the_end_is_none() {
        assert_eq!(find_from(b"abc", b"a", 3), None);
        assert_eq!(find_from(b"abc", b"a", 100), None);
        assert_eq!(find_from(b"abca", b"a", 1), Some(3));
    }

    // a small generator with no dependency: xorshift over a seed, so the
    // pairs are the same on every run and a failure names its inputs.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u64) -> usize {
            (self.next() % n) as usize
        }
    }

    #[test]
    fn long_haystacks_through_the_prefilter() {
        // every match position across a window boundary, and every needle
        // length up to past one window, on a haystack long enough for the
        // vector loop, its tail and the memmem fallback
        let filler = b"lorem ipsum dolor sit amet consectetur s ".repeat(30);
        for n_len in [2usize, 3, 7, 15, 16, 17, 33] {
            let needle: Vec<u8> = (0..n_len).map(|i| b'A' + (i % 26) as u8).collect();
            for at in 0..80 {
                let mut hay = filler[..200].to_vec();
                if at + n_len <= hay.len() {
                    hay[at..at + n_len].copy_from_slice(&needle);
                }
                assert_eq!(find(&hay, &needle), naive(&hay, &needle, 0), "len {n_len} at {at}");
                assert_eq!(find_from(&hay, &needle, 5), naive(&hay, &needle, 5));
            }
            assert_eq!(find(&filler, &needle), None);
        }
        // a common first byte with no match, and the repeated-byte haystack
        // whose candidates all fail on the last byte
        assert_eq!(find(&filler, b"sitting"), None);
        let mut runs = vec![b'a'; 4000];
        assert_eq!(find(&runs, b"aaaaaab"), None);
        runs[3990] = b'b';
        assert_eq!(find(&runs, b"aaaaaab"), Some(3984));
        // many false candidates: every first and last byte matches, so the
        // search falls back to memmem part way and must still find the end
        let mut pairs = b"ab".repeat(2000);
        pairs.extend_from_slice(b"aXb");
        assert_eq!(find(&pairs, b"aXb"), Some(4000));
        assert_eq!(find(&pairs, b"aab"), None);
        // repeated-endpoint needles (`needle[0] == needle[last]`) across AVX2/SSE2 boundaries
        for h_len in 32..=170 {
            let mut hay = vec![b't'; h_len];
            for needle in [b"timeout".as_slice(), b"aa".as_slice(), b"aba".as_slice()] {
                assert_eq!(find(&hay, needle), naive(&hay, needle, 0));
                for pos in [0usize, 1, 15, 16, 31, 32, 63, 64, h_len.saturating_sub(needle.len())] {
                    if pos + needle.len() <= h_len {
                        hay[pos..pos + needle.len()].copy_from_slice(needle);
                        assert_eq!(find(&hay, needle), naive(&hay, needle, 0), "h={h_len} pos={pos}");
                        #[cfg(target_arch = "x86_64")]
                        assert_eq!(
                            unsafe {
                                packed_pair_sse2::<false>(
                                    &hay,
                                    needle,
                                    pair_second_offset(needle),
                                    memmem,
                                )
                            },
                            naive(&hay, needle, 0),
                            "sse2 h={h_len} pos={pos}"
                        );
                        hay[pos..pos + needle.len()].fill(b't');
                    }
                }
            }
        }
    }

    #[test]
    fn matches_the_naive_search_on_generated_pairs() {
        // a small alphabet so repeats and shared prefixes are common, with
        // bytes above 0x7f in it so the search is exercised on non-ascii.
        let alphabet: [u8; 6] = [b'a', b'b', b'c', 0xc3, 0xa9, 0xff];
        let mut rng = Rng(0x9e3779b97f4a7c15);
        let mut pairs = 0usize;
        let mut hits = 0usize;
        for _ in 0..4000 {
            let h_len = rng.below(160);
            let haystack: Vec<u8> = (0..h_len).map(|_| alphabet[rng.below(6)]).collect();
            let n_len = rng.below(20);
            // half the needles are cut from the haystack so most of them hit
            let needle: Vec<u8> = if rng.below(2) == 0 && n_len <= h_len && h_len > 0 {
                let at = rng.below((h_len - n_len + 1) as u64);
                haystack[at..at + n_len].to_vec()
            } else {
                (0..n_len).map(|_| alphabet[rng.below(6)]).collect()
            };
            let start = rng.below((h_len + 2) as u64);
            let expected = naive(&haystack, &needle, start);
            let actual = find_from(&haystack, &needle, start);
            assert_eq!(
                actual, expected,
                "haystack {haystack:?} needle {needle:?} start {start}"
            );
            assert_eq!(find(&haystack, &needle), naive(&haystack, &needle, 0));
            pairs += 1;
            if expected.is_some() {
                hits += 1;
            }
        }
        assert_eq!(pairs, 4000);
        assert!(
            hits > 1000,
            "only {hits} of {pairs} pairs matched; the generator is off"
        );
    }
}
