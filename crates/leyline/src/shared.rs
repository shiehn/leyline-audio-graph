//! The tables both halves share, the reports audio sends back to control, and
//! the statistics.
//!
//! # What lives here
//!
//! [`Core`] is everything shared between [`Control`](crate::Control) and
//! [`Audio`](crate::Audio) except the runner itself:
//! - the configuration, the fade table, the ownership word and the mailbox;
//! - the statistics and the hold credits;
//! - the [`Tables`] of state, edge and delay-line slots.
//!
//! Each state slot has two cells: the state with its parameter values, and a
//! small audio record holding the *released* flag. They are separate cells
//! because control may drop a released ghost's state while audio still owns
//! the record.
//!
//! # The access protocol
//!
//! The *runner role* is held by the callback that entered through the
//! ownership word, or by control while it holds `Stopped`. Every access to a
//! cell is justified by one of these rules.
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
//! No `&mut` produced by an access outlives the closure it was produced in.
//! The closures never re-enter the same cell.

use crate::compile::FreshEdge;
use crate::config::{Config, Env};
use crate::delay::{Gain, Line};
use crate::fade::{Dir, Fade, FadeKind, FadeTable};
use crate::ids::PlanId;
use crate::mailbox::Mailbox;
use crate::node::Node;
use crate::owner::Owner;
use crate::params::HoldCredits;
use crate::plan::{EdgeStart, NONE, Plan, StartKind};
use crate::ring::{self, Consumer, Producer};
use crate::sync::{AtomicU64, Ordering, UnsafeCell};

/// Whether request generation `generation` is newer than `applied`.
///
/// It uses serial-number arithmetic, so it stays correct when the counters
/// wrap.
#[inline]
pub(crate) fn newer(generation: u32, applied: u32) -> bool {
    (generation.wrapping_sub(applied) as i32) > 0
}

const GONE: Fade = Fade {
    kind: FadeKind::Gone,
    pos: 0,
};

// ===== state slots =====

/// One state slot's data: the node's state and its parameter values.
pub(crate) struct SlotData<S> {
    state: Option<S>,
    /// `max_params_per_node` long, allocated at creation and never replaced.
    params: Box<[f64]>,
    /// How many of `params` the node has.
    count: u16,
}

impl<S> SlotData<S> {
    /// The state, if any, and the node's parameter values.
    #[inline]
    pub(crate) fn split(&mut self) -> (Option<&mut S>, &mut [f64]) {
        let n = usize::from(self.count).min(self.params.len());
        (self.state.as_mut(), &mut self.params[..n])
    }
}

/// The runner's record of one state slot.
#[derive(Copy, Clone, Debug, Default)]
struct SlotAudio {
    /// The ghost in this slot is finished. The runner will not touch the state
    /// cell again.
    released: bool,
}

// ===== edge slots =====

/// A tap change that waits: for the edge to be steady, for a line to grow,
/// or for the edge to fall silent.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Queued {
    pub(crate) tap: u32,
    /// A line slot whose ring must hold `tap + max_block` frames first, or
    /// `NONE`.
    pub(crate) wait_line: u32,
}

/// The fade and tap state of one connection.
///
/// It lives in the edge table, so it survives plan changes. Only the runner
/// changes it, except when control initialises a fresh slot (R2).
///
/// **How a tap change is carried out**
/// - A tap is never changed while the edge sounds, except through a retap
///   crossfade.
/// - A retap starts only when the edge is steady and its line is long
///   enough.
/// - A retap that arrives while the edge is fading out waits in `next`, and
///   is taken as a jump once the edge is silent.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct EdgeSlot {
    pub(crate) fade: Fade,
    /// The tap read at full gain, or the incoming tap of a retap.
    pub(crate) tap: u32,
    /// The outgoing tap of a retap.
    pub(crate) old_tap: u32,
    /// The last request generation applied.
    pub(crate) generation: u32,
    /// A retap waiting for the edge to be steady and its line ready.
    pub(crate) queued: Option<Queued>,
    /// A tap to jump to once the edge is silent.
    pub(crate) next: Option<Queued>,
    /// A fresh edge, or one that jumped, that stays silent until `wait_line`
    /// is long enough. Its fade does not advance meanwhile.
    pub(crate) waiting: bool,
    pub(crate) wait_line: u32,
}

