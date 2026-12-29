use super::buffer::*;
use super::ops::*;
use super::*;
use crate::ffi_util::unbox_result;

#[test]
fn raw_reads_and_writes_go_through_the_data_pointer() {
    unsafe {
        assert_eq!(pith_bytes_data_ptr(0), 0);
        assert_eq!(pith_bytes_data_ptr(12345), 0);
        let data = pith_bytes_from_vec(b"\"name\":\x80\xff".to_vec());
        let ptr = pith_bytes_data_ptr(data);
        assert_ne!(ptr, 0);
        assert_eq!(pith_load_u8(ptr, 0), b'"' as i64);
        assert_eq!(pith_load_u8(ptr, 8), 0xff);
        assert_eq!(pith_load_u16(ptr, 1), i64::from(u16::from_le_bytes(*b"na")));
        assert_eq!(pith_load_u32(ptr, 1), i64::from(u32::from_le_bytes(*b"name")));
        assert_eq!(pith_load_u64(ptr, 1), u64::from_le_bytes(*b"name\":\x80\xff") as i64);
        let s = pith_cstring_from_raw(ptr + 1, 4);
        assert_eq!(with_cstr_bytes(s as *const i8, <[u8]>::to_vec), Some(b"name".to_vec()));
        crate::pith_cstring_release(s as *const i8);
        let invalid = pith_cstring_from_raw(ptr + 7, 2);
        assert_eq!(
            with_cstr_bytes(invalid as *const i8, <[u8]>::to_vec),
            Some(b"\x80\xff".to_vec())
        );
        crate::pith_cstring_release(invalid as *const i8);
        let empty = pith_cstring_from_raw(ptr, 0);
        assert_eq!(with_cstr_bytes(empty as *const i8, <[u8]>::to_vec), Some(Vec::new()));
        crate::pith_cstring_release(empty as *const i8);
        let mut slots = [0i64; 3];
        pith_store_u64(slots.as_mut_ptr() as i64, 8, -5);
        assert_eq!(slots, [0, -5, 0]);
        pith_bytes_release(data);
    }
}

#[test]
fn write_word_appends_only_the_low_count_bytes() {
    unsafe {
        let buf = pith_byte_buffer_new();
        let word = i64::from_le_bytes(*b"abcdefgh");
        assert_eq!(pith_byte_buffer_write_word(buf, word, 3), 1);
        assert_eq!(pith_byte_buffer_write_word(buf, word, 8), 1);
        assert_eq!(pith_byte_buffer_write_word(buf, word, 1), 1);
        assert_eq!(pith_byte_buffer_write_word(buf, word, 0), 0);
        assert_eq!(pith_byte_buffer_write_word(buf, word, 9), 0);
        assert_eq!(pith_byte_buffer_write_word(0, word, 8), 0);
        let data = pith_byte_buffer_take_bytes(buf);
        assert_eq!(with_bytes(data, <[u8]>::to_vec).unwrap(), b"abcabcdefgha");
        pith_bytes_release(data);
        // taking the contents leaves an empty buffer that still works
        assert_eq!(pith_byte_buffer_len(buf), 0);
        assert_eq!(pith_byte_buffer_write_word(buf, word, 2), 1);
        assert_eq!(pith_byte_buffer_len(buf), 2);
        pith_byte_buffer_free(buf);
    }
}

#[test]
fn constant_time_eq_fails_closed_on_invalid_handles() {
    unsafe {
        // this gates every mac/tag/password compare: an invalid handle
        // must NOT read as equal. two invalid handles used to both degrade
        // to empty slices and compare equal.
        assert_eq!(pith_crypto_constant_time_eq(12345, 67890), 0);
        let real = pith_bytes_from_vec(b"secret".to_vec());
        assert_eq!(pith_crypto_constant_time_eq(0, real), 0);
        assert_eq!(pith_crypto_constant_time_eq(real, 0), 0);
        // valid equal and unequal comparisons still work
        let same = pith_bytes_from_vec(b"secret".to_vec());
        let other = pith_bytes_from_vec(b"secreu".to_vec());
        assert_eq!(pith_crypto_constant_time_eq(real, same), 1);
        assert_eq!(pith_crypto_constant_time_eq(real, other), 0);
        // two genuinely-empty byte values are still equal
        let e1 = pith_bytes_from_vec(Vec::new());
        let e2 = pith_bytes_from_vec(Vec::new());
        assert_eq!(pith_crypto_constant_time_eq(e1, e2), 1);
        // lengths differing by an exact multiple of 256 must NOT read as
        // equal even when the longer input's extra bytes are all zero: the
        // length term used to be truncated to u8, so 0x100 vanished.
        let short = pith_bytes_from_vec(vec![0u8; 16]);
        let long = pith_bytes_from_vec(vec![0u8; 272]);
        assert_eq!(pith_crypto_constant_time_eq(short, long), 0);
    }
}

