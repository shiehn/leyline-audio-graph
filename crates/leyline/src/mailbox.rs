//! The lock-free mailbox through which control hands plans to audio.
//!
//! It is one `AtomicPtr`, holding either null or a pointer from
//! `Box::into_raw`. Ownership moves only through `swap`.
//!
//! **Publish** swaps in the new pointer with `AcqRel`.
//! - Release makes the plan's contents visible to the taker.
//! - Acquire covers a displaced plan published from another thread.
//! - A non-null result is a plan that was never taken. It now belongs to the
//!   publisher, which frees it on the control thread.
//!
//! **Take** swaps in null with `Acquire`, which pairs with publish's Release.

use core::marker::PhantomData;
use core::ptr;

use crate::sync::{AtomicPtr, Ordering};

const PUBLISH: Ordering = if cfg!(leyline_mutant = "mailbox_publish_relaxed") {
    Ordering::Relaxed
} else {
    Ordering::AcqRel
};

const TAKE: Ordering = if cfg!(leyline_mutant = "mailbox_take_relaxed") {
    Ordering::Relaxed
} else {
    Ordering::Acquire
};

/// Mutant: take ownership with a separate load and store. This lets the
/// taker read the plan before it owns it, as in "audio dereferencing before
/// the swap".
const MUTANT_TAKE_NOT_ATOMIC: bool = cfg!(leyline_mutant = "mailbox_take_not_atomic");

/// Mutant: the compiler sets this when the plan it builds carries an event
/// ring attach request, and the next publish hands that plan over with a
/// Relaxed swap, so the ring and the slots written with it reach the runner
/// without a release/acquire edge.
#[cfg(leyline_mutant = "event_ring_attach_relaxed")]
pub(crate) static ATTACH_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The ordering of the next publish.
fn publish_order() -> Ordering {
    #[cfg(leyline_mutant = "event_ring_attach_relaxed")]
    if ATTACH_PENDING.swap(false, std::sync::atomic::Ordering::Relaxed) {
        return Ordering::Relaxed;
    }
    PUBLISH
}

/// A one-place mailbox that owns its contents.
pub(crate) struct Mailbox<T> {
    ptr: AtomicPtr<T>,
    _owns: PhantomData<Box<T>>,
}

// SAFETY: the mailbox never hands out `&T`. It only moves `Box<T>` from one
// thread to another, which needs `T: Send` and not `T: Sync`. Every pointer
// it holds is owned by exactly one party: the mailbox itself, or whoever
// removed it with an atomic `swap`.
unsafe impl<T: Send> Sync for Mailbox<T> {}

impl<T> Mailbox<T> {
    /// Creates an empty mailbox.
    pub(crate) fn new() -> Self {
        Mailbox {
            ptr: AtomicPtr::new(ptr::null_mut()),
            _owns: PhantomData,
        }
    }

    /// Puts `value` in the mailbox, and returns the item it replaced, if that
    /// item was never taken.
    pub(crate) fn publish(&self, value: Box<T>) -> Option<Box<T>> {
        let new = Box::into_raw(value);
        let old = self.ptr.swap(new, publish_order());
        if old.is_null() {
            None
        } else {
            // SAFETY: every non-null pointer stored here came from
            // `Box::into_raw` above. The atomic swap removed it from the
            // mailbox, and no `take` can return it any more, so this thread
            // is its only owner.
            Some(unsafe { Box::from_raw(old) })
        }
    }

    /// Takes the item, if there is one.
    pub(crate) fn take(&self) -> Option<Box<T>> {
        let old = if MUTANT_TAKE_NOT_ATOMIC {
            let p = self.ptr.load(TAKE);
            if !p.is_null() {
                self.ptr.store(ptr::null_mut(), Ordering::Release);
            }
            p
        } else {
            self.ptr.swap(ptr::null_mut(), TAKE)
        };
        if old.is_null() {
            None
        } else {
            // SAFETY: as in `publish`. The pointer came from `Box::into_raw`,
            // and the swap removed it atomically, so this thread owns it.
            // (The mutant breaks this on purpose, and loom must catch it.)
            Some(unsafe { Box::from_raw(old) })
        }
    }
}

impl<T> Drop for Mailbox<T> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

    struct Counted(u64, StdArc<StdAtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.1.fetch_add(1, StdOrdering::SeqCst);
        }
    }

    #[test]
    fn newer_replaces_untaken() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let m = Mailbox::new();
        assert!(m.take().is_none());
        assert!(m.publish(Box::new(Counted(1, drops.clone()))).is_none());
        let displaced = m.publish(Box::new(Counted(2, drops.clone())));
        assert_eq!(displaced.as_ref().map(|c| c.0), Some(1));
        drop(displaced);
        assert_eq!(drops.load(StdOrdering::SeqCst), 1);
        assert_eq!(m.take().map(|c| c.0), Some(2));
        assert!(m.take().is_none());
        assert_eq!(drops.load(StdOrdering::SeqCst), 2);
    }

    #[test]
    fn drop_frees_pending() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        {
            let m = Mailbox::new();
            assert!(m.publish(Box::new(Counted(7, drops.clone()))).is_none());
        }
        assert_eq!(drops.load(StdOrdering::SeqCst), 1);
    }

    #[test]
    fn two_threads_each_item_owned_once() {
        let n: u64 = if cfg!(miri) { 100 } else { 50_000 };
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let m = StdArc::new(Mailbox::<Counted>::new());
        let taker = {
            let m = m.clone();
            std::thread::spawn(move || {
                let mut last = 0;
                let mut taken = 0usize;
                while last < n {
                    if let Some(item) = m.take() {
                        assert!(item.0 > last, "items arrive in publish order");
                        last = item.0;
                        taken += 1;
                    } else {
                        std::thread::yield_now();
                    }
                }
                taken
            })
        };
        let mut displaced = 0usize;
        for i in 1..=n {
            if m.publish(Box::new(Counted(i, drops.clone()))).is_some() {
                displaced += 1;
            }
        }
        let taken = taker.join().expect("taker panicked");
        assert_eq!(taken + displaced, n as usize);
        assert_eq!(drops.load(StdOrdering::SeqCst), n as usize);
    }
}
