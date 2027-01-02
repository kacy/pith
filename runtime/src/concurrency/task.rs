//! spawn/await entry points, and the os-thread task backend
//!
//! the `pith_spawn`/`pith_await`/`pith_task_*` exports route through the
//! scheduler seam (`scheduler.rs`), which picks green or os threads. this file
//! also holds the os-thread backend: one OS thread per task. its tasks live in
//! a shared generational slotmap (`Slab`) so a spawn/await/detach cycle
//! *reclaims* its slot instead of leaving a dead shell behind forever. the
//! reclamation shape (a free list of reusable indices plus a per-slot
//! generation stamped into the pith-facing handle) mirrors the green backend,
//! so a stale handle to a reused slot no longer resolves, and both backends
//! share one handle encoding (`scheduler::make_handle`).
//!
//! ## when a slot is reclaimed
//!
//! - **await** joins the thread, reads the result, and reclaims the slot: await
//!   consumes the handle (Rust-style), so it is never observed again.
//! - **detach** promises no one will await the task. if the body has already
//!   finished we reclaim right away; if it is still running we flag it
//!   `reclaim_on_done` and the completing thread reclaims the slot as it exits.
//!   this matches green's `green_detach` policy exactly, so the two backends
//!   invalidate a detached handle at the same observable point: while the task
//!   runs the handle stays valid (e.g. `is_done` still answers), and it is
//!   reclaimed once the body completes.
//!
//! ## where the on-completion reclaim happens
//!
//! green runs its reclaim from the worker's `finish_task`. the os-thread backend
//! has no worker, so the task's own OS thread performs the same step as it exits:
//! after it records the result and wakes awaiters, it calls back into the slab to
//! either reclaim itself (if it was detached) or mark itself `finished` so a
//! later detach can reclaim immediately. that callback is why `os_thread_spawn`
//! reserves the slot up front: the thread needs its own `(index, generation)`.
//!
//! ## why dropping a slot is memory-safe here
//!
//! a task's body runs on its own OS thread; the slab slot holds only a
//! `JoinHandle` and a clone of the `Arc<shared>` join channel. dropping the slot
//! never touches a running body. dropping the `JoinHandle` merely detaches the
//! thread (it runs to completion and the OS reclaims it), and the `Arc` clone is
//! refcounted; the thread keeps its own clone. so reclaiming a slot is safe
//! whether or not the body has finished; the `reclaim_on_done` deferral above is
//! about *when the handle should stop resolving*, matching green, not about
//! memory safety.

//! ## lock ordering
//!
//! `TASKS` (the global slab lock) and each task's `TaskShared` mutex are never
//! nested: every operation copies out the `Arc` under `TASKS`, drops `TASKS`,
//! and only then locks `TaskShared` (or joins the thread).

use super::scheduler::{make_handle, split_handle, GEN_MASK};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::JoinHandle;

static TASKS: LazyLock<Mutex<Slab>> = LazyLock::new(|| Mutex::new(Slab::new()));

fn lock_tasks() -> MutexGuard<'static, Slab> {
    crate::sync::lock(&TASKS)
}

fn lock_shared(lock: &Mutex<TaskShared>) -> MutexGuard<'_, TaskShared> {
    crate::sync::lock(lock)
}

struct TaskState {
    handle: Option<JoinHandle<()>>,
    shared: Arc<(Mutex<TaskShared>, Condvar)>,
    /// set by `detach` on a task whose body is still running: no one will await
    /// it, so the completing thread reclaims its slot the moment it finishes
    /// rather than leaking it for the life of the process. mirrors the green
    /// backend's `Join::detached`.
    reclaim_on_done: bool,
    /// set by the completing thread (under the slab lock) once its body has
    /// returned. it is the os-thread analogue of green's `state == Done`: a later
    /// `detach` reads it to decide whether to reclaim immediately (body already
    /// finished) or defer via `reclaim_on_done` (body still running).
    finished: bool,
}

struct TaskShared {
    done: bool,
    /// the task's result until an await takes it.
    result: Option<i64>,
    /// captured runtime error when an isolated OS-thread task trapped.
    trap: Option<crate::failure::TaskTrap>,
    /// awaiters currently blocked in `cvar.wait`. completion only signals the
    /// condvar when this is non-zero: a detached or not-yet-awaited task then
    /// skips the notify entirely, and a later awaiter sees `done` before it
    /// ever waits.
    waiters: u32,
}

