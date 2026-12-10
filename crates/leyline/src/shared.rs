//! The tables both halves share, the reports audio sends back to control, and
//! the statistics.
//!
//! # What lives here
//!
//! [`Core`] is everything shared between [`Control`](crate::Control) and
//! [`Audio`](crate::Audio) except the runner itself:
//! - the configuration, the fade table, the ownership word and the mailbox;
//! - the statistics, the send credits and the seek credits;
//! - the [`Tables`] of state, edge and delay-line slots;
//! - the [`EventSlots`] of event connections, with their delay rings;
//! - the [`GroupSlots`] of groups (version 0.3).
//!
//! Each state slot has two cells: the state with its parameter records, and
//! a small audio record holding the *released* flag and, since version 0.3,
//! the *asleep* flag with the frame it fell asleep. They are separate cells
//! because control may drop a released ghost's state while audio still owns
//! the record.
//!
//! The edge slot, with its read model and segment planner, lives in the
//! child module `edge`.
//!
//! # The access protocol
//!
//! The *runner role* is held by the callback that entered through the
//! ownership word, or by control while it holds `Stopped`. Every access to a
//! cell is justified by one of these rules. They apply to event-edge slots
//! and group slots exactly as to edge slots.
//!
//! - **R1. The runner, by plan.** The runner may access a slot's cells while
//!   a plan it holds (running or scheduled) refers to the slot. It may access
//!   a state cell only while that slot's released flag is clear. Once it sets
//!   the flag, it never touches the state cell again: neither the state nor
//!   the parameters.
//! - **R2. Control, unreferenced.** Control may access a slot's cells when its
//!   book counts no plan in flight that refers to the slot. The last such plan
//!   reached control in one of two ways:
//!   - through the return ring: audio's last access happens-before its
//!     Release push, which happens-before control's Acquire pop;
//!   - displaced in the mailbox: the AcqRel swap gave it back, and audio never
//!     saw it.
//!
//!   Either way, every runner access happens-before control's access.
//! - **R3. Control, released ghost.** After popping `GhostDone` for a slot,
//!   control may access that slot's state cell, and only that cell. Audio set
//!   the released flag before its Release push and never touches the state
//!   cell afterwards.
//! - **R4. Hand-over.** Control's writes to fresh slots under R2 reach the
//!   runner through the mailbox: control publishes with Release and the runner
//!   takes with Acquire. A slot is only ever given to the runner inside a plan.
//!
//! **New uses in version 0.3**, all within the rules above:
//! - the runner touches the lines of a plan it has taken but not adopted
//!   (growth under `TapCrossing::AtAdoption`, prefill), under R1 because it
//!   holds that plan;
//! - an asleep ghost, or a ghost absorbed into a group that suspends, is
//!   released under R1 → R3 exactly like a ghost whose fade ended;
//! - control zeroes a group slot's counters when it initialises the slot
//!   under R2. The counters are Relaxed atomics; R4 publishes the zeroing.
//!
//! **New use in version 0.4.** At the adoption of a plan with inheriting
//! replacements, the runner calls `Node::adopt_from` on the new state and
//! the older one, both under R1: the plan it replaces runs the older
//! instance. It then releases the older instance under R1 → R3 exactly like
//! a ghost: the released flag, then `GhostDone`. The state is dropped on
//! control.
//!
//! **Event rings** move only by ownership: into a fresh slot under R2, into a
//! continuing slot inside an attach request of a plan, and back to control
//! through the return ring. The audio thread never allocates or frees one.
//!
//! No `&mut` produced by an access outlives the closure it was produced in.
//! The closures never re-enter the same cell.

mod edge;

pub(crate) use self::edge::{
    Cross, EdgeSlot, FillArm, Queued, Read, RunCtx, Segment, Segments, Turn, UNSET,
};

use crate::config::{Config, Env};
use crate::control::DeliveryStats;
use crate::delay::Line;
use crate::event::PushTally;
use crate::fade::FadeTable;
use crate::ids::PlanId;
use crate::mailbox::Mailbox;
use crate::node::Node;
use crate::owner::Owner;
use crate::params::Credits;
use crate::plan::{EventRingReq, FreshEdge, Handed, RingKind};
use crate::ring::{self, Consumer, Producer};
use crate::sync::{AtomicU64, Ordering, UnsafeCell};

/// Mutant: a reused group slot keeps the counters of its previous group.
const MUTANT_GROUP_COUNTERS_NOT_ZEROED: bool = cfg!(leyline_mutant = "group_counters_not_zeroed");

/// Whether request generation `generation` is newer than `applied`.
///
/// It uses serial-number arithmetic, so it stays correct when the counters
/// wrap.
#[inline]
pub(crate) fn newer(generation: u32, applied: u32) -> bool {
    (generation.wrapping_sub(applied) as i32) > 0
}

// ===== state slots =====

/// One state slot's data: the node's state and its parameter records.
pub(crate) struct SlotData<S> {
    state: Option<S>,
    /// Each parameter's target, `max_params_per_node` long, allocated at
    /// creation and never replaced.
    params: Box<[f64]>,
    /// Each parameter's last ramp length, as long as `params`.
    ramps: Box<[u32]>,
    /// The engine frame of each parameter's last change, as long as `params`.
    since: Box<[u64]>,
    /// How many of `params` the node has.
    count: u16,
}

/// Every part of one slot's data, borrowed at once.
pub(crate) struct SlotParts<'a, S> {
    pub(crate) state: Option<&'a mut S>,
    pub(crate) params: &'a mut [f64],
    pub(crate) ramps: &'a mut [u32],
    pub(crate) since: &'a mut [u64],
}

impl<S> SlotData<S> {
    /// The state, if any, and the node's parameter targets.
    #[inline]
    pub(crate) fn split(&mut self) -> (Option<&mut S>, &mut [f64]) {
        let p = self.parts();
        (p.state, p.params)
    }

    /// The state, if any, and every parameter record of the node.
    #[inline]
    pub(crate) fn parts(&mut self) -> SlotParts<'_, S> {
        let n = usize::from(self.count)
            .min(self.params.len())
            .min(self.ramps.len())
            .min(self.since.len());
        SlotParts {
            state: self.state.as_mut(),
            params: &mut self.params[..n],
            ramps: &mut self.ramps[..n],
            since: &mut self.since[..n],
        }
    }
}

/// The runner's record of one state slot.
#[derive(Copy, Clone, Debug, Default)]
struct SlotAudio {
    /// The ghost in this slot is finished. The runner will not touch the state
    /// cell again.
    released: bool,
    /// The instance in this slot is a member of a suspended group and has not
    /// resumed yet.
    asleep: bool,
    /// The engine frame at which it fell asleep, while `asleep` is set.
    asleep_since: u64,
}

// ===== group slots =====

/// The runtime state of one group, which survives plan changes while the
/// group keeps its identity.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GroupSlot {
    /// The gate's last decision was to suspend the group, and no plan has
    /// woken it since.
    pub(crate) suspended: bool,
    /// The decision frame at which the group was suspended, while
    /// `suspended` is set.
    pub(crate) since: u64,
    /// The next decision is skipped: a plan changed the member set, so the
    /// group runs from that plan's adoption frame until the decision point
    /// after it.
    pub(crate) forced: bool,
}

/// The group slots, sized at creation.
pub(crate) struct GroupSlots {
    slots: Box<[UnsafeCell<GroupSlot>]>,
}

