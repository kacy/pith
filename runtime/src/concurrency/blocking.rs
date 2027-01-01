//! running a blocking syscall without holding a green worker.
//!
//! a green worker OS thread runs many tasks, so a call with no yield point
//! holds every one of them, not just the task that made it. sockets avoid that
//! by yielding to the epoll reactor in `netpoll`, but some syscalls cannot be
//! polled at all: `getaddrinfo` has nothing to wait on, and a regular file is
//! *always* reported ready by epoll no matter how slow the disk behind it is.
//!
//! for those there is only one shape that works: keep the blocking call, but
//! make some other thread do it. this module is that shape: a pool of ordinary
//! OS threads takes a job, the green task parks, and the pool thread wakes it
//! when the result is ready. the worker is free the whole time.
//!
//! the task and the pool thread agree through one state word on the slot
//! whether a wake is owed. the task only parks after claiming the word, and
//! the pool thread only wakes a task that claimed it. a task that gets its
//! result while spinning is never woken at all. that matters for more than
//! the saved wake: green keeps a wake aimed at a running task as pending, and
//! a pending wake makes the task's *next* park, at some unrelated block site,
//! return at once. a channel receive woken that way registered itself twice,
//! and the stale entry later handed it a value sent on a different channel.
//!
//! ## what may cross to a pool thread
//!
//! a job of the runtime's takes and returns plain owned data: a `Vec<u8>`, an `i64`, a
//! `bool`. it can't use pith values, since the thread has none of what those need: no
//! thread-locals, no place in the cycle collector's rendezvous. every pith-visible value is
//! built afterwards, back on the calling task's thread. `run_program` sets all of that up,
//! for a job that is code of the program.
//!
//! ## one implementation, one pool per kind of work
//!
//! `Pool` is a type, not a singleton. blocking c calls (`c_call`) and errands
//! (`errand`) each hold their own static, so that errands which wait for a slow
//! disk can't keep a c call in the queue, while both share this one park/wake
//! implementation.

use crate::concurrency::green;
use crate::concurrency::scheduler::{backend, Backend};
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use crate::sync::AtomicU8;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// run `work` on a pool thread and park until it finishes, or run it right here
/// when there is no worker to protect or this one may be held for it.
///
/// the inline arm covers the os-thread backend (blocking is what a thread is
/// for, and the pool would only add a handoff) and a green program calling from
/// a thread that is not running a task, such as main.
pub(crate) fn run<T, F>(pool: &'static Pool, work: F) -> T
where
    T: Default + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match pool.place() {
        Place::Here(_here) => contained(work),
        Place::Pool(task) => hand_over(pool, task, work),
    }
}

/// Like `run`, but allows the inline fast path (`Place::Here`) to borrow
/// caller-owned inputs without heap copying while `make_pool_job` constructs
/// an owned `'static` closure only when offloading to a pool thread.
pub(crate) fn run_borrowed<T, FHere, FMake, FPool>(
    pool: &'static Pool,
    here: FHere,
    make_pool_job: FMake,
) -> T
where
    T: Default + Send + 'static,
    FHere: FnOnce() -> T,
    FMake: FnOnce() -> FPool,
    FPool: FnOnce() -> T + Send + 'static,
{
    match pool.place() {
        Place::Here(_here) => contained(here),
        Place::Pool(task) => hand_over(pool, task, make_pool_job()),
    }
}

/// run a part of the program that makes many system calls, like `run` runs one.
///
/// on a pool thread it is still the task's own code, with its thread-locals, and the task
/// waits for it. so nothing else touches its values meanwhile, and they may cross. it can
/// wait for anything, as long as the pool has threads for the others.
pub(crate) fn run_program(pool: &'static Pool, work: impl FnOnce() + Send + 'static) {
    match pool.place() {
        Place::Here(here) => {
            // the thread runs the program, so it isn't away from the cycle collector
            drop(here);
            let suspended = green::suspend();
            work();
            green::resume(suspended);
        }
        Place::Pool(task) => {
            let errand = green::Errand::new(task);
            let slot = crate::cycle::mutator_slot_for_spawn();
            hand_over(pool, task, move || {
                crate::cycle::adopt_mutator_slot(slot);
                crate::stack_guard::enter_thread();
                errand.run(work);
                crate::cycle::leave_mutators();
            });
        }
    }
}

