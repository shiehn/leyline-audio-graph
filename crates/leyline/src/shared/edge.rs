//! The fade and tap state of one audio connection, and the planner that
//! turns it into reads for one run.
//!
//! # Three independent parts
//!
//! An edge slot holds:
//! - a **level fade**: `Steady`, `In`, `Out` or `Gone`, with its position.
//!   Under `FadePlacement::AtSource` a level request also carries a
//!   *countdown* (`delay`): the steady read sees the old level trajectory
//!   for `delay` more frames, and then the request turns it round, exactly
//!   as if the gain sat at the source before the edge's delay;
//! - a **tap crossfade** (`cross`): from an old tap down and to the new tap
//!   up, over `fade_frames`, with the raised-cosine curve;
//! - under `FreshRead::Fill`, a **fill arm** (`fill`): until the line holds
//!   the new tap's history, the edge keeps reading its old tap (0 for a
//!   fresh edge, which reads the source's buffers); from the fill frame it
//!   crossfades to the new tap.
//!
//! # The read model
//!
//! Over a run, the output is
//!
//! ```text
//! y(t) = Σ over reads r:  ( level(t − o_r) × cross_r(t) ) × x(t − k_r)
//! ```
//!
//! where `k_r` is the read's tap, and the level offset `o_r` is `k_r` under
//! `AtSource` (expressed here relative to the steady read, whose tap is the
//! request's `level_delay`) and 0 under `AtRead`. A unity factor is never
//! multiplied in: see [`Gain`].
//!
//! # Segments
//!
//! [`EdgeSlot::plan_run`] covers a run with segments, inside each of which
//! every gain is one ramp position or a constant. Interior boundaries come
//! only from discrete events:
//! - a level countdown ending, for any read;
//! - a running fade ending, when a deferred retap waits for it
//!   (`TapCrossing::AtAdoption`): the crossfade starts at that exact frame;
//! - a fill crossfade starting.
//!
//! With every option at its default there is exactly one segment, and its
//! reads are exactly version 0.2's. `plan_run` also advances the slot over
//! the run, applying the same transitions; it is the only way the slot
//! moves forward, besides [`EdgeSlot::catch_up`].
//!
//! **Sounding.** An edge *sounds* in a run when some segment reads. A `Gone`
//! edge takes no turn. A *waiting* edge (a fresh edge under `Silence` whose
//! line must grow first) is silent, and its fades do not advance. An edge
//! that is neither but reads nothing in the run (an `AtSource` countdown
//! that has not reached it yet) is silent too, but it advances.

use super::newer;
use crate::delay::Gain;
use crate::fade::{Dir, Fade, FadeKind};
use crate::plan::{EdgeStart, FreshEdge, FreshRead, NONE, StartKind};

/// Mutant: a retap reaching a fading edge under `AtAdoption` cuts the
/// running fade instead of waiting for it.
const MUTANT_BUSY_RETAP_CUTS_FADE: bool = cfg!(leyline_mutant = "busy_retap_cuts_fade");
/// Mutant: a deferred retap starts at the next run start instead of at the
/// exact frame the running fade ends.
const MUTANT_DEFERRED_RETAP_AT_RUN_START: bool =
    cfg!(leyline_mutant = "deferred_retap_at_run_start");
/// Mutant: deferred retaps are not reported for counting.
const MUTANT_RETAP_DEFERRAL_UNCOUNTED: bool = cfg!(leyline_mutant = "retap_deferral_uncounted");
/// Mutant: the fill frame is one frame late.
const MUTANT_FILL_OFF_BY_ONE: bool = cfg!(leyline_mutant = "fill_crossfade_off_by_one");
/// Mutant: the undelayed section reads the line at the new tap instead of
/// the source's signal.
const MUTANT_FILL_DIRECT_READS_LINE: bool = cfg!(leyline_mutant = "fill_direct_reads_line");
/// Mutant: `FadePlacement::AtSource` is ignored: level ramps reach every
/// read at once.
const MUTANT_SOURCE_FADE_AT_READ: bool = cfg!(leyline_mutant = "source_fade_at_read");

/// The unset catch-up frame.
pub(crate) const UNSET: u64 = u64::MAX;

/// The entries of a segment table. A run needs at most four segments when
/// `fade_frames >= max_block`; a shorter fade can end and another start
/// inside one run, and the table has room for that too.
pub(crate) const MAX_SEGMENTS: usize = 8;

/// A tap change that waits: for the edge to be idle, for a line to grow, or
/// for the edge to fall silent.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Queued {
    pub(crate) tap: u32,
    /// A line slot whose ring must hold `tap + max_block` frames first, or
    /// `NONE`.
    pub(crate) wait_line: u32,
    /// What the edge reads while its line lacks history for `tap`.
    pub(crate) fresh: FreshRead,
    /// Applied at adoption under `TapCrossing::AtAdoption`: it starts at the
    /// exact frame the edge becomes idle, inside a run if need be. Otherwise
    /// it starts at the first run start where the edge is idle.
    pub(crate) exact: bool,
}

/// A running crossfade between two taps.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cross {
    /// Frames into the crossfade.
    pub(crate) pos: u32,
    /// The outgoing tap. The incoming tap is the slot's `tap`.
    pub(crate) from: u32,
    /// It is a fill crossfade (§1.8), not a retap.
    pub(crate) fill: bool,
}

