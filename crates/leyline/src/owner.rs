//! The ownership word: who may touch the audio-private runner state.
//!
//! **The three values**
//! - `IDLE`: nobody touches the runner.
//! - `RUNNING`: a callback is running.
//! - `CONTROL`: control has taken ownership, for example after the device
//!   stopped.
//!
//! **Callback**
//! - It enters with `compare_exchange(IDLE, RUNNING, Acquire)` and leaves
//!   with `store(IDLE, Release)`.
//! - A callback that finds `CONTROL` touches nothing. Its caller writes
//!   silence.
//!
//! **Control**
//! - It takes with `compare_exchange(IDLE, CONTROL, Acquire)`. This
//!   synchronises with the last callback's Release, so every write that
//!   callback made is visible.
//! - It hands back with `store(IDLE, Release)`.
//!
//! Neither side ever waits. A take that finds `RUNNING` fails at once.

use crate::error::TakeError;
use crate::sync::{AtomicU8, Ordering};

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const CONTROL: u8 = 2;

const TAKE: Ordering = if cfg!(leyline_mutant = "owner_take_relaxed") {
    Ordering::Relaxed
} else {
    Ordering::Acquire
};

/// Mutant: the callback leaves before its work instead of after it.
const MUTANT_RELEASE_EARLY: bool = cfg!(leyline_mutant = "owner_release_early");
/// Mutant: the callback does not check the word at all.
const MUTANT_SKIP_CHECK: bool = cfg!(leyline_mutant = "owner_skip_check");

/// The ownership word.
pub(crate) struct Owner {
    word: AtomicU8,
}

/// Stores `IDLE` when dropped, including during unwinding, so a panicking
/// callback cannot leave the word stuck at `RUNNING`.
struct Leave<'a> {
    word: &'a AtomicU8,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        // Release: everything the callback wrote happens-before a later
        // successful Acquire `try_take` or callback entry.
        self.word.store(IDLE, Ordering::Release);
    }
}

impl Owner {
    /// Creates an idle word.
    pub(crate) fn new() -> Self {
        Owner {
            word: AtomicU8::new(IDLE),
        }
    }

    /// Runs `f` as the callback, if control does not own the runner.
    ///
    /// Returns `None` without calling `f` when control owns it.
    pub(crate) fn run_callback<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let entered = MUTANT_SKIP_CHECK
            || self
                .word
                .compare_exchange(IDLE, RUNNING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok();
        if !entered {
            return None;
        }
        let leave = Leave { word: &self.word };
        if MUTANT_RELEASE_EARLY {
            drop(leave);
            return Some(f());
        }
        let result = f();
        drop(leave);
        Some(result)
    }

    /// Takes ownership for control, without waiting.
    ///
    /// Succeeds if control already owns it. Fails only while a callback is
    /// running.
    pub(crate) fn try_take(&self) -> Result<(), TakeError> {
        match self
            .word
            .compare_exchange(IDLE, CONTROL, TAKE, Ordering::Relaxed)
        {
            Ok(_) | Err(CONTROL) => Ok(()),
            Err(_) => Err(TakeError::CallbackRunning),
        }
    }

    /// Hands ownership back to the callback. Call only while control owns it.
    pub(crate) fn release_control(&self) {
        // Release: control's writes to the runner happen-before the next
        // callback's Acquire entry.
        self.word.store(IDLE, Ordering::Release);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn callback_runs_when_idle() {
        let o = Owner::new();
        assert_eq!(o.run_callback(|| 5), Some(5));
        assert_eq!(o.run_callback(|| 6), Some(6));
    }

    #[test]
    fn control_excludes_callback() {
        let o = Owner::new();
        assert_eq!(o.try_take(), Ok(()));
        assert_eq!(o.try_take(), Ok(()), "taking twice is harmless");
        assert_eq!(o.run_callback(|| 5), None);
        o.release_control();
        assert_eq!(o.run_callback(|| 1), Some(1));
    }

    #[test]
    fn take_fails_while_running() {
        let o = Owner::new();
        let inner = o.run_callback(|| o.try_take());
        assert_eq!(inner, Some(Err(TakeError::CallbackRunning)));
        assert_eq!(o.try_take(), Ok(()));
    }

    #[test]
    fn panic_in_callback_releases() {
        let o = Owner::new();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            o.run_callback(|| panic!("node panicked"))
        }));
        assert!(r.is_err());
        assert_eq!(o.try_take(), Ok(()));
    }
}