// ---------------------------------------------------------------------------
// generational slotmap
//
// `entries` grows on demand and `free` holds the indices of reclaimed slots
// ready for the next spawn. without reclamation this vector grew by one entry
// per task ever spawned and never shrank, an unbounded leak on a long-running
// server that fans out one task per connection. reusing a slot bumps its
// generation so a stale handle can never alias the task that takes its place.
// ---------------------------------------------------------------------------

/// index into the task slab. the pith-facing handle is not the raw index: it
/// packs the index with the slot's generation (see `make_handle`).
type TaskId = usize;

/// one slab entry: a task plus the generation stamp that makes its handle unique
/// across slot reuse. reclaiming a task drops the `TaskState` (dropping its
/// `JoinHandle` and its clone of the join `Arc`) and bumps `generation`, so any
/// handle still naming this slot no longer resolves.
struct Slot {
    task: Option<TaskState>,
    generation: u32,
}

/// the task slab: a generational slotmap. see the module-level note on why
/// reclamation exists and why it is safe to drop an os-thread slot at any time.
struct Slab {
    entries: Vec<Slot>,
    free: Vec<TaskId>,
}

impl Slab {
    fn new() -> Self {
        Slab {
            entries: Vec::new(),
            free: Vec::new(),
        }
    }

    /// place `task` in a slot and return its `(index, generation)`. reuses a
    /// reclaimed index when one is free, otherwise appends a fresh slot.
    fn insert(&mut self, task: TaskState) -> (TaskId, u32) {
        if let Some(index) = self.free.pop() {
            let slot = &mut self.entries[index];
            debug_assert!(slot.task.is_none(), "a free slot must be empty");
            slot.task = Some(task);
            (index, slot.generation)
        } else {
            let index = self.entries.len();
            self.entries.push(Slot {
                task: Some(task),
                generation: 0,
            });
            (index, 0)
        }
    }

    /// resolve a handle-checked task: the slot must both exist and still carry
    /// `generation`, or this returns `None` (a stale handle to a reused slot).
    fn get_checked(&mut self, id: TaskId, generation: u32) -> Option<&mut TaskState> {
        let slot = self.entries.get_mut(id)?;
        if slot.generation != generation {
            return None;
        }
        slot.task.as_mut()
    }

    /// drop a slot: empty it, bump the generation (so the old handle no longer
    /// resolves), and queue the index for reuse. returns the pith-facing handle
    /// that named the slot so the caller can unregister it. the single place that
    /// actually frees a slot: `reclaim`/`detach`/`mark_finished_and_maybe_reclaim`
    /// all funnel through it after their own generation checks.
    fn free_slot(&mut self, id: TaskId) -> i64 {
        let slot = &mut self.entries[id];
        let handle = make_handle(id, slot.generation);
        slot.task = None;
        slot.generation = slot.generation.wrapping_add(1) & GEN_MASK;
        self.free.push(id);
        handle
    }

    /// reclaim a slot, but only if it still carries `expected_gen`. the caller
    /// (await) has already joined the thread, so the body is finished. the
    /// generation gate means that when several callers race to reclaim the same
    /// handle, exactly the first succeeds and the rest no-op. returns `true` when
    /// it reclaimed.
    fn reclaim(&mut self, id: TaskId, expected_gen: u32) -> bool {
        match self.entries.get(id) {
            Some(slot) if slot.generation == expected_gen && slot.task.is_some() => {
                self.free_slot(id);
                true
            }
            _ => false,
        }
    }

    /// the task body has returned. reclaim the slot now if the task was detached
    /// while it ran (no one will await it), returning the handle to unregister;
    /// otherwise record that the body `finished` so a later detach can reclaim
    /// immediately. only acts on the slot that still carries `generation`. mirrors
    /// the detached-task retire in green's `finish_task`.
    fn mark_finished_and_maybe_reclaim(&mut self, id: TaskId, generation: u32) -> Option<i64> {
        let reclaim_now = {
            let task = self.get_checked(id, generation)?;
            if task.reclaim_on_done {
                true
            } else {
                task.finished = true;
                false
            }
        };
        reclaim_now.then(|| self.free_slot(id))
    }

    /// detach a task: reclaim it immediately if its body has already finished,
    /// otherwise flag it so the completing thread reclaims it on the way out (see
    /// `mark_finished_and_maybe_reclaim`). only acts on the slot that still carries
    /// `generation`. returns the handle to unregister when it reclaimed right now,
    /// else `None`. mirrors `green_detach`.
    #[cfg(test)]
    fn detach(&mut self, id: TaskId, generation: u32) -> Option<i64> {
        self.detach_with_shared(id, generation).map(|(handle, _)| handle)
    }

