//! Byte/substring search, SSE2/SWAR multi-byte scanning, prefix/suffix,
//! padding, and string repetition builtins.

use crate::ffi_util::{with_cstr_bytes, with_cstr_bytes2};
use crate::runtime_core::optional_from;

fn index_of_impl(h_bytes: &[u8], n_bytes: &[u8]) -> i64 {
    match crate::substring::find(h_bytes, n_bytes) {
        Some(at) => at as i64,
        None => -1,
    }
}

/// Byte offset of the first occurrence of needle in haystack, or -1. An
/// empty needle is found at 0.
///
/// # Safety
/// Both arguments must be null or valid null-terminated C strings
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of(haystack: *const i8, needle: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    unsafe { with_cstr_bytes2(haystack, needle, index_of_impl) }.unwrap_or(-1)
}

/// Byte offset of the first occurrence of `needle` in `haystack` at or after
/// `start`, or -1 when absent or out of bounds. Uses SIMD substring search.
///
/// # Safety
/// Both string arguments must be null or valid null-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_from(
    haystack: *const i8,
    needle: *const i8,
    start: i64,
) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    unsafe {
        with_cstr_bytes2(haystack, needle, |h_bytes, n_bytes| {
            let start_idx = start.max(0) as usize;
            if n_bytes.is_empty() {
                return if start_idx <= h_bytes.len() {
                    start_idx as i64
                } else {
                    -1
                };
            }
            crate::substring::find_from(h_bytes, n_bytes, start_idx)
                .map_or(-1, |idx| idx as i64)
        })
    }
    .unwrap_or(-1)
}

/// Byte offset of the first byte in `haystack` at or after `start` that equals
/// any byte of `needles`, or -1 when absent. Uses SSE2/SWAR `find_any_byte`.
///
/// # Safety
/// Both string arguments must be null or valid null-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_any_from(
    haystack: *const i8,
    needles: *const i8,
    start: i64,
) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    unsafe {
        with_cstr_bytes2(haystack, needles, |h_bytes, n_bytes| {
            let start_idx = start.max(0) as usize;
            if start_idx >= h_bytes.len() || n_bytes.is_empty() {
                return -1;
            }
            find_any_byte(&h_bytes[start_idx..], n_bytes)
                .map_or(-1, |rel| (start_idx + rel) as i64)
        })
    }
    .unwrap_or(-1)
}

/// Offset of the first byte of `haystack` that equals any byte of `set`, or
/// `None`. Uses AVX2/SSE2/SSSE3 on x86_64, NEON on AArch64, and SWAR / 256-bit
/// bitset fallbacks for short haystacks and large sets.
/// - `set.len() == 1`: delegates to `memchr`.
/// - `set.len() in 2..=4`: unrolled vector equality (AVX2 64B, SSE2 16B, NEON 32B) + SWAR.
/// - `set.len() in 5..=8`: 2-LUT nibble classifier (`lo_lut[b & 15] & hi_lut[b >> 4] != 0`,
///   zero false positives since each byte receives a unique bit `1 << i`) via AVX2 `vpshufb`,
///   SSSE3 `pshufb`, or NEON `vqtbl1q_u8`.
/// - `set.len() > 8`: 256-bit `[u64; 4]` membership table.
pub(crate) fn find_any_byte(haystack: &[u8], set: &[u8]) -> Option<usize> {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    match set.len() {
        0 => return None,
        1 => return crate::substring::find(haystack, set),
        2..=4 => {}
        5..=8 => {
            #[cfg(target_arch = "x86_64")]
            {
                if haystack.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: AVX2 availability was just verified on this CPU,
                    // `haystack.len() >= 32`, and `set.len()` is in `5..=8`.
                    return unsafe { find_any_byte_lut_avx2(haystack, set) };
                }
                if haystack.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                    // SAFETY: SSSE3 availability was just verified on this CPU,
                    // `haystack.len() >= 16`, and `set.len()` is in `5..=8`.
                    return unsafe { find_any_byte_lut_ssse3(haystack, set) };
                }
            }
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            {
                if haystack.len() >= 16 {
                    // SAFETY: NEON is mandatory on AArch64, `haystack.len() >= 16`,
                    // and `set.len()` is in `5..=8`.
                    return unsafe { find_any_byte_lut_neon(haystack, set) };
                }
            }
            return find_any_byte_bitset(haystack, set);
        }
        _ => return find_any_byte_bitset(haystack, set),
    }
    #[cfg(target_arch = "x86_64")]
    {
        if haystack.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just verified on this CPU, `haystack.len() >= 32`,
            // and `set.len()` is in `2..=4`.
            return unsafe { find_any_byte_avx2_impl(haystack, set) };
        }
        if haystack.len() >= 16 {
            return find_any_byte_sse2(haystack, set);
        }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        if haystack.len() >= 16 {
            // SAFETY: NEON is mandatory on AArch64, `haystack.len() >= 16`,
            // and `set.len()` is in `2..=4`.
            return unsafe { find_any_byte_neon(haystack, set) };
        }
    }
    // unused slots repeat the first byte, so every set runs the same four
    // tests with no loop over its length.
    let mut splat = [LOW * set[0] as u64; 4];
    for (slot, &b) in splat.iter_mut().zip(set) {
        *slot = LOW * b as u64;
    }
    let hits = |w: u64| {
        let mut hit = 0;
        for s in splat {
            let x = w ^ s;
            hit |= x.wrapping_sub(LOW) & !x & HIGH;
        }
        hit
    };
    let mut words = haystack.chunks_exact(8);
    let mut at = 0;
    for word in &mut words {
        let hit = hits(u64::from_le_bytes(word.try_into().unwrap_or([0; 8])));
        if hit != 0 {
            return Some(at + (hit.trailing_zeros() / 8) as usize);
        }
        at += 8;
    }
    let tail = words.remainder();
    if tail.is_empty() {
        return None;
    }
    // the last one to seven bytes. a haystack of eight or more is tested
    // through its final eight bytes: the ones that overlap the word before
    // were just found clean, so the lowest flag is still a real match. a
    // shorter one is assembled into a word a byte at a time (a copy into a
    // buffer would be a call, and reading the buffer back as a word stalls),
    // and flags in the unused bytes are masked off.
    let (word, base, live) = match haystack.last_chunk::<8>() {
        Some(last) => (u64::from_le_bytes(*last), haystack.len() - 8, u64::MAX),
        None => {
            let mut word = 0;
            for (i, &b) in tail.iter().enumerate() {
                word |= (b as u64) << (8 * i);
            }
            (word, 0, u64::MAX >> (64 - 8 * tail.len()))
        }
    };
    let hit = hits(word) & live;
    if hit != 0 {
        return Some(base + (hit.trailing_zeros() / 8) as usize);
    }
    None
}

