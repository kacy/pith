//! Runtime-dispatched SIMD kernels for packed little-endian `f32` vectors.
//!
//! Dispatches to AVX-512F, AVX2+FMA, or SSE2 on x86-64, NEON on little-endian
//! aarch64, and a 4-way unrolled scalar implementation elsewhere. All byte
//! pointers may have arbitrary alignment.

const MAX_F32_DIMS: usize = (isize::MAX as usize) / 4;
const MAX_F64_DIMS: usize = (isize::MAX as usize) / 8;

#[inline(always)]
fn valid_dims(dims: i64, max: usize) -> Option<usize> {
    if dims <= 0 {
        return None;
    }
    let n = usize::try_from(dims).ok()?;
    (n <= max).then_some(n)
}

#[inline(always)]
unsafe fn read_f32_le(ptr: *const u8) -> f32 {
    // SAFETY: Caller guarantees 4 readable bytes at `ptr`.
    let bytes = unsafe { std::ptr::read_unaligned(ptr as *const [u8; 4]) };
    f32::from_le_bytes(bytes)
}

#[inline(always)]
unsafe fn write_f32_le(ptr: *mut u8, val: f32) {
    // SAFETY: Caller guarantees 4 writable bytes at `ptr`.
    unsafe { std::ptr::write_unaligned(ptr as *mut [u8; 4], val.to_le_bytes()) };
}

#[inline(always)]
unsafe fn read_f64_unaligned(ptr: *const f64) -> f64 {
    // SAFETY: Caller guarantees 8 readable bytes at `ptr`.
    unsafe { std::ptr::read_unaligned(ptr) }
}

#[inline(always)]
unsafe fn write_f64_unaligned(ptr: *mut f64, val: f64) {
    // SAFETY: Caller guarantees 8 writable bytes at `ptr`.
    unsafe { std::ptr::write_unaligned(ptr, val) };
}

// ---------------------------------------------------------------------------
// Portable scalar kernels (f64 overflow fallbacks and portable target path)
// ---------------------------------------------------------------------------

unsafe fn scalar_cosine_parts(a: *const u8, b: *const u8, n: usize) -> (f64, f64, f64) {
    let mut dot0 = 0.0f64;
    let mut dot1 = 0.0f64;
    let mut na0 = 0.0f64;
    let mut na1 = 0.0f64;
    let mut nb0 = 0.0f64;
    let mut nb1 = 0.0f64;
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so `off + 16 <= n * 4` bytes are readable in both buffers.
        unsafe {
            let a0 = read_f32_le(a.add(off)) as f64;
            let b0 = read_f32_le(b.add(off)) as f64;
            let a1 = read_f32_le(a.add(off + 4)) as f64;
            let b1 = read_f32_le(b.add(off + 4)) as f64;
            let a2 = read_f32_le(a.add(off + 8)) as f64;
            let b2 = read_f32_le(b.add(off + 8)) as f64;
            let a3 = read_f32_le(a.add(off + 12)) as f64;
            let b3 = read_f32_le(b.add(off + 12)) as f64;
            dot0 += a0 * b0 + a2 * b2;
            dot1 += a1 * b1 + a3 * b3;
            na0 += a0 * a0 + a2 * a2;
            na1 += a1 * a1 + a3 * a3;
            nb0 += b0 * b0 + b2 * b2;
            nb1 += b1 * b1 + b3 * b3;
        }
        i += 4;
    }
    let mut dot = dot0 + dot1;
    let mut na = na0 + na1;
    let mut nb = nb0 + nb1;
    while i < n {
        let off = i * 4;
        // SAFETY: `i < n`, so 4 bytes at `off` are readable in both buffers.
        unsafe {
            let va = read_f32_le(a.add(off)) as f64;
            let vb = read_f32_le(b.add(off)) as f64;
            dot += va * vb;
            na += va * va;
            nb += vb * vb;
        }
        i += 1;
    }
    (dot, na, nb)
}

unsafe fn scalar_norm_sq(a: *const u8, n: usize) -> f64 {
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so `off + 16 <= n * 4` bytes are readable.
        unsafe {
            let v0 = read_f32_le(a.add(off)) as f64;
            let v1 = read_f32_le(a.add(off + 4)) as f64;
            let v2 = read_f32_le(a.add(off + 8)) as f64;
            let v3 = read_f32_le(a.add(off + 12)) as f64;
            s0 += v0 * v0;
            s1 += v1 * v1;
            s2 += v2 * v2;
            s3 += v3 * v3;
        }
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < n {
        let off = i * 4;
        // SAFETY: `i < n`, so 4 bytes at `off` are readable.
        unsafe {
            let v = read_f32_le(a.add(off)) as f64;
            sum += v * v;
        }
        i += 1;
    }
    sum
}

unsafe fn scalar_dot(a: *const u8, b: *const u8, n: usize) -> f64 {
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so `off + 16 <= n * 4` bytes are readable in both buffers.
        unsafe {
            s0 += (read_f32_le(a.add(off)) as f64) * (read_f32_le(b.add(off)) as f64);
            s1 += (read_f32_le(a.add(off + 4)) as f64) * (read_f32_le(b.add(off + 4)) as f64);
            s2 += (read_f32_le(a.add(off + 8)) as f64) * (read_f32_le(b.add(off + 8)) as f64);
            s3 += (read_f32_le(a.add(off + 12)) as f64) * (read_f32_le(b.add(off + 12)) as f64);
        }
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < n {
        let off = i * 4;
        // SAFETY: `i < n`, so 4 bytes at `off` are readable in both buffers.
        unsafe {
            sum += (read_f32_le(a.add(off)) as f64) * (read_f32_le(b.add(off)) as f64);
        }
        i += 1;
    }
    sum
}

unsafe fn scalar_l2_sq(a: *const u8, b: *const u8, n: usize) -> f64 {
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so `off + 16 <= n * 4` bytes are readable in both buffers.
        unsafe {
            let d0 = (read_f32_le(a.add(off)) as f64) - (read_f32_le(b.add(off)) as f64);
            let d1 = (read_f32_le(a.add(off + 4)) as f64) - (read_f32_le(b.add(off + 4)) as f64);
            let d2 = (read_f32_le(a.add(off + 8)) as f64) - (read_f32_le(b.add(off + 8)) as f64);
            let d3 = (read_f32_le(a.add(off + 12)) as f64) - (read_f32_le(b.add(off + 12)) as f64);
            s0 += d0 * d0;
            s1 += d1 * d1;
            s2 += d2 * d2;
            s3 += d3 * d3;
        }
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < n {
        let off = i * 4;
        // SAFETY: `i < n`, so 4 bytes at `off` are readable in both buffers.
        unsafe {
            let d = (read_f32_le(a.add(off)) as f64) - (read_f32_le(b.add(off)) as f64);
            sum += d * d;
        }
        i += 1;
    }
    sum
}

#[cfg(any(
    test,
    not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))
))]
mod scalar {
    use super::{read_f32_le, read_f64_unaligned, write_f32_le, write_f64_unaligned};

    pub(super) unsafe fn scalar_scale_inplace(a: *mut u8, n: usize, scale: f32) {
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so `off + 16 <= n * 4` bytes are readable and writable.
        unsafe {
            write_f32_le(a.add(off), read_f32_le(a.add(off)) * scale);
            write_f32_le(a.add(off + 4), read_f32_le(a.add(off + 4)) * scale);
            write_f32_le(a.add(off + 8), read_f32_le(a.add(off + 8)) * scale);
            write_f32_le(a.add(off + 12), read_f32_le(a.add(off + 12)) * scale);
        }
        i += 4;
    }
    while i < n {
        let off = i * 4;
        // SAFETY: `i < n`, so 4 bytes at `off` are readable and writable.
        unsafe {
            write_f32_le(a.add(off), read_f32_le(a.add(off)) * scale);
        }
        i += 1;
    }
}

    pub(super) unsafe fn scalar_pack_f64(dst: *mut u8, src: *const f64, n: usize) {
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so 4 f64 reads and 16 dst bytes are in bounds.
        unsafe {
            write_f32_le(dst.add(off), read_f64_unaligned(src.add(i)) as f32);
            write_f32_le(dst.add(off + 4), read_f64_unaligned(src.add(i + 1)) as f32);
            write_f32_le(dst.add(off + 8), read_f64_unaligned(src.add(i + 2)) as f32);
            write_f32_le(dst.add(off + 12), read_f64_unaligned(src.add(i + 3)) as f32);
        }
        i += 4;
    }
    while i < n {
        // SAFETY: `i < n`, so 1 f64 read and 4 dst bytes are in bounds.
        unsafe {
            write_f32_le(dst.add(i * 4), read_f64_unaligned(src.add(i)) as f32);
        }
        i += 1;
    }
}

    pub(super) unsafe fn scalar_unpack_f64(dst: *mut f64, src: *const u8, n: usize) {
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 4;
        // SAFETY: `i + 4 <= n`, so 16 src bytes and 4 f64 writes are in bounds.
        unsafe {
            write_f64_unaligned(dst.add(i), read_f32_le(src.add(off)) as f64);
            write_f64_unaligned(dst.add(i + 1), read_f32_le(src.add(off + 4)) as f64);
            write_f64_unaligned(dst.add(i + 2), read_f32_le(src.add(off + 8)) as f64);
            write_f64_unaligned(dst.add(i + 3), read_f32_le(src.add(off + 12)) as f64);
        }
        i += 4;
    }
    while i < n {
        // SAFETY: `i < n`, so 4 src bytes and 1 f64 write are in bounds.
        unsafe {
            write_f64_unaligned(dst.add(i), read_f32_le(src.add(i * 4)) as f64);
        }
        i += 1;
    }
}
}

#[cfg(any(
    test,
    not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))
))]
use scalar::{scalar_pack_f64, scalar_scale_inplace, scalar_unpack_f64};

