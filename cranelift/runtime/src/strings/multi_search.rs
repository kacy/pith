//! Multi-needle and ASCII case-insensitive SIMD substring search.
//!
//! Provides:
//! - 1-needle ASCII case-folded packed-pair search (`find_ascii_case_from`)
//! - 2-needle packed-pair prefilter (`find_alt_pair_bytes`)
//! - 3..=8 needle 2-byte / 1-byte Slim Teddy (`find_multi_bytes`) with
//!   `[u64; 256]` fallback for larger needle sets or targets without `pshufb`
//! - Runtime FFI entry points for `Bytes` and `String` (`CString`) haystacks.

use crate::bytes::{with_bytes, with_bytes3, with_bytes_obj};
use crate::collections::list::{with_list_ref_handle, ListTypeTag};
use crate::ffi_util::with_cstr_bytes;
use crate::strings::search::find_any_byte;
use crate::strings::substring::{find_from as find_exact_from, pair_second_offset_case};

/// Return `(or_mask, target)` for branchless byte matching:
/// - When `ascii_case && b.is_ascii_alphabetic()`, returns `(0x20, b | 0x20)` so
///   `(x | 0x20) == (b | 0x20)` matches ONLY `b.to_ascii_lowercase()` and
///   `b.to_ascii_uppercase()` with zero false positives.
/// - Otherwise returns `(0x00, b)` so `(x | 0x00) == b` is exact equality.
#[inline(always)]
fn fold_params(b: u8, ascii_case: bool) -> (u8, u8) {
    if ascii_case && b.is_ascii_alphabetic() {
        (0x20, b | 0x20)
    } else {
        (0x00, b)
    }
}

#[inline(always)]
fn matches_at(hay: &[u8], pos: usize, needle: &[u8], ascii_case: bool) -> bool {
    let nlen = needle.len();
    if pos + nlen > hay.len() {
        return false;
    }
    let slice = &hay[pos..pos + nlen];
    if ascii_case {
        slice.eq_ignore_ascii_case(needle)
    } else {
        slice == needle
    }
}

#[inline(always)]
fn find_single(hay: &[u8], needle: &[u8], start: usize, ascii_case: bool) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    if ascii_case {
        find_ascii_case_from(hay, needle, start)
    } else {
        find_exact_from(hay, needle, start)
    }
}

// ============================================================================
// 1-needle ASCII case-insensitive search (packed-pair AVX2 / SSE2 / NEON)
// ============================================================================

/// First offset at or after `start` where `needle` matches `hay` under ASCII
/// case-insensitive comparison, or `None` when absent or when `needle` is empty.
pub(crate) fn find_ascii_case_from(hay: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || start > hay.len() || hay.len() - start < nlen {
        return None;
    }
    if nlen == 1 {
        let rest = &hay[start..];
        let b0 = needle[0];
        if b0.is_ascii_alphabetic() {
            let pair = [b0 | 0x20, b0 & !0x20];
            return find_any_byte(rest, &pair).map(|rel| start + rel);
        }
        return find_exact_from(hay, needle, start);
    }
    let rest = &hay[start..];
    let second = pair_second_offset_case(needle, true);
    #[cfg(target_arch = "x86_64")]
    {
        if rest.len() >= 32 + second && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just verified on this CPU,
            // `needle.len() >= 2`, and `rest.len() >= 32 + second`.
            return unsafe { packed_pair_case_avx2(rest, needle, second) }.map(|rel| start + rel);
        }
        if rest.len() >= 16 + second {
            // SAFETY: SSE2 is part of the x86_64 baseline, `needle.len() >= 2`,
            // and `rest.len() >= 16 + second`.
            return unsafe { packed_pair_case_sse2(rest, needle, second) }.map(|rel| start + rel);
        }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        if rest.len() >= 16 + second {
            // SAFETY: NEON is mandatory on AArch64, `needle.len() >= 2`,
            // and `rest.len() >= 16 + second`.
            return unsafe { packed_pair_case_neon(rest, needle, second) }.map(|rel| start + rel);
        }
    }
    find_ascii_case_scalar(rest, needle).map(|rel| start + rel)
}

fn find_ascii_case_scalar(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || hay.len() < nlen {
        return None;
    }
    let search_limit = hay.len() - nlen + 1;
    let b0 = needle[0];
    let mut pos = 0usize;
    if b0.is_ascii_alphabetic() {
        let pair = [b0 | 0x20, b0 & !0x20];
        while pos < search_limit {
            let rel = find_any_byte(&hay[pos..search_limit], &pair)?;
            let cand = pos + rel;
            if hay[cand..cand + nlen].eq_ignore_ascii_case(needle) {
                return Some(cand);
            }
            pos = cand + 1;
        }
    } else {
        while pos < search_limit {
            let cand = find_exact_from(&hay[..search_limit], &needle[..1], pos)?;
            if hay[cand..cand + nlen].eq_ignore_ascii_case(needle) {
                return Some(cand);
            }
            pos = cand + 1;
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn packed_pair_case_avx2(hay: &[u8], needle: &[u8], second: usize) -> Option<usize> {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
        _mm256_or_si256, _mm256_set1_epi8,
    };
    let nlen = needle.len();
    let last = nlen - 1;
    let Some(end) = (hay.len() - last).checked_sub(32) else {
        return if hay.len() >= 16 + second {
            packed_pair_case_sse2(hay, needle, second)
        } else {
            find_ascii_case_scalar(hay, needle)
        };
    };
    let (m0_b, t0_b) = fold_params(needle[0], true);
    let (m1_b, t1_b) = fold_params(needle[second], true);
    let m0 = _mm256_set1_epi8(m0_b as i8);
    let t0 = _mm256_set1_epi8(t0_b as i8);
    let m1 = _mm256_set1_epi8(m1_b as i8);
    let t1 = _mm256_set1_epi8(t1_b as i8);
    let ptr = hay.as_ptr();
    let mut misses = 0usize;
    let mut at = 0usize;

    let cmp_block = |off: usize| -> __m256i {
        // SAFETY: Caller ensures `off + second + 32 <= hay.len()`.
        let (a, b) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(off) as *const __m256i),
                _mm256_loadu_si256(ptr.add(off + second) as *const __m256i),
            )
        };
        let eq0 = _mm256_cmpeq_epi8(_mm256_or_si256(a, m0), t0);
        let eq1 = _mm256_cmpeq_epi8(_mm256_or_si256(b, m1), t1);
        _mm256_and_si256(eq0, eq1)
    };

    while at + 32 <= end {
        let c0 = cmp_block(at);
        let c1 = cmp_block(at + 32);
        if _mm256_movemask_epi8(_mm256_or_si256(c0, c1)) != 0 {
            let mut mask0 = _mm256_movemask_epi8(c0) as u32;
            while mask0 != 0 {
                let pos = at + mask0.trailing_zeros() as usize;
                if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                    return Some(pos);
                }
                misses += 1;
                mask0 &= mask0 - 1;
            }
            let mut mask1 = _mm256_movemask_epi8(c1) as u32;
            while mask1 != 0 {
                let pos = at + 32 + mask1.trailing_zeros() as usize;
                if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                    return Some(pos);
                }
                misses += 1;
                mask1 &= mask1 - 1;
            }
            if misses > 64 + (at + 64) / 8 {
                return find_ascii_case_scalar(&hay[at + 64..], needle).map(|f| at + 64 + f);
            }
        }
        at += 64;
    }
    while at <= end {
        let mut mask = _mm256_movemask_epi8(cmp_block(at)) as u32;
        if mask != 0 {
            while mask != 0 {
                let pos = at + mask.trailing_zeros() as usize;
                if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                    return Some(pos);
                }
                misses += 1;
                mask &= mask - 1;
            }
            if misses > 64 + (at + 32) / 8 {
                return find_ascii_case_scalar(&hay[at + 32..], needle).map(|f| at + 32 + f);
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
            if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn packed_pair_case_sse2(hay: &[u8], needle: &[u8], second: usize) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128,
        _mm_set1_epi8,
    };
    let nlen = needle.len();
    let last = nlen - 1;
    let Some(end) = (hay.len() - last).checked_sub(16) else {
        return find_ascii_case_scalar(hay, needle);
    };
    let (m0_b, t0_b) = fold_params(needle[0], true);
    let (m1_b, t1_b) = fold_params(needle[second], true);
    let m0 = _mm_set1_epi8(m0_b as i8);
    let t0 = _mm_set1_epi8(t0_b as i8);
    let m1 = _mm_set1_epi8(m1_b as i8);
    let t1 = _mm_set1_epi8(t1_b as i8);
    let ptr = hay.as_ptr();
    let mut misses = 0usize;
    let mut at = 0usize;

    let cmp_mask = |off: usize| -> u32 {
        // SAFETY: Caller ensures `off + second + 16 <= hay.len()`.
        let (a, b) = unsafe {
            (
                _mm_loadu_si128(ptr.add(off) as *const __m128i),
                _mm_loadu_si128(ptr.add(off + second) as *const __m128i),
            )
        };
        let eq0 = _mm_cmpeq_epi8(_mm_or_si128(a, m0), t0);
        let eq1 = _mm_cmpeq_epi8(_mm_or_si128(b, m1), t1);
        _mm_movemask_epi8(_mm_and_si128(eq0, eq1)) as u32
    };

    while at <= end {
        let mut mask = cmp_mask(at);
        if mask != 0 {
            while mask != 0 {
                let pos = at + mask.trailing_zeros() as usize;
                if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                    return Some(pos);
                }
                misses += 1;
                mask &= mask - 1;
            }
            if misses > 64 + (at + 16) / 8 {
                return find_ascii_case_scalar(&hay[at + 16..], needle).map(|f| at + 16 + f);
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
            if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
    }
    None
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn packed_pair_case_neon(hay: &[u8], needle: &[u8], second: usize) -> Option<usize> {
    use crate::strings::search::neon_movemask_nibble;
    use std::arch::aarch64::{
        uint8x16_t, vandq_u8, vceqq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8, vorrq_u8,
    };
    let nlen = needle.len();
    let last = nlen - 1;
    let Some(end) = (hay.len() - last).checked_sub(16) else {
        return find_ascii_case_scalar(hay, needle);
    };
    let (m0_b, t0_b) = fold_params(needle[0], true);
    let (m1_b, t1_b) = fold_params(needle[second], true);
    let m0 = vdupq_n_u8(m0_b);
    let t0 = vdupq_n_u8(t0_b);
    let m1 = vdupq_n_u8(m1_b);
    let t1 = vdupq_n_u8(t1_b);
    let ptr = hay.as_ptr();
    let mut misses = 0usize;
    let mut at = 0usize;

    let cmp_block = |off: usize| -> uint8x16_t {
        // SAFETY: Caller ensures `off + second + 16 <= hay.len()`.
        let (a, b) = unsafe { (vld1q_u8(ptr.add(off)), vld1q_u8(ptr.add(off + second))) };
        let eq0 = vceqq_u8(vorrq_u8(a, m0), t0);
        let eq1 = vceqq_u8(vorrq_u8(b, m1), t1);
        vandq_u8(eq0, eq1)
    };

    while at <= end {
        let c = cmp_block(at);
        if vmaxvq_u8(c) != 0 {
            // SAFETY: `c` contains `0x00`/`0xFF` lanes.
            let mut mask = unsafe { neon_movemask_nibble(c) };
            while mask != 0 {
                let lane = (mask.trailing_zeros() / 4) as usize;
                let pos = at + lane;
                if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                    return Some(pos);
                }
                misses += 1;
                mask &= !(0xFu64 << (lane * 4));
            }
            if misses > 64 + (at + 16) / 8 {
                return find_ascii_case_scalar(&hay[at + 16..], needle).map(|f| at + 16 + f);
            }
        }
        at += 16;
    }
    let total_starts = end + 16;
    if at < total_starts {
        let skip = at - end;
        let c = cmp_block(end);
        if vmaxvq_u8(c) != 0 {
            // SAFETY: `c` contains `0x00`/`0xFF` lanes; `1 <= skip < 16`.
            let mut mask = unsafe { neon_movemask_nibble(c) } & !((1u64 << (skip * 4)) - 1);
            while mask != 0 {
                let lane = (mask.trailing_zeros() / 4) as usize;
                let pos = end + lane;
                if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
                    return Some(pos);
                }
                mask &= !(0xFu64 << (lane * 4));
            }
        }
    }
    None
}