impl EdgeSlot {
    /// An unused slot: silent.
    pub(crate) const EMPTY: EdgeSlot = EdgeSlot {
        fade: GONE,
        tap: 0,
        old_tap: 0,
        generation: 0,
        queued: None,
        next: None,
        waiting: false,
        wait_line: NONE,
    };

    /// The start state of a fresh edge.
    pub(crate) fn fresh(fe: &FreshEdge) -> EdgeSlot {
        EdgeSlot {
            fade: fe.fade,
            tap: fe.tap,
            old_tap: fe.tap,
            generation: 0,
            queued: None,
            next: None,
            waiting: fe.wait_line != NONE,
            wait_line: fe.wait_line,
        }
    }

    /// Moves to `q.tap` at once. Call this only while the edge is silent.
    fn jump(&mut self, q: Queued) {
        self.tap = q.tap;
        self.old_tap = q.tap;
        self.waiting = q.wait_line != NONE;
        self.wait_line = q.wait_line;
    }

    /// Applies request `s`, if it is newer than the last one applied.
    ///
    /// `frames` is the fade length. Returns whether the request applied.
    pub(crate) fn apply(&mut self, s: &EdgeStart, frames: u32) -> bool {
        if !newer(s.generation, self.generation) {
            return false;
        }
        self.generation = s.generation;
        match s.kind {
            StartKind::In => {
                if self.fade.kind == FadeKind::Gone {
                    if let Some(q) = self.next.take() {
                        self.jump(q);
                    }
                } else if let Some(q) = self.next.take() {
                    // Turning round in a fade-out: the old tap is still
                    // audible, so the move becomes a retap.
                    self.queued = Some(q);
                }
                self.fade = self.fade.fade_in(frames);
            }
            StartKind::Out => {
                if let Some(q) = self.queued.take() {
                    self.next = Some(q);
                }
                if self.waiting {
                    // The edge never sounded. It is gone at once.
                    self.waiting = false;
                    self.wait_line = NONE;
                    self.fade = GONE;
                } else {
                    self.fade = self.fade.fade_out(frames);
                }
                if self.fade.kind == FadeKind::Gone
                    && let Some(q) = self.next.take()
                {
                    self.jump(q);
                }
            }
            StartKind::Retap => {
                let q = Queued {
                    tap: s.tap,
                    wait_line: s.wait_line,
                };
                if self.waiting || self.fade.kind == FadeKind::Gone {
                    self.queued = None;
                    self.next = None;
                    self.jump(q);
                } else if self.fade.kind == FadeKind::Out {
                    self.queued = None;
                    self.next = Some(q);
                } else {
                    self.next = None;
                    self.queued = Some(q);
                }
            }
        }
        true
    }

    /// Prepares one run. Call it once per run, before mixing.
    ///
    /// It ends a wait whose line is now long enough, and starts a queued retap
    /// if the edge is steady and the line is ready. `line_len` returns a line
    /// slot's ring length. `block` is `max_block`, and `frames` is the fade
    /// length.
    ///
    /// Returns whether the edge sounds in this run. If it does not, the caller
    /// treats it as silence and does not advance it.
    pub(crate) fn prepare(
        &mut self,
        line_len: impl Fn(u32) -> usize,
        block: usize,
        frames: u32,
    ) -> bool {
        let ready = |tap: u32, line: u32| line == NONE || line_len(line) >= tap as usize + block;
        if self.waiting {
            if !ready(self.tap, self.wait_line) {
                return false;
            }
            self.waiting = false;
            self.wait_line = NONE;
        }
        if let Some(q) = self.queued
            && self.fade.kind == FadeKind::Steady
            && ready(q.tap, q.wait_line)
            && let Some(f) = self.fade.retap(frames)
        {
            self.old_tap = self.tap;
            self.tap = q.tap;
            self.fade = f;
            self.queued = None;
        }
        self.fade.kind != FadeKind::Gone
    }