/// where a job runs.
enum Place {
    /// on the calling thread, for as long as the guards live.
    Here(Here),
    /// on a pool thread, while the green task named here waits for it.
    Pool(usize),
}

/// what a system call made on the calling thread needs: its worker held, if it
/// is on one, and the cycle collector told that the thread is away.
struct Here {
    _held: Option<green::HeldWorker>,
    _native: crate::cycle::NativeBracket,
}

/// run `work` on a pool thread, with `task`, the caller, waiting for it.
fn hand_over<T, F>(pool: &'static Pool, task: usize, work: F) -> T
where
    T: Default + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let shard = pool.select_shard();
    let slot = Arc::new(Slot::<T>::new());
    let publish = Arc::clone(&slot);
    let is_last = green::is_last_worker();
    let job: Job = Box::new(move || {
        let started = is_last.then(Instant::now);
        // a panic here would strand the parked task forever.
        let answer = contained(work);
        if let Some(started) = started {
            green::note_last_call(started.elapsed());
        }
        if publish.complete(answer) {
            green::wake(task);
        }
    });
    if let Err(job) = pool.submit(shard, job) {
        // the OS refused us a thread and the pool has none at all. blocking the
        // worker is worse than not blocking it, but far better than parking a
        // task on a result that will never come.
        let _native = crate::cycle::native_bracket();
        job();
        return slot.take();
    }

    if spin_briefly(&slot) || !slot.claim_park() {
        return slot.take();
    }

    // the claim obliges the pool thread to wake us. a wake that lands before
    // we finish suspending is not lost (green flags it as pending and the yield
    // arm re-enqueues us), and any other wake just sends us round to park again.
    loop {
        green::park_current(task);
        if slot.is_ready() {
            return slot.take();
        }
    }
}

/// run `work`, and answer a panic with the default, which every caller already
/// reads as failure: an empty answer, a zero byte count, a `None`.
///
/// the closure is only unwind-safe in the sense that matters (nothing it
/// captures outlives the call), so assert it rather than pushing the bound
/// onto every caller.
fn contained<T: Default>(work: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_default()
}

/// how long a task waits on-CPU for its job before it gives up and parks.
///
/// a park is two thread wakeups (the pool thread to start the job, this
/// worker to resume afterwards), and on a small machine that costs far more
/// than a read the page cache answers. so wait a moment first: this is roughly
/// what the same call would have held the worker for if it had run inline, and
/// anything slower than it (a real disk, a network mount, a large transfer)
/// falls through to the park and frees the worker, which is the whole point of
/// the pool.
const SPIN_BEFORE_PARK: Duration = green::QUICK_CALL;

/// how long a pool thread keeps polling the queue before it goes back to
/// sleep. short enough that an idle pool is not a spinning pool, long enough to
/// cover the gap between two calls in a loop.
const STAY_HOT: Duration = Duration::from_micros(10);

/// how many pauses to burn between clock reads while spinning. reading the
/// clock is the expensive part of the loop, and there is no point doing it
/// after every single pause.
const SPINS_PER_CLOCK_READ: usize = 64;

/// is there a second core for the pool thread to run on?
///
/// both waits below assume the thread they are waiting for can make progress
/// while they spin. on a single-core host it cannot: the spinner is holding the
/// only core the pool thread needs, so waiting on-CPU is pure tax and both
/// sides skip it. asked once and cached, since it cannot change.
fn spinning_helps() -> bool {
    static HELPS: OnceLock<bool> = OnceLock::new();
    *HELPS.get_or_init(|| {
        std::thread::available_parallelism().is_ok_and(|cores| cores.get() > 1)
    })
}