// ============================================================================
// 2-needle packed-pair alternation search (AVX2 / SSE2 / NEON / fallback)
// ============================================================================

/// First offset at or after `start` where either `a` or `b` occurs in `hay`
/// (returning the leftmost match across both needles), or `None`. Empty needles
/// are ignored; if both are empty, returns `None`.
pub(crate) fn find_alt_pair_bytes(
    hay: &[u8],
    a: &[u8],
    b: &[u8],
    start: usize,
    ascii_case: bool,
) -> Option<usize> {
    if a.is_empty() {
        return find_single(hay, b, start, ascii_case);
    }
    if b.is_empty() {
        return find_single(hay, a, start, ascii_case);
    }
    if start >= hay.len() {
        return None;
    }
    let rest = &hay[start..];
    let min_len = a.len().min(b.len());
    if rest.len() < min_len {
        return None;
    }
    if a.len() == 1 && b.len() == 1 {
        let mut set = [0u8; 4];
        let mut slen = 0usize;
        for &ch in &[a[0], b[0]] {
            if ascii_case && ch.is_ascii_alphabetic() {
                set[slen] = ch | 0x20;
                slen += 1;
                set[slen] = ch & !0x20;
                slen += 1;
            } else {
                set[slen] = ch;
                slen += 1;
            }
        }
        return find_any_byte(rest, &set[..slen]).map(|rel| start + rel);
    }

    let sec_a = if a.len() >= 2 {
        pair_second_offset_case(a, ascii_case)
    } else {
        0
    };
    let sec_b = if b.len() >= 2 {
        pair_second_offset_case(b, ascii_case)
    } else {
        0
    };
    let max_sec = sec_a.max(sec_b);

    #[cfg(target_arch = "x86_64")]
    {
        if rest.len() >= 32 + max_sec && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just verified on this CPU,
            // both needles are non-empty, and `rest.len() >= 32 + max_sec`.
            return unsafe { alt_pair_avx2(rest, a, b, sec_a, sec_b, ascii_case) }
                .map(|rel| start + rel);
        }
        if rest.len() >= 16 + max_sec {
            // SAFETY: SSE2 is part of the x86_64 baseline,
            // both needles are non-empty, and `rest.len() >= 16 + max_sec`.
            return unsafe { alt_pair_sse2(rest, a, b, sec_a, sec_b, ascii_case) }
                .map(|rel| start + rel);
        }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        if rest.len() >= 16 + max_sec {
            // SAFETY: NEON is mandatory on AArch64,
            // both needles are non-empty, and `rest.len() >= 16 + max_sec`.
            return unsafe { alt_pair_neon(rest, a, b, sec_a, sec_b, ascii_case) }
                .map(|rel| start + rel);
        }
    }
    find_alt_pair_fallback(rest, a, b, ascii_case).map(|rel| start + rel)
}