fn rc_of(handle: i64) -> u32 {
    unsafe {
        with_bytes_obj(handle, |b| b.rc.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(0)
    }
}

#[test]
fn a_concat_with_an_empty_side_shares_the_other_value() {
    unsafe {
        let data = pith_bytes_from_vec(b"abc".to_vec());
        let empty = pith_bytes_from_vec(Vec::new());
        let left = pith_bytes_concat(empty, data);
        let right = pith_bytes_concat(data, empty);
        assert_eq!((left, right), (data, data));
        assert_eq!(rc_of(data), 3);
        pith_bytes_release(left);
        pith_bytes_release(right);
        assert_eq!(rc_of(data), 1);
        let both = pith_bytes_concat(data, data);
        assert_ne!(both, data);
        assert_eq!(with_bytes(both, <[u8]>::to_vec), Some(b"abcabc".to_vec()));
        pith_bytes_release(both);
        pith_bytes_release(data);
        pith_bytes_release(empty);
    }
}

#[test]
fn a_slice_of_the_whole_value_shares_it_and_a_part_copies() {
    unsafe {
        let data = pith_bytes_from_vec(b"abcdef".to_vec());
        let whole = pith_bytes_slice(data, 0, 6);
        assert_eq!(whole, data);
        assert_eq!(rc_of(data), 2);
        pith_bytes_release(whole);
        let clamped = pith_bytes_slice(data, -3, 99);
        assert_eq!(clamped, data);
        pith_bytes_release(clamped);
        let part = pith_bytes_slice(data, 1, 3);
        assert_ne!(part, data);
        assert_eq!(with_bytes(part, <[u8]>::to_vec), Some(b"bc".to_vec()));
        pith_bytes_release(part);
        assert_eq!(rc_of(data), 1);
        pith_bytes_release(data);
    }
}

#[test]
fn invalid_bytes_handles_return_safe_defaults() {
    unsafe {
        assert_eq!(pith_bytes_len(12345), 0);
        assert_eq!(pith_bytes_is_empty(12345), 1);
        assert_eq!(pith_bytes_get(12345, 0), 0);
        assert_eq!(pith_bytes_slice(12345, 0, 1), 0);
        assert!(pith_bytes_to_string_utf8(12345).is_null());
    }
}

// an inverted or negative range yields nothing. this used to swap the two
// ends, so slice(1, -5) on b"abc" came back as b"a", and a caller walking a
// buffer got bytes it never asked for instead of an empty result.
#[test]
fn inverted_byte_ranges_are_empty() {
    unsafe {
        let b = pith_bytes_from_vec(b"abcdef".to_vec());

        assert_eq!(pith_bytes_len(pith_bytes_slice(b, 1, -5)), 0);
        assert_eq!(pith_bytes_len(pith_bytes_slice(b, 4, 2)), 0);
        assert_eq!(pith_bytes_len(pith_bytes_slice(b, -3, -1)), 0);

        // the ordinary cases are untouched
        assert_eq!(pith_bytes_len(pith_bytes_slice(b, 1, 4)), 3);
        assert_eq!(pith_bytes_len(pith_bytes_slice(b, 0, 99)), 6);
        assert_eq!(pith_bytes_len(pith_bytes_slice(b, -2, 3)), 3);
        assert_eq!(pith_bytes_len(pith_bytes_slice(b, 2, 2)), 0);

        // and the utf8 shortcut agrees with the slice
        let s = pith_bytes_substring_utf8(b, 4, 2);
        assert!(!s.is_null());
        assert_eq!(*s, 0, "an inverted range decodes to the empty string");
    }
}

#[test]
fn invalid_byte_buffer_handles_return_safe_defaults() {
    unsafe {
        assert_eq!(pith_byte_buffer_len(12345), 0);
        assert_eq!(pith_byte_buffer_get(12345, 0), 0);
        assert_eq!(pith_byte_buffer_set(12345, 0, 1), 0);
        assert_eq!(pith_byte_buffer_bytes(12345), 0);
        pith_byte_buffer_clear(12345);
        assert_eq!(crate::strings::pith_cstring_len(pith_byte_buffer_string(12345)), 0);
    }
}

/// an empty append succeeds with a count of 0, where it used to share
/// that return value with an invalid handle (#1153).
#[test]
fn an_empty_append_succeeds_and_an_invalid_handle_is_an_error() {
    unsafe {
        let buffer = pith_byte_buffer_new();
        let empty = pith_bytes_from_vec(Vec::new());
        assert_eq!(unbox_result(pith_byte_buffer_write(buffer, empty)), Ok(0));
        assert_eq!(
            unbox_result(pith_byte_buffer_write_string_utf8(buffer, c"".as_ptr())),
            Ok(0)
        );
        assert_eq!(
            unbox_result(pith_byte_buffer_write_string_utf8(buffer, c"ab".as_ptr())),
            Ok(2)
        );
        assert_eq!(
            unbox_result(pith_byte_buffer_write(12345, empty)),
            Err("byte_buffer_write failed: invalid buffer handle".to_string())
        );
        assert_eq!(
            unbox_result(pith_byte_buffer_write(buffer, 12345)),
            Err("byte_buffer_write failed: invalid bytes value".to_string())
        );
        assert_eq!(
            unbox_result(pith_byte_buffer_write_string_utf8(0, c"".as_ptr())),
            Err("byte_buffer_write_string_utf8 failed: invalid buffer handle".to_string())
        );
        assert_eq!(
            unbox_result(pith_byte_buffer_write_string_utf8(buffer, std::ptr::null())),
            Err("byte_buffer_write_string_utf8 failed: invalid string".to_string())
        );
        assert_eq!(pith_byte_buffer_len(buffer), 2);
        pith_bytes_release(empty);
        pith_byte_buffer_free(buffer);
    }
}

/// a successful append hands its count back in two registers: once the
/// buffer has the room, a write allocates nothing, where each one used to
/// allocate a result box (#1162). more writes than the struct pool holds
/// blocks for, so a box would have to come from the allocator.
#[test]
fn a_successful_append_allocates_nothing() {
    unsafe {
        let buffer = pith_byte_buffer_with_capacity(1 << 16);
        let pair = pith_bytes_from_vec(b"cd".to_vec());
        let count = crate::collections::alloc_probe::allocations_during(|| {
            for _ in 0..2000 {
                let wrote = pith_byte_buffer_write_string_utf8(buffer, c"ab".as_ptr());
                assert_eq!((wrote.is_ok, wrote.payload), (1, 2));
                let wrote = pith_byte_buffer_write(buffer, pair);
                assert_eq!((wrote.is_ok, wrote.payload), (1, 2));
            }
        });
        assert_eq!(count, 0);
        assert_eq!(pith_byte_buffer_len(buffer), 8000);
        pith_bytes_release(pair);
        pith_byte_buffer_free(buffer);
    }
}

#[test]
fn byte_buffer_string_copies_every_byte_verbatim() {
    unsafe {
        let buffer = pith_byte_buffer_new();
        // not utf-8, and a NUL in the middle: the string must carry both
        let raw = pith_bytes_from_vec(vec![0xC8, 0xFF, 0x00, b'z']);
        assert_eq!(unbox_result(pith_byte_buffer_write(buffer, raw)), Ok(4));
        let text = pith_byte_buffer_string(buffer);
        assert_eq!(crate::strings::pith_cstring_len(text), 4);
        let copied = std::slice::from_raw_parts(text as *const u8, 4);
        assert_eq!(copied, &[0xC8, 0xFF, 0x00, b'z']);
        // the buffer is untouched and a later write does not reach the copy
        assert_eq!(pith_byte_buffer_len(buffer), 4);
        assert_eq!(unbox_result(pith_byte_buffer_write(buffer, raw)), Ok(4));
        assert_eq!(crate::strings::pith_cstring_len(text), 4);
        crate::pith_cstring_release(text);
        pith_bytes_release(raw);
        pith_byte_buffer_free(buffer);
        // an empty buffer reads back as the empty string
        let empty = pith_byte_buffer_new();
        assert_eq!(crate::strings::pith_cstring_len(pith_byte_buffer_string(empty)), 0);
        pith_byte_buffer_free(empty);
    }
}

#[test]
fn secure_random_rejects_negative_and_oversized_counts() {
    assert_eq!(pith_secure_random_bytes(-1), 0);
    assert_eq!(pith_secure_random_bytes(i64::MAX), 0);
    assert_eq!(pith_secure_random_bytes(MAX_SECURE_RANDOM_BYTES + 1), 0);
    let ok = pith_secure_random_bytes(32);
    assert_ne!(ok, 0);
    unsafe {
        assert_eq!(pith_bytes_len(ok), 32);
        pith_bytes_release(ok);
    }
}

#[test]
fn byte_buffer_copy_within_rejects_overflow_without_panicking() {
    unsafe {
        let buf = pith_byte_buffer_new();
        assert_eq!(pith_byte_buffer_write_byte(buf, b'a' as i64), 1);
        assert_eq!(pith_byte_buffer_copy_within(buf, 0, i64::MAX), 0);
        assert_eq!(pith_byte_buffer_len(buf), 1);
        pith_byte_buffer_free(buf);
    }
}

#[test]
fn byte_buffer_fast_path_fills_exact_capacity_and_grows_cleanly() {
    unsafe {
        let buf = pith_byte_buffer_with_capacity(8);
        let src = pith_bytes_from_vec(b"0123456789".to_vec());
        // Empty write on empty buffer & exact-capacity fill without reallocating.
        let allocs_within_cap = crate::collections::alloc_probe::allocations_during(|| {
            assert_eq!(unbox_result(pith_byte_buffer_write_string_utf8(buf, c"".as_ptr())), Ok(0));
            assert_eq!(unbox_result(pith_byte_buffer_write_string_utf8(buf, c"abcd".as_ptr())), Ok(4));
            assert_eq!(pith_byte_buffer_write_byte(buf, b'e' as i64), 1);
            assert_eq!(pith_byte_buffer_write_range(buf, src, 5, 3), 1);
        });
        assert_eq!(allocs_within_cap, 0);
        assert_eq!(pith_byte_buffer_len(buf), 8);
        // Crossing capacity triggers the cold growth path cleanly.
        assert_eq!(unbox_result(pith_byte_buffer_write_string_utf8(buf, c"XYZ".as_ptr())), Ok(3));
        assert_eq!(pith_byte_buffer_write_byte(buf, b'!' as i64), 1);
        let out = pith_byte_buffer_take_bytes(buf);
        assert_eq!(with_bytes(out, <[u8]>::to_vec), Some(b"abcde567XYZ!".to_vec()));
        pith_bytes_release(out);
        pith_bytes_release(src);
        pith_byte_buffer_free(buf);
    }
}

#[test]
fn bytes_retain_release_and_cached_slice_view_work_on_empty_and_nonempty() {
    unsafe {
        let empty = pith_bytes_from_slice(&[]);
        assert_eq!(with_bytes(empty, |s| s.len()), Some(0));
        pith_bytes_retain(empty);
        assert_eq!(rc_of(empty), 2);
        pith_bytes_release(empty);
        assert_eq!(rc_of(empty), 1);
        pith_bytes_release(empty);

        let data = pith_bytes_from_slice(b"hello world");
        assert_eq!(with_bytes(data, <[u8]>::to_vec), Some(b"hello world".to_vec()));
        pith_bytes_retain(data);
        pith_bytes_retain(data);
        assert_eq!(rc_of(data), 3);
        pith_bytes_release(data);
        pith_bytes_release(data);
        assert_eq!(rc_of(data), 1);
        assert_eq!(with_bytes(data, <[u8]>::to_vec), Some(b"hello world".to_vec()));
        pith_bytes_release(data);
        // Invalid/garbage handles remain safe no-ops on the unhooked RC path.
        pith_bytes_retain(0);
        pith_bytes_retain(12345);
        pith_bytes_release(0);
        pith_bytes_release(12345);
    }
}

#[test]
fn byte_buffer_write_int_handles_extremes_growth_and_invalid_handle() {
    unsafe {
        let buf = pith_byte_buffer_with_capacity(4);
        for (val, expected) in [
            (0i64, "0"),
            (1, "1"),
            (-1, "-1"),
            (64, "64"),
            (-1234567890, "-1234567890"),
            (i64::MAX, "9223372036854775807"),
            (i64::MIN, "-9223372036854775808"),
        ] {
            pith_byte_buffer_clear(buf);
            let res = crate::ffi_util::unbox_result(pith_byte_buffer_write_int(buf, val));
            assert_eq!(res, Ok(expected.len() as i64));
            let b = pith_byte_buffer_bytes(buf);
            assert_eq!(with_bytes(b, <[u8]>::to_vec), Some(expected.as_bytes().to_vec()));
            pith_bytes_release(b);
        }
        pith_byte_buffer_free(buf);

        let bad = crate::ffi_util::unbox_result(pith_byte_buffer_write_int(0, 42));
        assert!(bad.is_err(), "invalid buffer handle must fail cleanly");
    }
}

#[test]
fn byte_buffer_write_int_matches_the_standard_formatter() {
    let mut values: Vec<i64> = (0..=10_001).collect();
    // every split point: around each power of ten, and both halves of a word
    let mut power = 1i64;
    for _ in 0..18 {
        power *= 10;
        values.extend([power - 1, power, power + 1, power + 9_999, power * 5 - 7]);
    }
    values.extend((0..10_000).map(|n| n * 10_000 + 9_999 - n));
    values.extend([1_234_567_890_123_456_789, 9_000_000_000_000_000_000, i64::MAX, i64::MIN]);
    unsafe {
        let buf = pith_byte_buffer_with_capacity(0);
        for value in values.iter().flat_map(|&v| [v, v.wrapping_neg()]) {
            pith_byte_buffer_clear(buf);
            let wrote = crate::ffi_util::unbox_result(pith_byte_buffer_write_int(buf, value));
            let text = value.to_string();
            assert_eq!(wrote, Ok(text.len() as i64), "{value}");
            let read = with_byte_buffer_vec(buf, |bytes| bytes.clone());
            assert_eq!(read, Some(text.into_bytes()), "{value}");
        }
        pith_byte_buffer_free(buf);
    }
}

/// Every byte at every place in texts of every length up to a few blocks, alone and
/// next to another escape, against the rule written out a byte at a time.
#[test]
fn byte_buffer_write_json_text_matches_a_byte_loop() {
    fn by_the_rule(text: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &b in text {
            match b {
                b'"' => out.extend(b"\\\""),
                b'\\' => out.extend(b"\\\\"),
                b'\n' => out.extend(b"\\n"),
                b'\r' => out.extend(b"\\r"),
                b'\t' => out.extend(b"\\t"),
                0..=0x1f => out.extend(format!("\\u{b:04x}").into_bytes()),
                _ => out.push(b),
            }
        }
        out
    }
    let check = |buf: i64, text: &[u8], lead: &[u8], trail: &[u8]| {
        let word = |part: &[u8]| part.iter().rev().fold(0i64, |w, &b| w << 8 | b as i64);
        let expected = [b"start", lead, &by_the_rule(text), trail].concat();
        let s = crate::pith_copy_bytes_to_cstring(text);
        // SAFETY: `buf` is live, and `s` is a string made for this call.
        unsafe {
            pith_byte_buffer_clear(buf);
            pith_byte_buffer_write_word(buf, word(b"start"), 5);
            let wrote = pith_byte_buffer_write_json_text(
                buf,
                s,
                word(lead),
                lead.len() as i64,
                word(trail),
                trail.len() as i64,
            );
            assert_eq!(wrote, expected.len() as i64 - 5, "{text:?}");
            assert_eq!(with_byte_buffer_vec(buf, |bytes| bytes.clone()), Some(expected), "{text:?}");
            crate::pith_cstring_release(s);
        }
    };
    let plain = [b'a', 0x7f, 0x80, 0xff, 0x20, b'!', b'#', b'[', b']'];
    unsafe {
        let buf = pith_byte_buffer_with_capacity(0);
        for len in 0..52usize {
            let text: Vec<u8> = (0..len).map(|i| plain[i % plain.len()]).collect();
            check(buf, &text, b"\"", b"\":");
            for at in 0..len {
                // a string cannot hold a zero byte in the middle, so start at 1
                for c in 1..=255u8 {
                    let mut one = text.clone();
                    one[at] = c;
                    check(buf, &one, b"", b"");
                }
                let mut two = text.clone();
                two[at] = 1;
                two[(at + 1) % len] = b'"';
                check(buf, &two, b",\"", b"\":true}");
            }
        }
        // growth in the middle of a text that is all escapes, from a full buffer
        for len in [1usize, 7, 8, 9, 100, 5000] {
            let tight = pith_byte_buffer_with_capacity(5);
            check(tight, &vec![1u8; len], b"12345678", b"87654321");
            pith_byte_buffer_free(tight);
        }
        assert_eq!(pith_byte_buffer_write_json_text(buf, std::ptr::null(), 34, 1, 34, 1), 2);
        assert_eq!(pith_byte_buffer_write_json_text(0, std::ptr::null(), 0, 0, 0, 0), -1);
        for bad in [-1, 9] {
            assert_eq!(pith_byte_buffer_write_json_text(buf, std::ptr::null(), 0, bad, 0, 0), -1);
            assert_eq!(pith_byte_buffer_write_json_text(buf, std::ptr::null(), 0, 0, 0, bad), -1);
        }
        pith_byte_buffer_free(buf);
    }
}

#[test]
fn bytes_index_of_from_and_byte_from_cover_edges_and_simd_paths() {
    unsafe {
        // Long haystack exercises the x86_64 packed-pair SIMD prefilter (>= 32 bytes).
        let hay = pith_bytes_from_vec(
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_needle_bbbbbbbbbbbbbbbbbbbbbbbb_needle_end".to_vec(),
        );
        let needle = pith_bytes_from_vec(b"needle".to_vec());
        let single = pith_bytes_from_vec(b"_".to_vec());
        let empty = pith_bytes_from_vec(Vec::new());
        let missing = pith_bytes_from_vec(b"absent".to_vec());

        assert_eq!(pith_bytes_index_of_from(hay, needle, 0), 33);
        assert_eq!(pith_bytes_index_of_from(hay, needle, -5), 33);
        assert_eq!(pith_bytes_index_of_from(hay, needle, 33), 33);
        assert_eq!(pith_bytes_index_of_from(hay, needle, 34), 65);
        assert_eq!(pith_bytes_index_of_from(hay, needle, 66), -1);
        assert_eq!(pith_bytes_index_of_from(hay, needle, 9999), -1);
        assert_eq!(pith_bytes_index_of_from(hay, single, 0), 32);
        assert_eq!(pith_bytes_index_of_from(hay, single, 33), 39);
        assert_eq!(pith_bytes_index_of_from(hay, empty, 0), -1);
        assert_eq!(pith_bytes_index_of_from(hay, missing, 0), -1);
        assert_eq!(pith_bytes_index_of_from(0, needle, 0), -1);
        assert_eq!(pith_bytes_index_of_from(hay, 0, 0), -1);

        assert_eq!(pith_bytes_index_of_byte_from(hay, b'_' as i64, 0), 32);
        assert_eq!(pith_bytes_index_of_byte_from(hay, b'_' as i64, -10), 32);
        assert_eq!(pith_bytes_index_of_byte_from(hay, b'_' as i64, 33), 39);
        assert_eq!(pith_bytes_index_of_byte_from(hay, b'z' as i64, 0), -1);
        assert_eq!(pith_bytes_index_of_byte_from(hay, -1, 0), -1);
        assert_eq!(pith_bytes_index_of_byte_from(hay, 256, 0), -1);
        assert_eq!(pith_bytes_index_of_byte_from(hay, b'_' as i64, 9999), -1);
        assert_eq!(pith_bytes_index_of_byte_from(0, b'_' as i64, 0), -1);

        pith_bytes_release(hay);
        pith_bytes_release(needle);
        pith_bytes_release(single);
        pith_bytes_release(empty);
        pith_bytes_release(missing);
    }
}

#[test]
fn bytes_index_of_ascii_case_from_covers_simd_edges_and_non_ascii() {
    unsafe {
        let hay = pith_bytes_from_vec(
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_NeEdLe_bbbbbbbbbbbbbbbbbbbbbbbb_NEEDLE_end_123_!".to_vec(),
        );
        let needle = pith_bytes_from_vec(b"needle".to_vec());
        let upper = pith_bytes_from_vec(b"NEEDLE".to_vec());
        let single = pith_bytes_from_vec(b"n".to_vec());
        let digit = pith_bytes_from_vec(b"123".to_vec());
        let empty = pith_bytes_from_vec(Vec::new());
        let missing = pith_bytes_from_vec(b"absent".to_vec());

        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, needle, 0), 33);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, needle, -5), 33);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, needle, 33), 33);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, needle, 34), 65);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, upper, 0), 33);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, upper, 34), 65);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, upper, 66), -1);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, single, 0), 33);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, single, 34), 65);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, single, 66), 73);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, digit, 0), 76);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, empty, 0), -1);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, missing, 0), -1);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, needle, 9999), -1);
        assert_eq!(pith_bytes_index_of_ascii_case_from(0, needle, 0), -1);
        assert_eq!(pith_bytes_index_of_ascii_case_from(hay, 0, 0), -1);

        pith_bytes_release(hay);
        pith_bytes_release(needle);
        pith_bytes_release(upper);
        pith_bytes_release(single);
        pith_bytes_release(digit);
        pith_bytes_release(empty);
        pith_bytes_release(missing);
    }
}