    /// Same as `detach`, also returning the reclaimed task's `shared` handle so
    /// `os_thread_detach` can check and log a trapped task outside `TASKS`.
    fn detach_with_shared(
        &mut self,
        id: TaskId,
        generation: u32,
    ) -> Option<(i64, Arc<(Mutex<TaskShared>, Condvar)>)> {
        let shared_if_reclaim = {
            let task = self.get_checked(id, generation)?;
            if task.finished {
                Some(task.shared.clone())
            } else {
                task.reclaim_on_done = true;
                None
            }
        };
        shared_if_reclaim.map(|shared| (self.free_slot(id), shared))
    }
}

/// Codegen-facing spawn entrypoint. Routes through the scheduler seam so the
/// task backend (green or os threads, see `scheduler.rs`) is chosen without
/// the compiler ever caring which one runs.
#[no_mangle]
pub unsafe extern "C" fn pith_spawn(closure_handle: i64) -> i64 {
    // what the new task captured is reachable from two tasks from here on
    // SAFETY: `closure_handle` is a live closure handle or 0 (validated downstream).
    unsafe {
        crate::share::share_value(closure_handle, crate::collections::list::ListTypeTag::Closure);
        crate::concurrency::scheduler::spawn(closure_handle)
    }
}

/// Run a compiler-emitted Pith closure body (inside an isolation catch frame
/// when `isolated` is true) and release the task's owned closure reference.
///
/// # Safety
/// `closure_handle` must be a valid Pith closure handle whose ownership was
/// transferred to the task.
unsafe fn run_task_closure(
    closure_handle: i64,
    isolated: bool,
) -> Result<i64, crate::failure::TaskTrap> {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if isolated {
            // SAFETY: `closure_handle` is a valid closure handle kept alive until released below.
            unsafe { crate::failure::run_isolated_closure(closure_handle) }
        } else {
            // SAFETY: `closure_handle` is a valid closure handle kept alive until released below.
            Ok(unsafe { super::scheduler::invoke_closure(closure_handle) })
        }
    }));
    // the body has run, so release the one closure reference the task owned.
    // otherwise every spawned task leaks its closure environment (the emitter
    // moves the closure into `spawn` and never releases it). mirrors the green
    // backend's release in `teardown_task_in_coroutine`.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Task owned one reference to `closure_handle` transferred by `spawn`.
        unsafe { crate::runtime_core::release_closure(closure_handle) };
    }));
    match outcome {
        Ok(res) => res,
        Err(_) => Ok(0),
    }
}

#[cfg(test)]
fn os_thread_spawn_with(run: impl FnOnce() -> i64 + Send + 'static) -> i64 {
    os_thread_spawn_outcome(move || Ok(run()))
}