/// A fill that waits for its fill frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct FillArm {
    /// The tap read meanwhile: 0 (the source's buffers) for a fresh edge, the
    /// old tap for a retap.
    pub(crate) from: u32,
    /// A line slot that must have grown before the crossfade, or `NONE`.
    pub(crate) wait_line: u32,
    /// The arm belongs to a fresh edge.
    pub(crate) fresh: bool,
    /// It has been evaluated once. A first evaluation that finds the history
    /// already complete drops the arm: there is no undelayed section.
    pub(crate) evaluated: bool,
}

/// What [`EdgeSlot::apply`] did.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    /// The request was newer than the last applied, and applied.
    pub(crate) applied: bool,
    /// It was a tap change deferred because the edge was still fading, under
    /// `TapCrossing::AtAdoption`. Counted once, in `retaps_deferred`.
    pub(crate) deferred: bool,
}

/// One read of an edge in one segment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Read {
    /// The tap. Tap 0 reads the source's buffers when the edge has them.
    pub(crate) tap: u32,
    pub(crate) gain: Gain,
}

/// A part of a run in which every gain is one ramp position or a constant.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    /// Its first frame, within the run.
    pub(crate) off: u32,
    /// Its length in frames.
    pub(crate) len: u32,
    /// Up to two reads, in summation order.
    pub(crate) reads: [Option<Read>; 2],
}

impl Segment {
    const EMPTY: Segment = Segment {
        off: 0,
        len: 0,
        reads: [None, None],
    };
}

/// How an edge takes part in the sum of its port in a run.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Turn {
    /// Faded out: it takes no turn.
    Gone,
    /// It reads nothing in this run: waiting for its line, or before an
    /// `AtSource` countdown reaches it. It takes a `+0.0` turn under
    /// `SilentTurn::WriteZero`, and none under `Skip`.
    Silent,
    /// It reads in some segment.
    Sound,
}

/// The reads of one edge over one run.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Segments {
    pub(crate) turn: Turn,
    len: u8,
    segs: [Segment; MAX_SEGMENTS],
    /// The offset in the run at which a fill crossfade started, if one did.
    pub(crate) fill_start: Option<u32>,
}

impl Segments {
    const fn new() -> Self {
        Segments {
            turn: Turn::Silent,
            len: 0,
            segs: [Segment::EMPTY; MAX_SEGMENTS],
            fill_start: None,
        }
    }

    /// The segments, in order. Empty unless the edge is not `Gone` and not
    /// waiting.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[Segment] {
        &self.segs[..usize::from(self.len)]
    }

    fn push(&mut self, s: Segment) {
        let i = usize::from(self.len);
        debug_assert!(i < MAX_SEGMENTS, "too many segments in one run");
        if i < MAX_SEGMENTS {
            self.segs[i] = s;
            self.len += 1;
        } else if let Some(last) = self.segs.last_mut() {
            // Unreachable by the bound above; keep the frames covered.
            last.len += s.len;
        }
    }
}

/// What a run of an edge needs to know.
pub(crate) struct RunCtx<L> {
    /// Frames in the run.
    pub(crate) n: u32,
    /// Frames the edge's source line holds, counting this run's write.
    /// `u64::MAX` when the edge has no line.
    pub(crate) written: u64,
    /// A line slot's ring length.
    pub(crate) line_len: L,
    /// `max_block`.
    pub(crate) block: usize,
    /// The fade length.
    pub(crate) fl: u32,
}

impl<L: Fn(u32) -> usize> RunCtx<L> {
    /// Whether a read at `tap` may use line `line` (or `NONE`).
    #[inline]
    fn ready(&self, tap: u32, line: u32) -> bool {
        line == NONE || (self.line_len)(line) >= tap as usize + self.block
    }
}

/// `f` turned round by a level request in direction `dir`.
#[inline]
fn turn(f: Fade, dir: Dir, fl: u32) -> Fade {
    match dir {
        Dir::In => f.fade_in(fl),
        Dir::Out => f.fade_out(fl),
    }
}

/// Lowers `e` to `t` if `t` is positive and smaller.
#[inline]
fn lower(e: &mut u32, t: u32) {
    if t > 0 && t < *e {
        *e = t;
    }
}

/// The smaller of `a`, if any, and `b`.
#[inline]
fn min_opt(a: Option<u32>, b: u32) -> Option<u32> {
    Some(a.map_or(b, |x| x.min(b)))
}

/// The fade and tap state of one connection.
///
/// It lives in the edge table, so it survives plan changes. Only the runner
/// changes it, except when control initialises a fresh slot (R2).
///
/// **How a tap change is carried out**
/// - A tap is never changed while the edge sounds, except through a
///   crossfade.
/// - A retap starts only when the edge is idle (level steady, no crossfade,
///   no fill) and its line is long enough: at a run start, or under
///   `AtAdoption` at the exact frame the edge becomes idle.
/// - A retap that arrives while the edge is fading out waits in `next`, and
///   is taken as a jump once the edge is silent.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct EdgeSlot {
    /// The level fade, as the steady read sees it now.
    pub(crate) fade: Fade,
    /// A level request whose countdown is running.
    pub(crate) pending: Option<Dir>,
    /// Frames before `pending` reaches the steady read.
    pub(crate) delay: u32,
    /// The tap of the steady read for the last level request under
    /// `AtSource`, or 0.
    pub(crate) loff: u32,
    /// The tap read at full gain, or the incoming tap of a crossfade, or the
    /// target of a fill.
    pub(crate) tap: u32,
    pub(crate) cross: Option<Cross>,
    pub(crate) fill: Option<FillArm>,
    /// The last request generation applied.
    pub(crate) generation: u32,
    /// A retap waiting for the edge to be idle and its line ready.
    pub(crate) queued: Option<Queued>,
    /// A tap to jump to once the edge is silent.
    pub(crate) next: Option<Queued>,
    /// A fresh edge, or one that jumped, that stays silent until `wait_line`
    /// is long enough. Its fades do not advance meanwhile.
    pub(crate) waiting: bool,
    pub(crate) wait_line: u32,
    /// The engine frame up to which the slot has been advanced while its
    /// reader was asleep, or [`UNSET`].
    pub(crate) caught_up: u64,
}

