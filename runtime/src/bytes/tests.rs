use super::ops::*;
use super::*;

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

#[test]
fn a_small_storage_goes_to_a_later_buffer() {
    // the pool belongs to the thread, so that no other test takes from it
    std::thread::spawn(|| unsafe {
        while !pith_storage_take().is_null() {}
        let sized = |size: usize| libc::malloc(size).cast::<u8>();
        let (small, most, large) = (
            sized(64),
            sized(STORAGE_POOL_MAX as usize),
            sized((STORAGE_POOL_MAX + 1) as usize),
        );
        pith_storage_keep(small, 64);
        pith_storage_keep(most, STORAGE_POOL_MAX);
        pith_storage_keep(large, STORAGE_POOL_MAX + 1);
        // the last one first, each with its size, and the large one is gone
        for (storage, size) in [(most, STORAGE_POOL_MAX), (small, 64)] {
            let taken = pith_storage_take();
            assert_eq!(taken, storage);
            assert_eq!(taken.cast::<i64>().read_unaligned(), size);
            libc::free(taken.cast());
        }
        assert!(pith_storage_take().is_null());
    })
    .join()
    .unwrap();
}

#[test]
fn bytes_take_over_the_storage_of_a_buffer() {
    unsafe {
        let storage = libc::malloc(64).cast::<u8>();
        storage.copy_from(b"abc\0de".as_ptr(), 6);
        let data = pith_bytes_adopt(storage, 6, 64);
        assert_eq!(with_bytes(data, <[u8]>::to_vec).unwrap(), b"abc\0de");
        assert_eq!(pith_bytes_data_ptr(data), storage as i64);
        pith_bytes_release(data);
    }
}

#[test]
fn json_mask16_finds_what_json_escapes() {
    for byte in 0..=255u8 {
        let escaped = byte < b' ' || byte == b'"' || byte == b'\\';
        for place in 0..16 {
            let mut window = [b'a'; 16];
            window[place] = byte;
            let word = |at: usize| i64::from_le_bytes(window[at..at + 8].try_into().unwrap());
            assert_eq!(pith_json_mask16(word(0), word(8)), i64::from(escaped) << place, "{byte} at {place}");
        }
    }
    assert_eq!(pith_json_mask16(0, 0), 0xffff);
    assert_eq!(pith_known_length(c"text".as_ptr().cast()), -1);
}

fn owner_of(handle: i64) -> i64 {
    unsafe { with_bytes_obj(handle, |b| b.owner).unwrap_or(-1) }
}

fn backing_cap_of(handle: i64) -> usize {
    unsafe { with_bytes_obj(handle, |b| b.data.capacity()).unwrap_or(usize::MAX) }
}

