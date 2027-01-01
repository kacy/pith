//! SIMD bitwise, popcount, and unsigned bytewise maximum kernels over raw byte buffers.
//!
//! All entry points validate null pointers and non-positive lengths before touching memory
//! and operate strictly through raw pointers so in-place aliasing (`dst == a` or `dst == b`)
//! stays sound.

pub(super) const BITOP_AND: i64 = 0;
pub(super) const BITOP_OR: i64 = 1;
pub(super) const BITOP_XOR: i64 = 2;
pub(super) const BITOP_NOT: i64 = 3;
pub(super) const BITOP_MAX_U8: i64 = 4;

/// Portable 4-way unrolled `u64` popcount with a byte tail.
///
/// # Safety
/// `ptr` must be valid for reading `len` contiguous bytes.
pub(super) unsafe fn popcount_scalar(ptr: *const u8, len: usize) -> usize {
    let mut pos = 0usize;
    let mut total = 0usize;
    while len - pos >= 32 {
        // SAFETY: `pos + 32 <= len` and caller guarantees `ptr..ptr + len` is readable.
        let (w0, w1, w2, w3) = unsafe {
            (
                std::ptr::read_unaligned(ptr.add(pos) as *const u64),
                std::ptr::read_unaligned(ptr.add(pos + 8) as *const u64),
                std::ptr::read_unaligned(ptr.add(pos + 16) as *const u64),
                std::ptr::read_unaligned(ptr.add(pos + 24) as *const u64),
            )
        };
        total += w0.count_ones() as usize
            + w1.count_ones() as usize
            + w2.count_ones() as usize
            + w3.count_ones() as usize;
        pos += 32;
    }
    while len - pos >= 8 {
        // SAFETY: `pos + 8 <= len` and caller guarantees `ptr..ptr + len` is readable.
        let w = unsafe { std::ptr::read_unaligned(ptr.add(pos) as *const u64) };
        total += w.count_ones() as usize;
        pos += 8;
    }
    while pos < len {
        // SAFETY: `pos < len` and caller guarantees `ptr..ptr + len` is readable.
        total += unsafe { (*ptr.add(pos)).count_ones() as usize };
        pos += 1;
    }
    total
}

/// Hardware `popcnt` 4-way unrolled `u64` popcount for medium x86-64 buffers.
///
/// # Safety
/// CPU must support `popcnt`, and `ptr` must be valid for reading `len` contiguous bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
pub(super) unsafe fn popcount_x86_popcnt(ptr: *const u8, len: usize) -> usize {
    let mut pos = 0usize;
    let mut total = 0usize;
    while len - pos >= 32 {
        // SAFETY: `pos + 32 <= len` and caller guarantees `ptr..ptr + len` is readable.
        let (w0, w1, w2, w3) = unsafe {
            (
                std::ptr::read_unaligned(ptr.add(pos) as *const u64),
                std::ptr::read_unaligned(ptr.add(pos + 8) as *const u64),
                std::ptr::read_unaligned(ptr.add(pos + 16) as *const u64),
                std::ptr::read_unaligned(ptr.add(pos + 24) as *const u64),
            )
        };
        total += w0.count_ones() as usize
            + w1.count_ones() as usize
            + w2.count_ones() as usize
            + w3.count_ones() as usize;
        pos += 32;
    }
    while len - pos >= 8 {
        // SAFETY: `pos + 8 <= len` and caller guarantees `ptr..ptr + len` is readable.
        let w = unsafe { std::ptr::read_unaligned(ptr.add(pos) as *const u64) };
        total += w.count_ones() as usize;
        pos += 8;
    }
    while pos < len {
        // SAFETY: `pos < len` and caller guarantees `ptr..ptr + len` is readable.
        total += unsafe { (*ptr.add(pos)).count_ones() as usize };
        pos += 1;
    }
    total
}