/// `find_any_byte` with AVX2 for haystacks of 32 bytes or more and sets of
/// 2 to 4 bytes: unrolled 64 bytes per step when available, then 32 bytes, and
/// an overlapping final 32-byte window. Specializes 2/3/4-byte sets to avoid
/// redundant compares and ORs on the common 2-byte case (e.g. `"`/`\`, `E`/`W`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_any_byte_avx2_impl(haystack: &[u8], set: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        __m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256,
        _mm256_set1_epi8,
    };
    let ptr = haystack.as_ptr();
    let len = haystack.len();
    let last = len - 32;
    let n0 = _mm256_set1_epi8(set[0] as i8);
    let n1 = _mm256_set1_epi8(set[1] as i8);
    if set.len() == 2 {
        let mut at = 0usize;
        while at + 32 < last {
            // SAFETY: `at + 32 < last = len - 32`, so both 32-byte loads stay in `haystack`.
            let (m0, m1) = unsafe {
                let b0 = _mm256_loadu_si256(ptr.add(at) as *const __m256i);
                let b1 = _mm256_loadu_si256(ptr.add(at + 32) as *const __m256i);
                (
                    _mm256_or_si256(_mm256_cmpeq_epi8(b0, n0), _mm256_cmpeq_epi8(b0, n1)),
                    _mm256_or_si256(_mm256_cmpeq_epi8(b1, n0), _mm256_cmpeq_epi8(b1, n1)),
                )
            };
            if _mm256_movemask_epi8(_mm256_or_si256(m0, m1)) != 0 {
                let h0 = _mm256_movemask_epi8(m0) as u32;
                if h0 != 0 {
                    return Some(at + h0.trailing_zeros() as usize);
                }
                let h1 = _mm256_movemask_epi8(m1) as u32;
                return Some(at + 32 + h1.trailing_zeros() as usize);
            }
            at += 64;
        }
        while at < last {
            // SAFETY: `at < last = len - 32`.
            let m = unsafe {
                let b = _mm256_loadu_si256(ptr.add(at) as *const __m256i);
                _mm256_or_si256(_mm256_cmpeq_epi8(b, n0), _mm256_cmpeq_epi8(b, n1))
            };
            let hit = _mm256_movemask_epi8(m) as u32;
            if hit != 0 {
                return Some(at + hit.trailing_zeros() as usize);
            }
            at += 32;
        }
        // SAFETY: `last = len - 32`.
        let m = unsafe {
            let b = _mm256_loadu_si256(ptr.add(last) as *const __m256i);
            _mm256_or_si256(_mm256_cmpeq_epi8(b, n0), _mm256_cmpeq_epi8(b, n1))
        };
        let hit = _mm256_movemask_epi8(m) as u32;
        return if hit != 0 {
            Some(last + hit.trailing_zeros() as usize)
        } else {
            None
        };
    }

    let n2 = _mm256_set1_epi8(set[2] as i8);
    let n3 = _mm256_set1_epi8(if set.len() >= 4 { set[3] } else { set[2] } as i8);
    let four = set.len() >= 4;
    let cmp32 = |block: __m256i| -> __m256i {
        let a = _mm256_or_si256(_mm256_cmpeq_epi8(block, n0), _mm256_cmpeq_epi8(block, n1));
        if four {
            let b = _mm256_or_si256(_mm256_cmpeq_epi8(block, n2), _mm256_cmpeq_epi8(block, n3));
            _mm256_or_si256(a, b)
        } else {
            _mm256_or_si256(a, _mm256_cmpeq_epi8(block, n2))
        }
    };
    let mut at = 0usize;
    while at + 32 < last {
        // SAFETY: `at + 32 < last = len - 32`.
        let (m0, m1) = unsafe {
            let b0 = _mm256_loadu_si256(ptr.add(at) as *const __m256i);
            let b1 = _mm256_loadu_si256(ptr.add(at + 32) as *const __m256i);
            (cmp32(b0), cmp32(b1))
        };
        if _mm256_movemask_epi8(_mm256_or_si256(m0, m1)) != 0 {
            let h0 = _mm256_movemask_epi8(m0) as u32;
            if h0 != 0 {
                return Some(at + h0.trailing_zeros() as usize);
            }
            let h1 = _mm256_movemask_epi8(m1) as u32;
            return Some(at + 32 + h1.trailing_zeros() as usize);
        }
        at += 64;
    }
    while at < last {
        // SAFETY: `at < last = len - 32`.
        let hit = _mm256_movemask_epi8(cmp32(unsafe {
            _mm256_loadu_si256(ptr.add(at) as *const __m256i)
        })) as u32;
        if hit != 0 {
            return Some(at + hit.trailing_zeros() as usize);
        }
        at += 32;
    }
    // SAFETY: `last = len - 32`.
    let hit = _mm256_movemask_epi8(cmp32(unsafe {
        _mm256_loadu_si256(ptr.add(last) as *const __m256i)
    })) as u32;
    if hit != 0 {
        return Some(last + hit.trailing_zeros() as usize);
    }
    None
}

