use super::env::*;
use super::handles::*;
use super::ops::*;
use super::walk::*;
use std::sync::atomic::Ordering;
use crate::ffi_util::unbox_result;
use std::ffi::CString;
use std::io::Read;
use std::sync::atomic::AtomicU32;

/// a scratch path unique to the calling test, cleaned up when the returned
/// value drops. tests run in one process, so a shared name would race.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pith-host-fs-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        Scratch(std::env::temp_dir().join(name))
    }

    fn cstr(&self) -> CString {
        CString::new(self.0.to_str().unwrap()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cstring(text: &str) -> CString {
    CString::new(text).unwrap()
}

#[test]
fn invalid_file_paths_return_safe_defaults() {
    let invalid = [0xffu8, 0x00];
    let ptr = invalid.as_ptr() as *const i8;

    unsafe {
        assert_eq!(pith_os_chdir(ptr), 0);
        assert_eq!(pith_remove_tree(ptr), 0);
        assert!(unbox_result(pith_file_open_read(ptr)).is_err());
    }
}

#[test]
fn listing_a_directory_names_its_entries() {
    let scratch = Scratch::new("listing");
    std::fs::create_dir(&scratch.0).unwrap();
    std::fs::write(scratch.0.join("one.txt"), b"1").unwrap();
    std::fs::write(scratch.0.join("two.txt"), b"2").unwrap();

    let mut names = list_dir_at(scratch.0.to_str().unwrap()).expect("directory should read");
    names.sort();
    assert_eq!(names, vec!["one.txt", "two.txt"]);
    assert!(list_dir_at(&format!("{}/nope", scratch.0.display())).is_none());
}

#[test]
fn a_listed_name_has_one_owner() {
    let scratch = Scratch::new("owners");
    std::fs::create_dir(&scratch.0).unwrap();
    std::fs::write(scratch.0.join("a.txt"), b"1").unwrap();
    std::fs::write(scratch.0.join("b.txt"), b"2").unwrap();
    let path = CString::new(scratch.0.to_str().unwrap()).unwrap();
    unsafe {
        let handle = pith_list_dir(path.as_ptr());
        let list = crate::collections::list::PithList { ptr: handle as *mut () };
        for i in 0..2 {
            let name = crate::collections::list::pith_list_get_value(list, i) as *const i8;
            // the list's count and nothing else: a second one is a leak
            assert_eq!(crate::runtime_core::cstring_refcount_for_tests(name), Some(1));
        }
        crate::collections::list::pith_list_release_handle(handle);
    }
}

#[test]
fn removing_a_tree_takes_its_contents_with_it() {
    let scratch = Scratch::new("tree");
    std::fs::create_dir_all(scratch.0.join("nested")).unwrap();
    std::fs::write(scratch.0.join("nested/file.txt"), b"x").unwrap();

    let path = scratch.cstr();
    unsafe {
        assert_eq!(pith_remove_tree(path.as_ptr()), 1);
        // a second removal has nothing to do and says so.
        assert_eq!(pith_remove_tree(path.as_ptr()), 0);
    }
}

#[test]
fn a_name_that_is_not_utf8_is_listed() {
    use std::os::unix::ffi::OsStrExt;
    let dir = Scratch::new("non-utf8");
    std::fs::create_dir_all(&dir.0).unwrap();
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    // some filesystems refuse such a name, and then there is nothing to list
    if std::fs::write(dir.0.join(name), b"x").is_ok() {
        let path = dir.0.to_str().unwrap();
        assert_eq!(list_dir_at(path).unwrap(), ["caf\u{fffd}.txt"]);
        assert_eq!(list_dir_entries_at(path, 0).unwrap(), ["F/caf\u{fffd}.txt"]);
    }
}

#[test]
fn list_dir_entries_classifies_types_sizes_symlinks_and_errors() {
    let scratch = Scratch::new("typed-list");
    std::fs::create_dir(&scratch.0).unwrap();
    std::fs::create_dir(scratch.0.join("sub")).unwrap();
    std::fs::write(scratch.0.join("hello.txt"), b"hello").unwrap();
    std::os::unix::fs::symlink(scratch.0.join("sub"), scratch.0.join("link_dir")).unwrap();
    std::os::unix::fs::symlink(scratch.0.join("missing"), scratch.0.join("broken")).unwrap();

    let dir_str = scratch.0.to_str().unwrap();

    // No-size, follow symlinks: dirs are D/, regular files are F/, broken symlink skipped.
    let mut follow_no_size = list_dir_entries_at(dir_str, LIST_DIR_FOLLOW_SYMLINKS).unwrap();
    follow_no_size.sort();
    assert_eq!(follow_no_size, vec!["D/link_dir", "D/sub", "F/hello.txt"]);

    // With-size, follow symlinks: files carry byte length.
    let mut follow_with_size =
        list_dir_entries_at(dir_str, LIST_DIR_WITH_SIZE | LIST_DIR_FOLLOW_SYMLINKS).unwrap();
    follow_with_size.sort();
    assert_eq!(follow_with_size, vec!["D/link_dir", "D/sub", "F5/hello.txt"]);

    // No-follow: symlink to dir stays L/ instead of D/ (avoids cycles/double-counting).
    let mut nofollow = list_dir_entries_at(dir_str, 0).unwrap();
    nofollow.sort();
    assert_eq!(nofollow, vec!["D/sub", "F/hello.txt", "L/broken", "L/link_dir"]);

    // Skip symlinks: only real directories and regular files are returned.
    let mut skip_links = list_dir_entries_at(dir_str, LIST_DIR_SKIP_SYMLINKS).unwrap();
    skip_links.sort();
    assert_eq!(skip_links, vec!["D/sub", "F/hello.txt"]);

    // Missing path returns None -> C API returns 1-element list with "" sentinel.
    let missing = CString::new(format!("{}/nope", scratch.0.display())).unwrap();
    unsafe {
        let handle = pith_list_dir_entries(missing.as_ptr(), 0);
        let list = crate::collections::list::PithList { ptr: handle as *mut () };
        assert_eq!(crate::collections::list::pith_list_len(list), 1);
        let elem = crate::collections::list::pith_list_get_value(list, 0) as *const i8;
        assert_eq!(std::ffi::CStr::from_ptr(elem).to_str().unwrap(), "");
        crate::collections::list::pith_list_release_handle(handle);
    }

    // Ownership check: each returned string has refcount 1.
    let path = scratch.cstr();
    unsafe {
        let handle = pith_list_dir_entries(path.as_ptr(), LIST_DIR_WITH_SIZE);
        let list = crate::collections::list::PithList { ptr: handle as *mut () };
        let n = crate::collections::list::pith_list_len(list);
        assert_eq!(n, 4);
        for i in 0..n {
            let item = crate::collections::list::pith_list_get_value(list, i) as *const i8;
            assert_eq!(crate::runtime_core::cstring_refcount_for_tests(item), Some(1));
        }
        crate::collections::list::pith_list_release_handle(handle);
    }
}

#[test]
fn read_file_bytes_batch_and_range_cover_edges_and_ownership() {
    let scratch = Scratch::new("batch-range");
    std::fs::create_dir(&scratch.0).unwrap();
    let f1 = scratch.0.join("one.txt");
    let f2 = scratch.0.join("two.txt");
    let missing = scratch.0.join("missing.txt");
    let subdir = scratch.0.join("sub");
    std::fs::create_dir(&subdir).unwrap();
    std::fs::write(&f1, b"alpha\nbeta\ngamma\n").unwrap();
    std::fs::write(&f2, b"second-file").unwrap();

    // Batch read: regular files return Bytes, missing/dirs return empty Bytes,
    // all in positional correspondence with the input path list.
    unsafe {
        let paths = crate::collections::list::pith_list_new(8, 1);
        for p in [&f1, &missing, &subdir, &f2] {
            let cs = crate::pith_copy_bytes_to_cstring(p.to_str().unwrap().as_bytes());
            crate::collections::list::pith_list_push_value_owned(paths, cs as i64);
        }
        let res_handle = pith_read_file_bytes_batch(paths.ptr as i64);
        assert_ne!(res_handle, 0);
        let res_list = crate::collections::list::PithList { ptr: res_handle as *mut () };
        assert_eq!(crate::collections::list::pith_list_len(res_list), 4);

        let b0 = crate::collections::list::pith_list_get_value(res_list, 0);
        let b1 = crate::collections::list::pith_list_get_value(res_list, 1);
        let b2 = crate::collections::list::pith_list_get_value(res_list, 2);
        let b3 = crate::collections::list::pith_list_get_value(res_list, 3);
        assert_eq!(crate::bytes::with_bytes(b0, <[u8]>::to_vec), Some(b"alpha\nbeta\ngamma\n".to_vec()));
        assert_eq!(crate::bytes::with_bytes(b1, <[u8]>::to_vec), Some(Vec::new()));
        assert_eq!(crate::bytes::with_bytes(b2, <[u8]>::to_vec), Some(Vec::new()));
        assert_eq!(crate::bytes::with_bytes(b3, <[u8]>::to_vec), Some(b"second-file".to_vec()));

        crate::collections::list::pith_list_release_handle(res_handle);
        crate::collections::list::pith_list_release_handle(paths.ptr as i64);
        // Invalid list handle returns an empty list rather than crashing.
        let empty_handle = pith_read_file_bytes_batch(0);
        let empty_list = crate::collections::list::PithList { ptr: empty_handle as *mut () };
        assert_eq!(crate::collections::list::pith_list_len(empty_list), 0);
        crate::collections::list::pith_list_release_handle(empty_handle);
    }

    // Named pipe (FIFO) must never block open(2) in batch reads.
    let fifo = scratch.0.join("pipe.fifo");
    let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
    unsafe {
        assert_eq!(libc::mkfifo(fifo_c.as_ptr(), 0o600), 0);
        let paths = crate::collections::list::pith_list_new(8, 1);
        let cs = crate::pith_copy_bytes_to_cstring(fifo.to_str().unwrap().as_bytes());
        crate::collections::list::pith_list_push_value_owned(paths, cs as i64);
        let res_handle = pith_read_file_bytes_batch(paths.ptr as i64);
        assert_ne!(res_handle, 0);
        let res_list = crate::collections::list::PithList { ptr: res_handle as *mut () };
        assert_eq!(crate::collections::list::pith_list_len(res_list), 1);
        let b0 = crate::collections::list::pith_list_get_value(res_list, 0);
        assert_eq!(crate::bytes::with_bytes(b0, <[u8]>::to_vec), Some(Vec::new()));
        crate::collections::list::pith_list_release_handle(res_handle);
        crate::collections::list::pith_list_release_handle(paths.ptr as i64);
    }
}

fn decode_slab(raw: &[u8], with_size: bool) -> Vec<(u8, u64, String)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let kind = raw[pos];
        let name_len = u16::from_le_bytes([raw[pos + 1], raw[pos + 2]]) as usize;
        let (size, name_off) = if with_size {
            let sz = u64::from_le_bytes(raw[pos + 3..pos + 11].try_into().unwrap());
            (sz, pos + 11)
        } else {
            (0, pos + 3)
        };
        let name = std::str::from_utf8(&raw[name_off..name_off + name_len])
            .unwrap()
            .to_string();
        out.push((kind, size, name));
        pos = name_off + name_len;
    }
    out.sort();
    out
}