// SAFETY: the cells hold plain data and are accessed only under rules R1 and
// R2 of the module documentation, which make every access exclusive and every
// hand-over between threads a release/acquire edge.
unsafe impl Sync for GroupSlots {}

impl GroupSlots {
    /// `count` unused slots. This runs on the control thread, at creation.
    pub(crate) fn new(count: usize) -> Self {
        GroupSlots {
            slots: (0..count)
                .map(|_| UnsafeCell::new(GroupSlot::default()))
                .collect(),
        }
    }

    /// The number of slots.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Calls `f` with group slot `slot`.
    ///
    /// # Safety
    ///
    /// R1 or R2. `f` must not access the same slot.
    #[inline]
    pub(crate) unsafe fn with_group<R>(&self, slot: u32, f: impl FnOnce(&mut GroupSlot) -> R) -> R {
        self.slots[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive by the caller's rule. The runner
            // touches a group slot only while a plan it holds refers to it
            // (R1); control only while no plan in flight does (R2).
            // SAFETY: `p` is valid, and the access is exclusive for the
            // closure's duration.
            let g = unsafe { &mut *p };
            f(g)
        })
    }

    /// Initialises a fresh group slot: running, not forced.
    ///
    /// # Safety
    ///
    /// R2.
    pub(crate) unsafe fn init(&self, slot: u32) {
        // SAFETY: R2, forwarded from the caller. The closure touches only
        // this slot.
        unsafe { self.with_group(slot, |g| *g = GroupSlot::default()) };
    }
}

// ===== event-edge slots =====

/// One delayed event in a ring: its absolute delivery frame and the event.
#[derive(Copy, Clone, Debug)]
pub(crate) struct RingEntry<E> {
    pub(crate) frame: u64,
    pub(crate) event: E,
}

/// A FIFO of delayed events with a fixed room, allocated and freed by
/// control only.
///
/// Its room is counted in events, not frames, so it never resizes when its
/// connection's delay changes. Delivery frames never decrease from front to
/// back, because pushes are clamped to the last delivery frame.
#[derive(Debug)]
pub(crate) struct EventRing<E> {
    items: Box<[Option<RingEntry<E>>]>,
    head: usize,
    len: usize,
}

impl<E> EventRing<E> {
    /// An empty ring of `entries` entries, at least one. This allocates, so
    /// only control calls it.
    pub(crate) fn new(entries: usize) -> Self {
        EventRing {
            items: (0..entries.max(1)).map(|_| None).collect(),
            head: 0,
            len: 0,
        }
    }

    /// The room in entries.
    pub(crate) fn capacity(&self) -> usize {
        self.items.len()
    }

    /// Whether it holds no event.
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[allow(dead_code, reason = "used by event delivery")]
impl<E: Copy> EventRing<E> {
    /// The events it holds.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The entries still free.
    pub(crate) fn room(&self) -> usize {
        self.items.len() - self.len
    }

    /// Appends an event due at `frame`. Returns `false` if the ring is full.
    pub(crate) fn push(&mut self, frame: u64, event: E) -> bool {
        if self.len >= self.items.len() {
            return false;
        }
        let at = (self.head + self.len) % self.items.len();
        self.items[at] = Some(RingEntry { frame, event });
        self.len += 1;
        true
    }

    /// The oldest event, if any.
    pub(crate) fn front(&self) -> Option<RingEntry<E>> {
        if self.len == 0 {
            return None;
        }
        self.items[self.head]
    }

    /// Removes the oldest event, if any.
    pub(crate) fn pop(&mut self) -> Option<RingEntry<E>> {
        if self.len == 0 {
            return None;
        }
        let e = self.items[self.head].take();
        self.head = (self.head + 1) % self.items.len();
        self.len -= 1;
        e
    }

    /// Removes every event due before `frame`, from the front. Returns how
    /// many it removed. Events due at or after `frame` stay.
    pub(crate) fn drop_before(&mut self, frame: u64) -> usize {
        let mut n = 0;
        while let Some(front) = self.front() {
            if front.frame >= frame {
                break;
            }
            let _ = self.pop();
            n += 1;
        }
        n
    }

    /// Discards every event. Returns how many there were.
    pub(crate) fn clear(&mut self) -> usize {
        let n = self.len;
        self.items.fill(None);
        self.head = 0;
        self.len = 0;
        n
    }
}

/// The state of one event connection, which survives plan changes.
pub(crate) struct EventSlot<E> {
    /// The compensating delay in force.
    #[allow(dead_code, reason = "read by event delivery")]
    pub(crate) tap: u32,
    /// The last delivery frame of an item on this connection.
    #[allow(dead_code, reason = "read by event delivery")]
    pub(crate) last: u64,
    /// The last ring request generation applied.
    pub(crate) generation: u32,
    /// The delay ring, for a delayed or draining connection.
    pub(crate) ring: Option<EventRing<E>>,
}

impl<E> EventSlot<E> {
    /// An unused slot.
    fn empty() -> Self {
        Self::fresh(0, None)
    }

    /// A fresh slot with tap `tap` and `ring`. Its request generation and
    /// last delivery frame start at 0.
    pub(crate) fn fresh(tap: u32, ring: Option<EventRing<E>>) -> Self {
        EventSlot {
            tap,
            last: 0,
            generation: 0,
            ring,
        }
    }

    /// Applies ring request `req`, if it is newer than the last one applied.
    ///
    /// - An attach moves the request's ring into the slot.
    /// - A detach moves the slot's ring out, only if it is empty. A ring that
    ///   still holds events leaves the request unapplied, so a later plan
    ///   repeats it.
    ///
    /// Returns a ring for control, with the request's generation: the ring a
    /// detach took out, or one an attach displaced. It never frees.
    pub(crate) fn apply(&mut self, req: &mut EventRingReq<E>) -> Option<(u32, EventRing<E>)> {
        if !newer(req.generation, self.generation) {
            return None;
        }
        match req.kind {
            RingKind::Attach => {
                let ring = req.ring.take()?;
                self.generation = req.generation;
                let old = self.ring.replace(ring)?;
                Some((req.generation, old))
            }
            RingKind::Detach => {
                if self.ring.as_ref().is_some_and(|r| !r.is_empty()) {
                    return None;
                }
                self.generation = req.generation;
                let ring = self.ring.take()?;
                Some((req.generation, ring))
            }
        }
    }
}

/// The event-edge slots, sized at creation.
pub(crate) struct EventSlots<E> {
    slots: Box<[UnsafeCell<EventSlot<E>>]>,
}

// SAFETY: the cells are accessed only under rules R1 and R2 of the module
// documentation, which make every access exclusive and every hand-over
// between threads a release/acquire edge. Events and rings move between
// threads, which needs `E: Send`. No `&E` is used by two threads at once.
unsafe impl<E: Send> Sync for EventSlots<E> {}

impl<E> EventSlots<E> {
    /// `count` unused slots. This runs on the control thread, at creation.
    pub(crate) fn new(count: usize) -> Self {
        EventSlots {
            slots: (0..count)
                .map(|_| UnsafeCell::new(EventSlot::empty()))
                .collect(),
        }
    }

    /// Calls `f` with event-edge slot `slot`.
    ///
    /// # Safety
    ///
    /// R1 or R2. `f` must not access the same slot.
    #[inline]
    pub(crate) unsafe fn with_slot<R>(
        &self,
        slot: u32,
        f: impl FnOnce(&mut EventSlot<E>) -> R,
    ) -> R {
        self.slots[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive by the caller's rule. Control
            // writes a slot only while no plan in flight refers to it (R2).
            // SAFETY: `p` is valid, and the access is exclusive for the
            // closure's duration.
            let s = unsafe { &mut *p };
            f(s)
        })
    }

