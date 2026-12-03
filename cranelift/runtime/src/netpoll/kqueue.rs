//! macOS / BSD `kqueue` syscall wrapper and event harvest loop.
//!
//! Each green worker owns one `kqueue` descriptor with a single registered
//! `EVFILT_USER` wakeup event (`EV_ADD | EV_CLEAR`, triggered via
//! `NOTE_TRIGGER` in `SysPoller::wake`) so idle workers wake without spending
//! an extra pipe or eventfd per worker.
//!
//! File descriptors are registered edge-triggered (`EV_ADD | EV_CLEAR`) lazily
//! per direction (`EVFILT_READ` and `EVFILT_WRITE`), so read-only descriptors
//! such as pipe read ends never fail due to an unwanted `EVFILT_WRITE` filter
//! and repeat waits on keep-alive sockets pay zero `kevent` syscalls.

use super::registry::{
    collect_expired, next_wait_duration, take_ready, Deadline, DeadlineTarget, FdReg, Inner,
    Interest, RegisterOutcome, Waiter, CLOSED, PENDING, READY_READ, READY_WRITE,
};
use super::{lock_inner, poller, Poller, WAIT_NONE};
use crate::concurrency::green;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Identifier for this poller's `EVFILT_USER` wakeup knote (distinct namespace
/// from file-descriptor filters `EVFILT_READ`/`EVFILT_WRITE`).
const WAKE_IDENT: libc::uintptr_t = 0;

/// Cap `kevent` `timespec.tv_sec` at 24 hours: XNU rejects very large
/// `tv_sec` values (over ~100_000_000 s) with `EINVAL`.
const MAX_KEVENT_TIMEOUT_SECS: u64 = 86_400;

/// Construct a zero-initialized `libc::kevent` (portable across Apple,
/// FreeBSD 12+ with `ext`, OpenBSD, NetBSD, and DragonFlyBSD).
fn make_kevent(
    ident: libc::uintptr_t,
    filter: impl Into<i64>,
    flags: impl Into<u64>,
    fflags: u32,
) -> libc::kevent {
    // SAFETY: `libc::kevent` is a C POD struct valid to zero-initialize.
    let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
    ev.ident = ident;
    ev.filter = filter.into() as _;
    ev.flags = flags.into() as _;
    ev.fflags = fflags;
    ev
}

pub(super) struct SysPoller {
    kq: RawFd,
}

impl SysPoller {
    pub(super) fn new() -> Self {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            runtime_fatal!("kqueue failed: {}", std::io::Error::last_os_error())
        }
        // Prevent child processes spawned via `exec` from inheriting the kqueue fd.
        // SAFETY: `kq` is a valid fd just returned by `kqueue()`.
        unsafe {
            libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        // Register the `EVFILT_USER` wakeup knote with `EV_CLEAR` so receiving
        // a triggered wakeup automatically clears it without an extra drain syscall.
        let ev = make_kevent(
            WAKE_IDENT,
            libc::EVFILT_USER,
            libc::EV_ADD | libc::EV_CLEAR,
            0,
        );
        // SAFETY: `kq` is valid and `ev` lives on this stack for the call.
        let rc = unsafe {
            libc::kevent(
                kq,
                &ev,
                1 as _,
                std::ptr::null_mut(),
                0 as _,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            runtime_fatal!(
                "kevent ADD EVFILT_USER failed: {}",
                std::io::Error::last_os_error()
            )
        }

        SysPoller { kq }
    }

    pub(super) fn wake(&self) {
        let ev = make_kevent(WAKE_IDENT, libc::EVFILT_USER, 0u32, libc::NOTE_TRIGGER);
        // SAFETY: triggering our registered `EVFILT_USER` knote with a stack-local kevent.
        unsafe {
            libc::kevent(
                self.kq,
                &ev,
                1 as _,
                std::ptr::null_mut(),
                0 as _,
                std::ptr::null(),
            );
        }
    }
}

/// Apply one `EVFILT_READ` or `EVFILT_WRITE` change to `kq`, returning `0` on
/// success or the OS errno on failure. Passing `nevents = 0` processes the
/// single change synchronously without blocking.
fn kqueue_apply(kq: RawFd, fd: RawFd, interest: Interest, flags: impl Into<u64>) -> i32 {
    if fd < 0 {
        return libc::EBADF;
    }
    let filter = match interest {
        Interest::Read => libc::EVFILT_READ,
        Interest::Write => libc::EVFILT_WRITE,
    };
    let ev = make_kevent(fd as libc::uintptr_t, filter, flags, 0);
    // SAFETY: `kq` is a live kqueue descriptor and `ev` is valid on this stack.
    let rc = unsafe {
        libc::kevent(
            kq,
            &ev,
            1 as _,
            std::ptr::null_mut(),
            0 as _,
            std::ptr::null(),
        )
    };
    if rc == 0 {
        0
    } else {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINVAL)
    }
}