#[test]
fn list_dir_slab_decodes_types_sizes_symlinks_non_utf8_and_errors() {
    use std::os::unix::ffi::OsStrExt;

    let scratch = Scratch::new("dir-slab");
    std::fs::create_dir(&scratch.0).unwrap();
    std::fs::create_dir(scratch.0.join("sub")).unwrap();
    std::fs::write(scratch.0.join("hello.txt"), b"hello").unwrap();
    std::os::unix::fs::symlink(scratch.0.join("sub"), scratch.0.join("link_dir")).unwrap();
    std::os::unix::fs::symlink(scratch.0.join("hello.txt"), scratch.0.join("link_file")).unwrap();
    std::os::unix::fs::symlink(scratch.0.join("missing"), scratch.0.join("broken")).unwrap();
    let fifo = scratch.0.join("pipe.fifo");
    let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
    unsafe {
        assert_eq!(libc::mkfifo(fifo_c.as_ptr(), 0o600), 0);
    }

    let path = scratch.cstr();
    unsafe {
        // Flags 0 (nofollow, no size): FIFO skipped, symlinks stay 'L'.
        let h0 = unbox_result(pith_list_dir_slab(path.as_ptr(), 0)).unwrap();
        let raw0 = crate::bytes::with_bytes(h0, <[u8]>::to_vec).unwrap();
        crate::bytes::pith_bytes_release(h0);
        assert_eq!(
            decode_slab(&raw0, false),
            vec![
                (b'D', 0, "sub".to_string()),
                (b'F', 0, "hello.txt".to_string()),
                (b'L', 0, "broken".to_string()),
                (b'L', 0, "link_dir".to_string()),
                (b'L', 0, "link_file".to_string()),
            ]
        );

        // Flags WITH_SIZE | FOLLOW_SYMLINKS: broken link skipped, link_dir -> D, link_file -> F(5).
        let h3 = unbox_result(pith_list_dir_slab(
            path.as_ptr(),
            LIST_DIR_WITH_SIZE | LIST_DIR_FOLLOW_SYMLINKS,
        ))
        .unwrap();
        let raw3 = crate::bytes::with_bytes(h3, <[u8]>::to_vec).unwrap();
        crate::bytes::pith_bytes_release(h3);
        assert_eq!(
            decode_slab(&raw3, true),
            vec![
                (b'D', 0, "link_dir".to_string()),
                (b'D', 0, "sub".to_string()),
                (b'F', 5, "hello.txt".to_string()),
                (b'F', 5, "link_file".to_string()),
            ]
        );

        // Flags SKIP_SYMLINKS: only real dir and regular file.
        let h4 = unbox_result(pith_list_dir_slab(path.as_ptr(), LIST_DIR_SKIP_SYMLINKS)).unwrap();
        let raw4 = crate::bytes::with_bytes(h4, <[u8]>::to_vec).unwrap();
        crate::bytes::pith_bytes_release(h4);
        assert_eq!(
            decode_slab(&raw4, false),
            vec![
                (b'D', 0, "sub".to_string()),
                (b'F', 0, "hello.txt".to_string()),
            ]
        );

        // Empty directory returns empty Bytes.
        let empty_dir = scratch.0.join("empty");
        std::fs::create_dir(&empty_dir).unwrap();
        let empty_c = CString::new(empty_dir.to_str().unwrap()).unwrap();
        let he = unbox_result(pith_list_dir_slab(empty_c.as_ptr(), LIST_DIR_WITH_SIZE)).unwrap();
        assert_eq!(crate::bytes::with_bytes(he, <[u8]>::to_vec), Some(Vec::new()));
        crate::bytes::pith_bytes_release(he);

        // Missing path and non-directory return Err.
        let missing = CString::new(format!("{}/nope", scratch.0.display())).unwrap();
        let file_c = CString::new(scratch.0.join("hello.txt").to_str().unwrap()).unwrap();
        assert!(unbox_result(pith_list_dir_slab(missing.as_ptr(), 0)).is_err());
        assert!(unbox_result(pith_list_dir_slab(file_c.as_ptr(), 0)).is_err());
    }

    // Non-UTF-8 entry name gets lossy replacement without failing the listing.
    let non_utf8_dir = Scratch::new("slab-non-utf8");
    std::fs::create_dir(&non_utf8_dir.0).unwrap();
    let bad_name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    if std::fs::write(non_utf8_dir.0.join(bad_name), b"abc").is_ok() {
        let dir_c = non_utf8_dir.cstr();
        unsafe {
            let h = unbox_result(pith_list_dir_slab(dir_c.as_ptr(), LIST_DIR_WITH_SIZE)).unwrap();
            let raw = crate::bytes::with_bytes(h, <[u8]>::to_vec).unwrap();
            crate::bytes::pith_bytes_release(h);
            assert_eq!(decode_slab(&raw, true), vec![(b'F', 3, "caf\u{fffd}.txt".to_string())]);
        }
    }
}