impl EdgeSlot {
    /// An unused slot: silent.
    pub(crate) const EMPTY: EdgeSlot = EdgeSlot {
        fade: Fade::GONE,
        pending: None,
        delay: 0,
        loff: 0,
        tap: 0,
        cross: None,
        fill: None,
        generation: 0,
        queued: None,
        next: None,
        waiting: false,
        wait_line: NONE,
        caught_up: UNSET,
    };

    /// The start state of a fresh edge.
    pub(crate) fn fresh(fe: &FreshEdge) -> EdgeSlot {
        let mut e = EdgeSlot {
            fade: fe.fade,
            tap: fe.tap,
            ..EdgeSlot::EMPTY
        };
        let ld = if MUTANT_SOURCE_FADE_AT_READ {
            0
        } else {
            fe.level_delay
        };
        if fe.fade.kind == FadeKind::In && ld > 0 {
            e.fade = Fade::GONE;
            e.pending = Some(Dir::In);
            e.delay = ld;
            e.loff = ld;
        }
        if fe.fresh == FreshRead::Fill && fe.tap > 0 {
            e.fill = Some(FillArm {
                from: 0,
                wait_line: fe.wait_line,
                fresh: true,
                evaluated: false,
            });
        } else {
            e.waiting = fe.wait_line != NONE;
            e.wait_line = fe.wait_line;
        }
        e
    }

    // ----- the level part -----

    #[inline]
    fn level_steady(&self) -> bool {
        self.fade.kind == FadeKind::Steady && self.pending.is_none()
    }

    #[inline]
    fn level_out(&self) -> bool {
        self.fade.kind == FadeKind::Out || self.pending == Some(Dir::Out)
    }

    /// Whether the edge has finished fading out.
    #[inline]
    pub(crate) fn is_gone(&self) -> bool {
        self.fade.kind == FadeKind::Gone && self.pending.is_none()
    }

    /// Whether the edge is fading out, or will once its countdown ends,
    /// without having finished.
    #[inline]
    pub(crate) fn is_fading_out(&self) -> bool {
        self.level_out() && !self.is_gone()
    }

    /// Whether anything is running: a level fade or countdown, a crossfade,
    /// or a fill.
    #[inline]
    fn busy(&self) -> bool {
        !self.level_steady() || self.cross.is_some() || self.fill.is_some()
    }

    /// Applies a level request in direction `dir`, with countdown `ld`.
    /// A countdown still running is applied first.
    fn level_request(&mut self, dir: Dir, ld: u32, fl: u32) {
        if let Some(p) = self.pending.take() {
            self.fade = turn(self.fade, p, fl);
            self.delay = 0;
        }
        let ld = if MUTANT_SOURCE_FADE_AT_READ { 0 } else { ld };
        if ld > 0 && fl > 0 {
            self.pending = Some(dir);
            self.delay = ld;
            self.loff = ld;
        } else {
            self.fade = turn(self.fade, dir, fl);
            self.loff = 0;
        }
    }

    /// The level as a read `delta` frames ahead of the steady read sees it.
    fn level_view(&self, delta: u32, fl: u32) -> Fade {
        let mut f = self.fade;
        match self.pending {
            Some(p) if delta >= self.delay => {
                f.advance(self.delay, fl);
                f = turn(f, p, fl);
                f.advance(delta - self.delay, fl);
            }
            _ => f.advance(delta, fl),
        }
        f
    }

    /// Advances the level by `len` frames, ending a countdown on the way.
    fn advance_level(&mut self, len: u32, fl: u32) {
        match self.pending {
            Some(p) if len >= self.delay => {
                let d = self.delay;
                self.fade.advance(d, fl);
                self.fade = turn(self.fade, p, fl);
                self.pending = None;
                self.delay = 0;
                self.fade.advance(len - d, fl);
            }
            Some(_) => {
                self.fade.advance(len, fl);
                self.delay -= len;
            }
            None => self.fade.advance(len, fl),
        }
    }

    /// Frames until the edge is idle, or `None` if that time is not known
    /// (a fill waits for its frame) or never comes (a fade-out).
    fn until_idle(&self, fl: u32) -> Option<u32> {
        if self.fill.is_some() {
            return None;
        }
        let (f, t0) = match self.pending {
            Some(p) => {
                let mut f = self.fade;
                f.advance(self.delay, fl);
                (turn(f, p, fl), self.delay)
            }
            None => (self.fade, 0),
        };
        let tl = match f.kind {
            FadeKind::Steady => t0,
            FadeKind::In => t0 + fl.saturating_sub(f.pos),
            _ => return None,
        };
        let tc = self.cross.map_or(0, |c| fl.saturating_sub(c.pos));
        Some(tl.max(tc))
    }

    /// Frames until the nearest end of a running countdown, level ramp or
    /// crossfade, at least 1, or `None` if none runs.
    fn ramp_left(&self, fl: u32) -> Option<u32> {
        let mut t: Option<u32> = None;
        if self.pending.is_some() {
            t = min_opt(t, self.delay);
        }
        if matches!(self.fade.kind, FadeKind::In | FadeKind::Out) {
            t = min_opt(t, fl.saturating_sub(self.fade.pos));
        }
        if let Some(c) = self.cross {
            t = min_opt(t, fl.saturating_sub(c.pos));
        }
        t.map(|x| x.max(1))
    }