/// wait out `SPIN_BEFORE_PARK` for the job to finish, and say whether it did.
///
/// the wait polls the state word rather than the result mutex: the pool thread
/// has to take that mutex to publish, and a spinner hammering it is a spinner
/// slowing down the very thing it is waiting for.
fn spin_briefly<T: Default>(slot: &Slot<T>) -> bool {
    if !spinning_helps() {
        return false;
    }
    let deadline = Instant::now() + SPIN_BEFORE_PARK;
    let mut rounds: usize = 0;
    loop {
        if slot.is_ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        rounds += 1;
        if rounds <= 2 {
            for _ in 0..SPINS_PER_CLOCK_READ {
                std::hint::spin_loop();
            }
        } else {
            // Yield the core so a runnable blocking-pool thread on an
            // oversubscribed CPU set can run instead of waiting out the spin.
            std::thread::yield_now();
        }
    }
}

/// the green task that should park for this job, or `None` when the caller
/// should just block.
fn offload_target() -> Option<usize> {
    if backend() != Backend::Green {
        return None;
    }
    green::current_task()
}

/// the task has not decided to park yet: a result published now needs no wake.
const SLOT_WAITING: u8 = 0;
/// the task has committed to parking, so the publisher must wake it.
const SLOT_PARKING: u8 = 1;
/// the result is in the slot.
const SLOT_DONE: u8 = 2;

/// where a pool thread leaves the result for the task that asked for it.
///
/// built on `crate::sync`, so the loom model of the handshake
/// (`loom_models::blocking_wake`) runs this type itself.
pub(crate) struct Slot<T> {
    /// one of the `SLOT_*` states. the task's claim and the publisher's swap
    /// are read-modify-writes on this one word, so exactly one of them sees
    /// the other: either the task finds the result and never parks, or the
    /// publisher finds the claim and wakes it.
    state: AtomicU8,
    /// `None` until the job finishes, `Some` after.
    value: crate::sync::Mutex<Option<T>>,
}

impl<T: Default> Slot<T> {
    pub(crate) fn new() -> Self {
        Slot {
            state: AtomicU8::new(SLOT_WAITING),
            value: crate::sync::Mutex::new(None),
        }
    }

    /// publish the result, and say whether the task claimed a park, in which
    /// case the caller must wake it (and must not wake it otherwise). the
    /// value is stored before the swap, so a task that sees `SLOT_DONE` finds
    /// it.
    #[must_use]
    pub(crate) fn complete(&self, value: T) -> bool {
        *crate::sync::lock_sync(&self.value) = Some(value);
        self.state.swap(SLOT_DONE, Ordering::AcqRel) == SLOT_PARKING
    }

