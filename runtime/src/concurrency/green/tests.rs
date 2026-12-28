use super::*;

fn push_next_local(cache: &mut WorkerCache, fifo: &mut PinnedQueue, id: TaskId) {
    if let Some(prev) = cache.push_runnext(id) {
        fifo.push(prev);
    }
}

fn pop_pinned_local(cache: &mut WorkerCache, fifo: &mut PinnedQueue) -> Option<TaskId> {
    match cache.try_pop_runnext(|| !fifo.is_empty()) {
        Ok(Some(id)) => Some(id),
        Ok(None) => fifo.pop(),
        Err(()) => fifo.pop().or_else(|| cache.runnext.take()),
    }
}

// a pair of tasks handing off to each other on one worker refills the
// affinity slot on every exchange, which is exactly the shape that used to
// leapfrog the fifo forever: `pop` empties the slot before `push_runnext` puts
// the partner back, so the displace-on-occupied rule never fires. the fifo
// has to get a turn anyway.
#[test]
fn a_ping_ponging_pair_cannot_starve_the_fifo() {
    let mut cache = WorkerCache::default();
    let mut q = PinnedQueue::default();
    q.push(99); // a third task, waiting behind the pair
    let mut partner = 1;
    for exchange in 0..(MAX_AFFINITY_STREAK as usize * 2) {
        push_next_local(&mut cache, &mut q, partner);
        if pop_pinned_local(&mut cache, &mut q) == Some(99) {
            // the fifo got its turn; the pair is still queued and running.
            assert!(exchange > 0, "the slot should win at least once first");
            assert_eq!(cache.runnext, Some(partner), "runnext partner must not be dropped");
            return;
        }
        partner = if partner == 1 { 2 } else { 1 };
    }
    panic!("the fifo never ran in {} exchanges", MAX_AFFINITY_STREAK as usize * 2);
}

// the streak only costs a turn when someone is actually waiting: with an
// empty fifo the slot keeps running, however long the pair goes on.
#[test]
fn the_streak_costs_nothing_with_an_empty_fifo() {
    let mut cache = WorkerCache::default();
    let mut q = PinnedQueue::default();
    for _ in 0..(MAX_AFFINITY_STREAK as usize * 4) {
        push_next_local(&mut cache, &mut q, 7);
        assert_eq!(pop_pinned_local(&mut cache, &mut q), Some(7));
    }
    assert!(cache.runnext.is_none());
    assert!(q.is_empty());
}

// a second same-worker wake while the slot is still full displaces the first
// to the back rather than dropping it.
#[test]
fn a_displaced_slot_task_goes_to_the_back_of_the_fifo() {
    let mut cache = WorkerCache::default();
    let mut q = PinnedQueue::default();
    q.push(50);
    push_next_local(&mut cache, &mut q, 10);
    push_next_local(&mut cache, &mut q, 20);
    assert_eq!(pop_pinned_local(&mut cache, &mut q), Some(20));
    assert_eq!(pop_pinned_local(&mut cache, &mut q), Some(50));
    assert_eq!(pop_pinned_local(&mut cache, &mut q), Some(10));
    assert!(cache.runnext.is_none());
    assert!(q.is_empty());
}

// a coroutine that returns a constant, driven straight through: no pith,
// no FFI. exercises the corosensei integration in isolation.
#[test]
fn coroutine_runs_to_completion() {
    let mut coro: Coroutine<(), (), i64> = Coroutine::new(|_y, _in| 42);
    match coro.resume(()) {
        CoroutineResult::Return(v) => assert_eq!(v, 42),
        CoroutineResult::Yield(()) => panic!("unexpected yield"),
    }
}

// the preemption tests share the process-global epoch/flag and the task slab,
// so they must not run concurrently. this lock serializes them; the rest of
// the suite never touches those globals.
pub(super) static PREEMPT_TEST_LOCK: Mutex<()> = Mutex::new(());

// the overrun predicate is the single definition of "this task has run too
// long" shared by the monitor and the safe-point. check the boundary: a task
// stamped at the current epoch has not overrun, nor one stamped one epoch
// ago, since a single tick says nothing about how long it ran; a full
// quantum later it has.
#[test]
fn task_overrun_triggers_after_the_quantum() {
    assert!(!task_overrun(5, 5));
    assert!(!task_overrun(5, 6));
    assert!(task_overrun(5, 5 + QUANTUM_EPOCHS));
    assert!(task_overrun(5, 100));
    // saturating: a stale `now` behind `running_since` never reports overrun.
    assert!(!task_overrun(10, 3));
}

// off a green task (`current_task()` is None: the os-thread backend, main,
// or between tasks), the safe-point slow path must do nothing even with the
// flag forced on. this is the invariant that makes emitting the check into
// all code harmless off-green.
#[test]
fn maybe_yield_is_noop_without_running_task() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    assert!(current_task().is_none());
    PITH_PREEMPT_REQUESTED.store(1, AtomicOrdering::Relaxed);
    // must return promptly without parking; if it tried to park with no
    // running coroutine the debug_assert in park_current would fire.
    pith_green_maybe_yield();
    PITH_PREEMPT_REQUESTED.store(0, AtomicOrdering::Relaxed);
}

// full path: a green task that overruns its quantum hits a safe-point, parks,
// and is re-enqueued onto its owner worker's pinned queue, then resumes there
// and runs to completion. drives the real run_task/maybe_yield/park machinery
// on the test thread (no worker threads started), pinning the task to worker 0.
#[test]
fn maybe_yield_parks_and_requeues_on_owner() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // act as worker 0 for the duration of this test.
    set_current_worker(Some(0));

    // a task body that, on its first resume, simulates the monitor observing
    // time pass (bumps the epoch past the quantum) and then hits a safe-point;
    // after it is resumed the second time it runs to completion.
    let coro = TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            PREEMPT_EPOCH.fetch_add(QUANTUM_EPOCHS + 1, AtomicOrdering::Relaxed);
            pith_green_maybe_yield();
            99
        },
    );

    let id = push_ready_task(coro);

    // force the flag on so the safe-point takes its slow path.
    PITH_PREEMPT_REQUESTED.store(1, AtomicOrdering::Relaxed);

    // first resume: the body overruns and parks at the safe-point. run_task's
    // yield path must see the preempt flag and re-enqueue onto owner 0's
    // lowest-priority deferred queue.
    run_task(id);
    {
        let word = sync_block(id).unwrap().word.load(AtomicOrdering::Acquire);
        assert_eq!(word_owner(word), Some(0), "task should pin to worker 0");
        assert_eq!(word & S_STATE_MASK, S_READY, "should be re-enqueued, not parked");
    }
    {
        let mut deferred = scheduler().workers[0]
            .deferred
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            deferred.pop_front(),
            Some(id),
            "preempted task should be on owner's deferred queue"
        );
    }

    // second resume: runs to completion, records the result.
    run_task(id);
    assert_eq!(completion(id), Some(99));

    PITH_PREEMPT_REQUESTED.store(0, AtomicOrdering::Relaxed);
    set_current_worker(None);
}