/// `find_any_byte` for a haystack of sixteen bytes or more and a set of two to
/// four: sixteen bytes per step, one compare per set byte. The last partial
/// block is tested through the haystack's final sixteen bytes, and the ones
/// that overlap the block before were just found clean.
#[cfg(target_arch = "x86_64")]
fn find_any_byte_sse2(haystack: &[u8], set: &[u8]) -> Option<usize> {
    // SAFETY: SSE2 is part of the x86_64 baseline.
    unsafe { find_any_byte_sse2_impl(haystack, set) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn find_any_byte_sse2_impl(haystack: &[u8], set: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };
    let mut needles = [_mm_set1_epi8(set[0] as i8); 4];
    for (slot, &b) in needles.iter_mut().zip(set) {
        *slot = _mm_set1_epi8(b as i8);
    }
    let hits = |at: usize| {
        // SAFETY: Caller only passes `at <= haystack.len() - 16`, so 16 bytes lie inside `haystack`.
        let block = unsafe { _mm_loadu_si128(haystack.as_ptr().add(at) as *const __m128i) };
        let any = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(block, needles[0]), _mm_cmpeq_epi8(block, needles[1])),
            _mm_or_si128(_mm_cmpeq_epi8(block, needles[2]), _mm_cmpeq_epi8(block, needles[3])),
        );
        _mm_movemask_epi8(any) as u32
    };
    let last = haystack.len() - 16;
    let mut at = 0;
    while at < last {
        let hit = hits(at);
        if hit != 0 {
            return Some(at + hit.trailing_zeros() as usize);
        }
        at += 16;
    }
    let hit = hits(last);
    if hit != 0 {
        return Some(last + hit.trailing_zeros() as usize);
    }
    None
}

#[inline(always)]
fn find_any_byte_bitset(haystack: &[u8], set: &[u8]) -> Option<usize> {
    let mut table = [0u64; 4];
    for &b in set {
        table[(b >> 6) as usize] |= 1 << (b & 63);
    }
    haystack
        .iter()
        .position(|&b| (table[(b >> 6) as usize] >> (b & 63)) & 1 != 0)
}

/// Build 16-byte low/high nibble lookup tables assigning unique bit `1 << i` to
/// each byte `set[i]` (`set.len() <= 8`). Because each byte owns a distinct bit,
/// `lo_lut[b & 0x0F] & hi_lut[b >> 4] != 0` has zero false positives.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
#[inline(always)]
fn build_nibble_luts(set: &[u8]) -> ([u8; 16], [u8; 16]) {
    let mut lo = [0u8; 16];
    let mut hi = [0u8; 16];
    for (i, &b) in set.iter().take(8).enumerate() {
        let bit = 1u8 << i;
        lo[(b & 0x0F) as usize] |= bit;
        hi[(b >> 4) as usize] |= bit;
    }
    (lo, hi)
}

/// `find_any_byte` with AVX2 2-LUT `vpshufb` for `set.len() in 5..=8` and `haystack.len() >= 32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_any_byte_lut_avx2(haystack: &[u8], set: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_cmpeq_epi8,
        _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi8,
        _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_testz_si256,
        _mm_loadu_si128,
    };
    let (lo_arr, hi_arr) = build_nibble_luts(set);
    // SAFETY: `lo_arr` and `hi_arr` are 16-byte stack arrays.
    let (lo_tbl, hi_tbl) = unsafe {
        (
            _mm256_broadcastsi128_si256(_mm_loadu_si128(lo_arr.as_ptr() as *const __m128i)),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(hi_arr.as_ptr() as *const __m128i)),
        )
    };
    let nib_mask = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();
    let ptr = haystack.as_ptr();
    let last = haystack.len() - 32;

    let classify = |v: __m256i| -> __m256i {
        let lo = _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(v, nib_mask));
        let hi = _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(v, 4), nib_mask));
        _mm256_and_si256(lo, hi)
    };

    let mut at = 0usize;
    while at + 32 < last {
        // SAFETY: `at + 32 < last = len - 32`, so both 32-byte loads stay in `haystack`.
        let (h0, h1) = unsafe {
            let b0 = _mm256_loadu_si256(ptr.add(at) as *const __m256i);
            let b1 = _mm256_loadu_si256(ptr.add(at + 32) as *const __m256i);
            (classify(b0), classify(b1))
        };
        let any = _mm256_or_si256(h0, h1);
        if _mm256_testz_si256(any, any) == 0 {
            let m0 = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(h0, zero)) as u32);
            if m0 != 0 {
                return Some(at + m0.trailing_zeros() as usize);
            }
            let m1 = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(h1, zero)) as u32);
            return Some(at + 32 + m1.trailing_zeros() as usize);
        }
        at += 64;
    }
    while at < last {
        // SAFETY: `at < last = len - 32`, so a 32-byte load stays in `haystack`.
        let h = classify(unsafe { _mm256_loadu_si256(ptr.add(at) as *const __m256i) });
        let m = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(h, zero)) as u32);
        if m != 0 {
            return Some(at + m.trailing_zeros() as usize);
        }
        at += 32;
    }
    // SAFETY: `last = len - 32`, so the final overlapping 32-byte load stays in `haystack`.
    let h = classify(unsafe { _mm256_loadu_si256(ptr.add(last) as *const __m256i) });
    let m = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(h, zero)) as u32);
    if m != 0 {
        return Some(last + m.trailing_zeros() as usize);
    }
    None
}

/// `find_any_byte` with SSSE3 2-LUT `pshufb` for `set.len() in 5..=8` and `haystack.len() >= 16`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
fn find_any_byte_lut_ssse3(haystack: &[u8], set: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
        _mm_setzero_si128, _mm_shuffle_epi8, _mm_srli_epi16,
    };
    let (lo_arr, hi_arr) = build_nibble_luts(set);
    // SAFETY: `lo_arr` and `hi_arr` are 16-byte stack arrays.
    let (lo_tbl, hi_tbl) = unsafe {
        (
            _mm_loadu_si128(lo_arr.as_ptr() as *const __m128i),
            _mm_loadu_si128(hi_arr.as_ptr() as *const __m128i),
        )
    };
    let nib_mask = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let ptr = haystack.as_ptr();
    let last = haystack.len() - 16;

    let hit_mask = |at: usize| -> u32 {
        // SAFETY: Caller passes `at <= haystack.len() - 16`, so 16 bytes stay inside `haystack`.
        let v = unsafe { _mm_loadu_si128(ptr.add(at) as *const __m128i) };
        let lo = _mm_shuffle_epi8(lo_tbl, _mm_and_si128(v, nib_mask));
        let hi = _mm_shuffle_epi8(hi_tbl, _mm_and_si128(_mm_srli_epi16(v, 4), nib_mask));
        let h = _mm_and_si128(lo, hi);
        (!(_mm_movemask_epi8(_mm_cmpeq_epi8(h, zero)) as u32)) & 0xFFFF
    };

    let mut at = 0usize;
    while at < last {
        let m = hit_mask(at);
        if m != 0 {
            return Some(at + m.trailing_zeros() as usize);
        }
        at += 16;
    }
    let m = hit_mask(last);
    if m != 0 {
        return Some(last + m.trailing_zeros() as usize);
    }
    None
}