    /// commit the task to parking. false means the result already landed and
    /// the task must not park, since no wake is coming.
    pub(crate) fn claim_park(&self) -> bool {
        self.state
            .compare_exchange(
                SLOT_WAITING,
                SLOT_PARKING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// has the result landed? pairs with the swap in `complete`.
    pub(crate) fn is_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == SLOT_DONE
    }

    /// take the result. only called once `is_ready` or a failed `claim_park`
    /// has seen `SLOT_DONE`, so it is always there; the default is a guard,
    /// and every caller already reads it as failure.
    pub(crate) fn take(&self) -> T {
        crate::sync::lock_sync(&self.value).take().unwrap_or_default()
    }
}

/// one queued unit of work. the result type is erased here (the job already
/// knows which slot to publish to), so a single queue serves every caller.
type Job = Box<dyn FnOnce() + Send + 'static>;

/// the queue the pool threads share, plus the bookkeeping `ensure_worker`
/// needs to decide whether to start another thread.
struct Queue {
    jobs: VecDeque<Job>,
    /// threads started so far. pool threads never retire, so this only grows,
    /// and never past `max_threads`.
    threads: usize,
    /// threads currently waiting on `ready` for work.
    idle: usize,
}

/// Maximum number of independent queue shards a `Pool` can hold.
const MAX_SHARDS: usize = 16;

/// One cache-line-aligned queue shard with its own mutex and condvar so
/// concurrent producers and pool threads on different shards do not contend
/// on a single lock or bounce the same cache line.
#[repr(align(64))]
struct Shard {
    queue: Mutex<Queue>,
    /// Mirror of `queue.jobs.len()` updated under `queue` so spinning workers
    /// in `next_job` can poll read-only without contending on `queue`.
    queued: AtomicUsize,
    /// threads running a job. raised under `queue` as the job is taken and
    /// lowered without it when the job is done, so a reader that holds the lock
    /// may see too many but never too few.
    running: AtomicUsize,
    ready: Condvar,
}

impl Shard {
    const fn new() -> Self {
        Shard {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                threads: 0,
                idle: 0,
            }),
            queued: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            ready: Condvar::new(),
        }
    }

    /// does every thread that this shard may have run a job, or have one queued for it?
    fn is_full(&self, max_threads: usize) -> bool {
        self.running.load(Ordering::Relaxed) + self.queued.load(Ordering::Relaxed) >= max_threads
    }

    /// Enqueue `job` under a single mutex acquisition, notifying `ready` only
    /// when a worker is actually parked on the condvar.
    ///
    /// Starts another thread, up to `max_threads`, when each one there is runs a
    /// job or has one queued for it. A job may take forever (a read of a named
    /// pipe, or of a mount that hangs), and one queued behind it would too.
    ///
    /// Returns `Err(job)` if the shard has no threads and the OS refused to
    /// spawn one, so the caller can run `job` inline.
    fn submit(
        &'static self,
        name: &'static str,
        shard_idx: usize,
        sharded: bool,
        max_threads: usize,
        job: Job,
    ) -> Result<(), Job> {
        let mut queue = lock(&self.queue);
        let spoken_for = self.running.load(Ordering::Acquire) + queue.jobs.len();
        if spoken_for >= queue.threads && queue.threads < max_threads {
            let thread_name = if sharded {
                format!("{}-{}", name, shard_idx)
            } else {
                name.to_string()
            };
            match crate::threads::start(Some(thread_name), move || self.worker()) {
                Ok(_) => {
                    queue.threads += 1;
                }
                Err(_) if queue.threads == 0 => {
                    return Err(job);
                }
                Err(_) => {}
            }
        }
        queue.jobs.push_back(job);
        self.queued.store(queue.jobs.len(), Ordering::Release);
        let notify = queue.idle > 0;
        drop(queue);
        if notify {
            self.ready.notify_one();
        }
        Ok(())
    }

    /// a pool thread: run queued jobs forever.
    fn worker(&self) {
        loop {
            (self.next_job())();
            self.running.fetch_sub(1, Ordering::Release);
        }
    }

    /// take the oldest job off the locked `queue`, for this thread to run.
    fn take(&self, queue: &mut Queue) -> Option<Job> {
        let job = queue.jobs.pop_front()?;
        self.queued.store(queue.jobs.len(), Ordering::Relaxed);
        self.running.fetch_add(1, Ordering::Relaxed);
        Some(job)
    }

    /// take the next queued job, waiting for one if the queue is empty.
    ///
    /// a thread stays hot for a moment before it goes to sleep. a program that
    /// made one blocking call usually makes another right behind it, and a
    /// sleeping thread costs that next caller a wakeup, the same wakeup its
    /// own spin in `run` is trying to avoid. the two together are what make
    /// back-to-back small reads cheap.
    fn next_job(&self) -> Job {
        if !spinning_helps() {
            return self.wait_for_job();
        }
        let deadline = Instant::now() + STAY_HOT;
        let mut rounds: usize = 0;
        loop {
            if self.queued.load(Ordering::Acquire) != 0 {
                if let Some(job) = self.take(&mut lock(&self.queue)) {
                    return job;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            rounds += 1;
            if rounds <= 2 {
                for _ in 0..SPINS_PER_CLOCK_READ {
                    std::hint::spin_loop();
                }
            } else {
                std::thread::yield_now();
            }
        }
        self.wait_for_job()
    }

    /// sleep until there is work. the notify that wakes this cannot be lost:
    /// the queue is re-checked under the same lock the enqueue takes.
    fn wait_for_job(&self) -> Job {
        let mut queue = lock(&self.queue);
        loop {
            if let Some(job) = self.take(&mut queue) {
                return job;
            }
            queue.idle += 1;
            queue = crate::sync::wait(&self.ready, queue);
            queue.idle -= 1;
        }
    }
}

/// a set of OS threads that run blocking work on behalf of green tasks.
///
/// hold one in a `static`: it costs nothing until the first job, since threads
/// start on demand and the queues allocate lazily.
pub(crate) struct Pool {
    /// thread name, so `top` and a backtrace say which pool is busy.
    name: &'static str,
    /// active shard count in `1..=MAX_SHARDS`.
    num_shards: usize,
    /// the most threads each shard will ever run. a thread per job would let a
    /// burst (or a hostile caller) spawn threads without bound, so jobs past
    /// this many in flight queue up instead.
    max_threads_per_shard: usize,
    /// may a worker with nothing else to do run a job itself? (see `brief`)
    brief: bool,
    /// may the last worker, too? (see `quick`)
    is_quick: bool,
    /// round-robin cursor when a caller is not pinned to a green worker.
    next_shard: AtomicUsize,
    shards: [Shard; MAX_SHARDS],
}

impl Pool {
    /// create a pool split into `num_shards` independent queues (clamped to
    /// `1..=MAX_SHARDS`), each lazily growing up to `max_threads_per_shard`.
    pub(crate) const fn sharded(
        name: &'static str,
        num_shards: usize,
        max_threads_per_shard: usize,
    ) -> Self {
        let active_shards = if num_shards == 0 {
            1
        } else if num_shards > MAX_SHARDS {
            MAX_SHARDS
        } else {
            num_shards
        };
        let per_shard = if max_threads_per_shard == 0 {
            1
        } else {
            max_threads_per_shard
        };
        Pool {
            name,
            num_shards: active_shards,
            max_threads_per_shard: per_shard,
            brief: false,
            is_quick: false,
            next_shard: AtomicUsize::new(0),
            shards: [
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
                Shard::new(),
            ],
        }
    }

    /// mark this pool's jobs as calls that usually answer at once, such as a
    /// read from the page cache. a worker with nothing else to do then runs
    /// one itself, on the task's stack, instead of handing it over.
    pub(crate) const fn brief(mut self) -> Self {
        self.brief = true;
        self
    }

    /// let the last worker run a job itself, too, after many quick ones in a row.
    pub(crate) const fn quick(mut self) -> Self {
        self.is_quick = true;
        self
    }

    /// would a job of the calling task go to a pool thread now?
    pub(crate) fn takes_next(&self) -> bool {
        offload_target().is_some() && !(self.brief && green::can_hold_worker(self.is_quick))
    }

    /// decide where the caller's job runs.
    fn place(&self) -> Place {
        let held = match offload_target() {
            None => None,
            Some(task) => match self.brief.then(|| green::hold_worker(self.is_quick)).flatten() {
                None => return Place::Pool(task),
                held => held,
            },
        };
        Place::Here(Here {
            _held: held,
            _native: crate::cycle::native_bracket(),
        })
    }

    /// pick the shard for this submission. green workers hash stably to a
    /// shard so back-to-back calls from one worker hit a warm thread.
    fn select_shard(&self) -> usize {
        if self.num_shards <= 1 {
            return 0;
        }
        if let Some(worker) = green::current_worker() {
            worker % self.num_shards
        } else {
            self.next_shard.fetch_add(1, Ordering::Relaxed) % self.num_shards
        }
    }

    /// the shard that takes a job meant for this one: the next one with a thread to
    /// spare, since the job that ends the wait of all the others may be this one.
    fn shard_with_room(&self, shard_idx: usize) -> usize {
        (0..self.num_shards)
            .map(|step| (shard_idx + step) % self.num_shards)
            .find(|&at| !self.shards[at].is_full(self.max_threads_per_shard))
            .unwrap_or(shard_idx)
    }

    /// ensure a worker exists on `shard_idx`, or on the next shard with room, and
    /// enqueue `job` under one lock.
    fn submit(&'static self, shard_idx: usize, job: Job) -> Result<(), Job> {
        let shard_idx = self.shard_with_room(shard_idx);
        let Some(shard) = self.shards.get(shard_idx) else {
            return Err(job);
        };
        shard.submit(
            self.name,
            shard_idx,
            self.num_shards > 1,
            self.max_threads_per_shard,
            job,
        )
    }
}

/// lock through a poisoned mutex: a panicking pool thread must not wedge every
/// later job, and none of this state has an invariant a panic could break.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    crate::sync::lock(mutex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    static TEST_POOL: Pool = Pool::sharded("pith-blocking-test", 1, 4);

    /// submit one job from a plain test thread and wait for its result.
    ///
    /// no green task is waiting, so the wake `complete` may ask for is
    /// dropped; this exercises the queue, the threads, and the slot without
    /// needing a live green task.
    fn via_pool<T, F>(work: F) -> T
    where
        T: Default + Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let slot = Arc::new(Slot::<T>::new());
        let publish = Arc::clone(&slot);
        let shard = TEST_POOL.select_shard();
        assert!(TEST_POOL
            .submit(
                shard,
                Box::new(move || {
                    let value =
                        std::panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_default();
                    let _ = publish.complete(value);
                }),
            )
            .is_ok());
        await_slot(&slot)
    }

    /// spin until a slot fills, with a generous ceiling so a hung job fails the
    /// test instead of hanging the suite.
    fn await_slot<T: Default>(slot: &Slot<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if slot.is_ready() {
                return slot.take();
            }
            assert!(Instant::now() < deadline, "pool never answered");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn pool_runs_a_job_and_returns_its_value() {
        assert_eq!(via_pool(|| 6 * 7), 42);
    }

    #[test]
    fn pool_runs_a_job_on_another_thread() {
        let here = std::thread::current().id();
        assert!(via_pool(move || std::thread::current().id() != here));
    }

    #[test]
    fn a_panicking_job_yields_the_default_and_keeps_the_pool_alive() {
        let value: i64 = via_pool(|| panic!("job blew up"));
        assert_eq!(value, 0);
        // the thread that took the panicking job must still be serving.
        assert_eq!(via_pool(|| 1i64), 1);
    }

    #[test]
    fn pool_never_exceeds_its_thread_cap() {
        // more jobs at once than the cap, so the growth check runs well past
        // the point where it must stop starting threads. each job blocks until
        // every one of them has been picked up, forcing the pool to grow.
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let slots: Vec<Arc<Slot<i64>>> = (0..TEST_POOL.max_threads_per_shard * 4)
            .map(|_| {
                let slot = Arc::new(Slot::<i64>::new());
                let publish = Arc::clone(&slot);
                let shard = TEST_POOL.select_shard();
                assert!(TEST_POOL
                    .submit(
                        shard,
                        Box::new(move || {
                            STARTED.fetch_add(1, Ordering::Relaxed);
                            let _ = publish.complete(1);
                        }),
                    )
                    .is_ok());
                slot
            })
            .collect();

        for slot in &slots {
            assert_eq!(await_slot(slot), 1);
        }
        assert_eq!(STARTED.load(Ordering::Relaxed), slots.len());
        assert!(lock(&TEST_POOL.shards[0].queue).threads <= TEST_POOL.max_threads_per_shard);
    }

    #[test]
    fn a_job_that_never_ends_holds_up_no_other() {
        static POOL: Pool = Pool::sharded("pith-stuck-test", 1, 2);
        let submit = |job: Job| assert!(POOL.submit(0, job).is_ok());
        // leave one thread asleep, so both jobs below find it idle.
        submit(Box::new(|| {}));
        while lock(&POOL.shards[0].queue).idle == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let (release, released) = std::sync::mpsc::channel::<()>();
        let slot = Arc::new(Slot::<i64>::new());
        let publish = Arc::clone(&slot);
        submit(Box::new(move || {
            let _ = released.recv();
        }));
        submit(Box::new(move || {
            let _ = publish.complete(3);
        }));
        assert_eq!(await_slot(&slot), 3);
        drop(release);
    }

    #[test]
    fn sharded_pool_distributes_work_and_respects_per_shard_cap() {
        static SHARDED_POOL: Pool = Pool::sharded("pith-sharded-test", 4, 2);
        let slots: Vec<Arc<Slot<i64>>> = (0..32)
            .map(|i| {
                let slot = Arc::new(Slot::<i64>::new());
                let publish = Arc::clone(&slot);
                let shard = SHARDED_POOL.select_shard();
                assert!(shard < SHARDED_POOL.num_shards);
                assert!(SHARDED_POOL
                    .submit(
                        shard,
                        Box::new(move || {
                            let _ = publish.complete(i * 2);
                        }),
                    )
                    .is_ok());
                slot
            })
            .collect();

        for (i, slot) in slots.iter().enumerate() {
            assert_eq!(await_slot(slot), (i as i64) * 2);
        }
        let mut total_threads = 0usize;
        for shard_idx in 0..SHARDED_POOL.num_shards {
            let count = lock(&SHARDED_POOL.shards[shard_idx].queue).threads;
            assert!(count <= SHARDED_POOL.max_threads_per_shard);
            total_threads += count;
        }
        assert!(total_threads > 0);
        // Inactive tail shards must never start threads.
        for shard_idx in SHARDED_POOL.num_shards..MAX_SHARDS {
            assert_eq!(lock(&SHARDED_POOL.shards[shard_idx].queue).threads, 0);
        }
    }

    #[test]
    fn the_short_wait_gives_up_when_nothing_answers() {
        let slot = Slot::<i64>::new();
        let started = Instant::now();
        assert!(!spin_briefly(&slot));
        // it must not return early either, or a result that was one microsecond
        // away would still cost a park.
        if spinning_helps() {
            assert!(started.elapsed() >= SPIN_BEFORE_PARK);
        }
    }

    #[test]
    fn the_short_wait_picks_up_a_result_that_lands_during_it() {
        if !spinning_helps() {
            return;
        }
        let slot = Arc::new(Slot::<i64>::new());
        let publish = Arc::clone(&slot);
        std::thread::spawn(move || {
            let _ = publish.complete(9);
        });
        // the spawn may lose the race on a busy machine, so accept either
        // outcome and only insist that a result seen in the wait is the right
        // one, never a torn or missing value.
        if spin_briefly(&slot) {
            assert_eq!(slot.take(), 9);
        } else {
            assert_eq!(await_slot(&slot), 9);
        }
    }

    #[test]
    fn a_result_published_first_refuses_the_park() {
        // the task found the result between its spin and its park: it must not
        // park, because the publisher saw no claim and sent no wake.
        let slot = Slot::<i64>::new();
        assert!(!slot.complete(5), "nobody claimed a park, so no wake is owed");
        assert!(!slot.claim_park());
        assert_eq!(slot.take(), 5);
    }

    #[test]
    fn a_claimed_park_still_sees_the_result() {
        let slot = Slot::<i64>::new();
        assert!(slot.claim_park());
        assert!(!slot.is_ready());
        assert!(slot.complete(8), "the claimed park is owed a wake");
        assert!(slot.is_ready());
        assert_eq!(slot.take(), 8);
    }

    #[test]
    fn work_outside_a_green_task_runs_inline() {
        // nothing in a unit test runs on a green worker, so `run` must take the
        // direct path: same thread, same answer.
        assert!(offload_target().is_none());
        let here = std::thread::current().id();
        assert!(run(&TEST_POOL, move || std::thread::current().id() == here));
    }
}