/// AVX2 Harley-Seal popcount (256 bytes per step) with a 32-byte `vpshufb` tail.
///
/// # Safety
/// CPU must support AVX2, and `ptr` must be valid for reading `len` contiguous bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn popcount_avx2(ptr: *const u8, len: usize) -> usize {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi64, _mm256_add_epi8, _mm256_and_si256, _mm256_loadu_si256,
        _mm256_or_si256, _mm256_sad_epu8, _mm256_set1_epi8, _mm256_setr_epi8,
        _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_slli_epi64, _mm256_srli_epi16,
        _mm256_storeu_si256, _mm256_xor_si256,
    };

    let lut = _mm256_setr_epi8(
        0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4,
        0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4,
    );
    let low_mask = _mm256_set1_epi8(0x0f);
    let zero = _mm256_setzero_si256();

    macro_rules! csa {
        ($a:expr, $b:expr, $c:expr) => {{
            let a = $a;
            let b = $b;
            let c = $c;
            let u = _mm256_xor_si256(a, b);
            let l = _mm256_xor_si256(u, c);
            let h = _mm256_or_si256(_mm256_and_si256(a, b), _mm256_and_si256(u, c));
            (h, l)
        }};
    }

    macro_rules! popcnt256 {
        ($v:expr) => {{
            let v = $v;
            let lo = _mm256_and_si256(v, low_mask);
            let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), low_mask);
            let sum = _mm256_add_epi8(_mm256_shuffle_epi8(lut, lo), _mm256_shuffle_epi8(lut, hi));
            _mm256_sad_epu8(sum, zero)
        }};
    }

    let mut pos = 0usize;
    let mut total_v = zero;

    if len >= 256 {
        let mut ones = zero;
        let mut twos = zero;
        let mut fours = zero;
        let mut acc8 = zero;

        while len - pos >= 256 {
            // SAFETY: `pos + 256 <= len` and caller guarantees `ptr..ptr + len` is readable.
            let (v0, v1, v2, v3, v4, v5, v6, v7) = unsafe {
                (
                    _mm256_loadu_si256(ptr.add(pos) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 64) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 96) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 128) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 160) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 192) as *const __m256i),
                    _mm256_loadu_si256(ptr.add(pos + 224) as *const __m256i),
                )
            };
            let (twos_a, next_ones) = csa!(ones, v0, v1);
            let (twos_b, next_ones) = csa!(next_ones, v2, v3);
            let (fours_a, next_twos) = csa!(twos, twos_a, twos_b);
            let (twos_c, next_ones) = csa!(next_ones, v4, v5);
            let (twos_d, next_ones) = csa!(next_ones, v6, v7);
            let (fours_b, next_twos) = csa!(next_twos, twos_c, twos_d);
            let (eights, next_fours) = csa!(fours, fours_a, fours_b);
            ones = next_ones;
            twos = next_twos;
            fours = next_fours;
            acc8 = _mm256_add_epi64(acc8, popcnt256!(eights));
            pos += 256;
        }

        total_v = _mm256_slli_epi64(acc8, 3);
        total_v = _mm256_add_epi64(total_v, _mm256_slli_epi64(popcnt256!(fours), 2));
        total_v = _mm256_add_epi64(total_v, _mm256_slli_epi64(popcnt256!(twos), 1));
        total_v = _mm256_add_epi64(total_v, popcnt256!(ones));
    }

    while len - pos >= 32 {
        // SAFETY: `pos + 32 <= len` and caller guarantees `ptr..ptr + len` is readable.
        let v = unsafe { _mm256_loadu_si256(ptr.add(pos) as *const __m256i) };
        total_v = _mm256_add_epi64(total_v, popcnt256!(v));
        pos += 32;
    }

    let mut lanes = [0u64; 4];
    // SAFETY: `lanes` is a 32-byte writable stack array.
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, total_v) };
    let mut total = (lanes[0] + lanes[1] + lanes[2] + lanes[3]) as usize;

    if pos < len {
        // SAFETY: Remaining slice lies within `ptr..ptr + len`.
        total += unsafe { popcount_scalar(ptr.add(pos), len - pos) };
    }
    total
}