#[test]
fn tree_usage_deduplicates_hardlinks_ignores_symlink_loops_and_reports_overflow() {
    let scratch = Scratch::new("tree-usage");
    std::fs::create_dir_all(scratch.0.join("a/b")).unwrap();
    let f1 = scratch.0.join("top.bin");
    std::fs::write(&f1, b"1234567890").unwrap(); // 10 bytes
    let f2 = scratch.0.join("a/hardlink.bin");
    std::fs::hard_link(&f1, &f2).unwrap(); // same inode -> must NOT double-count
    std::fs::write(scratch.0.join("a/b/leaf.bin"), b"abcd").unwrap(); // 4 bytes
    // Symlink cycle back to root must not recurse (counts only link apparent size).
    std::os::unix::fs::symlink(&scratch.0, scratch.0.join("a/loop")).unwrap();
    let link_size = std::fs::symlink_metadata(scratch.0.join("a/loop"))
        .unwrap()
        .len() as i64;

    let root_c = scratch.cstr();
    unsafe {
        // Full walk: 10 (deduped hardlink) + 4 + link_size.
        let total = unbox_result(pith_fs_tree_usage(root_c.as_ptr(), 128)).unwrap();
        assert_eq!(total, 14 + link_size);

        // max_depth = 0: only direct entries in root (`top.bin` = 10).
        let shallow = unbox_result(pith_fs_tree_usage(root_c.as_ptr(), 0)).unwrap();
        assert_eq!(shallow, 10);

        // Missing root returns Err.
        let missing = CString::new(format!("{}/missing", scratch.0.display())).unwrap();
        assert!(unbox_result(pith_fs_tree_usage(missing.as_ptr(), 128)).is_err());
    }

    // Sparse-file signed 64-bit overflow returns Ok(-1) when filesystem supports it.
    let sparse_dir = Scratch::new("tree-overflow");
    std::fs::create_dir(&sparse_dir.0).unwrap();
    let big = 9_223_372_036_854_775_000u64;
    let ok1 = std::fs::File::create(sparse_dir.0.join("s1"))
        .and_then(|f| f.set_len(big))
        .is_ok();
    let ok2 = std::fs::File::create(sparse_dir.0.join("s2"))
        .and_then(|f| f.set_len(big))
        .is_ok();
    if ok1 && ok2 {
        let sc = sparse_dir.cstr();
        unsafe {
            assert_eq!(unbox_result(pith_fs_tree_usage(sc.as_ptr(), 128)), Ok(-1));
        }
    }
}