    // ----- taps -----

    /// Moves to `q.tap` at once. Call this only while the edge is silent.
    fn jump(&mut self, q: Queued) {
        self.tap = q.tap;
        self.cross = None;
        self.fill = None;
        if q.fresh == FreshRead::Fill && q.tap > 0 {
            self.waiting = false;
            self.wait_line = NONE;
            self.fill = Some(FillArm {
                from: 0,
                wait_line: q.wait_line,
                fresh: true,
                evaluated: false,
            });
        } else {
            self.waiting = q.wait_line != NONE;
            self.wait_line = q.wait_line;
        }
    }

    /// Clears what a silent edge no longer needs, and takes a waiting jump.
    fn on_gone(&mut self) {
        self.cross = None;
        self.fill = None;
        if let Some(q) = self.next.take() {
            self.jump(q);
        }
    }

    /// Applies request `s`, if it is newer than the last one applied.
    ///
    /// `fl` is the fade length. `exact` is set under
    /// `TapCrossing::AtAdoption`: a retap then starts at the exact frame the
    /// edge becomes idle, and one that has to wait is reported deferred.
    pub(crate) fn apply(&mut self, s: &EdgeStart, fl: u32, exact: bool) -> Applied {
        if !newer(s.generation, self.generation) {
            return Applied {
                applied: false,
                deferred: false,
            };
        }
        self.generation = s.generation;
        let mut deferred = false;
        match s.kind {
            StartKind::In => {
                if self.is_gone() {
                    if let Some(q) = self.next.take() {
                        self.jump(q);
                    }
                } else if let Some(q) = self.next.take() {
                    // Turning round in a fade-out: the old tap is still
                    // audible, so the move becomes a retap.
                    self.queued = Some(q);
                }
                self.level_request(Dir::In, s.level_delay, fl);
            }
            StartKind::Out => {
                if let Some(q) = self.queued.take() {
                    self.next = Some(q);
                }
                if self.waiting {
                    // The edge never sounded. It is gone at once.
                    self.waiting = false;
                    self.wait_line = NONE;
                    self.fade = Fade::GONE;
                    self.pending = None;
                    self.delay = 0;
                } else {
                    if self.cross.is_some_and(|c| !c.fill) {
                        // A retap is cut: its old tap is dropped, and the new
                        // one fades out from full gain.
                        self.cross = None;
                    }
                    self.level_request(Dir::Out, s.level_delay, fl);
                }
                if self.is_gone() {
                    self.on_gone();
                }
            }
            StartKind::Retap => {
                let q = Queued {
                    tap: s.tap,
                    wait_line: s.wait_line,
                    fresh: s.fresh,
                    exact,
                };
                if self.waiting || self.is_gone() {
                    self.queued = None;
                    self.next = None;
                    self.jump(q);
                } else if self.level_out() {
                    deferred = exact;
                    self.queued = None;
                    self.next = Some(q);
                } else {
                    deferred = exact && self.busy();
                    self.next = None;
                    self.queued = Some(q);
                }
            }
        }
        Applied {
            applied: true,
            deferred: deferred && !MUTANT_RETAP_DEFERRAL_UNCOUNTED,
        }
    }

    /// Starts queued retap `q` at offset `off` of the run.
    fn start_retap<L: Fn(u32) -> usize>(
        &mut self,
        q: Queued,
        off: u32,
        cx: &RunCtx<L>,
        fill_at: &mut Option<u32>,
        out: &mut Segments,
    ) {
        if q.fresh == FreshRead::Fill && q.tap > 0 && cx.fl > 0 {
            let from = self.tap;
            self.tap = q.tap;
            self.fill = Some(FillArm {
                from,
                wait_line: q.wait_line,
                fresh: false,
                evaluated: false,
            });
            let ready = cx.ready(self.tap, q.wait_line);
            self.eval_fill(off, cx, ready, fill_at, out);
        } else if cx.fl == 0 {
            self.tap = q.tap;
        } else {
            self.cross = Some(Cross {
                pos: 0,
                from: self.tap,
                fill: false,
            });
            self.tap = q.tap;
        }
    }

    /// Starts the queued retap at `off` if it may start there.
    fn fire_queued<L: Fn(u32) -> usize>(
        &mut self,
        off: u32,
        cx: &RunCtx<L>,
        fill_at: &mut Option<u32>,
        out: &mut Segments,
    ) {
        let Some(q) = self.queued else {
            return;
        };
        let exact_now = q.exact && !MUTANT_DEFERRED_RETAP_AT_RUN_START;
        if off > 0 && !exact_now {
            return;
        }
        if self.busy() {
            if q.exact && MUTANT_BUSY_RETAP_CUTS_FADE && off == 0 && !self.level_out() {
                self.fade = Fade::STEADY;
                self.pending = None;
                self.delay = 0;
                self.cross = None;
                self.fill = None;
            } else {
                return;
            }
        }
        if !cx.ready(q.tap, q.wait_line) {
            return;
        }
        self.queued = None;
        self.start_retap(q, off, cx, fill_at, out);
    }

