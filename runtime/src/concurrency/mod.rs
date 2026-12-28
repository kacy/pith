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
pub mod scheduler;
pub mod semaphore;
pub mod sync_handle;
pub mod task;
pub mod waitgroup;

// Re-export FFI functions for use by the codegen
pub use atomic_int::{
    pith_atomic_int_compare_set, pith_atomic_int_fetch_add, pith_atomic_int_fetch_sub,
    pith_atomic_int_get, pith_atomic_int_new, pith_atomic_int_set,
};
pub use c_call::pith_call_blocking;
pub use callback::{pith_callback_enter, pith_callback_leave};
pub use channel::{
    pith_channel_cap, pith_channel_close, pith_channel_is_closed, pith_channel_len,
    pith_channel_new, pith_channel_recv, pith_channel_release, pith_channel_retain,
    pith_channel_send, pith_channel_try_recv, pith_channel_try_send, pith_select_end,
    pith_select_new, pith_select_received, pith_select_recv, pith_select_send, pith_select_wait,
};
pub use errand::pith_run_errand;
pub use mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
pub use semaphore::{pith_semaphore_acquire, pith_semaphore_new, pith_semaphore_release};
pub use sync_handle::{pith_sync_release, pith_sync_retain};
pub use waitgroup::{
    pith_waitgroup_add, pith_waitgroup_done, pith_waitgroup_new, pith_waitgroup_wait,
};