// ---------------------------------------------------------------------------
// x86-64 SIMD kernels (AVX-512F, AVX2+FMA, SSE2)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{read_f32_le, read_f64_unaligned, write_f32_le, write_f64_unaligned};
    use std::arch::x86_64::*;

    #[target_feature(enable = "sse2")]
    #[inline]
    unsafe fn hsum_sse2(v: __m128) -> f64 {
        let lo = _mm_cvtps_pd(v);
        let hi = _mm_cvtps_pd(_mm_movehl_ps(v, v));
        let sum2 = _mm_add_pd(lo, hi);
        let hi1 = _mm_unpackhi_pd(sum2, sum2);
        _mm_cvtsd_f64(_mm_add_sd(sum2, hi1))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn hsum_avx2(v: __m256) -> f64 {
        let lo = _mm256_castps256_ps128(v);
        let hi = _mm256_extractf128_ps::<1>(v);
        let lo_d = _mm256_cvtps_pd(lo);
        let hi_d = _mm256_cvtps_pd(hi);
        let sum4 = _mm256_add_pd(lo_d, hi_d);
        let lo2 = _mm256_castpd256_pd128(sum4);
        let hi2 = _mm256_extractf128_pd::<1>(sum4);
        let sum2 = _mm_add_pd(lo2, hi2);
        let hi1 = _mm_unpackhi_pd(sum2, sum2);
        _mm_cvtsd_f64(_mm_add_sd(sum2, hi1))
    }

    #[target_feature(enable = "avx512f,avx2")]
    #[inline]
    unsafe fn hsum_avx512(v: __m512) -> f64 {
        let q0 = _mm512_castps512_ps128(v);
        let q1 = _mm512_extractf32x4_ps::<1>(v);
        let q2 = _mm512_extractf32x4_ps::<2>(v);
        let q3 = _mm512_extractf32x4_ps::<3>(v);
        let s01 = _mm_add_ps(q0, q1);
        let s23 = _mm_add_ps(q2, q3);
        // SAFETY: SSE2 is enabled on x86-64.
        unsafe { hsum_sse2(_mm_add_ps(s01, s23)) }
    }

    // --- SSE2 ---

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn dot_sse2(a: *const u8, b: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm_setzero_ps();
        let mut acc1 = _mm_setzero_ps();
        let mut acc2 = _mm_setzero_ps();
        let mut acc3 = _mm_setzero_ps();
        let mut i = 0usize;

        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable in `a` and `b`.
            unsafe {
                acc0 = _mm_add_ps(
                    acc0,
                    _mm_mul_ps(
                        _mm_loadu_ps(a.add(off) as *const f32),
                        _mm_loadu_ps(b.add(off) as *const f32),
                    ),
                );
                acc1 = _mm_add_ps(
                    acc1,
                    _mm_mul_ps(
                        _mm_loadu_ps(a.add(off + 16) as *const f32),
                        _mm_loadu_ps(b.add(off + 16) as *const f32),
                    ),
                );
                acc2 = _mm_add_ps(
                    acc2,
                    _mm_mul_ps(
                        _mm_loadu_ps(a.add(off + 32) as *const f32),
                        _mm_loadu_ps(b.add(off + 32) as *const f32),
                    ),
                );
                acc3 = _mm_add_ps(
                    acc3,
                    _mm_mul_ps(
                        _mm_loadu_ps(a.add(off + 48) as *const f32),
                        _mm_loadu_ps(b.add(off + 48) as *const f32),
                    ),
                );
            }
            i += 16;
        }
        while i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                acc0 = _mm_add_ps(
                    acc0,
                    _mm_mul_ps(
                        _mm_loadu_ps(a.add(off) as *const f32),
                        _mm_loadu_ps(b.add(off) as *const f32),
                    ),
                );
            }
            i += 4;
        }

        let merged = _mm_add_ps(_mm_add_ps(acc0, acc1), _mm_add_ps(acc2, acc3));
        // SAFETY: SSE2 is enabled on this function.
        let mut sum = unsafe { hsum_sse2(merged) };
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                sum += (read_f32_le(a.add(off)) as f64) * (read_f32_le(b.add(off)) as f64);
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn l2_sq_sse2(a: *const u8, b: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm_setzero_ps();
        let mut acc1 = _mm_setzero_ps();
        let mut acc2 = _mm_setzero_ps();
        let mut acc3 = _mm_setzero_ps();
        let mut i = 0usize;

        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d0 = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off) as *const f32),
                    _mm_loadu_ps(b.add(off) as *const f32),
                );
                let d1 = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off + 16) as *const f32),
                    _mm_loadu_ps(b.add(off + 16) as *const f32),
                );
                let d2 = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off + 32) as *const f32),
                    _mm_loadu_ps(b.add(off + 32) as *const f32),
                );
                let d3 = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off + 48) as *const f32),
                    _mm_loadu_ps(b.add(off + 48) as *const f32),
                );
                acc0 = _mm_add_ps(acc0, _mm_mul_ps(d0, d0));
                acc1 = _mm_add_ps(acc1, _mm_mul_ps(d1, d1));
                acc2 = _mm_add_ps(acc2, _mm_mul_ps(d2, d2));
                acc3 = _mm_add_ps(acc3, _mm_mul_ps(d3, d3));
            }
            i += 16;
        }
        while i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off) as *const f32),
                    _mm_loadu_ps(b.add(off) as *const f32),
                );
                acc0 = _mm_add_ps(acc0, _mm_mul_ps(d, d));
            }
            i += 4;
        }

        let merged = _mm_add_ps(_mm_add_ps(acc0, acc1), _mm_add_ps(acc2, acc3));
        // SAFETY: SSE2 is enabled on this function.
        let mut sum = unsafe { hsum_sse2(merged) };
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let d = (read_f32_le(a.add(off)) as f64) - (read_f32_le(b.add(off)) as f64);
                sum += d * d;
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn cosine_parts_sse2(a: *const u8, b: *const u8, n: usize) -> (f64, f64, f64) {
        let mut dot0 = _mm_setzero_ps();
        let mut dot1 = _mm_setzero_ps();
        let mut dot2 = _mm_setzero_ps();
        let mut dot3 = _mm_setzero_ps();
        let mut na0 = _mm_setzero_ps();
        let mut na1 = _mm_setzero_ps();
        let mut na2 = _mm_setzero_ps();
        let mut na3 = _mm_setzero_ps();
        let mut nb0 = _mm_setzero_ps();
        let mut nb1 = _mm_setzero_ps();
        let mut nb2 = _mm_setzero_ps();
        let mut nb3 = _mm_setzero_ps();
        let mut i = 0usize;

        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm_loadu_ps(a.add(off) as *const f32);
                let vb = _mm_loadu_ps(b.add(off) as *const f32);
                dot0 = _mm_add_ps(dot0, _mm_mul_ps(va, vb));
                na0 = _mm_add_ps(na0, _mm_mul_ps(va, va));
                nb0 = _mm_add_ps(nb0, _mm_mul_ps(vb, vb));

                let va = _mm_loadu_ps(a.add(off + 16) as *const f32);
                let vb = _mm_loadu_ps(b.add(off + 16) as *const f32);
                dot1 = _mm_add_ps(dot1, _mm_mul_ps(va, vb));
                na1 = _mm_add_ps(na1, _mm_mul_ps(va, va));
                nb1 = _mm_add_ps(nb1, _mm_mul_ps(vb, vb));

                let va = _mm_loadu_ps(a.add(off + 32) as *const f32);
                let vb = _mm_loadu_ps(b.add(off + 32) as *const f32);
                dot2 = _mm_add_ps(dot2, _mm_mul_ps(va, vb));
                na2 = _mm_add_ps(na2, _mm_mul_ps(va, va));
                nb2 = _mm_add_ps(nb2, _mm_mul_ps(vb, vb));

                let va = _mm_loadu_ps(a.add(off + 48) as *const f32);
                let vb = _mm_loadu_ps(b.add(off + 48) as *const f32);
                dot3 = _mm_add_ps(dot3, _mm_mul_ps(va, vb));
                na3 = _mm_add_ps(na3, _mm_mul_ps(va, va));
                nb3 = _mm_add_ps(nb3, _mm_mul_ps(vb, vb));
            }
            i += 16;
        }
        while i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm_loadu_ps(a.add(off) as *const f32);
                let vb = _mm_loadu_ps(b.add(off) as *const f32);
                dot0 = _mm_add_ps(dot0, _mm_mul_ps(va, vb));
                na0 = _mm_add_ps(na0, _mm_mul_ps(va, va));
                nb0 = _mm_add_ps(nb0, _mm_mul_ps(vb, vb));
            }
            i += 4;
        }

        // SAFETY: SSE2 is enabled on this function.
        let mut dot = unsafe { hsum_sse2(_mm_add_ps(_mm_add_ps(dot0, dot1), _mm_add_ps(dot2, dot3))) };
        // SAFETY: SSE2 is enabled on this function.
        let mut na = unsafe { hsum_sse2(_mm_add_ps(_mm_add_ps(na0, na1), _mm_add_ps(na2, na3))) };
        // SAFETY: SSE2 is enabled on this function.
        let mut nb = unsafe { hsum_sse2(_mm_add_ps(_mm_add_ps(nb0, nb1), _mm_add_ps(nb2, nb3))) };
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let va = read_f32_le(a.add(off)) as f64;
                let vb = read_f32_le(b.add(off)) as f64;
                dot += va * vb;
                na += va * va;
                nb += vb * vb;
            }
            i += 1;
        }
        (dot, na, nb)
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn norm_sq_sse2(a: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm_setzero_ps();
        let mut acc1 = _mm_setzero_ps();
        let mut acc2 = _mm_setzero_ps();
        let mut acc3 = _mm_setzero_ps();
        let mut i = 0usize;

        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable.
            unsafe {
                let v0 = _mm_loadu_ps(a.add(off) as *const f32);
                let v1 = _mm_loadu_ps(a.add(off + 16) as *const f32);
                let v2 = _mm_loadu_ps(a.add(off + 32) as *const f32);
                let v3 = _mm_loadu_ps(a.add(off + 48) as *const f32);
                acc0 = _mm_add_ps(acc0, _mm_mul_ps(v0, v0));
                acc1 = _mm_add_ps(acc1, _mm_mul_ps(v1, v1));
                acc2 = _mm_add_ps(acc2, _mm_mul_ps(v2, v2));
                acc3 = _mm_add_ps(acc3, _mm_mul_ps(v3, v3));
            }
            i += 16;
        }
        while i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable.
            unsafe {
                let v = _mm_loadu_ps(a.add(off) as *const f32);
                acc0 = _mm_add_ps(acc0, _mm_mul_ps(v, v));
            }
            i += 4;
        }

        let merged = _mm_add_ps(_mm_add_ps(acc0, acc1), _mm_add_ps(acc2, acc3));
        // SAFETY: SSE2 is enabled on this function.
        let mut sum = unsafe { hsum_sse2(merged) };
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let v = read_f32_le(a.add(off)) as f64;
                sum += v * v;
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn scale_inplace_sse2(a: *mut u8, n: usize, scale: f32) {
        let vs = _mm_set1_ps(scale);
        let mut i = 0usize;
        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable and writable.
            unsafe {
                let p0 = a.add(off) as *mut f32;
                let p1 = a.add(off + 16) as *mut f32;
                let p2 = a.add(off + 32) as *mut f32;
                let p3 = a.add(off + 48) as *mut f32;
                _mm_storeu_ps(p0, _mm_mul_ps(_mm_loadu_ps(p0), vs));
                _mm_storeu_ps(p1, _mm_mul_ps(_mm_loadu_ps(p1), vs));
                _mm_storeu_ps(p2, _mm_mul_ps(_mm_loadu_ps(p2), vs));
                _mm_storeu_ps(p3, _mm_mul_ps(_mm_loadu_ps(p3), vs));
            }
            i += 16;
        }
        while i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable and writable.
            unsafe {
                let p = a.add(off) as *mut f32;
                _mm_storeu_ps(p, _mm_mul_ps(_mm_loadu_ps(p), vs));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable and writable.
            unsafe {
                write_f32_le(a.add(off), read_f32_le(a.add(off)) * scale);
            }
            i += 1;
        }
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn pack_f64_sse2(dst: *mut u8, src: *const f64, n: usize) {
        let mut i = 0usize;
        while i + 4 <= n {
            // SAFETY: `i + 4 <= n`, so 4 f64 reads and 16 dst bytes are in bounds.
            unsafe {
                let d0 = _mm_loadu_pd(src.add(i));
                let d1 = _mm_loadu_pd(src.add(i + 2));
                let packed = _mm_movelh_ps(_mm_cvtpd_ps(d0), _mm_cvtpd_ps(d1));
                _mm_storeu_ps(dst.add(i * 4) as *mut f32, packed);
            }
            i += 4;
        }
        while i < n {
            // SAFETY: `i < n`, so 1 f64 read and 4 dst bytes are in bounds.
            unsafe {
                write_f32_le(dst.add(i * 4), read_f64_unaligned(src.add(i)) as f32);
            }
            i += 1;
        }
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn unpack_f64_sse2(dst: *mut f64, src: *const u8, n: usize) {
        let mut i = 0usize;
        while i + 4 <= n {
            // SAFETY: `i + 4 <= n`, so 16 src bytes and 4 f64 writes are in bounds.
            unsafe {
                let f = _mm_loadu_ps(src.add(i * 4) as *const f32);
                _mm_storeu_pd(dst.add(i), _mm_cvtps_pd(f));
                _mm_storeu_pd(dst.add(i + 2), _mm_cvtps_pd(_mm_movehl_ps(f, f)));
            }
            i += 4;
        }
        while i < n {
            // SAFETY: `i < n`, so 4 src bytes and 1 f64 write are in bounds.
            unsafe {
                write_f64_unaligned(dst.add(i), read_f32_le(src.add(i * 4)) as f64);
            }
            i += 1;
        }
    }

    // --- AVX2 + FMA ---

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn dot_avx2(a: *const u8, b: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let mut i = 0usize;

        while i + 32 <= n {
            let off = i * 4;
            // SAFETY: `i + 32 <= n`, so 128 bytes at `off` are readable in `a` and `b`.
            unsafe {
                acc0 = _mm256_fmadd_ps(
                    _mm256_loadu_ps(a.add(off) as *const f32),
                    _mm256_loadu_ps(b.add(off) as *const f32),
                    acc0,
                );
                acc1 = _mm256_fmadd_ps(
                    _mm256_loadu_ps(a.add(off + 32) as *const f32),
                    _mm256_loadu_ps(b.add(off + 32) as *const f32),
                    acc1,
                );
                acc2 = _mm256_fmadd_ps(
                    _mm256_loadu_ps(a.add(off + 64) as *const f32),
                    _mm256_loadu_ps(b.add(off + 64) as *const f32),
                    acc2,
                );
                acc3 = _mm256_fmadd_ps(
                    _mm256_loadu_ps(a.add(off + 96) as *const f32),
                    _mm256_loadu_ps(b.add(off + 96) as *const f32),
                    acc3,
                );
            }
            i += 32;
        }
        while i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable in `a` and `b`.
            unsafe {
                acc0 = _mm256_fmadd_ps(
                    _mm256_loadu_ps(a.add(off) as *const f32),
                    _mm256_loadu_ps(b.add(off) as *const f32),
                    acc0,
                );
            }
            i += 8;
        }

        let merged = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
        // SAFETY: AVX2 is enabled on this function.
        let mut sum = unsafe { hsum_avx2(merged) };
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let prod = _mm_mul_ps(
                    _mm_loadu_ps(a.add(off) as *const f32),
                    _mm_loadu_ps(b.add(off) as *const f32),
                );
                sum += hsum_sse2(prod);
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                sum += (read_f32_le(a.add(off)) as f64) * (read_f32_le(b.add(off)) as f64);
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn l2_sq_avx2(a: *const u8, b: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let mut i = 0usize;

        while i + 32 <= n {
            let off = i * 4;
            // SAFETY: `i + 32 <= n`, so 128 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d0 = _mm256_sub_ps(
                    _mm256_loadu_ps(a.add(off) as *const f32),
                    _mm256_loadu_ps(b.add(off) as *const f32),
                );
                let d1 = _mm256_sub_ps(
                    _mm256_loadu_ps(a.add(off + 32) as *const f32),
                    _mm256_loadu_ps(b.add(off + 32) as *const f32),
                );
                let d2 = _mm256_sub_ps(
                    _mm256_loadu_ps(a.add(off + 64) as *const f32),
                    _mm256_loadu_ps(b.add(off + 64) as *const f32),
                );
                let d3 = _mm256_sub_ps(
                    _mm256_loadu_ps(a.add(off + 96) as *const f32),
                    _mm256_loadu_ps(b.add(off + 96) as *const f32),
                );
                acc0 = _mm256_fmadd_ps(d0, d0, acc0);
                acc1 = _mm256_fmadd_ps(d1, d1, acc1);
                acc2 = _mm256_fmadd_ps(d2, d2, acc2);
                acc3 = _mm256_fmadd_ps(d3, d3, acc3);
            }
            i += 32;
        }
        while i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d = _mm256_sub_ps(
                    _mm256_loadu_ps(a.add(off) as *const f32),
                    _mm256_loadu_ps(b.add(off) as *const f32),
                );
                acc0 = _mm256_fmadd_ps(d, d, acc0);
            }
            i += 8;
        }

        let merged = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
        // SAFETY: AVX2 is enabled on this function.
        let mut sum = unsafe { hsum_avx2(merged) };
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off) as *const f32),
                    _mm_loadu_ps(b.add(off) as *const f32),
                );
                sum += hsum_sse2(_mm_mul_ps(d, d));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let d = (read_f32_le(a.add(off)) as f64) - (read_f32_le(b.add(off)) as f64);
                sum += d * d;
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn cosine_parts_avx2(a: *const u8, b: *const u8, n: usize) -> (f64, f64, f64) {
        let mut dot0 = _mm256_setzero_ps();
        let mut dot1 = _mm256_setzero_ps();
        let mut dot2 = _mm256_setzero_ps();
        let mut dot3 = _mm256_setzero_ps();
        let mut na0 = _mm256_setzero_ps();
        let mut na1 = _mm256_setzero_ps();
        let mut na2 = _mm256_setzero_ps();
        let mut na3 = _mm256_setzero_ps();
        let mut nb0 = _mm256_setzero_ps();
        let mut nb1 = _mm256_setzero_ps();
        let mut nb2 = _mm256_setzero_ps();
        let mut nb3 = _mm256_setzero_ps();
        let mut i = 0usize;

        while i + 32 <= n {
            let off = i * 4;
            // SAFETY: `i + 32 <= n`, so 128 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm256_loadu_ps(a.add(off) as *const f32);
                let vb = _mm256_loadu_ps(b.add(off) as *const f32);
                dot0 = _mm256_fmadd_ps(va, vb, dot0);
                na0 = _mm256_fmadd_ps(va, va, na0);
                nb0 = _mm256_fmadd_ps(vb, vb, nb0);

                let va = _mm256_loadu_ps(a.add(off + 32) as *const f32);
                let vb = _mm256_loadu_ps(b.add(off + 32) as *const f32);
                dot1 = _mm256_fmadd_ps(va, vb, dot1);
                na1 = _mm256_fmadd_ps(va, va, na1);
                nb1 = _mm256_fmadd_ps(vb, vb, nb1);

                let va = _mm256_loadu_ps(a.add(off + 64) as *const f32);
                let vb = _mm256_loadu_ps(b.add(off + 64) as *const f32);
                dot2 = _mm256_fmadd_ps(va, vb, dot2);
                na2 = _mm256_fmadd_ps(va, va, na2);
                nb2 = _mm256_fmadd_ps(vb, vb, nb2);

                let va = _mm256_loadu_ps(a.add(off + 96) as *const f32);
                let vb = _mm256_loadu_ps(b.add(off + 96) as *const f32);
                dot3 = _mm256_fmadd_ps(va, vb, dot3);
                na3 = _mm256_fmadd_ps(va, va, na3);
                nb3 = _mm256_fmadd_ps(vb, vb, nb3);
            }
            i += 32;
        }
        while i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm256_loadu_ps(a.add(off) as *const f32);
                let vb = _mm256_loadu_ps(b.add(off) as *const f32);
                dot0 = _mm256_fmadd_ps(va, vb, dot0);
                na0 = _mm256_fmadd_ps(va, va, na0);
                nb0 = _mm256_fmadd_ps(vb, vb, nb0);
            }
            i += 8;
        }

        // SAFETY: AVX2 is enabled on this function.
        let mut dot = unsafe {
            hsum_avx2(_mm256_add_ps(_mm256_add_ps(dot0, dot1), _mm256_add_ps(dot2, dot3)))
        };
        // SAFETY: AVX2 is enabled on this function.
        let mut na = unsafe {
            hsum_avx2(_mm256_add_ps(_mm256_add_ps(na0, na1), _mm256_add_ps(na2, na3)))
        };
        // SAFETY: AVX2 is enabled on this function.
        let mut nb = unsafe {
            hsum_avx2(_mm256_add_ps(_mm256_add_ps(nb0, nb1), _mm256_add_ps(nb2, nb3)))
        };
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm_loadu_ps(a.add(off) as *const f32);
                let vb = _mm_loadu_ps(b.add(off) as *const f32);
                dot += hsum_sse2(_mm_mul_ps(va, vb));
                na += hsum_sse2(_mm_mul_ps(va, va));
                nb += hsum_sse2(_mm_mul_ps(vb, vb));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let va = read_f32_le(a.add(off)) as f64;
                let vb = read_f32_le(b.add(off)) as f64;
                dot += va * vb;
                na += va * va;
                nb += vb * vb;
            }
            i += 1;
        }
        (dot, na, nb)
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn norm_sq_avx2(a: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let mut i = 0usize;

        while i + 32 <= n {
            let off = i * 4;
            // SAFETY: `i + 32 <= n`, so 128 bytes at `off` are readable.
            unsafe {
                let v0 = _mm256_loadu_ps(a.add(off) as *const f32);
                let v1 = _mm256_loadu_ps(a.add(off + 32) as *const f32);
                let v2 = _mm256_loadu_ps(a.add(off + 64) as *const f32);
                let v3 = _mm256_loadu_ps(a.add(off + 96) as *const f32);
                acc0 = _mm256_fmadd_ps(v0, v0, acc0);
                acc1 = _mm256_fmadd_ps(v1, v1, acc1);
                acc2 = _mm256_fmadd_ps(v2, v2, acc2);
                acc3 = _mm256_fmadd_ps(v3, v3, acc3);
            }
            i += 32;
        }
        while i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable.
            unsafe {
                let v = _mm256_loadu_ps(a.add(off) as *const f32);
                acc0 = _mm256_fmadd_ps(v, v, acc0);
            }
            i += 8;
        }

        let merged = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
        // SAFETY: AVX2 is enabled on this function.
        let mut sum = unsafe { hsum_avx2(merged) };
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable.
            unsafe {
                let v = _mm_loadu_ps(a.add(off) as *const f32);
                sum += hsum_sse2(_mm_mul_ps(v, v));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let v = read_f32_le(a.add(off)) as f64;
                sum += v * v;
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn scale_inplace_avx2(a: *mut u8, n: usize, scale: f32) {
        let vs = _mm256_set1_ps(scale);
        let mut i = 0usize;
        while i + 32 <= n {
            let off = i * 4;
            // SAFETY: `i + 32 <= n`, so 128 bytes at `off` are readable and writable.
            unsafe {
                let p0 = a.add(off) as *mut f32;
                let p1 = a.add(off + 32) as *mut f32;
                let p2 = a.add(off + 64) as *mut f32;
                let p3 = a.add(off + 96) as *mut f32;
                _mm256_storeu_ps(p0, _mm256_mul_ps(_mm256_loadu_ps(p0), vs));
                _mm256_storeu_ps(p1, _mm256_mul_ps(_mm256_loadu_ps(p1), vs));
                _mm256_storeu_ps(p2, _mm256_mul_ps(_mm256_loadu_ps(p2), vs));
                _mm256_storeu_ps(p3, _mm256_mul_ps(_mm256_loadu_ps(p3), vs));
            }
            i += 32;
        }
        while i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable and writable.
            unsafe {
                let p = a.add(off) as *mut f32;
                _mm256_storeu_ps(p, _mm256_mul_ps(_mm256_loadu_ps(p), vs));
            }
            i += 8;
        }
        if i + 4 <= n {
            let vs128 = _mm256_castps256_ps128(vs);
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable and writable.
            unsafe {
                let p = a.add(off) as *mut f32;
                _mm_storeu_ps(p, _mm_mul_ps(_mm_loadu_ps(p), vs128));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable and writable.
            unsafe {
                write_f32_le(a.add(off), read_f32_le(a.add(off)) * scale);
            }
            i += 1;
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn pack_f64_avx2(dst: *mut u8, src: *const f64, n: usize) {
        let mut i = 0usize;
        while i + 8 <= n {
            // SAFETY: `i + 8 <= n`, so 8 f64 reads and 32 dst bytes are in bounds.
            unsafe {
                let f0 = _mm256_cvtpd_ps(_mm256_loadu_pd(src.add(i)));
                let f1 = _mm256_cvtpd_ps(_mm256_loadu_pd(src.add(i + 4)));
                _mm_storeu_ps(dst.add(i * 4) as *mut f32, f0);
                _mm_storeu_ps(dst.add(i * 4 + 16) as *mut f32, f1);
            }
            i += 8;
        }
        while i + 4 <= n {
            // SAFETY: `i + 4 <= n`, so 4 f64 reads and 16 dst bytes are in bounds.
            unsafe {
                let f = _mm256_cvtpd_ps(_mm256_loadu_pd(src.add(i)));
                _mm_storeu_ps(dst.add(i * 4) as *mut f32, f);
            }
            i += 4;
        }
        while i < n {
            // SAFETY: `i < n`, so 1 f64 read and 4 dst bytes are in bounds.
            unsafe {
                write_f32_le(dst.add(i * 4), read_f64_unaligned(src.add(i)) as f32);
            }
            i += 1;
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn unpack_f64_avx2(dst: *mut f64, src: *const u8, n: usize) {
        let mut i = 0usize;
        while i + 8 <= n {
            // SAFETY: `i + 8 <= n`, so 32 src bytes and 8 f64 writes are in bounds.
            unsafe {
                let d0 = _mm256_cvtps_pd(_mm_loadu_ps(src.add(i * 4) as *const f32));
                let d1 = _mm256_cvtps_pd(_mm_loadu_ps(src.add(i * 4 + 16) as *const f32));
                _mm256_storeu_pd(dst.add(i), d0);
                _mm256_storeu_pd(dst.add(i + 4), d1);
            }
            i += 8;
        }
        while i + 4 <= n {
            // SAFETY: `i + 4 <= n`, so 16 src bytes and 4 f64 writes are in bounds.
            unsafe {
                let d = _mm256_cvtps_pd(_mm_loadu_ps(src.add(i * 4) as *const f32));
                _mm256_storeu_pd(dst.add(i), d);
            }
            i += 4;
        }
        while i < n {
            // SAFETY: `i < n`, so 4 src bytes and 1 f64 write are in bounds.
            unsafe {
                write_f64_unaligned(dst.add(i), read_f32_le(src.add(i * 4)) as f64);
            }
            i += 1;
        }
    }

    // --- AVX-512F ---

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub(super) unsafe fn dot_avx512(a: *const u8, b: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm512_setzero_ps();
        let mut acc1 = _mm512_setzero_ps();
        let mut acc2 = _mm512_setzero_ps();
        let mut acc3 = _mm512_setzero_ps();
        let mut i = 0usize;

        while i + 64 <= n {
            let off = i * 4;
            // SAFETY: `i + 64 <= n`, so 256 bytes at `off` are readable in `a` and `b`.
            unsafe {
                acc0 = _mm512_fmadd_ps(
                    _mm512_loadu_ps(a.add(off) as *const f32),
                    _mm512_loadu_ps(b.add(off) as *const f32),
                    acc0,
                );
                acc1 = _mm512_fmadd_ps(
                    _mm512_loadu_ps(a.add(off + 64) as *const f32),
                    _mm512_loadu_ps(b.add(off + 64) as *const f32),
                    acc1,
                );
                acc2 = _mm512_fmadd_ps(
                    _mm512_loadu_ps(a.add(off + 128) as *const f32),
                    _mm512_loadu_ps(b.add(off + 128) as *const f32),
                    acc2,
                );
                acc3 = _mm512_fmadd_ps(
                    _mm512_loadu_ps(a.add(off + 192) as *const f32),
                    _mm512_loadu_ps(b.add(off + 192) as *const f32),
                    acc3,
                );
            }
            i += 64;
        }
        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable in `a` and `b`.
            unsafe {
                acc0 = _mm512_fmadd_ps(
                    _mm512_loadu_ps(a.add(off) as *const f32),
                    _mm512_loadu_ps(b.add(off) as *const f32),
                    acc0,
                );
            }
            i += 16;
        }

        let merged = _mm512_add_ps(_mm512_add_ps(acc0, acc1), _mm512_add_ps(acc2, acc3));
        // SAFETY: AVX-512F and AVX2 are enabled on this function.
        let mut sum = unsafe { hsum_avx512(merged) };
        if i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let prod = _mm256_mul_ps(
                    _mm256_loadu_ps(a.add(off) as *const f32),
                    _mm256_loadu_ps(b.add(off) as *const f32),
                );
                sum += hsum_avx2(prod);
            }
            i += 8;
        }
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let prod = _mm_mul_ps(
                    _mm_loadu_ps(a.add(off) as *const f32),
                    _mm_loadu_ps(b.add(off) as *const f32),
                );
                sum += hsum_sse2(prod);
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                sum += (read_f32_le(a.add(off)) as f64) * (read_f32_le(b.add(off)) as f64);
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub(super) unsafe fn l2_sq_avx512(a: *const u8, b: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm512_setzero_ps();
        let mut acc1 = _mm512_setzero_ps();
        let mut acc2 = _mm512_setzero_ps();
        let mut acc3 = _mm512_setzero_ps();
        let mut i = 0usize;

        while i + 64 <= n {
            let off = i * 4;
            // SAFETY: `i + 64 <= n`, so 256 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d0 = _mm512_sub_ps(
                    _mm512_loadu_ps(a.add(off) as *const f32),
                    _mm512_loadu_ps(b.add(off) as *const f32),
                );
                let d1 = _mm512_sub_ps(
                    _mm512_loadu_ps(a.add(off + 64) as *const f32),
                    _mm512_loadu_ps(b.add(off + 64) as *const f32),
                );
                let d2 = _mm512_sub_ps(
                    _mm512_loadu_ps(a.add(off + 128) as *const f32),
                    _mm512_loadu_ps(b.add(off + 128) as *const f32),
                );
                let d3 = _mm512_sub_ps(
                    _mm512_loadu_ps(a.add(off + 192) as *const f32),
                    _mm512_loadu_ps(b.add(off + 192) as *const f32),
                );
                acc0 = _mm512_fmadd_ps(d0, d0, acc0);
                acc1 = _mm512_fmadd_ps(d1, d1, acc1);
                acc2 = _mm512_fmadd_ps(d2, d2, acc2);
                acc3 = _mm512_fmadd_ps(d3, d3, acc3);
            }
            i += 64;
        }
        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d = _mm512_sub_ps(
                    _mm512_loadu_ps(a.add(off) as *const f32),
                    _mm512_loadu_ps(b.add(off) as *const f32),
                );
                acc0 = _mm512_fmadd_ps(d, d, acc0);
            }
            i += 16;
        }

        let merged = _mm512_add_ps(_mm512_add_ps(acc0, acc1), _mm512_add_ps(acc2, acc3));
        // SAFETY: AVX-512F and AVX2 are enabled on this function.
        let mut sum = unsafe { hsum_avx512(merged) };
        if i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d = _mm256_sub_ps(
                    _mm256_loadu_ps(a.add(off) as *const f32),
                    _mm256_loadu_ps(b.add(off) as *const f32),
                );
                sum += hsum_avx2(_mm256_mul_ps(d, d));
            }
            i += 8;
        }
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let d = _mm_sub_ps(
                    _mm_loadu_ps(a.add(off) as *const f32),
                    _mm_loadu_ps(b.add(off) as *const f32),
                );
                sum += hsum_sse2(_mm_mul_ps(d, d));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let d = (read_f32_le(a.add(off)) as f64) - (read_f32_le(b.add(off)) as f64);
                sum += d * d;
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub(super) unsafe fn cosine_parts_avx512(
        a: *const u8,
        b: *const u8,
        n: usize,
    ) -> (f64, f64, f64) {
        let mut dot0 = _mm512_setzero_ps();
        let mut dot1 = _mm512_setzero_ps();
        let mut dot2 = _mm512_setzero_ps();
        let mut dot3 = _mm512_setzero_ps();
        let mut na0 = _mm512_setzero_ps();
        let mut na1 = _mm512_setzero_ps();
        let mut na2 = _mm512_setzero_ps();
        let mut na3 = _mm512_setzero_ps();
        let mut nb0 = _mm512_setzero_ps();
        let mut nb1 = _mm512_setzero_ps();
        let mut nb2 = _mm512_setzero_ps();
        let mut nb3 = _mm512_setzero_ps();
        let mut i = 0usize;

        while i + 64 <= n {
            let off = i * 4;
            // SAFETY: `i + 64 <= n`, so 256 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm512_loadu_ps(a.add(off) as *const f32);
                let vb = _mm512_loadu_ps(b.add(off) as *const f32);
                dot0 = _mm512_fmadd_ps(va, vb, dot0);
                na0 = _mm512_fmadd_ps(va, va, na0);
                nb0 = _mm512_fmadd_ps(vb, vb, nb0);

                let va = _mm512_loadu_ps(a.add(off + 64) as *const f32);
                let vb = _mm512_loadu_ps(b.add(off + 64) as *const f32);
                dot1 = _mm512_fmadd_ps(va, vb, dot1);
                na1 = _mm512_fmadd_ps(va, va, na1);
                nb1 = _mm512_fmadd_ps(vb, vb, nb1);

                let va = _mm512_loadu_ps(a.add(off + 128) as *const f32);
                let vb = _mm512_loadu_ps(b.add(off + 128) as *const f32);
                dot2 = _mm512_fmadd_ps(va, vb, dot2);
                na2 = _mm512_fmadd_ps(va, va, na2);
                nb2 = _mm512_fmadd_ps(vb, vb, nb2);

                let va = _mm512_loadu_ps(a.add(off + 192) as *const f32);
                let vb = _mm512_loadu_ps(b.add(off + 192) as *const f32);
                dot3 = _mm512_fmadd_ps(va, vb, dot3);
                na3 = _mm512_fmadd_ps(va, va, na3);
                nb3 = _mm512_fmadd_ps(vb, vb, nb3);
            }
            i += 64;
        }
        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm512_loadu_ps(a.add(off) as *const f32);
                let vb = _mm512_loadu_ps(b.add(off) as *const f32);
                dot0 = _mm512_fmadd_ps(va, vb, dot0);
                na0 = _mm512_fmadd_ps(va, va, na0);
                nb0 = _mm512_fmadd_ps(vb, vb, nb0);
            }
            i += 16;
        }

        // SAFETY: AVX-512F and AVX2 are enabled on this function.
        let mut dot = unsafe {
            hsum_avx512(_mm512_add_ps(_mm512_add_ps(dot0, dot1), _mm512_add_ps(dot2, dot3)))
        };
        // SAFETY: AVX-512F and AVX2 are enabled on this function.
        let mut na = unsafe {
            hsum_avx512(_mm512_add_ps(_mm512_add_ps(na0, na1), _mm512_add_ps(na2, na3)))
        };
        // SAFETY: AVX-512F and AVX2 are enabled on this function.
        let mut nb = unsafe {
            hsum_avx512(_mm512_add_ps(_mm512_add_ps(nb0, nb1), _mm512_add_ps(nb2, nb3)))
        };
        if i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm256_loadu_ps(a.add(off) as *const f32);
                let vb = _mm256_loadu_ps(b.add(off) as *const f32);
                dot += hsum_avx2(_mm256_mul_ps(va, vb));
                na += hsum_avx2(_mm256_mul_ps(va, va));
                nb += hsum_avx2(_mm256_mul_ps(vb, vb));
            }
            i += 8;
        }
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable in `a` and `b`.
            unsafe {
                let va = _mm_loadu_ps(a.add(off) as *const f32);
                let vb = _mm_loadu_ps(b.add(off) as *const f32);
                dot += hsum_sse2(_mm_mul_ps(va, vb));
                na += hsum_sse2(_mm_mul_ps(va, va));
                nb += hsum_sse2(_mm_mul_ps(vb, vb));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let va = read_f32_le(a.add(off)) as f64;
                let vb = read_f32_le(b.add(off)) as f64;
                dot += va * vb;
                na += va * va;
                nb += vb * vb;
            }
            i += 1;
        }
        (dot, na, nb)
    }

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub(super) unsafe fn norm_sq_avx512(a: *const u8, n: usize) -> f64 {
        let mut acc0 = _mm512_setzero_ps();
        let mut acc1 = _mm512_setzero_ps();
        let mut acc2 = _mm512_setzero_ps();
        let mut acc3 = _mm512_setzero_ps();
        let mut i = 0usize;

        while i + 64 <= n {
            let off = i * 4;
            // SAFETY: `i + 64 <= n`, so 256 bytes at `off` are readable.
            unsafe {
                let v0 = _mm512_loadu_ps(a.add(off) as *const f32);
                let v1 = _mm512_loadu_ps(a.add(off + 64) as *const f32);
                let v2 = _mm512_loadu_ps(a.add(off + 128) as *const f32);
                let v3 = _mm512_loadu_ps(a.add(off + 192) as *const f32);
                acc0 = _mm512_fmadd_ps(v0, v0, acc0);
                acc1 = _mm512_fmadd_ps(v1, v1, acc1);
                acc2 = _mm512_fmadd_ps(v2, v2, acc2);
                acc3 = _mm512_fmadd_ps(v3, v3, acc3);
            }
            i += 64;
        }
        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable.
            unsafe {
                let v = _mm512_loadu_ps(a.add(off) as *const f32);
                acc0 = _mm512_fmadd_ps(v, v, acc0);
            }
            i += 16;
        }

        let merged = _mm512_add_ps(_mm512_add_ps(acc0, acc1), _mm512_add_ps(acc2, acc3));
        // SAFETY: AVX-512F and AVX2 are enabled on this function.
        let mut sum = unsafe { hsum_avx512(merged) };
        if i + 8 <= n {
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable.
            unsafe {
                let v = _mm256_loadu_ps(a.add(off) as *const f32);
                sum += hsum_avx2(_mm256_mul_ps(v, v));
            }
            i += 8;
        }
        if i + 4 <= n {
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable.
            unsafe {
                let v = _mm_loadu_ps(a.add(off) as *const f32);
                sum += hsum_sse2(_mm_mul_ps(v, v));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable.
            unsafe {
                let v = read_f32_le(a.add(off)) as f64;
                sum += v * v;
            }
            i += 1;
        }
        sum
    }

    #[target_feature(enable = "avx512f,avx2")]
    pub(super) unsafe fn scale_inplace_avx512(a: *mut u8, n: usize, scale: f32) {
        let vs = _mm512_set1_ps(scale);
        let mut i = 0usize;
        while i + 64 <= n {
            let off = i * 4;
            // SAFETY: `i + 64 <= n`, so 256 bytes at `off` are readable and writable.
            unsafe {
                let p0 = a.add(off) as *mut f32;
                let p1 = a.add(off + 64) as *mut f32;
                let p2 = a.add(off + 128) as *mut f32;
                let p3 = a.add(off + 192) as *mut f32;
                _mm512_storeu_ps(p0, _mm512_mul_ps(_mm512_loadu_ps(p0), vs));
                _mm512_storeu_ps(p1, _mm512_mul_ps(_mm512_loadu_ps(p1), vs));
                _mm512_storeu_ps(p2, _mm512_mul_ps(_mm512_loadu_ps(p2), vs));
                _mm512_storeu_ps(p3, _mm512_mul_ps(_mm512_loadu_ps(p3), vs));
            }
            i += 64;
        }
        while i + 16 <= n {
            let off = i * 4;
            // SAFETY: `i + 16 <= n`, so 64 bytes at `off` are readable and writable.
            unsafe {
                let p = a.add(off) as *mut f32;
                _mm512_storeu_ps(p, _mm512_mul_ps(_mm512_loadu_ps(p), vs));
            }
            i += 16;
        }
        if i + 8 <= n {
            let vs256 = _mm512_castps512_ps256(vs);
            let off = i * 4;
            // SAFETY: `i + 8 <= n`, so 32 bytes at `off` are readable and writable.
            unsafe {
                let p = a.add(off) as *mut f32;
                _mm256_storeu_ps(p, _mm256_mul_ps(_mm256_loadu_ps(p), vs256));
            }
            i += 8;
        }
        if i + 4 <= n {
            let vs128 = _mm512_castps512_ps128(vs);
            let off = i * 4;
            // SAFETY: `i + 4 <= n`, so 16 bytes at `off` are readable and writable.
            unsafe {
                let p = a.add(off) as *mut f32;
                _mm_storeu_ps(p, _mm_mul_ps(_mm_loadu_ps(p), vs128));
            }
            i += 4;
        }
        while i < n {
            let off = i * 4;
            // SAFETY: `i < n`, so 4 bytes at `off` are readable and writable.
            unsafe {
                write_f32_le(a.add(off), read_f32_le(a.add(off)) * scale);
            }
            i += 1;
        }
    }

    #[target_feature(enable = "avx512f,avx2")]
    pub(super) unsafe fn pack_f64_avx512(dst: *mut u8, src: *const f64, n: usize) {
        let mut i = 0usize;
        while i + 16 <= n {
            // SAFETY: `i + 16 <= n`, so 16 f64 reads and 64 dst bytes are in bounds.
            unsafe {
                let f0 = _mm512_cvtpd_ps(_mm512_loadu_pd(src.add(i)));
                let f1 = _mm512_cvtpd_ps(_mm512_loadu_pd(src.add(i + 8)));
                _mm256_storeu_ps(dst.add(i * 4) as *mut f32, f0);
                _mm256_storeu_ps(dst.add(i * 4 + 32) as *mut f32, f1);
            }
            i += 16;
        }
        while i + 8 <= n {
            // SAFETY: `i + 8 <= n`, so 8 f64 reads and 32 dst bytes are in bounds.
            unsafe {
                let f = _mm512_cvtpd_ps(_mm512_loadu_pd(src.add(i)));
                _mm256_storeu_ps(dst.add(i * 4) as *mut f32, f);
            }
            i += 8;
        }
        if i + 4 <= n {
            // SAFETY: `i + 4 <= n`, so 4 f64 reads and 16 dst bytes are in bounds.
            unsafe {
                let f = _mm256_cvtpd_ps(_mm256_loadu_pd(src.add(i)));
                _mm_storeu_ps(dst.add(i * 4) as *mut f32, f);
            }
            i += 4;
        }
        while i < n {
            // SAFETY: `i < n`, so 1 f64 read and 4 dst bytes are in bounds.
            unsafe {
                write_f32_le(dst.add(i * 4), read_f64_unaligned(src.add(i)) as f32);
            }
            i += 1;
        }
    }

    #[target_feature(enable = "avx512f,avx2")]
    pub(super) unsafe fn unpack_f64_avx512(dst: *mut f64, src: *const u8, n: usize) {
        let mut i = 0usize;
        while i + 16 <= n {
            // SAFETY: `i + 16 <= n`, so 64 src bytes and 16 f64 writes are in bounds.
            unsafe {
                let d0 = _mm512_cvtps_pd(_mm256_loadu_ps(src.add(i * 4) as *const f32));
                let d1 = _mm512_cvtps_pd(_mm256_loadu_ps(src.add(i * 4 + 32) as *const f32));
                _mm512_storeu_pd(dst.add(i), d0);
                _mm512_storeu_pd(dst.add(i + 8), d1);
            }
            i += 16;
        }
        while i + 8 <= n {
            // SAFETY: `i + 8 <= n`, so 32 src bytes and 8 f64 writes are in bounds.
            unsafe {
                let d = _mm512_cvtps_pd(_mm256_loadu_ps(src.add(i * 4) as *const f32));
                _mm512_storeu_pd(dst.add(i), d);
            }
            i += 8;
        }
        if i + 4 <= n {
            // SAFETY: `i + 4 <= n`, so 16 src bytes and 4 f64 writes are in bounds.
            unsafe {
                let d = _mm256_cvtps_pd(_mm_loadu_ps(src.add(i * 4) as *const f32));
                _mm256_storeu_pd(dst.add(i), d);
            }
            i += 4;
        }
        while i < n {
            // SAFETY: `i < n`, so 4 src bytes and 1 f64 write are in bounds.
            unsafe {
                write_f64_unaligned(dst.add(i), read_f32_le(src.add(i * 4)) as f64);
            }
            i += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// aarch64 NEON kernels (little-endian Linux and macOS)
// ---------------------------------------------------------------------------

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod neon {
    use super::{read_f32_le, read_f64_unaligned, write_f32_le, write_f64_unaligned};
    use std::arch::aarch64::*;

    #[inline(always)]
    unsafe fn load_f32x4(ptr: *const u8) -> float32x4_t {
        // SAFETY: Caller guarantees 16 readable bytes at `ptr`. Reading via
        // `read_unaligned` avoids alignment UB while compiling to a single
        // unaligned NEON load instruction.
        let arr = unsafe { std::ptr::read_unaligned(ptr as *const [f32; 4]) };
        // SAFETY: `arr` is aligned for `f32` and holds 4 elements.
        unsafe { vld1q_f32(arr.as_ptr()) }
    }

    #[inline(always)]
    unsafe fn store_f32x4(ptr: *mut u8, v: float32x4_t) {
        let mut arr = [0.0f32; 4];
        // SAFETY: `arr` is aligned for `f32` and holds 4 elements; caller
        // guarantees 16 writable bytes at `ptr`.
        unsafe {
            vst1q_f32(arr.as_mut_ptr(), v);
            std::ptr::write_unaligned(ptr as *mut [f32; 4], arr);
        }
    }

    #[inline(always)]
    unsafe fn load_f64x2(ptr: *const f64) -> float64x2_t {
        // SAFETY: Caller guarantees 16 readable bytes at `ptr`.
        let arr = unsafe { std::ptr::read_unaligned(ptr as *const [f64; 2]) };
        // SAFETY: `arr` is aligned for `f64` and holds 2 elements.
        unsafe { vld1q_f64(arr.as_ptr()) }
    }

    #[inline(always)]
    unsafe fn store_f64x2(ptr: *mut f64, v: float64x2_t) {
        let mut arr = [0.0f64; 2];
        // SAFETY: `arr` is aligned for `f64` and holds 2 elements; caller
        // guarantees 16 writable bytes at `ptr`.
        unsafe {
            vst1q_f64(arr.as_mut_ptr(), v);
            std::ptr::write_unaligned(ptr as *mut [f64; 2], arr);
        }
    }

    #[inline(always)]
    unsafe fn hsum_neon(v: float32x4_t) -> f64 {
        // SAFETY: NEON is baseline on aarch64.
        unsafe {
            let lo = vcvt_f64_f32(vget_low_f32(v));
            let hi = vcvt_f64_f32(vget_high_f32(v));
            let sum2 = vaddq_f64(lo, hi);
            vgetq_lane_f64::<0>(sum2) + vgetq_lane_f64::<1>(sum2)
        }
    }

    pub(super) unsafe fn dot_neon(a: *const u8, b: *const u8, n: usize) -> f64 {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            let mut acc2 = vdupq_n_f32(0.0);
            let mut acc3 = vdupq_n_f32(0.0);
            let mut i = 0usize;

            while i + 16 <= n {
                let off = i * 4;
                acc0 = vfmaq_f32(acc0, load_f32x4(a.add(off)), load_f32x4(b.add(off)));
                acc1 = vfmaq_f32(acc1, load_f32x4(a.add(off + 16)), load_f32x4(b.add(off + 16)));
                acc2 = vfmaq_f32(acc2, load_f32x4(a.add(off + 32)), load_f32x4(b.add(off + 32)));
                acc3 = vfmaq_f32(acc3, load_f32x4(a.add(off + 48)), load_f32x4(b.add(off + 48)));
                i += 16;
            }
            while i + 4 <= n {
                let off = i * 4;
                acc0 = vfmaq_f32(acc0, load_f32x4(a.add(off)), load_f32x4(b.add(off)));
                i += 4;
            }

            let merged = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
            let mut sum = hsum_neon(merged);
            while i < n {
                let off = i * 4;
                sum += (read_f32_le(a.add(off)) as f64) * (read_f32_le(b.add(off)) as f64);
                i += 1;
            }
            sum
        }
    }

    pub(super) unsafe fn l2_sq_neon(a: *const u8, b: *const u8, n: usize) -> f64 {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            let mut acc2 = vdupq_n_f32(0.0);
            let mut acc3 = vdupq_n_f32(0.0);
            let mut i = 0usize;

            while i + 16 <= n {
                let off = i * 4;
                let d0 = vsubq_f32(load_f32x4(a.add(off)), load_f32x4(b.add(off)));
                let d1 = vsubq_f32(load_f32x4(a.add(off + 16)), load_f32x4(b.add(off + 16)));
                let d2 = vsubq_f32(load_f32x4(a.add(off + 32)), load_f32x4(b.add(off + 32)));
                let d3 = vsubq_f32(load_f32x4(a.add(off + 48)), load_f32x4(b.add(off + 48)));
                acc0 = vfmaq_f32(acc0, d0, d0);
                acc1 = vfmaq_f32(acc1, d1, d1);
                acc2 = vfmaq_f32(acc2, d2, d2);
                acc3 = vfmaq_f32(acc3, d3, d3);
                i += 16;
            }
            while i + 4 <= n {
                let off = i * 4;
                let d = vsubq_f32(load_f32x4(a.add(off)), load_f32x4(b.add(off)));
                acc0 = vfmaq_f32(acc0, d, d);
                i += 4;
            }

            let merged = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
            let mut sum = hsum_neon(merged);
            while i < n {
                let off = i * 4;
                let d = (read_f32_le(a.add(off)) as f64) - (read_f32_le(b.add(off)) as f64);
                sum += d * d;
                i += 1;
            }
            sum
        }
    }

    pub(super) unsafe fn cosine_parts_neon(a: *const u8, b: *const u8, n: usize) -> (f64, f64, f64) {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let mut dot0 = vdupq_n_f32(0.0);
            let mut dot1 = vdupq_n_f32(0.0);
            let mut dot2 = vdupq_n_f32(0.0);
            let mut dot3 = vdupq_n_f32(0.0);
            let mut na0 = vdupq_n_f32(0.0);
            let mut na1 = vdupq_n_f32(0.0);
            let mut na2 = vdupq_n_f32(0.0);
            let mut na3 = vdupq_n_f32(0.0);
            let mut nb0 = vdupq_n_f32(0.0);
            let mut nb1 = vdupq_n_f32(0.0);
            let mut nb2 = vdupq_n_f32(0.0);
            let mut nb3 = vdupq_n_f32(0.0);
            let mut i = 0usize;

            while i + 16 <= n {
                let off = i * 4;
                let va = load_f32x4(a.add(off));
                let vb = load_f32x4(b.add(off));
                dot0 = vfmaq_f32(dot0, va, vb);
                na0 = vfmaq_f32(na0, va, va);
                nb0 = vfmaq_f32(nb0, vb, vb);

                let va = load_f32x4(a.add(off + 16));
                let vb = load_f32x4(b.add(off + 16));
                dot1 = vfmaq_f32(dot1, va, vb);
                na1 = vfmaq_f32(na1, va, va);
                nb1 = vfmaq_f32(nb1, vb, vb);

                let va = load_f32x4(a.add(off + 32));
                let vb = load_f32x4(b.add(off + 32));
                dot2 = vfmaq_f32(dot2, va, vb);
                na2 = vfmaq_f32(na2, va, va);
                nb2 = vfmaq_f32(nb2, vb, vb);

                let va = load_f32x4(a.add(off + 48));
                let vb = load_f32x4(b.add(off + 48));
                dot3 = vfmaq_f32(dot3, va, vb);
                na3 = vfmaq_f32(na3, va, va);
                nb3 = vfmaq_f32(nb3, vb, vb);
                i += 16;
            }
            while i + 4 <= n {
                let off = i * 4;
                let va = load_f32x4(a.add(off));
                let vb = load_f32x4(b.add(off));
                dot0 = vfmaq_f32(dot0, va, vb);
                na0 = vfmaq_f32(na0, va, va);
                nb0 = vfmaq_f32(nb0, vb, vb);
                i += 4;
            }

            let mut dot = hsum_neon(vaddq_f32(vaddq_f32(dot0, dot1), vaddq_f32(dot2, dot3)));
            let mut na = hsum_neon(vaddq_f32(vaddq_f32(na0, na1), vaddq_f32(na2, na3)));
            let mut nb = hsum_neon(vaddq_f32(vaddq_f32(nb0, nb1), vaddq_f32(nb2, nb3)));
            while i < n {
                let off = i * 4;
                let va = read_f32_le(a.add(off)) as f64;
                let vb = read_f32_le(b.add(off)) as f64;
                dot += va * vb;
                na += va * va;
                nb += vb * vb;
                i += 1;
            }
            (dot, na, nb)
        }
    }

    pub(super) unsafe fn norm_sq_neon(a: *const u8, n: usize) -> f64 {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            let mut acc2 = vdupq_n_f32(0.0);
            let mut acc3 = vdupq_n_f32(0.0);
            let mut i = 0usize;

            while i + 16 <= n {
                let off = i * 4;
                let v0 = load_f32x4(a.add(off));
                let v1 = load_f32x4(a.add(off + 16));
                let v2 = load_f32x4(a.add(off + 32));
                let v3 = load_f32x4(a.add(off + 48));
                acc0 = vfmaq_f32(acc0, v0, v0);
                acc1 = vfmaq_f32(acc1, v1, v1);
                acc2 = vfmaq_f32(acc2, v2, v2);
                acc3 = vfmaq_f32(acc3, v3, v3);
                i += 16;
            }
            while i + 4 <= n {
                let off = i * 4;
                let v = load_f32x4(a.add(off));
                acc0 = vfmaq_f32(acc0, v, v);
                i += 4;
            }

            let merged = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
            let mut sum = hsum_neon(merged);
            while i < n {
                let off = i * 4;
                let v = read_f32_le(a.add(off)) as f64;
                sum += v * v;
                i += 1;
            }
            sum
        }
    }

    pub(super) unsafe fn scale_inplace_neon(a: *mut u8, n: usize, scale: f32) {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let vs = vdupq_n_f32(scale);
            let mut i = 0usize;
            while i + 16 <= n {
                let off = i * 4;
                store_f32x4(a.add(off), vmulq_f32(load_f32x4(a.add(off)), vs));
                store_f32x4(a.add(off + 16), vmulq_f32(load_f32x4(a.add(off + 16)), vs));
                store_f32x4(a.add(off + 32), vmulq_f32(load_f32x4(a.add(off + 32)), vs));
                store_f32x4(a.add(off + 48), vmulq_f32(load_f32x4(a.add(off + 48)), vs));
                i += 16;
            }
            while i + 4 <= n {
                let off = i * 4;
                store_f32x4(a.add(off), vmulq_f32(load_f32x4(a.add(off)), vs));
                i += 4;
            }
            while i < n {
                let off = i * 4;
                write_f32_le(a.add(off), read_f32_le(a.add(off)) * scale);
                i += 1;
            }
        }
    }

    pub(super) unsafe fn pack_f64_neon(dst: *mut u8, src: *const f64, n: usize) {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let mut i = 0usize;
            while i + 4 <= n {
                let f0 = vcvt_f32_f64(load_f64x2(src.add(i)));
                let f1 = vcvt_f32_f64(load_f64x2(src.add(i + 2)));
                store_f32x4(dst.add(i * 4), vcombine_f32(f0, f1));
                i += 4;
            }
            while i < n {
                write_f32_le(dst.add(i * 4), read_f64_unaligned(src.add(i)) as f32);
                i += 1;
            }
        }
    }

    pub(super) unsafe fn unpack_f64_neon(dst: *mut f64, src: *const u8, n: usize) {
        // SAFETY: NEON is baseline on aarch64; pointer bounds are checked by loop guards.
        unsafe {
            let mut i = 0usize;
            while i + 4 <= n {
                let f = load_f32x4(src.add(i * 4));
                store_f64x2(dst.add(i), vcvt_f64_f32(vget_low_f32(f)));
                store_f64x2(dst.add(i + 2), vcvt_f64_f32(vget_high_f32(f)));
                i += 4;
            }
            while i < n {
                write_f64_unaligned(dst.add(i), read_f32_le(src.add(i * 4)) as f64);
                i += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Exported C ABI entry points
// ---------------------------------------------------------------------------

/// Compute the dot product of two packed little-endian `f32` vectors.
///
/// Returns `0.0` when either pointer is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `a` and `b` must each point to at least `dims * 4`
/// readable bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_dot(a: *const u8, b: *const u8, dims: i64) -> f64 {
    if a.is_null() || b.is_null() {
        return 0.0;
    }
    let Some(n) = valid_dims(dims, MAX_F32_DIMS) else {
        return 0.0;
    };
    let res = {
        #[cfg(target_arch = "x86_64")]
        {
            if n >= 16
                && std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::dot_avx512(a, b, n) }
            } else if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::dot_avx2(a, b, n) }
            } else {
                // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees `n * 4` readable bytes.
                unsafe { x86::dot_sse2(a, b, n) }
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            // SAFETY: NEON is guaranteed on aarch64; caller guarantees `n * 4` readable bytes.
            unsafe { neon::dot_neon(a, b, n) }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )))]
        {
            // SAFETY: Caller guarantees `n * 4` readable bytes.
            unsafe { scalar_dot(a, b, n) }
        }
    };
    if !res.is_finite() {
        // SAFETY: Caller guarantees `n * 4` readable bytes; f64 accumulation avoids f32 overflow and Inf - Inf false NaNs.
        return unsafe { scalar_dot(a, b, n) };
    }
    res
}

