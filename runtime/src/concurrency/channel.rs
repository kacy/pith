//! The memory of a channel: how it is made, counted and freed, and what the cycle collector
//! sees of it. Everything that a program does with a channel is in Pith, in
//! `std.runtime.channel`, which uses the words of `Channel` by their offsets.
//!
//! A channel is one allocation, owned by its count like a string or a list. A call that uses
//! it needs no count of its own, because its caller has one for as long as the call takes.
//! Only a call that sleeps takes one (`pith_channel_hold`). Its caller may have borrowed the
//! handle from something that another task owns, and that task can let go meanwhile.

use crate::collections::list::{cycle_child_code, element_tag_from_code, release_element, ListTypeTag};
use crate::handle_registry;
use crate::quarantine::{self, Kind, Op};
use std::alloc::Layout;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU8, AtomicUsize, Ordering};

/// "PCHA", at the front of every channel. It is taken away when the channel is freed, so that
/// a stale handle is no channel any more.
const MAGIC: u32 = 0x50434841;

/// The most values that a channel can hold. The slots are made up front, so without a limit a
/// typo could end the process.
const MAX_CAPACITY: i64 = 1 << 24;

/// Bit 0 of `Channel::cycle_flags`: the channel is in the cycle collector's suspect buffer.
const BUFFERED: u8 = 1;

/// The bit of `Channel::sent` that says that the channel is closed.
const CLOSED: i64 = i64::MIN;

/// A position on a cache line of its own. Senders change one position and receivers the other,
/// and on one line each would slow the other side down.
#[repr(align(64))]
struct Position(AtomicI64);

/// A channel, with its slots behind it. `std.runtime.channel` has the same offsets, which a
/// test compares.
#[repr(C, align(64))]
struct Channel {
    magic: AtomicU32,
    /// the element tag of the values (`ListTypeTag`), which says how to release the ones that
    /// nobody received
    payload_tag: u8,
    cycle_flags: AtomicU8,
    /// owners, and calls that sleep
    refs: AtomicUsize,
    capacity: i64,
    /// the number of slots less one
    mask: i64,
    /// guards the lists of waiters
    lock: AtomicI64,
    /// the first who waits to receive, and the first who waits to send
    receivers: AtomicI64,
    senders: AtomicI64,
    /// how many values were sent, and received
    sent: Position,
    received: Position,
}

/// A place for a value. For the value at position `n`, `turn` is `n` while the slot is free and
/// `n + 1` once it has the value.
#[repr(C)]
struct Slot {
    turn: AtomicI64,
    value: AtomicI64,
}

// SAFETY: `magic` is a word of the channel that is cleared before the channel is freed.
unsafe impl handle_registry::MagicHandle for Channel {
    const MAGIC: u32 = MAGIC;
    #[inline(always)]
    fn magic_ptr(channel: *const Self) -> *const u32 {
        // SAFETY: only the address of a field, which the caller reads after a look at the
        // alignment.
        unsafe { std::ptr::addr_of!((*channel).magic) as *const u32 }
    }
}

/// How many slots a channel for this many values has: a power of two, so that a position finds
/// its slot with a mask, and at least 2, because in a single slot the end of one turn would be
/// the start of the next. A channel without a buffer has one that is never used, so that the
/// code which looks at the next slot needs no other case.
fn slots_for(capacity: i64) -> usize {
    match capacity {
        0 => 1,
        _ => (capacity as usize).next_power_of_two().max(2),
    }
}

/// The memory for a channel with this many slots.
fn layout(slots: usize) -> Layout {
    let size = size_of::<Channel>() + slots * size_of::<Slot>();
    // SAFETY: the alignment is that of a type, and `MAX_CAPACITY` keeps the size small.
    unsafe { Layout::from_size_align_unchecked(size, align_of::<Channel>()) }
}

impl Channel {
    fn slots(&self) -> &[Slot] {
        let count = slots_for(self.capacity);
        // SAFETY: the slots are in the same allocation, right behind the channel.
        unsafe { std::slice::from_raw_parts((self as *const Channel).add(1) as *const Slot, count) }
    }

