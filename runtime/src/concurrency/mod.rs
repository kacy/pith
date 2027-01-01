//! Concurrency primitives: Task, Channel, Mutex, WaitGroup, Semaphore,
//! green-thread scheduler, and blocking syscall thread pools.

pub mod atomic_int;
pub mod blocking;
pub mod c_call;
pub mod callback;
pub mod channel;
pub mod errand;
pub mod green;
pub mod mutex;
pub(crate) mod parking;
pub mod scheduler;
pub mod sync_handle;
pub mod task;

// Re-export FFI functions for use by the codegen
pub use atomic_int::{
    pith_atomic_int_compare_set, pith_atomic_int_fetch_add, pith_atomic_int_fetch_sub,
    pith_atomic_int_get, pith_atomic_int_new, pith_atomic_int_set, pith_cell_limit, pith_cell_wait,
    pith_cell_wake, pith_semaphore_new, pith_waitgroup_new,
};
pub use c_call::{pith_call_blocking, pith_calls_go_to_pool};
pub use callback::{pith_callback_enter, pith_callback_leave};
pub use channel::{
    pith_channel_count_close, pith_channel_drop_value, pith_channel_hold, pith_channel_let_go,
    pith_channel_new, pith_channel_not_found, pith_channel_release, pith_channel_retain,
};
pub use errand::{pith_errand_in_task, pith_run_errand};
pub use mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock, pith_word_lock, pith_word_unlock};
pub use parking::{pith_pause, pith_sleep_while_zero, pith_sleeper, pith_wake};
pub use sync_handle::{pith_sync_release, pith_sync_retain};
