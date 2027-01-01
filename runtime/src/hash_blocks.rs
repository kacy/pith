//! Hardware block loops for the checksum and digest code in std.
//!
//! std.checksum and std.hash are written in Pith: padding, buffering, the
//! tail and a portable block loop all live there. On CPUs with the right
//! instructions, the bulk of the input goes through one of the functions
//! below instead. Each takes a whole run of blocks per call and reports
//! when it cannot help, so the Pith loop then does the work. Cranelift has
//! no carry-less multiply, CRC or SHA instructions, so Pith code cannot emit
//! them itself.

use crate::bytes::with_bytes;
use crate::collections::list::with_primitive_words_mut;

#[inline(always)]
fn crc32_fold_slice(crc: i64, bytes: &[u8], len: i64) -> i64 {
    if len < 64 || len % 16 != 0 || len as u64 > bytes.len() as u64 {
        return -1;
    }
    match crc32_hw(crc as u32, &bytes[..len as usize]) {
        Some(folded) => folded as i64,
        None => -1,
    }
}

#[inline(always)]
fn sha256_blocks_slice(words: &mut [i64], bytes: &[u8], blocks: i64) -> i64 {
    if words.len() != 8 || blocks < 0 || (blocks as u64).saturating_mul(64) > bytes.len() as u64 {
        return 0;
    }
    let mut h = [0u32; 8];
    for (out, &word) in h.iter_mut().zip(words.iter()) {
        *out = word as u32;
    }
    if !sha256_hw(&mut h, &bytes[..blocks as usize * 64]) {
        return 0;
    }
    for (word, &out) in words.iter_mut().zip(h.iter()) {
        *word = out as i64;
    }
    1
}

#[inline(always)]
fn sha512_blocks_slice(words: &mut [i64], bytes: &[u8], blocks: i64) -> i64 {
    if words.len() != 8 || blocks < 0 || (blocks as u64).saturating_mul(128) > bytes.len() as u64 {
        return 0;
    }
    let mut h = [0u64; 8];
    for (out, &word) in h.iter_mut().zip(words.iter()) {
        *out = word as u64;
    }
    sha512_blocks_dispatch(&mut h, &bytes[..blocks as usize * 128]);
    for (word, &out) in words.iter_mut().zip(h.iter()) {
        *word = out as i64;
    }
    1
}

/// Fold `len` bytes from the start of `data` into the CRC-32 (IEEE)
/// register `crc`, as std.checksum keeps it: inverted, before the final
/// xor. `len` must be a multiple of 16 and at least 64. Returns the new
/// register, or -1 when the CPU lacks the instructions or an argument is
/// out of range, and the caller then runs its own loop.
#[no_mangle]
pub unsafe extern "C" fn pith_crc32_fold(crc: i64, data: i64, len: i64) -> i64 {
    // SAFETY: `data` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(data, |bytes| crc32_fold_slice(crc, bytes, len)) }.unwrap_or(-1)
}

/// Run the SHA-256 compression function over `blocks` 64-byte blocks from
/// the start of `data`. `state` is a list of eight Ints holding the 32-bit
/// chaining words, updated in place. Returns 1 when it did, or 0 when the
/// CPU lacks the instructions or an argument is out of range, and the
/// caller then runs its own loop with the state unchanged.
#[no_mangle]
pub unsafe extern "C" fn pith_sha256_blocks(state: i64, data: i64, blocks: i64) -> i64 {
    // SAFETY: `data` (`PithBytes`) and `state` (`ListImpl`) are distinct handle types
    // validated before borrowing their slices.
    unsafe {
        with_bytes(data, |bytes| {
            with_primitive_words_mut(state, |words| sha256_blocks_slice(words, bytes, blocks))
        })
    }
    .flatten()
    .unwrap_or(0)
}

/// Run the SHA-512 compression function (shared by SHA-512 and SHA-384) over
/// `blocks` 128-byte blocks from the start of `data`. `state` is a list of
/// eight Ints holding the 64-bit chaining words, updated in place. Returns 1
/// when it did, or 0 when an argument is out of range, leaving `state`
/// untouched so the caller can fall back.
#[no_mangle]
pub unsafe extern "C" fn pith_sha512_blocks(state: i64, data: i64, blocks: i64) -> i64 {
    // SAFETY: `data` (`PithBytes`) and `state` (`ListImpl`) are distinct handle types
    // validated before borrowing their slices.
    unsafe {
        with_bytes(data, |bytes| {
            with_primitive_words_mut(state, |words| sha512_blocks_slice(words, bytes, blocks))
        })
    }
    .flatten()
    .unwrap_or(0)
}

/// Fold `data` (a multiple of 16 bytes, at least 64) into the CRC-32
/// register, or None when the CPU lacks the instructions.
fn crc32_hw(crc: u32, data: &[u8]) -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    {
        if data.len() >= 256
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("vpclmulqdq")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            return Some(x86::crc32_fold_avx512(crc, data));
        }
        if data.len() >= 128
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("vpclmulqdq")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            return Some(x86::crc32_fold_avx2(crc, data));
        }
        if std::arch::is_x86_feature_detected!("pclmulqdq")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            return Some(x86::crc32_fold(crc, data));
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("crc") {
            return Some(arm::crc32_fold(crc, data));
        }
    }
    let _ = (crc, data);
    None
}

/// Compress the 64-byte blocks of `data` into `state`, or return false,
/// with `state` untouched, when the CPU lacks the instructions.
fn sha256_hw(state: &mut [u32; 8], data: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sha")
            && std::arch::is_x86_feature_detected!("ssse3")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            x86::sha256_blocks(state, data);
            return true;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("sha2") {
            arm::sha256_blocks(state, data);
            return true;
        }
    }
    let _ = (state, data);
    false
}

/// Compress the 128-byte blocks of `data` into `state` (shared by SHA-512 and
/// SHA-384), dispatching to the AVX2 + BMI2 kernel on x86-64 when available.
fn sha512_blocks_dispatch(state: &mut [u64; 8], data: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("bmi2")
        {
            x86::sha512_blocks_avx2_bmi2(state, data);
            return;
        }
    }
    sha512_blocks_portable(state, data);
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// FIPS 180-4 §4.2.3 SHA-512 round constants.
const K512: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