fn find_alt_pair_fallback(hay: &[u8], a: &[u8], b: &[u8], ascii_case: bool) -> Option<usize> {
    let ha = find_single(hay, a, 0, ascii_case);
    let hb = match ha {
        Some(0) => return Some(0),
        Some(pa) => {
            // Any earlier match of `b` must start strictly before `pa`, so it ends
            // at or before `(pa - 1) + b.len()`.
            let bound = (pa - 1).saturating_add(b.len()).min(hay.len());
            find_single(&hay[..bound], b, 0, ascii_case)
        }
        None => find_single(hay, b, 0, ascii_case),
    };
    match (ha, hb) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

#[inline(always)]
fn scan_alt_pair_tail(
    hay: &[u8],
    from: usize,
    a: &[u8],
    b: &[u8],
    ascii_case: bool,
) -> Option<usize> {
    let mut pos = from;
    while pos < hay.len() {
        if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
            return Some(pos);
        }
        pos += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn alt_pair_avx2(
    hay: &[u8],
    a: &[u8],
    b: &[u8],
    sec_a: usize,
    sec_b: usize,
    ascii_case: bool,
) -> Option<usize> {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
        _mm256_or_si256, _mm256_set1_epi8,
    };
    let max_sec = sec_a.max(sec_b);
    let end = hay.len() - max_sec - 32;
    let ptr = hay.as_ptr();

    let (ma0_b, ta0_b) = fold_params(a[0], ascii_case);
    let (ma1_b, ta1_b) = fold_params(a[sec_a], ascii_case);
    let (mb0_b, tb0_b) = fold_params(b[0], ascii_case);
    let (mb1_b, tb1_b) = fold_params(b[sec_b], ascii_case);

    let ma0 = _mm256_set1_epi8(ma0_b as i8);
    let ta0 = _mm256_set1_epi8(ta0_b as i8);
    let ma1 = _mm256_set1_epi8(ma1_b as i8);
    let ta1 = _mm256_set1_epi8(ta1_b as i8);
    let mb0 = _mm256_set1_epi8(mb0_b as i8);
    let tb0 = _mm256_set1_epi8(tb0_b as i8);
    let mb1 = _mm256_set1_epi8(mb1_b as i8);
    let tb1 = _mm256_set1_epi8(tb1_b as i8);
    let same_sec = sec_a == sec_b;

    let cmp_block = |off: usize| -> __m256i {
        // SAFETY: Caller ensures `off + max_sec + 32 <= hay.len()`.
        let v0 = unsafe { _mm256_loadu_si256(ptr.add(off) as *const __m256i) };
        let va1 = if sec_a == 0 {
            v0
        } else {
            // SAFETY: `off + sec_a + 32 <= off + max_sec + 32 <= hay.len()`.
            unsafe { _mm256_loadu_si256(ptr.add(off + sec_a) as *const __m256i) }
        };
        let vb1 = if same_sec {
            va1
        } else if sec_b == 0 {
            v0
        } else {
            // SAFETY: `off + sec_b + 32 <= off + max_sec + 32 <= hay.len()`.
            unsafe { _mm256_loadu_si256(ptr.add(off + sec_b) as *const __m256i) }
        };
        let ca = if ascii_case {
            _mm256_and_si256(
                _mm256_cmpeq_epi8(_mm256_or_si256(v0, ma0), ta0),
                _mm256_cmpeq_epi8(_mm256_or_si256(va1, ma1), ta1),
            )
        } else {
            _mm256_and_si256(_mm256_cmpeq_epi8(v0, ta0), _mm256_cmpeq_epi8(va1, ta1))
        };
        let cb = if ascii_case {
            _mm256_and_si256(
                _mm256_cmpeq_epi8(_mm256_or_si256(v0, mb0), tb0),
                _mm256_cmpeq_epi8(_mm256_or_si256(vb1, mb1), tb1),
            )
        } else {
            _mm256_and_si256(_mm256_cmpeq_epi8(v0, tb0), _mm256_cmpeq_epi8(vb1, tb1))
        };
        _mm256_or_si256(ca, cb)
    };

    let mut misses = 0usize;
    let mut at = 0usize;
    while at + 32 <= end {
        let c0 = cmp_block(at);
        let c1 = cmp_block(at + 32);
        if _mm256_movemask_epi8(_mm256_or_si256(c0, c1)) != 0 {
            let mut m0 = _mm256_movemask_epi8(c0) as u32;
            while m0 != 0 {
                let pos = at + m0.trailing_zeros() as usize;
                if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                    return Some(pos);
                }
                misses += 1;
                m0 &= m0 - 1;
            }
            let mut m1 = _mm256_movemask_epi8(c1) as u32;
            while m1 != 0 {
                let pos = at + 32 + m1.trailing_zeros() as usize;
                if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                    return Some(pos);
                }
                misses += 1;
                m1 &= m1 - 1;
            }
            if misses > 64 + (at + 64) / 8 {
                return find_alt_pair_fallback(&hay[at + 64..], a, b, ascii_case)
                    .map(|f| at + 64 + f);
            }
        }
        at += 64;
    }
    while at <= end {
        let mut mask = _mm256_movemask_epi8(cmp_block(at)) as u32;
        if mask != 0 {
            while mask != 0 {
                let pos = at + mask.trailing_zeros() as usize;
                if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                    return Some(pos);
                }
                misses += 1;
                mask &= mask - 1;
            }
            if misses > 64 + (at + 32) / 8 {
                return find_alt_pair_fallback(&hay[at + 32..], a, b, ascii_case)
                    .map(|f| at + 32 + f);
            }
        }
        at += 32;
    }
    let vec_covered = end + 32;
    if at < vec_covered {
        let skip = at - end;
        let mut mask = (_mm256_movemask_epi8(cmp_block(end)) as u32) >> skip;
        while mask != 0 {
            let pos = at + mask.trailing_zeros() as usize;
            if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
    }
    // Check remaining `max_sec` tail positions where the shorter needle may still fit.
    scan_alt_pair_tail(hay, vec_covered, a, b, ascii_case)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn alt_pair_sse2(
    hay: &[u8],
    a: &[u8],
    b: &[u8],
    sec_a: usize,
    sec_b: usize,
    ascii_case: bool,
) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128,
        _mm_set1_epi8,
    };
    let max_sec = sec_a.max(sec_b);
    let end = hay.len() - max_sec - 16;
    let ptr = hay.as_ptr();

    let (ma0_b, ta0_b) = fold_params(a[0], ascii_case);
    let (ma1_b, ta1_b) = fold_params(a[sec_a], ascii_case);
    let (mb0_b, tb0_b) = fold_params(b[0], ascii_case);
    let (mb1_b, tb1_b) = fold_params(b[sec_b], ascii_case);

    let ma0 = _mm_set1_epi8(ma0_b as i8);
    let ta0 = _mm_set1_epi8(ta0_b as i8);
    let ma1 = _mm_set1_epi8(ma1_b as i8);
    let ta1 = _mm_set1_epi8(ta1_b as i8);
    let mb0 = _mm_set1_epi8(mb0_b as i8);
    let tb0 = _mm_set1_epi8(tb0_b as i8);
    let mb1 = _mm_set1_epi8(mb1_b as i8);
    let tb1 = _mm_set1_epi8(tb1_b as i8);
    let same_sec = sec_a == sec_b;

    let cmp_mask = |off: usize| -> u32 {
        // SAFETY: Caller ensures `off + max_sec + 16 <= hay.len()`.
        let v0 = unsafe { _mm_loadu_si128(ptr.add(off) as *const __m128i) };
        let va1 = if sec_a == 0 {
            v0
        } else {
            // SAFETY: `off + sec_a + 16 <= hay.len()`.
            unsafe { _mm_loadu_si128(ptr.add(off + sec_a) as *const __m128i) }
        };
        let vb1 = if same_sec {
            va1
        } else if sec_b == 0 {
            v0
        } else {
            // SAFETY: `off + sec_b + 16 <= hay.len()`.
            unsafe { _mm_loadu_si128(ptr.add(off + sec_b) as *const __m128i) }
        };
        let ca = if ascii_case {
            _mm_and_si128(
                _mm_cmpeq_epi8(_mm_or_si128(v0, ma0), ta0),
                _mm_cmpeq_epi8(_mm_or_si128(va1, ma1), ta1),
            )
        } else {
            _mm_and_si128(_mm_cmpeq_epi8(v0, ta0), _mm_cmpeq_epi8(va1, ta1))
        };
        let cb = if ascii_case {
            _mm_and_si128(
                _mm_cmpeq_epi8(_mm_or_si128(v0, mb0), tb0),
                _mm_cmpeq_epi8(_mm_or_si128(vb1, mb1), tb1),
            )
        } else {
            _mm_and_si128(_mm_cmpeq_epi8(v0, tb0), _mm_cmpeq_epi8(vb1, tb1))
        };
        _mm_movemask_epi8(_mm_or_si128(ca, cb)) as u32
    };

    let mut misses = 0usize;
    let mut at = 0usize;
    while at <= end {
        let mut mask = cmp_mask(at);
        if mask != 0 {
            while mask != 0 {
                let pos = at + mask.trailing_zeros() as usize;
                if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                    return Some(pos);
                }
                misses += 1;
                mask &= mask - 1;
            }
            if misses > 64 + (at + 16) / 8 {
                return find_alt_pair_fallback(&hay[at + 16..], a, b, ascii_case)
                    .map(|f| at + 16 + f);
            }
        }
        at += 16;
    }
    let vec_covered = end + 16;
    if at < vec_covered {
        let skip = at - end;
        let mut mask = cmp_mask(end) >> skip;
        while mask != 0 {
            let pos = at + mask.trailing_zeros() as usize;
            if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
    }
    scan_alt_pair_tail(hay, vec_covered, a, b, ascii_case)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn alt_pair_neon(
    hay: &[u8],
    a: &[u8],
    b: &[u8],
    sec_a: usize,
    sec_b: usize,
    ascii_case: bool,
) -> Option<usize> {
    use crate::strings::search::neon_movemask_nibble;
    use std::arch::aarch64::{
        uint8x16_t, vandq_u8, vceqq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8, vorrq_u8,
    };
    let max_sec = sec_a.max(sec_b);
    let end = hay.len() - max_sec - 16;
    let ptr = hay.as_ptr();

    let (ma0_b, ta0_b) = fold_params(a[0], ascii_case);
    let (ma1_b, ta1_b) = fold_params(a[sec_a], ascii_case);
    let (mb0_b, tb0_b) = fold_params(b[0], ascii_case);
    let (mb1_b, tb1_b) = fold_params(b[sec_b], ascii_case);

    let ma0 = vdupq_n_u8(ma0_b);
    let ta0 = vdupq_n_u8(ta0_b);
    let ma1 = vdupq_n_u8(ma1_b);
    let ta1 = vdupq_n_u8(ta1_b);
    let mb0 = vdupq_n_u8(mb0_b);
    let tb0 = vdupq_n_u8(tb0_b);
    let mb1 = vdupq_n_u8(mb1_b);
    let tb1 = vdupq_n_u8(tb1_b);
    let same_sec = sec_a == sec_b;

    let cmp_block = |off: usize| -> uint8x16_t {
        // SAFETY: Caller ensures `off + max_sec + 16 <= hay.len()`.
        let v0 = unsafe { vld1q_u8(ptr.add(off)) };
        let va1 = if sec_a == 0 {
            v0
        } else {
            // SAFETY: `off + sec_a + 16 <= hay.len()`.
            unsafe { vld1q_u8(ptr.add(off + sec_a)) }
        };
        let vb1 = if same_sec {
            va1
        } else if sec_b == 0 {
            v0
        } else {
            // SAFETY: `off + sec_b + 16 <= hay.len()`.
            unsafe { vld1q_u8(ptr.add(off + sec_b)) }
        };
        let ca = if ascii_case {
            vandq_u8(
                vceqq_u8(vorrq_u8(v0, ma0), ta0),
                vceqq_u8(vorrq_u8(va1, ma1), ta1),
            )
        } else {
            vandq_u8(vceqq_u8(v0, ta0), vceqq_u8(va1, ta1))
        };
        let cb = if ascii_case {
            vandq_u8(
                vceqq_u8(vorrq_u8(v0, mb0), tb0),
                vceqq_u8(vorrq_u8(vb1, mb1), tb1),
            )
        } else {
            vandq_u8(vceqq_u8(v0, tb0), vceqq_u8(vb1, tb1))
        };
        vorrq_u8(ca, cb)
    };

    let mut misses = 0usize;
    let mut at = 0usize;
    while at <= end {
        let c = cmp_block(at);
        if vmaxvq_u8(c) != 0 {
            // SAFETY: `c` contains `0x00`/`0xFF` lanes.
            let mut mask = unsafe { neon_movemask_nibble(c) };
            while mask != 0 {
                let lane = (mask.trailing_zeros() / 4) as usize;
                let pos = at + lane;
                if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                    return Some(pos);
                }
                misses += 1;
                mask &= !(0xFu64 << (lane * 4));
            }
            if misses > 64 + (at + 16) / 8 {
                return find_alt_pair_fallback(&hay[at + 16..], a, b, ascii_case)
                    .map(|f| at + 16 + f);
            }
        }
        at += 16;
    }
    let vec_covered = end + 16;
    if at < vec_covered {
        let skip = at - end;
        let c = cmp_block(end);
        if vmaxvq_u8(c) != 0 {
            // SAFETY: `c` contains `0x00`/`0xFF` lanes; `1 <= skip < 16`.
            let mut mask = unsafe { neon_movemask_nibble(c) } & !((1u64 << (skip * 4)) - 1);
            while mask != 0 {
                let lane = (mask.trailing_zeros() / 4) as usize;
                let pos = end + lane;
                if matches_at(hay, pos, a, ascii_case) || matches_at(hay, pos, b, ascii_case) {
                    return Some(pos);
                }
                mask &= !(0xFu64 << (lane * 4));
            }
        }
    }
    scan_alt_pair_tail(hay, vec_covered, a, b, ascii_case)
}

