//! SIMD Stage-1 JSON structural character scanner (simdjson-style).
//!
//! Classifies 64-byte blocks in parallel across AVX2 (2x32B + `vpshufb`),
//! SSSE3 (4x16B + `pshufb`), SSE2 (4x16B), AArch64 NEON (4x16B + `vqtbl1q_u8`),
//! and a portable scalar fallback. Tracks backslash escape parity and string
//! interiors branchlessly across block boundaries (`pclmulqdq` when available,
//! else 6-shift prefix-XOR), rejects unescaped control bytes `< 0x20` inside
//! strings, stray backslashes outside strings, and unclosed strings, and writes
//! absolute byte offsets of `{ } [ ] : ,` outside strings plus unescaped `"`
//! directly into a primitive `List[Int]`.

use super::with_bytes;
use crate::collections::list::{with_list_mut_handle, ListTypeTag};

/// 16-byte nibble LUTs classifying `{` (0x7B), `}` (0x7D), `[` (0x5B),
/// `]` (0x5D), `:` (0x3A), `,` (0x2C) with unique bits 0..5 (zero false positives).
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
const STRUCT_LO_LUT: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x02, 0x14, 0x01, 0x28, 0x00, 0x00,
];
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
const STRUCT_HI_LUT: [u8; 16] = [
    0x00, 0x00, 0x01, 0x02, 0x00, 0x0C, 0x00, 0x30,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[derive(Clone, Copy)]
struct BlockMasks {
    bs: u64,
    quote: u64,
    structural: u64,
    ctrl: u64,
}

#[derive(Debug, Clone, Copy)]
enum ScanStatus {
    Ok(i64),
    SyntaxError,
    InvalidHandle,
    Oom,
}

/// Branchless backslash-escape parity over a 64-byte block with carry `prev_escaped`
/// (0 or 1). Returns a 64-bit mask where bit `k` is 1 iff byte `k` is escaped by
/// an unescaped `\` at `k - 1` (or by bit 63 of the previous block when `k == 0`).
#[inline(always)]
fn find_escaped(bs_bits: u64, prev_escaped: &mut u64) -> u64 {
    if bs_bits == 0 {
        let escaped = *prev_escaped;
        *prev_escaped = 0;
        return escaped;
    }
    const EVEN_BITS: u64 = 0x5555_5555_5555_5555;
    const ODD_BITS: u64 = 0xAAAA_AAAA_AAAA_AAAA;
    let escaped_by_prev = *prev_escaped;
    let bs = bs_bits & !escaped_by_prev;
    let starts = bs & !(bs << 1);
    let even_starts = starts & EVEN_BITS;
    let odd_starts = starts & ODD_BITS;
    let even_carries = bs.wrapping_add(even_starts);
    let (odd_carries, odd_overflow) = bs.overflowing_add(odd_starts);
    let escaped_from_even = (even_carries ^ bs) & ODD_BITS;
    let escaped_from_odd = (odd_carries ^ bs) & EVEN_BITS;
    *prev_escaped = u64::from(odd_overflow);
    escaped_by_prev | escaped_from_even | escaped_from_odd
}

#[inline(always)]
fn prefix_xor_scalar(mut m: u64) -> u64 {
    m ^= m << 1;
    m ^= m << 2;
    m ^= m << 4;
    m ^= m << 8;
    m ^= m << 16;
    m ^= m << 32;
    m
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq")]
#[inline]
fn prefix_xor_pclmul(m: u64) -> u64 {
    use std::arch::x86_64::{_mm_clmulepi64_si128, _mm_cvtsi128_si64, _mm_set1_epi8, _mm_set_epi64x};
    let v = _mm_set_epi64x(0, m as i64);
    let all_ones = _mm_set1_epi8(-1);
    _mm_cvtsi128_si64(_mm_clmulepi64_si128(v, all_ones, 0)) as u64
}

/// Process one 64-byte block's masks, updating carry state and appending token
/// offsets into `out`. `valid_mask` is `!0u64` for full blocks and
/// `(1u64 << tail_len) - 1` for a zero-padded final tail block.
#[inline(always)]
fn process_block_masks(
    mut masks: BlockMasks,
    valid_mask: u64,
    base: i64,
    prev_escaped: &mut u64,
    prev_in_string: &mut u64,
    out: &mut Vec<i64>,
    prefix_xor: impl Fn(u64) -> u64,
) -> ScanStatus {
    masks.bs &= valid_mask;
    masks.quote &= valid_mask;
    masks.structural &= valid_mask;
    masks.ctrl &= valid_mask;

    let escaped = find_escaped(masks.bs, prev_escaped);
    let unescaped_quotes = masks.quote & !escaped;
    let in_string = prefix_xor(unescaped_quotes) ^ *prev_in_string;
    *prev_in_string = ((in_string as i64) >> 63) as u64;

    // RFC 8259: raw control characters (< 0x20) inside strings and stray
    // backslashes outside strings are syntax errors.
    if ((masks.ctrl & in_string) | (masks.bs & !in_string)) != 0 {
        return ScanStatus::SyntaxError;
    }

    let emit_mask = (masks.structural & !in_string) | unescaped_quotes;
    if emit_mask != 0 {
        let needed = emit_mask.count_ones() as usize;
        if out.capacity() - out.len() < needed {
            let grow = needed.max(out.len().min(65536));
            if out.try_reserve(grow).is_err() {
                return ScanStatus::Oom;
            }
        }
        let old_len = out.len();
        // SAFETY: `out.capacity() - old_len >= needed`, and the loop writes
        // exactly `needed == emit_mask.count_ones()` initialized `i64` offsets.
        unsafe {
            let mut dst = out.as_mut_ptr().add(old_len);
            let mut m = emit_mask;
            while m != 0 {
                let bit = m.trailing_zeros() as i64;
                dst.write(base + bit);
                dst = dst.add(1);
                m &= m - 1;
            }
            out.set_len(old_len + needed);
        }
    }
    ScanStatus::Ok(0)
}

#[cfg(any(
    test,
    not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))
))]
#[inline(always)]
fn classify_block_scalar(block: &[u8; 64]) -> BlockMasks {
    let mut bs = 0u64;
    let mut quote = 0u64;
    let mut structural = 0u64;
    let mut ctrl = 0u64;
    for (i, &b) in block.iter().enumerate() {
        let bit = 1u64 << i;
        match b {
            b'\\' => bs |= bit,
            b'"' => quote |= bit,
            b'{' | b'}' | b'[' | b']' | b':' | b',' => structural |= bit,
            0x00..=0x1F => ctrl |= bit,
            _ => {}
        }
    }
    BlockMasks {
        bs,
        quote,
        structural,
        ctrl,
    }
}