    /// Stores a fresh slot with tap `tap` and `ring`, if any. Returns the
    /// ring that was left there, for the caller to free and account.
    ///
    /// # Safety
    ///
    /// R2.
    pub(crate) unsafe fn init(
        &self,
        slot: u32,
        tap: u32,
        ring: Option<EventRing<E>>,
    ) -> Option<EventRing<E>> {
        let fresh = EventSlot::fresh(tap, ring);
        // SAFETY: R2, forwarded from the caller. The closure touches only
        // this slot.
        unsafe { self.with_slot(slot, |s| core::mem::replace(s, fresh).ring) }
    }

    /// Takes the ring out of slot `slot`, for the caller to free and account.
    ///
    /// # Safety
    ///
    /// R2.
    pub(crate) unsafe fn take_ring(&self, slot: u32) -> Option<EventRing<E>> {
        // SAFETY: R2, forwarded from the caller.
        unsafe { self.with_slot(slot, |s| s.ring.take()) }
    }
}

// ===== the tables =====

/// The state, edge and delay-line slots, sized at creation.
pub(crate) struct Tables<S> {
    states: Box<[UnsafeCell<SlotData<S>>]>,
    audio: Box<[UnsafeCell<SlotAudio>]>,
    edges: Box<[UnsafeCell<EdgeSlot>]>,
    lines: Box<[UnsafeCell<Line>]>,
}

// SAFETY: the cells are accessed only under rules R1 to R4 of the module
// documentation. Each access is exclusive, and every hand-over between
// threads is a release/acquire edge.
// - States move between threads: they are created on control and processed
//   on audio. That needs `S: Send`.
// - No `&S` is ever used by two threads at once, so `S: Sync` is not needed.
// - Edge slots and lines hold plain data and boxed `f32` slices.
unsafe impl<S: Send> Sync for Tables<S> {}

impl<S> Tables<S> {
    /// Allocates every slot from the caps in `cfg`. This runs on the control
    /// thread, at creation.
    pub(crate) fn new(cfg: &Config) -> Self {
        let params = usize::from(cfg.max_params_per_node);
        let slots = cfg.slot_capacity();
        Tables {
            states: (0..slots)
                .map(|_| {
                    UnsafeCell::new(SlotData {
                        state: None,
                        params: vec![0.0; params].into_boxed_slice(),
                        ramps: vec![0; params].into_boxed_slice(),
                        since: vec![0; params].into_boxed_slice(),
                        count: 0,
                    })
                })
                .collect(),
            audio: (0..slots)
                .map(|_| UnsafeCell::new(SlotAudio::default()))
                .collect(),
            edges: (0..cfg.edge_capacity())
                .map(|_| UnsafeCell::new(EdgeSlot::EMPTY))
                .collect(),
            lines: (0..cfg.line_capacity())
                .map(|_| UnsafeCell::new(Line::empty()))
                .collect(),
        }
    }

    // ----- the runner's accessors -----