/// Compute the squared L2 (Euclidean) distance between two packed little-endian
/// `f32` vectors.
///
/// Returns `0.0` when either pointer is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `a` and `b` must each point to at least `dims * 4`
/// readable bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_l2_sq(a: *const u8, b: *const u8, dims: i64) -> f64 {
    if a.is_null() || b.is_null() {
        return 0.0;
    }
    let Some(n) = valid_dims(dims, MAX_F32_DIMS) else {
        return 0.0;
    };
    let res = {
        #[cfg(target_arch = "x86_64")]
        {
            if n >= 16
                && std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::l2_sq_avx512(a, b, n) }
            } else if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::l2_sq_avx2(a, b, n) }
            } else {
                // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees `n * 4` readable bytes.
                unsafe { x86::l2_sq_sse2(a, b, n) }
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            // SAFETY: NEON is guaranteed on aarch64; caller guarantees `n * 4` readable bytes.
            unsafe { neon::l2_sq_neon(a, b, n) }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )))]
        {
            // SAFETY: Caller guarantees `n * 4` readable bytes.
            unsafe { scalar_l2_sq(a, b, n) }
        }
    };
    if !res.is_finite() {
        // SAFETY: Caller guarantees `n * 4` readable bytes; f64 accumulation avoids f32 difference and square overflow.
        return unsafe { scalar_l2_sq(a, b, n) };
    }
    res
}