    /// What to read in this run: up to two taps with their gains, in
    /// summation order.
    #[inline]
    pub(crate) fn reads(&self) -> [Option<(u32, Gain)>; 2] {
        let pos = self.fade.pos;
        match self.fade.kind {
            FadeKind::Steady => [Some((self.tap, Gain::Unity)), None],
            FadeKind::In => [Some((self.tap, Gain::Ramp(Dir::In, pos))), None],
            FadeKind::Out => [Some((self.tap, Gain::Ramp(Dir::Out, pos))), None],
            FadeKind::Gone => [None, None],
            FadeKind::Retap => [
                Some((self.old_tap, Gain::Ramp(Dir::Out, pos))),
                Some((self.tap, Gain::Ramp(Dir::In, pos))),
            ],
        }
    }

    /// Advances by `n` rendered frames of a fade `frames` long. If the edge
    /// falls silent, a waiting tap move is taken.
    #[inline]
    pub(crate) fn advance(&mut self, n: u32, frames: u32) {
        self.fade.advance(n, frames);
        if self.fade.kind == FadeKind::Gone
            && let Some(q) = self.next.take()
        {
            self.jump(q);
        }
    }

    /// Whether the edge has finished fading out.
    #[inline]
    pub(crate) fn is_gone(&self) -> bool {
        self.fade.kind == FadeKind::Gone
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

    // ----- control's accessors -----

    /// Stores a fresh state with its parameter values, and clears the
    /// released flag. Returns the previous state, if one was left, for the
    /// caller to drop.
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

    /// Initialises a fresh edge slot.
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

    /// Stores a fresh, zeroed ring in line slot `slot`. Returns the rings that
    /// were left there, for the caller to free and account.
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
/// Audio never frees anything.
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
    Retired(Box<Plan<N>>),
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
/// - [`Config::return_capacity`] covers adoptions, retirements and ring
///   hand-backs.
/// - One more entry per state slot covers ghost reports. A slot reports
///   `GhostDone` at most once per incarnation. It is reused only after
///   control has processed the retirement of every plan that referred to it,
///   and that retirement comes after the report in the ring. So each slot has
///   at most one unread `GhostDone` at a time.
pub(crate) fn return_channel<N: Node>(cfg: &Config) -> (Reporter<N>, Consumer<Report<N>>) {
    let (tx, rx) = ring::channel(cfg.return_capacity() + cfg.slot_capacity());
    (Reporter { tx }, rx)
}

// ===== statistics =====

/// Counters that both halves update and control reads.
///
/// Every counter is `Relaxed`, except two:
/// - the frame counter, written with Release after each block and read with
///   Acquire;
/// - the current plan, likewise.
pub(crate) struct Stats {
    frame: AtomicU64,
    current: AtomicU64,
    late_adoptions: AtomicU64,
    late_frames: AtomicU64,
    params_dropped: AtomicU64,
    silent_callbacks: AtomicU64,
    queue_full: AtomicU64,
    hold_full: AtomicU64,
    return_overflow: AtomicU64,
}

/// A snapshot of [`Stats`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    pub(crate) frame: u64,
    pub(crate) current: Option<PlanId>,
    pub(crate) late_adoptions: u64,
    pub(crate) late_frames: u64,
    pub(crate) params_dropped: u64,
    pub(crate) silent_callbacks: u64,
    pub(crate) queue_full: u64,
    pub(crate) hold_full: u64,
    pub(crate) return_overflow: u64,
}

impl Stats {
    /// All zero, with no plan current.
    pub(crate) fn new() -> Self {
        Stats {
            frame: AtomicU64::new(0),
            current: AtomicU64::new(0),
            late_adoptions: AtomicU64::new(0),
            late_frames: AtomicU64::new(0),
            params_dropped: AtomicU64::new(0),
            silent_callbacks: AtomicU64::new(0),
            queue_full: AtomicU64::new(0),
            hold_full: AtomicU64::new(0),
            return_overflow: AtomicU64::new(0),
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
        if n > 0 {
            self.params_dropped
                .fetch_add(u64::from(n), Ordering::Relaxed);
        }
    }

    /// Counts a callback that found control in charge.
    #[inline]
    pub(crate) fn add_silent(&self) {
        self.silent_callbacks.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a `set_param` refused because the queue was full.
    #[inline]
    pub(crate) fn add_queue_full(&self) {
        self.queue_full.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a `set_param` refused because the hold list was full.
    #[inline]
    pub(crate) fn add_hold_full(&self) {
        self.hold_full.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a report leaked because the return ring was full. This should
    /// never happen.
    #[inline]
    pub(crate) fn add_return_overflow(&self) {
        self.return_overflow.fetch_add(1, Ordering::Relaxed);
    }

    /// Reads every counter.
    pub(crate) fn snapshot(&self) -> Counters {
        Counters {
            frame: self.frame(),
            current: self.current(),
            late_adoptions: self.late_adoptions.load(Ordering::Relaxed),
            late_frames: self.late_frames.load(Ordering::Relaxed),
            params_dropped: self.params_dropped.load(Ordering::Relaxed),
            silent_callbacks: self.silent_callbacks.load(Ordering::Relaxed),
            queue_full: self.queue_full.load(Ordering::Relaxed),
            hold_full: self.hold_full.load(Ordering::Relaxed),
            return_overflow: self.return_overflow.load(Ordering::Relaxed),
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
    pub(crate) mailbox: Mailbox<Plan<N>>,
    pub(crate) stats: Stats,
    pub(crate) credits: HoldCredits,
    pub(crate) tables: Tables<N::State>,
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
            stats: Stats::new(),
            credits: HoldCredits::new(config.hold_capacity() as u32),
            tables: Tables::new(config),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

    const F: u32 = 4;
    const BLOCK: usize = 2;

    fn start(generation: u32, kind: StartKind, tap: u32, wait_line: u32) -> EdgeStart {
        EdgeStart {
            slot: 0,
            generation,
            kind,
            tap,
            wait_line,
        }
    }

    fn fresh(fade: bool, tap: u32, wait_line: u32) -> EdgeSlot {
        EdgeSlot::fresh(&FreshEdge {
            slot: 0,
            fade: Fade::fresh(fade, F),
            tap,
            wait_line,
        })
    }

    #[test]
    fn generations_wrap() {
        assert!(newer(1, 0));
        assert!(!newer(0, 0));
        assert!(!newer(0, 1));
        assert!(newer(0, u32::MAX));
    }

    #[test]
    fn a_fresh_edge_fades_in_then_is_steady() {
        let mut e = fresh(true, 0, NONE);
        assert!(e.prepare(|_| 0, BLOCK, F));
        assert_eq!(e.reads(), [Some((0, Gain::Ramp(Dir::In, 0))), None]);
        e.advance(F, F);
        assert_eq!(e.reads(), [Some((0, Gain::Unity)), None]);
    }

    #[test]
    fn a_fresh_edge_waits_for_its_line() {
        let mut e = fresh(true, 10, 3);
        assert!(!e.prepare(|_| 8, BLOCK, F), "ring too short for tap 10");
        assert!(!e.prepare(|_| 11, BLOCK, F), "needs tap + block");
        assert!(e.prepare(|_| 16, BLOCK, F));
        assert_eq!(e.reads(), [Some((10, Gain::Ramp(Dir::In, 0))), None]);
    }

    #[test]
    fn a_retap_waits_for_steadiness_and_growth() {
        let mut e = fresh(true, 0, NONE);
        assert!(e.apply(&start(1, StartKind::Retap, 20, 5), F));
        assert!(e.prepare(|_| 64, BLOCK, F));
        assert_eq!(e.fade.kind, FadeKind::In, "never cut into a running fade");
        e.advance(F, F);
        assert!(e.prepare(|_| 16, BLOCK, F));
        assert_eq!(e.fade.kind, FadeKind::Steady, "line not grown yet");
        assert!(e.prepare(|_| 32, BLOCK, F));
        assert_eq!(
            e.reads(),
            [
                Some((0, Gain::Ramp(Dir::Out, 0))),
                Some((20, Gain::Ramp(Dir::In, 0)))
            ]
        );
        e.advance(F, F);
        assert_eq!(e.reads(), [Some((20, Gain::Unity)), None]);
    }

    #[test]
    fn a_request_applies_once() {
        let mut e = fresh(false, 0, NONE);
        let out = start(1, StartKind::Out, 0, NONE);
        assert!(e.apply(&out, F));
        e.advance(1, F);
        assert!(!e.apply(&out, F), "a repeated request is ignored");
        assert_eq!(e.fade.pos, 1);
    }

    #[test]
    fn a_retap_during_a_fade_out_jumps_when_silent() {
        let mut e = fresh(false, 0, NONE);
        assert!(e.apply(&start(1, StartKind::Retap, 7, NONE), F));
        assert!(e.apply(&start(2, StartKind::Out, 0, NONE), F));
        assert_eq!(e.tap, 0, "still fading out at the old tap");
        assert!(e.prepare(|_| 64, BLOCK, F));
        e.advance(F, F);
        assert!(e.is_gone());
        assert_eq!(e.tap, 7);
        assert!(e.apply(&start(3, StartKind::In, 0, NONE), F));
        assert_eq!(e.reads(), [Some((7, Gain::Ramp(Dir::In, 0))), None]);
    }

    #[test]
    fn an_out_while_waiting_is_gone_at_once() {
        let mut e = fresh(true, 10, 2);
        assert!(e.apply(&start(1, StartKind::Out, 10, NONE), F));
        assert!(e.is_gone());
        assert!(!e.prepare(|_| 0, BLOCK, F));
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
    fn tables_hold_edges_and_lines() {
        let t: Tables<()> = Tables::new(&small());
        let fe = FreshEdge {
            slot: 2,
            fade: Fade::STEADY,
            tap: 3,
            wait_line: NONE,
        };
        // SAFETY: a single thread, and no plan refers to any slot (R2).
        unsafe {
            assert!(t.edge_gone(2));
            t.init_edge(&fe);
            assert!(!t.edge_gone(2));
            assert_eq!(t.with_edge(2, |e| e.tap), 3);
            let (old, grow) = t.init_line(1, vec![0.0; 8].into_boxed_slice());
            assert!(old.is_empty() && grow.is_none());
            assert_eq!(t.line_len(1), 8);
            let (ring, grow) = t.take_line(1);
            assert_eq!(ring.len(), 8);
            assert!(grow.is_none());
            assert_eq!(t.line_len(1), 0);
        }
    }

    struct Dummy;
    impl Node for Dummy {
        type State = ();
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
        s.add_hold_full();
        let c = s.snapshot();
        assert_eq!(c.frame, 256);
        assert_eq!(c.current, Some(PlanId::new(3)));
        assert_eq!((c.late_adoptions, c.late_frames), (1, 10));
        assert_eq!(c.params_dropped, 2);
        assert_eq!((c.silent_callbacks, c.queue_full, c.hold_full), (1, 1, 1));
    }
}
