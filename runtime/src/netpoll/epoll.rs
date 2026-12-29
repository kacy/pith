//! Linux `epoll` / `eventfd` OS reactor primitive.

use super::registry::{dispatch_ready, Inner, Interest, WakeBuf, READY_READ, READY_WRITE};
use std::mem::MaybeUninit;
use std::os::unix::io::RawFd;
use std::time::Duration;

/// the epoll token used for the eventfd. real fds are stored as their own value
/// in `epoll_event.u64`; `u64::MAX` can never collide with a real fd.
const EVENTFD_TOKEN: u64 = u64::MAX;

/// the events every fd is registered for, once, on its first wait: both
/// directions and a peer hangup, edge-triggered.
const FD_EVENTS: u32 =
    (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLRDHUP | libc::EPOLLET) as u32;

/// a modest batch; more events than this in one wait just roll to the next.
const MAX_EVENTS: usize = 128;

pub(super) struct EventBuf {
    events: [MaybeUninit<libc::epoll_event>; MAX_EVENTS],
}

impl EventBuf {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            events: [const { MaybeUninit::uninit() }; MAX_EVENTS],
        }
    }
}

pub(super) struct SysPoller {
    epfd: RawFd,
    eventfd: RawFd,
}

impl Drop for SysPoller {
    fn drop(&mut self) {
        for fd in [self.epfd, self.eventfd] {
            if fd >= 0 {
                // SAFETY: `open` made this descriptor and nothing else holds it.
                unsafe { libc::close(fd) };
            }
        }
    }
}

impl SysPoller {
    /// `None` when the system has no descriptor to give.
    pub(super) fn open() -> Option<Self> {
        // SAFETY: plain libc calls with valid flags; we check every return value.
        let poller = unsafe {
            SysPoller {
                epfd: libc::epoll_create1(libc::EPOLL_CLOEXEC),
                eventfd: libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK),
            }
        };
        let SysPoller { epfd, eventfd } = poller;
        if epfd < 0 || eventfd < 0 {
            return None;
        }

        // register the eventfd level-triggered with no oneshot, so a notify
        // wakes an `epoll_wait` until the worker drains it.
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: EVENTFD_TOKEN,
        };
        // SAFETY: epfd and eventfd are both valid fds we just created; `ev` is a
        // properly initialized epoll_event living on this stack for the call.
        let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, eventfd, &mut ev) };
        (rc == 0).then_some(poller)
    }

    pub(super) fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: writing 8 bytes to our own eventfd; EAGAIN (counter
        // saturated) is fine, since the worker will still see a pending
        // readiness and wake.
        unsafe {
            libc::write(
                self.eventfd,
                &one as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            );
        }
    }

    /// Add `fd` to the epoll set once for both directions. An `EEXIST` means
    /// the kernel still holds an entry that the registry lost track of, so we
    /// rewrite it with `MOD`.
    pub(super) fn arm_fd(
        &self,
        fd: RawFd,
        _interest: Interest,
        already_armed: u8,
    ) -> Result<u8, ()> {
        if already_armed != 0 {
            return Ok(already_armed);
        }
        let mut err = epoll_apply(self.epfd, libc::EPOLL_CTL_ADD, fd);
        if err == libc::EEXIST {
            err = epoll_apply(self.epfd, libc::EPOLL_CTL_MOD, fd);
        }
        if err != 0 {
            Err(())
        } else {
            Ok(READY_READ | READY_WRITE)
        }
    }

    pub(super) fn disarm_fd(&self, fd: RawFd, _armed: u8) {
        // errors (already gone) ignored.
        epoll_apply(self.epfd, libc::EPOLL_CTL_DEL, fd);
    }

    pub(super) fn wait(&self, wait: Duration, buf: &mut EventBuf) -> usize {
        let timeout_ms = if wait.is_zero() {
            0
        } else {
            // round up so we never wake a hair early and re-sleep.
            (wait.as_millis() + 1).min(libc::c_int::MAX as u128) as libc::c_int
        };
        // SAFETY: `epfd` is valid for the life of the process; `buf.events`
        // lives on the caller's stack across the call and `epoll_wait` only
        // writes into the returned prefix `[..n]`.
        let n = unsafe {
            libc::epoll_wait(
                self.epfd,
                buf.events.as_mut_ptr().cast::<libc::epoll_event>(),
                MAX_EVENTS as libc::c_int,
                timeout_ms,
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
            // SAFETY: `epoll_wait` initialized the first `count` entries.
            let ev = unsafe { slot.assume_init_ref() };
            let token = ev.u64;
            if token == EVENTFD_TOKEN {
                drain_eventfd(self.eventfd);
                notified = true;
                continue;
            }
            let bits = ev.events;
            let err = bits & (libc::EPOLLERR as u32 | libc::EPOLLHUP as u32) != 0;
            let mut ready_bits = if err { READY_READ | READY_WRITE } else { 0 };
            if bits & (libc::EPOLLIN as u32 | libc::EPOLLRDHUP as u32) != 0 {
                ready_bits |= READY_READ;
            }
            if bits & (libc::EPOLLOUT as u32) != 0 {
                ready_bits |= READY_WRITE;
            }
            dispatch_ready(self, worker_index, inner, token as RawFd, ready_bits, to_wake);
        }
        notified
    }
}

/// run one `epoll_ctl` op and return its errno, or 0 on success.
fn epoll_apply(epfd: RawFd, op: libc::c_int, fd: RawFd) -> i32 {
    let mut ev = libc::epoll_event {
        events: FD_EVENTS,
        u64: fd as u64,
    };
    let ev_ptr = if op == libc::EPOLL_CTL_DEL {
        std::ptr::null_mut()
    } else {
        &mut ev as *mut libc::epoll_event
    };
    // SAFETY: `epfd` is a poller's epoll fd; `fd` is a socket fd owned by pith
    // for the duration of the wait; `ev` (when used) is a valid event on this
    // stack. DEL passes a null event as the kernel allows.
    let rc = unsafe { libc::epoll_ctl(epfd, op, fd, ev_ptr) };
    if rc == 0 {
        0
    } else {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }
}

/// drain the eventfd's counter so its level-triggered readiness clears.
fn drain_eventfd(eventfd: RawFd) {
    let mut buf: u64 = 0;
    // SAFETY: reading 8 bytes from our own nonblocking eventfd into a local; a
    // single read fully drains an eventfd counter, and EAGAIN is fine.
    unsafe {
        libc::read(
            eventfd,
            &mut buf as *mut u64 as *mut libc::c_void,
            std::mem::size_of::<u64>(),
        );
    }
}