/// Register a task's wait on `(fd, interest)` under `inner`, or consume a
/// buffered edge bit if readiness already arrived while nobody waited.
///
/// Each direction (`EVFILT_READ` / `EVFILT_WRITE`) is added with
/// `EV_ADD | EV_CLEAR` once on first wait for that direction and stays armed
/// until `close_in` removes it.
pub(super) fn register_io(
    poller: &Poller,
    inner: &mut Inner,
    fd: RawFd,
    interest: Interest,
    deadline: Option<Instant>,
    task: usize,
) -> RegisterOutcome {
    let bit = interest.ready_bit();
    match inner.fds.get_mut(&fd) {
        Some(reg) => {
            if reg.ready & bit != 0 {
                reg.ready &= !bit;
                return RegisterOutcome::Ready;
            }
            if reg.armed & bit == 0 {
                let err = kqueue_apply(
                    poller.sys.kq,
                    fd,
                    interest,
                    libc::EV_ADD | libc::EV_CLEAR,
                );
                if err != 0 {
                    return RegisterOutcome::Failed;
                }
                reg.armed |= bit;
            }
        }
        None => {
            let err = kqueue_apply(
                poller.sys.kq,
                fd,
                interest,
                libc::EV_ADD | libc::EV_CLEAR,
            );
            if err != 0 {
                return RegisterOutcome::Failed;
            }
            inner.fds.insert(fd, FdReg { ready: 0, armed: bit });
        }
    }
    let outcome = Arc::new(AtomicI32::new(PENDING));
    let seq = inner.take_seq();
    inner.push_waiter(
        fd,
        interest,
        Waiter {
            task,
            seq,
            outcome: outcome.clone(),
        },
    );
    if let Some(at) = deadline {
        inner.push_deadline(Deadline {
            at,
            seq,
            target: DeadlineTarget::Io { fd, interest },
        });
    }
    RegisterOutcome::Parked(seq, outcome)
}

/// Run worker `index`'s kqueue poller once: wait up to `timeout` (zero polls
/// without blocking), wake tasks whose fds became ready or whose deadlines
/// expired, and return whether anything woke or notified.
pub(super) fn poll(index: usize, timeout: Duration) -> bool {
    let poller = poller(index);
    const MAX_EVENTS: usize = 64;
    // SAFETY: `libc::kevent` is a C POD struct valid to zero-initialize.
    let mut events: [libc::kevent; MAX_EVENTS] = unsafe { std::mem::zeroed() };

    let ts = next_timespec(poller, timeout);
    // SAFETY: `kq` lives for the process; `events` and `ts` live on this stack.
    let n = unsafe {
        libc::kevent(
            poller.sys.kq,
            std::ptr::null(),
            0 as _,
            events.as_mut_ptr(),
            MAX_EVENTS as _,
            &ts,
        )
    };
    // EINTR (or any transient error) reads as an empty wait.
    let n = n.max(0) as usize;
    poller.mode.store(WAIT_NONE, AtomicOrdering::SeqCst);

    let mut to_wake: Vec<usize> = Vec::new();
    let mut notified = false;
    {
        let mut inner = lock_inner(poller);
        for ev in events.iter().take(n) {
            if ev.filter == libc::EVFILT_USER && ev.ident == WAKE_IDENT {
                notified = true;
                continue;
            }
            take_event(&mut inner, ev, &mut to_wake);
        }

        if !inner.deadlines.is_empty() {
            collect_expired(&mut inner, Instant::now(), &mut to_wake);
        }
        inner.publish(&poller.busy);
    }

    let woke = !to_wake.is_empty();
    for task in to_wake {
        green::wake(task);
    }
    woke || notified
}