// ============================================================================
// 3..=8 needle Slim Teddy (2-byte / 1-byte) + [u64; 256] fallback
// ============================================================================

/// First offset at or after `start` where ANY non-empty needle in `needles`
/// occurs in `hay` (returning the leftmost byte offset across all needles), or `None`.
pub(crate) fn find_multi_bytes(
    hay: &[u8],
    needles: &[&[u8]],
    start: usize,
    ascii_case: bool,
) -> Option<usize> {
    // Filter out empty needles on the stack when <= 8 needles (zero heap alloc).
    let mut stack_buf: [&[u8]; 8] = [&[]; 8];
    let mut heap_buf: Vec<&[u8]>;
    let active: &[&[u8]] = if needles.len() <= 8 {
        let mut count = 0usize;
        for &n in needles {
            if !n.is_empty() {
                stack_buf[count] = n;
                count += 1;
            }
        }
        &stack_buf[..count]
    } else {
        heap_buf = Vec::new();
        for &n in needles {
            if !n.is_empty() {
                heap_buf.push(n);
            }
        }
        &heap_buf[..]
    };

    match active.len() {
        0 => return None,
        1 => return find_single(hay, active[0], start, ascii_case),
        2 => return find_alt_pair_bytes(hay, active[0], active[1], start, ascii_case),
        _ => {}
    }

    if start >= hay.len() {
        return None;
    }
    let rest = &hay[start..];
    let mut min_len = usize::MAX;
    for &n in active {
        if n.len() < min_len {
            min_len = n.len();
        }
    }
    if rest.len() < min_len {
        return None;
    }

    if active.len() <= 8 {
        let use_two_byte = min_len >= 2;
        #[cfg(target_arch = "x86_64")]
        {
            if use_two_byte {
                if rest.len() >= 33 && std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: AVX2 verified, `active.len() in 3..=8`, all needles `len >= 2`, `rest.len() >= 33`.
                    return unsafe { teddy2_avx2(rest, active, ascii_case) }.map(|rel| start + rel);
                }
                if rest.len() >= 17 && std::arch::is_x86_feature_detected!("ssse3") {
                    // SAFETY: SSSE3 verified, `active.len() in 3..=8`, all needles `len >= 2`, `rest.len() >= 17`.
                    return unsafe { teddy2_ssse3(rest, active, ascii_case) }
                        .map(|rel| start + rel);
                }
            } else {
                if rest.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: AVX2 verified, `active.len() in 3..=8`, `rest.len() >= 32`.
                    return unsafe { teddy1_avx2(rest, active, ascii_case) }.map(|rel| start + rel);
                }
                if rest.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                    // SAFETY: SSSE3 verified, `active.len() in 3..=8`, `rest.len() >= 16`.
                    return unsafe { teddy1_ssse3(rest, active, ascii_case) }
                        .map(|rel| start + rel);
                }
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            if use_two_byte {
                if rest.len() >= 17 {
                    // SAFETY: NEON mandatory on AArch64, `active.len() in 3..=8`, all needles `len >= 2`, `rest.len() >= 17`.
                    return unsafe { teddy2_neon(rest, active, ascii_case) }.map(|rel| start + rel);
                }
            } else if rest.len() >= 16 {
                // SAFETY: NEON mandatory on AArch64, `active.len() in 3..=8`, `rest.len() >= 16`.
                return unsafe { teddy1_neon(rest, active, ascii_case) }.map(|rel| start + rel);
            }
        }
    }

    find_multi_table_fallback(rest, active, ascii_case).map(|rel| start + rel)
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
#[inline(always)]
fn add_teddy_byte(lo: &mut [u8; 16], hi: &mut [u8; 16], b: u8, bit: u8, ascii_case: bool) {
    if ascii_case && b.is_ascii_alphabetic() {
        let lower = b | 0x20;
        let upper = b & !0x20;
        // Both cases share the identical low nibble (`0x20` only flips bit 1 of the high nibble),
        // so populating both high nibbles produces zero false positives.
        lo[(lower & 0x0F) as usize] |= bit;
        hi[(lower >> 4) as usize] |= bit;
        hi[(upper >> 4) as usize] |= bit;
    } else {
        lo[(b & 0x0F) as usize] |= bit;
        hi[(b >> 4) as usize] |= bit;
    }
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
#[inline(always)]
fn build_teddy1_luts(needles: &[&[u8]], ascii_case: bool) -> ([u8; 16], [u8; 16]) {
    let mut lo0 = [0u8; 16];
    let mut hi0 = [0u8; 16];
    for (i, n) in needles.iter().take(8).enumerate() {
        add_teddy_byte(&mut lo0, &mut hi0, n[0], 1u8 << i, ascii_case);
    }
    (lo0, hi0)
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
#[inline(always)]
fn build_teddy2_luts(
    needles: &[&[u8]],
    ascii_case: bool,
) -> ([u8; 16], [u8; 16], [u8; 16], [u8; 16]) {
    let mut lo0 = [0u8; 16];
    let mut hi0 = [0u8; 16];
    let mut lo1 = [0u8; 16];
    let mut hi1 = [0u8; 16];
    for (i, n) in needles.iter().take(8).enumerate() {
        let bit = 1u8 << i;
        add_teddy_byte(&mut lo0, &mut hi0, n[0], bit, ascii_case);
        add_teddy_byte(&mut lo1, &mut hi1, n[1], bit, ascii_case);
    }
    (lo0, hi0, lo1, hi1)
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
#[inline(always)]
fn verify_teddy_lane(
    hay: &[u8],
    pos: usize,
    mut bits: u8,
    needles: &[&[u8]],
    ascii_case: bool,
) -> bool {
    while bits != 0 {
        let idx = bits.trailing_zeros() as usize;
        if idx < needles.len() && matches_at(hay, pos, needles[idx], ascii_case) {
            return true;
        }
        bits &= bits - 1;
    }
    false
}

/// 2-byte Slim Teddy on AVX2 (`hay.len() >= 33`, `needles.len() in 3..=8`, all `len >= 2`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn teddy2_avx2(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_cmpeq_epi8,
        _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi8,
        _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_testz_si256, _mm_loadu_si128,
    };
    let (lo0_a, hi0_a, lo1_a, hi1_a) = build_teddy2_luts(needles, ascii_case);
    // SAFETY: All four LUT arrays are 16-byte stack arrays.
    let (lo0, hi0, lo1, hi1) = unsafe {
        (
            _mm256_broadcastsi128_si256(_mm_loadu_si128(lo0_a.as_ptr() as *const __m128i)),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(hi0_a.as_ptr() as *const __m128i)),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(lo1_a.as_ptr() as *const __m128i)),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(hi1_a.as_ptr() as *const __m128i)),
        )
    };
    let nib_mask = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();
    let ptr = hay.as_ptr();
    let end = hay.len() - 1 - 32;

    let classify = |off: usize| -> __m256i {
        // SAFETY: Caller ensures `off + 33 <= hay.len()`, so both 32-byte loads stay in `hay`.
        let (v0, v1) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(off) as *const __m256i),
                _mm256_loadu_si256(ptr.add(off + 1) as *const __m256i),
            )
        };
        let m0 = _mm256_and_si256(
            _mm256_shuffle_epi8(lo0, _mm256_and_si256(v0, nib_mask)),
            _mm256_shuffle_epi8(hi0, _mm256_and_si256(_mm256_srli_epi16(v0, 4), nib_mask)),
        );
        let m1 = _mm256_and_si256(
            _mm256_shuffle_epi8(lo1, _mm256_and_si256(v1, nib_mask)),
            _mm256_shuffle_epi8(hi1, _mm256_and_si256(_mm256_srli_epi16(v1, 4), nib_mask)),
        );
        _mm256_and_si256(m0, m1)
    };

    let verify_vec = |off: usize, cand: __m256i, min_lane: usize| -> Option<usize> {
        let mut mask = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(cand, zero)) as u32);
        if min_lane > 0 {
            mask &= !((1u32 << min_lane) - 1);
        }
        if mask == 0 {
            return None;
        }
        let mut lanes = [0u8; 32];
        // SAFETY: `lanes` is a 32-byte writable stack array.
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, cand) };
        while mask != 0 {
            let lane = mask.trailing_zeros() as usize;
            let pos = off + lane;
            if verify_teddy_lane(hay, pos, lanes[lane], needles, ascii_case) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        None
    };

    let mut at = 0usize;
    while at + 32 <= end {
        let c0 = classify(at);
        let c1 = classify(at + 32);
        let any = _mm256_or_si256(c0, c1);
        if _mm256_testz_si256(any, any) == 0 {
            if let Some(pos) = verify_vec(at, c0, 0) {
                return Some(pos);
            }
            if let Some(pos) = verify_vec(at + 32, c1, 0) {
                return Some(pos);
            }
        }
        at += 64;
    }
    while at <= end {
        let c = classify(at);
        if _mm256_testz_si256(c, c) == 0 {
            if let Some(pos) = verify_vec(at, c, 0) {
                return Some(pos);
            }
        }
        at += 32;
    }
    let total_starts = end + 32; // == hay.len() - 1; all needles have len >= 2
    if at < total_starts {
        let skip = at - end;
        let c = classify(end);
        if _mm256_testz_si256(c, c) == 0 {
            return verify_vec(end, c, skip);
        }
    }
    None
}