fn os_thread_spawn_outcome(
    run: impl FnOnce() -> Result<i64, crate::failure::TaskTrap> + Send + 'static,
) -> i64 {
    let shared = Arc::new((
        Mutex::new(TaskShared {
            done: false,
            result: None,
            trap: None,
            waiters: 0,
        }),
        Condvar::new(),
    ));
    let shared_clone = shared.clone();

    // reserve the slot before spawning so the worker thread knows its own
    // `(index, generation)` for the reclaim-on-completion callback. the handle is
    // filled in right after the thread starts; detach/await cannot run yet (the
    // pith-facing handle has not been returned), so publishing the slot
    // handle-less for that brief window is safe.
    let (index, generation) = lock_tasks().insert(TaskState {
        handle: None,
        shared,
        reclaim_on_done: false,
        finished: false,
    });
    let task_handle = make_handle(index, generation);

    // the task thread moves reference counts, so it is a mutator the cycle
    // collector must be able to stop. its slot is created and registered here,
    // on the spawning thread, so a stop-the-world rendezvous can never scan
    // the gap between the thread starting and registering itself; the
    // thread-local owner installed by `adopt_mutator_slot` marks the slot
    // exited as the thread returns.
    let cycle_slot = crate::cycle::mutator_slot_for_spawn();
    let cycle_slot_on_err = cycle_slot.clone();
    let spawned = crate::threads::start(None, move || {
        crate::cycle::adopt_mutator_slot(cycle_slot);
        crate::stack_guard::enter_thread();
        // Contain Rust panics across both the task body and TLS teardown so
        // completion publication and slab reclamation always run and
        // `os_thread_await` can never deadlock on `!state.done`.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or(Ok(0));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            crate::runtime_core::release_thread_tls,
        ));
        // publish completion to awaiters (condvar).
        {
            let (lock, cvar) = &*shared_clone;
            let mut state = lock_shared(lock);
            state.done = true;
            match outcome {
                Ok(result) => state.result = Some(result),
                Err(trap) => state.trap = Some(trap),
            }
            if state.waiters > 0 {
                cvar.notify_all();
            }
        }
        // then run the slab-side completion, the os-thread analogue of green's
        // `finish_task` reclaim: reclaim our slot now if we were detached, else
        // record that we finished so a later detach reclaims immediately. done
        // outside the shared lock; the slab lock is a separate, un-nested lock.
        let reclaimed = lock_tasks()
            .mark_finished_and_maybe_reclaim(index, generation)
            .is_some();
        if reclaimed {
            let trap = {
                let (lock, _) = &*shared_clone;
                lock_shared(lock).trap.take()
            };
            if let Some(trap) = trap {
                crate::failure::log_detached_task_trap(&trap);
            }
        }
    });

    let join_handle = match spawned {
        Ok(handle) => handle,
        Err(_) => {
            crate::cycle::abandon_mutator_slot(cycle_slot_on_err);
            lock_tasks().reclaim(index, generation);
            return 0;
        }
    };

    // store the JoinHandle. the thread may already have finished and marked its
    // slot `finished`, but it can never have *reclaimed* it yet (reclaim needs
    // `reclaim_on_done`, which only detach sets, and detach cannot run before we
    // return the handle), so the slot is still present.
    if let Some(task) = lock_tasks().get_checked(index, generation) {
        task.handle = Some(join_handle);
    } else {
        // unreachable given the argument above; drop the handle (detaching the
        // thread) rather than panic if that reasoning ever failed.
        drop(join_handle);
    }
    task_handle
}

/// Spawn for the os-thread backend: one OS thread per task.
pub(crate) unsafe fn os_thread_spawn(closure_handle: i64) -> i64 {
    if closure_handle == 0 {
        return 0;
    }
    let isolated = crate::failure::is_isolated();
    // SAFETY: Caller guarantees `closure_handle` is a valid closure handle transferred to this task.
    let task_handle =
        os_thread_spawn_outcome(move || unsafe { run_task_closure(closure_handle, isolated) });
    if task_handle == 0 {
        // Spawn failed before the child thread ever started; release the
        // closure reference that was transferred to the task.
        // SAFETY: `closure_handle` was transferred to this spawn call.
        unsafe { crate::pith_closure_release(closure_handle) };
    }
    task_handle
}

/// Codegen-facing await entrypoint. Routes through the scheduler seam, the
/// mirror of `pith_spawn`.
///
/// a task hands its result over once, with the count it holds on it. a second
/// await has nothing to return: a zero would be a wrong answer for an int and a
/// null pointer for a struct, so it is a runtime error.
#[no_mangle]
pub unsafe extern "C" fn pith_await(task_handle: i64) -> i64 {
    match crate::concurrency::scheduler::await_task(task_handle) {
        Some(result) => result,
        None => crate::failure::fail_static(
            "this task was already awaited or detached. a task's result can be taken once",
        ),
    }
}

/// Join an os-thread task and return its result. Awaiting consumes the handle
/// (Rust-style), so once the result is read the slab slot is reclaimed and the
/// handle unregistered; a second await of the same handle, whether it runs
/// after the first or alongside it, and an await of a stale/garbage one,
/// answer `None`. If an isolated child task trapped, re-raises its error on
/// the caller via `failure::fail_propagated`.
pub(crate) fn os_thread_await(task_handle: i64) -> Option<i64> {
    match os_thread_await_outcome(task_handle) {
        super::scheduler::AwaitOutcome::Value(v) => Some(v),
        super::scheduler::AwaitOutcome::Unavailable => None,
        super::scheduler::AwaitOutcome::Trapped(trap) => crate::failure::fail_propagated(trap),
    }
}