#[test]
fn bytes_index_of_any_from_and_count_byte_range_cover_simd_batches_and_edges() {
    unsafe {
        let hay = pith_bytes_from_vec(
            b"0123456789abcdef0123456789abcdef_hello,{world}:[1,2]\nnext\n".to_vec(),
        );
        let set2 = pith_bytes_from_vec(b",\n".to_vec());
        let set6 = pith_bytes_from_vec(b"{}[]:,".to_vec());
        let empty = pith_bytes_from_vec(Vec::new());

        assert_eq!(pith_bytes_index_of_any_from(hay, set2, 0), 38);
        assert_eq!(pith_bytes_index_of_any_from(hay, set2, -5), 38);
        assert_eq!(pith_bytes_index_of_any_from(hay, set2, 39), 49);
        assert_eq!(pith_bytes_index_of_any_from(hay, set2, 50), 52);
        assert_eq!(pith_bytes_index_of_any_from(hay, set2, 53), 57);
        assert_eq!(pith_bytes_index_of_any_from(hay, set2, 58), -1);
        assert_eq!(pith_bytes_index_of_any_from(hay, set6, 0), 38);
        assert_eq!(pith_bytes_index_of_any_from(hay, set6, 39), 39);
        assert_eq!(pith_bytes_index_of_any_from(hay, set6, 40), 45);
        assert_eq!(pith_bytes_index_of_any_from(hay, empty, 0), -1);
        assert_eq!(pith_bytes_index_of_any_from(0, set2, 0), -1);
        assert_eq!(pith_bytes_index_of_any_from(hay, 0, 0), -1);

        // Count byte across batch-flush threshold (> 255 * 64 = 16320 bytes of all matching bytes!)
        let mut big = vec![b'\n'; 20000];
        big[0] = b'a';
        big[16320] = b'b';
        big[19999] = b'c';
        let big_h = pith_bytes_from_vec(big.clone());
        assert_eq!(pith_bytes_count_byte_range(big_h, b'\n' as i64, 0, 20000), 19997);
        assert_eq!(pith_bytes_count_byte_range(big_h, b'\n' as i64, 1, 16320), 16319);
        assert_eq!(pith_bytes_count_byte_range(big_h, b'\n' as i64, -10, 99999), 19997);
        assert_eq!(pith_bytes_count_byte_range(big_h, b'\n' as i64, 100, 50), 0);
        assert_eq!(pith_bytes_count_byte_range(big_h, -1, 0, 20000), 0);
        assert_eq!(pith_bytes_count_byte_range(big_h, 256, 0, 20000), 0);
        assert_eq!(pith_bytes_count_byte_range(0, b'\n' as i64, 0, 10), 0);

        // Verify every length 0..140 and SSE2 parity.
        let pattern: Vec<u8> = (0..140).map(|i| if i % 3 == 0 { b'\n' } else { b'x' }).collect();
        for len in 0..=140 {
            let expected = pattern[..len].iter().filter(|&&b| b == b'\n').count() as i64;
            let h = pith_bytes_from_slice(&pattern[..len]);
            assert_eq!(pith_bytes_count_byte_range(h, b'\n' as i64, 0, len as i64), expected);
            #[cfg(target_arch = "x86_64")]
            if len >= 16 {
                assert_eq!(
                    count_byte_sse2(&pattern[..len], b'\n') as i64,
                    expected,
                    "sse2 count len={len}"
                );
            }
            pith_bytes_release(h);
        }

        pith_bytes_release(big_h);
        pith_bytes_release(hay);
        pith_bytes_release(set2);
        pith_bytes_release(set6);
        pith_bytes_release(empty);
    }
}