/// 1-byte Slim Teddy on AVX2 (`hay.len() >= 32`, `needles.len() in 3..=8`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn teddy1_avx2(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_cmpeq_epi8,
        _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi8,
        _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_testz_si256, _mm_loadu_si128,
    };
    let (lo0_a, hi0_a) = build_teddy1_luts(needles, ascii_case);
    // SAFETY: Both LUT arrays are 16-byte stack arrays.
    let (lo0, hi0) = unsafe {
        (
            _mm256_broadcastsi128_si256(_mm_loadu_si128(lo0_a.as_ptr() as *const __m128i)),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(hi0_a.as_ptr() as *const __m128i)),
        )
    };
    let nib_mask = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();
    let ptr = hay.as_ptr();
    let end = hay.len() - 32;

    let classify = |off: usize| -> __m256i {
        // SAFETY: Caller ensures `off + 32 <= hay.len()`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(off) as *const __m256i) };
        _mm256_and_si256(
            _mm256_shuffle_epi8(lo0, _mm256_and_si256(v, nib_mask)),
            _mm256_shuffle_epi8(hi0, _mm256_and_si256(_mm256_srli_epi16(v, 4), nib_mask)),
        )
    };

    let verify_vec = |off: usize, cand: __m256i, min_lane: usize| -> Option<usize> {
        let mut mask = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(cand, zero)) as u32);
        if min_lane > 0 {
            mask &= !((1u32 << min_lane) - 1);
        }
        if mask == 0 {
            return None;
        }
        let mut lanes = [0u8; 32];
        // SAFETY: `lanes` is a 32-byte writable stack array.
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, cand) };
        while mask != 0 {
            let lane = mask.trailing_zeros() as usize;
            let pos = off + lane;
            if verify_teddy_lane(hay, pos, lanes[lane], needles, ascii_case) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        None
    };

    let mut at = 0usize;
    while at + 32 <= end {
        let c0 = classify(at);
        let c1 = classify(at + 32);
        let any = _mm256_or_si256(c0, c1);
        if _mm256_testz_si256(any, any) == 0 {
            if let Some(pos) = verify_vec(at, c0, 0) {
                return Some(pos);
            }
            if let Some(pos) = verify_vec(at + 32, c1, 0) {
                return Some(pos);
            }
        }
        at += 64;
    }
    while at <= end {
        let c = classify(at);
        if _mm256_testz_si256(c, c) == 0 {
            if let Some(pos) = verify_vec(at, c, 0) {
                return Some(pos);
            }
        }
        at += 32;
    }
    if at < hay.len() {
        let skip = at - end;
        let c = classify(end);
        if _mm256_testz_si256(c, c) == 0 {
            return verify_vec(end, c, skip);
        }
    }
    None
}

/// 2-byte Slim Teddy on SSSE3 (`hay.len() >= 17`, `needles.len() in 3..=8`, all `len >= 2`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
fn teddy2_ssse3(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
        _mm_setzero_si128, _mm_shuffle_epi8, _mm_srli_epi16, _mm_storeu_si128,
    };
    let (lo0_a, hi0_a, lo1_a, hi1_a) = build_teddy2_luts(needles, ascii_case);
    // SAFETY: All four LUT arrays are 16-byte stack arrays.
    let (lo0, hi0, lo1, hi1) = unsafe {
        (
            _mm_loadu_si128(lo0_a.as_ptr() as *const __m128i),
            _mm_loadu_si128(hi0_a.as_ptr() as *const __m128i),
            _mm_loadu_si128(lo1_a.as_ptr() as *const __m128i),
            _mm_loadu_si128(hi1_a.as_ptr() as *const __m128i),
        )
    };
    let nib_mask = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let ptr = hay.as_ptr();
    let end = hay.len() - 1 - 16;

    let check_at = |off: usize, min_lane: usize| -> Option<usize> {
        // SAFETY: Caller ensures `off + 17 <= hay.len()`.
        let (v0, v1) = unsafe {
            (
                _mm_loadu_si128(ptr.add(off) as *const __m128i),
                _mm_loadu_si128(ptr.add(off + 1) as *const __m128i),
            )
        };
        let m0 = _mm_and_si128(
            _mm_shuffle_epi8(lo0, _mm_and_si128(v0, nib_mask)),
            _mm_shuffle_epi8(hi0, _mm_and_si128(_mm_srli_epi16(v0, 4), nib_mask)),
        );
        let m1 = _mm_and_si128(
            _mm_shuffle_epi8(lo1, _mm_and_si128(v1, nib_mask)),
            _mm_shuffle_epi8(hi1, _mm_and_si128(_mm_srli_epi16(v1, 4), nib_mask)),
        );
        let cand = _mm_and_si128(m0, m1);
        let mut mask = (!(_mm_movemask_epi8(_mm_cmpeq_epi8(cand, zero)) as u32)) & 0xFFFF;
        if min_lane > 0 {
            mask &= !((1u32 << min_lane) - 1);
        }
        if mask == 0 {
            return None;
        }
        let mut lanes = [0u8; 16];
        // SAFETY: `lanes` is a 16-byte writable stack array.
        unsafe { _mm_storeu_si128(lanes.as_mut_ptr() as *mut __m128i, cand) };
        while mask != 0 {
            let lane = mask.trailing_zeros() as usize;
            let pos = off + lane;
            if verify_teddy_lane(hay, pos, lanes[lane], needles, ascii_case) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        None
    };

    let mut at = 0usize;
    while at <= end {
        if let Some(pos) = check_at(at, 0) {
            return Some(pos);
        }
        at += 16;
    }
    let total_starts = end + 16;
    if at < total_starts {
        return check_at(end, at - end);
    }
    None
}