#[test]
fn arm_and_clear_worker_preempt_updates_doorbell_and_preserves_gc_bit() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let worker = &scheduler().workers[0];
    clear_worker_preempt(worker);
    clear_gc_preempt();
    PITH_PREEMPT_REQUESTED.store(0, AtomicOrdering::SeqCst);

    // Simulate worker 0 running a task at resumes = 7.
    worker.resumes.store(7, AtomicOrdering::SeqCst);
    worker.running_task.store(1, AtomicOrdering::SeqCst);

    // Arming increments doorbell once; re-arming is idempotent.
    arm_worker_preempt(worker, 7);
    assert_eq!(worker.preempt_state.load(AtomicOrdering::SeqCst), PREEMPT_ARMED);
    assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 1);
    arm_worker_preempt(worker, 7);
    assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 1);

    // Raising GC bit touches bit 31 only; clearing the worker drops low bits to 0
    // while keeping bit 31 intact.
    set_gc_preempt();
    assert_eq!(
        PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst),
        PREEMPT_GC_STOP_BIT | 1
    );
    clear_worker_preempt(worker);
    assert_eq!(worker.preempt_state.load(AtomicOrdering::SeqCst), PREEMPT_IDLE);
    assert_eq!(
        PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst),
        PREEMPT_GC_STOP_BIT
    );

    // Re-arm worker while GC bit is set, then clear GC bit: worker count stays 1.
    arm_worker_preempt(worker, 7);
    clear_gc_preempt();
    assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 1);
    clear_worker_preempt(worker);
    assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 0);

    // Stale resumes count rolls back immediately without leaving doorbell raised.
    arm_worker_preempt(worker, 6);
    assert_eq!(worker.preempt_state.load(AtomicOrdering::SeqCst), PREEMPT_IDLE);
    assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 0);

    // Idle worker (`running_task == 0`) also rolls back immediately.
    worker.running_task.store(0, AtomicOrdering::SeqCst);
    arm_worker_preempt(worker, 7);
    assert_eq!(worker.preempt_state.load(AtomicOrdering::SeqCst), PREEMPT_IDLE);
    assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 0);
}

#[test]
fn maybe_yield_clears_worker_doorbell_immediately_on_preemption() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let worker = &scheduler().workers[0];
    clear_worker_preempt(worker);
    clear_gc_preempt();
    PITH_PREEMPT_REQUESTED.store(0, AtomicOrdering::SeqCst);
    set_current_worker(Some(0));

    let coro = TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            // Simulate monitor arming worker 0 after quantum overrun.
            let w = &scheduler().workers[0];
            let res = w.resumes.load(AtomicOrdering::SeqCst);
            PREEMPT_EPOCH.fetch_add(QUANTUM_EPOCHS + 1, AtomicOrdering::Relaxed);
            arm_worker_preempt(w, res);
            assert_eq!(PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst), 1);
            pith_green_maybe_yield();
            77
        },
    );

    let id = push_ready_task(coro);
    run_task(id);
    // Doorbell must already be back to 0 immediately upon preemption yield,
    // without waiting for another monitor tick.
    assert_eq!(
        PITH_PREEMPT_REQUESTED.load(AtomicOrdering::SeqCst),
        0,
        "doorbell should clear immediately when the armed worker yields"
    );
    assert_eq!(
        worker.preempt_state.load(AtomicOrdering::SeqCst),
        PREEMPT_IDLE
    );
    {
        let mut deferred = worker.deferred.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(deferred.pop_front(), Some(id));
    }
    run_task(id);
    assert_eq!(completion(id), Some(77));
    set_current_worker(None);
}

// arm a Ready task wrapping `coro` the way `green_spawn` does, without
// enqueueing it, and return its id. shared by the tests that drive
// `run_task` by hand.
fn push_ready_task(coro: TaskCoroutine) -> TaskId {
    spawn_unqueued(coro).0
}

fn spawn_unqueued(coro: TaskCoroutine) -> (TaskId, i64) {
    let id = alloc_id();
    let generation = scheduler().sync.ensure(id).arm(SendCoroutine(coro), StackBounds::UNKNOWN, 0);
    (id, make_handle(id, generation))
}

// the result a finished task recorded, or `None` while it has not finished.
fn completion(id: TaskId) -> Option<i64> {
    sync_block(id).unwrap().is_done_with_result()
}

// a task whose body returns `value` straight away.
fn returning(value: i64) -> TaskCoroutine {
    TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            value
        },
    )
}

// the panic boundary: a green task whose body panics (a pith trap or an FFI
// panic surfaces exactly as a Rust panic unwinding out of the coroutine) must
// NOT take the worker down with it. run_task's `catch_unwind` catches the
// panic, marks the task done (so its awaiters unblock instead of hanging),
// drops the dead coroutine, and returns normally; the same worker then goes on
// to run the next task. drives run_task directly on the test thread, standing
// in for a worker, so a missing boundary would unwind this test and fail it.
#[test]
fn panicking_task_marks_done_and_keeps_worker_alive() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_current_worker(Some(0));

    let coro = TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            panic!("boom from a green task");
        },
    );
    let id = push_ready_task(coro);

    // must return, not unwind. without the boundary this call propagates the
    // panic and the test aborts.
    run_task(id);

    // the task is recorded done with a zero result, so an awaiter unblocks
    // with a defined outcome rather than hanging, and its coroutine is
    // dropped (never re-enqueued).
    assert_eq!(completion(id), Some(0), "a failed task reports a zero result");
    let block = sync_block(id).unwrap();
    assert_eq!(
        block.word.load(AtomicOrdering::Acquire) & S_STATE_MASK,
        S_DONE,
        "the scheduling word must retire so late wakes no-op"
    );
    // SAFETY: the task is Done, so nothing else touches its cells.
    assert!(
        unsafe { (*block.coro.get()).is_none() },
        "dead coroutine must not be put back"
    );
    // the worker (this thread) survived: a fresh task still runs to completion.
    let id2 = push_ready_task(returning(7));
    run_task(id2);
    assert_eq!(completion(id2), Some(7), "worker still runs tasks after a panic");

    set_current_worker(None);
}

// awaiting a finished task returns its result and retires it: the handle
// stops resolving, and the id comes back at a new generation, so the old
// handle can never name the task that reuses the block.
#[test]
fn await_retires_the_task_and_its_handle() {
    let (id, handle) = spawn_unqueued(returning(5));
    run_task(id);
    assert_eq!(green_is_done(handle), 1);
    assert_eq!(green_await(handle), Some(5));
    assert_eq!(green_is_done(handle), 0, "a retired handle names no task");
    assert_eq!(green_await(handle), None, "await consumes the handle");

    let block = sync_block(id).unwrap();
    assert!(!block.is_live());
    assert_ne!(Some((id, block.generation())), split_handle(handle));
}

// a handle of another generation finds nothing and never blocks.
#[test]
fn a_stale_generation_resolves_to_no_task() {
    let (id, handle) = spawn_unqueued(returning(1));
    let (_, generation) = split_handle(handle).unwrap();
    let stale = make_handle(id, generation.wrapping_add(1) & GEN_MASK);
    assert_eq!(green_is_done(stale), 0);
    assert_eq!(green_await(stale), None);
    green_detach(stale);
    run_task(id);
    assert_eq!(green_await(handle), Some(1), "the real handle still works");
}