    fn layout(&self) -> Layout {
        layout(slots_for(self.capacity))
    }

    fn element_tag(&self) -> ListTypeTag {
        element_tag_from_code(i32::from(self.payload_tag))
    }

    /// The position and the slot of every value in the channel, while nobody sends or receives.
    fn filled(&self) -> impl Iterator<Item = (i64, &Slot)> {
        let sent = self.sent.0.load(Ordering::Acquire) & !CLOSED;
        let received = self.received.0.load(Ordering::Acquire);
        (received..sent).filter_map(|position| {
            let slot = self.slots().get((position & self.mask) as usize)?;
            // a sender that the collector stopped may have a slot that it hasn't filled yet
            (slot.turn.load(Ordering::Acquire) == position + 1).then_some((position, slot))
        })
    }

    /// Take out the values that have a count, for the caller to release.
    fn take_values(&self) -> Vec<i64> {
        if matches!(self.element_tag(), ListTypeTag::Primitive) {
            return Vec::new();
        }
        let take = |(position, slot): (i64, &Slot)| {
            slot.turn.store(position + self.mask + 1, Ordering::Relaxed);
            slot.value.load(Ordering::Relaxed)
        };
        let values = self.filled().map(take).collect();
        self.received.0.store(self.sent.0.load(Ordering::Relaxed) & !CLOSED, Ordering::Relaxed);
        values
    }

    /// Give up one count. True if it was the last one, and the caller has to free the channel.
    #[inline(always)]
    fn dec_count(&self) -> bool {
        // while this count is still there, the channel can't die under the collector's hook
        if crate::cycle::cycle_gc_enabled()
            && self.refs.load(Ordering::Relaxed) > 1
            && cycle_child_code(self.element_tag()).is_some()
        {
            self.suspect();
        }
        match self.refs.fetch_sub(1, Ordering::Release) {
            0 => {
                quarantine::over_release(Kind::Channel);
                // put the count back, or it would wrap
                self.refs.fetch_add(1, Ordering::Relaxed);
                false
            }
            1 => {
                acquire_last_count!(self.refs);
                true
            }
            _ => false,
        }
    }

    /// Hand the channel to the cycle collector as a suspect, unless it is one.
    #[cold]
    #[inline(never)]
    fn suspect(&self) {
        if self.cycle_flags.fetch_or(BUFFERED, Ordering::Relaxed) & BUFFERED == 0 {
            // SAFETY: the caller holds a count, so the channel lives through the call.
            unsafe {
                crate::cycle::cycle_suspect(
                    self as *const Channel as usize,
                    crate::cycle::CYCLE_KIND_CHANNEL,
                );
            }
        }
    }
}

/// Look at the channel of a handle, if it has one.
///
/// # Safety
/// `handle` must be a channel that lives through the call, or garbage.
#[inline(always)]
unsafe fn with_channel<R>(handle: i64, op: Op, look: impl FnOnce(&Channel) -> R) -> Option<R> {
    let look = |channel: *const Channel| {
        // SAFETY: the magic word is there, and the caller keeps the channel alive.
        look(unsafe { &*channel })
    };
    // SAFETY: as above.
    unsafe { handle_registry::with_handle_ptr_for(handle as *const (), op, look) }
}

/// Make a channel that holds up to `capacity` values, and has values of this element tag.
#[no_mangle]
pub extern "C" fn pith_channel_new(capacity: i64, payload_tag: i64) -> i64 {
    let capacity = capacity.clamp(0, MAX_CAPACITY);
    let slots = slots_for(capacity);
    let layout = layout(slots);
    // SAFETY: the size isn't 0.
    let channel = unsafe { std::alloc::alloc(layout) } as *mut Channel;
    if channel.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    let position = || Position(AtomicI64::new(0));
    // SAFETY: the memory is new, and `layout` has room for the channel and its slots.
    unsafe {
        channel.write(Channel {
            magic: AtomicU32::new(MAGIC),
            payload_tag: payload_tag.clamp(0, 255) as u8,
            cycle_flags: AtomicU8::new(0),
            refs: AtomicUsize::new(1),
            capacity,
            mask: slots as i64 - 1,
            lock: AtomicI64::new(0),
            receivers: AtomicI64::new(0),
            senders: AtomicI64::new(0),
            sent: position(),
            received: position(),
        });
        let first = channel.add(1) as *mut Slot;
        // the turn before the first never comes
        let turn = if capacity == 0 { -1 } else { 0 };
        for at in 0..slots {
            // nobody reads a value before it is written
            std::ptr::addr_of_mut!((*first.add(at)).turn).write(AtomicI64::new(turn + at as i64));
        }
    }
    crate::perf_count(&crate::PERF_CHANNEL_NEWS, 1);
    crate::perf_count(&crate::PERF_CHANNEL_RETAINED_BYTES, layout.size());
    channel as i64
}

