//! Handle pointer pre-checks and the sharded registry for page-crossing lists.
//!
//! Almost every runtime heap object carries a magic word verified through
//! [`plausibly_aligned`] + [`crate::quarantine::magic_is`]. Lists also carry a
//! per-process `identity` word so `pith_auto_len` can tell a list apart from a
//! C string that happens to start with `LIST_MAGIC`. On the rare allocation
//! whose `identity` field would cross into the next 4 KiB page, the list is
//! registered here so `is_list_ptr` never reads across a page boundary.

use std::sync::{LazyLock, Mutex};

/// Pre-check before reading a magic word: dereferencing an unverified handle
/// requires at least struct alignment. Misaligned garbage (a common
/// corruption shape, and what the safe-defaults tests throw at us) fails
/// here instead of faulting; stale handles fail the magic compare because
/// free scrubs the word.
#[inline(always)]
pub(crate) fn plausibly_aligned<T>(ptr: *const ()) -> bool {
    !ptr.is_null() && (ptr as usize) % std::mem::align_of::<T>() == 0
}

/// The live page-crossing list set, split into independently locked shards.
/// Every list allocation used to register here and every free unregister (only
/// the few lists that cross a page boundary do now; see `is_list_ptr`), and a
/// single lock put all of a program's threads in one queue. 256 cache-line-
/// padded shards spread aligned addresses with a single Fibonacci hash.
const SHARDS: usize = 256;

/// One shard, padded to a cache line so neighbouring locks do not share one.
#[repr(align(64))]
struct Shard(Mutex<HandleSet>);

/// Keys are allocation addresses hashed with the runtime's integer hasher.
type HandleSet = crate::int_hash::IntSet<usize>;

static HANDLES: LazyLock<[Shard; SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| Shard(Mutex::new(HandleSet::default()))));

fn shard(key: usize) -> std::sync::MutexGuard<'static, HandleSet> {
    let index = (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - SHARDS.trailing_zeros());
    crate::sync::lock(&HANDLES[index as usize].0)
}

pub(crate) fn register(ptr: *const ()) {
    if ptr.is_null() {
        return;
    }
    shard(ptr as usize).insert(ptr as usize);
}

pub(crate) fn unregister(ptr: *const ()) -> bool {
    if ptr.is_null() {
        return false;
    }
    shard(ptr as usize).remove(&(ptr as usize))
}

pub(crate) fn is_valid(ptr: *const ()) -> bool {
    if ptr.is_null() {
        return false;
    }
    shard(ptr as usize).contains(&(ptr as usize))
}