#[test]
fn read_dir_files_reads_regular_entries_and_rejects_traversal_symlinks_and_fifos() {
    let parent = Scratch::new("read-dir-files-parent");
    let dir = parent.0.join("sub");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(parent.0.join("secret.txt"), b"secret").unwrap();
    std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
    std::fs::write(dir.join("b.txt"), b"beta").unwrap();
    std::fs::create_dir(dir.join("nested")).unwrap();
    std::fs::write(dir.join("nested/inner.txt"), b"inner").unwrap();
    std::os::unix::fs::symlink(parent.0.join("secret.txt"), dir.join("escape_link")).unwrap();
    let fifo = dir.join("pipe.fifo");
    let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
    unsafe {
        assert_eq!(libc::mkfifo(fifo_c.as_ptr(), 0o600), 0);
    }

    let dir_c = CString::new(dir.to_str().unwrap()).unwrap();
    let candidates = [
        "a.txt",
        "../secret.txt",
        "nested/inner.txt",
        ".",
        "..",
        "",
        "escape_link",
        "pipe.fifo",
        "nested",
        "missing.txt",
        "b.txt",
    ];
    unsafe {
        let names = crate::collections::list::pith_list_new(8, 1);
        for name in candidates {
            let cs = crate::pith_copy_bytes_to_cstring(name.as_bytes());
            crate::collections::list::pith_list_push_value_owned(names, cs as i64);
        }
        let res_handle = pith_read_dir_files(dir_c.as_ptr(), names.ptr as i64);
        let res_list = crate::collections::list::PithList { ptr: res_handle as *mut () };
        assert_eq!(
            crate::collections::list::pith_list_len(res_list),
            candidates.len() as i64
        );
        for (i, expected) in [
            b"alpha".as_slice(),
            b"",
            b"",
            b"",
            b"",
            b"",
            b"",
            b"",
            b"",
            b"",
            b"beta",
        ]
        .iter()
        .enumerate()
        {
            let h = crate::collections::list::pith_list_get_value(res_list, i as i64);
            assert_eq!(
                crate::bytes::with_bytes(h, <[u8]>::to_vec),
                Some(expected.to_vec()),
                "index {i} ({})",
                candidates[i]
            );
        }
        crate::collections::list::pith_list_release_handle(res_handle);
        crate::collections::list::pith_list_release_handle(names.ptr as i64);
    }
}