    /// Calls `f` with slot `slot`'s state and parameters.
    ///
    /// # Safety
    ///
    /// R1 with the released flag clear, or R2, or R3. `f` must not access the
    /// same slot's state cell.
    #[inline]
    pub(crate) unsafe fn with_state<R>(
        &self,
        slot: u32,
        f: impl FnOnce(&mut SlotData<S>) -> R,
    ) -> R {
        self.states[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive by the caller's rule (R1, R2 or
            // R3). Nothing else holds a reference into this cell, and `f`
            // does not re-enter it.
            // SAFETY: `p` points to a live `SlotData` owned by `self`. The
            // access is exclusive for the closure's duration (see above).
            let data = unsafe { &mut *p };
            f(data)
        })
    }

    /// Whether the ghost in `slot` has been released.
    ///
    /// # Safety
    ///
    /// R1 or R2.
    #[inline]
    pub(crate) unsafe fn released(&self, slot: u32) -> bool {
        self.audio[slot as usize].with(|p| {
            // UnsafeCell access: the audio record is touched only by the
            // runner under R1, or by control under R2. Those never overlap.
            // SAFETY: `p` is valid, and nobody writes the record during this
            // read (see above).
            unsafe { (*p).released }
        })
    }

    /// Marks the ghost in `slot` released. From now on, the runner must not
    /// touch the slot's state cell.
    ///
    /// # Safety
    ///
    /// R1. The caller must push `GhostDone` only after this, and must make no
    /// further access to the state cell.
    #[inline]
    pub(crate) unsafe fn set_released(&self, slot: u32) {
        self.audio[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive under R1. Control does not touch
            // the record while a plan in flight refers to the slot.
            // SAFETY: `p` is valid, and the access is exclusive (see above).
            unsafe { (*p).released = true };
        });
    }

    /// Whether the instance in `slot` is asleep in a suspended group.
    ///
    /// # Safety
    ///
    /// R1 or R2.
    #[inline]
    pub(crate) unsafe fn asleep(&self, slot: u32) -> bool {
        self.audio[slot as usize].with(|p| {
            // UnsafeCell access: as for `released`, a read by the runner
            // under R1 or control under R2, with no writer in progress.
            // SAFETY: `p` is valid, and nobody writes during the read.
            unsafe { (*p).asleep }
        })
    }

    /// The frame at which the instance in `slot` fell asleep. Meaningful
    /// only while it is asleep.
    ///
    /// # Safety
    ///
    /// R1 or R2.
    #[inline]
    pub(crate) unsafe fn asleep_since(&self, slot: u32) -> u64 {
        self.audio[slot as usize].with(|p| {
            // UnsafeCell access: as for `asleep`.
            // SAFETY: `p` is valid, and nobody writes during the read.
            unsafe { (*p).asleep_since }
        })
    }

    /// Marks the instance in `slot` asleep from frame `since`.
    ///
    /// # Safety
    ///
    /// R1.
    #[inline]
    pub(crate) unsafe fn set_asleep(&self, slot: u32, since: u64) {
        self.audio[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive under R1, as for `set_released`.
            // SAFETY: `p` is valid, and the access is exclusive.
            unsafe {
                (*p).asleep = true;
                (*p).asleep_since = since;
            }
        });
    }

    /// Clears the asleep flag of `slot`, and returns the frame it fell
    /// asleep.
    ///
    /// # Safety
    ///
    /// R1.
    #[inline]
    pub(crate) unsafe fn clear_asleep(&self, slot: u32) -> u64 {
        self.audio[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive under R1, as for `set_released`.
            // SAFETY: `p` is valid, and the access is exclusive.
            unsafe {
                (*p).asleep = false;
                (*p).asleep_since
            }
        })
    }

    /// Calls `f` with edge slot `slot`.
    ///
    /// # Safety
    ///
    /// R1 or R2. `f` must not access the same edge slot.
    #[inline]
    pub(crate) unsafe fn with_edge<R>(&self, slot: u32, f: impl FnOnce(&mut EdgeSlot) -> R) -> R {
        self.edges[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive by the caller's rule. Control
            // writes an edge slot only while it is unreferenced (R2).
            // SAFETY: `p` is valid, and the access is exclusive for the
            // closure's duration.
            let edge = unsafe { &mut *p };
            f(edge)
        })
    }

    /// Whether edge `slot` has finished fading out.
    ///
    /// # Safety
    ///
    /// R1 or R2.
    #[inline]
    pub(crate) unsafe fn edge_gone(&self, slot: u32) -> bool {
        self.edges[slot as usize].with(|p| {
            // UnsafeCell access: a read under R1 or R2, with no writer in
            // progress.
            // SAFETY: `p` is valid, and nobody writes during the read.
            unsafe { (*p).is_gone() }
        })
    }

    /// Whether edge `slot` is fading out (or waits to, under
    /// `FadePlacement::AtSource`), without having finished.
    ///
    /// # Safety
    ///
    /// R1 or R2.
    #[inline]
    pub(crate) unsafe fn edge_fading_out(&self, slot: u32) -> bool {
        self.edges[slot as usize].with(|p| {
            // UnsafeCell access: a read under R1 or R2, with no writer in
            // progress.
            // SAFETY: `p` is valid, and nobody writes during the read.
            unsafe { (*p).is_fading_out() }
        })
    }

    /// Calls `f` with line slot `slot`, for writing or growing.
    ///
    /// # Safety
    ///
    /// R1 or R2. `f` must not access the same line slot.
    #[inline]
    pub(crate) unsafe fn with_line<R>(&self, slot: u32, f: impl FnOnce(&mut Line) -> R) -> R {
        self.lines[slot as usize].with_mut(|p| {
            // UnsafeCell access: exclusive by the caller's rule.
            // SAFETY: `p` is valid, and the access is exclusive for the
            // closure's duration.
            let line = unsafe { &mut *p };
            f(line)
        })
    }

    /// Calls `f` with line slot `slot`, for reading.
    ///
    /// # Safety
    ///
    /// R1 or R2, and no mutable access to the same line slot is in progress.
    #[inline]
    pub(crate) unsafe fn with_line_ref<R>(&self, slot: u32, f: impl FnOnce(&Line) -> R) -> R {
        self.lines[slot as usize].with(|p| {
            // UnsafeCell access: a shared read by the runner (R1), while no
            // `with_line` on this slot is in progress.
            // SAFETY: `p` is valid, and no writer exists during the closure.
            let line = unsafe { &*p };
            f(line)
        })
    }

    /// The ring length of line slot `slot`.
    ///
    /// # Safety
    ///
    /// As [`with_line_ref`](Self::with_line_ref).
    #[inline]
    pub(crate) unsafe fn line_len(&self, slot: u32) -> usize {
        // SAFETY: forwarded from the caller.
        unsafe { self.with_line_ref(slot, Line::len) }
    }

    /// The frames written to line slot `slot` since it started.
    ///
    /// # Safety
    ///
    /// As [`with_line_ref`](Self::with_line_ref).
    #[inline]
    pub(crate) unsafe fn line_written(&self, slot: u32) -> u64 {
        // SAFETY: forwarded from the caller.
        unsafe { self.with_line_ref(slot, Line::written) }
    }

    // ----- control's accessors -----

    /// Stores a fresh state with its parameter values, clears the other
    /// parameter records, the released flag and the asleep flag. Returns the
    /// previous state, if one was left, for the caller to drop.
    ///
    /// # Safety
    ///
    /// R2: no plan in flight refers to `slot`.
    pub(crate) unsafe fn init_state(&self, slot: u32, state: S, params: &[f64]) -> Option<S> {
        let old = self.states[slot as usize].with_mut(|p| {
            // UnsafeCell access: R2. The slot is unreferenced, so the runner
            // cannot be accessing it.
            // SAFETY: `p` is valid, and the access is exclusive (see above).
            let data = unsafe { &mut *p };
            let n = params.len().min(data.params.len());
            data.params[..n].copy_from_slice(&params[..n]);
            data.params[n..].fill(0.0);
            data.ramps.fill(0);
            data.since.fill(0);
            data.count = n as u16;
            data.state.replace(state)
        });
        self.audio[slot as usize].with_mut(|p| {
            // UnsafeCell access: R2, as above.
            // SAFETY: `p` is valid, and the access is exclusive.
            unsafe { *p = SlotAudio::default() };
        });
        old
    }

    /// Takes slot `slot`'s state out, for the caller to drop on the control
    /// thread.
    ///
    /// # Safety
    ///
    /// R2 or R3.
    pub(crate) unsafe fn take_state(&self, slot: u32) -> Option<S> {
        self.states[slot as usize].with_mut(|p| {
            // UnsafeCell access: R2 (unreferenced) or R3 (released, and the
            // runner never touches the state cell again).
            // SAFETY: `p` is valid, and the access is exclusive (see above).
            let data = unsafe { &mut *p };
            data.count = 0;
            data.state.take()
        })
    }

    /// Initialises a fresh edge slot. Its catch-up frame is unset.
    ///
    /// # Safety
    ///
    /// R2.
    pub(crate) unsafe fn init_edge(&self, fe: &FreshEdge) {
        self.edges[fe.slot as usize].with_mut(|p| {
            // UnsafeCell access: R2. The slot is unreferenced.
            // SAFETY: `p` is valid, and the access is exclusive.
            unsafe { *p = EdgeSlot::fresh(fe) };
        });
    }

    /// Stores a fresh, zeroed ring in line slot `slot`, with nothing written.
    /// Returns the rings that were left there, for the caller to free and
    /// account.
    ///
    /// # Safety
    ///
    /// R2.
    pub(crate) unsafe fn init_line(
        &self,
        slot: u32,
        ring: Box<[f32]>,
    ) -> (Box<[f32]>, Option<Box<[f32]>>) {
        self.lines[slot as usize].with_mut(|p| {
            // UnsafeCell access: R2. The slot is unreferenced.
            // SAFETY: `p` is valid, and the access is exclusive.
            let line = unsafe { &mut *p };
            let old = line.take_rings();
            *line = Line::fresh(ring);
            old
        })
    }

    /// Takes every ring out of line slot `slot`, for the caller to free and
    /// account.
    ///
    /// # Safety
    ///
    /// R2.
    pub(crate) unsafe fn take_line(&self, slot: u32) -> (Box<[f32]>, Option<Box<[f32]>>) {
        // SAFETY: forwarded from the caller (R2).
        unsafe { self.with_line(slot, Line::take_rings) }
    }
}

// ===== reports from audio to control =====

/// A message from the audio thread to control, through the return ring.
///
/// Every message that carries memory hands it to control, which frees it.
/// Audio never frees anything. Versions 0.3 and 0.4 add no kind: groups use
/// `GhostDone` for their early releases, and an inheriting replacement for
/// the older instance it starts from.
pub(crate) enum Report<N: Node> {
    /// Plan `id` took over at engine frame `frame`, `late` frames after its
    /// requested frame.
    Adopted {
        id: PlanId,
        frame: u64,
        #[allow(dead_code)]
        // the lateness is counted in the statistics; kept in the report for debugging
        late: u64,
    },
    /// The runner is done with this plan, for good.
    Retired(Box<Handed<N>>),
    /// The ghost in `slot` is released. Its state cell is now control's (R3).
    GhostDone { slot: u32 },
    /// Line `line` completed growth `generation`. Its ring is now `len` frames
    /// long, and `old` is the ring it replaced.
    LineGrown {
        line: u32,
        generation: u32,
        len: u32,
        old: Box<[f32]>,
    },
    /// A ring of an abandoned growth.
    RingBack(Box<[f32]>),
    /// Event-edge slot `slot` handed back `ring`: detached by request
    /// `generation`, or displaced by an attach of that generation.
    EventRingBack {
        slot: u32,
        generation: u32,
        ring: EventRing<N::Event>,
    },
}