/// One more owner of a channel.
///
/// # Safety
/// `handle` must be a channel that lives through the call, or garbage, which is ignored.
#[no_mangle]
pub unsafe extern "C" fn pith_channel_retain(handle: i64) {
    let retain = |channel: &Channel| channel.refs.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the caller's, as above.
    unsafe { with_channel(handle, Op::Retain, retain) };
}

/// One owner fewer. The last one frees the channel and what is still in it. A destructor that
/// panics can pass through this one.
///
/// # Safety
/// `handle` must be a channel that the caller has a count of, or garbage, which is ignored.
pub(crate) unsafe fn release_channel(handle: i64) {
    // SAFETY: the caller's, as above.
    if unsafe { with_channel(handle, Op::Release, Channel::dec_count) } == Some(true) {
        let channel = handle as *mut Channel;
        // SAFETY: that was the last count, so nobody else has the channel. the values are
        // released after it is gone, because a value can hold the channel's last neighbours.
        unsafe {
            let (tag, values) = ((*channel).element_tag(), (*channel).take_values());
            free(channel);
            for value in values {
                release_element(tag, value);
            }
        }
    }
}

/// `release_channel`, for compiled code.
///
/// # Safety
/// As for `release_channel`.
#[no_mangle]
pub unsafe extern "C" fn pith_channel_release(handle: i64) {
    // SAFETY: the caller's.
    unsafe { release_channel(handle) };
}

/// End a channel that nobody has, and whose values are taken out. The collector may still have
/// its address, and frees the memory itself then.
unsafe fn free(channel: *mut Channel) {
    // SAFETY: the caller has the channel for itself.
    let (is_buffered, size) = unsafe {
        (*channel).magic.store(0, Ordering::Relaxed);
        let flags = (*channel).cycle_flags.load(Ordering::Relaxed);
        (flags & BUFFERED != 0, (*channel).layout().size())
    };
    crate::perf_count(&crate::PERF_CHANNEL_FREES, 1);
    crate::perf_count(&crate::PERF_CHANNEL_FREED_BYTES, size);
    if is_buffered && crate::cycle::cycle_gc_enabled() {
        crate::cycle::graveyard_defer(channel as usize, crate::cycle::CYCLE_KIND_CHANNEL);
    } else {
        // SAFETY: as above.
        unsafe { cycle_drop_channel_shell(channel as usize) };
    }
}

// --- what std.runtime.channel calls ---

/// Keep a channel for a call that is about to sleep. The compiler's passes don't take this for
/// a count of the program's, which they could move or leave out.
///
/// # Safety
/// `channel` must be a live channel.
#[no_mangle]
pub unsafe extern "C" fn pith_channel_hold(channel: i64) {
    // SAFETY: the caller's.
    unsafe { pith_channel_retain(channel) };
}

/// End a `pith_channel_hold`.
///
/// # Safety
/// `channel` must be held, and the caller must not use it any more.
#[no_mangle]
pub unsafe extern "C" fn pith_channel_let_go(channel: i64) {
    // SAFETY: the caller's.
    unsafe { release_channel(channel) };
}

