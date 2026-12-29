use super::registry::*;
use super::*;
use std::collections::BinaryHeap;

fn test_outcome(initial_state: u64) -> (&'static AtomicU64, u64) {
    let cell: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(pack_outcome(1, initial_state))));
    (cell, 1)
}

fn outcome_state(cell: &AtomicU64, expected_seq: u64) -> u64 {
    let word = cell.load(AtomicOrdering::Acquire);
    assert_eq!(word >> SEQ_SHIFT, expected_seq);
    word & STATE_MASK
}

#[test]
fn deadline_ordering_is_soonest_first() {
    let now = Instant::now();
    let mut heap: BinaryHeap<std::cmp::Reverse<Deadline>> = BinaryHeap::new();
    heap.push(std::cmp::Reverse(Deadline {
        at: now + Duration::from_millis(50),
        seq: 1,
        target: DeadlineTarget::Io {
            fd: 3,
            interest: Interest::Read,
        },
    }));
    heap.push(std::cmp::Reverse(Deadline {
        at: now + Duration::from_millis(10),
        seq: 2,
        target: DeadlineTarget::Timer,
    }));
    // the nearer deadline (10ms) must come out first.
    assert_eq!(heap.pop().unwrap().0.seq, 2);
    assert_eq!(heap.pop().unwrap().0.seq, 1);
}

// close-during-wait: a task blocked reading an fd that another task closes
// must be woken with a CLOSED outcome (so its wait_io returns an error and the
// task unwinds and reclaims its stack/slot), not silently dropped and parked
// forever. we register a waiter by hand and drive on_close directly, since
// wait_io itself needs a live coroutine to suspend into. the fd is a bogus
// value that no real socket test uses, so the epoll DEL just fails harmlessly.
#[test]
fn on_close_wakes_parked_waiter_with_closed_outcome() {
    let poller = poller(0);
    let fd: RawFd = 424_242;
    let (outcome, outcome_seq) = test_outcome(PENDING);
    {
        let mut inner = lock_inner(poller);
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.push_waiter(
            fd,
            Interest::Read,
            Waiter {
                // a task id far beyond any real task: green::wake finds no
                // such block and no-ops, which is all we need to exercise
                // on_close.
                task: usize::MAX,
                seq,
                outcome_seq,
                outcome,
            },
        );
        inner.fds.insert(
            fd,
            FdReg {
                ready: 0,
                armed: READY_READ,
            },
        );
        crate::fd_handle::mark_poller(fd, 0);
    }

    on_close(fd);

    // the waiter's outcome was flipped to CLOSED (wait_io maps that to -1), and
    // the registry no longer holds the waiter or the fd.
    assert_eq!(outcome_state(outcome, outcome_seq), CLOSED);
    assert_eq!(crate::fd_handle::poller_mask(fd), 0);
    let inner = lock_inner(poller);
    assert!(inner.waiters.get(&(fd, Interest::Read)).is_none());
    assert!(inner.fds.get(&fd).is_none());
}

// the two timer tests share the one process-global registry, so they must
// not interleave with each other (cargo runs tests concurrently).
static TIMER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// a timer registration must land in the timers map and the deadline heap,
// and, once the sweep runs past it, resolve to TIMED_OUT with the entry
// gone and no fd touched. driven by hand (register_timer + collect_expired)
// because a real sleep_task needs a live coroutine to suspend into.
#[test]
fn timer_registers_expires_and_wakes() {
    let _guard = TIMER_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let poller = poller(0);
    let (outcome, outcome_seq) = test_outcome(PENDING);
    let at = Instant::now() + Duration::from_millis(5);
    register_timer(poller, at, usize::MAX, outcome_seq, outcome);

    // identify our entry by its outcome cell address, not by map emptiness:
    // the registry is global and other tests may hold entries of their own.
    let ours = |inner: &Inner| {
        inner
            .timers
            .values()
            .any(|w| std::ptr::eq(w.outcome, outcome))
    };

    let mut to_wake = WakeBuf::new();
    {
        let mut inner = lock_inner(poller);
        assert!(ours(&inner));

        // not due yet: the sweep leaves it alone.
        collect_expired(&mut inner, at - Duration::from_millis(1), &mut to_wake);
        assert!(to_wake.is_empty());
        assert_eq!(outcome_state(outcome, outcome_seq), PENDING);

        // due: it resolves to TIMED_OUT, queues the task, and cleans up.
        collect_expired(&mut inner, at, &mut to_wake);
        assert!(!ours(&inner));
    }
    assert_eq!(to_wake.into_vec(), vec![usize::MAX]);
    assert_eq!(outcome_state(outcome, outcome_seq), TIMED_OUT);
}