fn os_thread_await_outcome(task_handle: i64) -> super::scheduler::AwaitOutcome {
    use super::scheduler::AwaitOutcome;

    let Some((index, generation)) = split_handle(task_handle) else {
        return AwaitOutcome::Unavailable;
    };
    // clone the join arc and take the JoinHandle out under the slab lock. the
    // clone lets us wait for the result without holding the slab lock (running
    // pith code can spawn, which needs the same lock). a stale handle whose slot
    // was reused resolves to `None` here.
    let taken = {
        let mut t = lock_tasks();
        t.get_checked(index, generation)
            .map(|task| (task.shared.clone(), task.handle.take()))
    };

    let Some((shared, join_handle)) = taken else {
        return AwaitOutcome::Unavailable;
    };
    if let Some(join_handle) = join_handle {
        // a native window for the cycle collector: the join blocks until the
        // task thread exits and reads no heap handle while it does. without
        // this, a main thread parked in await forever would keep every
        // collection from ever stopping the world.
        let _native = crate::cycle::native_bracket();
        let _ = join_handle.join();
    }
    let outcome = {
        let (lock, cvar) = &*shared;
        let mut state = lock_shared(lock);
        while !state.done {
            state.waiters += 1;
            state = crate::sync::wait_native(lock, cvar, state);
            state.waiters -= 1;
        }
        // the result carries the task's count on whatever it returned, so only
        // one awaiter may have it, or it would be released twice. the first to
        // get here takes it, under the lock; an await of the same handle racing
        // this one gets `Unavailable`, the answer green gives once the first
        // await has retired the task.
        if let Some(trap) = state.trap.take() {
            AwaitOutcome::Trapped(trap)
        } else if let Some(val) = state.result.take() {
            AwaitOutcome::Value(val)
        } else {
            AwaitOutcome::Unavailable
        }
    };

    // the task is finished and we have consumed its result (we still hold `shared`
    // for the value), so this handle will not be observed again. reclaim the slot.
    // the reclaim is generation-gated, so if the task was already reclaimed (it
    // was detached, or another awaiter of the same handle beat us) this is a safe
    // no-op and we skip the unregister.
    lock_tasks().reclaim(index, generation);
    outcome
}

/// Codegen-facing "is this task done?" entrypoint. Routed through the scheduler
/// seam so it consults whichever backend actually owns the task.
#[no_mangle]
pub extern "C" fn pith_task_is_done(task_handle: i64) -> i64 {
    crate::concurrency::scheduler::task_is_done(task_handle)
}

/// Poll an os-thread task's done flag. A stale or garbage handle reports "not
/// done" (0) rather than reading a reused slot.
pub(crate) fn os_thread_is_done(task_handle: i64) -> i64 {
    let Some((index, generation)) = split_handle(task_handle) else {
        return 0;
    };
    let shared = {
        let mut t = lock_tasks();
        t.get_checked(index, generation)
            .map(|task| task.shared.clone())
    };
    if let Some(shared) = shared {
        let (lock, _) = &*shared;
        let state = lock_shared(lock);
        return if state.done { 1 } else { 0 };
    }
    0
}

/// Codegen-facing detach entrypoint. Routed through the scheduler seam, the
/// mirror of `pith_task_is_done`.
#[no_mangle]
pub extern "C" fn pith_task_detach(task_handle: i64) {
    crate::concurrency::scheduler::task_detach(task_handle)
}