/// Release a value that a select didn't send.
///
/// # Safety
/// `channel` must be a live channel, and `value` one of its kind that the caller has a count of.
#[no_mangle]
pub unsafe extern "C" fn pith_channel_drop_value(channel: i64, value: i64) {
    // SAFETY: the caller's.
    unsafe {
        if let Some(tag) = with_channel(channel, Op::Use, Channel::element_tag) {
            release_element(tag, value);
        }
    }
}

/// Report a handle that isn't a channel, if it was one before (see `quarantine`).
///
/// # Safety
/// `handle` must have been a channel, or be garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_channel_not_found(handle: i64) {
    // SAFETY: the caller's.
    unsafe { with_channel(handle, Op::Use, |_| ()) };
}

/// Count a channel that was closed, for `PITH_PERF_STATS`.
#[no_mangle]
pub extern "C" fn pith_channel_count_close() {
    crate::perf_count(&crate::PERF_CHANNEL_CLOSES, 1);
}

// --- what the cycle collector calls, while every task is stopped ---
//
// None of these takes the lock of a channel, which a stopped task may have. The values that are
// in a channel are the channel's, and the collector sees them. A value of a sender that waits is
// the sender's, whose count keeps it alive.

/// The channel's count, or none if it is dead.
pub(crate) unsafe fn cycle_channel_strong_count(handle: i64) -> Option<i64> {
    // SAFETY: the magic word is looked at first.
    let count = unsafe { with_channel(handle, Op::Use, |channel| channel.refs.load(Ordering::Relaxed)) };
    count.filter(|&count| count > 0).map(|count| count as i64)
}

/// Add to the channel's count, so that it lives while the collector takes it apart.
pub(crate) unsafe fn cycle_channel_guard_strong(handle: i64, delta: usize) {
    // SAFETY: the magic word is looked at first.
    unsafe { with_channel(handle, Op::Use, |channel| channel.refs.fetch_add(delta, Ordering::Relaxed)) };
}

/// Report every value in the channel that can be part of a cycle, with its kind.
pub(crate) unsafe fn cycle_channel_children(handle: i64, report: &mut dyn FnMut(i64, u8)) {
    let look = |channel: &Channel| {
        if let Some(kind) = cycle_child_code(channel.element_tag()) {
            for (_, slot) in channel.filled() {
                match slot.value.load(Ordering::Relaxed) {
                    0 => (),
                    value => report(value, kind),
                }
            }
        }
    };
    // SAFETY: the magic word is looked at first.
    unsafe { with_channel(handle, Op::Use, look) };
}

/// Empty a channel that is garbage, and release its values.
pub(crate) unsafe fn cycle_channel_release_elements(handle: i64) {
    let take = |channel: &Channel| (channel.element_tag(), channel.take_values());
    // SAFETY: the magic word is looked at first, and the channel had a count of each value.
    unsafe {
        if let Some((tag, values)) = with_channel(handle, Op::Use, take) {
            for value in values {
                release_element(tag, value);
            }
        }
    }
}

/// Free a channel that is garbage, and empty.
pub(crate) unsafe fn cycle_channel_free_dead(handle: i64) {
    // SAFETY: the magic word is looked at first, and nobody but the collector has the channel.
    unsafe {
        if with_channel(handle, Op::Use, |_| ()).is_some() {
            free(handle as *mut Channel);
        }
    }
}

/// Free the memory of a channel that `free` has ended.
pub(crate) unsafe fn cycle_drop_channel_shell(channel: usize) {
    let channel = channel as *mut Channel;
    // SAFETY: nobody has the channel any more, and `pith_channel_new` allocated it like this.
    unsafe {
        let layout = (*channel).layout();
        if quarantine::on() {
            let magic = std::ptr::addr_of_mut!((*channel).magic) as *mut u32;
            quarantine::bury_now(channel as *mut u8, layout.size(), magic, Kind::Channel);
        } else {
            std::alloc::dealloc(channel as *mut u8, layout);
        }
    }
}

/// The channel is no longer in the suspect buffer.
pub(crate) unsafe fn cycle_clear_channel_buffered(handle: i64) {
    let clear = |channel: &Channel| channel.cycle_flags.fetch_and(!BUFFERED, Ordering::Relaxed);
    // SAFETY: the magic word is looked at first.
    unsafe { with_channel(handle, Op::Use, clear) };
}