/// 1-byte Slim Teddy on SSSE3 (`hay.len() >= 16`, `needles.len() in 3..=8`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
fn teddy1_ssse3(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
        _mm_setzero_si128, _mm_shuffle_epi8, _mm_srli_epi16, _mm_storeu_si128,
    };
    let (lo0_a, hi0_a) = build_teddy1_luts(needles, ascii_case);
    // SAFETY: Both LUT arrays are 16-byte stack arrays.
    let (lo0, hi0) = unsafe {
        (
            _mm_loadu_si128(lo0_a.as_ptr() as *const __m128i),
            _mm_loadu_si128(hi0_a.as_ptr() as *const __m128i),
        )
    };
    let nib_mask = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let ptr = hay.as_ptr();
    let end = hay.len() - 16;

    let check_at = |off: usize, min_lane: usize| -> Option<usize> {
        // SAFETY: Caller ensures `off + 16 <= hay.len()`.
        let v = unsafe { _mm_loadu_si128(ptr.add(off) as *const __m128i) };
        let cand = _mm_and_si128(
            _mm_shuffle_epi8(lo0, _mm_and_si128(v, nib_mask)),
            _mm_shuffle_epi8(hi0, _mm_and_si128(_mm_srli_epi16(v, 4), nib_mask)),
        );
        let mut mask = (!(_mm_movemask_epi8(_mm_cmpeq_epi8(cand, zero)) as u32)) & 0xFFFF;
        if min_lane > 0 {
            mask &= !((1u32 << min_lane) - 1);
        }
        if mask == 0 {
            return None;
        }
        let mut lanes = [0u8; 16];
        // SAFETY: `lanes` is a 16-byte writable stack array.
        unsafe { _mm_storeu_si128(lanes.as_mut_ptr() as *mut __m128i, cand) };
        while mask != 0 {
            let lane = mask.trailing_zeros() as usize;
            let pos = off + lane;
            if verify_teddy_lane(hay, pos, lanes[lane], needles, ascii_case) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        None
    };

    let mut at = 0usize;
    while at <= end {
        if let Some(pos) = check_at(at, 0) {
            return Some(pos);
        }
        at += 16;
    }
    if at < hay.len() {
        return check_at(end, at - end);
    }
    None
}

/// 2-byte Slim Teddy on AArch64 NEON (`hay.len() >= 17`, `needles.len() in 3..=8`, all `len >= 2`).
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn teddy2_neon(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    use crate::strings::search::neon_movemask_nibble;
    use std::arch::aarch64::{
        vandq_u8, vceqzq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8, vmvnq_u8, vqtbl1q_u8, vshrq_n_u8,
        vst1q_u8,
    };
    let (lo0_a, hi0_a, lo1_a, hi1_a) = build_teddy2_luts(needles, ascii_case);
    // SAFETY: All four LUT arrays are 16-byte stack arrays.
    let (lo0, hi0, lo1, hi1) = unsafe {
        (
            vld1q_u8(lo0_a.as_ptr()),
            vld1q_u8(hi0_a.as_ptr()),
            vld1q_u8(lo1_a.as_ptr()),
            vld1q_u8(hi1_a.as_ptr()),
        )
    };
    let nib_mask = vdupq_n_u8(0x0F);
    let ptr = hay.as_ptr();
    let end = hay.len() - 1 - 16;

    let check_at = |off: usize, min_lane: usize| -> Option<usize> {
        // SAFETY: Caller ensures `off + 17 <= hay.len()`.
        let (v0, v1) = unsafe { (vld1q_u8(ptr.add(off)), vld1q_u8(ptr.add(off + 1))) };
        let m0 = vandq_u8(
            vqtbl1q_u8(lo0, vandq_u8(v0, nib_mask)),
            vqtbl1q_u8(hi0, vshrq_n_u8(v0, 4)),
        );
        let m1 = vandq_u8(
            vqtbl1q_u8(lo1, vandq_u8(v1, nib_mask)),
            vqtbl1q_u8(hi1, vshrq_n_u8(v1, 4)),
        );
        let cand = vandq_u8(m0, m1);
        if vmaxvq_u8(cand) == 0 {
            return None;
        }
        // SAFETY: `vmvnq_u8(vceqzq_u8(cand))` produces `0x00`/`0xFF` lanes.
        let mut mask = unsafe { neon_movemask_nibble(vmvnq_u8(vceqzq_u8(cand))) };
        if min_lane > 0 {
            mask &= !((1u64 << (min_lane * 4)) - 1);
        }
        if mask == 0 {
            return None;
        }
        let mut lanes = [0u8; 16];
        // SAFETY: `lanes` is a 16-byte writable stack array.
        unsafe { vst1q_u8(lanes.as_mut_ptr(), cand) };
        while mask != 0 {
            let lane = (mask.trailing_zeros() / 4) as usize;
            let pos = off + lane;
            if verify_teddy_lane(hay, pos, lanes[lane], needles, ascii_case) {
                return Some(pos);
            }
            mask &= !(0xFu64 << (lane * 4));
        }
        None
    };

    let mut at = 0usize;
    while at <= end {
        if let Some(pos) = check_at(at, 0) {
            return Some(pos);
        }
        at += 16;
    }
    let total_starts = end + 16;
    if at < total_starts {
        return check_at(end, at - end);
    }
    None
}

/// 1-byte Slim Teddy on AArch64 NEON (`hay.len() >= 16`, `needles.len() in 3..=8`).
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn teddy1_neon(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    use crate::strings::search::neon_movemask_nibble;
    use std::arch::aarch64::{
        vandq_u8, vceqzq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8, vmvnq_u8, vqtbl1q_u8, vshrq_n_u8,
        vst1q_u8,
    };
    let (lo0_a, hi0_a) = build_teddy1_luts(needles, ascii_case);
    // SAFETY: Both LUT arrays are 16-byte stack arrays.
    let (lo0, hi0) = unsafe { (vld1q_u8(lo0_a.as_ptr()), vld1q_u8(hi0_a.as_ptr())) };
    let nib_mask = vdupq_n_u8(0x0F);
    let ptr = hay.as_ptr();
    let end = hay.len() - 16;

    let check_at = |off: usize, min_lane: usize| -> Option<usize> {
        // SAFETY: Caller ensures `off + 16 <= hay.len()`.
        let v = unsafe { vld1q_u8(ptr.add(off)) };
        let cand = vandq_u8(
            vqtbl1q_u8(lo0, vandq_u8(v, nib_mask)),
            vqtbl1q_u8(hi0, vshrq_n_u8(v, 4)),
        );
        if vmaxvq_u8(cand) == 0 {
            return None;
        }
        // SAFETY: `vmvnq_u8(vceqzq_u8(cand))` produces `0x00`/`0xFF` lanes.
        let mut mask = unsafe { neon_movemask_nibble(vmvnq_u8(vceqzq_u8(cand))) };
        if min_lane > 0 {
            mask &= !((1u64 << (min_lane * 4)) - 1);
        }
        if mask == 0 {
            return None;
        }
        let mut lanes = [0u8; 16];
        // SAFETY: `lanes` is a 16-byte writable stack array.
        unsafe { vst1q_u8(lanes.as_mut_ptr(), cand) };
        while mask != 0 {
            let lane = (mask.trailing_zeros() / 4) as usize;
            let pos = off + lane;
            if verify_teddy_lane(hay, pos, lanes[lane], needles, ascii_case) {
                return Some(pos);
            }
            mask &= !(0xFu64 << (lane * 4));
        }
        None
    };

    let mut at = 0usize;
    while at <= end {
        if let Some(pos) = check_at(at, 0) {
            return Some(pos);
        }
        at += 16;
    }
    if at < hay.len() {
        return check_at(end, at - end);
    }
    None
}

/// Portable first-byte bitmask fallback for `k > 8`, short haystacks, or CPUs
/// without `pshufb`/NEON. Uses a 256-entry `[u64; 256]` mask for `k <= 64`, and
/// a 256-bit first-byte filter for `k > 64`.
fn find_multi_table_fallback(hay: &[u8], needles: &[&[u8]], ascii_case: bool) -> Option<usize> {
    if needles.len() <= 64 {
        let mut table = [0u64; 256];
        for (i, &n) in needles.iter().enumerate() {
            let b0 = n[0];
            let bit = 1u64 << i;
            if ascii_case && b0.is_ascii_alphabetic() {
                table[(b0 | 0x20) as usize] |= bit;
                table[(b0 & !0x20) as usize] |= bit;
            } else {
                table[b0 as usize] |= bit;
            }
        }
        for (pos, &b) in hay.iter().enumerate() {
            let mut bits = table[b as usize];
            while bits != 0 {
                let idx = bits.trailing_zeros() as usize;
                if matches_at(hay, pos, needles[idx], ascii_case) {
                    return Some(pos);
                }
                bits &= bits - 1;
            }
        }
        return None;
    }

    let mut first_set = [0u64; 4];
    for &n in needles {
        let b0 = n[0];
        if ascii_case && b0.is_ascii_alphabetic() {
            let lo = b0 | 0x20;
            let hi = b0 & !0x20;
            first_set[(lo >> 6) as usize] |= 1u64 << (lo & 63);
            first_set[(hi >> 6) as usize] |= 1u64 << (hi & 63);
        } else {
            first_set[(b0 >> 6) as usize] |= 1u64 << (b0 & 63);
        }
    }
    for (pos, &b) in hay.iter().enumerate() {
        if (first_set[(b >> 6) as usize] >> (b & 63)) & 1 != 0 {
            for &n in needles {
                if matches_at(hay, pos, n, ascii_case) {
                    return Some(pos);
                }
            }
        }
    }
    None
}