// detaching a running task retires it when it finishes.
#[test]
fn a_detached_task_retires_when_it_finishes() {
    let (id, handle) = spawn_unqueued(returning(3));
    green_detach(handle);
    assert!(sync_block(id).unwrap().is_live(), "still running");
    run_task(id);
    assert!(!sync_block(id).unwrap().is_live());
    assert_eq!(green_await(handle), None);
}

// detaching a finished task retires it at once.
#[test]
fn detaching_a_finished_task_retires_it_at_once() {
    let (id, handle) = spawn_unqueued(returning(3));
    run_task(id);
    green_detach(handle);
    assert!(!sync_block(id).unwrap().is_live());
    green_detach(handle);
}

// the scheduling-word owner packing: 0 means unpinned, worker indices
// round-trip through the owner bits, and the owner bits never collide with
// the state or flag bits.
#[test]
fn scheduling_word_owner_round_trips() {
    assert_eq!(word_owner(S_READY), None);
    assert_eq!(word_owner(S_PARKED | owner_bits(0)), Some(0));
    assert_eq!(word_owner(S_RUNNING | S_WAKE_PENDING | owner_bits(7)), Some(7));
    assert_eq!(
        owner_bits(3) & (S_STATE_MASK | S_WAKE_PENDING | S_PREEMPT_PENDING),
        0
    );
}

// a wake against an id no task has ever had must be a harmless no-op: the
// reactor can probe ids far beyond any real task (see netpoll.rs).
#[test]
fn wake_on_never_used_id_is_noop() {
    wake(ARENA_CHUNK * ARENA_SPINE + 5); // beyond the spine entirely
    wake(ARENA_CHUNK * (ARENA_SPINE - 1)); // in range, chunk never allocated
}

/// set in the child half of the arena-bound case below.
const ARENA_BOUND_CHILD: &str = "PITH_GREEN_ARENA_BOUND";

// arming a sync block past the end of the spine has to stop the process with
// a diagnostic. it used to `panic!`, which on this path is far worse than a
// crash: `ensure` runs on the spawn path, inside whatever task called spawn,
// and `run_task` catches every panic a task raises, so the spawning task
// would die with `join.done` never set and its awaiters would block forever,
// with nothing on stderr to say why.
//
// `ensure` exits, so the case runs this test binary again as a child and the
// parent asserts on how the child died.
#[test]
fn arming_past_the_arena_spine_stops_the_process() {
    if std::env::var(ARENA_BOUND_CHILD).is_ok() {
        scheduler().sync.ensure(ARENA_CHUNK * ARENA_SPINE);
        unreachable!("ensure past the spine returned instead of stopping the process");
    }

    let exe = std::env::current_exe().expect("test binary path");
    let output = std::process::Command::new(exe)
        .args([
            "concurrency::green::tests::arming_past_the_arena_spine_stops_the_process",
            "--exact",
            "--nocapture",
        ])
        .env(ARENA_BOUND_CHILD, "1")
        .output()
        .expect("re-run the test binary");
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected a clean exit(1), got {:?}. stderr:\n{stderr}",
        output.status
    );
    assert!(
        stderr.contains("exceeds the sync arena bound"),
        "the diagnostic should name the bound. stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "the trap must not surface as a rust panic. stderr:\n{stderr}"
    );
}

// the full park -> wake -> resume cycle on the lock-free scheduling word: a
// task that parks with no pending flag reads Parked and sits in no queue;
// wake() claims it (Parked -> Ready) and enqueues it on its owner's pinned
// queue exactly once; a second wake while Ready is a no-op; the resumed
// task runs to completion and retires to Done.
#[test]
fn parked_task_wakes_once_onto_owner_pinned_queue() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_current_worker(Some(0));
    // start from an empty pinned queue so the assertions below see only
    // this test's enqueues.
    while scheduler().workers[0]
        .pinned
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pop()
        .is_some()
    {}

    let coro = TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            park_current(current_task().expect("test body runs inside a task"));
            21
        },
    );
    let id = push_ready_task(coro);

    // first resume: the body parks with no pending flag.
    run_task(id);
    let block = sync_block(id).unwrap();
    assert_eq!(
        block.word.load(AtomicOrdering::Acquire) & S_STATE_MASK,
        S_PARKED
    );
    assert!(scheduler().workers[0]
        .pinned
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_empty());

    // wake claims Parked -> Ready and enqueues on the owner's pinned queue.
    wake(id);
    let word = block.word.load(AtomicOrdering::Acquire);
    assert_eq!(word & S_STATE_MASK, S_READY);
    assert_eq!(word_owner(word), Some(0), "task stays pinned to its owner");
    // a second wake while Ready must not enqueue again.
    wake(id);
    {
        let mut pinned = scheduler().workers[0]
            .pinned
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert_eq!(pinned.pop(), Some(id));
        assert!(pinned.is_empty(), "a Ready task must not be double-enqueued");
    }

    run_task(id);
    assert_eq!(completion(id), Some(21));
    assert_eq!(
        block.word.load(AtomicOrdering::Acquire) & S_STATE_MASK,
        S_DONE
    );

    set_current_worker(None);
}

// a task woken onto a busy owner's pinned fifo can be taken by an idle
// peer, which becomes its owner. an owner that is not running anything is
// left alone, since it is about to drain the queue itself.
#[test]
fn idle_peer_steals_from_a_busy_owners_pinned_queue() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if scheduler().workers.len() < 2 {
        return;
    }
    set_current_worker(Some(0));
    let owner = &scheduler().workers[0];
    while owner.pinned.lock().unwrap_or_else(|p| p.into_inner()).pop().is_some() {}

    let coro = TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            park_current(current_task().expect("test body runs inside a task"));
            34
        },
    );
    let id = push_ready_task(coro);
    run_task(id);

    // a wake from outside the pool keeps the owner and goes on the fifo.
    set_current_worker(None);
    wake(id);
    let block = sync_block(id).unwrap();
    assert_eq!(word_owner(block.word.load(AtomicOrdering::Acquire)), Some(0));
    assert_eq!(owner.pinned_fifo.load(AtomicOrdering::Relaxed), 1);

    let mut watch = PinWatch::new();
    owner.running_task.store(0, AtomicOrdering::Relaxed);
    assert_eq!(
        steal_pinned(0, 1, &mut watch),
        None,
        "an idle owner drains its own queue"
    );

    // the first look at a busy owner only records its resume count; a later
    // look that finds the count unchanged after `PIN_STEAL_WAIT` takes the task.
    owner.running_task.store(usize::MAX, AtomicOrdering::Relaxed);
    assert_eq!(
        steal_pinned(0, 1, &mut watch),
        None,
        "a busy owner is watched before it is robbed"
    );
    std::thread::sleep(PIN_STEAL_WAIT * 2);
    assert_eq!(steal_pinned(0, 1, &mut watch), Some(id));
    owner.running_task.store(0, AtomicOrdering::Relaxed);
    assert_eq!(owner.pinned_fifo.load(AtomicOrdering::Relaxed), 0);
    let word = block.word.load(AtomicOrdering::Acquire);
    assert_eq!(word & S_STATE_MASK, S_READY);
    assert_eq!(word_owner(word), Some(1), "the thief owns the task now");

    set_current_worker(Some(1));
    run_task(id);
    assert_eq!(completion(id), Some(34));
    set_current_worker(None);
}