/// Send a value while nobody else uses the channel, as `enqueue` in `std.runtime.channel` does.
///
/// # Safety
/// `handle` must be a live channel with room for the value.
#[cfg(test)]
pub(crate) unsafe fn put_for_tests(handle: i64, value: i64) {
    // SAFETY: the caller's.
    let channel = unsafe { &*(handle as *const Channel) };
    let position = channel.sent.0.fetch_add(1, Ordering::Relaxed);
    let slot = &channel.slots()[(position & channel.mask) as usize];
    assert_eq!(slot.turn.load(Ordering::Relaxed), position, "the channel is full");
    slot.value.store(value, Ordering::Relaxed);
    slot.turn.store(position + 1, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// How many owners a channel has that isn't freed yet.
    fn owners(channel: i64) -> Option<i64> {
        // SAFETY: the magic word is looked at first.
        unsafe { cycle_channel_strong_count(channel) }
    }

    /// The Pith module has these numbers too, because it can't ask for them.
    #[test]
    fn std_has_the_same_offsets() {
        let source = include_str!("../../../std/runtime/channel.pith");
        let offsets = [
            ("MAGIC", offset_of!(Channel, magic)),
            ("CAPACITY", offset_of!(Channel, capacity)),
            ("MASK", offset_of!(Channel, mask)),
            ("LOCK", offset_of!(Channel, lock)),
            ("RECEIVERS", offset_of!(Channel, receivers)),
            ("SENDERS", offset_of!(Channel, senders)),
            ("SENT", offset_of!(Channel, sent)),
            ("RECEIVED", offset_of!(Channel, received)),
            ("SLOTS", size_of::<Channel>()),
            ("TURN", offset_of!(Slot, turn)),
            ("IN_SLOT", offset_of!(Slot, value)),
            ("SLOT", size_of::<Slot>()),
        ];
        for (name, offset) in offsets {
            assert!(source.contains(&format!("\n{name} := {offset}\n")), "{name} is {offset}");
        }
        assert!(source.contains(&format!("\nCHANNEL := {MAGIC:#x}\n")));
    }

    #[test]
    fn a_channel_has_a_slot_for_each_value() {
        let size = |capacity| {
            let channel = pith_channel_new(capacity, 0);
            // SAFETY: the channel is new, and this is its only owner.
            unsafe {
                let size = (*(channel as *const Channel)).layout().size();
                pith_channel_release(channel);
                size
            }
        };
        assert_eq!([0, 1, 2, 200, 256].map(size), [208, 224, 224, 4288, 4288]);
        assert_eq!(size(-5), size(0));
        assert_eq!(size(i64::MAX), size(MAX_CAPACITY));
    }

    #[test]
    fn the_last_owner_releases_what_is_in_the_channel() {
        let outer = pith_channel_new(3, ListTypeTag::Channel as i64);
        let inner = [0; 3].map(|_| pith_channel_new(1, 0));
        // SAFETY: each release is of a count that is there, and `inner` keeps one of each.
        unsafe {
            for channel in inner {
                pith_channel_retain(channel);
                put_for_tests(outer, channel);
            }
            pith_channel_retain(outer);
            pith_channel_release(outer);
            assert_eq!(inner.map(owners), [Some(2); 3]);
            pith_channel_release(outer);
            assert_eq!(inner.map(owners), [Some(1); 3]);
            for channel in inner {
                pith_channel_release(channel);
            }
        }
    }

    #[test]
    fn what_is_no_channel_is_ignored() {
        #[repr(align(64))]
        struct Other([i64; 8]);
        let other = Other([0; 8]);
        for handle in [0, 12345, other.0.as_ptr() as i64] {
            // SAFETY: neither is a channel, and the last one can be read.
            unsafe {
                pith_channel_retain(handle);
                pith_channel_release(handle);
                pith_channel_not_found(handle);
                assert_eq!(cycle_channel_strong_count(handle), None);
            }
        }
        assert_eq!(other.0, [0; 8]);
    }
}