    /// Evaluates the fill arm at offset `off`: starts the fill crossfade if
    /// the fill frame has come, schedules it if it falls later in this run,
    /// or drops the arm if a first evaluation finds the history complete.
    fn eval_fill<L: Fn(u32) -> usize>(
        &mut self,
        off: u32,
        cx: &RunCtx<L>,
        ready: bool,
        fill_at: &mut Option<u32>,
        out: &mut Segments,
    ) {
        let Some(mut a) = self.fill else {
            return;
        };
        let first = !a.evaluated;
        a.evaluated = true;
        self.fill = Some(a);
        *fill_at = None;
        if !ready {
            return;
        }
        let mut k = (u64::from(self.tap) + u64::from(cx.n)).saturating_sub(cx.written);
        if MUTANT_FILL_OFF_BY_ONE {
            k += 1;
        }
        let k = u32::try_from(k).unwrap_or(u32::MAX);
        if first && k <= off {
            // The history is already there: no undelayed section.
            self.fill = None;
            if !a.fresh && cx.fl > 0 {
                self.cross = Some(Cross {
                    pos: 0,
                    from: a.from,
                    fill: false,
                });
            }
            return;
        }
        if k <= off {
            self.start_fill(off, cx.fl, out);
        } else if k < cx.n {
            *fill_at = Some(k);
        }
    }

    /// Starts the fill crossfade at offset `off`.
    fn start_fill(&mut self, off: u32, fl: u32, out: &mut Segments) {
        let Some(a) = self.fill.take() else {
            return;
        };
        if fl == 0 {
            return;
        }
        self.cross = Some(Cross {
            pos: 0,
            from: a.from,
            fill: true,
        });
        out.fill_start = Some(off);
    }

    // ----- reads -----

    /// The taps the current state reads, in summation order.
    fn read_taps(&self) -> [Option<u32>; 2] {
        if let Some(a) = self.fill {
            [Some(a.from), None]
        } else if let Some(c) = self.cross {
            [Some(c.from), Some(self.tap)]
        } else {
            [Some(self.tap), None]
        }
    }

    /// The offset of a read at `tap` ahead of the steady read.
    #[inline]
    fn delta(&self, tap: u32) -> u32 {
        if self.loff > 0 {
            self.loff.saturating_sub(tap)
        } else {
            0
        }
    }

    /// One read at `tap` with crossfade factor `cross`, or `None` if its
    /// level is gone.
    fn read(&self, tap: u32, cross: Option<(Dir, u32)>, fl: u32) -> Option<Read> {
        let v = self.level_view(self.delta(tap), fl);
        let level = match v.kind {
            FadeKind::Steady => None,
            FadeKind::In => Some((Dir::In, v.pos)),
            FadeKind::Out => Some((Dir::Out, v.pos)),
            FadeKind::Gone => return None,
        };
        let gain = match (level, cross) {
            (None, None) => Gain::Unity,
            (Some((d, p)), None) | (None, Some((d, p))) => Gain::Ramp(d, p),
            (Some((a, pa)), Some((b, pb))) => Gain::Product(a, pa, b, pb),
        };
        Some(Read { tap, gain })
    }

    /// What the current state reads.
    fn reads(&self, fl: u32) -> [Option<Read>; 2] {
        if let Some(a) = self.fill {
            let tap = if MUTANT_FILL_DIRECT_READS_LINE {
                self.tap
            } else {
                a.from
            };
            [self.read(tap, None, fl), None]
        } else if let Some(c) = self.cross {
            [
                self.read(c.from, Some((Dir::Out, c.pos)), fl),
                self.read(self.tap, Some((Dir::In, c.pos)), fl),
            ]
        } else {
            [self.read(self.tap, None, fl), None]
        }
    }

    /// Frames from `off` to the next discrete event, at most `n - off`.
    fn next_event(&self, off: u32, n: u32, fill_at: Option<u32>, fl: u32) -> u32 {
        let mut e = n - off;
        if self.pending.is_some() {
            lower(&mut e, self.delay);
            for tap in self.read_taps().into_iter().flatten() {
                let d = self.delta(tap);
                if d > 0 && self.delay > d {
                    lower(&mut e, self.delay - d);
                }
            }
        }
        if let Some(k) = fill_at
            && k > off
        {
            lower(&mut e, k - off);
        }
        if self.queued.is_some_and(|q| q.exact)
            && !MUTANT_DEFERRED_RETAP_AT_RUN_START
            && let Some(t) = self.until_idle(fl)
        {
            lower(&mut e, t);
        }
        e
    }

    /// Advances every part by `len` frames.
    fn step(&mut self, len: u32, fl: u32) {
        self.advance_level(len, fl);
        if let Some(c) = self.cross.as_mut() {
            c.pos = c.pos.saturating_add(len);
            if c.pos >= fl {
                self.cross = None;
            }
        }
        if self.is_gone() {
            self.on_gone();
        }
    }

    /// Plans one run and advances the slot over it.
    ///
    /// Call it once per run in which the edge's reader runs, after the
    /// source has written the run. It ends a wait whose line is now long
    /// enough, starts a queued retap or a fill when it may, and covers the
    /// run with segments. A `Gone` or waiting edge is returned without
    /// segments, and is not advanced.
    pub(crate) fn plan_run<L: Fn(u32) -> usize>(&mut self, cx: &RunCtx<L>) -> Segments {
        let mut out = Segments::new();
        if self.is_gone() {
            out.turn = Turn::Gone;
            return out;
        }
        if self.waiting {
            if !cx.ready(self.tap, self.wait_line) {
                return out;
            }
            self.waiting = false;
            self.wait_line = NONE;
        }
        let n = cx.n;
        let mut fill_at: Option<u32> = None;
        if let Some(a) = self.fill {
            let ready = cx.ready(self.tap, a.wait_line);
            self.eval_fill(0, cx, ready, &mut fill_at, &mut out);
        }
        let mut off = 0;
        let mut sound = false;
        while off < n {
            if fill_at == Some(off) {
                fill_at = None;
                self.start_fill(off, cx.fl, &mut out);
            }
            self.fire_queued(off, cx, &mut fill_at, &mut out);
            let reads = self.reads(cx.fl);
            sound |= reads.iter().any(Option::is_some);
            let len = self.next_event(off, n, fill_at, cx.fl);
            out.push(Segment { off, len, reads });
            self.step(len, cx.fl);
            off += len;
        }
        out.turn = if sound { Turn::Sound } else { Turn::Silent };
        out
    }

