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
fn create_new_refuses_a_planted_symlink_and_an_existing_file() {
    use std::os::unix::fs::PermissionsExt;

    let victim = Scratch::new("victim");
    std::fs::write(&victim.0, b"keep").unwrap();
    let link = Scratch::new("link");
    std::os::unix::fs::symlink(&victim.0, &link.0).unwrap();
    let link_path = link.0.to_str().unwrap();
    assert_eq!(
        create_new_file_at(link_path, b"evil", 0o600),
        libc::EEXIST as i64
    );
    assert_eq!(std::fs::read(&victim.0).unwrap(), b"keep");

    let victim_path = victim.0.to_str().unwrap();
    assert_eq!(
        create_new_file_at(victim_path, b"evil", 0o600),
        libc::EEXIST as i64
    );
    assert_eq!(std::fs::read(&victim.0).unwrap(), b"keep");

    let fresh = Scratch::new("fresh");
    assert_eq!(
        create_new_file_at(fresh.0.to_str().unwrap(), b"data", 0o600),
        0
    );
    assert_eq!(std::fs::read(&fresh.0).unwrap(), b"data");
    let mode = std::fs::metadata(&fresh.0).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn mkdir_new_refuses_a_planted_symlink_and_sets_the_mode() {
    use std::os::unix::fs::PermissionsExt;

    let target = Scratch::new("target-dir");
    std::fs::create_dir(&target.0).unwrap();
    let link = Scratch::new("dir-link");
    std::os::unix::fs::symlink(&target.0, &link.0).unwrap();
    unsafe {
        assert_eq!(
            pith_fs_mkdir_new(link.cstr().as_ptr(), 0o700),
            libc::EEXIST as i64
        );
        let fresh = Scratch::new("fresh-dir");
        assert_eq!(pith_fs_mkdir_new(fresh.cstr().as_ptr(), 0o700), 0);
        let mode = std::fs::metadata(&fresh.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn invalid_file_paths_return_safe_defaults() {
    let invalid = [0xffu8, 0x00];
    let ptr = invalid.as_ptr() as *const i8;

    unsafe {
        assert_eq!(pith_file_exists(ptr), 0);
        assert_eq!(pith_file_size(ptr), -1);
        assert_eq!(pith_file_mtime(ptr), -1);
        assert!(unbox_result(pith_write_file(ptr, b"x\0".as_ptr() as *const i8)).is_err());
        assert!(unbox_result(pith_read_file(ptr)).is_err());
        assert_eq!(pith_os_chdir(ptr), 0);
        assert_eq!(pith_remove_tree(ptr), 0);
        assert!(unbox_result(pith_file_open_read(ptr)).is_err());
    }
}

#[test]
fn whole_file_write_append_and_read_round_trip() {
    let scratch = Scratch::new("round-trip");
    let path = scratch.cstr();
    let first = cstring("hello");
    let second = cstring(" world");

    unsafe {
        assert_eq!(unbox_result(pith_write_file(path.as_ptr(), first.as_ptr())), Ok(1));
        assert_eq!(unbox_result(pith_append_file(path.as_ptr(), second.as_ptr())), Ok(1));
    }
    assert_eq!(
        std::fs::read_to_string(&scratch.0).unwrap(),
        "hello world",
        "the two writes should land in order"
    );

    // read it back through the entry point that builds a pith C string.
    let read = unsafe { unbox_result(pith_read_file(path.as_ptr())) }.unwrap() as *const i8;
    let text = unsafe { std::ffi::CStr::from_ptr(read) }.to_str().unwrap();
    assert_eq!(text, "hello world");
}

#[test]
fn a_failure_names_the_file_and_the_reason() {
    let scratch = Scratch::new("missing");
    let path = scratch.cstr();
    let shown = scratch.0.display();
    let missing = "No such file or directory (os error 2)";
    let text = cstring("text");
    unsafe {
        assert_eq!(
            unbox_result(pith_read_file(path.as_ptr())),
            Err(format!("read_file failed: {shown}: {missing}"))
        );
        assert_eq!(
            unbox_result(pith_read_file_bytes(path.as_ptr())),
            Err(format!("read_file_bytes failed: {shown}: {missing}"))
        );
        assert_eq!(
            unbox_result(pith_read_file_bytes_range(path.as_ptr(), 0, 4)),
            Err(format!("read_file_bytes_range failed: {shown}: {missing}"))
        );
        assert_eq!(
            unbox_result(pith_file_open_read(path.as_ptr())),
            Err(format!("file_open_read failed: {shown}: {missing}"))
        );
        // a write names the file too, whatever stopped it.
        let nested = cstring(&format!("{shown}/child"));
        for (builtin, wrote) in [
            ("write_file", pith_write_file(nested.as_ptr(), text.as_ptr())),
            ("append_file", pith_append_file(nested.as_ptr(), text.as_ptr())),
            ("file_open_write", pith_file_open_write(nested.as_ptr())),
        ] {
            assert_eq!(
                unbox_result(wrote),
                Err(format!("{builtin} failed: {shown}/child: {missing}"))
            );
        }
        // bytes that are not text fail the text read, and say so.
        std::fs::write(&scratch.0, [0xffu8, 0xfe]).unwrap();
        assert_eq!(
            unbox_result(pith_read_file(path.as_ptr())),
            Err(format!("read_file failed: {shown}: stream did not contain valid UTF-8"))
        );
    }
}

#[test]
fn streaming_writes_then_reads_back_a_chunk_at_a_time() {
    let scratch = Scratch::new("stream");
    let path = scratch.cstr();

    unsafe {
        let out = unbox_result(pith_file_open_append(path.as_ptr())).unwrap();
        let chunk = cstring("abcdef");
        assert_eq!(unbox_result(pith_file_write(out, chunk.as_ptr())), Ok(6));
        pith_file_close(out);

        let input = unbox_result(pith_file_open_read(path.as_ptr())).unwrap();
        // two short reads must not both start at the beginning: the second
        // one continues where the first stopped.
        let first = pith_file_read(input, 3);
        let second = pith_file_read(input, 3);
        assert_eq!(
            std::ffi::CStr::from_ptr(first).to_str().unwrap(),
            "abc",
            "first chunk"
        );
        assert_eq!(
            std::ffi::CStr::from_ptr(second).to_str().unwrap(),
            "def",
            "second chunk should resume after the first"
        );
        // and the read past the end is eof, not an error.
        let third = pith_file_read(input, 3);
        assert!(!third.is_null());
        assert_eq!(std::ffi::CStr::from_ptr(third).to_str().unwrap(), "");
        pith_file_close(input);
    }
}

#[test]
fn unknown_handles_report_failure() {
    unsafe {
        assert!(pith_file_read(9_999_999, 16).is_null());
        assert_eq!(pith_file_read_bytes(9_999_999, 16), 0);
        let data = cstring("x");
        assert_eq!(
            unbox_result(pith_file_write(9_999_999, data.as_ptr())),
            Err("file_write failed: invalid or closed file handle".to_string())
        );
    }
    assert!(clone_file(9_999_999).is_none());
}

/// an empty write succeeds with a count of 0, where it used to share that
/// return value with every failure (#1153), and a failed write names the
/// os error.
#[test]
fn an_empty_write_succeeds_and_a_failed_one_names_the_error() {
    let scratch = Scratch::new("empty-write");
    let path = scratch.cstr();
    unsafe {
        let out = unbox_result(pith_file_open_write(path.as_ptr())).unwrap();
        let empty = cstring("");
        assert_eq!(unbox_result(pith_file_write(out, empty.as_ptr())), Ok(0));
        pith_file_close(out);
        assert_eq!(
            unbox_result(pith_file_write(out, empty.as_ptr())),
            Err("file_write failed: invalid or closed file handle".to_string())
        );

        let input = unbox_result(pith_file_open_read(path.as_ptr())).unwrap();
        let data = cstring("x");
        assert_eq!(unbox_result(pith_file_write(input, empty.as_ptr())), Ok(0));
        assert_eq!(
            unbox_result(pith_file_write(input, data.as_ptr())),
            Err("file_write failed: Bad file descriptor (os error 9)".to_string())
        );
        pith_file_close(input);

        if std::path::Path::new("/dev/full").exists() {
            let full = unbox_result(pith_file_open_write(c"/dev/full".as_ptr())).unwrap();
            assert_eq!(
                unbox_result(pith_file_write(full, data.as_ptr())),
                Err("file_write failed: No space left on device (os error 28)".to_string())
            );
            pith_file_close(full);
        }
    }
}

#[test]
fn a_cloned_handle_shares_the_files_offset() {
    // the offloaded read and write paths run on a dup of the open file, so
    // this sharing is what keeps sequential reads sequential.
    let scratch = Scratch::new("clone");
    std::fs::write(&scratch.0, b"abcdef").unwrap();
    let path = scratch.cstr();

    let handle = unsafe { unbox_result(pith_file_open_read(path.as_ptr())) }.unwrap();

    let clone = clone_file(handle).expect("open handle should clone");
    let mut first = [0u8; 3];
    (&*clone).read_exact(&mut first).unwrap();
    assert_eq!(&first, b"abc");

    // reading through the original handle picks up after the clone's read.
    let next = read_handle_chunk(handle, 3).expect("read should succeed");
    assert_eq!(next, b"def");
    pith_file_close(handle);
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
        assert_eq!(pith_dir_exists(path.as_ptr()), 0);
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

    // Range read (pread): slices exact byte window, clamps at EOF, rejects invalid args.
    let f1_c = CString::new(f1.to_str().unwrap()).unwrap();
    let missing_c = CString::new(missing.to_str().unwrap()).unwrap();
    unsafe {
        let mid = unbox_result(pith_read_file_bytes_range(f1_c.as_ptr(), 6, 4)).unwrap();
        assert_eq!(crate::bytes::with_bytes(mid, <[u8]>::to_vec), Some(b"beta".to_vec()));
        crate::bytes::pith_bytes_release(mid);

        let tail = unbox_result(pith_read_file_bytes_range(f1_c.as_ptr(), 11, 100)).unwrap();
        assert_eq!(crate::bytes::with_bytes(tail, <[u8]>::to_vec), Some(b"gamma\n".to_vec()));
        crate::bytes::pith_bytes_release(tail);

        let past_eof = unbox_result(pith_read_file_bytes_range(f1_c.as_ptr(), 999, 10)).unwrap();
        assert_eq!(crate::bytes::with_bytes(past_eof, <[u8]>::to_vec), Some(Vec::new()));
        crate::bytes::pith_bytes_release(past_eof);

        let zero_len = unbox_result(pith_read_file_bytes_range(f1_c.as_ptr(), 0, 0)).unwrap();
        assert_eq!(crate::bytes::with_bytes(zero_len, <[u8]>::to_vec), Some(Vec::new()));
        crate::bytes::pith_bytes_release(zero_len);

        assert!(unbox_result(pith_read_file_bytes_range(f1_c.as_ptr(), -1, 4)).is_err());
        assert!(unbox_result(pith_read_file_bytes_range(f1_c.as_ptr(), 0, -1)).is_err());
        assert!(unbox_result(pith_read_file_bytes_range(missing_c.as_ptr(), 0, 4)).is_err());
        assert!(unbox_result(pith_read_file_bytes_range(std::ptr::null(), 0, 4)).is_err());
    }

    // Named pipe (FIFO) must never block open(2) in batch or range reads.
    let fifo = scratch.0.join("pipe.fifo");
    let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
    unsafe {
        assert_eq!(libc::mkfifo(fifo_c.as_ptr(), 0o600), 0);
        assert!(unbox_result(pith_read_file_bytes_range(fifo_c.as_ptr(), 0, 64)).is_err());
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

#[test]
fn open_regular_read_pread_bytes_pread_into_and_pool_reuse() {
    let scratch = Scratch::new("pread-regular");
    std::fs::create_dir(&scratch.0).unwrap();

    // 256 KiB test file exercises `io_buf_pool_take`/`return` (>= 64 KiB).
    let big_path = scratch.0.join("big.bin");
    let mut payload = vec![0u8; 256 * 1024];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    std::fs::write(&big_path, &payload).unwrap();
    let big_c = CString::new(big_path.to_str().unwrap()).unwrap();

    unsafe {
        let fh = unbox_result(pith_file_open_regular_read(big_c.as_ptr())).unwrap();
        assert_eq!(pith_file_handle_size(fh), (256 * 1024) as i64);

        // Two sequential 128 KiB reads releasing the first before the second so
        // `PoolSlot.io_bufs` recycles the allocation.
        let b1 = unbox_result(pith_file_pread_bytes(fh, 0, 128 * 1024)).unwrap();
        assert_eq!(
            crate::bytes::with_bytes(b1, <[u8]>::to_vec),
            Some(payload[..128 * 1024].to_vec())
        );
        crate::bytes::pith_bytes_release(b1);

        let b2 = unbox_result(pith_file_pread_bytes(fh, 128 * 1024, 128 * 1024)).unwrap();
        assert_eq!(
            crate::bytes::with_bytes(b2, <[u8]>::to_vec),
            Some(payload[128 * 1024..].to_vec())
        );
        crate::bytes::pith_bytes_release(b2);

        // Past EOF returns empty Bytes without error.
        let eof = unbox_result(pith_file_pread_bytes(fh, 512 * 1024, 64)).unwrap();
        assert_eq!(crate::bytes::with_bytes(eof, <[u8]>::to_vec), Some(Vec::new()));
        crate::bytes::pith_bytes_release(eof);

        // Negative offset/len rejected.
        assert!(unbox_result(pith_file_pread_bytes(fh, -1, 10)).is_err());
        assert!(unbox_result(pith_file_pread_bytes(fh, 0, -1)).is_err());

        // `pread_into` mutates a ByteBuffer in place and preserves capacity.
        let buf = crate::bytes::pith_byte_buffer_with_capacity(64 * 1024);
        let n1 = unbox_result(pith_file_pread_into(buf, fh, 100, 64 * 1024)).unwrap();
        assert_eq!(n1, (64 * 1024) as i64);
        assert_eq!(crate::bytes::pith_byte_buffer_len(buf), (64 * 1024) as i64);
        assert_eq!(
            crate::bytes::with_byte_buffer_slice(buf, <[u8]>::to_vec),
            Some(payload[100..100 + 64 * 1024].to_vec())
        );

        let n2 = unbox_result(pith_file_pread_into(buf, fh, 256 * 1024 - 17, 1000)).unwrap();
        assert_eq!(n2, 17);
        assert_eq!(
            crate::bytes::with_byte_buffer_slice(buf, <[u8]>::to_vec),
            Some(payload[256 * 1024 - 17..].to_vec())
        );

        // Past EOF clears the buffer and returns 0.
        let n3 = unbox_result(pith_file_pread_into(buf, fh, 999_999, 64)).unwrap();
        assert_eq!(n3, 0);
        assert_eq!(crate::bytes::pith_byte_buffer_len(buf), 0);

        // Invalid buffer handle returns error (even at EOF).
        assert!(unbox_result(pith_file_pread_into(0, fh, 0, 16)).is_err());
        assert!(unbox_result(pith_file_pread_into(0, fh, 999_999, 16)).is_err());
        assert!(unbox_result(pith_file_pread_into(buf, fh, -1, 16)).is_err());
        assert!(unbox_result(pith_file_pread_into(buf, fh, 0, -1)).is_err());

        pith_file_close(fh);
        assert_eq!(pith_file_handle_size(fh), -1);
        assert!(unbox_result(pith_file_pread_bytes(fh, 0, 16)).is_err());
        assert!(unbox_result(pith_file_pread_into(buf, fh, 0, 16)).is_err());
        crate::bytes::pith_byte_buffer_free(buf);
    }

    // Rejects directories and FIFOs without blocking.
    let dir_c = scratch.cstr();
    let fifo = scratch.0.join("nonblock.fifo");
    let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
    unsafe {
        assert_eq!(libc::mkfifo(fifo_c.as_ptr(), 0o600), 0);
        assert!(unbox_result(pith_file_open_regular_read(dir_c.as_ptr())).is_err());
        assert!(unbox_result(pith_file_open_regular_read(fifo_c.as_ptr())).is_err());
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