// ============================================================================
// Runtime FFI exports
// ============================================================================

/// First byte offset at or after `start` where either `needle_a` or `needle_b`
/// occurs in `handle`, or -1 when absent or when any handle is invalid.
/// When `ascii_case != 0`, comparison folds ASCII letters case-insensitively.
///
/// # Safety
/// `handle`, `needle_a`, and `needle_b` must be valid `PithBytes` handles or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_alt_pair_from(
    handle: i64,
    needle_a: i64,
    needle_b: i64,
    start: i64,
    ascii_case: i64,
) -> i64 {
    let start_idx = start.max(0) as usize;
    let fold = ascii_case != 0;
    // SAFETY: All three handles are validated by `with_bytes3` before borrowing their slices.
    unsafe {
        with_bytes3(handle, needle_a, needle_b, |hay, a, b| {
            find_alt_pair_bytes(hay, a, b, start_idx, fold).map_or(-1, |idx| idx as i64)
        })
    }
    .unwrap_or(-1)
}

/// First byte offset at or after `start` where any `Bytes` element of `needles`
/// (`List[Bytes]`) occurs in `handle`, or -1 when absent or when handles/tags
/// are invalid. When `ascii_case != 0`, compares ASCII letters case-insensitively.
///
/// # Safety
/// `handle` must be a valid `PithBytes` handle or garbage; `needles` must be a
/// valid `List[Bytes]` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_index_of_multi_from(
    handle: i64,
    needles: i64,
    start: i64,
    ascii_case: i64,
) -> i64 {
    let start_idx = start.max(0) as usize;
    let fold = ascii_case != 0;
    // SAFETY: `handle` and `needles` are validated before borrowing their contents.
    unsafe {
        with_bytes(handle, |hay| {
            with_list_ref_handle(needles, |list| {
                if list.len() == 0 {
                    return -1;
                }
                if list.type_tag != ListTypeTag::Bytes || !list.uses_value_storage() {
                    return -1;
                }
                let raw_handles = &list.values8;
                if raw_handles.len() <= 8 {
                    let mut slices: [&[u8]; 8] = [&[]; 8];
                    for (i, &raw) in raw_handles.iter().enumerate() {
                        let Some((ptr, len)) = with_bytes_obj(raw, |b| (b.data_ptr, b.data_len))
                        else {
                            return -1;
                        };
                        // SAFETY: `raw` was just validated as a live immutable `PithBytes`
                        // retained by `needles` for the duration of this FFI call.
                        slices[i] = std::slice::from_raw_parts(ptr, len);
                    }
                    return find_multi_bytes(hay, &slices[..raw_handles.len()], start_idx, fold)
                        .map_or(-1, |idx| idx as i64);
                }
                let mut slices = Vec::new();
                if slices.try_reserve(raw_handles.len()).is_err() {
                    return -1;
                }
                for &raw in raw_handles {
                    let Some((ptr, len)) = with_bytes_obj(raw, |b| (b.data_ptr, b.data_len)) else {
                        return -1;
                    };
                    // SAFETY: `raw` was just validated as a live immutable `PithBytes`
                    // retained by `needles` for the duration of this FFI call.
                    slices.push(std::slice::from_raw_parts(ptr, len));
                }
                find_multi_bytes(hay, &slices, start_idx, fold).map_or(-1, |idx| idx as i64)
            })
            .unwrap_or(-1)
        })
    }
    .unwrap_or(-1)
}

