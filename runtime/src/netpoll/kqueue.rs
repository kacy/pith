//! macOS / BSD `kqueue` OS reactor primitive.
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

use super::registry::{dispatch_ready, Inner, Interest, WakeBuf, READY_READ, READY_WRITE};
use std::mem::MaybeUninit;
use std::os::unix::io::RawFd;
use std::time::Duration;

/// Identifier for this poller's `EVFILT_USER` wakeup knote (distinct namespace
/// from file-descriptor filters `EVFILT_READ`/`EVFILT_WRITE`).
const WAKE_IDENT: libc::uintptr_t = 0;

/// Cap `kevent` `timespec.tv_sec` at 24 hours: XNU rejects very large
/// `tv_sec` values (over ~100_000_000 s) with `EINVAL`.
const MAX_KEVENT_TIMEOUT_SECS: u64 = 86_400;

const MAX_EVENTS: usize = 128;

pub(super) struct EventBuf {
    events: [MaybeUninit<libc::kevent>; MAX_EVENTS],
}

impl EventBuf {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            events: [const { MaybeUninit::uninit() }; MAX_EVENTS],
        }
    }
}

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

impl Drop for SysPoller {
    fn drop(&mut self) {
        // SAFETY: `open` made this descriptor and nothing else holds it.
        unsafe { libc::close(self.kq) };
    }
}

impl SysPoller {
    /// `None` when the system has no descriptor to give.
    pub(super) fn open() -> Option<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return None;
        }
        let poller = SysPoller { kq };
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
        (rc >= 0).then_some(poller)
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

    /// Lazily arm the requested direction (`EVFILT_READ` or `EVFILT_WRITE`)
    /// with `EV_ADD | EV_CLEAR` if not yet armed.
    pub(super) fn arm_fd(
        &self,
        fd: RawFd,
        interest: Interest,
        already_armed: u8,
    ) -> Result<u8, ()> {
        let bit = interest.ready_bit();
        if already_armed & bit != 0 {
            return Ok(already_armed);
        }
        let err = kqueue_apply(self.kq, fd, interest, libc::EV_ADD | libc::EV_CLEAR);
        if err != 0 {
            Err(())
        } else {
            Ok(already_armed | bit)
        }
    }

    pub(super) fn disarm_fd(&self, fd: RawFd, armed: u8) {
        if armed & READY_READ != 0 {
            kqueue_apply(self.kq, fd, Interest::Read, libc::EV_DELETE);
        }
        if armed & READY_WRITE != 0 {
            kqueue_apply(self.kq, fd, Interest::Write, libc::EV_DELETE);
        }
    }

    pub(super) fn wait(&self, wait: Duration, buf: &mut EventBuf) -> usize {
        // SAFETY: `libc::timespec` is a C POD struct valid to zero-initialize.
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        ts.tv_sec = wait.as_secs().min(MAX_KEVENT_TIMEOUT_SECS) as _;
        ts.tv_nsec = wait.subsec_nanos() as _;
        // SAFETY: `kq` lives for the process; `buf.events` and `ts` live on the
        // stack and `kevent` initializes the returned prefix `[..n]`.
        let n = unsafe {
            libc::kevent(
                self.kq,
                std::ptr::null(),
                0 as _,
                buf.events.as_mut_ptr().cast::<libc::kevent>(),
                MAX_EVENTS as _,
                &ts,
            )
        };
        // EINTR (or any transient error) reads as an empty wait.
        (n.max(0) as usize).min(MAX_EVENTS)
    }

    pub(super) fn drain_events(
        &self,
        worker_index: usize,
        buf: &EventBuf,
        count: usize,
        inner: &mut Inner,
        to_wake: &mut WakeBuf,
    ) -> bool {
        let mut notified = false;
        for slot in buf.events.iter().take(count.min(MAX_EVENTS)) {
            // SAFETY: `kevent` initialized the first `count` entries.
            let ev = unsafe { slot.assume_init_ref() };
            if ev.filter == libc::EVFILT_USER && ev.ident == WAKE_IDENT {
                notified = true;
                continue;
            }
            let fd = ev.ident as RawFd;
            let hard_err = (ev.flags & libc::EV_ERROR) != 0
                || ((ev.flags & libc::EV_EOF) != 0 && ev.fflags != 0);
            let mut ready_bits = if hard_err { READY_READ | READY_WRITE } else { 0 };
            if ev.filter == libc::EVFILT_READ {
                ready_bits |= READY_READ;
            } else if ev.filter == libc::EVFILT_WRITE {
                ready_bits |= READY_WRITE;
            }
            dispatch_ready(self, worker_index, inner, fd, ready_bits, to_wake);
        }
        notified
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
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL)
    }
}