// tasks woken onto a worker whose system call doesn't return go to workers that
// aren't in a call themselves, which own them from then on.
#[test]
fn tasks_behind_a_stuck_call_are_handed_out() {
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let workers = &scheduler().workers;
    if workers.len() < 4 {
        return;
    }
    while take_pinned_on_0().is_some() {}
    let ids: Vec<TaskId> = (0..3)
        .map(|n| {
            let coro = TaskCoroutine::with_stack(
                corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
                move |yielder: &TaskYielder, _input: ()| -> i64 {
                    let _finish = publish_yielder(yielder as *const TaskYielder);
                    park_current(current_task().expect("test body runs inside a task"));
                    n
                },
            );
            set_current_worker(Some(0));
            let id = push_ready_task(coro);
            run_task(id);
            set_current_worker(None);
            wake(id);
            id
        })
        .collect();

    // worker 2 is in a call too, so 1 and 3 share the tasks
    workers[2].calls.store(1, AtomicOrdering::SeqCst);
    hand_out_pinned(0, 4);
    workers[2].calls.store(2, AtomicOrdering::SeqCst);
    assert_eq!(workers[0].pinned_fifo.load(AtomicOrdering::Relaxed), 0);
    let owners: Vec<_> = ids
        .iter()
        .map(|&id| word_owner(sync_block(id).unwrap().word.load(AtomicOrdering::Acquire)))
        .collect();
    assert_eq!(owners, [Some(1), Some(3), Some(1)]);

    for (n, (&id, owner)) in ids.iter().zip(owners).enumerate() {
        let mut pinned = workers[owner.unwrap()].pinned.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(pinned.pop(), Some(id));
        drop(pinned);
        set_current_worker(owner);
        run_task(id);
        assert_eq!(completion(id), Some(n as i64));
    }
    for w in [1, 3] {
        workers[w].pinned_total.store(0, AtomicOrdering::SeqCst);
        workers[w].pinned_fifo.store(0, AtomicOrdering::Relaxed);
    }
    set_current_worker(None);
}

// the run queue entry a wake left on worker 0's pinned queue, which the tests
// below take off by hand before they resume the task.
fn take_pinned_on_0() -> Option<TaskId> {
    scheduler().workers[0]
        .pinned
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pop()
}

fn state_of(id: TaskId) -> u64 {
    sync_block(id).unwrap().word.load(AtomicOrdering::Acquire) & S_STATE_MASK
}

// a task body that runs `body` and returns `value`.
fn task_running(value: i64, body: impl FnOnce() + 'static) -> TaskCoroutine {
    TaskCoroutine::with_stack(
        corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack"),
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            let _finish = publish_yielder(yielder as *const TaskYielder);
            body();
            value
        },
    )
}

// a wake from elsewhere reaches a task parked in a semaphore acquire. the
// task re-checks, parks again, and must not stay listed twice: the stale
// entry would take the next release's wake from a task that is really
// waiting, which then sits parked with a permit free.
#[test]
fn a_stray_wake_leaves_no_stale_semaphore_waiter() {
    use crate::concurrency::semaphore::*;
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_current_worker(Some(0));
    while take_pinned_on_0().is_some() {}

    let sem = pith_semaphore_new(1);
    unsafe { pith_semaphore_acquire(sem) }; // no permits left
    let sem_addr = sem as usize;
    let a = push_ready_task(task_running(1, move || {
        unsafe { pith_semaphore_acquire(sem_addr as *mut PithSemaphoreHandle) };
        // then wait somewhere else, as a task does after its acquire.
        park_current(current_task().expect("inside a task"));
    }));
    run_task(a);
    assert_eq!(state_of(a), S_PARKED, "a waits for a permit");

    // the stray wake: a resumes, finds no permit, parks on the semaphore again.
    wake(a);
    assert_eq!(take_pinned_on_0(), Some(a));
    run_task(a);
    assert_eq!(state_of(a), S_PARKED);

    // a release for a: it takes the permit and parks elsewhere.
    unsafe { pith_semaphore_release(sem) };
    assert_eq!(take_pinned_on_0(), Some(a));
    run_task(a);
    assert_eq!(state_of(a), S_PARKED, "a parked past its acquire");

    let b = push_ready_task(task_running(2, move || {
        unsafe { pith_semaphore_acquire(sem_addr as *mut PithSemaphoreHandle) };
    }));
    run_task(b);
    assert_eq!(state_of(b), S_PARKED, "b waits for a permit");

    unsafe { pith_semaphore_release(sem) };
    assert_eq!(state_of(b), S_READY, "the release must wake b, the real waiter");
    assert_eq!(state_of(a), S_PARKED, "and leave a where it waits");
    assert_eq!(take_pinned_on_0(), Some(b));
    run_task(b);
    assert_eq!(completion(b), Some(2));

    wake(a);
    assert_eq!(take_pinned_on_0(), Some(a));
    run_task(a);
    assert_eq!(completion(a), Some(1));
    set_current_worker(None);
}

// the same stray wake on a wait group or mutex waiter. both wake every listed
// waiter, so a duplicate entry is a second wake for one task, which can land
// after it resumed and cut its next park short.
#[test]
fn a_stray_wake_leaves_no_duplicate_waitgroup_or_mutex_waiter() {
    use crate::concurrency::mutex::*;
    use crate::concurrency::waitgroup::*;
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_current_worker(Some(0));
    while take_pinned_on_0().is_some() {}

    let wg = pith_waitgroup_new();
    unsafe { pith_waitgroup_add(wg, 1) };
    let wg_addr = wg as usize;
    let a = push_ready_task(task_running(3, move || unsafe {
        pith_waitgroup_wait(wg_addr as *mut PithWaitGroupHandle)
    }));
    run_task(a);
    wake(a);
    assert_eq!(take_pinned_on_0(), Some(a));
    run_task(a);
    assert_eq!(state_of(a), S_PARKED);
    assert_eq!(unsafe { crate::concurrency::waitgroup::green_waiters_for_tests(wg) }, 1);
    unsafe { pith_waitgroup_done(wg) };
    assert_eq!(take_pinned_on_0(), Some(a));
    run_task(a);
    assert_eq!(completion(a), Some(3));

    let m = pith_mutex_new();
    unsafe { pith_mutex_lock(m) }; // held by this thread
    let m_addr = m as usize;
    let b = push_ready_task(task_running(4, move || unsafe {
        pith_mutex_lock(m_addr as *mut PithMutexHandle);
        pith_mutex_unlock(m_addr as *mut PithMutexHandle);
    }));
    run_task(b);
    wake(b);
    assert_eq!(take_pinned_on_0(), Some(b));
    run_task(b);
    assert_eq!(state_of(b), S_PARKED);
    assert_eq!(unsafe { crate::concurrency::mutex::green_waiters_for_tests(m) }, 1);
    unsafe { pith_mutex_unlock(m) };
    assert_eq!(take_pinned_on_0(), Some(b));
    run_task(b);
    assert_eq!(completion(b), Some(4));
    set_current_worker(None);
}