/// Convert a 16-lane `0x00`/`0xFF` NEON mask into a 64-bit nibble mask (4 bits
/// per lane, little-endian), so `trailing_zeros() / 4` gives the lowest set lane.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline(always)]
pub(crate) unsafe fn neon_movemask_nibble(mask_ff: std::arch::aarch64::uint8x16_t) -> u64 {
    use std::arch::aarch64::{vget_lane_u64, vreinterpret_u64_u8, vreinterpretq_u16_u8, vshrn_n_u16};
    let nibs = vshrn_n_u16(vreinterpretq_u16_u8(mask_ff), 4);
    vget_lane_u64(vreinterpret_u64_u8(nibs), 0)
}

/// `find_any_byte` with AArch64 NEON for `set.len() in 2..=4` and `haystack.len() >= 16`:
/// 32-byte unrolled `vceqq_u8` + `vorrq_u8` + `vmaxvq_u8` fast reject.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn find_any_byte_neon(haystack: &[u8], set: &[u8]) -> Option<usize> {
    use std::arch::aarch64::{uint8x16_t, vceqq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8, vorrq_u8};
    let ptr = haystack.as_ptr();
    let last = haystack.len() - 16;
    let n0 = vdupq_n_u8(set[0]);
    let n1 = vdupq_n_u8(set[1]);
    let n2 = if set.len() >= 3 { vdupq_n_u8(set[2]) } else { n1 };
    let n3 = if set.len() >= 4 { vdupq_n_u8(set[3]) } else { n2 };
    let slen = set.len();

    let cmp16 = |b: uint8x16_t| -> uint8x16_t {
        let a = vorrq_u8(vceqq_u8(b, n0), vceqq_u8(b, n1));
        if slen == 2 {
            a
        } else if slen == 3 {
            vorrq_u8(a, vceqq_u8(b, n2))
        } else {
            vorrq_u8(a, vorrq_u8(vceqq_u8(b, n2), vceqq_u8(b, n3)))
        }
    };

    let mut at = 0usize;
    while at + 16 < last {
        // SAFETY: `at + 16 < last = len - 16`, so both 16-byte loads stay in `haystack`.
        let (m0, m1) = unsafe {
            let b0 = vld1q_u8(ptr.add(at));
            let b1 = vld1q_u8(ptr.add(at + 16));
            (cmp16(b0), cmp16(b1))
        };
        if vmaxvq_u8(vorrq_u8(m0, m1)) != 0 {
            // SAFETY: `m0` and `m1` contain `0x00`/`0xFF` per lane.
            let h0 = unsafe { neon_movemask_nibble(m0) };
            if h0 != 0 {
                return Some(at + (h0.trailing_zeros() / 4) as usize);
            }
            let h1 = unsafe { neon_movemask_nibble(m1) };
            return Some(at + 16 + (h1.trailing_zeros() / 4) as usize);
        }
        at += 32;
    }
    while at < last {
        // SAFETY: `at < last = len - 16`.
        let m = cmp16(unsafe { vld1q_u8(ptr.add(at)) });
        if vmaxvq_u8(m) != 0 {
            // SAFETY: `m` contains `0x00`/`0xFF` per lane.
            let h = unsafe { neon_movemask_nibble(m) };
            return Some(at + (h.trailing_zeros() / 4) as usize);
        }
        at += 16;
    }
    // SAFETY: `last = len - 16`.
    let m = cmp16(unsafe { vld1q_u8(ptr.add(last)) });
    if vmaxvq_u8(m) != 0 {
        // SAFETY: `m` contains `0x00`/`0xFF` per lane.
        let h = unsafe { neon_movemask_nibble(m) };
        return Some(last + (h.trailing_zeros() / 4) as usize);
    }
    None
}

/// `find_any_byte` with AArch64 NEON 2-LUT `vqtbl1q_u8` for `set.len() in 5..=8` and `haystack.len() >= 16`.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn find_any_byte_lut_neon(haystack: &[u8], set: &[u8]) -> Option<usize> {
    use std::arch::aarch64::{
        uint8x16_t, vandq_u8, vceqzq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8, vmvnq_u8, vorrq_u8,
        vqtbl1q_u8, vshrq_n_u8,
    };
    let (lo_arr, hi_arr) = build_nibble_luts(set);
    // SAFETY: `lo_arr` and `hi_arr` are 16-byte stack arrays.
    let (lo_tbl, hi_tbl) = unsafe { (vld1q_u8(lo_arr.as_ptr()), vld1q_u8(hi_arr.as_ptr())) };
    let nib_mask = vdupq_n_u8(0x0F);
    let ptr = haystack.as_ptr();
    let last = haystack.len() - 16;

    let classify = |v: uint8x16_t| -> uint8x16_t {
        let lo = vqtbl1q_u8(lo_tbl, vandq_u8(v, nib_mask));
        let hi = vqtbl1q_u8(hi_tbl, vshrq_n_u8(v, 4));
        vandq_u8(lo, hi)
    };

    let mut at = 0usize;
    while at + 16 < last {
        // SAFETY: `at + 16 < last = len - 16`.
        let (h0, h1) = unsafe {
            let b0 = vld1q_u8(ptr.add(at));
            let b1 = vld1q_u8(ptr.add(at + 16));
            (classify(b0), classify(b1))
        };
        if vmaxvq_u8(vorrq_u8(h0, h1)) != 0 {
            if vmaxvq_u8(h0) != 0 {
                // SAFETY: `vmvnq_u8(vceqzq_u8(h0))` produces `0xFF` for non-zero lanes, `0x00` otherwise.
                let m0 = unsafe { neon_movemask_nibble(vmvnq_u8(vceqzq_u8(h0))) };
                return Some(at + (m0.trailing_zeros() / 4) as usize);
            }
            // SAFETY: `vmvnq_u8(vceqzq_u8(h1))` produces `0xFF` for non-zero lanes, `0x00` otherwise.
            let m1 = unsafe { neon_movemask_nibble(vmvnq_u8(vceqzq_u8(h1))) };
            return Some(at + 16 + (m1.trailing_zeros() / 4) as usize);
        }
        at += 32;
    }
    while at < last {
        // SAFETY: `at < last = len - 16`.
        let h = classify(unsafe { vld1q_u8(ptr.add(at)) });
        if vmaxvq_u8(h) != 0 {
            // SAFETY: `vmvnq_u8(vceqzq_u8(h))` produces `0x00`/`0xFF` lanes.
            let m = unsafe { neon_movemask_nibble(vmvnq_u8(vceqzq_u8(h))) };
            return Some(at + (m.trailing_zeros() / 4) as usize);
        }
        at += 16;
    }
    // SAFETY: `last = len - 16`.
    let h = classify(unsafe { vld1q_u8(ptr.add(last)) });
    if vmaxvq_u8(h) != 0 {
        // SAFETY: `vmvnq_u8(vceqzq_u8(h))` produces `0x00`/`0xFF` lanes.
        let m = unsafe { neon_movemask_nibble(vmvnq_u8(vceqzq_u8(h))) };
        return Some(last + (m.trailing_zeros() / 4) as usize);
    }
    None
}