// on_close must only close out a *pending* wait: a waiter a readiness or
// timeout already claimed keeps its terminal outcome, so a close racing a
// fire never double-resolves the wait.
#[test]
fn on_close_leaves_already_resolved_waiter() {
    let poller = poller(0);
    let fd: RawFd = 424_243;
    let (outcome, outcome_seq) = test_outcome(READY);
    {
        let mut inner = lock_inner(poller);
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.push_waiter(
            fd,
            Interest::Write,
            Waiter {
                task: usize::MAX,
                seq,
                outcome_seq,
                outcome,
            },
        );
        crate::fd_handle::mark_poller(fd, 0);
    }

    on_close(fd);

    // still READY: on_close's compare_exchange only fires on a PENDING waiter.
    assert_eq!(outcome_state(outcome, outcome_seq), READY);
}

fn socket_pair() -> (RawFd, RawFd) {
    let mut fds = [0; 2];
    // SAFETY: socketpair writes two fds into the array we pass.
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
    assert_eq!(rc, 0);
    (fds[0], fds[1])
}

#[test]
fn deadlines_of_finished_waits_do_not_pile_up() {
    let mut inner = Inner::new();
    let far = Instant::now() + Duration::from_secs(60);
    let fd: RawFd = 424_250;
    let (kept_outcome, kept_outcome_seq) = test_outcome(PENDING);
    // one wait stays pending the whole time, so its deadline must survive
    // every compaction.
    let kept = inner.next_seq;
    inner.next_seq += 1;
    inner.push_waiter(
        fd + 1,
        Interest::Read,
        Waiter {
            task: usize::MAX,
            seq: kept,
            outcome_seq: kept_outcome_seq,
            outcome: kept_outcome,
        },
    );
    inner.push_deadline(Deadline {
        at: far,
        seq: kept,
        target: DeadlineTarget::Io {
            fd: fd + 1,
            interest: Interest::Read,
        },
    });
    let shared_cell: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    for _ in 0..20_000 {
        // a wait that registers a deadline and then fires ready.
        add_read_waiter(&mut inner, fd, shared_cell);
        let seq = inner.next_seq - 1;
        inner.push_deadline(Deadline {
            at: far,
            seq,
            target: DeadlineTarget::Io {
                fd,
                interest: Interest::Read,
            },
        });
        inner.waiters.remove(&(fd, Interest::Read));
    }
    assert!(
        inner.deadlines.len() <= DEADLINE_COMPACT_MIN,
        "{} entries",
        inner.deadlines.len()
    );
    assert!(inner.deadlines.iter().any(|entry| entry.0.seq == kept));
}

fn add_read_waiter(inner: &mut Inner, fd: RawFd, cell: &'static AtomicU64) {
    let seq = inner.next_seq;
    inner.next_seq += 1;
    let outcome_seq = arm_outcome(cell);
    inner.push_waiter(
        fd,
        Interest::Read,
        Waiter {
            task: usize::MAX,
            seq,
            outcome_seq,
            outcome: cell,
        },
    );
}

/// what a poll does, minus the wait: collect the events queued on
/// `poller` and hand each fd's to `dispatch_ready`, returning the tasks to wake.
fn harvest(poller: &Poller, worker_index: usize, inner: &mut Inner) -> Vec<usize> {
    harvest_for_test(poller, worker_index, inner)
}

/// register a wait by task id; returns whether the task would park.
fn wait(
    poller: &Poller,
    worker_index: usize,
    inner: &mut Inner,
    fd: RawFd,
    interest: Interest,
    task: usize,
) -> bool {
    let cell: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    matches!(
        register_io(poller.sys().unwrap(), worker_index, inner, fd, interest, None, task, cell),
        RegisterOutcome::Parked { .. }
    )
}

fn send_byte(fd: RawFd) {
    // SAFETY: writing one byte to a socket the test owns.
    assert_eq!(unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) }, 1);
}

fn close_fds(fds: &[RawFd]) {
    for &fd in fds {
        // SAFETY: closing fds the test opened.
        unsafe { libc::close(fd) };
    }
}