// a mutex unlock from another worker leaves the waiter on its owner, where a
// plain wake from that worker moves it. the difference is what keeps a contended
// lock from gathering its users onto one worker.
#[test]
fn a_mutex_unlock_leaves_the_waiter_on_its_owner() {
    use crate::concurrency::mutex::*;
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if scheduler().workers.len() < 2 || !scheduler().migrate {
        return;
    }
    set_current_worker(Some(0));
    while take_pinned_on_0().is_some() {}

    let m = pith_mutex_new();
    unsafe { pith_mutex_lock(m) }; // held by this thread
    let m_addr = m as usize;
    let id = push_ready_task(task_running(5, move || unsafe {
        pith_mutex_lock(m_addr as *mut PithMutexHandle);
        pith_mutex_unlock(m_addr as *mut PithMutexHandle);
    }));
    run_task(id);
    assert_eq!(state_of(id), S_PARKED);

    set_current_worker(Some(1));
    unsafe { pith_mutex_unlock(m) };
    let word = sync_block(id).unwrap().word.load(AtomicOrdering::Acquire);
    assert_eq!(word_owner(word), Some(0), "the unlock must not move the waiter");
    set_current_worker(Some(0));
    assert_eq!(take_pinned_on_0(), Some(id));
    run_task(id);
    assert_eq!(completion(id), Some(5));

    // the same park and a plain wake from worker 1 does move it.
    let other = push_ready_task(task_running(6, || {
        park_current(current_task().expect("test body runs inside a task"));
    }));
    run_task(other);
    assert_eq!(state_of(other), S_PARKED);
    set_current_worker(Some(1));
    wake(other);
    let word = sync_block(other).unwrap().word.load(AtomicOrdering::Acquire);
    assert_eq!(word_owner(word), Some(1), "a plain wake moves the task to its waker");
    let taken = scheduler().workers[1]
        .pinned
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pop();
    assert_eq!(taken, Some(other));
    run_task(other);
    assert_eq!(completion(other), Some(6));
    set_current_worker(None);
}

// a green task waits on a child with no pidfd to watch it by (macOS, linux
// before 5.3). the wait must not hold the process registry across the
// child's life: a reader draining the child's pipes, or a deadline's kill,
// takes that lock, and a child stuck on a full pipe never exits.
#[test]
fn a_green_wait_without_a_pidfd_keeps_the_process_lock_free() {
    use crate::process::*;
    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // the last worker, so the timers this sweeps are not worker 0's, which
    // the netpoll tests drive by hand.
    let worker = scheduler().workers.len() - 1;
    if worker == 0 {
        return;
    }
    let take_pinned = || {
        scheduler().workers[worker]
            .pinned
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop()
    };
    set_current_worker(Some(worker));
    while take_pinned().is_some() {}
    NO_PIDFD_FOR_TESTS.store(true, AtomicOrdering::Relaxed);

    let cmd = std::ffi::CString::new("sleep 3").unwrap();
    let handle = unsafe { crate::ffi_util::unbox_result(pith_process_spawn(cmd.as_ptr())) }
        .expect("sh should spawn");
    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let start = Instant::now();
        let killed = pith_process_kill(handle);
        (killed, start.elapsed())
    });
    let code = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let task_code = Arc::clone(&code);
    let a = push_ready_task(task_running(0, move || {
        task_code.store(pith_process_wait(handle), AtomicOrdering::Relaxed);
    }));
    run_task(a);
    let deadline = Instant::now() + Duration::from_secs(10);
    while completion(a).is_none() {
        match take_pinned() {
            Some(id) => run_task(id),
            None => {
                assert!(Instant::now() < deadline, "the wait never finished");
                // as that worker between tasks: sweep its timers.
                crate::netpoll::idle_wait(worker, Duration::from_millis(5));
            }
        }
    }
    let (killed, kill_took) = killer.join().expect("killer panicked");
    NO_PIDFD_FOR_TESTS.store(false, AtomicOrdering::Relaxed);
    pith_process_close(handle);
    set_current_worker(None);
    assert!(
        kill_took < Duration::from_secs(1),
        "the kill waited {kill_took:?} on the registry lock"
    );
    assert_eq!(killed, 1, "the kill reached the running child");
    assert_ne!(code.load(AtomicOrdering::Relaxed), 0, "a killed child is no clean exit");
}

#[test]
fn worker_stack_cache_keeps_local_floor_before_donating_to_shared_pool() {
    let mut cache = WorkerCache::default();
    let mut shared_checked = 0usize;
    let new_stack = || corosensei::stack::DefaultStack::new(64 * 1024).expect("stack");

    // Below WORKER_STACK_DONATE_AT - 1, stacks stay local without reading STACK_POOL_LEN.
    for expected in 1..WORKER_STACK_DONATE_AT {
        let mut s = Some(new_stack());
        let spilled = recycle_into_cache(&mut cache, &mut s, || {
            shared_checked += 1;
            0
        });
        assert!(s.is_none(), "stack should stay in local cache below donate threshold");
        assert!(spilled.is_empty());
        assert_eq!(cache.stacks.len(), expected);
        assert_eq!(shared_checked, 0);
    }

    // Reaching WORKER_STACK_DONATE_AT when the shared pool is low donates a batch
    // of WORKER_STACK_DONATE_BATCH stacks, leaving WORKER_STACK_MIN locally.
    let mut s = Some(new_stack());
    let spilled = recycle_into_cache(&mut cache, &mut s, || {
        shared_checked += 1;
        STACK_POOL_LOW_WATER - 1
    });
    assert!(s.is_none(), "incoming stack should be kept locally while batch is donated");
    assert_eq!(spilled.len(), WORKER_STACK_DONATE_BATCH);
    assert_eq!(cache.stacks.len(), WORKER_STACK_MIN);
    assert_eq!(shared_checked, 1);

    // When the shared pool is healthy, keep locally up to WORKER_STACK_MAX.
    for expected in (WORKER_STACK_MIN + 1)..=WORKER_STACK_MAX {
        let mut s = Some(new_stack());
        let spilled = recycle_into_cache(&mut cache, &mut s, || STACK_POOL_LOW_WATER);
        assert!(s.is_none());
        assert!(spilled.is_empty());
        assert_eq!(cache.stacks.len(), expected);
    }
}

// --- RT-C2: in-coroutine task teardown tests -------------------------------

unsafe extern "C" fn recv_channel_dtor(ptr: i64) {
    let fields = ptr as *const i64;
    let ch = unsafe { *fields };
    let out_slot = unsafe { *fields.add(1) } as *const AtomicI64;
    let opt = unsafe { crate::concurrency::channel::pith_channel_recv(ch) };
    let val = if opt != 0 {
        let v = unsafe { *((opt as *const i64).add(1)) };
        unsafe { crate::runtime_core::pith_struct_release(opt) };
        v
    } else {
        -1
    };
    if !out_slot.is_null() {
        unsafe { &*out_slot }.store(val, AtomicOrdering::SeqCst);
    }
}