/// NEON `vcntq_u8` popcount batched up to 31 iterations (max byte sum 248 <= 255).
///
/// # Safety
/// CPU must support NEON, and `ptr` must be valid for reading `len` contiguous bytes.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
pub(super) unsafe fn popcount_neon(ptr: *const u8, len: usize) -> usize {
    use std::arch::aarch64::{vaddlvq_u8, vaddq_u8, vcntq_u8, vdupq_n_u8, vld1q_u8};

    let zero = vdupq_n_u8(0);
    let mut pos = 0usize;
    let mut total = 0usize;

    while len - pos >= 64 {
        let mut a0 = zero;
        let mut a1 = zero;
        let mut a2 = zero;
        let mut a3 = zero;
        let iters = ((len - pos) / 64).min(31);
        for _ in 0..iters {
            // SAFETY: `pos + 64 <= len` holds for every iteration in `0..iters`.
            let (v0, v1, v2, v3) = unsafe {
                (
                    vld1q_u8(ptr.add(pos)),
                    vld1q_u8(ptr.add(pos + 16)),
                    vld1q_u8(ptr.add(pos + 32)),
                    vld1q_u8(ptr.add(pos + 48)),
                )
            };
            a0 = vaddq_u8(a0, vcntq_u8(v0));
            a1 = vaddq_u8(a1, vcntq_u8(v1));
            a2 = vaddq_u8(a2, vcntq_u8(v2));
            a3 = vaddq_u8(a3, vcntq_u8(v3));
            pos += 64;
        }
        total += vaddlvq_u8(a0) as usize
            + vaddlvq_u8(a1) as usize
            + vaddlvq_u8(a2) as usize
            + vaddlvq_u8(a3) as usize;
    }

    while len - pos >= 16 {
        // SAFETY: `pos + 16 <= len` and caller guarantees `ptr..ptr + len` is readable.
        let v = unsafe { vld1q_u8(ptr.add(pos)) };
        total += vaddlvq_u8(vcntq_u8(v)) as usize;
        pos += 16;
    }

    if pos < len {
        // SAFETY: Remaining slice lies within `ptr..ptr + len`.
        total += unsafe { popcount_scalar(ptr.add(pos), len - pos) };
    }
    total
}

/// Count the total number of set bits in `len` bytes starting at `ptr`.
/// Returns 0 if `ptr` is null or `len <= 0`.
///
/// # Safety
/// When `len > 0` and `ptr` is non-null, `ptr` must be valid for reading `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_popcount_ptr(ptr: *const u8, len: i64) -> i64 {
    if ptr.is_null() || len <= 0 {
        return 0;
    }
    let n = len as usize;
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 64 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked and `ptr..ptr + n` is readable.
            return unsafe { popcount_avx2(ptr, n) as i64 };
        }
        if n >= 8 && std::arch::is_x86_feature_detected!("popcnt") {
            // SAFETY: POPCNT availability was just checked and `ptr..ptr + n` is readable.
            return unsafe { popcount_x86_popcnt(ptr, n) as i64 };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if n >= 16 {
            // SAFETY: NEON is baseline on aarch64 and `ptr..ptr + n` is readable.
            return unsafe { popcount_neon(ptr, n) as i64 };
        }
    }
    // SAFETY: Caller guarantees `ptr..ptr + n` is readable.
    unsafe { popcount_scalar(ptr, n) as i64 }
}

/// Portable scalar bitwise / unsigned-max kernel using unaligned `u64` chunks and a byte tail.
///
/// # Safety
/// `dst` must be writable for `len` bytes, `a` must be readable for `len` bytes, and
/// when `OP != BITOP_NOT`, `b` must be readable for `len` bytes. Exact in-place aliasing
/// (`dst == a` or `dst == b`) is supported.
pub(super) unsafe fn bitop_scalar<const OP: i64>(
    dst: *mut u8,
    a: *const u8,
    b: *const u8,
    len: usize,
) {
    let mut pos = 0usize;
    if OP != BITOP_MAX_U8 {
        macro_rules! apply_u64 {
            ($va:expr, $vb_ptr:expr) => {{
                let va = $va;
                match OP {
                    BITOP_AND => va & std::ptr::read_unaligned($vb_ptr),
                    BITOP_OR => va | std::ptr::read_unaligned($vb_ptr),
                    BITOP_XOR => va ^ std::ptr::read_unaligned($vb_ptr),
                    BITOP_NOT => !va,
                    _ => va,
                }
            }};
        }

        while len - pos >= 32 {
            // SAFETY: `pos + 32 <= len`; binary ops only read `b` when `OP != BITOP_NOT`.
            unsafe {
                let r0 = apply_u64!(
                    std::ptr::read_unaligned(a.add(pos) as *const u64),
                    b.add(pos) as *const u64
                );
                let r1 = apply_u64!(
                    std::ptr::read_unaligned(a.add(pos + 8) as *const u64),
                    b.add(pos + 8) as *const u64
                );
                let r2 = apply_u64!(
                    std::ptr::read_unaligned(a.add(pos + 16) as *const u64),
                    b.add(pos + 16) as *const u64
                );
                let r3 = apply_u64!(
                    std::ptr::read_unaligned(a.add(pos + 24) as *const u64),
                    b.add(pos + 24) as *const u64
                );
                std::ptr::write_unaligned(dst.add(pos) as *mut u64, r0);
                std::ptr::write_unaligned(dst.add(pos + 8) as *mut u64, r1);
                std::ptr::write_unaligned(dst.add(pos + 16) as *mut u64, r2);
                std::ptr::write_unaligned(dst.add(pos + 24) as *mut u64, r3);
            }
            pos += 32;
        }
        while len - pos >= 8 {
            // SAFETY: `pos + 8 <= len`; binary ops only read `b` when `OP != BITOP_NOT`.
            unsafe {
                let r = apply_u64!(
                    std::ptr::read_unaligned(a.add(pos) as *const u64),
                    b.add(pos) as *const u64
                );
                std::ptr::write_unaligned(dst.add(pos) as *mut u64, r);
            }
            pos += 8;
        }
    }

    while pos < len {
        // SAFETY: `pos < len`; `b` is only dereferenced when `OP != BITOP_NOT`.
        unsafe {
            let va = *a.add(pos);
            let out = match OP {
                BITOP_AND => va & *b.add(pos),
                BITOP_OR => va | *b.add(pos),
                BITOP_XOR => va ^ *b.add(pos),
                BITOP_NOT => !va,
                BITOP_MAX_U8 => va.max(*b.add(pos)),
                _ => va,
            };
            *dst.add(pos) = out;
        }
        pos += 1;
    }
}

