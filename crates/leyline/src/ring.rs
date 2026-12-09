//! A bounded single-producer, single-consumer ring [Lamport 1983].
//!
//! **Indices.** Both indices increase without bound, wrapping at
//! `usize::MAX`. The buffer length is a power of two, so it divides
//! `usize::MAX + 1`, and `index & mask` stays correct across the wrap. The
//! logical capacity may be smaller than the buffer.
//!
//! **Protocol**
//! - The producer writes a slot, then publishes it with a `Release` store of
//!   `tail`.
//! - The consumer loads `tail` with `Acquire`, reads the slot, then hands it
//!   back with a `Release` store of `head`.
//! - The producer loads `head` with `Acquire` before it reuses a slot.
//!
//! Each slot is therefore accessed by one side at a time, and every hand-over
//! is a release/acquire pair.

use core::mem::MaybeUninit;

use crate::sync::{Arc, AtomicUsize, Ordering, UnsafeCell};

/// Mutant: publish `tail` before writing the slot.
const MUTANT_PUBLISH_FIRST: bool = cfg!(leyline_mutant = "ring_publish_before_write");

/// The ordering with which the consumer observes `tail`.
const CONSUME: Ordering = if cfg!(leyline_mutant = "ring_consume_relaxed") {
    Ordering::Relaxed
} else {
    Ordering::Acquire
};

struct Inner<T> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    mask: usize,
    cap: usize,
    /// The next index the consumer reads. Only the consumer stores it.
    head: AtomicUsize,
    /// The next index the producer writes. Only the producer stores it.
    tail: AtomicUsize,
}

// SAFETY: `Inner` is shared between exactly one `Producer` and one
// `Consumer`, each holding an `Arc`.
// - A slot is written only by the producer, and only while it lies in
//   `[tail, head + cap)`, the part the consumer does not own.
// - A slot is read only by the consumer, and only while it lies in
//   `[head, tail)`.
// - Ownership of a slot changes hands only through the release/acquire pairs
//   on `tail` and `head` described in the module documentation.
// - Values of `T` are moved from the producer's thread to the consumer's, so
//   `T: Send` is required. No `&T` is ever shared across threads, so
//   `T: Sync` is not.
unsafe impl<T: Send> Sync for Inner<T> {}

impl<T> Drop for Inner<T> {
    fn drop(&mut self) {
        // The last `Arc` is being dropped. The decrement that brought the
        // count to zero synchronises with every earlier `Arc` drop, so both
        // sides' writes are visible, and `Relaxed` loads suffice.
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Relaxed);
        let mut i = head;
        while i != tail {
            let slot = &self.slots[i & self.mask];
            // UnsafeCell access: `&mut self` means no other access exists.
            // SAFETY: slots in `[head, tail)` were initialised by `push` and
            // not yet moved out by `pop`, so each is dropped exactly once.
            slot.with_mut(|p| unsafe { (*p).assume_init_drop() });
            i = i.wrapping_add(1);
        }
    }
}

/// The writing end of a ring.
pub(crate) struct Producer<T> {
    inner: Arc<Inner<T>>,
}

/// The reading end of a ring.
pub(crate) struct Consumer<T> {
    inner: Arc<Inner<T>>,
}