    /// Whether nothing could change by advancing: gone, or steady and idle
    /// with nothing queued or waiting.
    fn settled(&self) -> bool {
        self.is_gone()
            || (!self.busy() && self.queued.is_none() && self.next.is_none() && !self.waiting)
    }

    /// Advances the slot to engine frame `to` while its reader was asleep.
    ///
    /// It takes at most four steps. Each is a [`plan_run`](Self::plan_run)
    /// that ends at the nearest end of a running countdown, level ramp or
    /// crossfade, or at `to` if none runs (design §1.2, rule 4). So a retap
    /// that waits for a fade to end starts at the next step's start. It
    /// stops early once the edge is settled or waiting. Each step sees the
    /// line's `written` count as of its own end: `written` is the count at
    /// `to`, less the frames left after the step. Fades therefore end no
    /// later than control's bounds, which count rendered frames. Then
    /// `caught_up = to`. A slot whose catch-up frame is unset is only given
    /// `to`.
    pub(crate) fn catch_up<L: Fn(u32) -> usize>(
        &mut self,
        to: u64,
        written: u64,
        line_len: L,
        block: usize,
        fl: u32,
    ) {
        if self.caught_up != UNSET && to > self.caught_up {
            let mut left = to - self.caught_up;
            for _ in 0..4 {
                if left == 0 || self.settled() {
                    break;
                }
                let span = u32::try_from(left).unwrap_or(u32::MAX);
                let n = self.ramp_left(fl).map_or(span, |r| r.min(span));
                let after = left - u64::from(n);
                let at = if written == u64::MAX {
                    written
                } else {
                    written.saturating_sub(after)
                };
                let cx = RunCtx {
                    n,
                    written: at,
                    line_len: &line_len,
                    block,
                    fl,
                };
                let was_waiting = self.waiting;
                let segs = self.plan_run(&cx);
                if segs.turn == Turn::Gone || (was_waiting && self.waiting) {
                    break;
                }
                left = after;
            }
        }
        if self.caught_up == UNSET || to > self.caught_up {
            self.caught_up = to;
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    const F: u32 = 4;
    const BLOCK: usize = 2;

    fn start(generation: u32, kind: StartKind, tap: u32, wait_line: u32) -> EdgeStart {
        EdgeStart {
            slot: 0,
            generation,
            kind,
            tap,
            wait_line,
            dest_slot: NONE,
            level_delay: 0,
            fresh: FreshRead::Silence,
        }
    }

    fn edge(fade: bool, tap: u32, wait_line: u32, level_delay: u32, fresh: FreshRead) -> EdgeSlot {
        EdgeSlot::fresh(&FreshEdge {
            slot: 0,
            fade: Fade::fresh(fade, F),
            tap,
            wait_line,
            level_delay,
            fresh,
        })
    }

    fn fresh(fade: bool, tap: u32, wait_line: u32) -> EdgeSlot {
        edge(fade, tap, wait_line, 0, FreshRead::Silence)
    }

    fn cx(n: u32, written: u64, len: usize) -> RunCtx<impl Fn(u32) -> usize> {
        RunCtx {
            n,
            written,
            line_len: move |_| len,
            block: BLOCK,
            fl: F,
        }
    }

    fn read(tap: u32, gain: Gain) -> Option<Read> {
        Some(Read { tap, gain })
    }

    fn one(segs: &Segments) -> [Option<Read>; 2] {
        assert_eq!(segs.as_slice().len(), 1, "{segs:?}");
        segs.as_slice()[0].reads
    }

    #[test]
    fn a_fresh_edge_fades_in_then_is_steady() {
        let mut e = fresh(true, 0, NONE);
        let s = e.plan_run(&cx(F, 0, 0));
        assert_eq!(s.turn, Turn::Sound);
        assert_eq!(one(&s), [read(0, Gain::Ramp(Dir::In, 0)), None]);
        let s = e.plan_run(&cx(F, 0, 0));
        assert_eq!(one(&s), [read(0, Gain::Unity), None]);
    }

    #[test]
    fn a_fresh_edge_waits_for_its_line() {
        let mut e = fresh(true, 10, 3);
        assert_eq!(e.plan_run(&cx(F, 0, 8)).turn, Turn::Silent);
        assert_eq!(
            e.plan_run(&cx(F, 0, 11)).turn,
            Turn::Silent,
            "needs tap + block"
        );
        assert_eq!(e.fade, Fade::fresh(true, F), "a waiting fade does not move");
        let s = e.plan_run(&cx(F, 0, 16));
        assert_eq!(one(&s), [read(10, Gain::Ramp(Dir::In, 0)), None]);
    }

    #[test]
    fn a_retap_waits_for_steadiness_and_growth() {
        let mut e = fresh(true, 0, NONE);
        let a = e.apply(&start(1, StartKind::Retap, 20, 5), F, false);
        assert_eq!(
            a,
            Applied {
                applied: true,
                deferred: false
            }
        );
        let s = e.plan_run(&cx(F, 0, 64));
        assert_eq!(
            one(&s),
            [read(0, Gain::Ramp(Dir::In, 0)), None],
            "never cut"
        );
        let s = e.plan_run(&cx(F, 0, 16));
        assert_eq!(one(&s), [read(0, Gain::Unity), None], "line not grown yet");
        let s = e.plan_run(&cx(F, 0, 32));
        assert_eq!(
            one(&s),
            [
                read(0, Gain::Ramp(Dir::Out, 0)),
                read(20, Gain::Ramp(Dir::In, 0))
            ]
        );
        let s = e.plan_run(&cx(F, 0, 32));
        assert_eq!(one(&s), [read(20, Gain::Unity), None]);
    }

    #[test]
    fn a_request_applies_once() {
        let mut e = fresh(false, 0, NONE);
        let out = start(1, StartKind::Out, 0, NONE);
        assert!(e.apply(&out, F, false).applied);
        let _ = e.plan_run(&cx(1, 0, 0));
        assert!(
            !e.apply(&out, F, false).applied,
            "a repeated request is ignored"
        );
        assert_eq!(e.fade.pos, 1);
    }

    #[test]
    fn a_retap_during_a_fade_out_jumps_when_silent() {
        let mut e = fresh(false, 0, NONE);
        assert!(
            e.apply(&start(1, StartKind::Retap, 7, NONE), F, false)
                .applied
        );
        assert!(
            e.apply(&start(2, StartKind::Out, 0, NONE), F, false)
                .applied
        );
        assert_eq!(e.tap, 0, "still fading out at the old tap");
        let s = e.plan_run(&cx(F, 0, 64));
        assert_eq!(one(&s), [read(0, Gain::Ramp(Dir::Out, 0)), None]);
        assert!(e.is_gone());
        assert_eq!(e.tap, 7);
        assert!(e.apply(&start(3, StartKind::In, 0, NONE), F, false).applied);
        let s = e.plan_run(&cx(F, 0, 64));
        assert_eq!(one(&s), [read(7, Gain::Ramp(Dir::In, 0)), None]);
    }

    #[test]
    fn an_out_while_waiting_is_gone_at_once() {
        let mut e = fresh(true, 10, 2);
        assert!(
            e.apply(&start(1, StartKind::Out, 10, NONE), F, false)
                .applied
        );
        assert!(e.is_gone());
        assert_eq!(e.plan_run(&cx(F, 0, 0)).turn, Turn::Gone);
    }

    #[test]
    fn a_source_fade_reaches_the_steady_read_a_tap_later() {
        let mut e = edge(true, 3, NONE, 3, FreshRead::Silence);
        assert!(!e.is_gone());
        let s = e.plan_run(&cx(8, 8, 64));
        assert_eq!(s.turn, Turn::Sound);
        let segs = s.as_slice();
        assert_eq!(segs.len(), 2);
        assert_eq!(
            (segs[0].off, segs[0].len, segs[0].reads),
            (0, 3, [None, None])
        );
        assert_eq!(
            (segs[1].off, segs[1].len, segs[1].reads),
            (3, 5, [read(3, Gain::Ramp(Dir::In, 0)), None])
        );
        assert!(e.level_steady());
    }

    #[test]
    fn a_source_fade_out_lives_longer_by_the_tap() {
        let mut e = fresh(false, 6, NONE);
        let mut out = start(1, StartKind::Out, 0, NONE);
        out.level_delay = 6;
        assert!(e.apply(&out, F, false).applied);
        assert!(e.is_fading_out());
        let _ = e.plan_run(&cx(6, 6, 64));
        assert!(!e.is_gone(), "the countdown");
        let _ = e.plan_run(&cx(3, 9, 64));
        assert!(!e.is_gone());
        let _ = e.plan_run(&cx(1, 10, 64));
        assert!(e.is_gone(), "tap + fade frames after the request");
    }

    #[test]
    fn a_fresh_fill_edge_is_direct_then_crossfades_at_the_fill_frame() {
        let mut e = edge(false, 4, NONE, 0, FreshRead::Fill);
        // The line holds 4 frames after this run: tap 4 is valid from frame 4.
        let s = e.plan_run(&cx(4, 4, 64));
        assert_eq!(one(&s), [read(0, Gain::Unity), None]);
        assert_eq!(s.fill_start, None);
        // Now it holds 6: the fill frame is 2 frames into this run.
        let s = e.plan_run(&cx(4, 6, 64));
        let segs = s.as_slice();
        assert_eq!(segs.len(), 2);
        assert_eq!(
            (segs[0].off, segs[0].reads),
            (0, [read(0, Gain::Unity), None])
        );
        assert_eq!(
            (segs[1].off, segs[1].reads),
            (
                2,
                [
                    read(0, Gain::Ramp(Dir::Out, 0)),
                    read(4, Gain::Ramp(Dir::In, 0))
                ]
            )
        );
        assert_eq!(s.fill_start, Some(2));
        let s = e.plan_run(&cx(4, 10, 64));
        assert_eq!(
            s.as_slice()[0].reads,
            [
                read(0, Gain::Ramp(Dir::Out, 2)),
                read(4, Gain::Ramp(Dir::In, 2))
            ]
        );
        let s = e.plan_run(&cx(4, 14, 64));
        assert_eq!(one(&s), [read(4, Gain::Unity), None]);
    }

    #[test]
    fn a_fill_with_full_history_reads_its_tap_at_once() {
        let mut e = edge(false, 4, NONE, 0, FreshRead::Fill);
        let s = e.plan_run(&cx(4, 100, 64));
        assert_eq!(one(&s), [read(4, Gain::Unity), None]);
        assert_eq!(s.fill_start, None);
    }

    #[test]
    fn a_fill_and_a_fade_in_multiply() {
        let mut e = edge(true, 2, NONE, 0, FreshRead::Fill);
        let s = e.plan_run(&cx(4, 4, 64));
        assert_eq!(
            s.as_slice()[0].reads,
            [read(0, Gain::Ramp(Dir::In, 0)), None]
        );
        let segs = s.as_slice();
        assert_eq!(
            segs[1].reads,
            [
                read(0, Gain::Product(Dir::In, 2, Dir::Out, 0)),
                read(2, Gain::Product(Dir::In, 2, Dir::In, 0))
            ]
        );
    }

    #[test]
    fn a_deferred_retap_starts_at_the_exact_frame_the_fade_ends() {
        let mut e = fresh(true, 0, NONE);
        let a = e.apply(&start(1, StartKind::Retap, 5, NONE), F, true);
        assert_eq!(
            a,
            Applied {
                applied: true,
                deferred: true
            }
        );
        let s = e.plan_run(&cx(8, 8, 64));
        let segs = s.as_slice();
        assert_eq!(segs.len(), 2);
        assert_eq!(
            (segs[0].off, segs[0].len, segs[0].reads),
            (0, 4, [read(0, Gain::Ramp(Dir::In, 0)), None])
        );
        assert_eq!(
            (segs[1].off, segs[1].reads),
            (
                4,
                [
                    read(0, Gain::Ramp(Dir::Out, 0)),
                    read(5, Gain::Ramp(Dir::In, 0))
                ]
            )
        );
    }

    #[test]
    fn a_retap_on_an_idle_edge_is_not_deferred() {
        let mut e = fresh(false, 0, NONE);
        let a = e.apply(&start(1, StartKind::Retap, 5, NONE), F, true);
        assert_eq!(
            a,
            Applied {
                applied: true,
                deferred: false
            }
        );
        let s = e.plan_run(&cx(4, 4, 64));
        assert_eq!(
            one(&s),
            [
                read(0, Gain::Ramp(Dir::Out, 0)),
                read(5, Gain::Ramp(Dir::In, 0))
            ]
        );
    }

    #[test]
    fn a_fill_retap_keeps_its_old_tap_until_the_fill_frame() {
        let mut e = fresh(false, 3, NONE);
        let mut r = start(1, StartKind::Retap, 9, NONE);
        r.fresh = FreshRead::Fill;
        assert!(e.apply(&r, F, false).applied);
        // The line holds 10 frames: tap 9 over a 4-frame run needs 13.
        let s = e.plan_run(&cx(4, 10, 64));
        let segs = s.as_slice();
        assert_eq!(
            (segs[0].off, segs[0].reads),
            (0, [read(3, Gain::Unity), None])
        );
        assert_eq!(
            (segs[1].off, segs[1].reads),
            (
                3,
                [
                    read(3, Gain::Ramp(Dir::Out, 0)),
                    read(9, Gain::Ramp(Dir::In, 0))
                ]
            )
        );
        assert_eq!(s.fill_start, Some(3));
    }

    #[test]
    fn an_out_during_a_fill_keeps_the_crossfade_and_clears_it_when_gone() {
        let mut e = edge(false, 4, NONE, 0, FreshRead::Fill);
        let _ = e.plan_run(&cx(4, 4, 64));
        assert!(
            e.apply(&start(1, StartKind::Out, 0, NONE), F, false)
                .applied
        );
        let s = e.plan_run(&cx(4, 6, 64));
        assert_eq!(
            s.as_slice()[1].reads,
            [
                read(0, Gain::Product(Dir::Out, 2, Dir::Out, 0)),
                read(4, Gain::Product(Dir::Out, 2, Dir::In, 0))
            ]
        );
        assert!(e.is_gone());
        assert_eq!((e.tap, e.cross, e.fill), (4, None, None));
    }

    #[test]
    fn catch_up_ends_fades_and_starts_queued_retaps() {
        let mut e = fresh(true, 0, NONE);
        e.catch_up(50, 0, |_| 64, BLOCK, F);
        assert_eq!(e.caught_up, 50, "an unset frame is only set");
        assert_eq!(e.fade.kind, FadeKind::In);
        assert!(
            e.apply(&start(1, StartKind::Retap, 8, NONE), F, false)
                .applied
        );
        e.catch_up(52, 0, |_| 64, BLOCK, F);
        assert_eq!(
            e.fade,
            Fade {
                kind: FadeKind::In,
                pos: 2
            },
            "the fade-in counts from 50: 2 of its 4 frames have passed"
        );
        // 52 -> 60: a 2-frame step ends the fade, then a 6-frame step starts
        // the retap at its start, and the 4-frame crossfade ends inside it.
        e.catch_up(60, 0, |_| 64, BLOCK, F);
        assert_eq!(e.fade, Fade::STEADY, "the fade-in ended while unheard");
        assert_eq!((e.tap, e.cross, e.queued), (8, None, None));
        assert_eq!(e.caught_up, 60);
    }

    #[test]
    fn a_waiting_edge_is_not_caught_up_past_its_wait() {
        let mut e = fresh(true, 10, 3);
        e.caught_up = 0;
        e.catch_up(100, 0, |_| 0, BLOCK, F);
        assert_eq!(e.fade, Fade::fresh(true, F));
        assert!(e.waiting);
        assert_eq!(e.caught_up, 100);
    }
}