// an edge harvested while no task waits must not be lost: it leaves a
// readiness bit, the next wait consumes it instead of parking, and the
// wait after that parks again. the fd is added to epoll once, on its
// first wait, and never re-armed.
#[test]
fn an_edge_before_the_wait_is_not_lost() {
    let poller = Poller::new();
    let (a, b) = socket_pair();
    let mut inner = lock_inner(&poller);
    assert!(wait(&poller, 0, &mut inner, a, Interest::Read, 1));
    send_byte(b);
    assert_eq!(harvest(&poller, 0, &mut inner), vec![1]);
    assert_eq!(inner.waiting, 0);

    // data arrives while the task is running, not waiting.
    send_byte(b);
    assert!(harvest(&poller, 0, &mut inner).is_empty());
    assert!(
        !wait(&poller, 0, &mut inner, a, Interest::Read, 1),
        "the bit ends the wait"
    );
    assert_eq!(inner.waiting, 0);
    assert!(
        wait(&poller, 0, &mut inner, a, Interest::Read, 1),
        "the bit is consumed"
    );
    assert_eq!(inner.waiting, 1);

    // the fd stays registered: a new edge still reaches the waiter.
    send_byte(b);
    assert_eq!(harvest(&poller, 0, &mut inner), vec![1]);
    drop(inner);
    let mut to_wake = WakeBuf::new();
    close_in(&poller, 0, a, &mut to_wake);
    close_fds(&[a, b]);
}

// a reader and a writer on one fd: each edge wakes only the direction it
// reports, and a direction nobody waits on keeps its bit for later.
#[test]
fn a_reader_and_a_writer_share_an_fd() {
    let poller = Poller::new();
    let (a, b) = socket_pair();
    let mut inner = lock_inner(&poller);
    assert!(wait(&poller, 0, &mut inner, a, Interest::Read, 1));
    assert!(wait(&poller, 0, &mut inner, a, Interest::Write, 2));
    // the add reports the socket as already writable, which wakes the
    // writer and leaves the reader parked.
    assert_eq!(harvest(&poller, 0, &mut inner), vec![2]);
    assert_eq!(inner.waiting, 1);

    send_byte(b);
    assert_eq!(harvest(&poller, 0, &mut inner), vec![1]);
    // On epoll, a single event reports all currently ready directions (so
    // EPOLLOUT is also set with no writer waiting). On kqueue, EVFILT_READ and
    // EVFILT_WRITE are separate edge filters so a read edge does not re-emit
    // EVFILT_WRITE.
    #[cfg(target_os = "linux")]
    {
        let write_bit = Interest::Write.ready_bit();
        assert_eq!(
            inner.fds.get(&a).map(|reg| reg.ready & write_bit),
            Some(write_bit)
        );
        assert!(!wait(&poller, 0, &mut inner, a, Interest::Write, 2));
    }
    drop(inner);
    let mut to_wake = WakeBuf::new();
    close_in(&poller, 0, a, &mut to_wake);
    close_fds(&[a, b]);
}

#[test]
fn pipe_read_end_registers_wakes_on_write_and_eof() {
    let poller = Poller::new();
    let mut fds = [0; 2];
    // SAFETY: pipe writes two fds into our local array.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read_end, write_end) = (fds[0], fds[1]);

    let mut inner = lock_inner(&poller);
    // Registering a read-only pipe end for Read must succeed on both epoll and
    // kqueue (kqueue arms EVFILT_READ lazily without attempting EVFILT_WRITE).
    assert!(wait(&poller, 0, &mut inner, read_end, Interest::Read, 10));
    send_byte(write_end);
    assert_eq!(harvest(&poller, 0, &mut inner), vec![10]);

    // Drain the byte so the next wait blocks until EOF.
    let mut byte = 0u8;
    // SAFETY: reading one byte from our open pipe read end.
    assert_eq!(
        unsafe { libc::read(read_end, &mut byte as *mut u8 as *mut libc::c_void, 1) },
        1
    );
    assert!(wait(&poller, 0, &mut inner, read_end, Interest::Read, 11));

    // Closing the write end delivers hangup / EV_EOF and wakes the reader.
    close_fds(&[write_end]);
    assert_eq!(harvest(&poller, 0, &mut inner), vec![11]);
    drop(inner);
    let mut to_wake = WakeBuf::new();
    close_in(&poller, 0, read_end, &mut to_wake);
    close_fds(&[read_end]);
}