fn decode_slab_with_hardlinks(raw: &[u8]) -> Vec<(u8, u64, Option<(u64, u64)>, String)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let kind = raw[pos];
        let name_len = u16::from_le_bytes([raw[pos + 1], raw[pos + 2]]) as usize;
        let size = u64::from_le_bytes(raw[pos + 3..pos + 11].try_into().unwrap());
        let (id, name_off) = if kind == b'H' {
            let dev = u64::from_le_bytes(raw[pos + 11..pos + 19].try_into().unwrap());
            let ino = u64::from_le_bytes(raw[pos + 19..pos + 27].try_into().unwrap());
            (Some((dev, ino)), pos + 27)
        } else {
            (None, pos + 11)
        };
        let name = std::str::from_utf8(&raw[name_off..name_off + name_len])
            .unwrap()
            .to_string();
        out.push((kind, size, id, name));
        pos = name_off + name_len;
    }
    out.sort();
    out
}

#[test]
fn list_dir_slab_with_hardlinks_emits_h_records_and_keeps_unique_f() {
    use std::os::unix::fs::MetadataExt;

    let scratch = Scratch::new("slab-hardlinks");
    std::fs::create_dir(&scratch.0).unwrap();
    std::fs::create_dir(scratch.0.join("sub")).unwrap();
    let unique = scratch.0.join("unique.txt");
    let hl_a = scratch.0.join("hl_a.txt");
    let hl_b = scratch.0.join("hl_b.txt");
    std::fs::write(&unique, b"unique").unwrap();
    std::fs::write(&hl_a, b"shared-data").unwrap();
    std::fs::hard_link(&hl_a, &hl_b).unwrap();

    let hl_meta = std::fs::metadata(&hl_a).unwrap();
    let expected_id = (hl_meta.dev(), hl_meta.ino());
    let dir_c = scratch.cstr();

    unsafe {
        // Flag 9 (LIST_DIR_WITH_SIZE | LIST_DIR_WITH_HARDLINKS):
        // hardlinked files emit 'H' with (size, dev, ino), unique file stays 'F', dir stays 'D'.
        let h9 = unbox_result(pith_list_dir_slab(
            dir_c.as_ptr(),
            LIST_DIR_WITH_SIZE | LIST_DIR_WITH_HARDLINKS,
        ))
        .unwrap();
        let raw9 = crate::bytes::with_bytes(h9, <[u8]>::to_vec).unwrap();
        crate::bytes::pith_bytes_release(h9);
        assert_eq!(
            decode_slab_with_hardlinks(&raw9),
            vec![
                (b'D', 0, None, "sub".to_string()),
                (b'F', 6, None, "unique.txt".to_string()),
                (b'H', 11, Some(expected_id), "hl_a.txt".to_string()),
                (b'H', 11, Some(expected_id), "hl_b.txt".to_string()),
            ]
        );

        // Flag 8 alone (without LIST_DIR_WITH_SIZE) emits normal 3-byte records.
        let h8 = unbox_result(pith_list_dir_slab(dir_c.as_ptr(), LIST_DIR_WITH_HARDLINKS)).unwrap();
        let raw8 = crate::bytes::with_bytes(h8, <[u8]>::to_vec).unwrap();
        crate::bytes::pith_bytes_release(h8);
        assert_eq!(
            decode_slab(&raw8, false),
            vec![
                (b'D', 0, "sub".to_string()),
                (b'F', 0, "hl_a.txt".to_string()),
                (b'F', 0, "hl_b.txt".to_string()),
                (b'F', 0, "unique.txt".to_string()),
            ]
        );
    }
}