/// Compute `dot(a, b)`, `norm_sq(a)`, and `norm_sq(b)` in a single pass.
///
/// Writes `norm_sq(a)` to `*out_na` and `norm_sq(b)` to `*out_nb` when those
/// pointers are non-null, and returns `dot(a, b)`. Writes `0.0` and returns
/// `0.0` when `a` or `b` is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `a` and `b` must each point to at least `dims * 4`
/// readable bytes. Any non-null `out_na` or `out_nb` must be writable for 8
/// bytes.
unsafe fn f32_cosine_parts(
    a: *const u8,
    b: *const u8,
    dims: i64,
    out_na: *mut f64,
    out_nb: *mut f64,
) -> f64 {
    if a.is_null() || b.is_null() {
        if !out_na.is_null() {
            // SAFETY: Caller guarantees non-null `out_na` is writable for 8 bytes.
            unsafe { write_f64_unaligned(out_na, 0.0) };
        }
        if !out_nb.is_null() {
            // SAFETY: Caller guarantees non-null `out_nb` is writable for 8 bytes.
            unsafe { write_f64_unaligned(out_nb, 0.0) };
        }
        return 0.0;
    }
    let Some(n) = valid_dims(dims, MAX_F32_DIMS) else {
        if !out_na.is_null() {
            // SAFETY: Caller guarantees non-null `out_na` is writable for 8 bytes.
            unsafe { write_f64_unaligned(out_na, 0.0) };
        }
        if !out_nb.is_null() {
            // SAFETY: Caller guarantees non-null `out_nb` is writable for 8 bytes.
            unsafe { write_f64_unaligned(out_nb, 0.0) };
        }
        return 0.0;
    };

    let (dot, na, nb) = {
        #[cfg(target_arch = "x86_64")]
        {
            if n >= 16
                && std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::cosine_parts_avx512(a, b, n) }
            } else if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::cosine_parts_avx2(a, b, n) }
            } else {
                // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees `n * 4` readable bytes.
                unsafe { x86::cosine_parts_sse2(a, b, n) }
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            // SAFETY: NEON is guaranteed on aarch64; caller guarantees `n * 4` readable bytes.
            unsafe { neon::cosine_parts_neon(a, b, n) }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )))]
        {
            // SAFETY: Caller guarantees `n * 4` readable bytes.
            unsafe { scalar_cosine_parts(a, b, n) }
        }
    };

    if !out_na.is_null() {
        // SAFETY: Caller guarantees non-null `out_na` is writable for 8 bytes.
        unsafe { write_f64_unaligned(out_na, na) };
    }
    if !out_nb.is_null() {
        // SAFETY: Caller guarantees non-null `out_nb` is writable for 8 bytes.
        unsafe { write_f64_unaligned(out_nb, nb) };
    }
    dot
}