#[test]
fn large_sub_slices_share_backing_memory_zero_copy() {
    unsafe {
        let len = 256 * 1024usize;
        let payload: Vec<u8> = (0..len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let parent = pith_bytes_from_vec(payload.clone());
        let parent_ptr = pith_bytes_data_ptr(parent);
        assert_eq!(owner_of(parent), 0);
        assert_eq!(rc_of(parent), 1);

        let sub16 = pith_bytes_slice(parent, 4096, 4096 + 16 * 1024);
        assert_ne!(sub16, parent);
        assert_eq!(pith_bytes_data_ptr(sub16), parent_ptr + 4096);
        assert_eq!(pith_bytes_len(sub16), 16 * 1024);
        assert_eq!(owner_of(sub16), parent);
        assert_eq!(backing_cap_of(sub16), 0);
        assert_eq!(rc_of(parent), 2);
        assert_eq!(rc_of(sub16), 1);
        assert_eq!(
            with_bytes(sub16, <[u8]>::to_vec).unwrap(),
            payload[4096..4096 + 16 * 1024]
        );

        let sub64 = pith_bytes_slice(parent, 65536, 131072);
        assert_ne!(sub64, parent);
        assert_eq!(pith_bytes_data_ptr(sub64), parent_ptr + 65536);
        assert_eq!(pith_bytes_len(sub64), 65536);
        assert_eq!(owner_of(sub64), parent);
        assert_eq!(rc_of(parent), 3);
        assert_eq!(
            with_bytes(sub64, <[u8]>::to_vec).unwrap(),
            payload[65536..131072]
        );

        // Child-first release drops parent rc back to 1.
        pith_bytes_release(sub16);
        assert_eq!(rc_of(parent), 2);
        pith_bytes_release(sub64);
        assert_eq!(rc_of(parent), 1);
        assert_eq!(with_bytes(parent, <[u8]>::to_vec).unwrap(), payload);
        pith_bytes_release(parent);
    }
}

#[test]
fn slice_of_slice_flattens_to_root_owner_and_survives_parent_and_mid_drop() {
    unsafe {
        let len = 256 * 1024usize;
        let payload: Vec<u8> = (0..len).map(|i| ((i * 13 + 3) & 0xff) as u8).collect();
        let root = pith_bytes_from_vec(payload.clone());
        let root_ptr = pith_bytes_data_ptr(root);

        let mid = pith_bytes_slice(root, 10000, 10000 + 65536);
        assert_eq!(owner_of(mid), root);
        assert_eq!(pith_bytes_data_ptr(mid), root_ptr + 10000);
        assert_eq!(rc_of(root), 2);

        // Exact full slice of a view retains the view itself.
        let same_mid = pith_bytes_slice(mid, 0, 65536);
        assert_eq!(same_mid, mid);
        assert_eq!(rc_of(mid), 2);
        assert_eq!(rc_of(root), 2);
        pith_bytes_release(same_mid);
        assert_eq!(rc_of(mid), 1);

        // Grandchild slice flattens `owner` directly to `root`, not `mid`.
        let leaf = pith_bytes_slice(mid, 2048, 2048 + 16384);
        assert_ne!(leaf, mid);
        assert_eq!(owner_of(leaf), root);
        assert_eq!(pith_bytes_data_ptr(leaf), root_ptr + 12048);
        assert_eq!(rc_of(root), 3);
        assert_eq!(rc_of(mid), 1);

        // Release both `mid` and `root` before `leaf`: `leaf` stays valid and readable.
        pith_bytes_release(mid);
        assert_eq!(rc_of(root), 2);
        pith_bytes_release(root);
        assert_eq!(rc_of(root), 1);
        assert_eq!(
            with_bytes(leaf, <[u8]>::to_vec).unwrap(),
            payload[12048..12048 + 16384]
        );

        // Releasing `leaf` now drops `root` as well.
        pith_bytes_release(leaf);
    }
}

#[test]
fn small_and_high_pin_ratio_slices_copy_instead_of_pinning() {
    unsafe {
        // 4 KiB buffer: 255 bytes copies, 256 bytes shares (4096 <= 256 * 32).
        let buf4k = pith_bytes_from_vec(vec![0x5a; 4096]);
        let p4k = pith_bytes_data_ptr(buf4k);

        let s255 = pith_bytes_slice(buf4k, 10, 265);
        assert_eq!(owner_of(s255), 0);
        assert_ne!(pith_bytes_data_ptr(s255), p4k + 10);
        assert_eq!(rc_of(buf4k), 1);
        assert_eq!(pith_bytes_len(s255), 255);
        pith_bytes_release(s255);

        let s256 = pith_bytes_slice(buf4k, 10, 266);
        assert_eq!(owner_of(s256), buf4k);
        assert_eq!(pith_bytes_data_ptr(s256), p4k + 10);
        assert_eq!(rc_of(buf4k), 2);
        pith_bytes_release(s256);
        assert_eq!(rc_of(buf4k), 1);
        pith_bytes_release(buf4k);

        // 64 KiB buffer: 512 B (512*32 = 16 KiB < 64 KiB) and 2047 B copy; 2048 B shares.
        let buf64k = pith_bytes_from_vec(vec![0xa5; 65536]);
        let p64k = pith_bytes_data_ptr(buf64k);

        let s512 = pith_bytes_slice(buf64k, 100, 612);
        assert_eq!(owner_of(s512), 0);
        assert_ne!(pith_bytes_data_ptr(s512), p64k + 100);
        assert_eq!(rc_of(buf64k), 1);
        pith_bytes_release(s512);

        let s2047 = pith_bytes_slice(buf64k, 100, 2147);
        assert_eq!(owner_of(s2047), 0);
        assert_ne!(pith_bytes_data_ptr(s2047), p64k + 100);
        assert_eq!(rc_of(buf64k), 1);
        pith_bytes_release(s2047);

        let s2048 = pith_bytes_slice(buf64k, 100, 2148);
        assert_eq!(owner_of(s2048), buf64k);
        assert_eq!(pith_bytes_data_ptr(s2048), p64k + 100);
        assert_eq!(rc_of(buf64k), 2);
        pith_bytes_release(s2048);

        // Empty and inverted slices from a large buffer do not pin it.
        let empty1 = pith_bytes_slice(buf64k, 500, 500);
        let empty2 = pith_bytes_slice(buf64k, 900, 100);
        assert_eq!(pith_bytes_len(empty1), 0);
        assert_eq!(pith_bytes_len(empty2), 0);
        assert_eq!(owner_of(empty1), 0);
        assert_eq!(owner_of(empty2), 0);
        assert_eq!(rc_of(buf64k), 1);
        pith_bytes_release(empty1);
        pith_bytes_release(empty2);
        pith_bytes_release(buf64k);

        // Pin ratio on a slice-of-slice checks the root's capacity, not the mid slice's length.
        let root256k = pith_bytes_from_vec(vec![0x3c; 262144]);
        let mid16k = pith_bytes_slice(root256k, 0, 16384);
        assert_eq!(owner_of(mid16k), root256k);
        let tiny_from_mid = pith_bytes_slice(mid16k, 100, 612);
        assert_eq!(owner_of(tiny_from_mid), 0);
        assert_eq!(rc_of(root256k), 2);
        pith_bytes_release(tiny_from_mid);
        pith_bytes_release(mid16k);
        pith_bytes_release(root256k);
    }
}

#[test]
fn pooled_shell_turned_into_view_drops_leftover_vec_capacity() {
    // Run on a fresh thread so the shell pool starts empty and deterministic.
    std::thread::spawn(|| unsafe {
        let small = pith_bytes_from_slice(&[1u8; 128]);
        assert!(backing_cap_of(small) >= 128);
        pith_bytes_release(small);

        let big = pith_bytes_from_vec(vec![7u8; 65536]);
        let view = pith_bytes_slice(big, 1024, 1024 + 8192);
        assert_eq!(owner_of(view), big);
        assert_eq!(backing_cap_of(view), 0);
        pith_bytes_release(view);
        pith_bytes_release(big);
    })
    .join()
    .unwrap();
}

#[test]
fn multithreaded_slice_retain_release_stress() {
    unsafe {
        let len = 128 * 1024usize;
        let payload: Vec<u8> = (0..len).map(|i| ((i * 29 + 11) & 0xff) as u8).collect();
        let root = pith_bytes_from_vec(payload.clone());
        let expected = std::sync::Arc::new(payload);

        let threads: Vec<_> = (0..8)
            .map(|tid| {
                pith_bytes_retain(root);
                let exp = std::sync::Arc::clone(&expected);
                std::thread::spawn(move || {
                    for iter in 0..2000usize {
                        let start = ((tid * 4096 + iter * 137) % (len - 16384)) as i64;
                        let slen = match iter % 4 {
                            0 => 16384i64,
                            1 => 4096i64,
                            2 => 200i64,
                            _ => 0i64,
                        };
                        let s1 = pith_bytes_slice(root, start, start + slen);
                        if slen >= 4096 {
                            let s2 = pith_bytes_slice(s1, 512, 512 + 2048);
                            let got = with_bytes(s2, |b| {
                                (b.len(), b[0], b[b.len() - 1])
                            })
                            .unwrap();
                            let off = (start + 512) as usize;
                            assert_eq!(got, (2048, exp[off], exp[off + 2047]));
                            if iter % 2 == 0 {
                                pith_bytes_release(s1);
                                pith_bytes_release(s2);
                            } else {
                                pith_bytes_release(s2);
                                pith_bytes_release(s1);
                            }
                        } else {
                            let got_len = pith_bytes_len(s1);
                            assert_eq!(got_len, slen);
                            pith_bytes_release(s1);
                        }
                    }
                    pith_bytes_release(root);
                })
            })
            .collect();

        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(rc_of(root), 1);
        assert_eq!(with_bytes(root, <[u8]>::to_vec).unwrap(), *expected);
        pith_bytes_release(root);
    }
}

#[test]
fn simd_popcount_matches_scalar_across_lengths_and_alignments() {
    unsafe {
        assert_eq!(pith_bytes_popcount_ptr(std::ptr::null(), 10), 0);
        let dummy = [0xffu8; 8];
        assert_eq!(pith_bytes_popcount_ptr(dummy.as_ptr(), 0), 0);
        assert_eq!(pith_bytes_popcount_ptr(dummy.as_ptr(), -5), 0);

        let buf: Vec<u8> = (0..1088)
            .map(|i| ((i * 73 + (i >> 3) * 19 + 5) & 0xff) as u8)
            .collect();

        for align in 0..32usize {
            let max_len = if align == 0 { 1056 } else { 320 };
            for len in 0..=max_len {
                let slice = &buf[align..align + len];
                let expected: i64 = slice.iter().map(|b| b.count_ones() as i64).sum();
                assert_eq!(
                    pith_bytes_popcount_ptr(slice.as_ptr(), len as i64),
                    expected,
                    "dispatch popcount align={align} len={len}"
                );
                assert_eq!(
                    super::simd::popcount_scalar(slice.as_ptr(), len) as i64,
                    expected,
                    "scalar popcount align={align} len={len}"
                );
                #[cfg(target_arch = "x86_64")]
                {
                    if std::arch::is_x86_feature_detected!("avx2") {
                        assert_eq!(
                            super::simd::popcount_avx2(slice.as_ptr(), len) as i64,
                            expected,
                            "avx2 popcount align={align} len={len}"
                        );
                    }
                    if std::arch::is_x86_feature_detected!("popcnt") {
                        assert_eq!(
                            super::simd::popcount_x86_popcnt(slice.as_ptr(), len) as i64,
                            expected,
                            "popcnt popcount align={align} len={len}"
                        );
                    }
                }
            }
        }

        // All-ones and all-zeros 12 KiB buffers (tests Harley-Seal saturation and weight shifts).
        let ones = vec![0xffu8; 12288];
        let zeros = vec![0x00u8; 12288];
        assert_eq!(pith_bytes_popcount_ptr(ones.as_ptr(), 12288), 12288 * 8);
        assert_eq!(pith_bytes_popcount_ptr(zeros.as_ptr(), 12288), 0);
    }
}

#[test]
fn simd_bitops_and_max_u8_match_reference_and_support_aliasing() {
    use super::simd::{BITOP_AND, BITOP_MAX_U8, BITOP_NOT, BITOP_OR, BITOP_XOR};

    unsafe {
        // Null and non-positive lengths are safe no-ops.
        let mut guard = [0x42u8; 8];
        pith_bytes_bitop_ptr(BITOP_AND, std::ptr::null_mut(), guard.as_ptr(), guard.as_ptr(), 8);
        pith_bytes_bitop_ptr(BITOP_AND, guard.as_mut_ptr(), std::ptr::null(), guard.as_ptr(), 8);
        pith_bytes_bitop_ptr(BITOP_AND, guard.as_mut_ptr(), guard.as_ptr(), std::ptr::null(), 8);
        pith_bytes_bitop_ptr(BITOP_AND, guard.as_mut_ptr(), guard.as_ptr(), guard.as_ptr(), 0);
        pith_bytes_bitop_ptr(BITOP_AND, guard.as_mut_ptr(), guard.as_ptr(), guard.as_ptr(), -1);
        pith_bytes_bitop_ptr(99, guard.as_mut_ptr(), guard.as_ptr(), guard.as_ptr(), 8);
        assert_eq!(guard, [0x42u8; 8]);

        let a_full: Vec<u8> = (0..600).map(|i| ((i * 53 + 17) & 0xff) as u8).collect();
        let b_full: Vec<u8> = (0..600).map(|i| ((i * 97 + 131) & 0xff) as u8).collect();

        let lengths = [
            0usize, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 47, 48, 63, 64, 65, 95, 127, 128,
            129, 255, 256, 257, 513,
        ];
        for &len in &lengths {
            for off in [0usize, 1, 7, 15] {
                let a = &a_full[off..off + len];
                let b = &b_full[off..off + len];
                for op in [BITOP_AND, BITOP_OR, BITOP_XOR, BITOP_NOT, BITOP_MAX_U8] {
                    let expected: Vec<u8> = (0..len)
                        .map(|i| match op {
                            BITOP_AND => a[i] & b[i],
                            BITOP_OR => a[i] | b[i],
                            BITOP_XOR => a[i] ^ b[i],
                            BITOP_NOT => !a[i],
                            BITOP_MAX_U8 => a[i].max(b[i]),
                            _ => a[i],
                        })
                        .collect();

                    let b_ptr = if op == BITOP_NOT { std::ptr::null() } else { b.as_ptr() };

                    // Out-of-place dispatch.
                    let mut out = vec![0xccu8; len];
                    pith_bytes_bitop_ptr(op, out.as_mut_ptr(), a.as_ptr(), b_ptr, len as i64);
                    assert_eq!(out, expected, "out-of-place op={op} len={len} off={off}");

                    // In-place aliasing: dst == a.
                    let mut inplace_a = a.to_vec();
                    pith_bytes_bitop_ptr(
                        op,
                        inplace_a.as_mut_ptr(),
                        inplace_a.as_ptr(),
                        b_ptr,
                        len as i64,
                    );
                    assert_eq!(inplace_a, expected, "dst==a op={op} len={len} off={off}");

                    // In-place aliasing: dst == b (binary ops).
                    if op != BITOP_NOT {
                        let mut inplace_b = b.to_vec();
                        pith_bytes_bitop_ptr(
                            op,
                            inplace_b.as_mut_ptr(),
                            a.as_ptr(),
                            inplace_b.as_ptr(),
                            len as i64,
                        );
                        assert_eq!(inplace_b, expected, "dst==b op={op} len={len} off={off}");

                        // Self-aliasing: dst == a == b.
                        let mut self_alias = a.to_vec();
                        let self_expected: Vec<u8> = a
                            .iter()
                            .map(|&x| match op {
                                BITOP_AND | BITOP_OR | BITOP_MAX_U8 => x,
                                BITOP_XOR => 0,
                                _ => x,
                            })
                            .collect();
                        pith_bytes_bitop_ptr(
                            op,
                            self_alias.as_mut_ptr(),
                            self_alias.as_ptr(),
                            self_alias.as_ptr(),
                            len as i64,
                        );
                        assert_eq!(
                            self_alias, self_expected,
                            "dst==a==b op={op} len={len} off={off}"
                        );
                    }

                    // Explicitly test scalar fallback parity too.
                    let mut scalar_out = vec![0x99u8; len];
                    match op {
                        BITOP_AND => super::simd::bitop_scalar::<BITOP_AND>(
                            scalar_out.as_mut_ptr(),
                            a.as_ptr(),
                            b_ptr,
                            len,
                        ),
                        BITOP_OR => super::simd::bitop_scalar::<BITOP_OR>(
                            scalar_out.as_mut_ptr(),
                            a.as_ptr(),
                            b_ptr,
                            len,
                        ),
                        BITOP_XOR => super::simd::bitop_scalar::<BITOP_XOR>(
                            scalar_out.as_mut_ptr(),
                            a.as_ptr(),
                            b_ptr,
                            len,
                        ),
                        BITOP_NOT => super::simd::bitop_scalar::<BITOP_NOT>(
                            scalar_out.as_mut_ptr(),
                            a.as_ptr(),
                            b_ptr,
                            len,
                        ),
                        BITOP_MAX_U8 => super::simd::bitop_scalar::<BITOP_MAX_U8>(
                            scalar_out.as_mut_ptr(),
                            a.as_ptr(),
                            b_ptr,
                            len,
                        ),
                        _ => {}
                    }
                    assert_eq!(scalar_out, expected, "scalar op={op} len={len} off={off}");
                }
            }
        }

        // Unsigned edge values for MAX_U8: 0x7f vs 0x80 vs 0xff vs 0x00 across 12 KiB.
        let mut hll_a = vec![0u8; 12288];
        let mut hll_b = vec![0u8; 12288];
        for i in 0..12288 {
            hll_a[i] = match i % 4 {
                0 => 0x7f,
                1 => 0x80,
                2 => 0x00,
                _ => 0xff,
            };
            hll_b[i] = match i % 4 {
                0 => 0x80,
                1 => 0x7f,
                2 => 0xfe,
                _ => 0x01,
            };
        }
        pith_bytes_bitop_ptr(
            BITOP_MAX_U8,
            hll_a.as_mut_ptr(),
            hll_a.as_ptr(),
            hll_b.as_ptr(),
            12288,
        );
        for (i, &v) in hll_a.iter().enumerate() {
            let want = match i % 4 {
                0 | 1 => 0x80,
                2 => 0xfe,
                _ => 0xff,
            };
            assert_eq!(v, want, "unsigned max_u8 at {i}");
        }
    }
}