/// Detach an os-thread task: a promise that no one will await it, so its slab
/// slot can be reclaimed instead of leaking. if the body has already finished we
/// reclaim right here; otherwise we flag it and the completing thread reclaims it
/// on the way out. matches green's `green_detach` so a detached handle is
/// invalidated at the same point on both backends. a stale or invalid handle is a
/// no-op.
pub(crate) fn os_thread_detach(task_handle: i64) {
    let Some((index, generation)) = split_handle(task_handle) else {
        return;
    };
    if let Some((_, shared)) = lock_tasks().detach_with_shared(index, generation) {
        let trap = {
            let (lock, _) = &*shared;
            lock_shared(lock).trap.take()
        };
        if let Some(trap) = trap {
            crate::failure::log_detached_task_trap(&trap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a slab entry for the slot-logic tests. `finished` seeds the slab-local
    // completion flag; the thread handle is always absent (these tests never run
    // a real thread, only exercise slot bookkeeping).
    fn dummy_task(finished: bool) -> TaskState {
        TaskState {
            handle: None,
            shared: Arc::new((
                Mutex::new(TaskShared {
                    done: finished,
                    result: None,
                    trap: None,
                    waiters: 0,
                }),
                Condvar::new(),
            )),
            reclaim_on_done: false,
            finished,
        }
    }

    // reclaiming a slot frees it; the next insert reuses the index at a bumped
    // generation, so the old handle can never alias the new task.
    #[test]
    fn slab_reclaim_reuses_slot_with_bumped_generation() {
        let mut slab = Slab::new();
        let (id, generation) = slab.insert(dummy_task(true));
        assert_eq!((id, generation), (0, 0));
        assert!(slab.get_checked(id, generation).is_some());

        assert!(slab.reclaim(id, generation));
        assert!(
            slab.get_checked(id, generation).is_none(),
            "stale handle must not resolve"
        );

        let (id2, gen2) = slab.insert(dummy_task(true));
        assert_eq!(id2, id, "freed index is reused");
        assert_ne!(gen2, generation, "generation bumped");

        // reclaiming again with the stale generation is a no-op.
        assert!(!slab.reclaim(id, generation));
    }

    // reclaim only touches the slot that still carries the expected generation.
    #[test]
    fn slab_reclaim_wrong_generation_is_noop() {
        let mut slab = Slab::new();
        let (id, generation) = slab.insert(dummy_task(true));
        assert!(!slab.reclaim(id, generation.wrapping_add(1)));
        assert!(
            slab.get_checked(id, generation).is_some(),
            "slot survives a mismatched reclaim"
        );
    }

    // reclaiming an already-empty slot (a double reclaim, or a garbage index) is a
    // safe no-op rather than a panic or a spurious free-list entry.
    #[test]
    fn slab_reclaim_empty_or_missing_is_noop() {
        let mut slab = Slab::new();
        let (id, generation) = slab.insert(dummy_task(true));
        assert!(slab.reclaim(id, generation));
        // the slot is empty now; reclaiming it again does nothing.
        assert!(!slab.reclaim(id, generation.wrapping_add(1)));
        // an index that was never allocated is also a no-op.
        assert!(!slab.reclaim(999, 0));
    }

    // detaching a still-running task defers: the handle stays valid (so is_done
    // still answers), and the completing thread's `mark_finished` reclaims it.
    #[test]
    fn slab_detach_running_task_reclaims_on_finish() {
        let mut slab = Slab::new();
        let (id, generation) = slab.insert(dummy_task(false));
        assert_eq!(slab.detach(id, generation), None, "running detach defers");
        assert!(
            slab.get_checked(id, generation).is_some(),
            "handle stays valid while the task runs"
        );
        // the body finishing now reclaims it, because it was detached.
        assert_eq!(
            slab.mark_finished_and_maybe_reclaim(id, generation),
            Some(make_handle(id, generation))
        );
        assert!(slab.get_checked(id, generation).is_none());
    }

    // when the body finishes before any detach, `mark_finished` just records
    // `finished` (no reclaim); a later detach then reclaims immediately.
    #[test]
    fn slab_detach_finished_task_reclaims_immediately() {
        let mut slab = Slab::new();
        let (id, generation) = slab.insert(dummy_task(false));
        assert_eq!(
            slab.mark_finished_and_maybe_reclaim(id, generation),
            None,
            "an undetached finish only marks the slot"
        );
        assert!(slab.get_checked(id, generation).is_some());

        assert_eq!(slab.detach(id, generation), Some(make_handle(id, generation)));
        assert!(slab.get_checked(id, generation).is_none());
        // a second detach on the now-stale handle is a no-op.
        assert_eq!(slab.detach(id, generation), None);
    }

    // a finished task nobody detached is left alone by the completion reclaim: it
    // is the await path (not the thread) that reclaims it. mirrors green.
    #[test]
    fn slab_undetached_finish_does_not_reclaim() {
        let mut slab = Slab::new();
        let (id, generation) = slab.insert(dummy_task(false));
        assert_eq!(slab.mark_finished_and_maybe_reclaim(id, generation), None);
        assert!(slab.get_checked(id, generation).is_some());
        // await's reclaim still frees it.
        assert!(slab.reclaim(id, generation));
    }

    // get_checked rejects an out-of-range index instead of panicking, which is
    // what makes an await/is_done/detach on a garbage handle return safely.
    #[test]
    fn slab_get_checked_out_of_range_is_none() {
        let mut slab = Slab::new();
        assert!(slab.get_checked(0, 0).is_none());
        assert!(slab.get_checked(12345, 0).is_none());
    }

    // the FFI entrypoints must survive a garbage or stale handle: an unregistered
    // id fails the registry check and returns the safe default (nothing / not-done /
    // no-op) without ever indexing the slab. these never spawn, so they touch no
    // real task; they only prove the guard rejects a bogus i64 without panicking.
    #[test]
    fn ffi_entrypoints_reject_garbage_handles() {
        for &bogus in &[0_i64, -1, i64::MAX, i64::MIN, 999_999_999] {
            assert_eq!(os_thread_await(bogus), None);
            assert_eq!(os_thread_is_done(bogus), 0);
            os_thread_detach(bogus); // must not panic
        }
    }

    #[test]
    fn os_thread_await_unblocks_when_task_panics() {
        let task = os_thread_spawn_with(|| panic!("intentional test panic"));
        assert_ne!(task, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let joiner = std::thread::spawn(move || {
            let res = os_thread_await(task);
            let _ = tx.send(res);
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).ok(),
            Some(Some(0)),
            "os_thread_await must unblock and return 0 if the task panics"
        );
        joiner.join().unwrap();
    }

    unsafe extern "C-unwind" fn os_panicking_tls_dtor(_ptr: i64) {
        panic!("intentional panic inside OS-thread TLS Drop");
    }

    #[test]
    fn os_thread_await_unblocks_when_tls_drop_panics() {
        use crate::collections::list::ListTypeTag;
        use crate::runtime_core::{pith_struct_alloc, pith_struct_set_dtor, pith_tls_set_tagged};

        let task = os_thread_spawn_with(|| {
            unsafe {
                let s = pith_struct_alloc(1);
                pith_struct_set_dtor(s, os_panicking_tls_dtor as *const () as usize as i64);
                pith_tls_set_tagged(0, s, ListTypeTag::Struct as i64);
            }
            77
        });
        assert_ne!(task, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let joiner = std::thread::spawn(move || {
            let res = os_thread_await(task);
            let _ = tx.send(res);
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).ok(),
            Some(Some(77)),
            "os_thread_await must unblock even when release_thread_tls panics"
        );
        joiner.join().unwrap();
    }

    extern "C" fn os_cleanup_cb(closure: i64) -> i64 {
        let flag = unsafe { crate::pith_closure_get_env(closure, 0) }
            as *const std::sync::atomic::AtomicI64;
        unsafe { (*flag).fetch_add(1, std::sync::atomic::Ordering::SeqCst) };
        0
    }

    extern "C" fn os_child_traps_with_lock_and_cleanup(closure: i64) -> i64 {
        let mu = unsafe { crate::pith_closure_get_env(closure, 0) }
            as *mut crate::concurrency::mutex::PithMutexHandle;
        let flag = unsafe { crate::pith_closure_get_env(closure, 1) };
        assert_eq!(crate::failure::pith_is_isolated(), 1);
        unsafe { crate::concurrency::mutex::pith_mutex_lock(mu) };
        let hook = crate::pith_closure_new(os_cleanup_cb as *const () as usize as i64);
        unsafe {
            crate::pith_closure_set_env(hook, 0, flag);
            let tok = crate::failure::pith_isolate_push_cleanup(hook);
            assert!(tok > 0);
            crate::pith_closure_release(hook);
        }
        crate::failure::fail(String::from("os-child-boom"))
    }

    #[test]
    fn isolated_os_thread_child_trap_reraises_on_await_and_runs_recovery() {
        use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
        use crate::concurrency::sync_handle::pith_sync_release;
        use std::sync::atomic::{AtomicI64, Ordering};

        let mu = pith_mutex_new();
        let cleanup_hits = AtomicI64::new(0);

        extern "C" fn parent(closure: i64) -> i64 {
            let mu_addr = unsafe { crate::pith_closure_get_env(closure, 0) };
            let flag_addr = unsafe { crate::pith_closure_get_env(closure, 1) };
            let child_closure = crate::pith_closure_new(
                os_child_traps_with_lock_and_cleanup as *const () as usize as i64,
            );
            unsafe {
                crate::pith_closure_set_env(child_closure, 0, mu_addr);
                crate::pith_closure_set_env(child_closure, 1, flag_addr);
            }
            let child = unsafe { os_thread_spawn(child_closure) };
            assert_ne!(child, 0);
            os_thread_await(child).unwrap_or(0)
        }

        let parent_closure = crate::pith_closure_new(parent as *const () as usize as i64);
        unsafe {
            crate::pith_closure_set_env(parent_closure, 0, mu as i64);
            crate::pith_closure_set_env(
                parent_closure,
                1,
                (&cleanup_hits as *const AtomicI64) as i64,
            );
        }
        let err = unsafe { crate::failure::run_isolated_closure(parent_closure) }.unwrap_err();
        unsafe { crate::pith_closure_release(parent_closure) };
        assert_eq!(err.message, "os-child-boom");
        assert_eq!(cleanup_hits.load(Ordering::SeqCst), 1);

        unsafe {
            pith_mutex_lock(mu);
            pith_mutex_unlock(mu);
            pith_sync_release(mu as i64);
        }
    }

    extern "C" fn os_grandchild_traps(_closure: i64) -> i64 {
        assert_eq!(crate::failure::pith_is_isolated(), 1);
        crate::failure::fail(String::from("os-grandchild-boom"))
    }

    extern "C" fn os_middle_awaits_grandchild(_closure: i64) -> i64 {
        assert_eq!(crate::failure::pith_is_isolated(), 1);
        let gc_closure = crate::pith_closure_new(os_grandchild_traps as *const () as usize as i64);
        let gc = unsafe { os_thread_spawn(gc_closure) };
        assert_ne!(gc, 0);
        os_thread_await(gc).unwrap_or(0)
    }

    #[test]
    fn isolated_os_thread_grandchild_inherits_isolation() {
        extern "C" fn parent(_closure: i64) -> i64 {
            let mid_closure =
                crate::pith_closure_new(os_middle_awaits_grandchild as *const () as usize as i64);
            let mid = unsafe { os_thread_spawn(mid_closure) };
            assert_ne!(mid, 0);
            os_thread_await(mid).unwrap_or(0)
        }

        let parent_closure = crate::pith_closure_new(parent as *const () as usize as i64);
        let err = unsafe { crate::failure::run_isolated_closure(parent_closure) }.unwrap_err();
        unsafe { crate::pith_closure_release(parent_closure) };
        assert_eq!(err.message, "os-grandchild-boom");
    }

    extern "C" fn os_detached_trapper(closure: i64) -> i64 {
        let gate = unsafe { crate::pith_closure_get_env(closure, 0) }
            as *const std::sync::atomic::AtomicI64;
        if !gate.is_null() {
            while unsafe { (*gate).load(std::sync::atomic::Ordering::Acquire) } == 0 {
                std::thread::yield_now();
            }
        }
        crate::failure::fail(String::from("os-detached-boom"))
    }

    #[test]
    fn isolated_os_thread_detached_before_and_after_trap_does_not_crash() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::time::{Duration, Instant};

        // Case 1: detach while running, then child traps.
        let gate = AtomicI64::new(0);
        extern "C" fn spawn_and_detach_early(closure: i64) -> i64 {
            let gate_addr = unsafe { crate::pith_closure_get_env(closure, 0) };
            let c = crate::pith_closure_new(os_detached_trapper as *const () as usize as i64);
            unsafe { crate::pith_closure_set_env(c, 0, gate_addr) };
            let h = unsafe { os_thread_spawn(c) };
            os_thread_detach(h);
            h
        }
        let c1 = crate::pith_closure_new(spawn_and_detach_early as *const () as usize as i64);
        unsafe { crate::pith_closure_set_env(c1, 0, (&gate as *const AtomicI64) as i64) };
        let h1 = unsafe { crate::failure::run_isolated_closure(c1) }.unwrap();
        unsafe { crate::pith_closure_release(c1) };
        gate.store(1, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let (idx, gen_id) = split_handle(h1).unwrap();
            if lock_tasks().get_checked(idx, gen_id).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let (idx, gen_id) = split_handle(h1).unwrap();
        assert!(lock_tasks().get_checked(idx, gen_id).is_none());

        // Case 2: child traps first, then caller detaches afterwards.
        extern "C" fn spawn_no_detach(_closure: i64) -> i64 {
            let c = crate::pith_closure_new(os_detached_trapper as *const () as usize as i64);
            unsafe { crate::pith_closure_set_env(c, 0, 0) };
            unsafe { os_thread_spawn(c) }
        }
        let c2 = crate::pith_closure_new(spawn_no_detach as *const () as usize as i64);
        let h2 = unsafe { crate::failure::run_isolated_closure(c2) }.unwrap();
        unsafe { crate::pith_closure_release(c2) };
        let deadline = Instant::now() + Duration::from_secs(2);
        while os_thread_is_done(h2) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(os_thread_is_done(h2), 1);
        os_thread_detach(h2);
        assert_eq!(os_thread_await(h2), None);
    }

    extern "C" fn os_reports_isolated(_closure: i64) -> i64 {
        crate::failure::pith_is_isolated()
    }

    #[test]
    fn unisolated_os_thread_child_stays_unisolated() {
        assert_eq!(crate::failure::pith_is_isolated(), 0);
        let c = crate::pith_closure_new(os_reports_isolated as *const () as usize as i64);
        let h = unsafe { os_thread_spawn(c) };
        assert_eq!(os_thread_await(h), Some(0));
    }
}