/// First byte offset at or after `start` where any `String` element of `needles`
/// (`List[String]`) occurs in `haystack`, or -1 when absent or when handles/tags
/// are invalid.
///
/// # Safety
/// `haystack` must be null or a valid NUL-terminated C string; `needles` must be
/// a valid `List[String]` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_multi_from(
    haystack: *const i8,
    needles: i64,
    start: i64,
) -> i64 {
    let start_idx = start.max(0) as usize;
    // SAFETY: `haystack` is null or a valid C string; `needles` is validated via `with_list_ref_handle`.
    unsafe {
        with_cstr_bytes(haystack, |hay| {
            with_list_ref_handle(needles, |list| {
                if list.len() == 0 {
                    return -1;
                }
                if list.type_tag != ListTypeTag::String || !list.uses_value_storage() {
                    return -1;
                }
                let raw_handles = &list.values8;
                if raw_handles.len() <= 8 {
                    let mut slices: [&[u8]; 8] = [&[]; 8];
                    for (i, &raw) in raw_handles.iter().enumerate() {
                        let p = raw as *const i8;
                        if p.is_null() {
                            slices[i] = &[];
                        } else {
                            // SAFETY: `needles` is a `ListTypeTag::String` list owning valid C strings.
                            let len = crate::strings::cstr_len_fast(p);
                            slices[i] = std::slice::from_raw_parts(p as *const u8, len);
                        }
                    }
                    return find_multi_bytes(hay, &slices[..raw_handles.len()], start_idx, false)
                        .map_or(-1, |idx| idx as i64);
                }
                let mut slices: Vec<&[u8]> = Vec::new();
                if slices.try_reserve(raw_handles.len()).is_err() {
                    return -1;
                }
                for &raw in raw_handles {
                    let p = raw as *const i8;
                    if p.is_null() {
                        slices.push(&[]);
                    } else {
                        // SAFETY: `needles` is a `ListTypeTag::String` list owning valid C strings.
                        let len = crate::strings::cstr_len_fast(p);
                        slices.push(std::slice::from_raw_parts(p as *const u8, len));
                    }
                }
                find_multi_bytes(hay, &slices, start_idx, false).map_or(-1, |idx| idx as i64)
            })
            .unwrap_or(-1)
        })
    }
    .unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_multi(hay: &[u8], needles: &[&[u8]], start: usize, ascii_case: bool) -> Option<usize> {
        if start >= hay.len() {
            return None;
        }
        for pos in start..hay.len() {
            for &n in needles {
                if !n.is_empty() && matches_at(hay, pos, n, ascii_case) {
                    return Some(pos);
                }
            }
        }
        None
    }

    #[test]
    fn ascii_case_single_covers_all_lengths_and_boundaries() {
        for hay_len in 0..=160 {
            let mut hay = vec![b'x'; hay_len];
            for needle in [
                b"e".as_slice(),
                b"5".as_slice(),
                b"er".as_slice(),
                b"ERROR".as_slice(),
                b"TimeOut".as_slice(),
                b"ab_CD-12".as_slice(),
                b"a1b2c3d4e5f6g7h8i9".as_slice(),
            ] {
                assert_eq!(find_ascii_case_from(&hay, needle, 0), None);
                if needle.len() <= hay_len {
                    let mut mixed: Vec<u8> = needle
                        .iter()
                        .enumerate()
                        .map(|(i, &b)| {
                            if i % 2 == 0 {
                                b.to_ascii_lowercase()
                            } else {
                                b.to_ascii_uppercase()
                            }
                        })
                        .collect();
                    // Check placement at start, SIMD boundaries, and very end.
                    for &pos in &[0usize, 1, 15, 16, 17, 31, 32, 33, 63, 64, hay_len - needle.len()]
                    {
                        if pos + needle.len() <= hay_len {
                            hay[pos..pos + needle.len()].copy_from_slice(&mixed);
                            let expected = naive_multi(&hay, &[needle], 0, true);
                            assert_eq!(
                                find_ascii_case_from(&hay, needle, 0),
                                expected,
                                "len={hay_len} pos={pos} needle={needle:?}"
                            );
                            #[cfg(target_arch = "x86_64")]
                            if needle.len() >= 2 && hay_len >= 16 + pair_second_offset_case(needle, true) {
                                assert_eq!(
                                    unsafe {
                                        packed_pair_case_sse2(
                                            &hay,
                                            needle,
                                            pair_second_offset_case(needle, true),
                                        )
                                    },
                                    expected,
                                    "sse2 len={hay_len} pos={pos}"
                                );
                            }
                            hay[pos..pos + needle.len()].fill(b'x');
                        }
                    }
                    // Verify non-letter bytes never false-match bytes differing by 0x20.
                    mixed.fill(b' ');
                    let hay_space = vec![0x00u8; 80];
                    assert_eq!(find_ascii_case_from(&hay_space, b"  ", 0), None);
                    assert_eq!(find_ascii_case_from(b"0123456789abcdef0123456789abcdef_x", b"_X", 0), Some(32));
                    let hay_del = vec![0x7Fu8; 80];
                    assert_eq!(find_ascii_case_from(&hay_del, b"__", 0), None);
                }
            }
        }
    }

    #[test]
    fn alt_pair_preserves_leftmost_order_and_short_tail_matches() {
        let pairs: [(&[u8], &[u8]); 6] = [
            (b"ERROR", b"WARN"),
            (b"WARNING_LONG", b"X"),
            (b"X", b"WARNING_LONG"),
            (b"aa", b"ab"),
            (b"timeout", b"reset"),
            (b"a", b"b"),
        ];
        for (a, b) in pairs {
            for ascii_case in [false, true] {
                for hay_len in 0..=150 {
                    let mut hay = vec![b'.'; hay_len];
                    assert_eq!(find_alt_pair_bytes(&hay, a, b, 0, ascii_case), None);
                    // Put `b` strictly before `a`, and also `a` at the very end when `a` is shorter.
                    if hay_len >= a.len().max(b.len()) + 5 {
                        let pb = hay_len - b.len();
                        let pa = hay_len - a.len();
                        // Single match at the very end for each needle independently.
                        hay[pb..pb + b.len()].copy_from_slice(b);
                        assert_eq!(
                            find_alt_pair_bytes(&hay, a, b, 0, ascii_case),
                            naive_multi(&hay, &[a, b], 0, ascii_case),
                            "end b len={hay_len} a={a:?} b={b:?} fold={ascii_case}"
                        );
                        hay[pb..pb + b.len()].fill(b'.');

                        hay[pa..pa + a.len()].copy_from_slice(a);
                        assert_eq!(
                            find_alt_pair_bytes(&hay, a, b, 0, ascii_case),
                            naive_multi(&hay, &[a, b], 0, ascii_case),
                            "end a len={hay_len} a={a:?} b={b:?} fold={ascii_case}"
                        );
                        hay[pa..pa + a.len()].fill(b'.');

                        // Both present: `b` earlier than `a` (even in same 32B block).
                        let p1 = hay_len / 2;
                        let p2 = (p1 + 2).min(hay_len - a.len());
                        if p1 + b.len() <= hay_len {
                            hay[p2..p2 + a.len()].copy_from_slice(a);
                            hay[p1..p1 + b.len()].copy_from_slice(b);
                            assert_eq!(
                                find_alt_pair_bytes(&hay, a, b, 0, ascii_case),
                                naive_multi(&hay, &[a, b], 0, ascii_case),
                                "both len={hay_len} a={a:?} b={b:?} fold={ascii_case}"
                            );
                            #[cfg(target_arch = "x86_64")]
                            {
                                let sa = if a.len() >= 2 { pair_second_offset_case(a, ascii_case) } else { 0 };
                                let sb = if b.len() >= 2 { pair_second_offset_case(b, ascii_case) } else { 0 };
                                if hay_len >= 16 + sa.max(sb) {
                                    assert_eq!(
                                        unsafe { alt_pair_sse2(&hay, a, b, sa, sb, ascii_case) },
                                        naive_multi(&hay, &[a, b], 0, ascii_case),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        // Empty needle handling
        assert_eq!(find_alt_pair_bytes(b"hello ERROR world", b"", b"ERROR", 0, false), Some(6));
        assert_eq!(find_alt_pair_bytes(b"hello ERROR world", b"ERROR", b"", 0, false), Some(6));
        assert_eq!(find_alt_pair_bytes(b"hello", b"", b"", 0, false), None);
    }

    #[test]
    fn multi_search_teddy_2byte_1byte_and_large_sets_match_naive() {
        let sets: [&[&[u8]]; 5] = [
            &[b"ERROR", b"WARN", b"CRITICAL"],
            &[b"alpha", b"beta", b"gamma", b"delta", b"epsilon", b"zeta", b"eta", b"theta"],
            &[b"Z", b"WARN", b"CRITICAL", b"FATAL"], // min_len == 1 -> 1-byte Teddy
            &[b"ab", b"ac", b"ad", b"ae", b"af"],    // shared first byte
            &[
                b"k0", b"k1", b"k2", b"k3", b"k4", b"k5", b"k6", b"k7", b"k8", b"k9", b"kA",
            ], // > 8 -> table fallback
        ];
        let mut rng = 0x517c_c1b7_2722_0a95u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for needles in sets {
            for ascii_case in [false, true] {
                for hay_len in [0usize, 1, 15, 16, 17, 18, 31, 32, 33, 34, 63, 64, 65, 96, 129] {
                    for _ in 0..20 {
                        let mut hay: Vec<u8> = (0..hay_len)
                            .map(|_| b"abcdefABCDEF0123456789_EWCFZ "[(next() % 29) as usize])
                            .collect();
                        // Inject 0..=3 needles at random offsets (including overlapping & tail).
                        let inject = (next() % 4) as usize;
                        for _ in 0..inject {
                            let nd = needles[(next() as usize) % needles.len()];
                            if nd.len() <= hay_len {
                                let pos = (next() as usize) % (hay_len - nd.len() + 1);
                                for (k, &ch) in nd.iter().enumerate() {
                                    hay[pos + k] = if ascii_case && (next() & 1) == 0 {
                                        ch.to_ascii_lowercase()
                                    } else {
                                        ch
                                    };
                                }
                            }
                        }
                        let start = if hay_len == 0 {
                            0
                        } else {
                            (next() as usize) % (hay_len + 2)
                        };
                        let expected = naive_multi(&hay, needles, start, ascii_case);
                        let actual = find_multi_bytes(&hay, needles, start, ascii_case);
                        assert_eq!(
                            actual, expected,
                            "hay_len={hay_len} start={start} fold={ascii_case} needles={needles:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ffi_multi_search_validates_handles_and_list_tags() {
        use crate::bytes::{pith_bytes_from_slice, pith_bytes_release};
        use crate::collections::list::{
            pith_list_new_bytes, pith_list_new_cstr, pith_list_new_default, pith_list_push_value,
            pith_list_release_handle,
        };
        unsafe {
            let hay = pith_bytes_from_slice(
                b"0123456789abcdef0123456789abcdef_warn_middle_ERROR_tail_critical",
            );
            let a = pith_bytes_from_slice(b"ERROR");
            let b = pith_bytes_from_slice(b"WARN");
            let c = pith_bytes_from_slice(b"CRITICAL");

            assert_eq!(pith_bytes_index_of_alt_pair_from(hay, a, b, 0, 0), 45);
            assert_eq!(pith_bytes_index_of_alt_pair_from(hay, a, b, 0, 1), 33);
            assert_eq!(pith_bytes_index_of_alt_pair_from(hay, a, b, 34, 1), 45);
            assert_eq!(pith_bytes_index_of_alt_pair_from(0, a, b, 0, 0), -1);
            assert_eq!(pith_bytes_index_of_alt_pair_from(hay, 0, b, 0, 0), -1);

            let blist = pith_list_new_bytes();
            pith_list_push_value(blist, a);
            pith_list_push_value(blist, b);
            pith_list_push_value(blist, c);
            assert_eq!(pith_bytes_index_of_multi_from(hay, blist.ptr as i64, 0, 0), 45);
            assert_eq!(pith_bytes_index_of_multi_from(hay, blist.ptr as i64, 0, 1), 33);
            assert_eq!(pith_bytes_index_of_multi_from(hay, blist.ptr as i64, 46, 1), 56);
            assert_eq!(pith_bytes_index_of_multi_from(hay, blist.ptr as i64, 57, 1), -1);

            // Wrong list tag (Primitive non-empty list) must safely return -1.
            let plist = pith_list_new_default();
            pith_list_push_value(plist, 123);
            assert_eq!(pith_bytes_index_of_multi_from(hay, plist.ptr as i64, 0, 0), -1);
            assert_eq!(
                pith_cstring_index_of_multi_from(c"hello ERROR".as_ptr(), plist.ptr as i64, 0),
                -1
            );

            // Valid List[String] search.
            let slist = pith_list_new_cstr();
            let s1 = crate::pith_copy_bytes_to_cstring(b"ERROR");
            let s2 = crate::pith_copy_bytes_to_cstring(b"WARN");
            let s3 = crate::pith_copy_bytes_to_cstring(b"CRITICAL");
            pith_list_push_value(slist, s1 as i64);
            pith_list_push_value(slist, s2 as i64);
            pith_list_push_value(slist, s3 as i64);
            let cs = c"0123456789abcdef0123456789abcdef_WARN_and_ERROR_and_CRITICAL".as_ptr();
            assert_eq!(pith_cstring_index_of_multi_from(cs, slist.ptr as i64, 0), 33);
            assert_eq!(pith_cstring_index_of_multi_from(cs, slist.ptr as i64, 34), 42);
            assert_eq!(pith_cstring_index_of_multi_from(cs, slist.ptr as i64, 43), 52);
            assert_eq!(pith_cstring_index_of_multi_from(cs, slist.ptr as i64, 53), -1);
            assert_eq!(pith_cstring_index_of_multi_from(std::ptr::null(), slist.ptr as i64, 0), -1);

            crate::pith_cstring_release(s1);
            crate::pith_cstring_release(s2);
            crate::pith_cstring_release(s3);
            pith_list_release_handle(slist.ptr as i64);
            pith_list_release_handle(plist.ptr as i64);
            pith_list_release_handle(blist.ptr as i64);
            pith_bytes_release(a);
            pith_bytes_release(b);
            pith_bytes_release(c);
            pith_bytes_release(hay);
        }
    }
}