unsafe extern "C" fn lock_mutex_dtor(ptr: i64) {
    let fields = ptr as *const i64;
    let mutex = unsafe { *fields } as *mut crate::concurrency::mutex::PithMutexHandle;
    let done_flag = unsafe { *fields.add(1) } as *const AtomicBool;
    unsafe {
        crate::concurrency::mutex::pith_mutex_lock(mutex);
        crate::concurrency::mutex::pith_mutex_unlock(mutex);
    }
    if !done_flag.is_null() {
        unsafe { &*done_flag }.store(true, AtomicOrdering::SeqCst);
    }
}

fn spawn_unqueued_with_closure(closure: i64, body: impl FnOnce() -> i64 + 'static) -> (TaskId, i64) {
    let stack = corosensei::stack::DefaultStack::new(DEFAULT_STACK_SIZE).expect("stack");
    let coro = build_task_coroutine(stack, body);
    let id = alloc_id();
    let generation = scheduler()
        .sync
        .ensure(id)
        .arm(SendCoroutine(coro), StackBounds::UNKNOWN, closure);
    (id, make_handle(id, generation))
}

#[test]
fn teardown_blocking_closure_and_tls_drop_parks_green_task_on_single_worker() {
    use crate::collections::list::ListTypeTag;
    use crate::concurrency::channel::{pith_channel_new, pith_channel_release, pith_channel_send};
    use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
    use crate::runtime_core::{
        pith_closure_new, pith_closure_set_env_rc, pith_struct_alloc, pith_struct_set_dtor,
        pith_tls_set_tagged,
    };

    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _chan_serial = crate::concurrency::channel::test_serial_lock();
    set_current_worker(Some(0));
    while take_pinned_on_0().is_some() {}

    let ch = pith_channel_new(1, 0);
    let m = pith_mutex_new();
    unsafe { pith_mutex_lock(m) }; // held until task C unlocks it

    let recv_out = Box::new(AtomicI64::new(0));
    let recv_out_ptr = (&*recv_out as *const AtomicI64) as i64;
    let mutex_done = Box::new(AtomicBool::new(false));
    let mutex_done_ptr = (&*mutex_done as *const AtomicBool) as i64;

    // Closure captures a struct whose Drop blocks on `pith_channel_recv(ch)`.
    let closure_drop = unsafe { pith_struct_alloc(2) };
    unsafe {
        pith_struct_set_dtor(closure_drop, recv_channel_dtor as *const () as usize as i64);
        *(closure_drop as *mut i64) = ch;
        *((closure_drop as *mut i64).add(1)) = recv_out_ptr;
    }
    let closure = pith_closure_new(0x1000);
    unsafe { pith_closure_set_env_rc(closure, 0, closure_drop, crate::child_kind::STRUCT as i64) };

    // Task body stores a struct in TLS whose Drop blocks on `pith_mutex_lock(m)`.
    let m_addr = m as usize as i64;
    let (a, a_handle) = spawn_unqueued_with_closure(closure, move || {
        unsafe {
            let tls_drop = pith_struct_alloc(2);
            pith_struct_set_dtor(tls_drop, lock_mutex_dtor as *const () as usize as i64);
            *(tls_drop as *mut i64) = m_addr;
            *((tls_drop as *mut i64).add(1)) = mutex_done_ptr;
            pith_tls_set_tagged(0, tls_drop, ListTypeTag::Struct as i64);
        }
        123
    });

    // Resume 1: body returns -> closure Drop parks on empty channel `ch`.
    run_task(a);
    assert_eq!(state_of(a), S_PARKED, "closure Drop must park green task on empty channel");
    assert_eq!(green_is_done(a_handle), 0, "J_DONE must wait until teardown finishes");

    // On the SAME worker 0, another task feeds `ch`.
    let b = push_ready_task(task_running(1, move || {
        assert_eq!(unsafe { pith_channel_send(ch, 555) }, 1);
    }));
    run_task(b);
    assert_eq!(completion(b), Some(1));
    assert_eq!(take_pinned_on_0(), Some(a), "channel send must wake task a");

    // Resume 2: closure Drop receives 555 and finishes -> TLS Drop parks on locked mutex `m`.
    run_task(a);
    assert_eq!(recv_out.load(AtomicOrdering::SeqCst), 555);
    assert_eq!(state_of(a), S_PARKED, "TLS Drop must park green task on locked mutex");
    assert!(!mutex_done.load(AtomicOrdering::SeqCst));

    // On the SAME worker 0, unlock `m` and resume `a` to completion.
    unsafe { pith_mutex_unlock(m) };
    assert_eq!(take_pinned_on_0(), Some(a), "mutex unlock must wake task a");
    run_task(a);
    assert!(mutex_done.load(AtomicOrdering::SeqCst));
    assert_eq!(green_await(a_handle), Some(123));

    unsafe {
        pith_channel_release(ch);
        crate::concurrency::sync_handle::pith_sync_release(m as i64);
    }
    set_current_worker(None);
}

const SINGLE_WORKER_TEARDOWN_CHILD: &str = "PITH_GREEN_SINGLE_WORKER_TEARDOWN";

#[test]
fn single_worker_pool_does_not_deadlock_when_drop_blocks_on_channel_and_mutex() {
    if std::env::var(SINGLE_WORKER_TEARDOWN_CHILD).is_ok() {
        use crate::collections::list::ListTypeTag;
        use crate::concurrency::channel::{pith_channel_new, pith_channel_release, pith_channel_send};
        use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
        use crate::runtime_core::{
            pith_closure_new, pith_closure_set_env_rc, pith_struct_alloc, pith_struct_set_dtor,
            pith_tls_set_tagged,
        };

        assert_eq!(pool_size(), 1, "child must run with PITH_GREEN_WORKERS=1");
        let ch = pith_channel_new(1, 0);
        let m = pith_mutex_new();
        unsafe { pith_mutex_lock(m) };

        let recv_out = Box::new(AtomicI64::new(0));
        let recv_out_ptr = (&*recv_out as *const AtomicI64) as i64;
        let mutex_done = Box::new(AtomicBool::new(false));
        let mutex_done_ptr = (&*mutex_done as *const AtomicBool) as i64;

        let closure_drop = unsafe { pith_struct_alloc(2) };
        unsafe {
            pith_struct_set_dtor(closure_drop, recv_channel_dtor as *const () as usize as i64);
            *(closure_drop as *mut i64) = ch;
            *((closure_drop as *mut i64).add(1)) = recv_out_ptr;
        }
        let closure = pith_closure_new(0x1000);
        unsafe {
            pith_closure_set_env_rc(closure, 0, closure_drop, crate::child_kind::STRUCT as i64);
        }

        let m_addr = m as usize as i64;
        let t1 = green_spawn_with(closure, move || {
            unsafe {
                let tls_drop = pith_struct_alloc(2);
                pith_struct_set_dtor(tls_drop, lock_mutex_dtor as *const () as usize as i64);
                *(tls_drop as *mut i64) = m_addr;
                *((tls_drop as *mut i64).add(1)) = mutex_done_ptr;
                pith_tls_set_tagged(0, tls_drop, ListTypeTag::Struct as i64);
            }
            777
        });
        let t2 = green_spawn_with(0, move || {
            assert_eq!(unsafe { pith_channel_send(ch, 888) }, 1);
            unsafe { pith_mutex_unlock(m_addr as *mut crate::concurrency::mutex::PithMutexHandle) };
            1
        });
        assert_eq!(green_await(t2), Some(1));
        assert_eq!(green_await(t1), Some(777));
        assert_eq!(recv_out.load(AtomicOrdering::SeqCst), 888);
        assert!(mutex_done.load(AtomicOrdering::SeqCst));
        unsafe {
            pith_channel_release(ch);
            crate::concurrency::sync_handle::pith_sync_release(m as i64);
        }
        return;
    }

    let exe = std::env::current_exe().expect("test binary path");
    let mut child = std::process::Command::new(exe)
        .args([
            "concurrency::green::tests::single_worker_pool_does_not_deadlock_when_drop_blocks_on_channel_and_mutex",
            "--exact",
            "--nocapture",
        ])
        .env(SINGLE_WORKER_TEARDOWN_CHILD, "1")
        .env("PITH_GREEN_WORKERS", "1")
        .spawn()
        .expect("spawn child");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait child") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("1-worker green pool deadlocked when closure/TLS Drop blocked");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "child failed with status {status:?}");
}