/// Compute cosine similarity between two packed little-endian `f32` vectors in a
/// single pass, returning `0.0` when either vector is empty, null, or zero-norm.
///
/// # Safety
/// When `dims > 0`, `a` and `b` must each point to at least `dims * 4`
/// readable bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_cosine_similarity(a: *const u8, b: *const u8, dims: i64) -> f64 {
    if a.is_null() || b.is_null() {
        return 0.0;
    }
    let Some(n) = valid_dims(dims, MAX_F32_DIMS) else {
        return 0.0;
    };
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    // SAFETY: Caller guarantees readable ranges; `na` and `nb` are valid stack outputs.
    let mut dot = unsafe { f32_cosine_parts(a, b, dims, &mut na, &mut nb) };
    if !na.is_finite() || !nb.is_finite() || !dot.is_finite() {
        // SAFETY: Caller guarantees `n * 4` readable bytes; f64 accumulation avoids f32 square overflow and false NaNs.
        (dot, na, nb) = unsafe { scalar_cosine_parts(a, b, n) };
    }
    if na.is_nan() || nb.is_nan() || dot.is_nan() {
        return f64::NAN;
    }
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 || denom.is_infinite() {
        return 0.0;
    }
    dot / denom
}

/// Compute the squared L2 norm of a packed little-endian `f32` vector.
///
/// Returns `0.0` when `a` is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `a` must point to at least `dims * 4` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_norm_sq(a: *const u8, dims: i64) -> f64 {
    if a.is_null() {
        return 0.0;
    }
    let Some(n) = valid_dims(dims, MAX_F32_DIMS) else {
        return 0.0;
    };
    let res = {
        #[cfg(target_arch = "x86_64")]
        {
            if n >= 16
                && std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::norm_sq_avx512(a, n) }
            } else if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` readable bytes.
                unsafe { x86::norm_sq_avx2(a, n) }
            } else {
                // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees `n * 4` readable bytes.
                unsafe { x86::norm_sq_sse2(a, n) }
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            // SAFETY: NEON is guaranteed on aarch64; caller guarantees `n * 4` readable bytes.
            unsafe { neon::norm_sq_neon(a, n) }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )))]
        {
            // SAFETY: Caller guarantees `n * 4` readable bytes.
            unsafe { scalar_norm_sq(a, n) }
        }
    };
    if !res.is_finite() {
        // SAFETY: Caller guarantees `n * 4` readable bytes; f64 accumulation avoids f32 square overflow.
        return unsafe { scalar_norm_sq(a, n) };
    }
    res
}

/// Multiply every packed little-endian `f32` lane in place by `scale as f32`.
///
/// No-op when `a` is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `a` must point to at least `dims * 4` readable and writable
/// bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_scale_inplace(a: *mut u8, dims: i64, scale: f64) {
    if a.is_null() {
        return;
    }
    let Some(n) = valid_dims(dims, MAX_F32_DIMS) else {
        return;
    };
    let s = scale as f32;
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 16
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx2")
        {
            // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` writable bytes.
            unsafe { x86::scale_inplace_avx512(a, n, s) };
            return;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: CPU feature check succeeded; caller guarantees `n * 4` writable bytes.
            unsafe { x86::scale_inplace_avx2(a, n, s) };
            return;
        }
        // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees `n * 4` writable bytes.
        unsafe { x86::scale_inplace_sse2(a, n, s) };
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        // SAFETY: NEON is guaranteed on aarch64; caller guarantees `n * 4` writable bytes.
        unsafe { neon::scale_inplace_neon(a, n, s) };
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        // SAFETY: Caller guarantees `n * 4` writable bytes.
        unsafe { scalar_scale_inplace(a, n, s) };
    }
}