/// Compute the `timespec` timeout for one `kevent` call, capped at the nearest
/// pending deadline and at `MAX_KEVENT_TIMEOUT_SECS` (avoiding XNU `EINVAL`).
fn next_timespec(poller: &Poller, cap: Duration) -> libc::timespec {
    let wait = next_wait_duration(poller, cap);
    // SAFETY: `libc::timespec` is a C POD struct valid to zero-initialize.
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    ts.tv_sec = wait.as_secs().min(MAX_KEVENT_TIMEOUT_SECS) as _;
    ts.tv_nsec = wait.subsec_nanos() as _;
    ts
}

/// Dispatch one kqueue event for an fd: wake waiters for its filter direction,
/// or record the readiness bit for the next wait. Hard errors (`EV_ERROR`, or
/// `EV_EOF` carrying a non-zero socket error in `fflags`) wake both directions
/// so pending syscalls observe the error immediately.
fn take_event(inner: &mut Inner, ev: &libc::kevent, to_wake: &mut Vec<usize>) {
    let fd = ev.ident as RawFd;
    let hard_err =
        (ev.flags & libc::EV_ERROR) != 0 || ((ev.flags & libc::EV_EOF) != 0 && ev.fflags != 0);
    let primary = if ev.filter == libc::EVFILT_READ {
        Some(Interest::Read)
    } else if ev.filter == libc::EVFILT_WRITE {
        Some(Interest::Write)
    } else {
        None
    };
    for interest in [Interest::Read, Interest::Write] {
        let fired = primary == Some(interest) || hard_err;
        if !fired || take_ready(inner, fd, interest, to_wake) {
            continue;
        }
        if let Some(reg) = inner.fds.get_mut(&fd) {
            reg.ready |= interest.ready_bit();
        }
    }
}

/// `on_close` for one poller: resolve its waiters on `fd` as `CLOSED`, queue
/// them to wake, and delete any armed filters for `fd` from this kqueue.
pub(super) fn close_in(poller: &Poller, fd: RawFd, to_wake: &mut Vec<usize>) {
    let mut inner = lock_inner(poller);
    for interest in [Interest::Read, Interest::Write] {
        if let Some(waiters) = inner.waiters.remove(&(fd, interest)) {
            inner.waiting -= waiters.len();
            for w in waiters {
                w.resolve(CLOSED, to_wake);
            }
        }
    }
    if let Some(reg) = inner.fds.remove(&fd) {
        if reg.armed & READY_READ != 0 {
            kqueue_apply(poller.sys.kq, fd, Interest::Read, libc::EV_DELETE);
        }
        if reg.armed & READY_WRITE != 0 {
            kqueue_apply(poller.sys.kq, fd, Interest::Write, libc::EV_DELETE);
        }
    }
    inner.publish(&poller.busy);
}

/// Non-blocking harvest helper for `netpoll::tests`.
#[cfg(test)]
pub(super) fn harvest_for_test(poller: &Poller, inner: &mut Inner) -> Vec<usize> {
    // SAFETY: `libc::kevent` and `libc::timespec` are C POD structs valid to zero-initialize.
    let mut ev: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
    let zero: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: zero-timeout wait on our own kqueue fd into a local buffer.
    let n = unsafe {
        libc::kevent(
            poller.sys.kq,
            std::ptr::null(),
            0 as _,
            ev.as_mut_ptr(),
            8 as _,
            &zero,
        )
    };
    let mut to_wake = Vec::new();
    for e in &ev[..n.max(0) as usize] {
        if e.filter == libc::EVFILT_USER && e.ident == WAKE_IDENT {
            continue;
        }
        take_event(inner, e, &mut to_wake);
    }
    to_wake
}