#[test]
fn bytes_mask16_ops_and_trailing_zeros_cover_edges_and_unaligned_offsets() {
    assert_eq!(crate::pith_int_trailing_zeros(0), 64);
    assert_eq!(crate::pith_int_trailing_zeros(1), 0);
    assert_eq!(crate::pith_int_trailing_zeros(2), 1);
    assert_eq!(crate::pith_int_trailing_zeros(1 << 15), 15);
    assert_eq!(crate::pith_int_trailing_zeros(i64::MIN), 63);
    assert_eq!(crate::pith_int_trailing_zeros(-1), 0);

    unsafe {
        // Exact 16-byte buffer
        let exact16 = pith_bytes_from_slice(b"a,b\n\"\\c\x00\x1f \x7f\x80\xff,a\n");
        assert_eq!(pith_bytes_mask_eq16(exact16, 0, b',' as i64), (1 << 1) | (1 << 13));
        assert_eq!(pith_bytes_mask_eq16(exact16, 0, b'\n' as i64), (1 << 3) | (1 << 15));
        assert_eq!(pith_bytes_mask_eq16(exact16, 0, 0), 1 << 7);
        assert_eq!(pith_bytes_mask_eq16(exact16, 0, 255), 1 << 12);
        assert_eq!(pith_bytes_mask_eq16(exact16, 0, -1), 0);
        assert_eq!(pith_bytes_mask_eq16(exact16, 0, 256), 0);
        assert_eq!(pith_bytes_mask_eq16(exact16, 1, b',' as i64), 0);
        assert_eq!(pith_bytes_mask_eq16(exact16, -1, b',' as i64), 0);
        assert_eq!(pith_bytes_mask_eq16(0, 0, b',' as i64), 0);
        assert_eq!(pith_bytes_mask_eq16(12345, 0, b',' as i64), 0);

        // The same for an address, here one that isn't aligned
        let raw = b"--a,b\n\"\\c\x00\x1f \x7f\x80\xff,a\n-";
        let start = raw.as_ptr() as i64 + 2;
        assert_eq!(pith_mask_eq16(start, b',' as i64), (1 << 1) | (1 << 13));
        assert_eq!(pith_mask_eq16(start, 255), 1 << 12);
        assert_eq!(pith_mask_eq16(start, b'-' as i64), 0);

        // Short 15-byte buffer: always 0 even for bound >= 256
        let short15 = pith_bytes_from_slice(b"0123456789abcde");
        assert_eq!(pith_bytes_mask_eq16(short15, 0, b'0' as i64), 0);
        assert_eq!(pith_bytes_mask_any4_16(short15, 0, b'0' as i64, b'1' as i64, b'2' as i64, b'3' as i64), 0);
        assert_eq!(pith_bytes_mask_lt16(short15, 0, 256), 0);
        assert_eq!(pith_bytes_mask_lt16(short15, 0, 128), 0);

        // mask_any4_16 including out-of-range arguments (which simply never match a u8)
        assert_eq!(
            pith_bytes_mask_any4_16(exact16, 0, b',' as i64, b'\n' as i64, b'"' as i64, b'\\' as i64),
            (1 << 1) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 13) | (1 << 15)
        );
        assert_eq!(
            pith_bytes_mask_any4_16(exact16, 0, b',' as i64, 256, -1, b'a' as i64),
            (1 << 0) | (1 << 1) | (1 << 13) | (1 << 14)
        );
        assert_eq!(pith_bytes_mask_any4_16(exact16, 0, -5, 256, 300, i64::MAX), 0);
        assert_eq!(pith_bytes_mask_any4_16(exact16, 1, b',' as i64, b'a' as i64, b'b' as i64, b'c' as i64), 0);
        assert_eq!(pith_bytes_mask_any4_16(exact16, -1, b'a' as i64, b'a' as i64, b'a' as i64, b'a' as i64), 0);
        assert_eq!(pith_bytes_mask_any4_16(0, 0, b'a' as i64, b'b' as i64, b'c' as i64, b'd' as i64), 0);

        // mask_lt16 bounds: -1, 0, 1, 32, 128, 255, 256, 1000
        // exact16 bytes:
        //  0:'a'(97), 1:','(44), 2:'b'(98), 3:'\n'(10), 4:'"'(34), 5:'\\'(92),
        //  6:'c'(99), 7:0x00, 8:0x1f(31), 9:' '(32), 10:0x7f(127), 11:0x80(128),
        // 12:0xff(255), 13:','(44), 14:'a'(97), 15:'\n'(10)
        assert_eq!(pith_bytes_mask_lt16(exact16, 0, -1), 0);
        assert_eq!(pith_bytes_mask_lt16(exact16, 0, 0), 0);
        assert_eq!(pith_bytes_mask_lt16(exact16, 0, 1), 1 << 7);
        assert_eq!(
            pith_bytes_mask_lt16(exact16, 0, 32),
            (1 << 3) | (1 << 7) | (1 << 8) | (1 << 15)
        );
        assert_eq!(
            pith_bytes_mask_lt16(exact16, 0, 255),
            0xFFFF & !(1 << 12)
        );
        assert_eq!(pith_bytes_mask_lt16(exact16, 0, 256), 0xFFFF);
        assert_eq!(pith_bytes_mask_lt16(exact16, 0, 1000), 0xFFFF);
        assert_eq!(pith_bytes_mask_lt16(exact16, 1, 256), 0);
        assert_eq!(pith_bytes_mask_lt16(exact16, -1, 256), 0);
        assert_eq!(pith_bytes_mask_lt16(0, 0, 256), 0);
        assert_eq!(pith_bytes_mask_lt16(12345, 0, 256), 0);

        // Unaligned offsets across a 37-byte buffer including exact end off + 16 == len
        let buf: Vec<u8> = (0u8..37u8).map(|i| i.wrapping_mul(17)).collect();
        let h = pith_bytes_from_slice(&buf);
        for off in 0..=22i64 {
            let expected_eq = if (off as usize) + 16 <= buf.len() {
                let mut m = 0i64;
                for j in 0..16 {
                    if buf[off as usize + j] == buf[off as usize + 5] {
                        m |= 1i64 << j;
                    }
                }
                m
            } else {
                0
            };
            let target = if (off as usize) + 16 <= buf.len() {
                buf[off as usize + 5] as i64
            } else {
                0
            };
            assert_eq!(pith_bytes_mask_eq16(h, off, target), expected_eq, "off={off}");

            let expected_lt = if (off as usize) + 16 <= buf.len() {
                let mut m = 0i64;
                for j in 0..16 {
                    if buf[off as usize + j] < 100 {
                        m |= 1i64 << j;
                    }
                }
                m
            } else {
                0
            };
            assert_eq!(pith_bytes_mask_lt16(h, off, 100), expected_lt, "lt off={off}");
        }

        pith_bytes_release(exact16);
        pith_bytes_release(short15);
        pith_bytes_release(h);
    }
}