static TEARDOWN_TLS_READ_VALUE: AtomicI64 = AtomicI64::new(0);
static TEARDOWN_TLS_TASK_PRESENT: AtomicBool = AtomicBool::new(false);
static TEARDOWN_TLS_RUNNING_TASK_SET: AtomicBool = AtomicBool::new(false);
static TEARDOWN_TLS_REDRAIN_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn count_redrain_dtor(_ptr: i64) {
    TEARDOWN_TLS_REDRAIN_COUNT.fetch_add(1, AtomicOrdering::SeqCst);
}

extern "C" fn init_redrain_struct_thunk() -> i64 {
    let s = unsafe { crate::runtime_core::pith_struct_alloc(1) };
    unsafe {
        crate::runtime_core::pith_struct_set_dtor(
            s,
            count_redrain_dtor as *const () as usize as i64,
        );
    }
    s
}

extern "C" fn fallback_zero_thunk() -> i64 {
    -999
}

unsafe extern "C" fn closure_tls_access_dtor(_ptr: i64) {
    use crate::collections::list::ListTypeTag;
    if let Some(id) = current_task() {
        TEARDOWN_TLS_TASK_PRESENT.store(true, AtomicOrdering::SeqCst);
        if let Some(w) = current_worker() {
            if scheduler().workers[w].running_task.load(AtomicOrdering::Acquire) == id + 1 {
                TEARDOWN_TLS_RUNNING_TASK_SET.store(true, AtomicOrdering::SeqCst);
            }
        }
    }
    // Read task's own TLS slot 100 (must return 42, not -999).
    let v = unsafe {
        crate::runtime_core::pith_tls_get_or_init(
            100,
            fallback_zero_thunk as *const () as usize as i64,
        )
    };
    TEARDOWN_TLS_READ_VALUE.store(v, AtomicOrdering::SeqCst);
    // Write a new struct into TLS slot 102; the task's TLS drain must release it.
    let s = init_redrain_struct_thunk();
    unsafe { crate::runtime_core::pith_tls_set_tagged(102, s, ListTypeTag::Struct as i64) };
}

unsafe extern "C" fn tls_repopulate_dtor(_ptr: i64) {
    use crate::collections::list::ListTypeTag;
    // Lazily initialize another TLS slot 103 during TLS teardown pass 1.
    let _ = unsafe {
        crate::runtime_core::pith_tls_get_or_init_tagged(
            103,
            init_redrain_struct_thunk as *const () as usize as i64,
            ListTypeTag::Struct as i64,
        )
    };
}

#[test]
fn teardown_drop_tls_access_stays_isolated_and_redrains_without_leaking_to_worker() {
    use crate::collections::list::ListTypeTag;
    use crate::runtime_core::{
        pith_closure_new, pith_closure_set_env_rc, pith_struct_alloc, pith_struct_set_dtor,
        pith_tls_set, pith_tls_set_tagged, thread_tls_clear_for_tests, thread_tls_get_for_tests,
    };

    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_current_worker(Some(0));
    thread_tls_clear_for_tests();

    TEARDOWN_TLS_READ_VALUE.store(0, AtomicOrdering::SeqCst);
    TEARDOWN_TLS_TASK_PRESENT.store(false, AtomicOrdering::SeqCst);
    TEARDOWN_TLS_RUNNING_TASK_SET.store(false, AtomicOrdering::SeqCst);
    TEARDOWN_TLS_REDRAIN_COUNT.store(0, AtomicOrdering::SeqCst);

    let closure_s = unsafe { pith_struct_alloc(1) };
    unsafe {
        pith_struct_set_dtor(
            closure_s,
            closure_tls_access_dtor as *const () as usize as i64,
        );
    }
    let closure = pith_closure_new(0x1000);
    unsafe { pith_closure_set_env_rc(closure, 0, closure_s, crate::child_kind::STRUCT as i64) };

    let (id, handle) = spawn_unqueued_with_closure(closure, || {
        unsafe {
            pith_tls_set(100, 42);
            let s = pith_struct_alloc(1);
            pith_struct_set_dtor(s, tls_repopulate_dtor as *const () as usize as i64);
            pith_tls_set_tagged(101, s, ListTypeTag::Struct as i64);
        }
        11
    });

    run_task(id);
    assert_eq!(green_await(handle), Some(11));

    assert!(
        TEARDOWN_TLS_TASK_PRESENT.load(AtomicOrdering::SeqCst),
        "closure Drop must see current_task() == Some(id)"
    );
    assert!(
        TEARDOWN_TLS_RUNNING_TASK_SET.load(AtomicOrdering::SeqCst),
        "closure Drop must run while worker.running_task == id + 1"
    );
    assert_eq!(
        TEARDOWN_TLS_READ_VALUE.load(AtomicOrdering::SeqCst),
        42,
        "closure Drop must read this task's TLS value"
    );
    assert_eq!(
        TEARDOWN_TLS_REDRAIN_COUNT.load(AtomicOrdering::SeqCst),
        2,
        "both slot 102 (set by closure Drop) and slot 103 (initialized by TLS Drop) must be re-drained and dropped"
    );
    for slot in [100, 101, 102, 103] {
        assert_eq!(
            thread_tls_get_for_tests(slot),
            None,
            "task teardown Drop must never leak slot {slot} into worker OS thread TLS_GLOBALS"
        );
    }
    assert!(
        unsafe { (*sync_block(id).unwrap().tls.get()).is_empty() },
        "task TlsMap must be completely empty after teardown"
    );
    set_current_worker(None);
}

static PANIC_TEARDOWN_SURVIVOR_DROPS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C-unwind" fn panicking_test_dtor(_ptr: i64) {
    panic!("intentional panic inside teardown Drop");
}

unsafe extern "C" fn survivor_test_dtor(_ptr: i64) {
    PANIC_TEARDOWN_SURVIVOR_DROPS.fetch_add(1, AtomicOrdering::SeqCst);
}