/// SSE2 bitwise / unsigned-max kernel (64-byte unrolled loop + 16-byte loop + scalar tail).
///
/// # Safety
/// CPU must support SSE2; pointer preconditions match [`bitop_scalar`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
pub(super) unsafe fn bitop_sse2<const OP: i64>(
    dst: *mut u8,
    a: *const u8,
    b: *const u8,
    len: usize,
) {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_loadu_si128, _mm_max_epu8, _mm_or_si128, _mm_set1_epi8,
        _mm_storeu_si128, _mm_xor_si128,
    };

    let ones = _mm_set1_epi8(-1);
    macro_rules! apply128 {
        ($va:expr, $vb_ptr:expr) => {{
            let va = $va;
            match OP {
                BITOP_AND => _mm_and_si128(va, _mm_loadu_si128($vb_ptr)),
                BITOP_OR => _mm_or_si128(va, _mm_loadu_si128($vb_ptr)),
                BITOP_XOR => _mm_xor_si128(va, _mm_loadu_si128($vb_ptr)),
                BITOP_NOT => _mm_xor_si128(va, ones),
                BITOP_MAX_U8 => _mm_max_epu8(va, _mm_loadu_si128($vb_ptr)),
                _ => va,
            }
        }};
    }

    let mut pos = 0usize;
    while len - pos >= 64 {
        // SAFETY: `pos + 64 <= len`; binary ops only touch `b` when `OP != BITOP_NOT`.
        unsafe {
            let r0 = apply128!(
                _mm_loadu_si128(a.add(pos) as *const __m128i),
                b.add(pos) as *const __m128i
            );
            let r1 = apply128!(
                _mm_loadu_si128(a.add(pos + 16) as *const __m128i),
                b.add(pos + 16) as *const __m128i
            );
            let r2 = apply128!(
                _mm_loadu_si128(a.add(pos + 32) as *const __m128i),
                b.add(pos + 32) as *const __m128i
            );
            let r3 = apply128!(
                _mm_loadu_si128(a.add(pos + 48) as *const __m128i),
                b.add(pos + 48) as *const __m128i
            );
            _mm_storeu_si128(dst.add(pos) as *mut __m128i, r0);
            _mm_storeu_si128(dst.add(pos + 16) as *mut __m128i, r1);
            _mm_storeu_si128(dst.add(pos + 32) as *mut __m128i, r2);
            _mm_storeu_si128(dst.add(pos + 48) as *mut __m128i, r3);
        }
        pos += 64;
    }
    while len - pos >= 16 {
        // SAFETY: `pos + 16 <= len`; binary ops only touch `b` when `OP != BITOP_NOT`.
        unsafe {
            let r = apply128!(
                _mm_loadu_si128(a.add(pos) as *const __m128i),
                b.add(pos) as *const __m128i
            );
            _mm_storeu_si128(dst.add(pos) as *mut __m128i, r);
        }
        pos += 16;
    }
    if pos < len {
        // SAFETY: Tail lies within bounds; `b` is not offset when `OP == BITOP_NOT`.
        unsafe {
            let b_next = if OP == BITOP_NOT { b } else { b.add(pos) };
            bitop_scalar::<OP>(dst.add(pos), a.add(pos), b_next, len - pos);
        }
    }
}

