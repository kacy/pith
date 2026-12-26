//! zstd compression, backed by the reference implementation (the `zstd`
//! crate over libzstd). compression is the one place the repo links a
//! kernel it could in principle write: the reference encoder IS the interop
//! target, and matching its ratios and its edge cases by hand buys nothing
//! a protocol needs. the pith-facing surface (std/compress/zstd.pith)
//! mirrors gzip's, including the bounded decompress.

use crate::bytes::{pith_bytes_from_vec, with_bytes};
use std::io::Read;

fn zstd_compress_impl(input: &[u8], level: i64) -> i64 {
    let level = if (1..=22).contains(&level) { level as i32 } else { 3 };
    let compressed = {
        let _native = crate::cycle::native_bracket();
        zstd::bulk::compress(input, level)
    };
    match compressed {
        Ok(out) => pith_bytes_from_vec(out),
        Err(_) => 0,
    }
}

fn zstd_decompress_impl(input: &[u8], max_out: i64) -> i64 {
    if max_out <= 0 {
        return 0;
    }
    let limit = max_out as usize;
    let decoded = {
        let _native = crate::cycle::native_bracket();
        // Reject frames whose header already declares a decompressed size past `limit`.
        if let Ok(Some(declared)) = zstd::zstd_safe::get_frame_content_size(input) {
            if declared > limit as u64 {
                return 0;
            }
        }
        // `input` (`&[u8]`) already implements `BufRead`; `with_buffer` avoids
        // wrapping it in a redundant 128 KiB `BufReader`. Cap `window_log_max` to
        // RFC 8878's recommended 8 MiB (windowLog=23, covering all standard levels
        // 1..=19) when `limit <= 8 MiB`, scaling up to 128 MiB (windowLog=27) only
        // when `limit` itself exceeds 8 MiB. That stops a 20-byte crafted frame
        // from forcing a 128 MiB window allocation on small bounded reads while
        // keeping full streaming interoperability with standard zstd encoders.
        let Ok(mut decoder) = zstd::stream::read::Decoder::with_buffer(input) else {
            return 0;
        };
        let window_cap = limit.clamp(1usize << 23, 1usize << 27);
        let max_wlog = window_cap.next_power_of_two().trailing_zeros().clamp(23, 27);
        if decoder.window_log_max(max_wlog).is_err() {
            return 0;
        }
        // read up to limit+1: seeing the extra byte is how "exactly at the cap"
        // is told apart from "past it".
        let mut out = Vec::new();
        let mut bounded = decoder.take(limit as u64 + 1);
        if bounded.read_to_end(&mut out).is_err() || out.len() > limit {
            return 0;
        }
        out
    };
    pith_bytes_from_vec(decoded)
}

/// Compress `data` at `level` (1..=22; out-of-range clamps to the default 3).
/// Returns a bytes handle, or 0 on an invalid input handle.
#[no_mangle]
pub unsafe extern "C" fn pith_zstd_compress(data: i64, level: i64) -> i64 {
    // SAFETY: `data` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(data, |input| zstd_compress_impl(input, level)) }.unwrap_or(0)
}

/// Decompress a zstd frame, refusing to produce more than `max_out` bytes.
/// The cap is enforced during streaming decode, not after: a decompression
/// bomb fails at the limit without the memory ever being allocated. Returns
/// a bytes handle, or 0 on a malformed frame, an invalid handle, or a
/// too-large output.
#[no_mangle]
pub unsafe extern "C" fn pith_zstd_decompress(data: i64, max_out: i64) -> i64 {
    // SAFETY: `data` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(data, |input| zstd_decompress_impl(input, max_out)) }.unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::pith_bytes_release;

    #[test]
    fn streaming_zstd_frame_decodes_with_small_bound() {
        let compressed = zstd::stream::encode_all(&b"hello streaming zstd"[..], 3).unwrap();
        let out = zstd_decompress_impl(&compressed, 64);
        assert_ne!(out, 0);
        unsafe {
            let decoded = with_bytes(out, |s| s.to_vec()).unwrap();
            assert_eq!(decoded, b"hello streaming zstd");
            pith_bytes_release(out);
        }
    }

    #[test]
    fn oversized_declared_content_size_is_rejected_upfront() {
        let raw = vec![b'a'; 4096];
        let compressed = zstd::bulk::compress(&raw, 3).unwrap();
        assert_eq!(zstd_decompress_impl(&compressed, 1024), 0);
    }

    #[test]
    fn oversized_window_log_is_rejected_for_small_bound() {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        enc.window_log(25).unwrap();
        std::io::Write::write_all(&mut enc, b"small payload huge window").unwrap();
        let compressed = enc.finish().unwrap();
        // Rejected when bound <= 8 MiB (RFC 8878 8 MiB window ceiling).
        assert_eq!(zstd_decompress_impl(&compressed, 1024), 0);
        // Accepted when bound covers the 32 MiB window.
        let out = zstd_decompress_impl(&compressed, 64 * 1024 * 1024);
        assert_ne!(out, 0);
        unsafe {
            let decoded = with_bytes(out, |s| s.to_vec()).unwrap();
            assert_eq!(decoded, b"small payload huge window");
            pith_bytes_release(out);
        }
    }
}