/// The audio thread's end of the return ring.
pub(crate) struct Reporter<N: Node> {
    tx: Producer<Report<N>>,
}

impl<N: Node> Reporter<N> {
    /// Sends `report`. This never blocks, allocates or frees.
    ///
    /// The ring is sized so that it cannot be full (see [`return_channel`]).
    /// If a bug made it full anyway, the report is leaked rather than freed
    /// on the audio thread, and the leak is counted in `stats`.
    #[inline]
    pub(crate) fn send(&mut self, report: Report<N>, stats: &Stats) {
        if let Err(back) = self.tx.push(report) {
            stats.add_return_overflow();
            core::mem::forget(back);
        }
    }
}

/// Creates the return ring.
///
/// **Its room**
/// - [`Config::return_capacity`] covers adoptions, retirements, delay-line
///   ring hand-backs and event rings.
/// - One more entry per state slot covers ghost reports. A slot reports
///   `GhostDone` at most once per incarnation, whether its fade ended, it
///   fell silent, it was asleep, it was absorbed into a group that
///   suspended, or it was the older instance of an inheriting replacement.
///   It is reused only after control has processed the retirement
///   of every plan that referred to it, and that retirement comes after the
///   report in the ring. So each slot has at most one unread `GhostDone` at a
///   time.
pub(crate) fn return_channel<N: Node>(cfg: &Config) -> (Reporter<N>, Consumer<Report<N>>) {
    let (tx, rx) = ring::channel(cfg.return_capacity() + cfg.slot_capacity());
    (Reporter { tx }, rx)
}

// ===== statistics =====

/// Adds `n` to `counter`, skipping the atomic when there is nothing to add.
#[inline]
fn bump(counter: &AtomicU64, n: u64) {
    if n > 0 {
        counter.fetch_add(n, Ordering::Relaxed);
    }
}

/// The delivery counters, one atomic per field of [`DeliveryStats`].
struct DeliveryCounters {
    events_late: AtomicU64,
    params_late: AtomicU64,
    events_deferred: AtomicU64,
    params_deferred: AtomicU64,
    events_retracted: AtomicU64,
    params_retracted: AtomicU64,
    events_dropped_gone: AtomicU64,
    params_dropped_gone: AtomicU64,
    events_cut_by_edit: AtomicU64,
    events_held_for_order: AtomicU64,
    resets: AtomicU64,
    events_dropped_suspended: AtomicU64,
    params_applied_suspended: AtomicU64,
}

impl DeliveryCounters {
    fn new() -> Self {
        DeliveryCounters {
            events_late: AtomicU64::new(0),
            params_late: AtomicU64::new(0),
            events_deferred: AtomicU64::new(0),
            params_deferred: AtomicU64::new(0),
            events_retracted: AtomicU64::new(0),
            params_retracted: AtomicU64::new(0),
            events_dropped_gone: AtomicU64::new(0),
            params_dropped_gone: AtomicU64::new(0),
            events_cut_by_edit: AtomicU64::new(0),
            events_held_for_order: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            events_dropped_suspended: AtomicU64::new(0),
            params_applied_suspended: AtomicU64::new(0),
        }
    }

    fn add(&self, d: &DeliveryStats) {
        bump(&self.events_late, d.events_late);
        bump(&self.params_late, d.params_late);
        bump(&self.events_deferred, d.events_deferred);
        bump(&self.params_deferred, d.params_deferred);
        bump(&self.events_retracted, d.events_retracted);
        bump(&self.params_retracted, d.params_retracted);
        bump(&self.events_dropped_gone, d.events_dropped_gone);
        bump(&self.params_dropped_gone, d.params_dropped_gone);
        bump(&self.events_cut_by_edit, d.events_cut_by_edit);
        bump(&self.events_held_for_order, d.events_held_for_order);
        bump(&self.resets, d.resets);
        bump(&self.events_dropped_suspended, d.events_dropped_suspended);
        bump(&self.params_applied_suspended, d.params_applied_suspended);
    }

    fn load(&self) -> DeliveryStats {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        DeliveryStats {
            events_late: get(&self.events_late),
            params_late: get(&self.params_late),
            events_deferred: get(&self.events_deferred),
            params_deferred: get(&self.params_deferred),
            events_retracted: get(&self.events_retracted),
            params_retracted: get(&self.params_retracted),
            events_dropped_gone: get(&self.events_dropped_gone),
            params_dropped_gone: get(&self.params_dropped_gone),
            events_cut_by_edit: get(&self.events_cut_by_edit),
            events_held_for_order: get(&self.events_held_for_order),
            resets: get(&self.resets),
            events_dropped_suspended: get(&self.events_dropped_suspended),
            params_applied_suspended: get(&self.params_applied_suspended),
        }
    }
}

/// The counters of one group slot.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GroupCounts {
    pub(crate) suspended_runs: u64,
    pub(crate) frames_skipped: u64,
    pub(crate) wakes: u64,
}

/// Counters that both halves update and control reads.
///
/// Every counter is `Relaxed`, except two:
/// - the frame counter, written with Release after each block and read with
///   Acquire;
/// - the current plan, likewise.
///
/// The per-group counters are indexed by group slot. Control zeroes a slot's
/// counters when it initialises the slot under R2; no plan in flight then
/// refers to the slot, so the runner cannot be adding to them.
pub(crate) struct Stats {
    frame: AtomicU64,
    current: AtomicU64,
    late_adoptions: AtomicU64,
    late_frames: AtomicU64,
    silent_callbacks: AtomicU64,
    queue_full: AtomicU64,
    room_full: AtomicU64,
    push_full: AtomicU64,
    push_delay_full: AtomicU64,
    push_out_of_order: AtomicU64,
    push_out_of_run: AtomicU64,
    return_overflow: AtomicU64,
    suspended_runs: AtomicU64,
    frames_skipped: AtomicU64,
    group_wakes: AtomicU64,
    adoptions_waited_for_growth: AtomicU64,
    retaps_deferred: AtomicU64,
    fill_crossfades: AtomicU64,
    prefill_short: AtomicU64,
    params_discarded: AtomicU64,
    params_queue_full: AtomicU64,
    group_runs: Box<[AtomicU64]>,
    group_frames: Box<[AtomicU64]>,
    group_wake_counts: Box<[AtomicU64]>,
    delivery: DeliveryCounters,
}

/// A snapshot of [`Stats`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    pub(crate) frame: u64,
    pub(crate) current: Option<PlanId>,
    pub(crate) late_adoptions: u64,
    pub(crate) late_frames: u64,
    pub(crate) silent_callbacks: u64,
    pub(crate) queue_full: u64,
    pub(crate) room_full: u64,
    pub(crate) push_full: u64,
    pub(crate) push_delay_full: u64,
    pub(crate) push_out_of_order: u64,
    pub(crate) push_out_of_run: u64,
    pub(crate) return_overflow: u64,
    pub(crate) suspended_runs: u64,
    pub(crate) frames_skipped: u64,
    pub(crate) group_wakes: u64,
    pub(crate) adoptions_waited_for_growth: u64,
    pub(crate) retaps_deferred: u64,
    pub(crate) fill_crossfades: u64,
    pub(crate) prefill_short: u64,
    pub(crate) params_discarded: u64,
    pub(crate) params_queue_full: u64,
    pub(crate) delivery: DeliveryStats,
}

fn zeros(n: usize) -> Box<[AtomicU64]> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
}