/// AVX2 bitwise / unsigned-max kernel (128-byte unrolled loop + 32-byte loop + SSE2/scalar tail).
///
/// # Safety
/// CPU must support AVX2; pointer preconditions match [`bitop_scalar`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn bitop_avx2<const OP: i64>(
    dst: *mut u8,
    a: *const u8,
    b: *const u8,
    len: usize,
) {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_loadu_si256, _mm256_max_epu8, _mm256_or_si256,
        _mm256_set1_epi8, _mm256_storeu_si256, _mm256_xor_si256,
    };

    let ones = _mm256_set1_epi8(-1);
    macro_rules! apply256 {
        ($va:expr, $vb_ptr:expr) => {{
            let va = $va;
            match OP {
                BITOP_AND => _mm256_and_si256(va, _mm256_loadu_si256($vb_ptr)),
                BITOP_OR => _mm256_or_si256(va, _mm256_loadu_si256($vb_ptr)),
                BITOP_XOR => _mm256_xor_si256(va, _mm256_loadu_si256($vb_ptr)),
                BITOP_NOT => _mm256_xor_si256(va, ones),
                BITOP_MAX_U8 => _mm256_max_epu8(va, _mm256_loadu_si256($vb_ptr)),
                _ => va,
            }
        }};
    }

    let mut pos = 0usize;
    while len - pos >= 128 {
        // SAFETY: `pos + 128 <= len`; binary ops only touch `b` when `OP != BITOP_NOT`.
        unsafe {
            let r0 = apply256!(
                _mm256_loadu_si256(a.add(pos) as *const __m256i),
                b.add(pos) as *const __m256i
            );
            let r1 = apply256!(
                _mm256_loadu_si256(a.add(pos + 32) as *const __m256i),
                b.add(pos + 32) as *const __m256i
            );
            let r2 = apply256!(
                _mm256_loadu_si256(a.add(pos + 64) as *const __m256i),
                b.add(pos + 64) as *const __m256i
            );
            let r3 = apply256!(
                _mm256_loadu_si256(a.add(pos + 96) as *const __m256i),
                b.add(pos + 96) as *const __m256i
            );
            _mm256_storeu_si256(dst.add(pos) as *mut __m256i, r0);
            _mm256_storeu_si256(dst.add(pos + 32) as *mut __m256i, r1);
            _mm256_storeu_si256(dst.add(pos + 64) as *mut __m256i, r2);
            _mm256_storeu_si256(dst.add(pos + 96) as *mut __m256i, r3);
        }
        pos += 128;
    }
    while len - pos >= 32 {
        // SAFETY: `pos + 32 <= len`; binary ops only touch `b` when `OP != BITOP_NOT`.
        unsafe {
            let r = apply256!(
                _mm256_loadu_si256(a.add(pos) as *const __m256i),
                b.add(pos) as *const __m256i
            );
            _mm256_storeu_si256(dst.add(pos) as *mut __m256i, r);
        }
        pos += 32;
    }
    if pos < len {
        // SAFETY: Tail lies within bounds; `b` is not offset when `OP == BITOP_NOT`.
        unsafe {
            let b_next = if OP == BITOP_NOT { b } else { b.add(pos) };
            let rem = len - pos;
            if rem >= 16 {
                bitop_sse2::<OP>(dst.add(pos), a.add(pos), b_next, rem);
            } else {
                bitop_scalar::<OP>(dst.add(pos), a.add(pos), b_next, rem);
            }
        }
    }
}