#[inline(always)]
fn index_of_any_impl(h_bytes: &[u8], set_bytes: &[u8]) -> i64 {
    match find_any_byte(h_bytes, set_bytes) {
        Some(at) => at as i64,
        None => -1,
    }
}

/// Byte offset of the first byte of `haystack` that is any of the bytes of
/// `set`, or -1. One pass, where a `contains` per byte walks the string once
/// for each. The set is read as bytes, so it is meant for ascii delimiters.
///
/// # Safety
/// Both arguments must be null or valid null-terminated C strings
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_index_of_any(haystack: *const i8, set: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    unsafe { with_cstr_bytes2(haystack, set, index_of_any_impl) }.unwrap_or(-1)
}

#[inline(always)]
fn contains_impl(h_bytes: &[u8], n_bytes: &[u8]) -> i64 {
    i64::from(crate::substring::find(h_bytes, n_bytes).is_some())
}

/// 1 when needle occurs in haystack, else 0. An empty needle is contained
/// in every string.
///
/// # Safety
/// Both arguments must be null or valid null-terminated C strings
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_contains(haystack: *const i8, needle: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    unsafe { with_cstr_bytes2(haystack, needle, contains_impl) }.unwrap_or(0)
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

/// Strip `prefix` from the start of `s`, returning `Some(rest)` as an owned
/// optional shell holding a fresh C string, or `none` (0) if `s` does not
/// start with `prefix`.
///
/// # Safety
/// Both arguments must be null or valid null-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_strip_prefix(s: *const i8, prefix: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    let found = unsafe {
        with_cstr_bytes2(s, prefix, |bytes, p| {
            bytes
                .strip_prefix(p)
                .map(|rest| crate::pith_copy_bytes_to_cstring(rest) as i64)
        })
    }
    .flatten();
    optional_from(found)
}

/// Strip `suffix` from the end of `s`, returning `Some(rest)` as an owned
/// optional shell holding a fresh C string, or `none` (0) if `s` does not
/// end with `suffix`.
///
/// # Safety
/// Both arguments must be null or valid null-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_strip_suffix(s: *const i8, suffix: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    let found = unsafe {
        with_cstr_bytes2(s, suffix, |bytes, suf| {
            bytes
                .strip_suffix(suf)
                .map(|rest| crate::pith_copy_bytes_to_cstring(rest) as i64)
        })
    }
    .flatten();
    optional_from(found)
}

unsafe extern "C" fn pith_string_pair_dtor(ptr: i64) {
    // SAFETY: `ptr` points to a 2-slot `(String, String)` tuple allocated by `pith_cstring_split_once`.
    let fields = ptr as *const i64;
    unsafe {
        crate::pith_cstring_release(*fields as *const i8);
        crate::pith_cstring_release(*fields.add(1) as *const i8);
    }
}

fn split_once_impl(bytes: &[u8], sep: &[u8]) -> Option<i64> {
    let at = crate::substring::find(bytes, sep)?;
    let left = crate::pith_copy_bytes_to_cstring(&bytes[..at]);
    let right = crate::pith_copy_bytes_to_cstring(&bytes[at + sep.len()..]);
    // SAFETY: Allocates a fresh 2-slot tuple `(String, String)` with a C dtor
    // releasing both strings when the tuple's strong count reaches zero.
    let pair = unsafe { crate::runtime_core::pith_struct_alloc(2) };
    if pair == 0 {
        unsafe {
            crate::pith_cstring_release(left);
            crate::pith_cstring_release(right);
        }
        return None;
    }
    unsafe {
        let fields = pair as *mut i64;
        *fields = left as i64;
        *fields.add(1) = right as i64;
        crate::runtime_core::pith_struct_set_dtor(
            pair,
            pith_string_pair_dtor as *const () as usize as i64,
        );
    }
    Some(pair)
}

/// Split `s` at the first occurrence of `sep`, returning `Some((before, after))`
/// as an optional shell wrapping a 2-string tuple, or `none` (0) when `sep`
/// does not occur in `s`.
///
/// # Safety
/// Both arguments must be null or valid null-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn pith_cstring_split_once(s: *const i8, sep: *const i8) -> i64 {
    // SAFETY: Both arguments are null or valid null-terminated C strings.
    let found = unsafe { with_cstr_bytes2(s, sep, split_once_impl) }.flatten();
    optional_from(found)
}

#[inline(always)]
unsafe fn fill_byte_or_space(fill: *const i8) -> u8 {
    if fill.is_null() {
        return b' ';
    }
    // SAFETY: Caller guarantees non-null `fill` points to a readable NUL-terminated C string.
    let first = unsafe { *fill } as u8;
    if first != 0 { first } else { b' ' }
}

fn pad_left_impl(bytes: &[u8], width: i64, fill_byte: u8) -> *mut i8 {
    if width <= 0 || bytes.len() >= width as usize {
        return crate::pith_copy_bytes_to_cstring(bytes);
    }
    let w = width as usize;
    if !crate::runtime_core::cstring_len_valid(w) {
        return crate::pith_copy_bytes_to_cstring(bytes);
    }
    let pad = w - bytes.len();
    // SAFETY: `try_alloc_cstring(w)` returns a fresh writable buffer of `w` bytes plus NUL, or `None` on OOM.
    let Some(ptr) = (unsafe { crate::runtime_core::try_alloc_cstring(w) }) else {
        crate::failure::fail_static("string padding allocation failed");
    };
    // SAFETY: `ptr` points to `w` writable bytes that do not alias `bytes`.
    unsafe {
        let dst = ptr as *mut u8;
        std::ptr::write_bytes(dst, fill_byte, pad);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.add(pad), bytes.len());
    }
    ptr
}