impl Stats {
    /// All zero, with no plan current and no group counters. For the unit
    /// tests and the loom models; the engine uses
    /// [`with_groups`](Self::with_groups).
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_groups(0)
    }

    /// All zero, with no plan current, and counters for `groups` group
    /// slots.
    pub(crate) fn with_groups(groups: usize) -> Self {
        Stats {
            frame: AtomicU64::new(0),
            current: AtomicU64::new(0),
            late_adoptions: AtomicU64::new(0),
            late_frames: AtomicU64::new(0),
            silent_callbacks: AtomicU64::new(0),
            queue_full: AtomicU64::new(0),
            room_full: AtomicU64::new(0),
            push_full: AtomicU64::new(0),
            push_delay_full: AtomicU64::new(0),
            push_out_of_order: AtomicU64::new(0),
            push_out_of_run: AtomicU64::new(0),
            return_overflow: AtomicU64::new(0),
            suspended_runs: AtomicU64::new(0),
            frames_skipped: AtomicU64::new(0),
            group_wakes: AtomicU64::new(0),
            adoptions_waited_for_growth: AtomicU64::new(0),
            retaps_deferred: AtomicU64::new(0),
            fill_crossfades: AtomicU64::new(0),
            prefill_short: AtomicU64::new(0),
            params_discarded: AtomicU64::new(0),
            params_queue_full: AtomicU64::new(0),
            group_runs: zeros(groups),
            group_frames: zeros(groups),
            group_wake_counts: zeros(groups),
            delivery: DeliveryCounters::new(),
        }
    }

    /// Records the engine frame at the end of a block. Only the runner calls
    /// it.
    #[inline]
    pub(crate) fn set_frame(&self, frame: u64) {
        self.frame.store(frame, Ordering::Release);
    }

    /// The engine frame at the end of the last block.
    #[inline]
    pub(crate) fn frame(&self) -> u64 {
        self.frame.load(Ordering::Acquire)
    }

    /// Records that plan `id` took over.
    #[inline]
    pub(crate) fn set_current(&self, id: PlanId) {
        self.current.store(id.get(), Ordering::Release);
    }

    /// The plan the runner adopted last.
    #[inline]
    pub(crate) fn current(&self) -> Option<PlanId> {
        let v = self.current.load(Ordering::Acquire);
        (v != 0).then_some(PlanId::new(v))
    }

    /// Counts one late adoption, `frames` late.
    #[inline]
    pub(crate) fn add_late(&self, frames: u64) {
        self.late_adoptions.fetch_add(1, Ordering::Relaxed);
        self.late_frames.fetch_add(frames, Ordering::Relaxed);
    }

    /// Counts `n` parameter changes whose node had left.
    #[inline]
    pub(crate) fn add_dropped(&self, n: u32) {
        bump(&self.delivery.params_dropped_gone, u64::from(n));
    }

    /// Adds the delivery counts of one block.
    #[inline]
    pub(crate) fn add_delivery(&self, d: &DeliveryStats) {
        if *d != DeliveryStats::default() {
            self.delivery.add(d);
        }
    }

    /// Counts a callback that found control in charge.
    #[inline]
    pub(crate) fn add_silent(&self) {
        self.silent_callbacks.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a message refused because the queue was full.
    #[inline]
    pub(crate) fn add_queue_full(&self) {
        self.queue_full.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a message refused because its room was full: the room for
    /// timed sends, or the seek queue.
    #[inline]
    pub(crate) fn add_room_full(&self) {
        self.room_full.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds the refused pushes of one block.
    #[inline]
    pub(crate) fn add_pushes(&self, t: &PushTally) {
        if *t == PushTally::default() {
            return;
        }
        self.push_full.fetch_add(t.full, Ordering::Relaxed);
        self.push_delay_full
            .fetch_add(t.delay_full, Ordering::Relaxed);
        self.push_out_of_order
            .fetch_add(t.out_of_order, Ordering::Relaxed);
        self.push_out_of_run
            .fetch_add(t.out_of_run, Ordering::Relaxed);
    }

    /// Counts a report leaked because the return ring was full. This should
    /// never happen.
    #[inline]
    pub(crate) fn add_return_overflow(&self) {
        self.return_overflow.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds `runs` suspended runs and `frames` skipped frames to group slot
    /// `group`, and to the totals.
    #[inline]
    pub(crate) fn add_suspended(&self, group: u32, runs: u64, frames: u64) {
        bump(&self.suspended_runs, runs);
        bump(&self.frames_skipped, frames);
        if let Some(c) = self.group_runs.get(group as usize) {
            bump(c, runs);
        }
        if let Some(c) = self.group_frames.get(group as usize) {
            bump(c, frames);
        }
    }

    /// Counts a wake of a suspended group by a plan: in group slot `group`,
    /// if it continues, and in the total.
    #[inline]
    pub(crate) fn add_group_wake(&self, group: Option<u32>) {
        bump(&self.group_wakes, 1);
        if let Some(c) = group.and_then(|g| self.group_wake_counts.get(g as usize)) {
            bump(c, 1);
        }
    }

    /// Counts an adoption that waited for its growth.
    #[inline]
    pub(crate) fn add_waited_for_growth(&self) {
        bump(&self.adoptions_waited_for_growth, 1);
    }

    /// Counts `n` deferred retaps.
    #[inline]
    pub(crate) fn add_retaps_deferred(&self, n: u64) {
        bump(&self.retaps_deferred, n);
    }

    /// Counts `n` fill crossfades that started after their plan's adoption.
    #[inline]
    pub(crate) fn add_fill_crossfades(&self, n: u64) {
        bump(&self.fill_crossfades, n);
    }

    /// Counts `n` prefilled lines that were short at adoption.
    #[inline]
    pub(crate) fn add_prefill_short(&self, n: u64) {
        bump(&self.prefill_short, n);
    }

    /// Counts `n` values queued on the audio thread that their call
    /// discarded. The runner calls it before it publishes the call's frame,
    /// so a snapshot that shows the frame shows them.
    #[inline]
    pub(crate) fn add_params_discarded(&self, n: u64) {
        bump(&self.params_discarded, n);
    }

    /// Counts a value refused because the audio thread's parameter queue was
    /// full.
    #[inline]
    pub(crate) fn add_params_queue_full(&self) {
        bump(&self.params_queue_full, 1);
    }

    /// Zeroes the counters of group slot `group`. Control calls it when it
    /// initialises the slot under R2.
    pub(crate) fn zero_group(&self, group: u32) {
        if MUTANT_GROUP_COUNTERS_NOT_ZEROED {
            return;
        }
        let g = group as usize;
        for table in [
            &self.group_runs,
            &self.group_frames,
            &self.group_wake_counts,
        ] {
            if let Some(c) = table.get(g) {
                c.store(0, Ordering::Relaxed);
            }
        }
    }

    /// The counters of group slot `group`.
    pub(crate) fn group(&self, group: u32) -> GroupCounts {
        let g = group as usize;
        let get = |t: &[AtomicU64]| t.get(g).map_or(0, |c| c.load(Ordering::Relaxed));
        GroupCounts {
            suspended_runs: get(&self.group_runs),
            frames_skipped: get(&self.group_frames),
            wakes: get(&self.group_wake_counts),
        }
    }

    /// Reads every counter.
    pub(crate) fn snapshot(&self) -> Counters {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Counters {
            frame: self.frame(),
            current: self.current(),
            late_adoptions: get(&self.late_adoptions),
            late_frames: get(&self.late_frames),
            silent_callbacks: get(&self.silent_callbacks),
            queue_full: get(&self.queue_full),
            room_full: get(&self.room_full),
            push_full: get(&self.push_full),
            push_delay_full: get(&self.push_delay_full),
            push_out_of_order: get(&self.push_out_of_order),
            push_out_of_run: get(&self.push_out_of_run),
            return_overflow: get(&self.return_overflow),
            suspended_runs: get(&self.suspended_runs),
            frames_skipped: get(&self.frames_skipped),
            group_wakes: get(&self.group_wakes),
            adoptions_waited_for_growth: get(&self.adoptions_waited_for_growth),
            retaps_deferred: get(&self.retaps_deferred),
            fill_crossfades: get(&self.fill_crossfades),
            prefill_short: get(&self.prefill_short),
            params_discarded: get(&self.params_discarded),
            params_queue_full: get(&self.params_queue_full),
            delivery: self.delivery.load(),
        }
    }
}

// ===== the core =====

/// Everything the two halves share, apart from the runner.
pub(crate) struct Core<N: Node> {
    pub(crate) config: Config,
    pub(crate) env: Env,
    pub(crate) fades: FadeTable,
    pub(crate) owner: Owner,
    pub(crate) mailbox: Mailbox<Handed<N>>,
    pub(crate) stats: Stats,
    /// One credit per entry of the audio-side store of timed sends.
    pub(crate) credits: Credits,
    /// One credit per place in the runner's seek ring.
    pub(crate) seek_credits: Credits,
    pub(crate) tables: Tables<N::State>,
    pub(crate) event_slots: EventSlots<N::Event>,
    pub(crate) groups: GroupSlots,
}

impl<N: Node> Core<N> {
    /// Allocates the core from a validated `config`.
    pub(crate) fn new(config: &Config) -> Self {
        Core {
            config: config.clone(),
            env: config.env(),
            fades: FadeTable::new(config.fade_frames),
            owner: Owner::new(),
            mailbox: Mailbox::new(),
            stats: Stats::with_groups(config.group_capacity()),
            credits: Credits::new(config.timed_send_capacity),
            seek_credits: Credits::new(u32::from(config.seek_queue_len)),
            tables: Tables::new(config),
            event_slots: EventSlots::new(config.event_slot_capacity()),
            groups: GroupSlots::new(config.group_capacity()),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::fade::Fade;
    use crate::plan::{FreshRead, NONE};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

    #[test]
    fn generations_wrap() {
        assert!(newer(1, 0));
        assert!(!newer(0, 0));
        assert!(!newer(0, 1));
        assert!(newer(0, u32::MAX));
    }

    fn pair(e: Option<RingEntry<u8>>) -> Option<(u64, u8)> {
        e.map(|e| (e.frame, e.event))
    }

    #[test]
    fn an_event_ring_is_a_fifo_of_fixed_room() {
        let mut r: EventRing<u8> = EventRing::new(2);
        assert_eq!((r.capacity(), r.len(), r.room()), (2, 0, 2));
        assert!(r.is_empty());
        assert!(r.push(1, 10));
        assert!(r.push(2, 20));
        assert!(!r.push(3, 30), "full");
        assert_eq!(pair(r.front()), Some((1, 10)));
        assert_eq!(pair(r.pop()), Some((1, 10)));
        assert!(r.push(3, 30), "the place is reused");
        assert_eq!(pair(r.pop()), Some((2, 20)));
        assert_eq!(r.clear(), 1);
        assert!(r.is_empty());
        assert_eq!(pair(r.pop()), None);
        assert_eq!(EventRing::<u8>::new(0).capacity(), 1);
    }

    #[test]
    fn an_event_ring_drops_what_is_due_before_a_frame() {
        let mut r: EventRing<u8> = EventRing::new(4);
        assert!(r.push(5, 1));
        assert!(r.push(9, 2));
        assert!(r.push(9, 3));
        assert!(r.push(12, 4));
        assert_eq!(r.drop_before(9), 1);
        assert_eq!(pair(r.front()), Some((9, 2)), "due at the frame survives");
        assert_eq!(r.drop_before(13), 3);
        assert!(r.is_empty());
        assert_eq!(r.drop_before(100), 0);
    }

    fn req(generation: u32, kind: RingKind, ring: Option<usize>) -> EventRingReq<u8> {
        EventRingReq {
            slot: 0,
            generation,
            kind,
            entries: 4,
            ring: ring.map(EventRing::new),
        }
    }

    #[test]
    fn ring_requests_attach_and_detach_by_generation() {
        let mut slot: EventSlot<u8> = EventSlot::fresh(5, None);
        let mut attach = req(1, RingKind::Attach, Some(4));
        assert!(slot.apply(&mut attach).is_none());
        assert!(attach.ring.is_none(), "the ring moved into the slot");
        assert_eq!(slot.ring.as_ref().map(|r| r.capacity()), Some(4));

        let mut stale = req(1, RingKind::Attach, Some(8));
        assert!(slot.apply(&mut stale).is_none());
        assert!(stale.ring.is_some(), "an old generation keeps its ring");

        let pushed = slot.ring.as_mut().is_some_and(|r| r.push(9, 3));
        assert!(pushed);
        let mut detach = req(2, RingKind::Detach, None);
        assert!(
            slot.apply(&mut detach).is_none(),
            "not while it holds events"
        );
        assert_eq!(slot.generation, 1, "so the request is repeated");
        let popped = slot.ring.as_mut().and_then(|r| r.pop());
        assert_eq!(pair(popped), Some((9, 3)));
        let back = slot.apply(&mut detach).expect("handed back");
        assert_eq!((back.0, back.1.capacity()), (2, 4));
        assert!(slot.ring.is_none());
        assert_eq!(slot.generation, 2);
    }

    #[test]
    fn an_attach_to_a_slot_with_a_ring_hands_the_old_one_back() {
        let mut slot: EventSlot<u8> = EventSlot::fresh(0, Some(EventRing::new(2)));
        let mut attach = req(1, RingKind::Attach, Some(4));
        let back = slot.apply(&mut attach).expect("the displaced ring");
        assert_eq!((back.0, back.1.capacity()), (1, 2));
        assert_eq!(slot.ring.as_ref().map(|r| r.capacity()), Some(4));
    }

    #[test]
    fn event_slots_hold_and_hand_back_rings() {
        let t: EventSlots<u8> = EventSlots::new(2);
        // SAFETY: a single thread, and no plan refers to any slot (R2).
        unsafe {
            assert!(t.init(1, 7, Some(EventRing::new(4))).is_none());
            let seen = t.with_slot(1, |s| (s.tap, s.generation, s.ring.is_some()));
            assert_eq!(seen, (7, 0, true));
            let old = t.init(1, 3, None);
            assert_eq!(old.map(|r| r.capacity()), Some(4));
            assert!(t.take_ring(1).is_none());
            assert!(t.init(0, 0, Some(EventRing::new(2))).is_none());
            assert_eq!(t.take_ring(0).map(|r| r.capacity()), Some(2));
        }
    }

    struct Counted(StdArc<StdAtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, StdOrdering::SeqCst);
        }
    }

    fn small() -> Config {
        let mut c = Config::new(48_000, 4);
        c.max_nodes = 2;
        c.max_fading_nodes = 1;
        c.max_connections = 2;
        c.max_fading_connections = 1;
        c.max_delay_lines = 2;
        c.max_params_per_node = 4;
        c.max_groups = 2;
        c
    }

    #[test]
    fn tables_hold_and_release_states() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let t: Tables<Counted> = Tables::new(&small());
        // SAFETY: a single thread, and no plan refers to any slot, so rule R2
        // holds for every access below.
        unsafe {
            assert!(
                t.init_state(1, Counted(drops.clone()), &[0.5, 0.25])
                    .is_none()
            );
            t.with_state(1, |d| {
                let (s, p) = d.split();
                assert!(s.is_some());
                assert_eq!(p, &[0.5, 0.25]);
                p[0] = 1.0;
            });
            t.with_state(1, |d| {
                let parts = d.parts();
                assert_eq!(parts.params, &[1.0, 0.25]);
                assert_eq!((parts.ramps.len(), parts.since.len()), (2, 2));
                parts.ramps[1] = 9;
            });
            assert!(!t.released(1));
            t.set_released(1);
            assert!(t.released(1));
            drop(t.take_state(1));
            assert_eq!(drops.load(StdOrdering::SeqCst), 1);
            assert!(t.init_state(1, Counted(drops.clone()), &[]).is_none());
            assert!(!t.released(1), "a fresh state clears the flag");
            t.with_state(1, |d| assert!(d.split().1.is_empty()));
        }
        drop(t);
        assert_eq!(drops.load(StdOrdering::SeqCst), 2);
    }

    #[test]
    fn asleep_flags_are_set_cleared_and_reset_by_a_fresh_state() {
        let t: Tables<()> = Tables::new(&small());
        // SAFETY: a single thread, and no plan refers to any slot (R2, which
        // also covers the runner's accessors here).
        unsafe {
            assert!(!t.asleep(0));
            t.set_asleep(0, 128);
            assert!(t.asleep(0));
            assert_eq!(t.asleep_since(0), 128);
            assert_eq!(t.clear_asleep(0), 128);
            assert!(!t.asleep(0));
            t.set_asleep(0, 7);
            assert!(t.init_state(0, (), &[]).is_none());
            assert!(!t.asleep(0), "a fresh state is awake");
        }
    }

    #[test]
    fn tables_hold_edges_and_lines() {
        let t: Tables<()> = Tables::new(&small());
        let fe = FreshEdge {
            slot: 2,
            fade: Fade::STEADY,
            tap: 3,
            wait_line: NONE,
            level_delay: 0,
            fresh: FreshRead::Silence,
        };
        // SAFETY: a single thread, and no plan refers to any slot (R2).
        unsafe {
            assert!(t.edge_gone(2));
            t.init_edge(&fe);
            assert!(!t.edge_gone(2));
            assert!(!t.edge_fading_out(2));
            assert_eq!(t.with_edge(2, |e| (e.tap, e.caught_up)), (3, UNSET));
            let (old, grow) = t.init_line(1, vec![0.0; 8].into_boxed_slice());
            assert!(old.is_empty() && grow.is_none());
            assert_eq!(t.line_len(1), 8);
            t.with_line(1, |l| l.write(&[1.0; 3]));
            assert_eq!(t.line_written(1), 3);
            let (ring, grow) = t.take_line(1);
            assert_eq!(ring.len(), 8);
            assert!(grow.is_none());
            assert_eq!(t.line_len(1), 0);
            assert_eq!(t.line_written(1), 0);
        }
    }

    #[test]
    fn group_slots_start_running() {
        let g = GroupSlots::new(4);
        assert_eq!(g.len(), 4);
        // SAFETY: a single thread, and no plan refers to any slot (R2).
        unsafe {
            g.with_group(2, |s| {
                s.suspended = true;
                s.since = 40;
                s.forced = true;
            });
            assert!(g.with_group(2, |s| s.suspended));
            g.init(2);
            assert_eq!(g.with_group(2, |s| *s), GroupSlot::default());
        }
    }

    struct Dummy;
    impl Node for Dummy {
        type State = ();
        type Event = ();
        fn ports(&self) -> crate::node::Ports<'_> {
            crate::node::Ports::NONE
        }
        fn compatible_with(&self, _older: &Self) -> bool {
            true
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), _cx: &mut crate::process::Process<'_>) {}
    }

    #[test]
    fn an_overfull_return_ring_is_counted_not_freed() {
        let stats = Stats::new();
        let (tx, mut rx) = ring::channel::<Report<Dummy>>(1);
        let mut rep = Reporter { tx };
        rep.send(Report::GhostDone { slot: 1 }, &stats);
        rep.send(Report::GhostDone { slot: 2 }, &stats);
        assert_eq!(stats.snapshot().return_overflow, 1);
        assert!(matches!(rx.pop(), Some(Report::GhostDone { slot: 1 })));
        assert!(rx.pop().is_none());
    }

    #[test]
    fn stats_snapshot() {
        let s = Stats::new();
        assert_eq!(s.snapshot(), Counters::default());
        s.set_frame(256);
        s.set_current(PlanId::new(3));
        s.add_late(10);
        s.add_dropped(2);
        s.add_silent();
        s.add_queue_full();
        s.add_room_full();
        s.add_pushes(&PushTally {
            full: 1,
            delay_full: 2,
            out_of_order: 3,
            out_of_run: 4,
        });
        let d = DeliveryStats {
            events_late: 2,
            resets: 3,
            events_dropped_suspended: 4,
            params_applied_suspended: 5,
            ..DeliveryStats::default()
        };
        s.add_delivery(&d);
        s.add_waited_for_growth();
        s.add_retaps_deferred(2);
        s.add_fill_crossfades(3);
        s.add_prefill_short(4);
        let c = s.snapshot();
        assert_eq!(c.frame, 256);
        assert_eq!(c.current, Some(PlanId::new(3)));
        assert_eq!((c.late_adoptions, c.late_frames), (1, 10));
        assert_eq!(c.delivery.params_dropped_gone, 2);
        assert_eq!((c.delivery.events_late, c.delivery.resets), (2, 3));
        assert_eq!(
            (
                c.delivery.events_dropped_suspended,
                c.delivery.params_applied_suspended
            ),
            (4, 5)
        );
        assert_eq!((c.silent_callbacks, c.queue_full, c.room_full), (1, 1, 1));
        assert_eq!((c.push_full, c.push_delay_full), (1, 2));
        assert_eq!((c.push_out_of_order, c.push_out_of_run), (3, 4));
        assert_eq!(c.adoptions_waited_for_growth, 1);
        assert_eq!(
            (c.retaps_deferred, c.fill_crossfades, c.prefill_short),
            (2, 3, 4)
        );
    }

    #[test]
    fn group_counters_add_up_and_are_zeroed_per_slot() {
        let s = Stats::with_groups(2);
        s.add_suspended(1, 1, 64);
        s.add_suspended(1, 1, 32);
        s.add_suspended(0, 1, 8);
        s.add_group_wake(Some(1));
        s.add_group_wake(None);
        s.add_suspended(9, 1, 1);
        assert_eq!(
            s.group(1),
            GroupCounts {
                suspended_runs: 2,
                frames_skipped: 96,
                wakes: 1
            }
        );
        let c = s.snapshot();
        assert_eq!(
            (c.suspended_runs, c.frames_skipped, c.group_wakes),
            (4, 105, 2)
        );
        s.zero_group(1);
        assert_eq!(s.group(1), GroupCounts::default());
        assert_eq!(s.group(0).frames_skipped, 8, "other slots keep theirs");
        assert_eq!(s.group(9), GroupCounts::default(), "out of range reads 0");
    }
}