/// Native Rust SHA-512 block compression loop (also used by SHA-384).
/// Compiled by LLVM with full 64-bit rotate codegen and zero per-word bounds
/// checks, keeping the 16-word rolling schedule and 8 state words in registers.
fn sha512_blocks_portable(state: &mut [u64; 8], data: &[u8]) {
    macro_rules! sha512_round {
        ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $g:ident, $h:ident, $k:expr, $w:expr) => {{
            let s1 = $e.rotate_right(14) ^ $e.rotate_right(18) ^ $e.rotate_right(41);
            let ch = $g ^ ($e & ($f ^ $g));
            let t1 = $h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add($k)
                .wrapping_add($w);
            let s0 = $a.rotate_right(28) ^ $a.rotate_right(34) ^ $a.rotate_right(39);
            let maj = ($a & $b) | ($c & ($a | $b));
            $d = $d.wrapping_add(t1);
            $h = t1.wrapping_add(s0.wrapping_add(maj));
        }};
    }
    macro_rules! sha512_schedule {
        ($w:ident, $i:expr) => {{
            let w1 = $w[($i + 1) & 15];
            let w9 = $w[($i + 9) & 15];
            let w14 = $w[($i + 14) & 15];
            let s0 = w1.rotate_right(1) ^ w1.rotate_right(8) ^ (w1 >> 7);
            let s1 = w14.rotate_right(19) ^ w14.rotate_right(61) ^ (w14 >> 6);
            $w[$i] = $w[$i].wrapping_add(s0).wrapping_add(w9).wrapping_add(s1);
            $w[$i]
        }};
    }

    for block in data.chunks_exact(128) {
        let mut w = [0u64; 16];
        for (slot, chunk) in w.iter_mut().zip(block.chunks_exact(8)) {
            *slot = u64::from_be_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

        sha512_round!(a, b, c, d, e, f, g, h, K512[0], w[0]);
        sha512_round!(h, a, b, c, d, e, f, g, K512[1], w[1]);
        sha512_round!(g, h, a, b, c, d, e, f, K512[2], w[2]);
        sha512_round!(f, g, h, a, b, c, d, e, K512[3], w[3]);
        sha512_round!(e, f, g, h, a, b, c, d, K512[4], w[4]);
        sha512_round!(d, e, f, g, h, a, b, c, K512[5], w[5]);
        sha512_round!(c, d, e, f, g, h, a, b, K512[6], w[6]);
        sha512_round!(b, c, d, e, f, g, h, a, K512[7], w[7]);
        sha512_round!(a, b, c, d, e, f, g, h, K512[8], w[8]);
        sha512_round!(h, a, b, c, d, e, f, g, K512[9], w[9]);
        sha512_round!(g, h, a, b, c, d, e, f, K512[10], w[10]);
        sha512_round!(f, g, h, a, b, c, d, e, K512[11], w[11]);
        sha512_round!(e, f, g, h, a, b, c, d, K512[12], w[12]);
        sha512_round!(d, e, f, g, h, a, b, c, K512[13], w[13]);
        sha512_round!(c, d, e, f, g, h, a, b, K512[14], w[14]);
        sha512_round!(b, c, d, e, f, g, h, a, K512[15], w[15]);

        let mut base = 16;
        while base < 80 {
            let k = &K512[base..base + 16];
            let w0 = sha512_schedule!(w, 0);
            sha512_round!(a, b, c, d, e, f, g, h, k[0], w0);
            let w1 = sha512_schedule!(w, 1);
            sha512_round!(h, a, b, c, d, e, f, g, k[1], w1);
            let w2 = sha512_schedule!(w, 2);
            sha512_round!(g, h, a, b, c, d, e, f, k[2], w2);
            let w3 = sha512_schedule!(w, 3);
            sha512_round!(f, g, h, a, b, c, d, e, k[3], w3);
            let w4 = sha512_schedule!(w, 4);
            sha512_round!(e, f, g, h, a, b, c, d, k[4], w4);
            let w5 = sha512_schedule!(w, 5);
            sha512_round!(d, e, f, g, h, a, b, c, k[5], w5);
            let w6 = sha512_schedule!(w, 6);
            sha512_round!(c, d, e, f, g, h, a, b, k[6], w6);
            let w7 = sha512_schedule!(w, 7);
            sha512_round!(b, c, d, e, f, g, h, a, k[7], w7);
            let w8 = sha512_schedule!(w, 8);
            sha512_round!(a, b, c, d, e, f, g, h, k[8], w8);
            let w9 = sha512_schedule!(w, 9);
            sha512_round!(h, a, b, c, d, e, f, g, k[9], w9);
            let w10 = sha512_schedule!(w, 10);
            sha512_round!(g, h, a, b, c, d, e, f, k[10], w10);
            let w11 = sha512_schedule!(w, 11);
            sha512_round!(f, g, h, a, b, c, d, e, k[11], w11);
            let w12 = sha512_schedule!(w, 12);
            sha512_round!(e, f, g, h, a, b, c, d, k[12], w12);
            let w13 = sha512_schedule!(w, 13);
            sha512_round!(d, e, f, g, h, a, b, c, k[13], w13);
            let w14 = sha512_schedule!(w, 14);
            sha512_round!(c, d, e, f, g, h, a, b, k[14], w14);
            let w15 = sha512_schedule!(w, 15);
            sha512_round!(b, c, d, e, f, g, h, a, k[15], w15);
            base += 16;
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{K256, K512};
    use std::arch::x86_64::*;

    #[repr(C, align(64))]
    struct Aligned64<T>(T);

    static K256_ALIGNED: Aligned64<[u32; 64]> = Aligned64(K256);
    static K512_ALIGNED: Aligned64<[u64; 80]> = Aligned64(K512);

    // CRC-32 folding constants for the reflected IEEE 802.3 polynomial
    // P(x) = 0x1_04c1_1db7. For folding a 128-bit lane forward by D bits,
    // lane.lo64 uses rk(D + 32) and lane.hi64 uses rk(D - 32), where
    // rk(e) = bitrev_33(x^e mod P).
    pub(super) const K_2048_LO: i64 = 0x1_1542_778a; // rk(2080), 256-byte (16-lane) fold
    pub(super) const K_2048_HI: i64 = 0x1_322d_1430; // rk(2016)
    pub(super) const K_1024_LO: i64 = 0x1_e88e_f372; // rk(1056), 128-byte (8-lane) fold
    pub(super) const K_1024_HI: i64 = 0x1_4a7f_e880; // rk(992)
    pub(super) const K_512_LO: i64 = 0x1_5444_2bd4; // rk(544), 64-byte (4-lane) fold
    pub(super) const K_512_HI: i64 = 0x1_c6e4_1596; // rk(480)
    pub(super) const K_384_LO: i64 = 0x0_3db1_ecdc; // rk(416), 48-byte (3-lane) fold
    pub(super) const K_384_HI: i64 = 0x1_7435_9406; // rk(352)
    pub(super) const K_256_LO: i64 = 0x0_f1da_05aa; // rk(288), 32-byte (2-lane) fold
    pub(super) const K_256_HI: i64 = 0x1_5a54_6366; // rk(224)
    pub(super) const K_128_LO: i64 = 0x1_7519_97d0; // rk(160), 16-byte (1-lane) fold
    pub(super) const K_128_HI: i64 = 0x0_ccaa_009e; // rk(96)
    pub(super) const K_64: i64 = 0x1_63cd_6124; // rk(64), 64-bit reduction step
    pub(super) const P_X: i64 = 0x1_db71_0641;
    pub(super) const U_PRIME: i64 = 0x1_f701_1641;

    /// Fold `data` (a multiple of 16 bytes, at least 64) into `crc` using
    /// SSE4.1 + PCLMULQDQ (4-stream 128-bit XMM, 64 B/iter). The caller has
    /// checked for pclmulqdq and sse4.1.
    pub(super) fn crc32_fold(crc: u32, data: &[u8]) -> u32 {
        // SAFETY: the caller checked the CPU features.
        unsafe { crc32_fold_impl(crc, data) }
    }

    /// Fold `data` (a multiple of 16 bytes, at least 64) into `crc` using
    /// AVX2 + VPCLMULQDQ (8-stream 256-bit YMM, 128 B/iter). The caller has
    /// checked for avx2, vpclmulqdq, and pclmulqdq.
    pub(super) fn crc32_fold_avx2(crc: u32, data: &[u8]) -> u32 {
        // SAFETY: the caller checked the CPU features.
        unsafe { crc32_fold_avx2_impl(crc, data) }
    }

    /// Fold `data` (a multiple of 16 bytes, at least 64) into `crc` using
    /// AVX-512F + VPCLMULQDQ (16-stream 512-bit ZMM, 256 B/iter). The caller
    /// has checked for avx512f, vpclmulqdq, and pclmulqdq.
    pub(super) fn crc32_fold_avx512(crc: u32, data: &[u8]) -> u32 {
        // SAFETY: the caller checked the CPU features.
        unsafe { crc32_fold_avx512_impl(crc, data) }
    }

    /// Fold 128-bit lane `a` into `b` using carry-less multiply keys.
    ///
    /// # Safety
    /// Caller must execute with `pclmulqdq` and `sse2` enabled.
    #[inline(always)]
    unsafe fn fold(a: __m128i, b: __m128i, keys: __m128i) -> __m128i {
        // SAFETY: caller guarantees `pclmulqdq` and `sse2`.
        unsafe {
            let lo = _mm_clmulepi64_si128(a, keys, 0x00);
            let hi = _mm_clmulepi64_si128(a, keys, 0x11);
            _mm_xor_si128(_mm_xor_si128(b, lo), hi)
        }
    }

    /// Fold two 128-bit lanes in `a` into `b` using 256-bit `vpclmulqdq`.
    ///
    /// # Safety
    /// Caller must execute with `avx2` and `vpclmulqdq` enabled.
    #[inline(always)]
    unsafe fn fold_256(a: __m256i, b: __m256i, keys: __m256i) -> __m256i {
        // SAFETY: caller guarantees `avx2` and `vpclmulqdq`.
        unsafe {
            let lo = _mm256_clmulepi64_epi128(a, keys, 0x00);
            let hi = _mm256_clmulepi64_epi128(a, keys, 0x11);
            _mm256_xor_si256(_mm256_xor_si256(b, lo), hi)
        }
    }

    /// Fold four 128-bit lanes in `a` into `b` using 512-bit `vpclmulqdq` and `vpternlogq`.
    ///
    /// # Safety
    /// Caller must execute with `avx512f` and `vpclmulqdq` enabled.
    #[inline(always)]
    unsafe fn fold_512(a: __m512i, b: __m512i, keys: __m512i) -> __m512i {
        // SAFETY: caller guarantees `avx512f` and `vpclmulqdq`.
        unsafe {
            let lo = _mm512_clmulepi64_epi128(a, keys, 0x00);
            let hi = _mm512_clmulepi64_epi128(a, keys, 0x11);
            // 0x96 = ternary XOR (b ^ lo ^ hi) in one vpternlogq instruction.
            _mm512_ternarylogic_epi64(b, lo, hi, 0x96)
        }
    }

    /// Reduce a 128-bit CRC-32 accumulator to 32 bits via Barrett reduction.
    ///
    /// # Safety
    /// Caller must execute with `pclmulqdq`, `sse2`, and `sse4.1` enabled.
    #[inline(always)]
    unsafe fn barrett_reduce_128(x: __m128i, k128: __m128i) -> u32 {
        // SAFETY: caller guarantees `pclmulqdq`, `sse2`, and `sse4.1`.
        unsafe {
            // 128 bits down to 64, then 32 with a Barrett reduction
            let low32 = _mm_set_epi32(0, 0, 0, -1);
            let x = _mm_xor_si128(_mm_clmulepi64_si128(x, k128, 0x10), _mm_srli_si128(x, 8));
            let x = _mm_xor_si128(
                _mm_clmulepi64_si128(_mm_and_si128(x, low32), _mm_set_epi64x(0, K_64), 0x00),
                _mm_srli_si128(x, 4),
            );
            let pu = _mm_set_epi64x(U_PRIME, P_X);
            let t1 = _mm_clmulepi64_si128(_mm_and_si128(x, low32), pu, 0x10);
            let t2 = _mm_clmulepi64_si128(_mm_and_si128(t1, low32), pu, 0x00);
            _mm_extract_epi32(_mm_xor_si128(x, t2), 1) as u32
        }
    }

    #[target_feature(enable = "pclmulqdq,sse2,sse4.1")]
    fn crc32_fold_impl(crc: u32, data: &[u8]) -> u32 {
        let blocks = data.len() / 16;
        if blocks < 4 {
            return crc;
        }
        let mut ptr = data.as_ptr();

        // Four lanes of 128 bits, each folded forward by 512 bits per step.
        // SAFETY: `blocks >= 4` guarantees at least 64 readable bytes from `ptr`.
        let (mut x3, mut x2, mut x1, mut x0) = unsafe {
            let v3 = _mm_xor_si128(
                _mm_loadu_si128(ptr as *const __m128i),
                _mm_cvtsi32_si128(crc as i32),
            );
            let v2 = _mm_loadu_si128(ptr.add(16) as *const __m128i);
            let v1 = _mm_loadu_si128(ptr.add(32) as *const __m128i);
            let v0 = _mm_loadu_si128(ptr.add(48) as *const __m128i);
            ptr = ptr.add(64);
            (v3, v2, v1, v0)
        };

        let k512 = _mm_set_epi64x(K_512_HI, K_512_LO);
        let mut left = blocks - 4;
        while left >= 4 {
            // SAFETY: `left >= 4` guarantees at least 64 readable bytes from `ptr`.
            unsafe {
                x3 = fold(x3, _mm_loadu_si128(ptr as *const __m128i), k512);
                x2 = fold(x2, _mm_loadu_si128(ptr.add(16) as *const __m128i), k512);
                x1 = fold(x1, _mm_loadu_si128(ptr.add(32) as *const __m128i), k512);
                x0 = fold(x0, _mm_loadu_si128(ptr.add(48) as *const __m128i), k512);
                ptr = ptr.add(64);
            }
            left -= 4;
        }

        // Fold the four lanes into one, then any leftover 16-byte blocks (at most 3).
        let k128 = _mm_set_epi64x(K_128_HI, K_128_LO);
        let mut rem = left & 3;
        // SAFETY: `pclmulqdq,sse2,sse4.1` are enabled on this function.
        unsafe {
            let mut x = fold(x3, x2, k128);
            x = fold(x, x1, k128);
            x = fold(x, x0, k128);
            while rem > 0 {
                let next = _mm_loadu_si128(ptr as *const __m128i);
                ptr = ptr.add(16);
                x = fold(x, next, k128);
                rem -= 1;
            }
            barrett_reduce_128(x, k128)
        }
    }

    #[target_feature(enable = "avx2,vpclmulqdq,pclmulqdq,sse4.1")]
    fn crc32_fold_avx2_impl(crc: u32, data: &[u8]) -> u32 {
        let blocks = data.len() / 16;
        if blocks < 8 {
            return crc32_fold_impl(crc, data);
        }
        let mut ptr = data.as_ptr();

        // Eight 128-bit lanes across four YMM registers, folded by 1024 bits (128 B) per step.
        // SAFETY: `blocks >= 8` guarantees at least 128 readable bytes from `ptr`.
        let (mut y0, mut y1, mut y2, mut y3) = unsafe {
            let crc_v = _mm256_set_epi32(0, 0, 0, 0, 0, 0, 0, crc as i32);
            let v0 = _mm256_xor_si256(_mm256_loadu_si256(ptr as *const __m256i), crc_v);
            let v1 = _mm256_loadu_si256(ptr.add(32) as *const __m256i);
            let v2 = _mm256_loadu_si256(ptr.add(64) as *const __m256i);
            let v3 = _mm256_loadu_si256(ptr.add(96) as *const __m256i);
            ptr = ptr.add(128);
            (v0, v1, v2, v3)
        };

        let k1024 = _mm256_set_epi64x(K_1024_HI, K_1024_LO, K_1024_HI, K_1024_LO);
        let mut left = blocks - 8;
        while left >= 8 {
            // SAFETY: `left >= 8` guarantees at least 128 readable bytes from `ptr`.
            unsafe {
                y0 = fold_256(y0, _mm256_loadu_si256(ptr as *const __m256i), k1024);
                y1 = fold_256(y1, _mm256_loadu_si256(ptr.add(32) as *const __m256i), k1024);
                y2 = fold_256(y2, _mm256_loadu_si256(ptr.add(64) as *const __m256i), k1024);
                y3 = fold_256(y3, _mm256_loadu_si256(ptr.add(96) as *const __m256i), k1024);
                ptr = ptr.add(128);
            }
            left -= 8;
        }

        // Parallel reduction: 4 YMM -> 2 YMM (512-bit fold) -> 1 YMM (256-bit fold).
        let k512 = _mm256_set_epi64x(K_512_HI, K_512_LO, K_512_HI, K_512_LO);
        let k256 = _mm256_set_epi64x(K_256_HI, K_256_LO, K_256_HI, K_256_LO);
        let k128 = _mm_set_epi64x(K_128_HI, K_128_LO);
        let mut rem = left & 7;
        // SAFETY: `avx2,vpclmulqdq,pclmulqdq,sse4.1` are enabled on this function,
        // and `rem` (0..=7) tracks remaining readable 16-byte blocks from `ptr`.
        unsafe {
            let y2 = fold_256(y0, y2, k512);
            let y3 = fold_256(y1, y3, k512);
            let mut y = fold_256(y2, y3, k256);

            while rem >= 2 {
                y = fold_256(y, _mm256_loadu_si256(ptr as *const __m256i), k256);
                ptr = ptr.add(32);
                rem -= 2;
            }

            // Fold 1 YMM (2 lanes) -> 1 XMM, then optional trailing 16-byte block.
            let mut x = fold(_mm256_castsi256_si128(y), _mm256_extracti128_si256(y, 1), k128);
            if rem > 0 {
                let next = _mm_loadu_si128(ptr as *const __m128i);
                x = fold(x, next, k128);
            }

            barrett_reduce_128(x, k128)
        }
    }

    #[target_feature(enable = "avx512f,vpclmulqdq,pclmulqdq,sse4.1")]
    fn crc32_fold_avx512_impl(crc: u32, data: &[u8]) -> u32 {
        let blocks = data.len() / 16;
        if blocks < 16 {
            return crc32_fold_avx2_impl(crc, data);
        }
        let mut ptr = data.as_ptr();

        // Sixteen 128-bit lanes across four ZMM registers, folded by 2048 bits (256 B) per step.
        // SAFETY: `blocks >= 16` guarantees at least 256 readable bytes from `ptr`.
        let (mut z0, mut z1, mut z2, mut z3) = unsafe {
            let crc_v = _mm512_set_epi32(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, crc as i32);
            let v0 = _mm512_xor_si512(_mm512_loadu_si512(ptr as *const __m512i), crc_v);
            let v1 = _mm512_loadu_si512(ptr.add(64) as *const __m512i);
            let v2 = _mm512_loadu_si512(ptr.add(128) as *const __m512i);
            let v3 = _mm512_loadu_si512(ptr.add(192) as *const __m512i);
            ptr = ptr.add(256);
            (v0, v1, v2, v3)
        };

        let k2048 = _mm512_set_epi64(
            K_2048_HI, K_2048_LO, K_2048_HI, K_2048_LO, K_2048_HI, K_2048_LO, K_2048_HI, K_2048_LO,
        );
        let mut left = blocks - 16;
        while left >= 16 {
            // SAFETY: `left >= 16` guarantees at least 256 readable bytes from `ptr`.
            unsafe {
                z0 = fold_512(z0, _mm512_loadu_si512(ptr as *const __m512i), k2048);
                z1 = fold_512(z1, _mm512_loadu_si512(ptr.add(64) as *const __m512i), k2048);
                z2 = fold_512(z2, _mm512_loadu_si512(ptr.add(128) as *const __m512i), k2048);
                z3 = fold_512(z3, _mm512_loadu_si512(ptr.add(192) as *const __m512i), k2048);
                ptr = ptr.add(256);
            }
            left -= 16;
        }

        // Parallel reduction: 4 ZMM -> 2 ZMM (1024-bit fold) -> 1 ZMM (512-bit fold).
        let k1024 = _mm512_set_epi64(
            K_1024_HI, K_1024_LO, K_1024_HI, K_1024_LO, K_1024_HI, K_1024_LO, K_1024_HI, K_1024_LO,
        );
        let k512 = _mm512_set_epi64(
            K_512_HI, K_512_LO, K_512_HI, K_512_LO, K_512_HI, K_512_LO, K_512_HI, K_512_LO,
        );
        let k_reduce = _mm512_set_epi64(
            0, 0, K_128_HI, K_128_LO, K_256_HI, K_256_LO, K_384_HI, K_384_LO,
        );
        let k128 = _mm_set_epi64x(K_128_HI, K_128_LO);
        let mut rem = left & 15;
        // SAFETY: `avx512f,vpclmulqdq,pclmulqdq,sse4.1` are enabled on this function,
        // and `rem` (0..=15) tracks remaining readable 16-byte blocks from `ptr`.
        unsafe {
            let z2 = fold_512(z0, z2, k1024);
            let z3 = fold_512(z1, z3, k1024);
            let mut z = fold_512(z2, z3, k512);

            while rem >= 4 {
                z = fold_512(z, _mm512_loadu_si512(ptr as *const __m512i), k512);
                ptr = ptr.add(64);
                rem -= 4;
            }

            // Fold all four 128-bit lanes of `z` into lane 3 in one ZMM pass:
            // lane 0 by 384 bits, lane 1 by 256 bits, lane 2 by 128 bits, lane 3 untouched.
            let lo = _mm512_clmulepi64_epi128(z, k_reduce, 0x00);
            let hi = _mm512_clmulepi64_epi128(z, k_reduce, 0x11);
            let folded = _mm512_xor_si512(lo, hi);
            let f256 = _mm256_xor_si256(
                _mm512_castsi512_si256(folded),
                _mm512_extracti64x4_epi64(folded, 1),
            );
            let x3 = _mm512_extracti32x4_epi32(z, 3);
            let mut x = _mm_xor_si128(
                _mm_xor_si128(_mm256_castsi256_si128(f256), _mm256_extracti128_si256(f256, 1)),
                x3,
            );

            let mut tail = rem & 3;
            while tail > 0 {
                let next = _mm_loadu_si128(ptr as *const __m128i);
                ptr = ptr.add(16);
                x = fold(x, next, k128);
                tail -= 1;
            }

            barrett_reduce_128(x, k128)
        }
    }

    /// Compress the 64-byte blocks of `data` into `state`. The caller has
    /// checked for sha and sse4.1.
    pub(super) fn sha256_blocks(state: &mut [u32; 8], data: &[u8]) {
        // SAFETY: the caller checked the CPU features.
        unsafe { sha256_blocks_impl(state, data) }
    }

    #[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
    fn sha256_blocks_impl(state: &mut [u32; 8], data: &[u8]) {
        if data.len() < 64 {
            return;
        }
        // big-endian words: reverse the bytes of each 32-bit lane
        let swap = _mm_set_epi64x(0x0c0d_0e0f_0809_0a0b, 0x0405_0607_0001_0203);
        // SAFETY: `state` has 8 `u32` elements (two 16-byte unaligned loads).
        let (dcba, hgfe) = unsafe {
            (
                _mm_loadu_si128(state.as_ptr() as *const __m128i),
                _mm_loadu_si128(state.as_ptr().add(4) as *const __m128i),
            )
        };

        // sha256rnds2 wants the state as (a, b, e, f) and (c, d, g, h)
        let cdab = _mm_shuffle_epi32(dcba, 0xb1);
        let efgh = _mm_shuffle_epi32(hgfe, 0x1b);
        let mut abef = _mm_alignr_epi8(cdab, efgh, 8);
        let mut cdgh = _mm_blend_epi16(efgh, cdab, 0xf0);

        macro_rules! load_k {
            ($g:expr) => {{
                // SAFETY: `K256_ALIGNED.0` is 64-byte aligned with 64 `u32` elements
                // and `$g * 4 + 4 <= 64`.
                unsafe { _mm_load_si128(K256_ALIGNED.0.as_ptr().add($g * 4) as *const __m128i) }
            }};
        }
        // Rounds 4g..4g+3 using `wa`, pipelining `msg1` for `wd` ahead of `sha256rnds2`
        // and finishing `msg2` for `wb` before the next group needs it.
        macro_rules! group_full {
            ($g:expr, $wa:ident, $wb:ident, $wd:ident) => {{
                let wk = _mm_add_epi32($wa, load_k!($g));
                let t = _mm_alignr_epi8($wa, $wd, 4);
                $wd = _mm_sha256msg1_epu32($wd, $wa);
                cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk);
                $wb = _mm_add_epi32($wb, t);
                $wb = _mm_sha256msg2_epu32($wb, $wa);
                abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk, 0x0e));
            }};
        }
        macro_rules! group_msg2 {
            ($g:expr, $wa:ident, $wb:ident, $wd:ident) => {{
                let wk = _mm_add_epi32($wa, load_k!($g));
                let t = _mm_alignr_epi8($wa, $wd, 4);
                cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk);
                $wb = _mm_add_epi32($wb, t);
                $wb = _mm_sha256msg2_epu32($wb, $wa);
                abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk, 0x0e));
            }};
        }

        let mut ptr = data.as_ptr();
        let mut blocks = data.len() / 64;
        while blocks > 0 {
            let (abef_in, cdgh_in) = (abef, cdgh);
            // SAFETY: `blocks > 0` guarantees at least 64 readable bytes from `ptr`.
            let (mut w0, mut w1, mut w2, mut w3) = unsafe {
                let at = ptr as *const __m128i;
                ptr = ptr.add(64);
                (
                    _mm_shuffle_epi8(_mm_loadu_si128(at), swap),
                    _mm_shuffle_epi8(_mm_loadu_si128(at.add(1)), swap),
                    _mm_shuffle_epi8(_mm_loadu_si128(at.add(2)), swap),
                    _mm_shuffle_epi8(_mm_loadu_si128(at.add(3)), swap),
                )
            };

            // Group 0 (rounds 0..3), pipeline msg1 for W[16..19] ahead of second sha256rnds2.
            let wk0 = _mm_add_epi32(w0, load_k!(0));
            w0 = _mm_sha256msg1_epu32(w0, w1);
            cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk0);
            abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk0, 0x0e));

            // Group 1 (rounds 4..7), pipeline msg1 for W[20..23].
            let wk1 = _mm_add_epi32(w1, load_k!(1));
            w1 = _mm_sha256msg1_epu32(w1, w2);
            cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk1);
            abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk1, 0x0e));

            // Group 2 (rounds 8..11); w2 stays unmodified for group 3's palignr(w3, w2, 4).
            let wk2 = _mm_add_epi32(w2, load_k!(2));
            cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk2);
            abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk2, 0x0e));

            // Groups 3..12 (rounds 12..51): full msg1 + msg2 pipelined schedule in registers.
            group_full!(3, w3, w0, w2);
            group_full!(4, w0, w1, w3);
            group_full!(5, w1, w2, w0);
            group_full!(6, w2, w3, w1);
            group_full!(7, w3, w0, w2);
            group_full!(8, w0, w1, w3);
            group_full!(9, w1, w2, w0);
            group_full!(10, w2, w3, w1);
            group_full!(11, w3, w0, w2);
            group_full!(12, w0, w1, w3);

            // Groups 13..14 (rounds 52..59): final msg2 completions, no more msg1 needed.
            group_msg2!(13, w1, w2, w0);
            group_msg2!(14, w2, w3, w1);

            // Group 15 (rounds 60..63).
            let wk15 = _mm_add_epi32(w3, load_k!(15));
            cdgh = _mm_sha256rnds2_epu32(cdgh, abef, wk15);
            abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(wk15, 0x0e));

            abef = _mm_add_epi32(abef, abef_in);
            cdgh = _mm_add_epi32(cdgh, cdgh_in);
            blocks -= 1;
        }

        let feba = _mm_shuffle_epi32(abef, 0x1b);
        let dchg = _mm_shuffle_epi32(cdgh, 0xb1);
        let dcba = _mm_blend_epi16(feba, dchg, 0xf0);
        let hgef = _mm_alignr_epi8(dchg, feba, 8);
        // SAFETY: `state` has 8 `u32` elements (two 16-byte unaligned stores).
        unsafe {
            _mm_storeu_si128(state.as_mut_ptr() as *mut __m128i, dcba);
            _mm_storeu_si128(state.as_mut_ptr().add(4) as *mut __m128i, hgef);
        }
    }

    /// Compress the 128-byte blocks of `data` into `state` (SHA-512 / SHA-384)
    /// using 2-block-at-a-time AVX2 message schedule and BMI2 scalar rounds,
    /// with a 1-block BMI2 tail for odd block counts. The caller has checked
    /// for avx2 and bmi2.
    pub(super) fn sha512_blocks_avx2_bmi2(state: &mut [u64; 8], data: &[u8]) {
        // SAFETY: the caller checked the CPU features.
        unsafe { sha512_blocks_avx2_bmi2_impl(state, data) }
    }

    #[repr(C, align(32))]
    struct AlignedWk2([u64; 160]);

    #[repr(C, align(16))]
    struct AlignedWk1([u64; 80]);

    /// One 2-block AVX2 SHA-512 message schedule step.
    ///
    /// # Safety
    /// Caller must execute with `avx2` enabled.
    #[inline(always)]
    unsafe fn sha512_msg_step_avx2(
        v0: __m256i,
        v1: __m256i,
        v4: __m256i,
        v5: __m256i,
        v7: __m256i,
    ) -> __m256i {
        // SAFETY: caller guarantees `avx2`.
        unsafe {
            // In each 128-bit lane: v0=[W[t-16], W[t-15]], v1=[W[t-14], W[t-13]],
            // v4=[W[t-8], W[t-7]], v5=[W[t-6], W[t-5]], v7=[W[t-2], W[t-1]].
            let w15 = _mm256_alignr_epi8(v1, v0, 8);
            let w7 = _mm256_alignr_epi8(v5, v4, 8);

            // sigma0(w15) = rotr(w15, 1) ^ rotr(w15, 8) ^ (w15 >> 7)
            let s0_r7 = _mm256_srli_epi64(w15, 7);
            let s0_r1_r8 = _mm256_srli_epi64(_mm256_xor_si256(w15, s0_r7), 1);
            let s0_l = _mm256_xor_si256(_mm256_slli_epi64(w15, 63), _mm256_slli_epi64(w15, 56));
            let s0 = _mm256_xor_si256(_mm256_xor_si256(s0_r7, s0_r1_r8), s0_l);
            // Pre-add terms independent of the loop-carried `v7` first so `s1` only
            // crosses one `vpaddq` on the critical path.
            let base = _mm256_add_epi64(_mm256_add_epi64(v0, w7), s0);

            // sigma1(v7) = rotr(v7, 19) ^ rotr(v7, 61) ^ (v7 >> 6)
            let s1_a = _mm256_xor_si256(_mm256_srli_epi64(v7, 19), _mm256_srli_epi64(v7, 61));
            let s1_b = _mm256_xor_si256(_mm256_slli_epi64(v7, 45), _mm256_slli_epi64(v7, 3));
            let s1 = _mm256_xor_si256(_mm256_xor_si256(s1_a, s1_b), _mm256_srli_epi64(v7, 6));

            _mm256_add_epi64(base, s1)
        }
    }

    /// One 1-block 128-bit AVX2 SHA-512 message schedule step.
    ///
    /// # Safety
    /// Caller must execute with `avx2` enabled.
    #[inline(always)]
    unsafe fn sha512_msg_step_xmm(
        v0: __m128i,
        v1: __m128i,
        v4: __m128i,
        v5: __m128i,
        v7: __m128i,
    ) -> __m128i {
        // SAFETY: caller guarantees `avx2`.
        unsafe {
            let w15 = _mm_alignr_epi8(v1, v0, 8);
            let w7 = _mm_alignr_epi8(v5, v4, 8);

            let s0_r7 = _mm_srli_epi64(w15, 7);
            let s0_r1_r8 = _mm_srli_epi64(_mm_xor_si128(w15, s0_r7), 1);
            let s0_l = _mm_xor_si128(_mm_slli_epi64(w15, 63), _mm_slli_epi64(w15, 56));
            let s0 = _mm_xor_si128(_mm_xor_si128(s0_r7, s0_r1_r8), s0_l);
            let base = _mm_add_epi64(_mm_add_epi64(v0, w7), s0);

            let s1_a = _mm_xor_si128(_mm_srli_epi64(v7, 19), _mm_srli_epi64(v7, 61));
            let s1_b = _mm_xor_si128(_mm_slli_epi64(v7, 45), _mm_slli_epi64(v7, 3));
            let s1 = _mm_xor_si128(_mm_xor_si128(s1_a, s1_b), _mm_srli_epi64(v7, 6));

            _mm_add_epi64(base, s1)
        }
    }

    // Carry `bc = b ^ c` across consecutive rounds so Maj(a, b, c) = ((a ^ b) & (b ^ c)) ^ b
    // uses only 3 instructions (xor, and, xor) instead of 6.
    macro_rules! sha512_round_bmi2 {
        ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $g:ident, $h:ident, $bc:ident, $wk:expr) => {{
            let h_wk = $h.wrapping_add($wk);
            let ch = $g ^ ($e & ($f ^ $g));
            let s1 = ($e.rotate_right(14) ^ $e.rotate_right(18)) ^ $e.rotate_right(41);
            let t1 = h_wk.wrapping_add(ch).wrapping_add(s1);
            $d = $d.wrapping_add(t1);
            let ab = $a ^ $b;
            let maj = (ab & $bc) ^ $b;
            $bc = ab;
            let s0 = ($a.rotate_right(28) ^ $a.rotate_right(34)) ^ $a.rotate_right(39);
            $h = t1.wrapping_add(s0.wrapping_add(maj));
        }};
    }

    #[target_feature(enable = "avx2,bmi2")]
    fn sha512_blocks_avx2_bmi2_impl(state: &mut [u64; 8], data: &[u8]) {
        let mut remaining = data.len() / 128;
        if remaining == 0 {
            return;
        }
        let mut ptr = data.as_ptr();
        let bswap64 = _mm256_set_epi8(
            8, 9, 10, 11, 12, 13, 14, 15, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0,
            1, 2, 3, 4, 5, 6, 7,
        );
        // Uninitialized 32-byte-aligned scratch for 40 YMM vectors (160 u64s):
        // every slot 0..40 is written before any read.
        let mut wk = std::mem::MaybeUninit::<AlignedWk2>::uninit();
        let wk_base = wk.as_mut_ptr() as *mut u64;

        // Process pairs of 128-byte blocks: low 128-bit lane holds block 0,
        // high 128-bit lane holds block 1.
        while remaining >= 2 {
            let b0 = ptr;
            // SAFETY: `remaining >= 2` guarantees at least 256 readable bytes from `ptr`.
            let b1 = unsafe { ptr.add(128) };
            // SAFETY: advancing `ptr` by 256 stays within `data`.
            ptr = unsafe { ptr.add(256) };
            remaining -= 2;

            macro_rules! load_pair {
                ($off:expr) => {{
                    // SAFETY: `$off + 16 <= 128`, both `b0` and `b1` have 128 readable bytes.
                    unsafe {
                        let lo = _mm_loadu_si128(b0.add($off) as *const __m128i);
                        let hi = _mm_loadu_si128(b1.add($off) as *const __m128i);
                        _mm256_shuffle_epi8(_mm256_set_m128i(hi, lo), bswap64)
                    }
                }};
            }

            let mut v0 = load_pair!(0);
            let mut v1 = load_pair!(16);
            let mut v2 = load_pair!(32);
            let mut v3 = load_pair!(48);
            let mut v4 = load_pair!(64);
            let mut v5 = load_pair!(80);
            let mut v6 = load_pair!(96);
            let mut v7 = load_pair!(112);

            // Store W[0..16] + K512[0..16] for both blocks.
            // SAFETY: `K512_ALIGNED` has 80 `u64`s (64-byte aligned) and `wk_base` has 160 `u64`s (32-byte aligned).
            unsafe {
                let k0 = K512_ALIGNED.0.as_ptr();
                macro_rules! store_init {
                    ($i:expr, $v:expr) => {{
                        let kv = _mm256_broadcastsi128_si256(
                            _mm_load_si128(k0.add($i * 2) as *const __m128i),
                        );
                        _mm256_store_si256(
                            wk_base.add($i * 4) as *mut __m256i,
                            _mm256_add_epi64($v, kv),
                        );
                    }};
                }
                store_init!(0, v0);
                store_init!(1, v1);
                store_init!(2, v2);
                store_init!(3, v3);
                store_init!(4, v4);
                store_init!(5, v5);
                store_init!(6, v6);
                store_init!(7, v7);
            }

            // Compact 4-iteration loop (16 rounds/iter): interleaves AVX2 schedule for
            // rounds 16..80 of both blocks with BMI2 scalar rounds 0..64 of block 0,
            // using a single loop index `idx` (0, 16, 32, 48) for both `K512` and `wk`.
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
            let mut bc = b ^ c;
            // SAFETY: `K512_ALIGNED` has 80 elements; offset 16 is in bounds.
            let k_base = unsafe { K512_ALIGNED.0.as_ptr().add(16) };
            let mut idx = 0usize;
            while idx < 64 {
                macro_rules! sched_and_2rounds {
                    ($j:expr, $dst:ident, $n1:ident, $n4:ident, $n5:ident, $n7:ident,
                     $a0:ident, $b0:ident, $c0:ident, $d0:ident, $e0:ident, $f0:ident, $g0:ident, $h0:ident) => {{
                        // SAFETY: `idx` is in {0, 16, 32, 48} and `$j < 8`, so
                        // `idx + $j*2 + 2 <= 64` (within `k_base[0..64]`) and
                        // `idx*2 + ($j + 8)*4 + 4 <= 160` (within `wk_base[0..160]`).
                        let (w0, w1) = unsafe {
                            $dst = sha512_msg_step_avx2($dst, $n1, $n4, $n5, $n7);
                            let kv = _mm256_broadcastsi128_si256(
                                _mm_load_si128(k_base.add(idx + $j * 2) as *const __m128i),
                            );
                            _mm256_store_si256(
                                wk_base.add(idx * 2 + ($j + 8) * 4) as *mut __m256i,
                                _mm256_add_epi64($dst, kv),
                            );
                            (
                                *wk_base.add(idx * 2 + $j * 4),
                                *wk_base.add(idx * 2 + $j * 4 + 1),
                            )
                        };
                        sha512_round_bmi2!($a0, $b0, $c0, $d0, $e0, $f0, $g0, $h0, bc, w0);
                        sha512_round_bmi2!($h0, $a0, $b0, $c0, $d0, $e0, $f0, $g0, bc, w1);
                    }};
                }

                sched_and_2rounds!(0, v0, v1, v4, v5, v7, a, b, c, d, e, f, g, h);
                sched_and_2rounds!(1, v1, v2, v5, v6, v0, g, h, a, b, c, d, e, f);
                sched_and_2rounds!(2, v2, v3, v6, v7, v1, e, f, g, h, a, b, c, d);
                sched_and_2rounds!(3, v3, v4, v7, v0, v2, c, d, e, f, g, h, a, b);
                sched_and_2rounds!(4, v4, v5, v0, v1, v3, a, b, c, d, e, f, g, h);
                sched_and_2rounds!(5, v5, v6, v1, v2, v4, g, h, a, b, c, d, e, f);
                sched_and_2rounds!(6, v6, v7, v2, v3, v5, e, f, g, h, a, b, c, d);
                sched_and_2rounds!(7, v7, v0, v3, v4, v6, c, d, e, f, g, h, a, b);

                idx += 16;
            }

            macro_rules! rounds_16_ptr {
                ($base_ptr:expr, $lo:expr, $hi:expr) => {{
                    // SAFETY: caller guarantees `$base_ptr` has 32 initialized `u64`s.
                    unsafe {
                        sha512_round_bmi2!(a, b, c, d, e, f, g, h, bc, *$base_ptr.add($lo));
                        sha512_round_bmi2!(h, a, b, c, d, e, f, g, bc, *$base_ptr.add($hi));
                        sha512_round_bmi2!(g, h, a, b, c, d, e, f, bc, *$base_ptr.add(4 + $lo));
                        sha512_round_bmi2!(f, g, h, a, b, c, d, e, bc, *$base_ptr.add(4 + $hi));
                        sha512_round_bmi2!(e, f, g, h, a, b, c, d, bc, *$base_ptr.add(8 + $lo));
                        sha512_round_bmi2!(d, e, f, g, h, a, b, c, bc, *$base_ptr.add(8 + $hi));
                        sha512_round_bmi2!(c, d, e, f, g, h, a, b, bc, *$base_ptr.add(12 + $lo));
                        sha512_round_bmi2!(b, c, d, e, f, g, h, a, bc, *$base_ptr.add(12 + $hi));
                        sha512_round_bmi2!(a, b, c, d, e, f, g, h, bc, *$base_ptr.add(16 + $lo));
                        sha512_round_bmi2!(h, a, b, c, d, e, f, g, bc, *$base_ptr.add(16 + $hi));
                        sha512_round_bmi2!(g, h, a, b, c, d, e, f, bc, *$base_ptr.add(20 + $lo));
                        sha512_round_bmi2!(f, g, h, a, b, c, d, e, bc, *$base_ptr.add(20 + $hi));
                        sha512_round_bmi2!(e, f, g, h, a, b, c, d, bc, *$base_ptr.add(24 + $lo));
                        sha512_round_bmi2!(d, e, f, g, h, a, b, c, bc, *$base_ptr.add(24 + $hi));
                        sha512_round_bmi2!(c, d, e, f, g, h, a, b, bc, *$base_ptr.add(28 + $lo));
                        sha512_round_bmi2!(b, c, d, e, f, g, h, a, bc, *$base_ptr.add(28 + $hi));
                    }
                }};
            }

            // Block 0 rounds 64..80 from `wk_base[128..160]` (lanes 0 and 1).
            // SAFETY: `wk_base` has 160 initialized `u64`s.
            let wk_mid = unsafe { wk_base.add(128) };
            rounds_16_ptr!(wk_mid, 0, 1);
            let _ = bc;

            state[0] = state[0].wrapping_add(a);
            state[1] = state[1].wrapping_add(b);
            state[2] = state[2].wrapping_add(c);
            state[3] = state[3].wrapping_add(d);
            state[4] = state[4].wrapping_add(e);
            state[5] = state[5].wrapping_add(f);
            state[6] = state[6].wrapping_add(g);
            state[7] = state[7].wrapping_add(h);

            // Block 1 rounds 0..80 from the precomputed high 128-bit lanes (lanes 2 and 3).
            [a, b, c, d, e, f, g, h] = *state;
            bc = b ^ c;
            let mut wk1_cur = wk_base;
            // SAFETY: `wk_base` has 160 elements (`5 * 32`).
            let wk1_end = unsafe { wk_base.add(160) };
            while wk1_cur < wk1_end {
                rounds_16_ptr!(wk1_cur, 2, 3);
                // SAFETY: advancing by 32 stays within `wk_base..=wk1_end`.
                wk1_cur = unsafe { wk1_cur.add(32) };
            }

            state[0] = state[0].wrapping_add(a);
            state[1] = state[1].wrapping_add(b);
            state[2] = state[2].wrapping_add(c);
            state[3] = state[3].wrapping_add(d);
            state[4] = state[4].wrapping_add(e);
            state[5] = state[5].wrapping_add(f);
            state[6] = state[6].wrapping_add(g);
            state[7] = state[7].wrapping_add(h);
        }

        // 1-block BMI2 tail for odd block counts (kept out-of-line to keep the 2-block loop compact).
        if remaining == 1 {
            // SAFETY: `remaining == 1` guarantees 128 readable bytes from `ptr`.
            unsafe { sha512_block_bmi2_tail(state, ptr) };
        }
    }

    #[inline(never)]
    #[target_feature(enable = "avx2,bmi2")]
    unsafe fn sha512_block_bmi2_tail(state: &mut [u64; 8], block: *const u8) {
        let bswap64 = _mm_set_epi8(8, 9, 10, 11, 12, 13, 14, 15, 0, 1, 2, 3, 4, 5, 6, 7);
        let mut wk = std::mem::MaybeUninit::<AlignedWk1>::uninit();
        let wk_base = wk.as_mut_ptr() as *mut u64;

        macro_rules! load_one {
            ($off:expr) => {{
                // SAFETY: caller guarantees `block` has 128 readable bytes and `$off + 16 <= 128`.
                unsafe {
                    _mm_shuffle_epi8(_mm_loadu_si128(block.add($off) as *const __m128i), bswap64)
                }
            }};
        }

        let mut v0 = load_one!(0);
        let mut v1 = load_one!(16);
        let mut v2 = load_one!(32);
        let mut v3 = load_one!(48);
        let mut v4 = load_one!(64);
        let mut v5 = load_one!(80);
        let mut v6 = load_one!(96);
        let mut v7 = load_one!(112);

        // SAFETY: `K512_ALIGNED` and `wk_base` both have 80 `u64`s (16-byte aligned).
        unsafe {
            let k0 = K512_ALIGNED.0.as_ptr();
            macro_rules! store_init1 {
                ($idx:expr, $v:expr) => {{
                    let kv = _mm_load_si128(k0.add($idx) as *const __m128i);
                    _mm_store_si128(wk_base.add($idx) as *mut __m128i, _mm_add_epi64($v, kv));
                }};
            }
            store_init1!(0, v0);
            store_init1!(2, v1);
            store_init1!(4, v2);
            store_init1!(6, v3);
            store_init1!(8, v4);
            store_init1!(10, v5);
            store_init1!(12, v6);
            store_init1!(14, v7);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        let mut bc = b ^ c;
        let mut wk_cur = wk_base;
        // SAFETY: `K512_ALIGNED` has 80 elements; offset 16 is in bounds.
        let mut k_cur = unsafe { K512_ALIGNED.0.as_ptr().add(16) };
        // SAFETY: `wk_base` has 80 elements; offset 64 is in bounds.
        let wk_mid = unsafe { wk_base.add(64) };
        while wk_cur < wk_mid {
            macro_rules! tail_step {
                ($j:expr, $dst:ident, $n1:ident, $n4:ident, $n5:ident, $n7:ident,
                 $a0:ident, $b0:ident, $c0:ident, $d0:ident, $e0:ident, $f0:ident, $g0:ident, $h0:ident) => {{
                    // SAFETY: `wk_cur < wk_mid` ensures `wk_cur + 16 + j*2 + 2 <= wk_base + 80`
                    // and `k_cur + j*2 + 2 <= K512 + 80`; `avx2` is enabled on this function.
                    let (w0, w1) = unsafe {
                        $dst = sha512_msg_step_xmm($dst, $n1, $n4, $n5, $n7);
                        let kv = _mm_load_si128(k_cur.add($j * 2) as *const __m128i);
                        _mm_store_si128(
                            wk_cur.add(16 + $j * 2) as *mut __m128i,
                            _mm_add_epi64($dst, kv),
                        );
                        (*wk_cur.add($j * 2), *wk_cur.add($j * 2 + 1))
                    };
                    sha512_round_bmi2!($a0, $b0, $c0, $d0, $e0, $f0, $g0, $h0, bc, w0);
                    sha512_round_bmi2!($h0, $a0, $b0, $c0, $d0, $e0, $f0, $g0, bc, w1);
                }};
            }

            tail_step!(0, v0, v1, v4, v5, v7, a, b, c, d, e, f, g, h);
            tail_step!(1, v1, v2, v5, v6, v0, g, h, a, b, c, d, e, f);
            tail_step!(2, v2, v3, v6, v7, v1, e, f, g, h, a, b, c, d);
            tail_step!(3, v3, v4, v7, v0, v2, c, d, e, f, g, h, a, b);
            tail_step!(4, v4, v5, v0, v1, v3, a, b, c, d, e, f, g, h);
            tail_step!(5, v5, v6, v1, v2, v4, g, h, a, b, c, d, e, f);
            tail_step!(6, v6, v7, v2, v3, v5, e, f, g, h, a, b, c, d);
            tail_step!(7, v7, v0, v3, v4, v6, c, d, e, f, g, h, a, b);

            // SAFETY: advancing by 16 u64s stays within `wk_base..=wk_mid` and `K512`.
            unsafe {
                wk_cur = wk_cur.add(16);
                k_cur = k_cur.add(16);
            }
        }

        // SAFETY: `wk_mid` has 16 initialized `u64`s (`wk_base[64..80]`).
        unsafe {
            sha512_round_bmi2!(a, b, c, d, e, f, g, h, bc, *wk_mid.add(0));
            sha512_round_bmi2!(h, a, b, c, d, e, f, g, bc, *wk_mid.add(1));
            sha512_round_bmi2!(g, h, a, b, c, d, e, f, bc, *wk_mid.add(2));
            sha512_round_bmi2!(f, g, h, a, b, c, d, e, bc, *wk_mid.add(3));
            sha512_round_bmi2!(e, f, g, h, a, b, c, d, bc, *wk_mid.add(4));
            sha512_round_bmi2!(d, e, f, g, h, a, b, c, bc, *wk_mid.add(5));
            sha512_round_bmi2!(c, d, e, f, g, h, a, b, bc, *wk_mid.add(6));
            sha512_round_bmi2!(b, c, d, e, f, g, h, a, bc, *wk_mid.add(7));
            sha512_round_bmi2!(a, b, c, d, e, f, g, h, bc, *wk_mid.add(8));
            sha512_round_bmi2!(h, a, b, c, d, e, f, g, bc, *wk_mid.add(9));
            sha512_round_bmi2!(g, h, a, b, c, d, e, f, bc, *wk_mid.add(10));
            sha512_round_bmi2!(f, g, h, a, b, c, d, e, bc, *wk_mid.add(11));
            sha512_round_bmi2!(e, f, g, h, a, b, c, d, bc, *wk_mid.add(12));
            sha512_round_bmi2!(d, e, f, g, h, a, b, c, bc, *wk_mid.add(13));
            sha512_round_bmi2!(c, d, e, f, g, h, a, b, bc, *wk_mid.add(14));
            sha512_round_bmi2!(b, c, d, e, f, g, h, a, bc, *wk_mid.add(15));
            let _ = bc;
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::K256;
    use std::arch::aarch64::*;

    /// Run the CRC-32 register over `data` eight bytes at a time. The
    /// caller has checked for the crc extension, whose crc32x instruction
    /// uses the IEEE polynomial.
    pub(super) fn crc32_fold(crc: u32, data: &[u8]) -> u32 {
        // SAFETY: the caller checked the CPU feature.
        unsafe { crc32_fold_impl(crc, data) }
    }

    #[target_feature(enable = "crc")]
    fn crc32_fold_impl(mut crc: u32, data: &[u8]) -> u32 {
        for word in data.chunks_exact(8) {
            let mut le = [0u8; 8];
            le.copy_from_slice(word);
            crc = __crc32d(crc, u64::from_le_bytes(le));
        }
        crc
    }

    /// Compress the 64-byte blocks of `data` into `state`. The caller has
    /// checked for the sha2 extension.
    pub(super) fn sha256_blocks(state: &mut [u32; 8], data: &[u8]) {
        // SAFETY: the caller checked the CPU feature (NEON is baseline on aarch64).
        unsafe { sha256_blocks_impl(state, data) }
    }

    #[target_feature(enable = "neon,sha2")]
    fn sha256_blocks_impl(state: &mut [u32; 8], data: &[u8]) {
        // SAFETY: `state` has 8 `u32` elements (two 16-byte loads).
        let (mut abcd, mut efgh) = unsafe {
            (
                vld1q_u32(state.as_ptr()),
                vld1q_u32(state.as_ptr().add(4)),
            )
        };
        for block in data.chunks_exact(64) {
            let (abcd_in, efgh_in) = (abcd, efgh);
            // SAFETY: `block` is 64 bytes (four 16-byte loads).
            let raw = unsafe {
                let at = block.as_ptr();
                [
                    vld1q_u8(at),
                    vld1q_u8(at.add(16)),
                    vld1q_u8(at.add(32)),
                    vld1q_u8(at.add(48)),
                ]
            };
            // big-endian words: reverse the bytes of each 32-bit lane
            let mut w = [
                vreinterpretq_u32_u8(vrev32q_u8(raw[0])),
                vreinterpretq_u32_u8(vrev32q_u8(raw[1])),
                vreinterpretq_u32_u8(vrev32q_u8(raw[2])),
                vreinterpretq_u32_u8(vrev32q_u8(raw[3])),
            ];
            for i in 0..16 {
                // w[i % 4] holds words 4i - 16 .. 4i - 13 until it is replaced
                // by words 4i .. 4i + 3
                if i >= 4 {
                    w[i % 4] = vsha256su1q_u32(
                        vsha256su0q_u32(w[i % 4], w[(i + 1) % 4]),
                        w[(i + 2) % 4],
                        w[(i + 3) % 4],
                    );
                }
                // SAFETY: `K256` has 64 `u32` elements and `i * 4 + 4 <= 64`.
                let k = unsafe { vld1q_u32(K256.as_ptr().add(i * 4)) };
                let wk = vaddq_u32(w[i % 4], k);
                let abcd_before = abcd;
                abcd = vsha256hq_u32(abcd, efgh, wk);
                efgh = vsha256h2q_u32(efgh, abcd_before, wk);
            }
            abcd = vaddq_u32(abcd, abcd_in);
            efgh = vaddq_u32(efgh, efgh_in);
        }
        // SAFETY: `state` has 8 `u32` elements (two 16-byte stores).
        unsafe {
            vst1q_u32(state.as_mut_ptr(), abcd);
            vst1q_u32(state.as_mut_ptr().add(4), efgh);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA256_IV: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    const SHA224_IV: [u32; 8] = [
        0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7,
        0xbefa4fa4,
    ];

    const SHA512_IV: [u64; 8] = [
        0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1,
        0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
    ];

    const SHA384_IV: [u64; 8] = [
        0xcbbb9d5dc1059ed8, 0x629a292a367cd507, 0x9159015a3070dd17, 0x152fecd8f70e5939,
        0x67332667ffc00b31, 0x8eb44a8768581511, 0xdb0c2e0d64f98fa7, 0x47b5481dbefa4fa4,
    ];

    fn crc32_bitwise_update(mut crc: u32, data: &[u8]) -> u32 {
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 == 1 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        crc
    }

    fn crc32_bitwise(data: &[u8]) -> u32 {
        !crc32_bitwise_update(!0u32, data)
    }

    fn crc32_table_ref_update(mut crc: u32, data: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 == 1 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
            }
            table[i as usize] = c;
        }
        for &b in data {
            crc = table[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
        }
        crc
    }

    fn sha256_blocks_portable(state: &mut [u32; 8], data: &[u8]) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        for block in data.chunks_exact(64) {
            let mut w = [0u32; 64];
            for (slot, chunk) in w[..16].iter_mut().zip(block.chunks_exact(4)) {
                *slot = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let t1 = h
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let t2 = s0.wrapping_add(maj);
                h = g;
                g = f;
                f = e;
                e = d.wrapping_add(t1);
                d = c;
                c = b;
                b = a;
                a = t1.wrapping_add(t2);
            }
            state[0] = state[0].wrapping_add(a);
            state[1] = state[1].wrapping_add(b);
            state[2] = state[2].wrapping_add(c);
            state[3] = state[3].wrapping_add(d);
            state[4] = state[4].wrapping_add(e);
            state[5] = state[5].wrapping_add(f);
            state[6] = state[6].wrapping_add(g);
            state[7] = state[7].wrapping_add(h);
        }
    }

    fn pad_sha256(msg: &[u8]) -> Vec<u8> {
        let mut out = msg.to_vec();
        out.push(0x80);
        while out.len() % 64 != 56 {
            out.push(0);
        }
        let bit_len = (msg.len() as u64) * 8;
        out.extend_from_slice(&bit_len.to_be_bytes());
        out
    }

    fn pad_sha512(msg: &[u8]) -> Vec<u8> {
        let mut out = msg.to_vec();
        out.push(0x80);
        while out.len() % 128 != 112 {
            out.push(0);
        }
        let bit_len = (msg.len() as u128) * 8;
        out.extend_from_slice(&bit_len.to_be_bytes());
        out
    }

    fn sample(len: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (s >> 16) as u8
            })
            .collect()
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn crc32_ieee_folding_constants_match_gf2_reduction() {
        const P: u64 = 0x1_04c1_1db7;

        fn poly_mod(exp: usize) -> u64 {
            let mut r = 1u64;
            for _ in 0..exp {
                r <<= 1;
                if (r & (1u64 << 32)) != 0 {
                    r ^= P;
                }
            }
            r
        }

        fn bitrev(val: u64, bits: u32) -> u64 {
            let mut out = 0u64;
            for i in 0..bits {
                if ((val >> i) & 1) != 0 {
                    out |= 1u64 << (bits - 1 - i);
                }
            }
            out
        }

        fn rk(exp: usize) -> i64 {
            bitrev(poly_mod(exp), 33) as i64
        }

        assert_eq!(x86::K_128_LO, rk(128 + 32));
        assert_eq!(x86::K_128_HI, rk(128 - 32));
        assert_eq!(x86::K_256_LO, rk(256 + 32));
        assert_eq!(x86::K_256_HI, rk(256 - 32));
        assert_eq!(x86::K_384_LO, rk(384 + 32));
        assert_eq!(x86::K_384_HI, rk(384 - 32));
        assert_eq!(x86::K_512_LO, rk(512 + 32));
        assert_eq!(x86::K_512_HI, rk(512 - 32));
        assert_eq!(x86::K_1024_LO, rk(1024 + 32));
        assert_eq!(x86::K_1024_HI, rk(1024 - 32));
        assert_eq!(x86::K_2048_LO, rk(2048 + 32));
        assert_eq!(x86::K_2048_HI, rk(2048 - 32));
        assert_eq!(x86::K_64, rk(64));
        assert_eq!(x86::P_X, bitrev(P, 33) as i64);

        // Verify Barrett quotient floor(x^64 / P) in reflected 33-bit form.
        let mut dividend = 1u128 << 64;
        let mut quotient = 0u64;
        for shift in (0..=32).rev() {
            if ((dividend >> (shift + 32)) & 1) != 0 {
                dividend ^= (P as u128) << shift;
                quotient |= 1u64 << shift;
            }
        }
        assert_eq!(x86::U_PRIME, bitrev(quotient, 33) as i64);
    }

    #[test]
    fn crc32_fold_matches_the_bitwise_definition() {
        for len in (64..=1024).step_by(16) {
            let data = sample(len, len as u32);
            let Some(folded) = crc32_hw(!0, &data) else {
                return;
            };
            let folded = !folded;
            assert_eq!(folded, crc32_bitwise(&data), "len {len}");
        }
    }

    #[test]
    fn crc32_all_lengths_0_to_4096_unaligned_and_incremental() {
        let buf = sample(4096 + 64, 0x9e37_79b9);

        // Exhaustive 0..=4096: verify crc32_fold_slice contract and full CRC (bulk + tail).
        for len in 0..=4096 {
            let slice = &buf[..len];
            let expected = !crc32_table_ref_update(!0, slice);
            if len <= 512 {
                assert_eq!(expected, crc32_bitwise(slice), "table vs bitwise len {len}");
            }

            if len < 64 || len % 16 != 0 {
                assert_eq!(
                    crc32_fold_slice(!0u32 as i64, slice, len as i64),
                    -1,
                    "invalid len {len} must return -1"
                );
            }

            let bulk = len - (len % 16);
            if bulk >= 64 {
                if let Some(folded) = crc32_hw(!0, &slice[..bulk]) {
                    let final_crc = !crc32_table_ref_update(folded, &slice[bulk..]);
                    assert_eq!(final_crc, expected, "dispatched len {len}");
                }
            }
        }

        // Out-of-bounds length fails closed.
        assert_eq!(crc32_fold_slice(!0u32 as i64, &buf[..64], 80), -1);

        #[cfg(target_arch = "x86_64")]
        {
            let has_sse = std::arch::is_x86_feature_detected!("pclmulqdq")
                && std::arch::is_x86_feature_detected!("sse4.1");
            let has_avx2 = std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("vpclmulqdq")
                && std::arch::is_x86_feature_detected!("pclmulqdq")
                && std::arch::is_x86_feature_detected!("sse4.1");
            let has_avx512 = std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("vpclmulqdq")
                && std::arch::is_x86_feature_detected!("pclmulqdq")
                && std::arch::is_x86_feature_detected!("sse4.1");

            // Compare every x86 SIMD kernel directly on all valid multiples of 16 in 64..=4096.
            for len in (64..=4096).step_by(16) {
                let slice = &buf[..len];
                let expected = crc32_table_ref_update(!0, slice);
                if has_sse {
                    assert_eq!(x86::crc32_fold(!0, slice), expected, "sse len {len}");
                }
                if has_avx2 {
                    assert_eq!(x86::crc32_fold_avx2(!0, slice), expected, "avx2 len {len}");
                }
                if has_avx512 {
                    assert_eq!(x86::crc32_fold_avx512(!0, slice), expected, "avx512 len {len}");
                }
            }

            // Unaligned slices at every byte offset 1..=63 across lengths crossing SSE/AVX2/AVX512 boundaries.
            for offset in 1..=63 {
                for &len in &[64usize, 80, 128, 144, 240, 256, 272, 512, 528, 1024, 1552] {
                    let slice = &buf[offset..offset + len];
                    let expected = crc32_table_ref_update(!0, slice);
                    if has_sse {
                        assert_eq!(
                            x86::crc32_fold(!0, slice),
                            expected,
                            "sse offset {offset} len {len}"
                        );
                    }
                    if has_avx2 {
                        assert_eq!(
                            x86::crc32_fold_avx2(!0, slice),
                            expected,
                            "avx2 offset {offset} len {len}"
                        );
                    }
                    if has_avx512 {
                        assert_eq!(
                            x86::crc32_fold_avx512(!0, slice),
                            expected,
                            "avx512 offset {offset} len {len}"
                        );
                    }
                }
            }

            // Incremental multi-chunk updates with non-default initial CRC and mixed kernels.
            let chunk_lens = [64usize, 80, 128, 144, 256, 320, 512, 272, 96, 768];
            let total_len: usize = chunk_lens.iter().sum();
            let full = &buf[3..3 + total_len];
            for &init_crc in &[!0u32, 0u32, 0x1234_5678, 0xdead_beef] {
                let expected = crc32_table_ref_update(init_crc, full);
                let mut crc_sse = init_crc;
                let mut crc_avx2 = init_crc;
                let mut crc_avx512 = init_crc;
                let mut crc_mix = init_crc;
                let mut pos = 0;
                for (idx, &clen) in chunk_lens.iter().enumerate() {
                    let chunk = &full[pos..pos + clen];
                    if has_sse {
                        crc_sse = x86::crc32_fold(crc_sse, chunk);
                    }
                    if has_avx2 {
                        crc_avx2 = x86::crc32_fold_avx2(crc_avx2, chunk);
                    }
                    if has_avx512 {
                        crc_avx512 = x86::crc32_fold_avx512(crc_avx512, chunk);
                    }
                    crc_mix = match idx % 3 {
                        0 if has_avx512 => x86::crc32_fold_avx512(crc_mix, chunk),
                        1 if has_avx2 => x86::crc32_fold_avx2(crc_mix, chunk),
                        _ if has_sse => x86::crc32_fold(crc_mix, chunk),
                        _ => crc32_table_ref_update(crc_mix, chunk),
                    };
                    pos += clen;
                }
                if has_sse {
                    assert_eq!(crc_sse, expected, "incremental sse init {init_crc:#x}");
                }
                if has_avx2 {
                    assert_eq!(crc_avx2, expected, "incremental avx2 init {init_crc:#x}");
                }
                if has_avx512 {
                    assert_eq!(crc_avx512, expected, "incremental avx512 init {init_crc:#x}");
                }
                assert_eq!(crc_mix, expected, "incremental mixed init {init_crc:#x}");
            }
        }
    }

    #[test]
    fn crc32_256mb_random_and_patterned_buffers() {
        const SIZE: usize = 256 * 1024 * 1024;
        let mut buf = vec![0u8; SIZE];

        // Fill with deterministic xorshift64 pseudorandom data (written 8 bytes at a time).
        let mut state: u64 = 88172645463325252;
        for chunk in buf.chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }

        let check_all = |data: &[u8], label: &str| {
            let expected = crc32_table_ref_update(!0, data);
            if let Some(got) = crc32_hw(!0, data) {
                assert_eq!(got, expected, "crc32_hw {label}");
            }
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("pclmulqdq")
                    && std::arch::is_x86_feature_detected!("sse4.1")
                {
                    assert_eq!(x86::crc32_fold(!0, data), expected, "sse {label}");
                }
                if std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("vpclmulqdq")
                    && std::arch::is_x86_feature_detected!("pclmulqdq")
                    && std::arch::is_x86_feature_detected!("sse4.1")
                {
                    assert_eq!(x86::crc32_fold_avx2(!0, data), expected, "avx2 {label}");
                }
                if std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("vpclmulqdq")
                    && std::arch::is_x86_feature_detected!("pclmulqdq")
                    && std::arch::is_x86_feature_detected!("sse4.1")
                {
                    assert_eq!(x86::crc32_fold_avx512(!0, data), expected, "avx512 {label}");
                }
            }
        };

        check_all(&buf, "256MB random");

        // Reuse the 256 MB buffer with a structured multi-region pattern (zeros, 0xff,
        // alternating bits, and repeating counter words) to catch bit-lane cancellations.
        let q = SIZE / 4;
        buf[..q].fill(0x00);
        buf[q..2 * q].fill(0xff);
        for (i, chunk) in buf[2 * q..3 * q].chunks_exact_mut(8).enumerate() {
            let v: u64 = if i % 2 == 0 {
                0xaa55_aa55_aa55_aa55
            } else {
                0x55aa_55aa_55aa_55aa
            };
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        for (i, chunk) in buf[3 * q..].chunks_exact_mut(8).enumerate() {
            chunk.copy_from_slice(&(i as u64).to_le_bytes());
        }
        check_all(&buf, "256MB patterned");
    }

    #[test]
    fn sha256_blocks_matches_the_known_digest() {
        // FIPS 180-4 SHA-256("")
        let padded_empty = pad_sha256(b"");
        let mut state = SHA256_IV;
        if !sha256_hw(&mut state, &padded_empty) {
            return;
        }
        assert_eq!(
            state,
            [
                0xe3b0c442, 0x98fc1c14, 0x9afbf4c8, 0x996fb924, 0x27ae41e4, 0x649b934c, 0xa495991b,
                0x7852b855
            ]
        );

        // FIPS 180-4 SHA-256("abc"), one block
        let padded_abc = pad_sha256(b"abc");
        let mut state = SHA256_IV;
        assert!(sha256_hw(&mut state, &padded_abc));
        assert_eq!(
            state,
            [
                0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223, 0xb00361a3, 0x96177a9c, 0xb410ff61,
                0xf20015ad
            ]
        );

        // FIPS 180-4 SHA-224("abc")
        let mut state224 = SHA224_IV;
        assert!(sha256_hw(&mut state224, &padded_abc));
        assert_eq!(
            &state224[..7],
            &[0x23097d22, 0x3405d822, 0x8642a477, 0xbda255b3, 0x2aadbce4, 0xbda0b3f7, 0xe36c9da7]
        );

        // FIPS 180-4 56-byte two-block message
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let padded_two = pad_sha256(msg);
        assert_eq!(padded_two.len(), 128);
        let mut state = SHA256_IV;
        assert!(sha256_hw(&mut state, &padded_two));
        assert_eq!(
            state,
            [
                0x248d6a61, 0xd20638b8, 0xe5c02693, 0x0c3e6039, 0xa33ce459, 0x64ff2167, 0xf6ecedd4,
                0x19db06c1
            ]
        );

        // FIPS 180-4 1,000,000 'a's
        let padded_1m = pad_sha256(&vec![b'a'; 1_000_000]);
        let mut state = SHA256_IV;
        assert!(sha256_hw(&mut state, &padded_1m));
        assert_eq!(
            state,
            [
                0xcdc76e5c, 0x9914fb92, 0x81a1c7e2, 0x84d73e67, 0xf1809a48, 0xa497200e, 0x046d39cc,
                0xc7112cd0
            ]
        );
    }

    #[test]
    fn sha256_hw_matches_portable_across_blocks_unaligned_and_incremental() {
        let data = sample(100 * 64 + 32, 0x517c_c1b7);
        for &blocks in &[0usize, 1, 2, 3, 4, 5, 7, 8, 15, 16, 17, 32, 64, 100] {
            let slice = &data[..blocks * 64];
            let mut ref_state = SHA256_IV;
            sha256_blocks_portable(&mut ref_state, slice);

            let mut hw_state = SHA256_IV;
            if !sha256_hw(&mut hw_state, slice) {
                return;
            }
            assert_eq!(hw_state, ref_state, "sha256 blocks {blocks}");

            let mut words: [i64; 8] = SHA256_IV.map(|w| w as i64);
            assert_eq!(sha256_blocks_slice(&mut words, slice, blocks as i64), 1);
            let got: [u32; 8] = words.map(|w| w as u32);
            assert_eq!(got, ref_state, "sha256_blocks_slice blocks {blocks}");
        }

        // Unaligned offsets 1..=15
        for offset in 1..=15 {
            let slice = &data[offset..offset + 7 * 64];
            let mut ref_state = SHA224_IV;
            let mut hw_state = SHA224_IV;
            sha256_blocks_portable(&mut ref_state, slice);
            assert!(sha256_hw(&mut hw_state, slice));
            assert_eq!(hw_state, ref_state, "sha256 unaligned offset {offset}");
        }

        // Incremental multi-chunk updates with arbitrary initial state
        let init: [u32; 8] = [
            0x0123_4567, 0x89ab_cdef, 0xfedc_ba98, 0x7654_3210, 0xdead_beef, 0xcafe_babe,
            0x1357_9bdf, 0x2468_ace0,
        ];
        let chunk_blocks = [1usize, 2, 3, 5, 1, 4, 7, 2];
        let total_blocks: usize = chunk_blocks.iter().sum();
        let slice = &data[5..5 + total_blocks * 64];
        let mut ref_state = init;
        sha256_blocks_portable(&mut ref_state, slice);

        let mut inc_state = init;
        let mut pos = 0;
        for &cb in &chunk_blocks {
            assert!(sha256_hw(&mut inc_state, &slice[pos..pos + cb * 64]));
            pos += cb * 64;
        }
        assert_eq!(inc_state, ref_state, "sha256 incremental");

        // Out-of-range arguments fail closed and leave words untouched.
        let mut words: [i64; 8] = SHA256_IV.map(|w| w as i64);
        let snapshot = words;
        assert_eq!(sha256_blocks_slice(&mut words, &data[..64], -1), 0);
        assert_eq!(sha256_blocks_slice(&mut words, &data[..64], 2), 0);
        assert_eq!(sha256_blocks_slice(&mut words[..7], &data[..64], 1), 0);
        assert_eq!(words, snapshot);
    }

    #[test]
    fn sha512_and_sha384_blocks_match_fips_180_4_vectors() {
        // FIPS 180-4 SHA-512("")
        let padded_empty = pad_sha512(b"");
        let mut state512 = SHA512_IV;
        sha512_blocks_dispatch(&mut state512, &padded_empty);
        assert_eq!(
            state512,
            [
                0xcf83e1357eefb8bd,
                0xf1542850d66d8007,
                0xd620e4050b5715dc,
                0x83f4a921d36ce9ce,
                0x47d0d13c5d85f2b0,
                0xff8318d2877eec2f,
                0x63b931bd47417a81,
                0xa538327af927da3e,
            ]
        );

        // FIPS 180-4 SHA-512("abc"), one 128-byte block
        let padded_abc = pad_sha512(b"abc");
        let mut state512 = SHA512_IV;
        sha512_blocks_dispatch(&mut state512, &padded_abc);
        assert_eq!(
            state512,
            [
                0xddaf35a193617aba,
                0xcc417349ae204131,
                0x12e6fa4e89a97ea2,
                0x0a9eeee64b55d39a,
                0x2192992a274fc1a8,
                0x36ba3c23a3feebbd,
                0x454d4423643ce80e,
                0x2a9ac94fa54ca49f,
            ]
        );

        // FIPS 180-4 SHA-384("") and SHA-384("abc")
        let mut state384 = SHA384_IV;
        sha512_blocks_dispatch(&mut state384, &padded_empty);
        assert_eq!(
            &state384[..6],
            &[
                0x38b060a751ac9638,
                0x4cd9327eb1b1e36a,
                0x21fdb71114be0743,
                0x4c0cc7bf63f6e1da,
                0x274edebfe76f65fb,
                0xd51ad2f14898b95b,
            ]
        );

        let mut state384 = SHA384_IV;
        sha512_blocks_dispatch(&mut state384, &padded_abc);
        assert_eq!(
            &state384[..6],
            &[
                0xcb00753f45a35e8b,
                0xb5a03d699ac65007,
                0x272c32ab0eded163,
                0x1a8b605a43ff5bed,
                0x8086072ba1e7cc23,
                0x58baeca134c825a7,
            ]
        );

        // FIPS 180-4 112-byte two-block message for SHA-512
        let msg = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        let blocks = pad_sha512(msg);
        assert_eq!(blocks.len(), 256);
        let mut words: [i64; 8] = SHA512_IV.map(|w| w as i64);
        assert_eq!(sha512_blocks_slice(&mut words, &blocks, 2), 1);
        let got: Vec<u64> = words.iter().map(|&w| w as u64).collect();
        assert_eq!(
            got,
            vec![
                0x8e959b75dae313da,
                0x8cf4f72814fc143f,
                0x8f7779c6eb9f7fa1,
                0x7299aeadb6889018,
                0x501d289e4900f7e4,
                0x331b99dec4b5433a,
                0xc7d329eeb6dd2654,
                0x5e96e55b874be909,
            ]
        );

        // FIPS 180-4 1,000,000 'a's for SHA-512 and SHA-384 (7813 blocks: odd count!)
        let padded_1m = pad_sha512(&vec![b'a'; 1_000_000]);
        assert_eq!(padded_1m.len() / 128, 7813);
        let mut state512 = SHA512_IV;
        sha512_blocks_dispatch(&mut state512, &padded_1m);
        assert_eq!(
            state512,
            [
                0xe718483d0ce76964,
                0x4e2e42c7bc15b463,
                0x8e1f98b13b204428,
                0x5632a803afa973eb,
                0xde0ff244877ea60a,
                0x4cb0432ce577c31b,
                0xeb009c5c2c49aa2e,
                0x4eadb217ad8cc09b,
            ]
        );
        let mut state384 = SHA384_IV;
        sha512_blocks_dispatch(&mut state384, &padded_1m);
        assert_eq!(
            &state384[..6],
            &[
                0x9d0e1809716474cb,
                0x086e834e310a4a1c,
                0xed149e9c00f24852,
                0x7972cec5704c2a5b,
                0x07b8b3dc38ecc4eb,
                0xae97ddd87f3d8985,
            ]
        );

        // Out-of-range arguments fail closed and leave words untouched
        let snapshot = words;
        assert_eq!(sha512_blocks_slice(&mut words, &blocks, -1), 0);
        assert_eq!(sha512_blocks_slice(&mut words, &blocks, 3), 0);
        assert_eq!(sha512_blocks_slice(&mut words[..7], &blocks, 1), 0);
        assert_eq!(words, snapshot);
    }

    #[test]
    fn sha512_avx2_bmi2_matches_portable_across_blocks_unaligned_and_incremental() {
        let data = sample(100 * 128 + 64, 0x243f_6a88);

        for &blocks in &[0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 100] {
            let slice = &data[..blocks * 128];
            let mut ref_state = SHA512_IV;
            sha512_blocks_portable(&mut ref_state, slice);

            let mut disp_state = SHA512_IV;
            sha512_blocks_dispatch(&mut disp_state, slice);
            assert_eq!(disp_state, ref_state, "sha512 dispatch blocks {blocks}");

            let mut words: [i64; 8] = SHA512_IV.map(|w| w as i64);
            assert_eq!(sha512_blocks_slice(&mut words, slice, blocks as i64), 1);
            let got: [u64; 8] = words.map(|w| w as u64);
            assert_eq!(got, ref_state, "sha512_blocks_slice blocks {blocks}");

            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi2")
            {
                let mut avx_state = SHA512_IV;
                x86::sha512_blocks_avx2_bmi2(&mut avx_state, slice);
                assert_eq!(avx_state, ref_state, "sha512 avx2+bmi2 blocks {blocks}");
            }
        }

        // Unaligned slices at offsets 1..=31 for both even (4) and odd (5) block counts.
        for offset in 1..=31 {
            for &blocks in &[1usize, 2, 3, 4, 5] {
                let slice = &data[offset..offset + blocks * 128];
                let mut ref_state = SHA384_IV;
                let mut disp_state = SHA384_IV;
                sha512_blocks_portable(&mut ref_state, slice);
                sha512_blocks_dispatch(&mut disp_state, slice);
                assert_eq!(
                    disp_state, ref_state,
                    "sha512 unaligned offset {offset} blocks {blocks}"
                );
            }
        }

        // Incremental multi-chunk updates (mixing odd and even block counts) with arbitrary state.
        let init: [u64; 8] = [
            0x0123_4567_89ab_cdef,
            0xfedc_ba98_7654_3210,
            0xdead_beef_cafe_babe,
            0x1357_9bdf_2468_ace0,
            0x8000_0000_0000_0001,
            0x7fff_ffff_ffff_fffe,
            0x5555_aaaa_3333_cccc,
            0x0f0f_f0f0_00ff_ff00,
        ];
        let chunk_blocks = [1usize, 2, 3, 1, 4, 5, 2, 7, 1, 6];
        let total_blocks: usize = chunk_blocks.iter().sum();
        let slice = &data[7..7 + total_blocks * 128];
        let mut ref_state = init;
        sha512_blocks_portable(&mut ref_state, slice);

        let mut inc_state = init;
        let mut pos = 0;
        for &cb in &chunk_blocks {
            sha512_blocks_dispatch(&mut inc_state, &slice[pos..pos + cb * 128]);
            pos += cb * 128;
        }
        assert_eq!(inc_state, ref_state, "sha512 incremental");
    }
}