/// NEON bitwise / unsigned-max kernel (64-byte unrolled loop + 16-byte loop + scalar tail).
///
/// # Safety
/// CPU must support NEON; pointer preconditions match [`bitop_scalar`].
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
pub(super) unsafe fn bitop_neon<const OP: i64>(
    dst: *mut u8,
    a: *const u8,
    b: *const u8,
    len: usize,
) {
    use std::arch::aarch64::{
        vandq_u8, veorq_u8, vld1q_u8, vmaxq_u8, vmvnq_u8, vorrq_u8, vst1q_u8,
    };

    macro_rules! apply_neon {
        ($va:expr, $vb_ptr:expr) => {{
            let va = $va;
            match OP {
                BITOP_AND => vandq_u8(va, vld1q_u8($vb_ptr)),
                BITOP_OR => vorrq_u8(va, vld1q_u8($vb_ptr)),
                BITOP_XOR => veorq_u8(va, vld1q_u8($vb_ptr)),
                BITOP_NOT => vmvnq_u8(va),
                BITOP_MAX_U8 => vmaxq_u8(va, vld1q_u8($vb_ptr)),
                _ => va,
            }
        }};
    }

    let mut pos = 0usize;
    while len - pos >= 64 {
        // SAFETY: `pos + 64 <= len`; binary ops only touch `b` when `OP != BITOP_NOT`.
        unsafe {
            let r0 = apply_neon!(vld1q_u8(a.add(pos)), b.add(pos));
            let r1 = apply_neon!(vld1q_u8(a.add(pos + 16)), b.add(pos + 16));
            let r2 = apply_neon!(vld1q_u8(a.add(pos + 32)), b.add(pos + 32));
            let r3 = apply_neon!(vld1q_u8(a.add(pos + 48)), b.add(pos + 48));
            vst1q_u8(dst.add(pos), r0);
            vst1q_u8(dst.add(pos + 16), r1);
            vst1q_u8(dst.add(pos + 32), r2);
            vst1q_u8(dst.add(pos + 48), r3);
        }
        pos += 64;
    }
    while len - pos >= 16 {
        // SAFETY: `pos + 16 <= len`; binary ops only touch `b` when `OP != BITOP_NOT`.
        unsafe {
            let r = apply_neon!(vld1q_u8(a.add(pos)), b.add(pos));
            vst1q_u8(dst.add(pos), r);
        }
        pos += 16;
    }
    if pos < len {
        // SAFETY: Tail lies within bounds; `b` is not offset when `OP == BITOP_NOT`.
        unsafe {
            let b_next = if OP == BITOP_NOT { b } else { b.add(pos) };
            bitop_scalar::<OP>(dst.add(pos), a.add(pos), b_next, len - pos);
        }
    }
}

#[inline(always)]
unsafe fn dispatch_bitop<const OP: i64>(dst: *mut u8, a: *const u8, b: *const u8, len: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        if len >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked; preconditions forwarded from caller.
            unsafe { bitop_avx2::<OP>(dst, a, b, len) };
            return;
        }
        if len >= 16 {
            // SAFETY: SSE2 is baseline on x86_64; preconditions forwarded from caller.
            unsafe { bitop_sse2::<OP>(dst, a, b, len) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if len >= 16 {
            // SAFETY: NEON is baseline on aarch64; preconditions forwarded from caller.
            unsafe { bitop_neon::<OP>(dst, a, b, len) };
            return;
        }
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { bitop_scalar::<OP>(dst, a, b, len) };
}

/// Apply a bytewise SIMD operation over `len` bytes:
/// `op == 0`: AND, `1`: OR, `2`: XOR, `3`: NOT (`b` ignored), `4`: unsigned bytewise MAX.
/// No-op when `len <= 0`, `dst` or `a` is null, `b` is null for a binary op, or `op` is unknown.
/// Safe when `dst == a` or `dst == b` (in-place aliasing).
///
/// # Safety
/// When active, `dst` must be writable for `len` bytes, `a` must be readable for `len` bytes,
/// and for binary ops `b` must be readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_bytes_bitop_ptr(
    op: i64,
    dst: *mut u8,
    a: *const u8,
    b: *const u8,
    len: i64,
) {
    if len <= 0 || dst.is_null() || a.is_null() {
        return;
    }
    if op != BITOP_NOT && b.is_null() {
        return;
    }
    let n = len as usize;
    // SAFETY: Non-null pointers and positive length validated above.
    unsafe {
        match op {
            BITOP_AND => dispatch_bitop::<BITOP_AND>(dst, a, b, n),
            BITOP_OR => dispatch_bitop::<BITOP_OR>(dst, a, b, n),
            BITOP_XOR => dispatch_bitop::<BITOP_XOR>(dst, a, b, n),
            BITOP_NOT => dispatch_bitop::<BITOP_NOT>(dst, a, b, n),
            BITOP_MAX_U8 => dispatch_bitop::<BITOP_MAX_U8>(dst, a, b, n),
            _ => {}
        }
    }
}