#[test]
fn panic_during_teardown_still_completes_join_and_keeps_worker_alive() {
    use crate::collections::list::ListTypeTag;
    use crate::runtime_core::{
        pith_closure_new, pith_closure_set_env_rc, pith_struct_alloc, pith_struct_set_dtor,
        pith_tls_set_tagged,
    };

    let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_current_worker(Some(0));
    PANIC_TEARDOWN_SURVIVOR_DROPS.store(0, AtomicOrdering::SeqCst);

    // Case 1: normal return, but both closure Drop and TLS slot 0 Drop panic;
    // TLS slot 1 must still drop, J_DONE must publish, and worker survives.
    let c_drop = unsafe { pith_struct_alloc(1) };
    unsafe { pith_struct_set_dtor(c_drop, panicking_test_dtor as *const () as usize as i64) };
    let closure = pith_closure_new(0x1000);
    unsafe { pith_closure_set_env_rc(closure, 0, c_drop, crate::child_kind::STRUCT as i64) };

    let (id1, handle1) = spawn_unqueued_with_closure(closure, || {
        unsafe {
            let s0 = pith_struct_alloc(1);
            pith_struct_set_dtor(s0, panicking_test_dtor as *const () as usize as i64);
            pith_tls_set_tagged(0, s0, ListTypeTag::Struct as i64);
            let s1 = pith_struct_alloc(1);
            pith_struct_set_dtor(s1, survivor_test_dtor as *const () as usize as i64);
            pith_tls_set_tagged(1, s1, ListTypeTag::Struct as i64);
        }
        91
    });
    run_task(id1);
    assert_eq!(green_is_done(handle1), 1, "J_DONE must be published despite teardown panics");
    assert_eq!(green_await(handle1), Some(91));
    assert_eq!(
        PANIC_TEARDOWN_SURVIVOR_DROPS.load(AtomicOrdering::SeqCst),
        1,
        "later TLS slot must still drop after an earlier slot panicked"
    );

    // Case 2: body itself panics AND closure Drop + TLS Drop also panic (must not double-panic abort).
    let c_drop2 = unsafe { pith_struct_alloc(1) };
    unsafe { pith_struct_set_dtor(c_drop2, panicking_test_dtor as *const () as usize as i64) };
    let closure2 = pith_closure_new(0x1000);
    unsafe { pith_closure_set_env_rc(closure2, 0, c_drop2, crate::child_kind::STRUCT as i64) };
    let (id2, handle2) = spawn_unqueued_with_closure(closure2, || {
        unsafe {
            let s0 = pith_struct_alloc(1);
            pith_struct_set_dtor(s0, panicking_test_dtor as *const () as usize as i64);
            pith_tls_set_tagged(0, s0, ListTypeTag::Struct as i64);
        }
        panic!("body panic followed by panicking teardown");
    });
    run_task(id2);
    assert_eq!(green_is_done(handle2), 1);
    assert_eq!(green_await(handle2), Some(0));

    // Case 3: finish_task fallback path when a raw coroutine bypassed in-coroutine teardown.
    let c_drop3 = unsafe { pith_struct_alloc(1) };
    unsafe { pith_struct_set_dtor(c_drop3, panicking_test_dtor as *const () as usize as i64) };
    let closure3 = pith_closure_new(0x1000);
    unsafe { pith_closure_set_env_rc(closure3, 0, c_drop3, crate::child_kind::STRUCT as i64) };
    let id3 = alloc_id();
    let gen3 = scheduler()
        .sync
        .ensure(id3)
        .arm(SendCoroutine(returning(55)), StackBounds::UNKNOWN, closure3);
    let handle3 = make_handle(id3, gen3);
    run_task(id3);
    assert_eq!(green_is_done(handle3), 1, "finish_task fallback must still publish J_DONE");
    assert_eq!(green_await(handle3), Some(55));

    // Worker still runs subsequent tasks normally.
    let (id4, handle4) = spawn_unqueued(returning(99));
    run_task(id4);
    assert_eq!(green_await(handle4), Some(99));

    set_current_worker(None);
}

const SINGLE_WORKER_RUNNEXT_CHILD: &str = "PITH_GREEN_SINGLE_WORKER_RUNNEXT";

#[test]
fn single_worker_pool_runnext_pingpong_stays_fair_and_loses_no_wakes() {
    if std::env::var(SINGLE_WORKER_RUNNEXT_CHILD).is_ok() {
        use crate::concurrency::channel::{
            pith_channel_new, pith_channel_recv, pith_channel_release, pith_channel_send,
        };
        assert_eq!(pool_size(), 1, "child must run with PITH_GREEN_WORKERS=1");

        let req = pith_channel_new(1, 0);
        let rsp = pith_channel_new(1, 0);
        let bystander_ch = pith_channel_new(1, 0);
        let bystander_ran = Arc::new(AtomicBool::new(false));
        let bystander_flag = Arc::clone(&bystander_ran);
        let rounds: i64 = (MAX_AFFINITY_STREAK as i64) * 16;

        let recv_val = |ch: i64| -> i64 {
            let opt = unsafe { pith_channel_recv(ch) };
            assert_ne!(opt, 0, "channel unexpectedly closed");
            let v = unsafe { *((opt as *const i64).add(1)) };
            unsafe { crate::runtime_core::pith_struct_release(opt) };
            v
        };

        // Bystander task parks on `bystander_ch`; main wakes it mid-pingpong
        // (off-worker wake -> shared `pinned` FIFO) while ping & pong keep
        // filling `WorkerCache::runnext` on every exchange.
        let bystander = green_spawn_with(0, move || {
            let v = recv_val(bystander_ch);
            bystander_flag.store(true, AtomicOrdering::SeqCst);
            v
        });
        let pong = green_spawn_with(0, move || {
            let mut seen = 0i64;
            loop {
                let v = recv_val(req);
                if v < 0 {
                    break;
                }
                assert_eq!(unsafe { pith_channel_send(rsp, v + 1) }, 1);
                seen += 1;
            }
            seen
        });
        let ping = green_spawn_with(0, move || {
            let mut sum = 0i64;
            for i in 0..rounds {
                assert_eq!(unsafe { pith_channel_send(req, i) }, 1);
                sum += recv_val(rsp);
            }
            assert_eq!(unsafe { pith_channel_send(req, -1) }, 1);
            sum
        });

        // Wake the bystander via cross-thread send onto worker 0's shared FIFO.
        assert_eq!(unsafe { pith_channel_send(bystander_ch, 42) }, 1);
        assert_eq!(green_await(bystander), Some(42));
        assert!(bystander_ran.load(AtomicOrdering::SeqCst));
        let expected = rounds * (rounds + 1) / 2;
        assert_eq!(green_await(ping), Some(expected));
        assert_eq!(green_await(pong), Some(rounds));

        unsafe {
            pith_channel_release(req);
            pith_channel_release(rsp);
            pith_channel_release(bystander_ch);
        }
        return;
    }

    let exe = std::env::current_exe().expect("test binary path");
    let mut child = std::process::Command::new(exe)
        .args([
            "concurrency::green::tests::single_worker_pool_runnext_pingpong_stays_fair_and_loses_no_wakes",
            "--exact",
            "--nocapture",
        ])
        .env(SINGLE_WORKER_RUNNEXT_CHILD, "1")
        .env("PITH_GREEN_WORKERS", "1")
        .spawn()
        .expect("spawn child");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait child") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("1-worker runnext pingpong/fairness test hung");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "child failed with status {status:?}");
}
