//! Which pollers wait for a file, so that closing it asks only those.

use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// words are allocated in chunks of this many fd numbers, on the first use of a number in
/// the chunk.
const CHUNK: usize = 4096;
/// a table covers this many chunks: 16 million fd numbers, which is as many as
/// `std.runtime.handle_table` has handles for.
const CHUNKS: usize = 4096;

type Table = [AtomicPtr<AtomicU64>; CHUNKS];

/// the workers whose pollers have the fd armed: bit `n` is worker `n`, and `OVERFLOW` is any
/// worker from 63 on, which makes `on_close` ask all of them.
static MASKS: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
/// the worker that a wait on the fd was registered with last, plus one, or 0 for none.
/// `registry::dispatch_ready` reads it, so that a poller which nobody uses for the fd any
/// more can drop it without taking the lock of another one.
static LAST: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];

pub(super) const OVERFLOW: u64 = 1 << 63;

fn bit(worker: usize) -> u64 {
    if worker < 63 {
        1 << worker
    } else {
        OVERFLOW
    }
}

/// `fd`'s word in `table`, or `None` when its chunk was never allocated.
fn word_in(table: &'static Table, fd: RawFd) -> Option<&'static AtomicU64> {
    let fd = usize::try_from(fd).ok()?;
    let chunk = table.get(fd / CHUNK)?.load(Ordering::SeqCst);
    if chunk.is_null() {
        return None;
    }
    // SAFETY: a chunk, once published, is a leaked `Box<[AtomicU64; CHUNK]>` that lives for
    // the rest of the process, and `fd % CHUNK` is in bounds.
    Some(unsafe { &*chunk.add(fd % CHUNK) })
}

/// the same, allocating the chunk on first use. `None` only for a number past the table.
fn word_for(table: &'static Table, fd: RawFd) -> Option<&'static AtomicU64> {
    if let Some(word) = word_in(table, fd) {
        return Some(word);
    }
    let head = table.get(usize::try_from(fd).ok()? / CHUNK)?;
    let fresh: Box<[AtomicU64]> = (0..CHUNK).map(|_| AtomicU64::new(0)).collect();
    let fresh = Box::into_raw(fresh);
    let (none, first) = (std::ptr::null_mut(), fresh.cast::<AtomicU64>());
    if head.compare_exchange(none, first, Ordering::SeqCst, Ordering::Acquire).is_err() {
        // another thread was faster.
        // SAFETY: `fresh` came from `Box::into_raw` above and was never shared.
        drop(unsafe { Box::from_raw(fresh) });
    }
    word_in(table, fd)
}

/// note that the poller of this worker has `fd` armed. a wait does this before it looks at
/// the state of the handle; see `fdio::wait::HandleState`.
pub(super) fn mark(fd: RawFd, worker: usize) {
    if let Some(word) = word_for(&MASKS, fd) {
        word.fetch_or(bit(worker), Ordering::SeqCst);
    }
}

/// note that it has not any more. the caller has that poller's lock. workers from 63 on share
/// a bit, which stays until `forget`.
pub(super) fn unmark(fd: RawFd, worker: usize) {
    if worker < 63 {
        if let Some(word) = word_in(&MASKS, fd) {
            word.fetch_and(!bit(worker), Ordering::SeqCst);
        }
    }
}

/// the bits of the pollers that have `fd` armed. a number past the table can be in any.
pub(super) fn mask(fd: RawFd) -> u64 {
    if fd >= (CHUNK * CHUNKS) as RawFd {
        return OVERFLOW;
    }
    word_in(&MASKS, fd).map_or(0, |word| word.load(Ordering::SeqCst))
}

/// note that a wait on `fd` was registered with this worker.
pub(super) fn set_last(fd: RawFd, worker: usize) {
    if let Some(word) = word_for(&LAST, fd) {
        let last = worker as u64 + 1;
        if word.load(Ordering::Relaxed) != last {
            word.store(last, Ordering::Release);
        }
    }
}

/// the worker that a wait on `fd` was registered with last.
pub(super) fn last(fd: RawFd) -> Option<usize> {
    let last = word_in(&LAST, fd)?.load(Ordering::Acquire);
    (last as usize).checked_sub(1)
}

/// forget `fd`, which nobody waits for any more, before its number goes to another file.
pub(super) fn forget(fd: RawFd) {
    for table in [&MASKS, &LAST] {
        if let Some(word) = word_in(table, fd) {
            word.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mask_has_the_workers_and_an_overflow() {
        let fd: RawFd = 1208;
        assert_eq!(mask(fd), 0);
        for worker in [0, 5, 62] {
            mark(fd, worker);
        }
        assert_eq!(mask(fd), 1 | 1 << 5 | 1 << 62);
        unmark(fd, 5);
        assert_eq!(mask(fd), 1 | 1 << 62);
        // another worker from 63 on may still have the fd
        mark(fd, 63);
        mark(fd, 128);
        unmark(fd, 63);
        assert_eq!(mask(fd) & OVERFLOW, OVERFLOW);
        forget(fd);
        assert_eq!(mask(fd), 0);
    }

    #[test]
    fn the_last_worker_is_forgotten_with_the_file() {
        let fd: RawFd = 1209;
        assert_eq!(last(fd), None);
        set_last(fd, 0);
        assert_eq!(last(fd), Some(0));
        set_last(fd, 7);
        assert_eq!(last(fd), Some(7));
        forget(fd);
        assert_eq!(last(fd), None);
    }

    #[test]
    fn a_number_without_a_word_can_be_asked_about() {
        assert_eq!(mask(-1), 0);
        assert_eq!(last(-1), None);
        mark(-1, 0);
        let past = (CHUNK * CHUNKS) as RawFd;
        mark(past, 0);
        assert_eq!(mask(past), OVERFLOW);
        assert_eq!(last(past), None);
        forget(past);
    }
}