/// Convert `dims` `f64` values at `src` into packed little-endian `f32` bytes
/// at `dst`.
///
/// No-op when `dst` or `src` is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `src` must point to `dims` readable `f64` values and `dst`
/// must point to `dims * 4` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_pack_f64(dst: *mut u8, src: *const f64, dims: i64) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let Some(n) = valid_dims(dims, MAX_F64_DIMS) else {
        return;
    };
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx2")
        {
            // SAFETY: CPU feature check succeeded; caller guarantees valid ranges.
            unsafe { x86::pack_f64_avx512(dst, src, n) };
            return;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: CPU feature check succeeded; caller guarantees valid ranges.
            unsafe { x86::pack_f64_avx2(dst, src, n) };
            return;
        }
        // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees valid ranges.
        unsafe { x86::pack_f64_sse2(dst, src, n) };
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        // SAFETY: NEON is guaranteed on aarch64; caller guarantees valid ranges.
        unsafe { neon::pack_f64_neon(dst, src, n) };
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        // SAFETY: Caller guarantees valid ranges.
        unsafe { scalar_pack_f64(dst, src, n) };
    }
}

/// Convert `dims` packed little-endian `f32` values at `src` into `f64` values
/// at `dst`.
///
/// No-op when `dst` or `src` is null or `dims <= 0`.
///
/// # Safety
/// When `dims > 0`, `src` must point to `dims * 4` readable bytes and `dst`
/// must point to `dims` writable `f64` values.
#[no_mangle]
pub unsafe extern "C" fn pith_f32_unpack_f64(dst: *mut f64, src: *const u8, dims: i64) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let Some(n) = valid_dims(dims, MAX_F64_DIMS) else {
        return;
    };
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx2")
        {
            // SAFETY: CPU feature check succeeded; caller guarantees valid ranges.
            unsafe { x86::unpack_f64_avx512(dst, src, n) };
            return;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: CPU feature check succeeded; caller guarantees valid ranges.
            unsafe { x86::unpack_f64_avx2(dst, src, n) };
            return;
        }
        // SAFETY: SSE2 is guaranteed on x86-64; caller guarantees valid ranges.
        unsafe { x86::unpack_f64_sse2(dst, src, n) };
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        // SAFETY: NEON is guaranteed on aarch64; caller guarantees valid ranges.
        unsafe { neon::unpack_f64_neon(dst, src, n) };
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        // SAFETY: Caller guarantees valid ranges.
        unsafe { scalar_unpack_f64(dst, src, n) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_DIMS: &[usize] = &[0, 1, 3, 4, 7, 8, 15, 16, 31, 32, 33, 128, 384, 1536];

    fn make_f32_bytes(vals: &[f32], lead_pad: usize) -> Vec<u8> {
        let mut out = vec![0xAAu8; lead_pad + vals.len() * 4 + 7];
        for (i, &v) in vals.iter().enumerate() {
            let off = lead_pad + i * 4;
            out[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn gen_vec(n: usize, seed: u64) -> Vec<f32> {
        let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let bits = ((state >> 32) as u32) as f64 / (u32::MAX as f64);
            let v = (bits * 20.0 - 10.0) as f32;
            out.push(v);
        }
        out
    }

    fn assert_close(got: f64, expected: f64, scale: f64, label: &str) {
        let tol = 1e-5 * scale.max(1.0);
        let diff = (got - expected).abs();
        assert!(
            diff <= tol,
            "{label}: got={got}, expected={expected}, diff={diff}, tol={tol}"
        );
    }

    #[test]
    fn null_and_non_positive_dims_are_safe() {
        let mut out_na = 42.0f64;
        let mut out_nb = 99.0f64;
        let sample = make_f32_bytes(&[1.0, 2.0, 3.0, 4.0], 0);
        let mut mut_sample = sample.clone();
        let mut f64_buf = [7.0f64; 4];

        unsafe {
            assert_eq!(pith_f32_dot(std::ptr::null(), sample.as_ptr(), 4), 0.0);
            assert_eq!(pith_f32_dot(sample.as_ptr(), std::ptr::null(), 4), 0.0);
            assert_eq!(pith_f32_dot(sample.as_ptr(), sample.as_ptr(), 0), 0.0);
            assert_eq!(pith_f32_dot(sample.as_ptr(), sample.as_ptr(), -5), 0.0);
            assert_eq!(pith_f32_dot(sample.as_ptr(), sample.as_ptr(), i64::MAX), 0.0);

            assert_eq!(pith_f32_l2_sq(std::ptr::null(), sample.as_ptr(), 4), 0.0);
            assert_eq!(pith_f32_l2_sq(sample.as_ptr(), std::ptr::null(), 4), 0.0);
            assert_eq!(pith_f32_l2_sq(sample.as_ptr(), sample.as_ptr(), 0), 0.0);
            assert_eq!(pith_f32_l2_sq(sample.as_ptr(), sample.as_ptr(), -1), 0.0);

            assert_eq!(
                f32_cosine_parts(
                    std::ptr::null(),
                    sample.as_ptr(),
                    4,
                    &mut out_na,
                    &mut out_nb,
                ),
                0.0
            );
            assert_eq!(out_na, 0.0);
            assert_eq!(out_nb, 0.0);

            out_na = 5.0;
            out_nb = 6.0;
            assert_eq!(
                f32_cosine_parts(
                    sample.as_ptr(),
                    sample.as_ptr(),
                    -3,
                    &mut out_na,
                    &mut out_nb,
                ),
                0.0
            );
            assert_eq!(out_na, 0.0);
            assert_eq!(out_nb, 0.0);

            // Null output pointers are ignored cleanly.
            let dot = f32_cosine_parts(
                sample.as_ptr(),
                sample.as_ptr(),
                4,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_close(dot, 30.0, 30.0, "cosine_parts null outs");

            assert_eq!(pith_f32_norm_sq(std::ptr::null(), 4), 0.0);
            assert_eq!(pith_f32_norm_sq(sample.as_ptr(), 0), 0.0);
            assert_eq!(pith_f32_norm_sq(sample.as_ptr(), -2), 0.0);

            pith_f32_scale_inplace(std::ptr::null_mut(), 4, 2.0);
            pith_f32_scale_inplace(mut_sample.as_mut_ptr(), 0, 2.0);
            pith_f32_scale_inplace(mut_sample.as_mut_ptr(), -4, 2.0);
            assert_eq!(mut_sample, sample);

            pith_f32_pack_f64(std::ptr::null_mut(), f64_buf.as_ptr(), 4);
            pith_f32_pack_f64(mut_sample.as_mut_ptr(), std::ptr::null(), 4);
            pith_f32_pack_f64(mut_sample.as_mut_ptr(), f64_buf.as_ptr(), 0);
            pith_f32_pack_f64(mut_sample.as_mut_ptr(), f64_buf.as_ptr(), -1);
            assert_eq!(mut_sample, sample);

            pith_f32_unpack_f64(std::ptr::null_mut(), sample.as_ptr(), 4);
            pith_f32_unpack_f64(f64_buf.as_mut_ptr(), std::ptr::null(), 4);
            pith_f32_unpack_f64(f64_buf.as_mut_ptr(), sample.as_ptr(), 0);
            pith_f32_unpack_f64(f64_buf.as_mut_ptr(), sample.as_ptr(), -1);
            assert_eq!(f64_buf, [7.0f64; 4]);
        }
    }

    #[test]
    fn kernels_match_scalar_across_dims_and_unaligned_offsets() {
        for &dims in TEST_DIMS {
            let va = gen_vec(dims, 100 + dims as u64);
            let vb = gen_vec(dims, 900 + dims as u64);

            let ref_dot: f64 = va.iter().zip(&vb).map(|(&x, &y)| (x as f64) * (y as f64)).sum();
            let ref_l2: f64 = va
                .iter()
                .zip(&vb)
                .map(|(&x, &y)| {
                    let d = (x as f64) - (y as f64);
                    d * d
                })
                .sum();
            let ref_na: f64 = va.iter().map(|&x| (x as f64) * (x as f64)).sum();
            let ref_nb: f64 = vb.iter().map(|&x| (x as f64) * (x as f64)).sum();
            let mag = (ref_na + ref_nb).max(1.0);

            for pad_a in 0..4usize {
                for pad_b in 0..4usize {
                    let ba = make_f32_bytes(&va, pad_a);
                    let bb = make_f32_bytes(&vb, pad_b);
                    let pa = unsafe { ba.as_ptr().add(pad_a) };
                    let pb = unsafe { bb.as_ptr().add(pad_b) };

                    let mut na = -1.0f64;
                    let mut nb = -1.0f64;
                    unsafe {
                        let dot = pith_f32_dot(pa, pb, dims as i64);
                        let l2 = pith_f32_l2_sq(pa, pb, dims as i64);
                        let cdot = f32_cosine_parts(pa, pb, dims as i64, &mut na, &mut nb);
                        let norm_a = pith_f32_norm_sq(pa, dims as i64);

                        assert_close(dot, ref_dot, mag, &format!("dot dims={dims} pad=({pad_a},{pad_b})"));
                        assert_close(l2, ref_l2, mag, &format!("l2_sq dims={dims} pad=({pad_a},{pad_b})"));
                        assert_close(cdot, ref_dot, mag, &format!("cos dot dims={dims} pad=({pad_a},{pad_b})"));
                        assert_close(na, ref_na, mag, &format!("cos na dims={dims} pad=({pad_a},{pad_b})"));
                        assert_close(nb, ref_nb, mag, &format!("cos nb dims={dims} pad=({pad_a},{pad_b})"));
                        assert_close(norm_a, ref_na, mag, &format!("norm_sq dims={dims} pad=({pad_a},{pad_b})"));

                        // Also test scalar reference kernels directly.
                        let s_dot = scalar_dot(pa, pb, dims);
                        let s_l2 = scalar_l2_sq(pa, pb, dims);
                        let (sc_dot, sc_na, sc_nb) = scalar_cosine_parts(pa, pb, dims);
                        let s_na = scalar_norm_sq(pa, dims);
                        assert_close(s_dot, ref_dot, mag, "scalar_dot");
                        assert_close(s_l2, ref_l2, mag, "scalar_l2_sq");
                        assert_close(sc_dot, ref_dot, mag, "scalar_cos_dot");
                        assert_close(sc_na, ref_na, mag, "scalar_cos_na");
                        assert_close(sc_nb, ref_nb, mag, "scalar_cos_nb");
                        assert_close(s_na, ref_na, mag, "scalar_norm_sq");
                    }
                }
            }
        }
    }

    #[test]
    fn zero_and_negative_vectors_behave_accurately() {
        for &dims in &[1usize, 7, 16, 33, 128] {
            let zeros = vec![0.0f32; dims];
            let negs: Vec<f32> = (0..dims).map(|i| -((i as f32) * 0.25 + 1.0)).collect();
            let pos: Vec<f32> = negs.iter().map(|&v| -v).collect();

            let bz = make_f32_bytes(&zeros, 1);
            let bn = make_f32_bytes(&negs, 2);
            let bp = make_f32_bytes(&pos, 3);
            let pz = unsafe { bz.as_ptr().add(1) };
            let pn = unsafe { bn.as_ptr().add(2) };
            let pp = unsafe { bp.as_ptr().add(3) };

            let mut na = 1.0;
            let mut nb = 1.0;
            unsafe {
                assert_eq!(pith_f32_dot(pz, pz, dims as i64), 0.0);
                assert_eq!(pith_f32_l2_sq(pz, pz, dims as i64), 0.0);
                assert_eq!(pith_f32_norm_sq(pz, dims as i64), 0.0);
                assert_eq!(f32_cosine_parts(pz, pn, dims as i64, &mut na, &mut nb), 0.0);
                assert_eq!(na, 0.0);
                assert!(nb > 0.0);

                // Opposite vectors: dot == -norm_sq, l2_sq == 4 * norm_sq.
                let norm_n = pith_f32_norm_sq(pn, dims as i64);
                let dot_np = pith_f32_dot(pn, pp, dims as i64);
                let l2_np = pith_f32_l2_sq(pn, pp, dims as i64);
                assert_close(dot_np, -norm_n, norm_n, "opposite dot");
                assert_close(l2_np, 4.0 * norm_n, 4.0 * norm_n, "opposite l2_sq");
                assert_eq!(pith_f32_l2_sq(pn, pn, dims as i64), 0.0);
            }
        }
    }

    #[test]
    fn nan_large_finite_and_infinite_cosine_and_norm_sq() {
        for &dims in &[1usize, 2, 16, 33] {
            let nan_vec = vec![f32::NAN; dims];
            let zero_vec = vec![0.0f32; dims];
            let large = vec![1e20_f32; dims];
            let alt: Vec<f32> = (0..dims)
                .map(|i| if i % 2 == 0 { 1e20_f32 } else { -1e20_f32 })
                .collect();
            let inf_vec = vec![f32::INFINITY; dims];

            let b_nan = make_f32_bytes(&nan_vec, 0);
            let b_zero = make_f32_bytes(&zero_vec, 0);
            let b_large = make_f32_bytes(&large, 0);
            let b_alt = make_f32_bytes(&alt, 0);
            let b_inf = make_f32_bytes(&inf_vec, 0);

            unsafe {
                // NaN paired with zero must return NaN, not 0.0.
                assert!(pith_f32_cosine_similarity(b_nan.as_ptr(), b_zero.as_ptr(), dims as i64).is_nan());
                assert!(pith_f32_cosine_similarity(b_zero.as_ptr(), b_nan.as_ptr(), dims as i64).is_nan());

                // Large finite values (1e20^2 overflows f32) fall back to f64 accumulation cleanly.
                let nsq = pith_f32_norm_sq(b_large.as_ptr(), dims as i64);
                let expected_nsq = (dims as f64) * (1e20_f32 as f64) * (1e20_f32 as f64);
                assert!(nsq.is_finite(), "expected finite norm_sq for dims={dims}, got {nsq}");
                assert_close(nsq, expected_nsq, expected_nsq, "large norm_sq");

                let cos_same = pith_f32_cosine_similarity(b_large.as_ptr(), b_large.as_ptr(), dims as i64);
                assert_close(cos_same, 1.0, 1.0, "large cosine same");

                if dims % 2 == 0 {
                    let cos_orth = pith_f32_cosine_similarity(b_large.as_ptr(), b_alt.as_ptr(), dims as i64);
                    assert_close(cos_orth, 0.0, 1.0, "large cosine orthogonal");
                }

                // True +Inf inputs stay finite/well-defined without panicking.
                assert!(pith_f32_norm_sq(b_inf.as_ptr(), dims as i64).is_infinite());
                assert_eq!(
                    pith_f32_cosine_similarity(b_inf.as_ptr(), b_large.as_ptr(), dims as i64),
                    0.0
                );
                assert!(pith_f32_cosine_similarity(b_inf.as_ptr(), b_zero.as_ptr(), dims as i64).is_nan());
            }
        }
    }

    #[test]
    fn scale_pack_and_unpack_roundtrip_across_dims_and_offsets() {
        for &dims in TEST_DIMS {
            let src_f64: Vec<f64> = gen_vec(dims, 555 + dims as u64)
                .into_iter()
                .map(|v| v as f64)
                .collect();

            for pad in 0..4usize {
                let mut packed = vec![0x55u8; pad + dims * 4 + 7];
                let mut unpacked = vec![-123.0f64; dims];
                let scale = -0.375f64;

                unsafe {
                    let p = packed.as_mut_ptr().add(pad);
                    pith_f32_pack_f64(p, src_f64.as_ptr(), dims as i64);
                    pith_f32_unpack_f64(unpacked.as_mut_ptr(), p, dims as i64);

                    for i in 0..dims {
                        assert_eq!(
                            unpacked[i],
                            (src_f64[i] as f32) as f64,
                            "pack/unpack mismatch dims={dims} pad={pad} i={i}"
                        );
                    }

                    // Padding bytes before and after the packed range stay untouched.
                    assert!(packed[..pad].iter().all(|&b| b == 0x55));
                    assert!(packed[pad + dims * 4..].iter().all(|&b| b == 0x55));

                    pith_f32_scale_inplace(p, dims as i64, scale);
                    pith_f32_unpack_f64(unpacked.as_mut_ptr(), p, dims as i64);
                    for i in 0..dims {
                        let expected = ((src_f64[i] as f32) * (scale as f32)) as f64;
                        assert_eq!(
                            unpacked[i], expected,
                            "scale mismatch dims={dims} pad={pad} i={i}"
                        );
                    }
                    assert!(packed[..pad].iter().all(|&b| b == 0x55));
                    assert!(packed[pad + dims * 4..].iter().all(|&b| b == 0x55));

                    // Exercise portable scalar pack/scale/unpack directly.
                    let mut sp = vec![0u8; pad + dims * 4];
                    let mut su = vec![0.0f64; dims];
                    let q = sp.as_mut_ptr().add(pad);
                    scalar_pack_f64(q, src_f64.as_ptr(), dims);
                    scalar_scale_inplace(q, dims, scale as f32);
                    scalar_unpack_f64(su.as_mut_ptr(), q, dims);
                    assert_eq!(su, unpacked);
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_tiers_agree_with_scalar_reference() {
        for &dims in TEST_DIMS {
            let va = gen_vec(dims, 1234 + dims as u64);
            let vb = gen_vec(dims, 5678 + dims as u64);
            let ba = make_f32_bytes(&va, 1);
            let bb = make_f32_bytes(&vb, 3);
            let pa = unsafe { ba.as_ptr().add(1) };
            let pb = unsafe { bb.as_ptr().add(3) };

            let (ref_dot, ref_na, ref_nb) = unsafe { scalar_cosine_parts(pa, pb, dims) };
            let ref_l2 = unsafe { scalar_l2_sq(pa, pb, dims) };
            let mag = (ref_na + ref_nb).max(1.0);

            unsafe {
                // SSE2 is always available on x86-64.
                assert_close(x86::dot_sse2(pa, pb, dims), ref_dot, mag, "sse2 dot");
                assert_close(x86::l2_sq_sse2(pa, pb, dims), ref_l2, mag, "sse2 l2");
                assert_close(x86::norm_sq_sse2(pa, dims), ref_na, mag, "sse2 norm");
                let (cd, cna, cnb) = x86::cosine_parts_sse2(pa, pb, dims);
                assert_close(cd, ref_dot, mag, "sse2 cos dot");
                assert_close(cna, ref_na, mag, "sse2 cos na");
                assert_close(cnb, ref_nb, mag, "sse2 cos nb");

                if std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma")
                {
                    assert_close(x86::dot_avx2(pa, pb, dims), ref_dot, mag, "avx2 dot");
                    assert_close(x86::l2_sq_avx2(pa, pb, dims), ref_l2, mag, "avx2 l2");
                    assert_close(x86::norm_sq_avx2(pa, dims), ref_na, mag, "avx2 norm");
                    let (cd, cna, cnb) = x86::cosine_parts_avx2(pa, pb, dims);
                    assert_close(cd, ref_dot, mag, "avx2 cos dot");
                    assert_close(cna, ref_na, mag, "avx2 cos na");
                    assert_close(cnb, ref_nb, mag, "avx2 cos nb");
                }

                if std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma")
                {
                    assert_close(x86::dot_avx512(pa, pb, dims), ref_dot, mag, "avx512 dot");
                    assert_close(x86::l2_sq_avx512(pa, pb, dims), ref_l2, mag, "avx512 l2");
                    assert_close(x86::norm_sq_avx512(pa, dims), ref_na, mag, "avx512 norm");
                    let (cd, cna, cnb) = x86::cosine_parts_avx512(pa, pb, dims);
                    assert_close(cd, ref_dot, mag, "avx512 cos dot");
                    assert_close(cna, ref_na, mag, "avx512 cos na");
                    assert_close(cnb, ref_nb, mag, "avx512 cos nb");
                }

                // Verify pack/unpack/scale across SSE2, AVX2, AVX-512F.
                let src: Vec<f64> = va.iter().map(|&v| v as f64).collect();
                let mut dst = vec![0u8; dims * 4 + 3];
                let mut back = vec![0.0f64; dims];
                let p = dst.as_mut_ptr().add(1);

                x86::pack_f64_sse2(p, src.as_ptr(), dims);
                x86::unpack_f64_sse2(back.as_mut_ptr(), p, dims);
                assert_eq!(back, src);
                x86::scale_inplace_sse2(p, dims, 2.5);
                x86::unpack_f64_sse2(back.as_mut_ptr(), p, dims);
                for i in 0..dims {
                    assert_eq!(back[i], ((va[i] * 2.5f32) as f64));
                }

                if std::arch::is_x86_feature_detected!("avx2") {
                    x86::pack_f64_avx2(p, src.as_ptr(), dims);
                    x86::unpack_f64_avx2(back.as_mut_ptr(), p, dims);
                    assert_eq!(back, src);
                    x86::scale_inplace_avx2(p, dims, 2.5);
                    x86::unpack_f64_avx2(back.as_mut_ptr(), p, dims);
                    for i in 0..dims {
                        assert_eq!(back[i], ((va[i] * 2.5f32) as f64));
                    }
                }

                if std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx2")
                {
                    x86::pack_f64_avx512(p, src.as_ptr(), dims);
                    x86::unpack_f64_avx512(back.as_mut_ptr(), p, dims);
                    assert_eq!(back, src);
                    x86::scale_inplace_avx512(p, dims, 2.5);
                    x86::unpack_f64_avx512(back.as_mut_ptr(), p, dims);
                    for i in 0..dims {
                        assert_eq!(back[i], ((va[i] * 2.5f32) as f64));
                    }
                }
            }
        }
    }

    #[test]
    fn large_finite_vectors_fall_back_to_f64_without_overflow_or_false_nan() {
        // Dot cancellation: (+Inf) + (-Inf) in f32 lanes must recover exact 0.0 in f64.
        let a_cancel = make_f32_bytes(&[2.0e19, 2.0e19], 0);
        let b_cancel = make_f32_bytes(&[2.0e19, -2.0e19], 0);
        let dot_cancel = unsafe { pith_f32_dot(a_cancel.as_ptr(), b_cancel.as_ptr(), 2) };
        assert_eq!(dot_cancel, 0.0);

        // Same cancellation across 16+ lanes (exercises AVX2 and AVX-512F paths too).
        let a_wide: Vec<f32> = vec![2.0e19; 32];
        let b_wide: Vec<f32> = (0..32)
            .map(|i| if i % 2 == 0 { 2.0e19 } else { -2.0e19 })
            .collect();
        let ba_wide = make_f32_bytes(&a_wide, 0);
        let bb_wide = make_f32_bytes(&b_wide, 0);
        assert_eq!(
            unsafe { pith_f32_dot(ba_wide.as_ptr(), bb_wide.as_ptr(), 32) },
            0.0
        );
        assert_eq!(
            unsafe { pith_f32_cosine_similarity(ba_wide.as_ptr(), bb_wide.as_ptr(), 32) },
            0.0
        );

        // Dot product overflowing f32::MAX stays finite in f64.
        let a_big = make_f32_bytes(&[2.0e19, 0.0], 0);
        let b_big = make_f32_bytes(&[2.0e19, 0.0], 0);
        let dot_big = unsafe { pith_f32_dot(a_big.as_ptr(), b_big.as_ptr(), 2) };
        assert!(dot_big.is_finite());
        let expected_sq = (2.0e19_f32 as f64) * (2.0e19_f32 as f64);
        assert_close(dot_big, expected_sq, expected_sq, "large f32 dot");

        // L2 squared overflowing f32::MAX on d*d stays finite in f64.
        let zeros = make_f32_bytes(&[0.0, 0.0], 0);
        let l2_big = unsafe { pith_f32_l2_sq(a_big.as_ptr(), zeros.as_ptr(), 2) };
        assert!(l2_big.is_finite());
        assert_close(l2_big, expected_sq, expected_sq, "large f32 l2_sq");

        // L2 squared overflowing f32::MAX even on (a - b) stays finite in f64.
        let a_sub = make_f32_bytes(&[2.0e38], 0);
        let b_sub = make_f32_bytes(&[-2.0e38], 0);
        let l2_sub = unsafe { pith_f32_l2_sq(a_sub.as_ptr(), b_sub.as_ptr(), 1) };
        let d_sub = (2.0e38_f32 as f64) - (-2.0e38_f32 as f64);
        assert!(l2_sub.is_finite());
        assert_close(l2_sub, d_sub * d_sub, d_sub * d_sub, "sub-overflow f32 l2_sq");

        // Genuine NaN inputs still return NaN.
        let nan_vec = make_f32_bytes(&[f32::NAN, 1.0], 0);
        let one_vec = make_f32_bytes(&[1.0, 1.0], 0);
        assert!(unsafe { pith_f32_dot(nan_vec.as_ptr(), one_vec.as_ptr(), 2) }.is_nan());
        assert!(unsafe { pith_f32_l2_sq(nan_vec.as_ptr(), one_vec.as_ptr(), 2) }.is_nan());
        assert!(
            unsafe { pith_f32_cosine_similarity(nan_vec.as_ptr(), one_vec.as_ptr(), 2) }.is_nan()
        );
    }
}