/// Creates a ring that holds at most `capacity` items (at least one).
pub(crate) fn channel<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    let cap = capacity.max(1);
    let len = cap.next_power_of_two();
    let slots: Box<[UnsafeCell<MaybeUninit<T>>]> = (0..len)
        .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
        .collect();
    let inner = Arc::new(Inner {
        slots,
        mask: len - 1,
        cap,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (
        Producer {
            inner: inner.clone(),
        },
        Consumer { inner },
    )
}

impl<T> Producer<T> {
    /// Appends `value`, or hands it back if the ring is full.
    ///
    /// This never blocks and never allocates.
    pub(crate) fn push(&mut self, value: T) -> Result<(), T> {
        let inner = &*self.inner;
        // Only this producer stores `tail`, so its own last store is current.
        let tail = inner.tail.load(Ordering::Relaxed);
        // Acquire: pairs with the consumer's Release store of `head`, so the
        // consumer's read of a slot happens-before our reuse of it.
        let head = inner.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= inner.cap {
            return Err(value);
        }
        let slot = &inner.slots[tail & inner.mask];
        if MUTANT_PUBLISH_FIRST {
            inner.tail.store(tail.wrapping_add(1), Ordering::Release);
        }
        // UnsafeCell access: slot `tail` lies outside `[head, tail)`, so the
        // consumer does not touch it until we publish `tail + 1` below.
        slot.with_mut(|p| {
            // SAFETY: `p` points to a valid `MaybeUninit<T>` that only this
            // producer may access at this point (see above). Writing does
            // not drop any previous value; that value, if any, was moved out
            // by `pop`.
            unsafe { (*p).write(value) };
        });
        if !MUTANT_PUBLISH_FIRST {
            // Release: makes the slot write visible to a consumer that loads
            // this `tail` with Acquire.
            inner.tail.store(tail.wrapping_add(1), Ordering::Release);
        }
        Ok(())
    }

    /// The places free for pushing.
    ///
    /// Only the consumer frees places, so the room can only grow until this
    /// producer pushes again: pushes up to the room returned all succeed.
    pub(crate) fn room(&self) -> usize {
        let inner = &*self.inner;
        // Only this producer stores `tail`.
        let tail = inner.tail.load(Ordering::Relaxed);
        // Acquire: as in `push`, the consumer's reads of the freed places
        // happen-before any later reuse of them.
        let head = inner.head.load(Ordering::Acquire);
        inner.cap.saturating_sub(tail.wrapping_sub(head))
    }
}

impl<T> Consumer<T> {
    /// Removes the oldest item, if any. This never blocks.
    pub(crate) fn pop(&mut self) -> Option<T> {
        let inner = &*self.inner;
        // Only this consumer stores `head`.
        let head = inner.head.load(Ordering::Relaxed);
        // Acquire: pairs with the producer's Release store of `tail`.
        let tail = inner.tail.load(CONSUME);
        if head == tail {
            return None;
        }
        let slot = &inner.slots[head & inner.mask];
        // UnsafeCell access: slot `head` lies in `[head, tail)`. The producer
        // initialised it before publishing `tail`, and it will not write it
        // again until we publish `head + 1` below.
        // SAFETY: the slot is initialised (see above), and we move the value
        // out exactly once; advancing `head` makes the slot logically
        // uninitialised again.
        let value = slot.with(|p| unsafe { (*p).assume_init_read() });
        // Release: our read happens-before the producer's reuse of the slot.
        inner.head.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Returns the oldest item without removing it.
    #[cfg(test)]
    pub(crate) fn peek(&mut self) -> Option<&T> {
        let inner = &*self.inner;
        let head = inner.head.load(Ordering::Relaxed);
        let tail = inner.tail.load(CONSUME);
        if head == tail {
            return None;
        }
        let slot = &inner.slots[head & inner.mask];
        // UnsafeCell access: as in `pop`. The slot stays in `[head, tail)`
        // for as long as `&mut self` is borrowed, because only `pop` (which
        // needs `&mut self`) advances `head`, so the producer cannot
        // overwrite it while the returned reference lives.
        // SAFETY: the slot is initialised and is not written while the shared
        // reference exists (see above).
        let value: &T = slot.with(|p| unsafe { (*p).assume_init_ref() });
        Some(value)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

    #[test]
    fn fifo_and_capacity() {
        let (mut p, mut c) = channel::<u32>(3);
        assert_eq!(c.pop(), None);
        assert!(p.push(1).is_ok());
        assert!(p.push(2).is_ok());
        assert!(p.push(3).is_ok());
        assert_eq!(p.push(4), Err(4), "logical capacity is 3, not 4");
        assert_eq!(c.peek(), Some(&1));
        assert_eq!(c.pop(), Some(1));
        assert!(p.push(4).is_ok());
        assert_eq!(c.pop(), Some(2));
        assert_eq!(c.pop(), Some(3));
        assert_eq!(c.pop(), Some(4));
        assert_eq!(c.pop(), None);
    }

    #[test]
    fn room_counts_the_free_places() {
        let (mut p, mut c) = channel::<u32>(3);
        assert_eq!(p.room(), 3);
        assert!(p.push(1).is_ok());
        assert!(p.push(2).is_ok());
        assert_eq!(p.room(), 1);
        assert_eq!(c.pop(), Some(1));
        assert_eq!(p.room(), 2, "a pop frees a place");
        assert!(p.push(3).is_ok());
        assert!(p.push(4).is_ok());
        assert_eq!(p.room(), 0);
    }

    #[test]
    fn wraps_many_times() {
        let (mut p, mut c) = channel::<usize>(4);
        for i in 0..1_000 {
            assert!(p.push(i).is_ok());
            if i % 3 == 0 {
                assert!(p.push(i + 1_000_000).is_ok());
                assert_eq!(c.pop(), Some(i));
                assert_eq!(c.pop(), Some(i + 1_000_000));
            } else {
                assert_eq!(c.pop(), Some(i));
            }
        }
    }

    struct Counted(StdArc<StdAtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, StdOrdering::SeqCst);
        }
    }

    #[test]
    fn drops_what_remains() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        {
            let (mut p, mut c) = channel::<Counted>(8);
            for _ in 0..5 {
                assert!(p.push(Counted(drops.clone())).is_ok());
            }
            drop(c.pop());
            assert_eq!(drops.load(StdOrdering::SeqCst), 1);
        }
        assert_eq!(drops.load(StdOrdering::SeqCst), 5);
    }

    #[test]
    fn two_threads_keep_order() {
        let n: usize = if cfg!(miri) { 200 } else { 100_000 };
        let (mut p, mut c) = channel::<usize>(16);
        let t = std::thread::spawn(move || {
            let mut i = 0;
            while i < n {
                match p.push(i) {
                    Ok(()) => i += 1,
                    Err(_) => std::thread::yield_now(),
                }
            }
        });
        let mut expect = 0;
        while expect < n {
            match c.pop() {
                Some(v) => {
                    assert_eq!(v, expect);
                    expect += 1;
                }
                None => std::thread::yield_now(),
            }
        }
        t.join().expect("producer panicked");
    }
}
