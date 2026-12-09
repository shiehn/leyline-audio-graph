//! The synchronisation primitives the crate uses.
//!
//! - Normal builds use `std`.
//! - Unit tests built with `RUSTFLAGS="--cfg loom"` use `loom`, so the model
//!   checker sees every atomic operation and every access to an
//!   `UnsafeCell`.
//! - Integration tests, and the library they link, always use `std`. Under
//!   `--cfg loom`, run only `cargo test --lib`.
//!
//! All code reaches cells through `with` and `with_mut`, which is the API
//! shape `loom` requires. In normal builds both compile to a plain pointer
//! access.

#![allow(
    unused_imports,
    reason = "the two configurations re-export the same set of names; not every module uses every name in every configuration"
)]

#[cfg(not(all(test, loom)))]
pub(crate) use std::sync::Arc;
#[cfg(not(all(test, loom)))]
pub(crate) use std::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

#[cfg(all(test, loom))]
pub(crate) use loom::cell::UnsafeCell;
#[cfg(all(test, loom))]
pub(crate) use loom::sync::Arc;
#[cfg(all(test, loom))]
pub(crate) use loom::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

/// A `std` cell with the closure-based access API of `loom::cell::UnsafeCell`.
///
/// The closures receive a raw pointer. Dereferencing it is the caller's
/// `unsafe`, and every call site states why that access is exclusive, or
/// shared only with readers.
#[cfg(not(all(test, loom)))]
#[derive(Debug, Default)]
#[repr(transparent)]
pub(crate) struct UnsafeCell<T>(core::cell::UnsafeCell<T>);

#[cfg(not(all(test, loom)))]
impl<T> UnsafeCell<T> {
    /// Wraps `value`.
    #[inline(always)]
    pub(crate) const fn new(value: T) -> Self {
        Self(core::cell::UnsafeCell::new(value))
    }

    /// Calls `f` with a pointer for shared (read) access.
    #[inline(always)]
    pub(crate) fn with<R>(&self, f: impl FnOnce(*const T) -> R) -> R {
        f(self.0.get())
    }

    /// Calls `f` with a pointer for exclusive (write) access.
    #[inline(always)]
    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        f(self.0.get())
    }
}