#[test]
fn reactor_notify_wakes_blocking_poll() {
    let _guard = TIMER_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let poller = poller(0);
    // Park a dummy timer far in the future so `idle_wait` enters the OS reactor
    // (`WAIT_REACTOR`: epoll_wait / kevent) rather than the condvar fast path.
    let (outcome, outcome_seq) = test_outcome(PENDING);
    let far = Instant::now() + Duration::from_secs(60);
    register_timer(poller, far, usize::MAX, outcome_seq, outcome);

    let notifier = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(25));
        notify(0);
    });
    let start = Instant::now();
    let timed_out = idle_wait(0, Duration::from_secs(5));
    let elapsed = start.elapsed();
    notifier.join().expect("notifier panicked");

    assert!(!timed_out, "expected notify() to wake reactor before timeout");
    assert!(
        elapsed < Duration::from_secs(2),
        "reactor wake took too long: {elapsed:?}"
    );

    // Clean up our dummy timer so later tests do not see it.
    let mut inner = lock_inner(poller);
    inner
        .timers
        .retain(|_, w| !std::ptr::eq(w.outcome, outcome));
    inner.publish(&poller.busy, &poller.nearest_deadline_ns);
}

// a close wakes the fd's waiters and takes it out of the set, with any
// readiness bits it had, so a new fd that reuses the number is added again
// on its first wait and reported.
#[test]
fn a_closed_fd_number_is_registered_again() {
    let poller = Poller::new();
    let (a, b) = socket_pair();
    let cell: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    let mut inner = lock_inner(&poller);
    let RegisterOutcome::Parked { outcome_seq, .. } =
        register_io(poller.sys().unwrap(), 0, &mut inner, a, Interest::Read, None, 1, cell)
    else {
        panic!("expected wait to park");
    };
    // the add reports the socket writable: a write bit with no writer.
    assert!(harvest(&poller, 0, &mut inner).is_empty());
    drop(inner);

    let mut to_wake = WakeBuf::new();
    close_in(&poller, 0, a, &mut to_wake);
    assert_eq!(to_wake.into_vec(), vec![1]);
    assert_eq!(outcome_state(cell, outcome_seq), CLOSED);
    close_fds(&[a, b]);

    let (c, d) = socket_pair();
    let mut inner = lock_inner(&poller);
    assert!(!inner.fds.contains_key(&c));
    assert_eq!(inner.waiting, 0);
    assert!(
        wait(&poller, 0, &mut inner, c, Interest::Write, 3),
        "no bit survives the close"
    );
    assert_eq!(harvest(&poller, 0, &mut inner), vec![3]);
    assert!(wait(&poller, 0, &mut inner, c, Interest::Read, 4));
    send_byte(d);
    assert_eq!(harvest(&poller, 0, &mut inner), vec![4]);
    drop(inner);
    let mut to_wake = WakeBuf::new();
    close_in(&poller, 0, c, &mut to_wake);
    close_fds(&[c, d]);
}

#[test]
fn failed_add_returns_failed_without_parking_waiter() {
    let poller = Poller::new();
    let cell: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    let mut inner = lock_inner(&poller);
    let reg = register_io(poller.sys().unwrap(), 0, &mut inner, -1, Interest::Read, None, 99, cell);
    assert!(matches!(reg, RegisterOutcome::Failed));
    assert_eq!(inner.waiting, 0);
    assert!(!inner.fds.contains_key(&-1));
}