fn pad_right_impl(bytes: &[u8], width: i64, fill_byte: u8) -> *mut i8 {
    if width <= 0 || bytes.len() >= width as usize {
        return crate::pith_copy_bytes_to_cstring(bytes);
    }
    let w = width as usize;
    if !crate::runtime_core::cstring_len_valid(w) {
        return crate::pith_copy_bytes_to_cstring(bytes);
    }
    let pad = w - bytes.len();
    // SAFETY: `try_alloc_cstring(w)` returns a fresh writable buffer of `w` bytes plus NUL, or `None` on OOM.
    let Some(ptr) = (unsafe { crate::runtime_core::try_alloc_cstring(w) }) else {
        crate::failure::fail_static("string padding allocation failed");
    };
    // SAFETY: `ptr` points to `w` writable bytes that do not alias `bytes`.
    unsafe {
        let dst = ptr as *mut u8;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        std::ptr::write_bytes(dst.add(bytes.len()), fill_byte, pad);
    }
    ptr
}

fn repeat_impl(bytes: &[u8], n: i64) -> *mut i8 {
    let len = bytes.len();
    // an empty string repeats to the empty string at any count.
    if n <= 0 || len == 0 {
        return crate::pith_cstring_empty();
    }
    let Some(total_len) = len
        .checked_mul(n as usize)
        .filter(|&t| crate::runtime_core::cstring_len_valid(t))
    else {
        return crate::pith_cstring_empty();
    };
    // SAFETY: `try_alloc_cstring(total_len)` returns a fresh writable buffer of
    // `total_len` bytes plus NUL, or `None` on OOM.
    let Some(ptr) = (unsafe { crate::runtime_core::try_alloc_cstring(total_len) }) else {
        crate::failure::fail_static("string repeat allocation failed");
    };
    let dst = ptr as *mut u8;
    if len == 1 {
        // SAFETY: `dst` points to `total_len` writable bytes.
        unsafe { std::ptr::write_bytes(dst, bytes[0], total_len) };
        return ptr;
    }
    // Seed the first copy, then double the filled prefix on each step so
    // copying takes O(log n) calls instead of n linear copies.
    // SAFETY: `len <= total_len`; source `bytes` and fresh `dst` do not alias.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, len) };
    let mut filled = len;
    while filled < total_len {
        let step = filled.min(total_len - filled);
        // SAFETY: `[0..step)` is initialized, `[filled..filled + step)` lies
        // inside `0..total_len`, and `step <= filled` guarantees disjointness.
        unsafe { std::ptr::copy_nonoverlapping(dst, dst.add(filled), step) };
        filled += step;
    }
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_pad_left(
    s: *const i8,
    width: i64,
    fill: *const i8,
) -> *mut i8 {
    // SAFETY: `fill` is null or a valid null-terminated C string.
    let fill_byte = if width > 0 { unsafe { fill_byte_or_space(fill) } } else { b' ' };
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, |bytes| pad_left_impl(bytes, width, fill_byte)) }
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_pad_right(
    s: *const i8,
    width: i64,
    fill: *const i8,
) -> *mut i8 {
    // SAFETY: `fill` is null or a valid null-terminated C string.
    let fill_byte = if width > 0 { unsafe { fill_byte_or_space(fill) } } else { b' ' };
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, |bytes| pad_right_impl(bytes, width, fill_byte)) }
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn pith_cstring_repeat(s: *const i8, n: i64) -> *mut i8 {
    // SAFETY: `s` is null or a valid null-terminated C string for this call.
    unsafe { with_cstr_bytes(s, |bytes| repeat_impl(bytes, n)) }
        .unwrap_or_else(crate::pith_cstring_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The word-at-a-time search has to agree with the obvious loop for every
    /// set size, match position and tail length, including the bytes whose
    /// neighbours make the zero-byte test over-report (a 0x01 above a match).
    #[test]
    fn find_any_byte_matches_a_byte_loop() {
        let naive = |h: &[u8], set: &[u8]| h.iter().position(|b| set.contains(b));
        let sets: [&[u8]; 6] = [b"", b",", b",\"", b",\"\n", b"\x00\x01\x80\xff", b",;:|\t\n"];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for len in 0..165 {
            let trials = if len < 70 { 150 } else { 40 };
            for _ in 0..trials {
                let hay: Vec<u8> = (0..len)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        // a small alphabet, so the sets match often
                        b"ab,\"\n\x00\x01\x02\x80\xff;x"[(state % 12) as usize]
                    })
                    .collect();
                for set in sets {
                    assert_eq!(find_any_byte(&hay, set), naive(&hay, set), "{hay:?} {set:?}");
                    #[cfg(target_arch = "x86_64")]
                    if hay.len() >= 16 && (2..=4).contains(&set.len()) {
                        assert_eq!(find_any_byte_sse2(&hay, set), naive(&hay, set));
                    }
                }
            }
        }
        unsafe {
            let hay = b"plain,field\0".as_ptr() as *const i8;
            assert_eq!(pith_cstring_index_of_any(hay, b"\"\n,\0".as_ptr() as *const i8), 5);
            assert_eq!(pith_cstring_index_of_any(hay, b";\0".as_ptr() as *const i8), -1);
            assert_eq!(pith_cstring_index_of_any(hay, b"\0".as_ptr() as *const i8), -1);
            assert_eq!(pith_cstring_index_of_any(std::ptr::null(), hay), -1);
        }
    }

    #[test]
    fn cstring_search_and_alias_callers_handle_null_and_invalid_utf8() {
        let invalid = [0xffu8, 0x00];
        let ptr = invalid.as_ptr() as *const i8;

        unsafe {
            assert_eq!(crate::host_fs::pith_fs_write(ptr, b"x\0".as_ptr() as *const i8), 0);
            assert!(crate::ffi_util::unbox_result(crate::process::pith_exec_output(ptr)).is_err());
            assert_eq!(crate::encoding::pith_b64_decode(std::ptr::null()), 0);
            assert_eq!(pith_cstring_index_of(std::ptr::null(), ptr), -1);
            assert_eq!(pith_cstring_contains(ptr, b"x\0".as_ptr() as *const i8), 0);
            assert_eq!(crate::host_fs::pith_is_dir(ptr as i64), 0);
        }
    }

    fn index_of(haystack: &str, needle: &str) -> i64 {
        let h = std::ffi::CString::new(haystack).unwrap();
        let n = std::ffi::CString::new(needle).unwrap();
        unsafe { pith_cstring_index_of(h.as_ptr(), n.as_ptr()) }
    }

    fn contains(haystack: &str, needle: &str) -> i64 {
        let h = std::ffi::CString::new(haystack).unwrap();
        let n = std::ffi::CString::new(needle).unwrap();
        unsafe { pith_cstring_contains(h.as_ptr(), n.as_ptr()) }
    }

    #[test]
    fn index_of_and_contains_edge_cases() {
        assert_eq!(index_of("", ""), 0);
        assert_eq!(index_of("abc", ""), 0);
        assert_eq!(contains("", ""), 1);
        assert_eq!(contains("abc", ""), 1);
        assert_eq!(index_of("", "a"), -1);
        assert_eq!(index_of("ab", "abc"), -1);
        assert_eq!(contains("ab", "abc"), 0);
        assert_eq!(index_of("needle in a haystack", "needle"), 0);
        assert_eq!(index_of("a haystack ends in a needle", "needle"), 21);
        assert_eq!(index_of("abc", "abc"), 0);
        assert_eq!(index_of("abc", "c"), 2);
        assert_eq!(contains("abc", "c"), 1);
        assert_eq!(index_of("aaaaaaab", "ab"), 6);
        assert_eq!(index_of("aaaaaaaa", "ab"), -1);
        assert_eq!(index_of("aaaa", "aa"), 0);
        assert_eq!(contains("aaaaaaaa", "ab"), 0);
        assert_eq!(index_of("abcabd", "abd"), 3);
        assert_eq!(index_of("ababac", "abac"), 2);
        assert_eq!(index_of("ababab", "abac"), -1);
        assert_eq!(contains("xxabcxxabcdxx", "abcd"), 1);
        assert_eq!(index_of("héllo wörld", "ö"), 8);
        assert_eq!(index_of("héllo wörld", "wörld"), 7);
        assert_eq!(contains("héllo wörld", "ü"), 0);
    }

    fn repeat(text: &str, n: i64) -> Vec<u8> {
        let t = std::ffi::CString::new(text).unwrap();
        unsafe {
            let out = pith_cstring_repeat(t.as_ptr(), n);
            let bytes = with_cstr_bytes(out, <[u8]>::to_vec).unwrap();
            crate::pith_cstring_release(out);
            bytes
        }
    }

    #[test]
    fn repeat_of_the_empty_string_returns_at_once() {
        assert_eq!(repeat("", i64::MAX), b"");
        assert_eq!(repeat("", 3), b"");
        assert_eq!(repeat("ab", 3), b"ababab");
        assert_eq!(repeat("ab", 0), b"");
        assert_eq!(repeat("ab", -1), b"");
        assert_eq!(repeat("abc", i64::MAX), b"");
        assert_eq!(repeat("ab", i64::MAX), b"");
        assert_eq!(repeat("a", i64::MAX), b"");
    }

    #[test]
    fn strip_prefix_suffix_and_split_once_edge_cases() {
        unsafe {
            let s = c"https://example.com/path".as_ptr();
            let pre = c"https://".as_ptr();
            let bad = c"ftp://".as_ptr();
            let suf = c"/path".as_ptr();
            let slash = c"/".as_ptr();

            let opt_p = pith_cstring_strip_prefix(s, pre);
            assert_ne!(opt_p, 0);
            assert_eq!(*(opt_p as *const i64), 1);
            let p_str = *((opt_p as *const i64).add(1)) as *const i8;
            assert_eq!(with_cstr_bytes(p_str, <[u8]>::to_vec).unwrap(), b"example.com/path");
            crate::pith_cstring_release(p_str);
            crate::runtime_core::pith_struct_release(opt_p);

            assert_eq!(pith_cstring_strip_prefix(s, bad), 0);
            assert_eq!(pith_cstring_strip_prefix(std::ptr::null(), pre), 0);
            assert_eq!(pith_cstring_strip_prefix(s, std::ptr::null()), 0);

            let opt_s = pith_cstring_strip_suffix(s, suf);
            assert_ne!(opt_s, 0);
            assert_eq!(*(opt_s as *const i64), 1);
            let s_str = *((opt_s as *const i64).add(1)) as *const i8;
            assert_eq!(with_cstr_bytes(s_str, <[u8]>::to_vec).unwrap(), b"https://example.com");
            crate::pith_cstring_release(s_str);
            crate::runtime_core::pith_struct_release(opt_s);

            assert_eq!(pith_cstring_strip_suffix(s, bad), 0);
            assert_eq!(pith_cstring_strip_suffix(std::ptr::null(), suf), 0);

            let opt_pair = pith_cstring_split_once(c"k=v=extra".as_ptr(), c"=".as_ptr());
            assert_ne!(opt_pair, 0);
            assert_eq!(*(opt_pair as *const i64), 1);
            let pair = *((opt_pair as *const i64).add(1));
            assert_ne!(pair, 0);
            let left = *(pair as *const i64) as *const i8;
            let right = *((pair as *const i64).add(1)) as *const i8;
            assert_eq!(with_cstr_bytes(left, <[u8]>::to_vec).unwrap(), b"k");
            assert_eq!(with_cstr_bytes(right, <[u8]>::to_vec).unwrap(), b"v=extra");
            // releasing the tuple triggers `pith_string_pair_dtor`, releasing both strings
            crate::runtime_core::pith_struct_release(pair);
            crate::runtime_core::pith_struct_release(opt_pair);

            assert_eq!(pith_cstring_split_once(c"no-delim".as_ptr(), slash), 0);
            assert_eq!(pith_cstring_split_once(std::ptr::null(), slash), 0);
        }
    }

    #[test]
    fn repeat_single_byte_and_multibyte_doubling_copy_match_stdlib() {
        for pat in ["x", "ab", "abc", "1234", "hello!", "é", "日本語"] {
            for count in [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 257] {
                assert_eq!(
                    repeat(pat, count),
                    pat.repeat(count as usize).as_bytes(),
                    "repeat({pat:?}, {count})"
                );
            }
        }
    }

    extern "C" fn isolated_huge_repeat(_closure: i64) -> i64 {
        let s = c"a".as_ptr();
        let _ = unsafe { pith_cstring_repeat(s, 1i64 << 50) };
        0
    }

    extern "C" fn isolated_huge_pad_left(_closure: i64) -> i64 {
        let s = c"a".as_ptr();
        let fill = c" ".as_ptr();
        let _ = unsafe { pith_cstring_pad_left(s, 1i64 << 50, fill) };
        0
    }

    extern "C" fn isolated_huge_pad_right(_closure: i64) -> i64 {
        let s = c"a".as_ptr();
        let fill = c" ".as_ptr();
        let _ = unsafe { pith_cstring_pad_right(s, 1i64 << 50, fill) };
        0
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn isolate_call_catches_oom_in_repeat_and_pad_without_exiting() {
        for (label, func, expected_substr) in [
            (
                "repeat",
                isolated_huge_repeat as extern "C" fn(i64) -> i64,
                "repeat allocation failed",
            ),
            (
                "pad_left",
                isolated_huge_pad_left as extern "C" fn(i64) -> i64,
                "padding allocation failed",
            ),
            (
                "pad_right",
                isolated_huge_pad_right as extern "C" fn(i64) -> i64,
                "padding allocation failed",
            ),
        ] {
            let closure = crate::runtime_core::pith_closure_new(func as *const () as usize as i64);
            let msg_ptr = unsafe { crate::failure::pith_isolate_call(closure) };
            let msg = unsafe { with_cstr_bytes(msg_ptr, |b| String::from_utf8_lossy(b).into_owned()) }
                .unwrap_or_default();
            unsafe {
                crate::pith_cstring_release(msg_ptr);
                crate::runtime_core::pith_closure_release(closure);
            }
            assert!(
                msg.contains(expected_substr),
                "{label}: expected error containing {expected_substr:?}, got {msg:?}"
            );
        }
    }

    #[test]
    fn cstring_index_of_from_and_any_from_cover_simd_and_edges() {
        let hay = c"0123456789abcdef0123456789abcdef_ERROR_middle_WARN_tail_FATAL".as_ptr();
        unsafe {
            assert_eq!(pith_cstring_index_of_from(hay, c"ERROR".as_ptr(), 0), 33);
            assert_eq!(pith_cstring_index_of_from(hay, c"ERROR".as_ptr(), -10), 33);
            assert_eq!(pith_cstring_index_of_from(hay, c"ERROR".as_ptr(), 33), 33);
            assert_eq!(pith_cstring_index_of_from(hay, c"ERROR".as_ptr(), 34), -1);
            assert_eq!(pith_cstring_index_of_from(hay, c"WARN".as_ptr(), 34), 46);
            assert_eq!(pith_cstring_index_of_from(hay, c"".as_ptr(), 5), 5);
            assert_eq!(pith_cstring_index_of_from(hay, c"".as_ptr(), 9999), -1);
            assert_eq!(pith_cstring_index_of_from(std::ptr::null(), c"a".as_ptr(), 0), -1);

            let starts = c"EWF".as_ptr();
            assert_eq!(pith_cstring_index_of_any_from(hay, starts, 0), 33);
            assert_eq!(pith_cstring_index_of_any_from(hay, starts, 34), 46);
            assert_eq!(pith_cstring_index_of_any_from(hay, starts, 47), 56);
            assert_eq!(pith_cstring_index_of_any_from(hay, starts, 57), -1);
            assert_eq!(pith_cstring_index_of_any_from(hay, c"Z".as_ptr(), 0), -1);
            assert_eq!(pith_cstring_index_of_any_from(hay, c"".as_ptr(), 0), -1);
            assert_eq!(pith_cstring_index_of_any_from(hay, starts, 9999), -1);
            assert_eq!(pith_cstring_index_of_any_from(std::ptr::null(), starts, 0), -1);
        }
    }

    #[test]
    fn find_any_byte_lut_5_to_8_sets_zero_false_positives_across_boundaries() {
        let naive = |h: &[u8], set: &[u8]| h.iter().position(|b| set.contains(b));
        let sets: [&[u8]; 5] = [
            b"abcde",
            b"{}[]:,",
            b"\"\\{}[]:",
            b"\x00\x1f\x22\x5c\x7b\x7d\x80\xff",
            b"aa\x01\xfe\x7f\x80",
        ];
        // Exhaustively verify zero false positives across every byte value 0..=255
        // for every 5..=8 byte set at all positions in 0..=140.
        let all_bytes: Vec<u8> = (0u8..=255).collect();
        for set in sets {
            for start in 0..=255 {
                let hay = &all_bytes[start..];
                let expected = naive(hay, set);
                assert_eq!(find_any_byte(hay, set), expected, "set={set:?} start={start}");
                #[cfg(target_arch = "x86_64")]
                if hay.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                    assert_eq!(
                        unsafe { find_any_byte_lut_ssse3(hay, set) },
                        expected,
                        "ssse3 set={set:?} start={start}"
                    );
                }
            }
            // No-match haystacks across 0..150 bytes containing bytes sharing low or high nibbles
            // with `set` bytes (e.g. if 0x2C ',' and 0x7B '{' are in set, 0x2B '+' and 0x7C '|' share nibbles!).
            let decoy: Vec<u8> = (0u8..=255).filter(|b| !set.contains(b)).collect();
            for len in [0usize, 1, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, decoy.len()] {
                let hay = &decoy[..len];
                assert_eq!(find_any_byte(hay, set), None, "decoy set={set:?} len={len}");
                // Place a single real match at the first, middle, and last byte
                if len > 0 {
                    for &pos in &[0usize, len / 2, len - 1] {
                        let mut mutated = hay.to_vec();
                        mutated[pos] = set[set.len() - 1];
                        assert_eq!(find_any_byte(&mutated, set), Some(pos), "hit set={set:?} len={len} pos={pos}");
                    }
                }
            }
        }
    }
}