fn decode_usage_dedup_slab(raw: &[u8]) -> (i64, Vec<(u64, u64, u64)>) {
    assert!(raw.len() >= 8 && (raw.len() - 8) % 24 == 0);
    let unique_total = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let mut hardlinks = Vec::new();
    let mut pos = 8usize;
    while pos < raw.len() {
        let dev = u64::from_le_bytes(raw[pos..pos + 8].try_into().unwrap());
        let ino = u64::from_le_bytes(raw[pos + 8..pos + 16].try_into().unwrap());
        let size = u64::from_le_bytes(raw[pos + 16..pos + 24].try_into().unwrap());
        hardlinks.push((dev, ino, size));
        pos += 24;
    }
    hardlinks.sort();
    (unique_total, hardlinks)
}

#[test]
fn tree_usage_dedup_separates_unique_and_hardlinks_including_symlinks() {
    use std::os::unix::fs::MetadataExt;

    let scratch = Scratch::new("tree-usage-dedup");
    std::fs::create_dir_all(scratch.0.join("sub")).unwrap();
    let unique = scratch.0.join("unique.bin");
    let hl1 = scratch.0.join("hl1.bin");
    let hl2 = scratch.0.join("sub/hl2.bin");
    std::fs::write(&unique, b"12345").unwrap(); // 5 bytes
    std::fs::write(&hl1, b"abcdefghij").unwrap(); // 10 bytes
    std::fs::hard_link(&hl1, &hl2).unwrap();

    let hl_meta = std::fs::metadata(&hl1).unwrap();
    let hl_rec = (hl_meta.dev(), hl_meta.ino(), 10u64);

    let sym1 = scratch.0.join("sym1");
    let sym2 = scratch.0.join("sub/sym2");
    std::os::unix::fs::symlink("unique.bin", &sym1).unwrap();
    let sym1_c = CString::new(sym1.to_str().unwrap()).unwrap();
    let sym2_c = CString::new(sym2.to_str().unwrap()).unwrap();
    // Create a hardlink to the symlink itself (POSIX `linkat` with flags=0 does not follow).
    let sym_hl_rc = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            sym1_c.as_ptr(),
            libc::AT_FDCWD,
            sym2_c.as_ptr(),
            0,
        )
    };
    let sym_meta = std::fs::symlink_metadata(&sym1).unwrap();
    let sym_size = sym_meta.len();
    let sym_hardlinked = sym_hl_rc == 0 && sym_meta.nlink() > 1;

    let root_c = scratch.cstr();
    unsafe {
        let handle = unbox_result(pith_fs_tree_usage_dedup(root_c.as_ptr(), 128)).unwrap();
        let raw = crate::bytes::with_bytes(handle, <[u8]>::to_vec).unwrap();
        crate::bytes::pith_bytes_release(handle);
        let (unique_total, hardlinks) = decode_usage_dedup_slab(&raw);

        let full_usage = unbox_result(pith_fs_tree_usage(root_c.as_ptr(), 128)).unwrap();
        if sym_hardlinked {
            let mut expected_hl = vec![hl_rec, (sym_meta.dev(), sym_meta.ino(), sym_size)];
            expected_hl.sort();
            assert_eq!(unique_total, 5);
            assert_eq!(hardlinks, expected_hl);
            assert_eq!(full_usage, 5 + 10 + sym_size as i64);
        } else {
            assert_eq!(unique_total, 5 + sym_size as i64);
            assert_eq!(hardlinks, vec![hl_rec]);
            assert_eq!(full_usage, 5 + 10 + sym_size as i64);
        }

        // Missing root returns Err.
        let missing = CString::new(format!("{}/missing", scratch.0.display())).unwrap();
        assert!(unbox_result(pith_fs_tree_usage_dedup(missing.as_ptr(), 128)).is_err());
    }
}