#[cfg(any(
    test,
    not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))
))]
fn scan_range_scalar(data: &[u8], start: usize, end: usize, out: &mut Vec<i64>) -> ScanStatus {
    let slice = &data[start..end];
    let mut prev_escaped = 0u64;
    let mut prev_in_string = 0u64;
    let mut off = 0usize;
    while off + 64 <= slice.len() {
        let mut block = [0u8; 64];
        block.copy_from_slice(&slice[off..off + 64]);
        let masks = classify_block_scalar(&block);
        match process_block_masks(
            masks,
            u64::MAX,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            prefix_xor_scalar,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
        off += 64;
    }
    let rem = slice.len() - off;
    if rem > 0 {
        let mut tail = [0u8; 64];
        tail[..rem].copy_from_slice(&slice[off..]);
        let masks = classify_block_scalar(&tail);
        let valid_mask = (1u64 << rem) - 1;
        match process_block_masks(
            masks,
            valid_mask,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            prefix_xor_scalar,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
    }
    if prev_in_string != 0 {
        return ScanStatus::SyntaxError;
    }
    ScanStatus::Ok(out.len() as i64)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn classify_block_avx2(
    ptr: *const u8,
    lo_tbl: std::arch::x86_64::__m256i,
    hi_tbl: std::arch::x86_64::__m256i,
) -> BlockMasks {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
        _mm256_set1_epi8, _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_srli_epi16,
    };
    let nib_mask = _mm256_set1_epi8(0x0F);
    let ctrl_mask = _mm256_set1_epi8(0xE0u8 as i8);
    let zero = _mm256_setzero_si256();
    let v_bs = _mm256_set1_epi8(b'\\' as i8);
    let v_qt = _mm256_set1_epi8(b'"' as i8);

    // SAFETY: Caller guarantees `ptr` points to 64 readable bytes.
    let (v0, v1) = unsafe {
        (
            _mm256_loadu_si256(ptr as *const __m256i),
            _mm256_loadu_si256(ptr.add(32) as *const __m256i),
        )
    };

    let bs0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, v_bs)) as u32 as u64;
    let bs1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, v_bs)) as u32 as u64;

    let qt0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, v_qt)) as u32 as u64;
    let qt1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, v_qt)) as u32 as u64;

    let c0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(v0, ctrl_mask), zero)) as u32 as u64;
    let c1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(v1, ctrl_mask), zero)) as u32 as u64;

    let s0_hit = _mm256_and_si256(
        _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(v0, nib_mask)),
        _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(v0, 4), nib_mask)),
    );
    let s1_hit = _mm256_and_si256(
        _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(v1, nib_mask)),
        _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(v1, 4), nib_mask)),
    );
    let st0 = (!(_mm256_movemask_epi8(_mm256_cmpeq_epi8(s0_hit, zero)) as u32)) as u64;
    let st1 = (!(_mm256_movemask_epi8(_mm256_cmpeq_epi8(s1_hit, zero)) as u32)) as u64;

    BlockMasks {
        bs: bs0 | (bs1 << 32),
        quote: qt0 | (qt1 << 32),
        structural: st0 | (st1 << 32),
        ctrl: c0 | (c1 << 32),
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn scan_range_avx2(
    data: &[u8],
    start: usize,
    end: usize,
    out: &mut Vec<i64>,
    use_pclmul: bool,
) -> ScanStatus {
    use std::arch::x86_64::{__m128i, _mm256_broadcastsi128_si256, _mm_loadu_si128};
    // SAFETY: `STRUCT_LO_LUT` and `STRUCT_HI_LUT` are 16-byte static arrays.
    let (lo_tbl, hi_tbl) = unsafe {
        (
            _mm256_broadcastsi128_si256(_mm_loadu_si128(STRUCT_LO_LUT.as_ptr() as *const __m128i)),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(STRUCT_HI_LUT.as_ptr() as *const __m128i)),
        )
    };
    let slice = &data[start..end];
    let ptr = slice.as_ptr();
    let mut prev_escaped = 0u64;
    let mut prev_in_string = 0u64;
    let mut off = 0usize;

    let px = |m: u64| -> u64 {
        if use_pclmul {
            // SAFETY: Caller verified `is_x86_feature_detected!("pclmulqdq")` before setting `use_pclmul`.
            unsafe { prefix_xor_pclmul(m) }
        } else {
            prefix_xor_scalar(m)
        }
    };

    while off + 64 <= slice.len() {
        // SAFETY: `off + 64 <= slice.len()`, so 64 bytes at `ptr.add(off)` are readable.
        let masks = classify_block_avx2(unsafe { ptr.add(off) }, lo_tbl, hi_tbl);
        match process_block_masks(
            masks,
            u64::MAX,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            px,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
        off += 64;
    }
    let rem = slice.len() - off;
    if rem > 0 {
        let mut tail = [0u8; 64];
        tail[..rem].copy_from_slice(&slice[off..]);
        let masks = classify_block_avx2(tail.as_ptr(), lo_tbl, hi_tbl);
        let valid_mask = (1u64 << rem) - 1;
        match process_block_masks(
            masks,
            valid_mask,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            px,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
    }
    if prev_in_string != 0 {
        return ScanStatus::SyntaxError;
    }
    ScanStatus::Ok(out.len() as i64)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn classify_block_sse2(ptr: *const u8) -> BlockMasks {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128,
        _mm_set1_epi8, _mm_setzero_si128,
    };
    let ctrl_mask = _mm_set1_epi8(0xE0u8 as i8);
    let zero = _mm_setzero_si128();
    let v_bs = _mm_set1_epi8(b'\\' as i8);
    let v_qt = _mm_set1_epi8(b'"' as i8);
    let v_lb = _mm_set1_epi8(b'{' as i8);
    let v_rb = _mm_set1_epi8(b'}' as i8);
    let v_ls = _mm_set1_epi8(b'[' as i8);
    let v_rs = _mm_set1_epi8(b']' as i8);
    let v_cl = _mm_set1_epi8(b':' as i8);
    let v_cm = _mm_set1_epi8(b',' as i8);

    let mut bs = 0u64;
    let mut quote = 0u64;
    let mut structural = 0u64;
    let mut ctrl = 0u64;
    for lane in 0..4usize {
        let shift = lane * 16;
        // SAFETY: Caller guarantees `ptr` points to 64 readable bytes; `lane * 16 + 16 <= 64`.
        let v = unsafe { _mm_loadu_si128(ptr.add(shift) as *const __m128i) };
        bs |= ((_mm_movemask_epi8(_mm_cmpeq_epi8(v, v_bs)) as u32) as u64) << shift;
        quote |= ((_mm_movemask_epi8(_mm_cmpeq_epi8(v, v_qt)) as u32) as u64) << shift;
        ctrl |= ((_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(v, ctrl_mask), zero)) as u32)
            as u64)
            << shift;
        let s_a = _mm_or_si128(_mm_cmpeq_epi8(v, v_lb), _mm_cmpeq_epi8(v, v_rb));
        let s_b = _mm_or_si128(_mm_cmpeq_epi8(v, v_ls), _mm_cmpeq_epi8(v, v_rs));
        let s_c = _mm_or_si128(_mm_cmpeq_epi8(v, v_cl), _mm_cmpeq_epi8(v, v_cm));
        let s = _mm_or_si128(_mm_or_si128(s_a, s_b), s_c);
        structural |= ((_mm_movemask_epi8(s) as u32) as u64) << shift;
    }
    BlockMasks {
        bs,
        quote,
        structural,
        ctrl,
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn scan_range_sse2(
    data: &[u8],
    start: usize,
    end: usize,
    out: &mut Vec<i64>,
    use_pclmul: bool,
) -> ScanStatus {
    let slice = &data[start..end];
    let ptr = slice.as_ptr();
    let mut prev_escaped = 0u64;
    let mut prev_in_string = 0u64;
    let mut off = 0usize;

    let px = |m: u64| -> u64 {
        if use_pclmul {
            // SAFETY: Caller verified `is_x86_feature_detected!("pclmulqdq")` before setting `use_pclmul`.
            unsafe { prefix_xor_pclmul(m) }
        } else {
            prefix_xor_scalar(m)
        }
    };

    while off + 64 <= slice.len() {
        // SAFETY: `off + 64 <= slice.len()`.
        let masks = classify_block_sse2(unsafe { ptr.add(off) });
        match process_block_masks(
            masks,
            u64::MAX,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            px,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
        off += 64;
    }
    let rem = slice.len() - off;
    if rem > 0 {
        let mut tail = [0u8; 64];
        tail[..rem].copy_from_slice(&slice[off..]);
        let masks = classify_block_sse2(tail.as_ptr());
        let valid_mask = (1u64 << rem) - 1;
        match process_block_masks(
            masks,
            valid_mask,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            px,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
    }
    if prev_in_string != 0 {
        return ScanStatus::SyntaxError;
    }
    ScanStatus::Ok(out.len() as i64)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline(always)]
unsafe fn neon_movemask_4x16(
    p0: std::arch::aarch64::uint8x16_t,
    p1: std::arch::aarch64::uint8x16_t,
    p2: std::arch::aarch64::uint8x16_t,
    p3: std::arch::aarch64::uint8x16_t,
    bit_mask: std::arch::aarch64::uint8x16_t,
) -> u64 {
    use std::arch::aarch64::{vandq_u8, vgetq_lane_u64, vpaddq_u8, vreinterpretq_u64_u8};
    let t0 = vandq_u8(p0, bit_mask);
    let t1 = vandq_u8(p1, bit_mask);
    let t2 = vandq_u8(p2, bit_mask);
    let t3 = vandq_u8(p3, bit_mask);
    let sum0 = vpaddq_u8(t0, t1);
    let sum1 = vpaddq_u8(t2, t3);
    let sum = vpaddq_u8(sum0, sum1);
    let packed = vpaddq_u8(sum, sum);
    vgetq_lane_u64(vreinterpretq_u64_u8(packed), 0)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn classify_block_neon(
    ptr: *const u8,
    lo_tbl: std::arch::aarch64::uint8x16_t,
    hi_tbl: std::arch::aarch64::uint8x16_t,
    bit_mask: std::arch::aarch64::uint8x16_t,
) -> BlockMasks {
    use std::arch::aarch64::{
        vandq_u8, vceqq_u8, vceqzq_u8, vcltq_u8, vdupq_n_u8, vld1q_u8, vmvnq_u8, vqtbl1q_u8,
        vshrq_n_u8,
    };
    let nib_mask = vdupq_n_u8(0x0F);
    let v_bs = vdupq_n_u8(b'\\');
    let v_qt = vdupq_n_u8(b'"');
    let v_20 = vdupq_n_u8(0x20);

    // SAFETY: Caller guarantees `ptr` points to 64 readable bytes.
    let (v0, v1, v2, v3) = unsafe {
        (
            vld1q_u8(ptr),
            vld1q_u8(ptr.add(16)),
            vld1q_u8(ptr.add(32)),
            vld1q_u8(ptr.add(48)),
        )
    };

    let bs = unsafe {
        neon_movemask_4x16(
            vceqq_u8(v0, v_bs),
            vceqq_u8(v1, v_bs),
            vceqq_u8(v2, v_bs),
            vceqq_u8(v3, v_bs),
            bit_mask,
        )
    };
    let quote = unsafe {
        neon_movemask_4x16(
            vceqq_u8(v0, v_qt),
            vceqq_u8(v1, v_qt),
            vceqq_u8(v2, v_qt),
            vceqq_u8(v3, v_qt),
            bit_mask,
        )
    };
    let ctrl = unsafe {
        neon_movemask_4x16(
            vcltq_u8(v0, v_20),
            vcltq_u8(v1, v_20),
            vcltq_u8(v2, v_20),
            vcltq_u8(v3, v_20),
            bit_mask,
        )
    };
    let s0 = vmvnq_u8(vceqzq_u8(vandq_u8(
        vqtbl1q_u8(lo_tbl, vandq_u8(v0, nib_mask)),
        vqtbl1q_u8(hi_tbl, vshrq_n_u8(v0, 4)),
    )));
    let s1 = vmvnq_u8(vceqzq_u8(vandq_u8(
        vqtbl1q_u8(lo_tbl, vandq_u8(v1, nib_mask)),
        vqtbl1q_u8(hi_tbl, vshrq_n_u8(v1, 4)),
    )));
    let s2 = vmvnq_u8(vceqzq_u8(vandq_u8(
        vqtbl1q_u8(lo_tbl, vandq_u8(v2, nib_mask)),
        vqtbl1q_u8(hi_tbl, vshrq_n_u8(v2, 4)),
    )));
    let s3 = vmvnq_u8(vceqzq_u8(vandq_u8(
        vqtbl1q_u8(lo_tbl, vandq_u8(v3, nib_mask)),
        vqtbl1q_u8(hi_tbl, vshrq_n_u8(v3, 4)),
    )));
    let structural = unsafe { neon_movemask_4x16(s0, s1, s2, s3, bit_mask) };
    BlockMasks {
        bs,
        quote,
        structural,
        ctrl,
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn scan_range_neon(data: &[u8], start: usize, end: usize, out: &mut Vec<i64>) -> ScanStatus {
    use std::arch::aarch64::vld1q_u8;
    const BIT_MASK_BYTES: [u8; 16] = [
        0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80,
        0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80,
    ];
    // SAFETY: All three lookup arrays are 16-byte static arrays.
    let (lo_tbl, hi_tbl, bit_mask) = unsafe {
        (
            vld1q_u8(STRUCT_LO_LUT.as_ptr()),
            vld1q_u8(STRUCT_HI_LUT.as_ptr()),
            vld1q_u8(BIT_MASK_BYTES.as_ptr()),
        )
    };
    let slice = &data[start..end];
    let ptr = slice.as_ptr();
    let mut prev_escaped = 0u64;
    let mut prev_in_string = 0u64;
    let mut off = 0usize;

    while off + 64 <= slice.len() {
        // SAFETY: `off + 64 <= slice.len()`.
        let masks = unsafe { classify_block_neon(ptr.add(off), lo_tbl, hi_tbl, bit_mask) };
        match process_block_masks(
            masks,
            u64::MAX,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            prefix_xor_scalar,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
        off += 64;
    }
    let rem = slice.len() - off;
    if rem > 0 {
        let mut tail = [0u8; 64];
        tail[..rem].copy_from_slice(&slice[off..]);
        // SAFETY: `tail` is 64 readable bytes.
        let masks = unsafe { classify_block_neon(tail.as_ptr(), lo_tbl, hi_tbl, bit_mask) };
        let valid_mask = (1u64 << rem) - 1;
        match process_block_masks(
            masks,
            valid_mask,
            (start + off) as i64,
            &mut prev_escaped,
            &mut prev_in_string,
            out,
            prefix_xor_scalar,
        ) {
            ScanStatus::Ok(_) => {}
            err => return err,
        }
    }
    if prev_in_string != 0 {
        return ScanStatus::SyntaxError;
    }
    ScanStatus::Ok(out.len() as i64)
}

fn scan_json_structural_slice(data: &[u8], start: usize, end: usize, out: &mut Vec<i64>) -> ScanStatus {
    let span = end - start;
    if span == 0 {
        return ScanStatus::Ok(0);
    }
    let hint = (span / 8).saturating_add(16);
    if out.capacity() < hint && out.try_reserve(hint - out.len()).is_err() {
        return ScanStatus::Oom;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let use_pclmul = std::arch::is_x86_feature_detected!("pclmulqdq");
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 (and `pclmulqdq` when `use_pclmul`) were just verified on this CPU.
            return unsafe { scan_range_avx2(data, start, end, out, use_pclmul) };
        }
        // SAFETY: SSE2 is part of the x86_64 baseline (and `pclmulqdq` verified when `use_pclmul`).
        return unsafe { scan_range_sse2(data, start, end, out, use_pclmul) };
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        // SAFETY: NEON is mandatory on AArch64.
        return unsafe { scan_range_neon(data, start, end, out) };
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        scan_range_scalar(data, start, end, out)
    }
}

/// Scan `handle[start..end)` for JSON structural characters (`{ } [ ] : ,`
/// outside strings and unescaped `"`), writing their absolute byte offsets into
/// `out_list` (which must be a primitive `List[Int]`, cleared first).
///
/// Returns:
/// - `>= 0`: number of emitted structural token offsets
/// - `-1`: JSON string syntax error (unescaped control byte `< 0x20` inside a
///   string, stray backslash outside a string, or unclosed string at `end`)
/// - `-2`: invalid `Bytes` handle or invalid/non-primitive `List[Int]` handle
///
/// # Safety
/// `handle` must be a valid `PithBytes` handle or garbage; `out_list` must be a
/// valid primitive `List[Int]` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_scan_json_structural(
    handle: i64,
    start: i64,
    end: i64,
    out_list: i64,
) -> i64 {
    // SAFETY: `PithBytes` and `ListImpl` are disjoint handle types; both are
    // magic-validated before borrowing.
    let outcome = unsafe {
        with_bytes(handle, |data| {
            with_list_mut_handle(out_list, |list| {
                if list.type_tag != ListTypeTag::Primitive || !list.uses_value_storage() {
                    return ScanStatus::InvalidHandle;
                }
                let len = data.len() as i64;
                let s = start.max(0).min(len) as usize;
                let e = end.max(s as i64).min(len) as usize;
                list.values8.clear();
                let status = scan_json_structural_slice(data, s, e, &mut list.values8);
                if matches!(status, ScanStatus::SyntaxError | ScanStatus::Oom) {
                    list.values8.clear();
                }
                list.sync_value_view();
                status
            })
            .unwrap_or(ScanStatus::InvalidHandle)
        })
        .unwrap_or(ScanStatus::InvalidHandle)
    };

    match outcome {
        ScanStatus::Ok(n) => n,
        ScanStatus::SyntaxError => -1,
        ScanStatus::InvalidHandle => -2,
        ScanStatus::Oom => crate::failure::fail_static("json structural scan allocation failed"),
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

    /// Simple byte-by-byte reference oracle matching the exact Stage-1 specification.
    fn reference_scan(data: &[u8], start: usize, end: usize) -> Result<Vec<i64>, ()> {
        let mut out = Vec::new();
        let mut in_string = false;
        let mut escaped = false;
        for (idx, &b) in data[start..end].iter().enumerate() {
            let abs = (start + idx) as i64;
            if in_string {
                if b < 0x20 {
                    return Err(());
                }
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                    out.push(abs);
                }
            } else {
                match b {
                    b'\\' => return Err(()),
                    b'"' => {
                        in_string = true;
                        out.push(abs);
                    }
                    b'{' | b'}' | b'[' | b']' | b':' | b',' => out.push(abs),
                    _ => {}
                }
            }
        }
        if in_string {
            return Err(());
        }
        Ok(out)
    }

    fn run_all_backends(data: &[u8], start: usize, end: usize) {
        let expected = reference_scan(data, start, end);

        let mut sc_out = Vec::new();
        let sc = scan_range_scalar(data, start, end, &mut sc_out);
        match (&expected, sc) {
            (Ok(exp), ScanStatus::Ok(n)) => {
                assert_eq!(n as usize, exp.len());
                assert_eq!(&sc_out, exp);
            }
            (Err(()), ScanStatus::SyntaxError) => {}
            other => panic!("scalar mismatch: expected={expected:?} got={other:?}"),
        }

        let mut auto_out = Vec::new();
        let auto = scan_json_structural_slice(data, start, end, &mut auto_out);
        match (&expected, auto) {
            (Ok(exp), ScanStatus::Ok(n)) => {
                assert_eq!(n as usize, exp.len());
                assert_eq!(&auto_out, exp);
            }
            (Err(()), ScanStatus::SyntaxError) => {}
            other => panic!("auto mismatch: expected={expected:?} got={other:?}"),
        }

        #[cfg(target_arch = "x86_64")]
        {
            for use_pclmul in [false, true] {
                if use_pclmul && !std::arch::is_x86_feature_detected!("pclmulqdq") {
                    continue;
                }
                let mut sse_out = Vec::new();
                let sse = unsafe { scan_range_sse2(data, start, end, &mut sse_out, use_pclmul) };
                match (&expected, sse) {
                    (Ok(exp), ScanStatus::Ok(n)) => {
                        assert_eq!(n as usize, exp.len());
                        assert_eq!(&sse_out, exp);
                    }
                    (Err(()), ScanStatus::SyntaxError) => {}
                    other => panic!("sse2(pclmul={use_pclmul}) mismatch: expected={expected:?} got={other:?}"),
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    let mut avx_out = Vec::new();
                    let avx = unsafe { scan_range_avx2(data, start, end, &mut avx_out, use_pclmul) };
                    match (&expected, avx) {
                        (Ok(exp), ScanStatus::Ok(n)) => {
                            assert_eq!(n as usize, exp.len());
                            assert_eq!(&avx_out, exp);
                        }
                        (Err(()), ScanStatus::SyntaxError) => {}
                        other => panic!("avx2(pclmul={use_pclmul}) mismatch: expected={expected:?} got={other:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn find_escaped_matches_bit_loop_across_boundary_runs() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for trial in 0..2000 {
            let mut prev_fast = (trial & 1) as u64;
            let mut prev_ref = prev_fast != 0;
            for _block in 0..4 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                // Mix dense, sparse, and boundary-straddling backslash patterns.
                let bs = match trial % 5 {
                    0 => rng,
                    1 => rng & (rng >> 1),
                    2 => 0xFFFF_FFFF_FFFF_FFFFu64 >> (rng & 63),
                    3 => 0xFFFF_FFFF_FFFF_FFFFu64 << (rng & 63),
                    _ => rng | (1u64 << 63) | 1,
                };
                let got = find_escaped(bs, &mut prev_fast);
                let mut exp = 0u64;
                for bit in 0..64 {
                    if prev_ref {
                        exp |= 1u64 << bit;
                        prev_ref = false;
                    } else if (bs >> bit) & 1 != 0 {
                        prev_ref = true;
                    }
                }
                assert_eq!(got, exp, "trial={trial} bs={bs:#018x}");
                assert_eq!(prev_fast != 0, prev_ref, "carry trial={trial} bs={bs:#018x}");
            }
        }
    }

    #[test]
    fn json_structural_handles_escapes_boundaries_control_chars_and_subranges() {
        let samples: &[&[u8]] = &[
            b"",
            b"{}",
            b"{\"id\":42,\"msg\":\"hello, {world}: [1,2]\",\"ok\":true}\n",
            b"{\"esc\":\"a\\\"b\\\\c\\\\\\\"d\\\\\\\\\"}",
            // Escape runs crossing byte 63 -> 64 boundary (odd and even lengths).
            b"{\"pad\":\"0123456789012345678901234567890123456789012345678901234\\\"still_in\"}",
            b"{\"pad\":\"012345678901234567890123456789012345678901234567890123\\\\\",\"next\":1}",
            b"{\"pad\":\"01234567890123456789012345678901234567890123456789012\\\\\\\"in\"}",
            // Closing quote at exact byte 63, opening quote at byte 63.
            b"{\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\":\"x\"}",
            b"{\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\":\"y\"}",
            // Control chars outside strings are valid whitespace (\t, \n, \r).
            b"{\n\t\"k\"\r\n:\t[1,\n2]\n}",
            // Invalid: unescaped control char inside string (newline, NUL, 0x1F).
            b"{\"bad\":\"line1\nline2\"}",
            b"{\"bad\":\"a\x00b\"}",
            b"{\"bad\":\"a\x1fb\"}",
            // Invalid: control char preceded by backslash (still raw < 0x20, forbidden by RFC 8259).
            b"{\"bad\":\"a\\\nb\"}",
            // Invalid: unclosed string (at end, and with trailing escaped quote).
            b"{\"unclosed\":\"abc",
            b"{\"unclosed\":\"abc\\\"",
            // Invalid: stray backslash outside string.
            b"{\\\"a\\\":1}",
            b"{\"a\":1}\\",
        ];
        for sample in samples {
            run_all_backends(sample, 0, sample.len());
        }
        // Subrange offset check (`start > 0`).
        let ndjson = b"{\"a\":1}\n{\"b\":\"x,y\"}\n{\"c\":3}\n";
        run_all_backends(ndjson, 8, 19);
        run_all_backends(ndjson, 0, ndjson.len());
    }

    #[test]
    fn json_structural_ffi_checks_handles_list_sync_and_reuse() {
        unsafe {
            let doc = pith_bytes_from_slice(b"{\"a\":[1,2],\"b\":\"x\\\"y\"}");
            let out = pith_list_new_default();
            // Pre-populate `out` to verify clearing + syncing.
            pith_list_push_value(out, 999);
            let n = pith_bytes_scan_json_structural(doc, 0, 1000, out.ptr as i64);
            let exp = reference_scan(b"{\"a\":[1,2],\"b\":\"x\\\"y\"}", 0, 22).unwrap();
            assert_eq!(n, exp.len() as i64);
            assert_eq!(pith_list_len(out), exp.len() as i64);
            for (i, &want) in exp.iter().enumerate() {
                assert_eq!(pith_list_get_value(out, i as i64), want);
            }

            // Syntax error clears `out` and returns -1.
            let bad = pith_bytes_from_slice(b"{\"unclosed\":\"oops");
            assert_eq!(pith_bytes_scan_json_structural(bad, 0, 17, out.ptr as i64), -1);
            assert_eq!(pith_list_len(out), 0);

            // Invalid handles and wrong list tag return -2.
            assert_eq!(pith_bytes_scan_json_structural(0, 0, 10, out.ptr as i64), -2);
            assert_eq!(pith_bytes_scan_json_structural(doc, 0, 10, 0), -2);
            let slist = pith_list_new_cstr();
            assert_eq!(pith_bytes_scan_json_structural(doc, 0, 10, slist.ptr as i64), -2);

            pith_list_release_handle(slist.ptr as i64);
            pith_list_release_handle(out.ptr as i64);
            pith_bytes_release(bad);
            pith_bytes_release(doc);
        }
    }
}