#[test]
fn orphan_self_disarm_removes_migrated_fd_from_old_poller() {
    let poller0 = Poller::new();
    let poller1 = Poller::new();
    let (a, b) = socket_pair();

    // First wait lands on worker 0; event arrives and wakes waiter on worker 0.
    {
        let mut inner0 = lock_inner(&poller0);
        assert!(wait(&poller0, 0, &mut inner0, a, Interest::Read, 100));
        send_byte(b);
        assert_eq!(harvest(&poller0, 0, &mut inner0), vec![100]);
        assert!(inner0.fds.contains_key(&a));
    }
    assert_ne!(crate::fd_handle::poller_mask(a) & (1u64 << 0), 0);
    assert_eq!(crate::fd_handle::last_poller(a), Some(0));

    // Drain the byte so subsequent writes trigger fresh edges.
    let mut byte = 0u8;
    // SAFETY: reading one byte from our open socket pair.
    assert_eq!(
        unsafe { libc::read(a, &mut byte as *mut u8 as *mut libc::c_void, 1) },
        1
    );

    // Task migrates to worker 1 and registers a read wait on poller 1.
    {
        let mut inner1 = lock_inner(&poller1);
        assert!(wait(&poller1, 1, &mut inner1, a, Interest::Read, 100));
        // Consume initial writable edge if epoll emitted one.
        let _ = harvest(&poller1, 1, &mut inner1);
    }
    assert_eq!(crate::fd_handle::last_poller(a), Some(1));
    assert_eq!(
        crate::fd_handle::poller_mask(a) & ((1u64 << 0) | (1u64 << 1)),
        (1u64 << 0) | (1u64 << 1)
    );

    // Next readiness event arrives: poller 0 has no waiters and sees
    // last_poller(a) == Some(1) != 0, so it self-disarms `a` and clears bit 0.
    send_byte(b);
    {
        let mut inner0 = lock_inner(&poller0);
        assert!(harvest(&poller0, 0, &mut inner0).is_empty());
        assert!(!inner0.fds.contains_key(&a));
        assert!(inner0.waiters.get(&(a, Interest::Read)).is_none());
        assert!(inner0.waiters.get(&(a, Interest::Write)).is_none());
    }
    assert_eq!(crate::fd_handle::poller_mask(a) & (1u64 << 0), 0);
    assert_ne!(crate::fd_handle::poller_mask(a) & (1u64 << 1), 0);

    // Meanwhile poller 1 still wakes its waiter cleanly!
    {
        let mut inner1 = lock_inner(&poller1);
        assert_eq!(harvest(&poller1, 1, &mut inner1), vec![100]);
    }

    let mut to_wake = WakeBuf::new();
    close_in(&poller1, 1, a, &mut to_wake);
    assert_eq!(crate::fd_handle::poller_mask(a), 0);
    close_fds(&[a, b]);
}

#[test]
fn wake_buf_inline_and_overflow_preserve_order() {
    let mut empty = WakeBuf::new();
    assert!(empty.is_empty());
    empty.push(42);
    assert!(!empty.is_empty());
    assert_eq!(empty.into_vec(), vec![42]);

    let mut exact = WakeBuf::new();
    for i in 0..WAKE_BUF_INLINE {
        exact.push(i);
    }
    assert_eq!(exact.into_vec(), (0..WAKE_BUF_INLINE).collect::<Vec<_>>());

    let mut spilled = WakeBuf::new();
    for i in 0..(WAKE_BUF_INLINE + 75) {
        spilled.push(i * 3 + 1);
    }
    assert_eq!(
        spilled.into_vec(),
        (0..(WAKE_BUF_INLINE + 75))
            .map(|i| i * 3 + 1)
            .collect::<Vec<_>>()
    );
}

#[test]
fn outcome_seq_prevents_stale_waiter_resolution() {
    let cell: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    let seq1 = arm_outcome(cell);
    let stale = Waiter {
        task: 7,
        seq: 1,
        outcome_seq: seq1,
        outcome: cell,
    };
    // Task moved on to its next wait on the same SyncBlock cell.
    let seq2 = arm_outcome(cell);
    assert_ne!(seq1, seq2);

    let mut to_wake = WakeBuf::new();
    stale.resolve(CLOSED, &mut to_wake);
    assert!(to_wake.is_empty(), "stale waiter must not wake new wait");
    assert_eq!(outcome_state(cell, seq2), PENDING);

    let current = Waiter {
        task: 7,
        seq: 2,
        outcome_seq: seq2,
        outcome: cell,
    };
    current.resolve(READY, &mut to_wake);
    assert_eq!(to_wake.into_vec(), vec![7]);
    assert_eq!(outcome_state(cell, seq2), READY);
}

#[test]
fn poll_ready_skips_inner_lock_when_no_events_and_deadline_future() {
    let _guard = TIMER_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let poller = poller(0);
    let (outcome, outcome_seq) = test_outcome(PENDING);
    let far = Instant::now() + Duration::from_secs(60);
    register_timer(poller, far, usize::MAX, outcome_seq, outcome);
    // Drain any prior eventfd wakeup left by earlier tests sharing worker 0.
    let _ = poll_ready(0);

    // Hold `poller(0).inner` while another thread calls `poll_ready(0)`.
    // Because no kernel events are ready and `nearest_deadline_ns` is 60s away,
    // `poll_ready(0)` must return `false` without attempting to lock `inner`.
    let inner_guard = lock_inner(poller);
    let probe = std::thread::spawn(|| poll_ready(0));
    let woke = probe.join().expect("poll_ready panicked");
    assert!(!woke);
    drop(inner_guard);

    let mut inner = lock_inner(poller);
    inner
        .timers
        .retain(|_, w| !std::ptr::eq(w.outcome, outcome));
    inner.publish(&poller.busy, &poller.nearest_deadline_ns);
}
