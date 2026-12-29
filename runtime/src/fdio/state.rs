//! The state of a file handle, for a wait. `runtime/loom_pith` compiles this file too, with
//! loom's words, so it uses only what `crate::sync` has there.

use crate::sync::{fence, AtomicI64};
use std::sync::atomic::Ordering;

/// The state that `std.runtime.handle_table` keeps of a handle. Whoever waits holds the
/// handle, so the state stays that of this handle.
#[derive(Clone, Copy)]
pub(crate) struct HandleState<'a>(pub(crate) &'a AtomicI64);

impl HandleState<'_> {
    /// these two are the same in `handle_table.pith`.
    pub(crate) const LIVE: i64 = 1 << 31;
    pub(crate) const SHUT_DOWN: i64 = 1 << 28;

    /// A wait notes first where it is going to wait, and then looks here. A close or a
    /// shutdown changes the state first, and then looks for waits. Both have a fence between
    /// the two steps, so one of them sees the other.
    fn load(self) -> i64 {
        fence(Ordering::SeqCst);
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn is_live(self) -> bool {
        self.load() & Self::LIVE != 0
    }

    /// whether the handle is open, and not shut down.
    pub(crate) fn is_active(self) -> bool {
        self.load() & (Self::LIVE | Self::SHUT_DOWN) == Self::LIVE
    }
}
