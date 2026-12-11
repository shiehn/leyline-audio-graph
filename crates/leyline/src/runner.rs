//! The block: everything the audio thread does in one call.
//!
//! # One call of `process`
//!
//! 1. **Zero every application output** for the call's frames.
//! 2. **Pop messages from control** into the private inbox. This comes
//!    before step 3, so a message sent after a publish is judged against
//!    that plan.
//! 3. **Take from the mailbox.** A plan already waiting is retired. Under
//!    `TapCrossing::AtAdoption`, the taken plan's growths start now. Under
//!    `FreshLine::Prefill`, its prefill table is mapped onto the running
//!    plan.
//! 4. **Cut the call into chunks** of at most `max_block` frames. For each
//!    chunk:
//!    1. under `AtAdoption`, take one growth step on every line of every
//!       plan held, then find the adoption point, which waits for complete
//!       growth; under `Settle`, find the adoption point, adopt at 0 if that
//!       is the point, then step the running plan's growths;
//!    2. route the collected messages into the timed-send store, the
//!       retractions and the seek ring;
//!    3. cut the chunk into runs: at the adoption point, and, when the
//!       running plan has groups and `Config::gate_period` is `Some(p)`, at
//!       multiples of `p`;
//!    4. for each run: decide the groups if it starts at a decision point,
//!       resume what must resume, run the ops (skipping suspended segments
//!       and writing their boundary silence), and write the prefilled lines;
//!    5. end the chunk: retire seek markers every op is past, give credits
//!       back, and add the chunk's counts to the statistics.
//! 5. **Publish the engine frame.**
//!
//! # Adoption
//!
//! Besides growths, edge requests and ring requests, an adoption:
//! - records `adopted_at`, the frame it actually happened, for every op and
//!   gate of the plan;
//! - counts prefilled lines that were short;
//! - discards the items still in the rings of event connections the new
//!   plan drops, and records the edit resets (see `events.rs`);
//! - sets each event connection's tap;
//! - fixes the frames of `Now` sends that waited for it, and drops the sends
//!   it shows gone;
//! - carries the groups across (`groups.rs`): wakes on membership changes,
//!   resumes, and catch-up of edges into asleep readers before their
//!   requests apply.
//! - starts each inheriting replacement from the older instance that the
//!   plan it replaces runs (`Node::adopt_from`), once, and releases that
//!   instance to control with the ghost message: the runner never touches
//!   its state again, and never drops it.
//!
//! Last of all, it calls the host's `on_adopt`: the older plan has rendered
//! every frame before the adoption, and no gate or op of the new plan has
//! run. A call adopts one plan at most, so it calls `on_adopt` at most once.
//!
//! The event half lives in `events.rs`, the groups in `groups.rs`, and the
//! segmented mixing and prefill writes in `mix.rs`.
//!
//! # Parameter values at a frame (version 0.5)
//!
//! - **Carried values.** At the end of an adoption, each value the plan
//!   carries goes into its instance's records, at the adoption frame. The
//!   groups that the plan wakes have resumed by then, so older changes never
//!   land on top.
//! - **Values queued on the audio thread** come with the call. Those of the
//!   plan running at the call's first frame are loaded there; those of the
//!   plan the call adopts, at its adoption. A call adopts one plan at most.
//!   For each run:
//!   1. before the groups are decided, the values at the run's first frame go
//!      into the records, so gates and nodes see them through `param()`;
//!   2. once the groups are decided, the values of instances that stay asleep
//!      go into their records, after control's changes due by then;
//!   3. every other value is delivered among its op's parameter events, after
//!      control's at the same frame, and recorded after the run like them.
//!
//!   What a call did not apply is discarded, and counted before the engine
//!   frame is published.
//!
//! Only live nodes can be named, so neither kind of value ever reaches a
//! ghost.
//!
//! # Safety
//!
//! Every access to the shared tables is made with the *runner role*. Each
//! access cites rule R1 of `shared.rs`: a plan the runner holds (running or
//! scheduled) refers to the slot. The audio buffer views rest on
//! `Plan::validate`, and so do the event views: the regions an op writes are
//! disjoint from each other and from every region it reads.

mod events;
mod groups;
mod mix;

use core::cell::Cell;
use core::mem::MaybeUninit;

use self::mix::PrefillEntry;
use crate::audio::{Adoption, Io, Processed, QueuedParam};
use crate::config::{Config, ParamVisibility, SilentTurn, TapCrossing};
use crate::control::DeliveryStats;
use crate::event::{EventIn, EventInputs, EventOutputs, InSpan, OutCursor, PushTally, ResetCause};
use crate::fade::{Fade, FadeTable};
use crate::ids::{ParamIndex, PlanId};
use crate::node::Node;
use crate::params::{
    Call, Chunk, Lookup, ParamRecords, Pipeline, Window, apply_events, apply_run_start,
};
use crate::plan::{
    Edge, EventEdge, EventFeed, EventInPort, EventOutPort, Handed, InKind, InPort, NONE, Op,
    OpIndex, OutPort, Plan, PrefillSource, RingKind, Watch, When,
};
use crate::process::{Arena, ParamEvent, Process, ProcessParts};
use crate::shared::{
    Core, EdgeSlot, EventSlot, Report, Reporter, SlotData, SlotParts, Stats, Tables, newer,
};
use crate::sync::UnsafeCell;

/// Mutant: hand a retired plan back before the runner's last access to its slots.
const MUTANT_RETIRE_PUSH_EARLY: bool = cfg!(leyline_mutant = "retire_push_early");
/// Mutant: report a released ghost before the runner's last access to its state.
const MUTANT_GHOST_DONE_EARLY: bool = cfg!(leyline_mutant = "ghost_done_early");
/// Mutant: a detach takes the ring out even while it holds events, which are
/// lost with it.
const MUTANT_DETACH_NONEMPTY: bool = cfg!(leyline_mutant = "event_ring_detach_nonempty");
/// Mutant: a ring handed back by a ring request is freed on the audio thread.
const MUTANT_RING_DROPPED_ON_AUDIO: bool = cfg!(leyline_mutant = "event_ring_dropped_on_audio");
/// Mutant: with `gate_period: None`, groups are decided only at the start of
/// a call, not at every run start.
const MUTANT_GATE_DECIDES_PER_BLOCK: bool = cfg!(leyline_mutant = "gate_decides_per_block");
/// Mutant: runs are not cut at multiples of the gate period.
const MUTANT_GATE_GRID_UNSPLIT: bool = cfg!(leyline_mutant = "gate_grid_unsplit");
/// Mutant: a plan adopted inside a block is not decided at its adoption
/// frame.
const MUTANT_SPLIT_RUN_NOT_REDECIDED: bool = cfg!(leyline_mutant = "split_run_not_redecided");
/// Mutant: a plan without groups is cut on the gate grid too.
const MUTANT_GROUPLESS_SUSPENDABLE: bool = cfg!(leyline_mutant = "groupless_suspendable");
/// Mutant: the members of a suspended group run anyway.
const MUTANT_SUSPENDED_MEMBER_PROCESSED: bool = cfg!(leyline_mutant = "suspended_member_processed");
/// Mutant: every suspended run walks the group's members, asking each
/// whether it is silent.
const MUTANT_SUSPENDED_WALKS_MEMBERS: bool = cfg!(leyline_mutant = "suspended_walks_members");
/// Mutant: a ghost that is asleep in a suspended group runs its fade instead
/// of being released at once.
const MUTANT_ASLEEP_GHOST_FADES: bool = cfg!(leyline_mutant = "asleep_ghost_fades");
/// Mutant: an asleep or absorbed ghost is reported released before the
/// runner's last access to its state.
const MUTANT_ASLEEP_GHOST_DONE_EARLY: bool = cfg!(leyline_mutant = "asleep_ghost_done_early");
/// Mutant: under `AtAdoption`, growth starts only once the adoption point is
/// reached, not at the take.
const MUTANT_GROWTH_STARTS_AT_ADOPTION: bool = cfg!(leyline_mutant = "growth_starts_at_adoption");
/// Mutant: under `AtAdoption`, a plan is adopted with its growth incomplete.
const MUTANT_ADOPT_BEFORE_GROWTH: bool = cfg!(leyline_mutant = "adopt_before_growth");
/// Mutant: adoptions that waited for growth are not counted.
const MUTANT_GROWTH_WAIT_UNCOUNTED: bool = cfg!(leyline_mutant = "growth_wait_uncounted");
/// Mutant: the lines a displaced scheduled plan was growing keep being
/// stepped after it went back to control.
const MUTANT_GROWTH_STEPS_RETIRED_PLAN: bool = cfg!(leyline_mutant = "growth_steps_retired_plan");
/// Mutant: `adopted_at` reports the scheduled frame of a late adoption.
const MUTANT_ADOPTED_AT_SCHEDULED_FRAME: bool = cfg!(leyline_mutant = "adopted_at_scheduled_frame");
/// Mutant: parameter changes split runs (here: every chunk is cut at its
/// midpoint).
const MUTANT_PARAM_EVENT_SPLITS_RUN: bool = cfg!(leyline_mutant = "param_event_splits_run");
/// Mutant: under `AfterRun`, `param()` already shows the changes of the run.
const MUTANT_PARAM_VISIBLE_SAME_RUN: bool = cfg!(leyline_mutant = "param_visible_same_run");
/// Mutant: under `FromRunStart`, frame-0 changes are missing from
/// `param_events`.
const MUTANT_PARAM_START_NOT_DELIVERED: bool = cfg!(leyline_mutant = "param_start_not_delivered");
/// Mutant: short prefills are not counted.
const MUTANT_PREFILL_SHORT_UNCOUNTED: bool = cfg!(leyline_mutant = "prefill_short_uncounted");
/// Mutant: the prefill map of a displaced scheduled plan is kept, so its
/// lines keep being written after it went back to control.
const MUTANT_PREFILL_WRITES_RETIRED_PLAN: bool =
    cfg!(leyline_mutant = "prefill_writes_retired_plan");
/// Mutant: `Node::adopt_from` is not called; an inheriting replacement
/// starts from its fresh state.
const MUTANT_INHERIT_HOOK_SKIPPED: bool = cfg!(leyline_mutant = "inherit_hook_skipped");
/// Mutant: `Node::adopt_from` is called twice per inheriting replacement.
const MUTANT_INHERIT_HOOK_TWICE: bool = cfg!(leyline_mutant = "inherit_hook_twice");
/// Mutant: for an adoption inside a block, `Node::adopt_from` runs at the
/// chunk start, before the older instance's last frames.
const MUTANT_INHERIT_HOOK_EARLY: bool = cfg!(leyline_mutant = "inherit_hook_early");
/// Mutant: the older state of an inheriting replacement is dropped on the
/// audio thread.
const MUTANT_INHERIT_STATE_DROPPED_ON_AUDIO: bool =
    cfg!(leyline_mutant = "inherit_state_dropped_on_audio");
/// Mutant: the older instance is reported released before the hook's last
/// access to its state.
const MUTANT_INHERIT_DONE_EARLY: bool = cfg!(leyline_mutant = "inherit_done_early");
/// Mutant: for an adoption inside a block, `on_adopt` runs at the chunk
/// start, before the older plan's last frames.
const MUTANT_ON_ADOPT_EARLY: bool = cfg!(leyline_mutant = "on_adopt_early");
/// Mutant: `on_adopt` is not called for an adoption at a call's first frame.
const MUTANT_ON_ADOPT_SKIPPED_AT_START: bool = cfg!(leyline_mutant = "on_adopt_skipped_at_start");
/// Mutant: `on_adopt` is called twice per adoption.
const MUTANT_ON_ADOPT_TWICE: bool = cfg!(leyline_mutant = "on_adopt_twice");

#[cfg(test)]
thread_local! {
    /// Member ops visited while their group was suspended, on this thread.
    static MEMBER_VISITS: Cell<u64> = const { Cell::new(0) };
}

/// Counts a visit of a member op while its group is suspended.
#[inline]
fn visit_member() {
    #[cfg(test)]
    MEMBER_VISITS.with(|c| c.set(c.get() + 1));
}

/// Zeroes the first `io.frames` samples of every output channel, or the whole
/// channel if it is shorter.
pub(crate) fn silence(io: &mut Io<'_, '_>) {
    let frames = io.frames;
    for ch in io.outputs.iter_mut() {
        let n = frames.min(ch.len());
        ch[..n].fill(0.0);
    }
}

/// Copies `src[start..]` into `dst`, padding with silence where `src` is
/// short.
fn copy_input(dst: &mut [f32], src: &[f32], start: usize) {
    let avail = src.get(start..).unwrap_or(&[]);
    let m = avail.len().min(dst.len());
    dst[..m].copy_from_slice(&avail[..m]);
    dst[m..].fill(0.0);
}

/// Where the scheduled plan takes over in a chunk of `len` frames starting at
/// engine frame `start`, and how late.
fn adoption_point(when: When, start: u64, len: usize) -> Option<(u32, u64)> {
    match when {
        When::Asap => Some((0, 0)),
        When::AtFrame(f) if f <= start => Some((0, start - f)),
        When::AtFrame(f) if f - start < len as u64 => Some(((f - start) as u32, 0)),
        When::AtFrame(_) => None,
    }
}

/// What the host is told when `plan` takes over at engine frame `frame`,
/// inside `call`.
fn adoption(plan: PlanId, frame: u64, call: &Call<'_>) -> Adoption {
    Adoption {
        plan,
        offset: u32::try_from(frame - call.start).unwrap_or(u32::MAX),
        frame,
    }
}

/// The op of instance `(slot, inc)` in `plan`.
fn op_of<N: Node>(plan: &Plan<N>, slot: u32, inc: u32) -> Option<&Op> {
    let i = plan
        .op_index
        .binary_search_by_key(&(slot, inc), |o| (o.slot, o.inc))
        .ok()?;
    plan.ops.get(plan.op_index.get(i)?.op as usize)
}

/// The feeds of event input `p` of `op` in `plan`.
fn feeds_of<'p, N: Node>(plan: &'p Plan<N>, op: &Op, p: usize) -> &'p [EventFeed] {
    plan.event_ins
        .get(op.event_ins.start as usize + p)
        .and_then(|q| plan.event_feeds.get(q.feeds.range()))
        .unwrap_or(&[])
}

/// The incarnation `index` runs in `slot`, or 0.
fn inc_of(index: &[OpIndex], slot: u32) -> u32 {
    let i = index.partition_point(|o| o.slot < slot);
    index.get(i).filter(|o| o.slot == slot).map_or(0, |o| o.inc)
}

impl<N: Node> Lookup for Plan<N> {
    fn id(&self) -> u64 {
        self.id.get()
    }

    fn find(&self, slot: u32, inc: u32) -> Option<(u64, bool)> {
        op_of(self, slot, inc).map(|op| (op.lead, op.ghost))
    }

    fn find_slot(&self, slot: u32) -> Option<(u64, bool)> {
        let i = self.op_index.partition_point(|o| o.slot < slot);
        let o = self.op_index.get(i).filter(|o| o.slot == slot)?;
        self.ops.get(o.op as usize).map(|op| (op.lead, op.ghost))
    }

    fn fed(&self, slot: u32, inc: u32, port: u16) -> bool {
        match op_of(self, slot, inc) {
            Some(op) if port < op.event_inputs => feeds_of(self, op, usize::from(port))
                .iter()
                .any(|f| f.edge == NONE),
            _ => false,
        }
    }

    fn param_count(&self, slot: u32, inc: u32) -> u16 {
        op_of(self, slot, inc).map_or(0, |op| op.params)
    }
}

/// The shared pieces every helper reads.
struct Ctx<'r, N: Node> {
    core: &'r Core<N>,
    t: &'r Tables<N::State>,
    fades: &'r FadeTable,
    /// The fade length in frames.
    fl: u32,
    /// `max_block`.
    block: usize,
    /// `Config::silent_turn`.
    silent_turn: SilentTurn,
    /// `Config::param_visibility` is `FromRunStart`.
    from_run_start: bool,
    /// Fill crossfades that started after their plan's adoption, in this
    /// chunk.
    fills: Cell<u64>,
}

impl<'r, N: Node> Ctx<'r, N> {
    fn new(core: &'r Core<N>) -> Self {
        Ctx {
            core,
            t: &core.tables,
            fades: &core.fades,
            fl: core.fades.frames(),
            block: core.config.max_block as usize,
            silent_turn: core.config.silent_turn,
            from_run_start: core.config.param_visibility == ParamVisibility::FromRunStart,
            fills: Cell::new(0),
        }
    }
}

/// Where a run lies.
#[derive(Copy, Clone, Debug)]
struct Run {
    /// The chunk's offset in the application's buffers.
    off: usize,
    /// The run's start within the chunk.
    a: usize,
    /// Frames in the run.
    n: usize,
    /// The engine frame of the run's first sample.
    frame: u64,
}

/// The plan's buffer arena and index lists, for one run.
#[derive(Copy, Clone)]
struct Wires<'p> {
    arena: Arena<'p>,
    bufs: &'p [u32],
    line_refs: &'p [u32],
    n: usize,
    frame: u64,
    /// The frame the running plan was adopted, as reported to nodes.
    adopted_at: u64,
}

/// The plan's event arena and event tables, for one run.
struct Ev<'p, E> {
    base: *mut MaybeUninit<EventIn<E>>,
    len: usize,
    ins: &'p [EventInPort],
    outs: &'p [EventOutPort],
    edges: &'p [EventEdge],
    feeds: &'p [EventFeed],
    out_edges: &'p [u32],
}

impl<E: Copy> Ev<'_, E> {
    /// Reads item `i`.
    ///
    /// # Safety
    ///
    /// Item `i` is initialised, and no mutable reference to it is alive.
    unsafe fn get(&self, i: usize) -> EventIn<E> {
        assert!(i < self.len, "event item {i} is outside the arena");
        // SAFETY: `i` lies in the arena (checked), and by the caller the item
        // is initialised and not borrowed mutably.
        unsafe { self.base.add(i).read().assume_init() }
    }

    /// Writes item `i`.
    ///
    /// # Safety
    ///
    /// No reference to item `i` is alive.
    unsafe fn put(&self, i: usize, item: EventIn<E>) {
        assert!(i < self.len, "event item {i} is outside the arena");
        // SAFETY: `i` lies in the arena (checked), and by the caller nothing
        // references it.
        unsafe { self.base.add(i).write(MaybeUninit::new(item)) };
    }
}

/// One source of a merge: items `pos..end` of the event arena.
#[derive(Copy, Clone, Debug)]
struct Head {
    pos: u32,
    end: u32,
    feed: u16,
}

/// A reset to deliver.
#[derive(Copy, Clone, Debug)]
struct ResetItem {
    frame: u32,
    cause: ResetCause,
    late: bool,
}

/// The runner's per-run records, sized at creation.
struct Scratch {
    /// Items pushed in this run, per event output of the running plan.
    out_pushed: Box<[u32]>,
    cursors: Vec<OutCursor>,
    spans: Vec<InSpan>,
    heads: Vec<Head>,
    resets: Vec<ResetItem>,
    seeks: Vec<ResetItem>,
    /// The edit reset of each event input of the plan last adopted.
    edit: Box<[Option<ResetCause>]>,
    /// The next run is the first of the plan last adopted.
    edit_live: bool,
    /// Per event input of the running plan: a `Suspended` reset is due at
    /// frame 0 of its next run. It subsumes the edit reset.
    susp_reset: Box<[bool]>,
    /// Event-edge slots of the plan being adopted.
    mark: Box<[bool]>,
    params: Vec<ParamEvent>,
    params_cap: usize,
    /// `max_events_per_input`.
    wait_room: usize,
    /// Per group of the running plan: suspended in this run.
    gsusp: Box<[bool]>,
    /// Per op of the running plan: the group whose non-empty segment starts
    /// there, or `NONE`. Built at adoption.
    seg_at: Box<[u32]>,
}

impl Scratch {
    fn new(config: &Config) -> Self {
        let ports = usize::from(config.max_event_ports_per_node);
        let ops = config.max_nodes as usize + config.max_fading_nodes as usize;
        let seeks = usize::from(config.seek_queue_len);
        let wait = config.max_events_per_input as usize;
        let params = wait.min(config.event_capacity());
        Scratch {
            out_pushed: vec![0; ops * ports].into_boxed_slice(),
            cursors: Vec::with_capacity(ports),
            spans: Vec::with_capacity(ports),
            heads: Vec::with_capacity(config.max_event_connections as usize + 1),
            resets: Vec::with_capacity(seeks + 2),
            seeks: Vec::with_capacity(seeks),
            edit: vec![None; ops * ports].into_boxed_slice(),
            edit_live: false,
            susp_reset: vec![false; ops * ports].into_boxed_slice(),
            mark: vec![false; config.event_slot_capacity()].into_boxed_slice(),
            // Values queued on the audio thread have room of their own, so
            // they never defer control's changes, nor are deferred.
            params: Vec::with_capacity(params + config.audio_param_capacity as usize),
            params_cap: params,
            wait_room: wait,
            gsusp: vec![false; config.max_groups as usize].into_boxed_slice(),
            seg_at: vec![NONE; ops].into_boxed_slice(),
        }
    }
}

/// An op's audio ports.
#[derive(Copy, Clone)]
struct OpPorts<'p> {
    ins: &'p [InPort],
    outs: &'p [OutPort],
}

/// The runner's records that a run writes to.
struct Records<'a, E> {
    pipeline: &'a mut Pipeline<E>,
    sc: &'a mut Scratch,
    pushes: &'a mut PushTally,
    delivery: &'a mut DeliveryStats,
}

// ===== audio helpers =====

/// Fills every channel of `outs` with `value`.
///
/// # Safety
///
/// No other slice of these buffers is alive.
unsafe fn fill_outputs(w: Wires<'_>, outs: &[OutPort], value: f32) {
    for p in outs {
        for &b in &w.bufs[p.bufs as usize..][..usize::from(p.channels)] {
            // SAFETY: by the caller, no other slice of `b` is alive. This one
            // dies at the end of the statement.
            unsafe { w.arena.write(b, w.n) }.fill(value);
        }
    }
}

/// Writes each output port that feeds delay lines into its lines.
///
/// # Safety
///
/// - R1 for the lines.
/// - No mutable slice of the output buffers is alive.
unsafe fn write_lines<N: Node>(cx: &Ctx<'_, N>, w: Wires<'_>, outs: &[OutPort]) {
    for p in outs.iter().filter(|p| p.lines != NONE) {
        let ch = usize::from(p.channels);
        let bufs = &w.bufs[p.bufs as usize..][..ch];
        let lines = &w.line_refs[p.lines as usize..][..ch];
        for (&b, &slot) in bufs.iter().zip(lines) {
            // SAFETY: no mutable slice of `b` is alive (caller).
            let src = unsafe { w.arena.read(b, w.n) };
            // SAFETY: R1 for the line (caller). The line's memory is separate
            // from the arena.
            unsafe { cx.t.with_line(slot, |l| l.write(src)) };
        }
    }
}

/// Silences an edge for good: it takes no turn from now on. A waiting tap
/// move is kept for a later fade-in.
fn force_gone(e: &mut EdgeSlot) {
    e.fade = Fade::GONE;
    e.pending = None;
    e.delay = 0;
    e.cross = None;
    e.fill = None;
    e.waiting = false;
    e.wait_line = NONE;
    if let Some(q) = e.queued.take() {
        e.next = Some(q);
    }
}

/// Releases ghost `slot` at once: every edge it feeds (its watched edges and
/// its application edges) becomes `Gone`, then the released flag is set and
/// `GhostDone` pushed.
///
/// # Safety
///
/// R1 for `slot` and for every edge named. The slot's released flag is
/// clear. The caller never touches `slot`'s state cell again.
unsafe fn release_now<N: Node>(
    cx: &Ctx<'_, N>,
    slot: u32,
    watches: &[Watch],
    app_out: &[Edge],
    reporter: &mut Reporter<N>,
) {
    let t = cx.t;
    for w in watches {
        if let Watch::Edge { slot: e, .. } = *w {
            // SAFETY: R1: a plan holding a ghost holds every edge it watches.
            unsafe { t.with_edge(e, force_gone) };
        }
    }
    for e in app_out {
        // SAFETY: R1: the plan holds the ghost's application edges.
        unsafe { t.with_edge(e.slot, force_gone) };
    }
    if MUTANT_ASLEEP_GHOST_DONE_EARLY {
        reporter.send(Report::GhostDone { slot }, &cx.core.stats);
        // SAFETY: none. This mutant breaks R1 on purpose: the state is
        // touched after the report that hands it to control. Loom must
        // report the race.
        unsafe {
            t.with_state(slot, |d| {
                let _ = d.split().0.is_some();
            });
        };
        // SAFETY: R1: the plan refers to the slot.
        unsafe { t.set_released(slot) };
    } else {
        // SAFETY: R1. The flag is set before `GhostDone` is pushed, and the
        // caller never touches the state cell again.
        unsafe { t.set_released(slot) };
        reporter.send(Report::GhostDone { slot }, &cx.core.stats);
    }
}

/// Decides whether ghost `op` is released, releasing it now if it should be.
///
/// A ghost asleep in a suspended group is released at once: fading out from
/// silence is silence, and running it would replay a stale state.
///
/// # Safety
///
/// R1 for `op.slot`, for every watched slot and for its application edges.
/// If this returns `true`, the caller must not touch `op.slot`'s state cell
/// again.
unsafe fn ghost_released<N: Node>(
    cx: &Ctx<'_, N>,
    node: &N,
    op: &Op,
    watches: &[Watch],
    app_out: &[Edge],
    reporter: &mut Reporter<N>,
) -> bool {
    let t = cx.t;
    // SAFETY: R1: the running plan refers to `op.slot` (caller).
    let released = unsafe { t.released(op.slot) };
    if released {
        return true;
    }
    // SAFETY: R1, as above.
    let asleep = unsafe { t.asleep(op.slot) };
    if asleep && !MUTANT_ASLEEP_GHOST_FADES {
        // SAFETY: R1 for the slot and its edges (caller); the released flag
        // is clear (checked above), and the caller stops touching the state.
        unsafe { release_now(cx, op.slot, watches, app_out, reporter) };
        return true;
    }
    let mut quiet = true;
    for watch in watches {
        let done = match *watch {
            Watch::Edge { slot, dest_slot } => {
                // SAFETY: R1: a plan holding a ghost holds every edge it
                // watches, and the destination slot (`Plan::validate`).
                unsafe {
                    t.edge_gone(slot)
                        || (dest_slot != NONE && t.asleep(dest_slot) && t.edge_fading_out(slot))
                }
            }
            Watch::Ghost(slot) => {
                // SAFETY: R1: a plan holding a ghost holds every downstream
                // ghost it watches.
                unsafe { t.released(slot) }
            }
        };
        if !done {
            quiet = false;
            break;
        }
    }
    if !quiet {
        let ask = |d: &mut SlotData<N::State>| d.split().0.is_some_and(|s| node.is_silent(s));
        // SAFETY: R1 with the released flag clear (checked above). `ask`
        // does not touch the tables.
        quiet = unsafe { t.with_state(op.slot, ask) };
    }
    if quiet {
        if MUTANT_GHOST_DONE_EARLY {
            reporter.send(Report::GhostDone { slot: op.slot }, &cx.core.stats);
            // SAFETY: none. This mutant breaks R1 on purpose: the state is
            // touched after the report that hands it to control. Loom must
            // report the race.
            unsafe {
                t.with_state(op.slot, |d| {
                    let _ = d.split().0.is_some();
                });
            };
            // SAFETY: R1: the running plan refers to the slot.
            unsafe { t.set_released(op.slot) };
        } else {
            // SAFETY: R1. The flag is set before `GhostDone` is pushed, and
            // the caller never touches the state cell again.
            unsafe { t.set_released(op.slot) };
            reporter.send(Report::GhostDone { slot: op.slot }, &cx.core.stats);
        }
    }
    quiet
}

// ===== inheritance =====

/// Starts each inheriting replacement of `next` from its older instance,
/// at the adoption frame, and releases that instance to control.
///
/// For each entry of `Plan::inherits`:
/// - if the new instance already runs as a live op of `cur`, it inherited
///   when an earlier plan carrying it was adopted, and nothing is done;
/// - otherwise the first source that runs as a live op of `cur` is taken:
///   `Node::adopt_from` is called once, then the source is released like a
///   ghost whose fade ended, through its released flag and `GhostDone`;
/// - if no source runs there, the new state starts as made.
///
/// Nothing here allocates or frees, and no state is dropped.
///
/// # Safety
///
/// The caller holds the runner role and holds `cur` and `next` (R1 for every
/// slot either refers to). `cur` has rendered every frame before the
/// adoption frame and never runs again, and `next` runs no source.
unsafe fn adopt_inherits<N: Node>(
    cx: &Ctx<'_, N>,
    cur: Option<&Plan<N>>,
    next: &Plan<N>,
    reporter: &mut Reporter<N>,
) {
    let Some(cur) = cur else {
        return;
    };
    let t = cx.t;
    let stats = &cx.core.stats;
    let live = |slot: u32, inc: u32| op_of(cur, slot, inc).is_some_and(|op| !op.ghost);
    let calls = if MUTANT_INHERIT_HOOK_SKIPPED {
        0
    } else if MUTANT_INHERIT_HOOK_TWICE {
        2
    } else {
        1
    };
    for h in next.inherits.iter() {
        if live(h.slot, h.inc) {
            continue;
        }
        let sources = next.inherit_sources.get(h.sources.range()).unwrap_or(&[]);
        let Some(src) = sources.iter().find(|s| live(s.slot, s.inc)) else {
            continue;
        };
        let Some(op) = next.ops.get(h.op as usize) else {
            continue;
        };
        let node = &next.tables[op.table as usize][op.node as usize];
        let older = &next.tables[src.table as usize][src.node as usize];
        let (slot, old_slot) = (h.slot, src.slot);
        if MUTANT_INHERIT_DONE_EARLY {
            reporter.send(Report::GhostDone { slot: old_slot }, stats);
        }
        for _ in 0..calls {
            let hook = |d: &mut SlotData<N::State>| {
                let Some(state) = d.split().0 else {
                    return;
                };
                let take = |o: &mut SlotData<N::State>| {
                    if let Some(older_state) = o.split().0 {
                        node.adopt_from(state, older, older_state);
                    }
                };
                // SAFETY: R1: `cur` runs `old_slot` as a live instance, so
                // its released flag is clear. It is not `slot`, so this does
                // not re-enter the cell being accessed, and `take` does not
                // touch the tables.
                unsafe { t.with_state(old_slot, take) };
            };
            // SAFETY: R1: `next` refers to `slot`, a fresh live instance.
            // `hook` touches no other cell than `old_slot`'s state.
            unsafe { t.with_state(slot, hook) };
        }
        if MUTANT_INHERIT_STATE_DROPPED_ON_AUDIO {
            // SAFETY: none. This mutant drops the older state on the audio
            // thread on purpose.
            drop(unsafe { t.take_state(old_slot) });
        }
        // SAFETY: R1: `cur` refers to `old_slot`. The flag is set before
        // `GhostDone` is pushed, and the runner never touches the state cell
        // again: `cur` is retired at this adoption and `next` runs no source.
        unsafe { t.set_released(old_slot) };
        if !MUTANT_INHERIT_DONE_EARLY {
            reporter.send(Report::GhostDone { slot: old_slot }, stats);
        }
    }
}

// ===== parameter values at a frame =====

/// Mutant: a plan's carried values are not applied at its adoption.
const MUTANT_CARRIED_PARAM_SKIPPED: bool = cfg!(leyline_mutant = "carried_param_skipped");
/// Mutant: the carried values apply after the values queued at their frame.
const MUTANT_AUDIO_PARAM_BEFORE_CARRIED: bool = cfg!(leyline_mutant = "audio_param_before_carried");
/// Mutant: the adopted plan's queued values are resolved with the nodes of
/// the plan before it, so they reach its ghosts.
const MUTANT_AUDIO_PARAM_TO_GHOST: bool = cfg!(leyline_mutant = "audio_param_to_ghost");
/// Mutant: an asleep instance's older changes stay for its resume, which
/// replays them over the value.
const MUTANT_AUDIO_PARAM_REPLAYED_AT_RESUME: bool =
    cfg!(leyline_mutant = "audio_param_replayed_at_resume");
/// Mutant: the engine frame is published before the discards are counted.
const MUTANT_AUDIO_PARAM_COUNT_AFTER_FRAME: bool =
    cfg!(leyline_mutant = "audio_param_count_after_frame");

/// Records `value` for parameter `index` of `w`'s instance, from engine frame
/// `w.start` on.
///
/// If the instance is asleep, control's changes due before `w.end` are applied
/// to its records first. Otherwise its resume would replay them over `value`.
///
/// # Safety
///
/// R1 for `w.slot`, which holds a live instance: its released flag is clear.
unsafe fn record_value<N: Node>(
    cx: &Ctx<'_, N>,
    pipeline: &mut Pipeline<N::Event>,
    delivery: &mut DeliveryStats,
    w: &Window,
    index: ParamIndex,
    value: f64,
) {
    // SAFETY: R1 for the slot (caller).
    let asleep = unsafe { cx.t.asleep(w.slot) };
    let body = |d: &mut SlotData<N::State>| {
        let SlotParts {
            params,
            ramps,
            since,
            ..
        } = d.parts();
        let mut rec = ParamRecords {
            params,
            ramps,
            since,
        };
        if asleep && !MUTANT_AUDIO_PARAM_REPLAYED_AT_RESUME {
            pipeline.apply_asleep(w, &mut rec, delivery);
        }
        rec.step(index, value, w.start);
    };
    // SAFETY: R1 with the released flag clear (caller). `body` does not touch
    // the tables.
    unsafe { cx.t.with_state(w.slot, body) };
}

/// Records the queued values at engine frame `frame`, the first of a run, so
/// that gates and nodes see them through `param()` in it. They stay queued.
///
/// # Safety
///
/// The caller holds the runner role and the plan the queue was loaded for.
unsafe fn record_queued_start<N: Node>(
    cx: &Ctx<'_, N>,
    pipeline: &mut Pipeline<N::Event>,
    delivery: &mut DeliveryStats,
    frame: u64,
) {
    let mut k = 0;
    while let Some(q) = pipeline.queue.due(k, frame + 1) {
        // SAFETY: R1: the queue names live instances of the running plan.
        unsafe { record_value(cx, pipeline, delivery, &q.before(), q.index, q.value) };
        k += 1;
    }
}

/// Passes the queued values due before engine frame `end`, the end of a run
/// whose groups are decided. Those of asleep instances are applied to their
/// records; the others are delivered by their ops.
///
/// # Safety
///
/// As [`record_queued_start`].
unsafe fn settle_queued<N: Node>(
    cx: &Ctx<'_, N>,
    pipeline: &mut Pipeline<N::Event>,
    delivery: &mut DeliveryStats,
    end: u64,
) {
    while let Some(q) = pipeline.queue.due(0, end) {
        // SAFETY: R1: the queue names live instances of the running plan.
        let asleep = unsafe { cx.t.asleep(q.slot) };
        if asleep {
            // SAFETY: as above.
            unsafe { record_value(cx, pipeline, delivery, &q.through(), q.index, q.value) };
            pipeline.queue.pop(q.slot);
        }
        pipeline.queue.advance();
    }
}

// ===== one node =====

/// What a node's call sees of its parameters and events.
struct NodeEvents<'a, E> {
    params: &'a [ParamEvent],
    ins: EventInputs<'a, E>,
    outs: EventOutputs<'a, E>,
}

/// Calls the node of `op` for one run, then records its last parameter
/// changes. Returns whether it ran.
///
/// Under `ParamVisibility::FromRunStart`, the run's on-time frame-0 changes
/// are recorded before the call.
///
/// # Safety
///
/// - R1 for `op.slot`, with its released flag clear.
/// - No slice of the arena is alive.
/// - The op's buffers satisfy `Plan::validate`.
unsafe fn call_node<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    node: &N,
    op: &Op,
    ports: OpPorts<'_>,
    events: NodeEvents<'_, N::Event>,
) -> bool {
    let env = &cx.core.env;
    let from_start = cx.from_run_start;
    let NodeEvents { params, ins, outs } = events;
    let body = |d: &mut SlotData<N::State>| -> bool {
        let SlotParts {
            state,
            params: targets,
            ramps,
            since,
        } = d.parts();
        let Some(state) = state else {
            return false;
        };
        if from_start {
            apply_run_start(&mut *targets, &mut *ramps, &mut *since, w.frame, params);
        } else if MUTANT_PARAM_VISIBLE_SAME_RUN {
            apply_events(&mut *targets, &mut *ramps, &mut *since, w.frame, params);
        }
        let delivered = if MUTANT_PARAM_START_NOT_DELIVERED && from_start {
            let k = params.iter().take_while(|e| e.frame == 0).count();
            &params[k..]
        } else {
            params
        };
        {
            // SAFETY: `Plan::validate` checked that the op's output buffers
            // are pairwise distinct, are not the silent buffer and are not
            // read by the op. The runner holds no other arena slice during
            // the call (caller), and writes no input buffer during it.
            let mut pcx = unsafe {
                Process::from_parts(ProcessParts {
                    frames: w.n,
                    frame: w.frame,
                    adopted_at: w.adopted_at,
                    env,
                    arena: w.arena,
                    inputs: ports.ins,
                    outputs: ports.outs,
                    bufs: w.bufs,
                    params: &*targets,
                    ramps: &*ramps,
                    since: &*since,
                    events: delivered,
                    lead: op.lead,
                    events_in: ins,
                    events_out: outs,
                })
            };
            node.process(state, &mut pcx);
        }
        apply_events(targets, ramps, since, w.frame, params);
        true
    };
    // SAFETY: R1 for `op.slot` with the released flag clear (caller). `body`
    // does not touch the tables: the node cannot reach them.
    let ran = unsafe { cx.t.with_state(op.slot, body) };
    if !ran {
        // SAFETY: no slice of the arena is alive (caller).
        unsafe { fill_outputs(w, ports.outs, 0.0) };
    }
    ran
}

/// Runs `plan` over one run.
///
/// Segments of suspended groups (`rec.sc.gsusp`, set by
/// `groups::begin_run`) are skipped in one jump, and their boundary silence
/// written at the segment's end. `prefill` holds the lines of the scheduled
/// plan to write from this plan's buffers.
///
/// # Safety
///
/// The caller holds the runner role and holds `plan` as its running plan
/// (R1 for every slot the plan refers to), and holds the scheduled plan whose
/// lines `prefill` names.
#[allow(clippy::too_many_arguments, reason = "one run's whole context")]
unsafe fn run_plan<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &mut Plan<N>,
    rec: &mut Records<'_, N::Event>,
    reporter: &mut Reporter<N>,
    io: &mut Io<'_, '_>,
    run: Run,
    prefill: &[PrefillEntry],
    adopted_at: u64,
) {
    let Plan {
        tables,
        ops,
        in_ports,
        out_ports,
        edges,
        watches,
        bufs,
        line_refs,
        feeds,
        buffer_count,
        stride,
        arena,
        event_ins,
        event_outs,
        event_edges,
        event_feeds,
        event_out_edges,
        op_index,
        event_arena,
        groups,
        group_lists,
        ..
    } = plan;
    let arena = Arena::new(&mut arena[..], *stride);
    debug_assert_eq!(arena.count(), *buffer_count as usize);
    let edges: &[Edge] = &edges[..];
    let watches: &[Watch] = &watches[..];
    let line_refs: &[u32] = &line_refs[..];
    let op_index: &[OpIndex] = &op_index[..];
    let w = Wires {
        arena,
        bufs: &bufs[..],
        line_refs,
        n: run.n,
        frame: run.frame,
        adopted_at,
    };
    let ev = Ev {
        base: event_arena.as_mut_ptr(),
        len: event_arena.len(),
        ins: &event_ins[..],
        outs: &event_outs[..],
        edges: &event_edges[..],
        feeds: &event_feeds[..],
        out_edges: &event_out_edges[..],
    };
    let io_start = run.off + run.a;
    let frames = run.n as u32;
    let inputs: &[&[f32]] = io.inputs;

    for f in feeds.iter() {
        // SAFETY: feed buffers are pairwise distinct and never the silent
        // buffer (`Plan::validate`), and no other slice of the arena is alive.
        let dst = unsafe { arena.write(f.buf, run.n) };
        match inputs.get(usize::from(f.channel)) {
            Some(src) => copy_input(dst, src, io_start),
            None => dst.fill(0.0),
        }
        if f.line != NONE {
            let slot = line_refs[f.line as usize];
            if slot != NONE {
                // SAFETY: R1: the plan refers to every line in `line_refs`.
                // The line's memory is separate from the arena.
                unsafe { cx.t.with_line(slot, |l| l.write(dst)) };
            }
        }
    }
    let mut pf = prefill.partition_point(|p| p.key < PrefillEntry::after_op(0));
    // SAFETY: R1 for the prefilled lines (the scheduled plan, caller). No
    // mutable arena slice is alive.
    unsafe { mix::write_prefill(cx, w, &prefill[..pf], inputs, io_start) };

    let mut i = 0_usize;
    while i < ops.len() {
        let g = rec.sc.seg_at.get(i).copied().unwrap_or(NONE);
        let skip = g != NONE && rec.sc.gsusp.get(g as usize).copied().unwrap_or(false);
        if skip && !MUTANT_SUSPENDED_MEMBER_PROCESSED {
            let pg = &groups[g as usize];
            if MUTANT_SUSPENDED_WALKS_MEMBERS {
                for m in &group_lists.members[pg.members.range()] {
                    let mop = &ops[m.op as usize];
                    let node = &tables[mop.table as usize][mop.node as usize];
                    let ask =
                        |d: &mut SlotData<N::State>| d.split().0.is_some_and(|s| node.is_silent(s));
                    // SAFETY: R1: the plan refers to every member, and members
                    // are live instances, never released.
                    let _ = unsafe { cx.t.with_state(m.slot, ask) };
                    visit_member();
                }
            }
            // SAFETY: R1 for the group's boundary lines and edges. No arena
            // slice is alive.
            unsafe { groups::suspended_run(cx, w, pg, group_lists, edges, rec.sc) };
            let seg_end = pg.segment.range().end;
            let end = pf
                + prefill[pf..].partition_point(|p| p.key < PrefillEntry::after_op(seg_end as u32));
            // SAFETY: R1 for the prefilled lines (caller).
            unsafe { mix::write_prefill_zeros(cx, run.n, &prefill[pf..end]) };
            pf = end;
            i = seg_end.max(i + 1);
            continue;
        }
        let op = &ops[i];
        if skip
            || (op.group != NONE
                && rec
                    .sc
                    .gsusp
                    .get(op.group as usize)
                    .copied()
                    .unwrap_or(false))
        {
            visit_member();
        }
        let node = &tables[op.table as usize][op.node as usize];
        let ports = OpPorts {
            ins: &in_ports[op.inputs.range()],
            outs: &out_ports[op.outputs.range()],
        };
        let app_out = &edges[op.app_out.range()];
        let silent = if op.ghost {
            // SAFETY: R1 for the op's slot, its watches and its application
            // edges, all held by this plan. A released ghost's state is not
            // touched below.
            unsafe { ghost_released(cx, node, op, &watches[op.watch.range()], app_out, reporter) }
        } else {
            false
        };
        for p in ports.ins.iter().filter(|p| p.kind == InKind::Mix) {
            // SAFETY: R1 for the port's edges and lines. No arena slice is
            // alive, and scratch is distinct from sources (`Plan::validate`).
            unsafe { mix::mix_port(cx, w, edges, p) };
        }
        if silent {
            // SAFETY: no arena slice is alive.
            unsafe { fill_outputs(w, ports.outs, 0.0) };
            for g in op.event_outs.range() {
                if let Some(x) = rec.sc.out_pushed.get_mut(g) {
                    *x = 0;
                }
            }
        } else {
            if cfg!(debug_assertions) {
                // SAFETY: no arena slice is alive.
                unsafe { fill_outputs(w, ports.outs, f32::NAN) };
            }
            let win = Window {
                slot: op.slot,
                inc: inc_of(op_index, op.slot),
                lead: op.lead,
                start: run.frame,
                end: run.frame + run.n as u64,
            };
            let has_events = op.event_inputs > 0 || op.event_outputs > 0;
            if has_events {
                // SAFETY: R1 for the slots of the op's connections, all held
                // by this plan.
                unsafe { events::open_outputs(cx, &ev, op, win.end, rec.sc, rec.delivery) };
                // SAFETY: as above. No reference into the event arena is
                // alive, and every upstream op ran earlier in this run.
                unsafe {
                    events::open_inputs(cx, &ev, rec.pipeline, rec.sc, rec.delivery, op, win)
                };
            }
            let cap = rec.sc.params_cap;
            rec.pipeline
                .take_params(&win, cap, &mut rec.sc.params, rec.delivery);
            if has_events {
                // SAFETY: every span names items initialised in this run, in
                // the plan's event arena, which outlives the call. They are
                // the op's own merged region or an upstream output's pushed
                // prefix, and nobody writes them while the views live.
                let ins = unsafe {
                    EventInputs::from_raw(
                        usize::from(op.event_inputs),
                        ev.base.cast_const(),
                        &rec.sc.spans,
                    )
                };
                // SAFETY: `ev.base` is valid for `ev.len` items for the whole
                // run. The cursors name the op's output regions, which are
                // pairwise disjoint and disjoint from every region it reads
                // (`Plan::validate`), and nobody else touches them during the
                // call.
                let outs = unsafe {
                    EventOutputs::from_raw(
                        usize::from(op.event_outputs),
                        ev.base,
                        ev.len,
                        &mut rec.sc.cursors,
                        frames,
                        rec.pushes,
                    )
                };
                let events = NodeEvents {
                    params: &rec.sc.params,
                    ins,
                    outs,
                };
                // SAFETY: R1 for the op's slot. Only ghosts are ever
                // released, and this one is not (checked above). No arena
                // slice is alive.
                unsafe { call_node(cx, w, node, op, ports, events) };
                // SAFETY: R1 for the slots of the op's connections. The
                // node's views are gone.
                unsafe { events::close_outputs(cx, &ev, op, rec.sc, run.frame, rec.delivery) };
            } else {
                let mut no_items: [MaybeUninit<EventIn<N::Event>>; 0] = [];
                let mut no_ports: [OutCursor; 0] = [];
                let events = NodeEvents {
                    params: &rec.sc.params,
                    ins: EventInputs::new(0, &[], &[]),
                    outs: EventOutputs::new(0, &mut no_items, &mut no_ports, frames, rec.pushes),
                };
                // SAFETY: as above.
                unsafe { call_node(cx, w, node, op, ports, events) };
            }
        }
        // SAFETY: R1 for the lines. No mutable arena slice is alive.
        unsafe { write_lines(cx, w, ports.outs) };
        let end = pf + prefill[pf..].partition_point(|p| p.key <= PrefillEntry::after_op(i as u32));
        // SAFETY: R1 for the prefilled lines (caller). No mutable arena slice
        // is alive.
        unsafe { mix::write_prefill(cx, w, &prefill[pf..end], inputs, io_start) };
        pf = end;
        // SAFETY: R1 for the edges and lines. No mutable arena slice is alive.
        unsafe { mix::mix_app_outs(cx, w, app_out, io, io_start) };
        i += 1;
    }
    // SAFETY: R1 for the prefilled lines (caller). No mutable arena slice is
    // alive.
    unsafe { mix::write_prefill(cx, w, &prefill[pf..], inputs, io_start) };
}

// ===== growth =====

/// Starts every growth of `plan`, handing abandoned rings back.
///
/// # Safety
///
/// R1: the runner holds `plan`.
unsafe fn start_growths<N: Node>(
    t: &Tables<N::State>,
    reporter: &mut Reporter<N>,
    stats: &Stats,
    plan: &mut Plan<N>,
) {
    for g in plan.grows.iter_mut() {
        let line = g.line;
        // SAFETY: R1: the runner holds `plan`, which refers to `line`. The
        // closure touches only this line.
        let back = unsafe { t.with_line(line, |l| l.start_growth(g)) };
        if let Some(ring) = back {
            reporter.send(Report::RingBack(ring), stats);
        }
    }
}

/// Takes one growth step on each of `lines`, reporting each growth that
/// completes.
///
/// # Safety
///
/// R1 for every line.
unsafe fn step_lines<N: Node>(
    cx: &Ctx<'_, N>,
    reporter: &mut Reporter<N>,
    lines: impl Iterator<Item = u32>,
) {
    let block = cx.block;
    for line in lines {
        // SAFETY: R1 for the line (caller). The closure touches only it.
        let grown = unsafe { cx.t.with_line(line, |l| l.step(block)) };
        if let Some(gr) = grown {
            reporter.send(
                Report::LineGrown {
                    line,
                    generation: gr.generation,
                    len: gr.len,
                    old: gr.old,
                },
                &cx.core.stats,
            );
        }
    }
}

/// Whether every growth of `plan` is complete.
///
/// # Safety
///
/// R1: the runner holds `plan`.
unsafe fn growth_complete<N: Node>(t: &Tables<N::State>, plan: &Plan<N>) -> bool {
    plan.grows.iter().all(|g| {
        // SAFETY: R1: the plan refers to the line. No mutable access to it
        // is in progress.
        unsafe { t.with_line_ref(g.line, |l| l.growth_done(g.generation)) }
    })
}

// ===== the runner =====

/// The audio-private state: the running and scheduled plans, the message
/// pipeline, the per-run scratch, the prefill map, the refused pushes, the
/// delivery counts and the frame counter.
///
/// It lives in an [`Engine`] and is reached only with the runner role.
pub(crate) struct Runner<N: Node> {
    current: Option<Box<Handed<N>>>,
    scheduled: Option<Box<Handed<N>>>,
    reporter: Reporter<N>,
    pipeline: Pipeline<N::Event>,
    sc: Scratch,
    pushes: PushTally,
    delivery: DeliveryStats,
    frame: u64,
    /// The adoption frame of the running plan, as reported to nodes.
    adopted_at: u64,
    /// The adoption frame of the running plan, as it happened.
    adopt_frame: u64,
    /// The engine frame at which the scheduled plan was taken.
    take_frame: u64,
    /// The scheduled plan's growths have started.
    grows_started: bool,
    /// The scheduled plan's adoption waited for its growth.
    waited: bool,
    /// The scheduled plan's prefilled lines, mapped onto the running plan.
    prefill: Box<[PrefillEntry]>,
    prefill_len: usize,
    /// For a mutant only: lines of displaced plans still stepped.
    retired_lines: Box<[u32]>,
    retired_len: usize,
}

impl<N: Node> Runner<N> {
    /// A runner with no plan, every list allocated from `config`.
    pub(crate) fn new(
        config: &Config,
        reporter: Reporter<N>,
        pipeline: Pipeline<N::Event>,
    ) -> Self {
        let lines = config.max_delay_lines as usize;
        let retired = if MUTANT_GROWTH_STEPS_RETIRED_PLAN {
            lines
        } else {
            0
        };
        Runner {
            current: None,
            scheduled: None,
            reporter,
            pipeline,
            sc: Scratch::new(config),
            pushes: PushTally::default(),
            delivery: DeliveryStats::default(),
            frame: 0,
            adopted_at: 0,
            adopt_frame: 0,
            take_frame: 0,
            grows_started: false,
            waited: false,
            prefill: vec![PrefillEntry::EMPTY; lines].into_boxed_slice(),
            prefill_len: 0,
            retired_lines: vec![NONE; retired].into_boxed_slice(),
            retired_len: 0,
        }
    }

    /// The engine frame at the end of the last block.
    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }

    /// Renders one call. It overwrites every output frame.
    ///
    /// It never allocates, frees, locks, waits or makes a system call.
    ///
    /// `queued` holds the values queued on the audio thread for this call,
    /// none superseded, at most `Config::audio_param_capacity`. Each is
    /// applied, or discarded and counted.
    ///
    /// `on_adopt` is called at the adoption, if the call adopts a plan: at most
    /// once (see `adopt`).
    ///
    /// # Safety
    ///
    /// - The caller holds the runner role for `core`: the callback inside the
    ///   ownership word, or control after a successful `try_take`.
    /// - This runner is the only one ever created for `core`.
    pub(crate) unsafe fn process(
        &mut self,
        core: &Core<N>,
        io: &mut Io<'_, '_>,
        queued: &[QueuedParam],
        on_adopt: &mut dyn FnMut(Adoption),
    ) -> Processed {
        let frames = io.frames;
        silence(io);
        self.pipeline.collect();
        if let Some(plan) = core.mailbox.take() {
            // SAFETY: forwarded from the caller (runner role). The runner now
            // holds `plan`.
            unsafe { self.take(core, plan) };
        }
        let call = Call {
            queued,
            start: self.frame,
            end: self.frame + frames as u64,
        };
        // The mailbox is read once per call and one plan at most is scheduled,
        // so a call adopts, and calls the host, at most once.
        let mut calls = 0_u32;
        let mut on_adopt = |adoption: Adoption| {
            calls += 1;
            debug_assert!(calls == 1, "a call adopts at most one plan");
            on_adopt(adoption);
        };
        let block = core.config.max_block as usize;
        let mut any = self.current.is_some();
        let mut done = 0;
        while done < frames {
            let len = block.min(frames - done);
            // SAFETY: forwarded from the caller.
            any |= unsafe { self.chunk(core, io, done, len, &call, &mut on_adopt) };
            done += len;
        }
        if !queued.is_empty() {
            let applied = self.pipeline.queue.finish();
            let lost = queued.len().saturating_sub(applied);
            if MUTANT_AUDIO_PARAM_COUNT_AFTER_FRAME {
                core.stats.set_frame(self.frame);
            }
            // Before the frame's Release, so a status that shows this call's
            // frame shows its discards.
            core.stats.add_params_discarded(lost as u64);
        }
        core.stats.set_frame(self.frame);
        if any {
            Processed::Rendered
        } else {
            Processed::SilentNoPlan
        }
    }

    /// Loads the values of `call` for the running plan, which runs from
    /// engine frame `from`, in place of those of the plan before it.
    fn load_queue(&mut self, call: &Call<'_>, from: u64) {
        if call.queued.is_empty() {
            return;
        }
        if let Some(h) = self.current.as_deref() {
            self.pipeline.queue.load(h.plan.id, &h.nodes, call, from);
        }
    }

    /// Takes `plan` from the mailbox as the scheduled plan, retiring a plan
    /// that was already waiting.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn take(&mut self, core: &Core<N>, mut plan: Box<Handed<N>>) {
        if let Some(old) = self.scheduled.take() {
            if MUTANT_GROWTH_STEPS_RETIRED_PLAN {
                for g in old.grows.iter() {
                    if self.retired_len < self.retired_lines.len() {
                        self.retired_lines[self.retired_len] = g.line;
                        self.retired_len += 1;
                    }
                }
            }
            if !MUTANT_PREFILL_WRITES_RETIRED_PLAN {
                self.prefill_len = 0;
            }
            self.reporter.send(Report::Retired(old), &core.stats);
        }
        self.take_frame = self.frame;
        self.grows_started = false;
        self.waited = false;
        if core.config.tap_crossing == TapCrossing::AtAdoption && !MUTANT_GROWTH_STARTS_AT_ADOPTION
        {
            // SAFETY: R1: the runner holds `plan`.
            unsafe { start_growths(&core.tables, &mut self.reporter, &core.stats, &mut plan) };
            self.grows_started = true;
        }
        self.scheduled = Some(plan);
        self.build_prefill();
    }

    /// Maps the scheduled plan's prefill table onto the running plan.
    fn build_prefill(&mut self) {
        let Runner {
            current,
            scheduled,
            prefill,
            prefill_len,
            ..
        } = self;
        let Some(plan) = scheduled.as_deref() else {
            return;
        };
        let cur = current.as_deref();
        for p in plan.prefill.iter() {
            if *prefill_len >= prefill.len() {
                break;
            }
            let entry = match p.source {
                PrefillSource::Node {
                    slot,
                    inc,
                    port,
                    channel,
                } => {
                    let found = cur.and_then(|c| {
                        let k = c
                            .op_index
                            .binary_search_by_key(&(slot, inc), |o| (o.slot, o.inc))
                            .ok()?;
                        let op_i = c.op_index[k].op;
                        let op = c.ops.get(op_i as usize)?;
                        if u32::from(port) >= op.outputs.len {
                            return None;
                        }
                        let out = c
                            .out_ports
                            .get(op.outputs.start as usize + usize::from(port))?;
                        if channel >= out.channels {
                            return None;
                        }
                        let buf = *c.bufs.get(out.bufs as usize + usize::from(channel))?;
                        Some((op_i, buf))
                    });
                    match found {
                        Some((op, buf)) => PrefillEntry {
                            key: PrefillEntry::after_op(op),
                            line: p.line,
                            buf,
                            app: NONE,
                        },
                        None => PrefillEntry {
                            key: PrefillEntry::SILENT,
                            line: p.line,
                            buf: NONE,
                            app: NONE,
                        },
                    }
                }
                PrefillSource::App { channel } => {
                    let feed = cur
                        .and_then(|c| c.feeds.iter().find(|f| f.channel == channel))
                        .map(|f| f.buf);
                    PrefillEntry {
                        key: PrefillEntry::FEEDS,
                        line: p.line,
                        buf: feed.unwrap_or(NONE),
                        app: if feed.is_some() {
                            NONE
                        } else {
                            u32::from(channel)
                        },
                    }
                }
            };
            prefill[*prefill_len] = entry;
            *prefill_len += 1;
        }
        prefill[..*prefill_len].sort_unstable_by_key(|p| p.key);
    }

    /// Renders one chunk of `len` frames at offset `off` of the call `call`.
    /// Returns whether a plan rendered any of it.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn chunk(
        &mut self,
        core: &Core<N>,
        io: &mut Io<'_, '_>,
        off: usize,
        len: usize,
        call: &Call<'_>,
        on_adopt: &mut dyn FnMut(Adoption),
    ) -> bool {
        let cx = Ctx::new(core);
        let start = self.frame;
        let at_adoption = core.config.tap_crossing == TapCrossing::AtAdoption;
        if at_adoption {
            // SAFETY: forwarded from the caller.
            unsafe { self.step_held(&cx) };
        }
        let mut split = self
            .scheduled
            .as_deref()
            .and_then(|p| adoption_point(p.when, start, len));
        if at_adoption && split.is_some() {
            if !self.grows_started
                && let Some(plan) = self.scheduled.as_deref_mut()
            {
                // SAFETY: R1: the runner holds the scheduled plan.
                unsafe { start_growths(cx.t, &mut self.reporter, &core.stats, plan) };
                self.grows_started = true;
            }
            let done = self.scheduled.as_deref().is_some_and(|p| {
                // SAFETY: R1: the runner holds the scheduled plan.
                unsafe { growth_complete(cx.t, p) }
            });
            if !done && !MUTANT_ADOPT_BEFORE_GROWTH {
                split = None;
                self.waited = true;
            }
        }
        if let Some((0, late)) = split {
            // SAFETY: forwarded from the caller (runner role).
            unsafe { self.adopt(&cx, start, late, start, call, on_adopt) };
        } else if off == 0 {
            self.load_queue(call, start);
        }
        if !at_adoption {
            // SAFETY: forwarded from the caller.
            unsafe { self.step_growth(&cx) };
        }

        let mid = split.map(|(k, _)| k as usize).filter(|&k| k > 0 && k < len);
        if MUTANT_INHERIT_HOOK_EARLY
            && mid.is_some()
            && let Some(next) = self.scheduled.as_deref()
        {
            let cur = self.current.as_deref().map(|h| &h.plan);
            // SAFETY: R1: the runner holds both plans. This mutant breaks the
            // rule that the hook runs after the older instance's last frame.
            unsafe { adopt_inherits(&cx, cur, &next.plan, &mut self.reporter) };
        }
        if MUTANT_ON_ADOPT_EARLY
            && let Some(k) = mid
            && let Some(next) = self.scheduled.as_deref()
        {
            on_adopt(adoption(next.id, start + k as u64, call));
        }
        {
            let t = cx.t;
            let asleep = |slot: u32| -> bool {
                // SAFETY: R1: routing asks only about instances a held plan
                // runs, so a held plan refers to `slot`.
                unsafe { t.asleep(slot) }
            };
            let c = Chunk {
                cur: self.current.as_deref().map(|h| &h.plan as &dyn Lookup),
                next: self.scheduled.as_deref().map(|h| &h.plan as &dyn Lookup),
                split: mid.map(|k| k as u32),
                start,
            };
            self.pipeline.route_with(&c, &asleep, &mut self.delivery);
        }

        let period = core.config.gate_period;
        let mut rendered = false;
        let mut pos = 0_usize;
        while pos < len {
            if mid == Some(pos) {
                let at = start + pos as u64;
                // SAFETY: forwarded from the caller.
                unsafe { self.adopt(&cx, at, 0, start, call, on_adopt) };
                if !at_adoption {
                    // SAFETY: forwarded. Growths that just started take their
                    // first step before the new plan writes anything.
                    unsafe { self.step_growth(&cx) };
                }
            }
            let frame = start + pos as u64;
            let mut end = len;
            if let Some(k) = mid
                && k > pos
            {
                end = end.min(k);
            }
            let has_groups = self
                .current
                .as_deref()
                .is_some_and(|p| !p.groups.is_empty());
            if let Some(p) = period
                && !MUTANT_GATE_GRID_UNSPLIT
                && (has_groups || MUTANT_GROUPLESS_SUSPENDABLE)
            {
                let p = u64::from(p);
                let next = (frame / p + 1) * p;
                end = end.min(pos + (next - frame) as usize);
            }
            if MUTANT_PARAM_EVENT_SPLITS_RUN && pos == 0 && len >= 2 {
                end = end.min(len / 2);
            }
            let at_adopt = self.current.is_some() && frame == self.adopt_frame;
            let mut decide = match period {
                None => !MUTANT_GATE_DECIDES_PER_BLOCK || (off == 0 && pos == 0),
                Some(p) => frame.is_multiple_of(u64::from(p)) || at_adopt,
            };
            if MUTANT_SPLIT_RUN_NOT_REDECIDED && at_adopt && pos > 0 {
                decide = false;
            }
            let run = Run {
                off,
                a: pos,
                n: end - pos,
                frame,
            };
            rendered |= self.current.is_some();
            // SAFETY: forwarded from the caller.
            unsafe { self.run_current(&cx, io, run, decide) };
            pos = end;
        }

        let end = start + len as u64;
        self.pipeline
            .end_chunk(end, &core.credits, &core.seek_credits);
        let pushes = core::mem::take(&mut self.pushes);
        core.stats.add_pushes(&pushes);
        let delivery = core::mem::take(&mut self.delivery);
        core.stats.add_delivery(&delivery);
        core.stats.add_fill_crossfades(cx.fills.get());
        self.frame = end;
        rendered
    }

    /// Runs the current plan, if any, over `run`: decides its groups if
    /// `decide`, resumes what must resume, then runs its ops.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn run_current(&mut self, cx: &Ctx<'_, N>, io: &mut Io<'_, '_>, run: Run, decide: bool) {
        if run.n == 0 {
            return;
        }
        let Runner {
            current,
            pipeline,
            sc,
            reporter,
            pushes,
            delivery,
            prefill,
            prefill_len,
            adopted_at,
            ..
        } = self;
        let Some(plan) = current.as_deref_mut().map(|h| &mut h.plan) else {
            return;
        };
        let queued = !pipeline.queue.is_empty();
        if queued {
            // SAFETY: the caller holds the runner role, and the queue was
            // loaded for the running plan, which the runner holds.
            unsafe { record_queued_start(cx, pipeline, delivery, run.frame) };
        }
        let mut rec = Records {
            pipeline,
            sc,
            pushes,
            delivery,
        };
        // SAFETY: the caller holds the runner role, and the runner holds
        // `plan` as its running plan, which gives R1 for its slots.
        unsafe { groups::begin_run(cx, &*plan, run, decide, *adopted_at, &mut rec, reporter) };
        if queued {
            let end = run.frame + run.n as u64;
            // SAFETY: as for `record_queued_start` above.
            unsafe { settle_queued(cx, rec.pipeline, rec.delivery, end) };
        }
        let prefill = &prefill[..*prefill_len];
        // SAFETY: as above; the runner also holds the scheduled plan whose
        // lines `prefill` names.
        unsafe { run_plan(cx, plan, &mut rec, reporter, io, run, prefill, *adopted_at) };
        self.sc.edit_live = false;
    }

    /// Makes the scheduled plan current at engine frame `frame`, `late` frames
    /// after its requested frame, in the chunk that starts at `start`.
    ///
    /// It starts the plan's growths unless they started at the take, counts
    /// short prefills, discards what dropped event connections carry, records
    /// the edit resets, applies its event ring requests and taps, settles the
    /// timed sends, carries the groups across, applies its edge requests,
    /// starts its inheriting replacements from their older instances (see
    /// `adopt_inherits`), applies the values it carries, loads the values
    /// `call` brings for it, reports the adoption and retires the previous
    /// plan. Last, it calls `on_adopt`, before any gate or op of the plan runs.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn adopt(
        &mut self,
        cx: &Ctx<'_, N>,
        frame: u64,
        late: u64,
        start: u64,
        call: &Call<'_>,
        on_adopt: &mut dyn FnMut(Adoption),
    ) {
        let Some(mut plan) = self.scheduled.take() else {
            return;
        };
        debug_assert!(
            plan.levels.is_empty() || plan.ops.windows(2).all(|w| w[0].level <= w[1].level),
            "ops run level by level"
        );
        debug_assert!(
            plan.op_index
                .iter()
                .all(|o| plan.refs.contains(o.slot, o.inc)),
            "every instance a plan runs is one it refers to"
        );
        let stats = &cx.core.stats;
        if !self.grows_started {
            // SAFETY: R1: the runner holds `plan`.
            unsafe { start_growths(cx.t, &mut self.reporter, stats, &mut plan) };
        }
        self.grows_started = false;
        if !plan.prefill.is_empty() && !MUTANT_PREFILL_SHORT_UNCOUNTED {
            let ahead = frame.saturating_sub(self.take_frame);
            let short = plan
                .prefill
                .iter()
                .filter(|p| u64::from(p.max_tap) > ahead)
                .count();
            stats.add_prefill_short(short as u64);
        }
        self.prefill_len = 0;
        if self.waited {
            if !MUTANT_GROWTH_WAIT_UNCOUNTED {
                stats.add_waited_for_growth();
            }
            self.waited = false;
        }
        // SAFETY: R1: the runner holds both the plan it runs and `plan`, so
        // every event-edge slot either refers to.
        unsafe {
            events::edit_events(
                cx,
                self.current.as_deref().map(|h| &h.plan),
                &plan.plan,
                &mut self.sc,
                &mut self.delivery,
            );
        };
        for req in plan.event_rings.iter_mut() {
            let slot = req.slot;
            let apply = |s: &mut EventSlot<N::Event>| {
                if MUTANT_DETACH_NONEMPTY
                    && req.kind == RingKind::Detach
                    && newer(req.generation, s.generation)
                    && let Some(r) = s.ring.as_mut()
                {
                    // The mutant empties the ring so the detach applies, and
                    // its events are lost.
                    let _ = r.clear();
                }
                s.apply(req)
            };
            // SAFETY: R1: the runner now holds `plan`, which refers to every
            // event-edge slot its requests name (`Plan::validate`). The
            // closure touches only this slot.
            let back = unsafe { cx.core.event_slots.with_slot(slot, apply) };
            if let Some((generation, ring)) = back {
                if MUTANT_RING_DROPPED_ON_AUDIO {
                    // The mutant frees the ring here, on the audio thread.
                    drop(ring);
                } else {
                    let report = Report::EventRingBack {
                        slot,
                        generation,
                        ring,
                    };
                    self.reporter.send(report, stats);
                }
            }
        }
        for e in plan.event_edges.iter() {
            let tap = e.tap;
            // SAFETY: R1: the plan refers to the slot of each of its event
            // connections. The closure touches only this slot.
            unsafe { cx.core.event_slots.with_slot(e.slot, |s| s.tap = tap) };
        }
        let n_in = plan.event_ins.len().min(self.sc.susp_reset.len());
        self.sc.susp_reset[..n_in].fill(false);
        let n_ops = plan.ops.len().min(self.sc.seg_at.len());
        self.sc.seg_at[..n_ops].fill(NONE);
        for (gi, g) in plan.groups.iter().enumerate() {
            if !g.segment.is_empty()
                && let Some(x) = self.sc.seg_at.get_mut(g.segment.start as usize)
            {
                *x = gi as u32;
            }
        }
        self.pipeline
            .adopt(&plan.plan, frame, start, &mut self.delivery);
        {
            let mut rec = Records {
                pipeline: &mut self.pipeline,
                sc: &mut self.sc,
                pushes: &mut self.pushes,
                delivery: &mut self.delivery,
            };
            // SAFETY: R1: the runner holds both plans. Edge requests have not
            // been applied yet, so edges into asleep readers are caught up
            // first.
            unsafe {
                groups::adopt_groups(
                    cx,
                    self.current.as_deref().map(|h| &h.plan),
                    &plan.plan,
                    frame,
                    &mut rec,
                    &mut self.reporter,
                );
            };
        }
        let fl = cx.fl;
        let exact = cx.core.config.tap_crossing == TapCrossing::AtAdoption;
        let mut deferred = 0_u64;
        for s in plan.starts.iter() {
            // SAFETY: R1: the runner holds `plan`, which refers to every edge
            // its requests name. The closure touches only this edge.
            let a = unsafe { cx.t.with_edge(s.slot, |e| e.apply(s, fl, exact)) };
            deferred += u64::from(a.deferred);
        }
        stats.add_retaps_deferred(deferred);
        if !(MUTANT_INHERIT_HOOK_EARLY && frame != start) {
            let cur = self.current.as_deref().map(|h| &h.plan);
            // SAFETY: R1: the runner holds both plans. The plan it runs has
            // rendered every frame before `frame` and is retired below, and
            // `plan` runs no source of its inheritances.
            unsafe { adopt_inherits(cx, cur, &plan.plan, &mut self.reporter) };
        }
        for c in plan
            .carried
            .iter()
            .filter(|_| !MUTANT_CARRIED_PARAM_SKIPPED)
        {
            let w = Window {
                slot: c.slot,
                inc: c.inc,
                lead: c.lead,
                start: frame,
                end: frame,
            };
            let (p, d) = (&mut self.pipeline, &mut self.delivery);
            // SAFETY: R1: the runner holds `plan`, which runs the instance as
            // a live op, so its released flag is clear.
            unsafe { record_value(cx, p, d, &w, c.index, c.value) };
        }
        let id = plan.id;
        let old = self.current.replace(plan);
        // What the previous plan's values had not reached by now is dropped.
        self.load_queue(call, frame);
        if MUTANT_AUDIO_PARAM_TO_GHOST && let Some(o) = old.as_deref() {
            self.pipeline.queue.load(id, &o.nodes, call, frame);
        }
        if MUTANT_AUDIO_PARAM_BEFORE_CARRIED && let Some(h) = self.current.as_deref() {
            self.pipeline.queue.carried_last(&h.carried, frame);
        }
        self.adopt_frame = frame;
        self.adopted_at = if MUTANT_ADOPTED_AT_SCHEDULED_FRAME {
            frame - late
        } else {
            frame
        };
        stats.set_current(id);
        if late > 0 {
            stats.add_late(late);
        }
        self.reporter
            .send(Report::Adopted { id, frame, late }, stats);
        if let Some(old) = old {
            if MUTANT_RETIRE_PUSH_EARLY {
                let mut probe = [NONE; 8];
                for (p, r) in probe.iter_mut().zip(old.refs.slots.iter()) {
                    *p = r.slot;
                }
                self.reporter.send(Report::Retired(old), stats);
                for &slot in probe.iter().filter(|&&s| s != NONE) {
                    // SAFETY: none. This mutant breaks R1 on purpose: it
                    // touches the retired plan's states after handing the
                    // plan back. Loom must report the race.
                    unsafe {
                        cx.t.with_state(slot, |d| {
                            let _ = d.split().0.is_some();
                        });
                    };
                }
            } else {
                self.reporter.send(Report::Retired(old), stats);
            }
        }
        let calls = if (MUTANT_ON_ADOPT_EARLY && frame != start)
            || (MUTANT_ON_ADOPT_SKIPPED_AT_START && frame == call.start)
        {
            0
        } else if MUTANT_ON_ADOPT_TWICE {
            2
        } else {
            1
        };
        for _ in 0..calls {
            on_adopt(adoption(id, frame, call));
        }
    }

    /// Takes one growth step on every line the current plan grows
    /// (`TapCrossing::Settle`).
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn step_growth(&mut self, cx: &Ctx<'_, N>) {
        let Runner {
            current, reporter, ..
        } = self;
        let Some(plan) = current.as_deref() else {
            return;
        };
        // SAFETY: R1: the current plan refers to every line it grows.
        unsafe { step_lines(cx, reporter, plan.grows.iter().map(|g| g.line)) };
    }

    /// Takes one growth step on every line of every plan held
    /// (`TapCrossing::AtAdoption`). A line in both plans is stepped twice.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn step_held(&mut self, cx: &Ctx<'_, N>) {
        let Runner {
            current,
            scheduled,
            reporter,
            retired_lines,
            retired_len,
            ..
        } = self;
        for plan in [current.as_deref(), scheduled.as_deref()]
            .into_iter()
            .flatten()
        {
            // SAFETY: R1: the runner holds `plan`, which refers to every line
            // it grows.
            unsafe { step_lines(cx, reporter, plan.grows.iter().map(|g| g.line)) };
        }
        if MUTANT_GROWTH_STEPS_RETIRED_PLAN {
            let lines = retired_lines[..*retired_len].iter().copied();
            // SAFETY: none. This mutant breaks R1 on purpose: it steps lines
            // of plans already handed back. Loom must report the race.
            unsafe { step_lines(cx, reporter, lines) };
        }
    }

    /// Hands every plan the runner holds back to control as `Retired`, and
    /// drops every message it holds or the ring still carries, returning the
    /// credits and counting what was dropped.
    ///
    /// Control calls it at shutdown while it holds the runner role, then
    /// collects the reports on its own thread.
    pub(crate) fn retire_all(&mut self, core: &Core<N>) {
        for plan in [self.scheduled.take(), self.current.take()]
            .into_iter()
            .flatten()
        {
            self.reporter.send(Report::Retired(plan), &core.stats);
        }
        let (params, events) = self.pipeline.drop_all(&core.credits, &core.seek_credits);
        core.stats.add_dropped(params);
        let gone = DeliveryStats {
            events_dropped_gone: u64::from(events),
            ..DeliveryStats::default()
        };
        core.stats.add_delivery(&gone);
        self.sc.edit_live = false;
        self.prefill_len = 0;
        self.retired_len = 0;
        self.grows_started = false;
        self.waited = false;
    }
}

/// The shared core plus the runner, shared by [`Audio`](crate::Audio) and
/// [`Control`](crate::Control).
///
/// The runner cell is reached in only two ways:
/// - inside [`Owner::run_callback`](crate::owner::Owner::run_callback), by
///   the callback;
/// - through [`Engine::with_runner`], by control after `try_take`.
pub(crate) struct Engine<N: Node> {
    pub(crate) core: Core<N>,
    runner: UnsafeCell<Runner<N>>,
}

// SAFETY: the runner cell is accessed only by whoever holds the ownership
// word: the callback between its Acquire entry and its Release exit, or
// control between its Acquire `try_take` and its Release `release_control`.
// Those intervals never overlap, and each hand-over is a release/acquire
// pair. So the runner is used by one thread at a time, which needs
// `Runner<N>: Send`. `Core<N>` is shared as it is, which needs it to be
// `Sync`.
unsafe impl<N: Node> Sync for Engine<N>
where
    Runner<N>: Send,
    Core<N>: Sync,
{
}

impl<N: Node> Engine<N> {
    /// Joins a core and the only runner for it.
    pub(crate) fn new(core: Core<N>, runner: Runner<N>) -> Self {
        Engine {
            core,
            runner: UnsafeCell::new(runner),
        }
    }

    /// The device callback, with the values queued on the audio thread for
    /// it.
    ///
    /// It renders if control does not own the runner. Otherwise it writes
    /// silence, and counts the call and the values it discards.
    /// `on_adopt` is called only if it renders.
    pub(crate) fn callback(
        &self,
        mut io: Io<'_, '_>,
        queued: &[QueuedParam],
        on_adopt: &mut dyn FnMut(Adoption),
    ) -> Processed {
        let core = &self.core;
        let runner = &self.runner;
        let result = core.owner.run_callback(|| {
            runner.with_mut(|p| {
                // UnsafeCell access: the ownership word is RUNNING for the
                // whole closure, so neither control nor another callback can
                // access the runner.
                // SAFETY: `p` points to the runner owned by `self`, and the
                // access is exclusive (see above).
                let runner = unsafe { &mut *p };
                // SAFETY: the callback holds the runner role, and an engine
                // holds the only runner for its core.
                unsafe { runner.process(core, &mut io, queued, on_adopt) }
            })
        });
        match result {
            Some(done) => done,
            None => {
                silence(&mut io);
                core.stats.add_params_discarded(queued.len() as u64);
                core.stats.add_silent();
                Processed::SilentControlOwns
            }
        }
    }

    /// Calls `f` with the runner and the core, for control.
    ///
    /// # Safety
    ///
    /// Control holds the runner role: `core.owner.try_take` succeeded, and
    /// `release_control` has not been called since. Neither may happen
    /// while `f` runs.
    pub(crate) unsafe fn with_runner<R>(&self, f: impl FnOnce(&mut Runner<N>, &Core<N>) -> R) -> R {
        let core = &self.core;
        self.runner.with_mut(|p| {
            // UnsafeCell access: control holds the ownership word (caller),
            // so no callback can enter and access the runner.
            // SAFETY: `p` points to the runner owned by `self`, and the access
            // is exclusive (see above).
            let runner = unsafe { &mut *p };
            f(runner, core)
        })
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::audio::Audio;
    use crate::config::Env;
    use crate::control::Control;
    use crate::desc::{Description, GroupId};
    use crate::event::Incoming;
    use crate::ids::NodeId;
    use crate::node::{EventPorts, GateContext, Ports, Resume};
    use crate::time::{Change, Time};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{
        AtomicU64 as StdAtomicU64, AtomicUsize as StdAtomicUsize, Ordering as StdOrdering,
    };

    #[test]
    fn adoption_points() {
        assert_eq!(adoption_point(When::Asap, 100, 64), Some((0, 0)));
        assert_eq!(adoption_point(When::AtFrame(100), 100, 64), Some((0, 0)));
        assert_eq!(adoption_point(When::AtFrame(90), 100, 64), Some((0, 10)));
        assert_eq!(adoption_point(When::AtFrame(130), 100, 64), Some((30, 0)));
        assert_eq!(adoption_point(When::AtFrame(163), 100, 64), Some((63, 0)));
        assert_eq!(adoption_point(When::AtFrame(164), 100, 64), None);
    }

    #[test]
    fn input_copy_pads_with_silence() {
        let mut dst = [9.0_f32; 4];
        copy_input(&mut dst, &[1.0, 2.0, 3.0], 1);
        assert_eq!(dst, [2.0, 3.0, 0.0, 0.0]);
        copy_input(&mut dst, &[1.0], 5);
        assert_eq!(dst, [0.0; 4]);
    }

    #[test]
    fn silence_zeroes_every_output() {
        let mut a = [1.0_f32; 4];
        let mut b = [2.0_f32; 2];
        let mut outs: [&mut [f32]; 2] = [&mut a, &mut b];
        let mut io = Io {
            frames: 3,
            inputs: &[],
            outputs: &mut outs,
        };
        silence(&mut io);
        assert_eq!(a, [0.0, 0.0, 0.0, 1.0], "only `frames` frames");
        assert_eq!(b, [0.0, 0.0], "a short channel is zeroed whole");
    }

    #[test]
    fn a_forced_gone_edge_keeps_its_tap_move() {
        let mut e = EdgeSlot::EMPTY;
        e.fade = Fade::STEADY;
        e.queued = Some(crate::shared::Queued {
            tap: 4,
            wait_line: NONE,
            fresh: crate::plan::FreshRead::Silence,
            exact: false,
        });
        force_gone(&mut e);
        assert!(e.is_gone());
        assert_eq!(e.queued, None);
        assert_eq!(e.next.map(|q| q.tap), Some(4));
    }

    // ===== events, end to end =====

    const LOG: usize = 32;
    const FEED_CHANGED: u16 = 201;
    const LEAVING: u16 = 202;
    const SEEK: u16 = 203;
    const SUSPENDED: u16 = 204;

    /// What a sink saw, without allocating on the audio thread.
    struct Log {
        items: [StdAtomicU64; LOG],
        len: StdAtomicUsize,
    }

    impl Log {
        fn new() -> StdArc<Log> {
            StdArc::new(Log {
                items: core::array::from_fn(|_| StdAtomicU64::new(0)),
                len: StdAtomicUsize::new(0),
            })
        }

        fn push(&self, v: u64) {
            let i = self.len.fetch_add(1, StdOrdering::SeqCst);
            if let Some(s) = self.items.get(i) {
                s.store(v, StdOrdering::SeqCst);
            }
        }

        fn take(&self) -> Vec<u64> {
            let n = self.len.swap(0, StdOrdering::SeqCst).min(LOG);
            (0..n)
                .map(|i| self.items[i].load(StdOrdering::SeqCst))
                .collect()
        }
    }

    /// One item seen at engine frame `frame`.
    fn rec(frame: u64, feed: u16, code: u16, late: bool, deferred: bool) -> u64 {
        (frame << 32)
            | (u64::from(feed) << 20)
            | (u64::from(late) << 17)
            | (u64::from(deferred) << 16)
            | u64::from(code)
    }

    fn on(frame: u64, code: u16) -> u64 {
        rec(frame, 0, code, false, false)
    }

    fn code(kind: Incoming<u8>) -> u16 {
        match kind {
            Incoming::Event(v) => u16::from(v),
            Incoming::Reset(ResetCause::FeedChanged) => FEED_CHANGED,
            Incoming::Reset(ResetCause::Leaving) => LEAVING,
            Incoming::Reset(ResetCause::Seek) => SEEK,
            Incoming::Reset(ResetCause::Suspended) => SUSPENDED,
        }
    }

    enum T {
        /// Silence out, with a latency.
        Src(u32),
        /// Forwards every event from its input to its output.
        Seq,
        /// Logs every item on its input; silence out.
        Sink(StdArc<Log>),
    }

    impl Node for T {
        type State = ();
        type Event = u8;
        fn ports(&self) -> Ports<'_> {
            match self {
                T::Src(_) => Ports::new(&[], &[1]),
                T::Seq => Ports::NONE,
                T::Sink(_) => Ports::new(&[1], &[1]),
            }
        }
        fn event_ports(&self) -> EventPorts {
            match self {
                T::Src(_) => EventPorts::NONE,
                T::Seq => EventPorts::new(1, 1),
                T::Sink(_) => EventPorts::new(1, 0),
            }
        }
        fn latency(&self) -> u32 {
            match self {
                T::Src(l) => *l,
                _ => 0,
            }
        }
        fn compatible_with(&self, older: &Self) -> bool {
            core::mem::discriminant(self) == core::mem::discriminant(older)
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), cx: &mut Process<'_, u8>) {
            match self {
                T::Src(_) => cx.outputs().port(0).fill(0.0),
                T::Seq => {
                    let mut p = cx.parts();
                    let items = p.events_in.port(0);
                    let mut out = p.events_out.port(0);
                    for e in items {
                        if let Incoming::Event(v) = e.kind {
                            let _ = out.push(e.frame, v);
                        }
                    }
                }
                T::Sink(log) => {
                    let base = cx.frame();
                    for e in cx.events_in().port(0) {
                        let frame = base + u64::from(e.frame);
                        log.push(rec(frame, e.feed, code(e.kind), e.late, e.deferred));
                    }
                    cx.outputs().port(0).fill(0.0);
                }
            }
        }
    }

    const SRC: NodeId = NodeId(1);
    const SEQ: NodeId = NodeId(2);
    const SINK: NodeId = NodeId(3);

    fn cfg() -> Config {
        let mut c = Config::new(48_000, 16);
        c.fade_frames = 16;
        c.max_nodes = 8;
        c.max_connections = 8;
        c.max_fading_nodes = 8;
        c.max_fading_connections = 8;
        c.max_delay_lines = 8;
        c.max_event_connections = 8;
        c.max_events_per_output = 8;
        c.max_events_per_input = 8;
        c.timed_send_capacity = 16;
        c.send_queue_len = 16;
        c.seek_queue_len = 2;
        c
    }

    fn engine(c: Config) -> (Control<T>, Audio<T>) {
        crate::new::<T>(c).expect("a valid config")
    }

    fn blocks(audio: &mut Audio<T>, n: usize) {
        for _ in 0..n {
            let mut out = [0.0_f32; 16];
            let inputs: [&[f32]; 0] = [];
            let mut outs: [&mut [f32]; 1] = [&mut out];
            let done = audio.process(Io::new(16, &inputs, &mut outs));
            assert_eq!(done, Processed::Rendered);
        }
    }

    /// `src (64) -> out`, `sink -> out`, control feeds the sink.
    fn direct(log: &StdArc<Log>) -> Description<T> {
        let mut d = Description::new();
        d.add(SRC, T::Src(64))
            .add(SINK, T::Sink(log.clone()))
            .connect_output(SRC.port(0), 0)
            .connect_output(SINK.port(0), 0)
            .connect_sends(SINK.port(0));
        d
    }

    /// `src (10) -> sink -> out`, control feeds `seq`, and with `events`
    /// `seq` feeds the sink through a connection delayed by 10.
    fn delayed(log: &StdArc<Log>, events: bool) -> Description<T> {
        let mut d = Description::new();
        d.add(SRC, T::Src(10))
            .add(SEQ, T::Seq)
            .add(SINK, T::Sink(log.clone()))
            .connect(SRC.port(0), SINK.port(0))
            .connect_sends(SEQ.port(0))
            .connect_output(SINK.port(0), 0);
        if events {
            d.connect_events(SEQ.port(0), SINK.port(0));
        }
        d
    }

    #[test]
    fn heard_sends_arrive_at_frame_minus_lead() {
        let log = Log::new();
        let (mut control, mut audio) = engine(cfg());
        control.publish(direct(&log), When::Asap).expect("compiles");
        assert_eq!(control.lead(SINK), Some(64));
        assert_eq!(control.send(SINK, 0, 5, Time::Heard(200)), Ok(()));
        assert_eq!(control.send(SINK, 0, 6, Time::Processing(30)), Ok(()));
        blocks(&mut audio, 16);
        assert_eq!(log.take(), vec![on(30, 6), on(136, 5)]);
        let s = control.status();
        assert_eq!((s.delivery.events_late, s.delivery.events_deferred), (0, 0));
    }

    #[test]
    fn pushes_reach_downstream_through_a_delay_ring_in_the_same_run() {
        let log = Log::new();
        let (mut control, mut audio) = engine(cfg());
        let info = control
            .publish(delayed(&log, true), When::Asap)
            .expect("compiles");
        assert_eq!(info.ring_event_connections, 1);
        assert_eq!(control.lead(SEQ), Some(10));
        assert_eq!(control.send(SEQ, 0, 1, Time::Processing(50)), Ok(()));
        assert_eq!(control.send(SEQ, 0, 2, Time::Processing(50)), Ok(()));
        assert_eq!(control.send(SEQ, 0, 3, Time::Heard(100)), Ok(()));
        blocks(&mut audio, 8);
        assert_eq!(log.take(), vec![on(60, 1), on(60, 2), on(100, 3)]);
    }

    #[test]
    fn inputs_merge_by_frame_then_resets_then_feed() {
        let log = Log::new();
        let (s1, s2) = (NodeId(4), NodeId(5));
        let (mut control, mut audio) = engine(cfg());
        let mut d = Description::new();
        d.add(s1, T::Seq)
            .add(s2, T::Seq)
            .add(SINK, T::Sink(log.clone()))
            .connect_sends(s1.port(0))
            .connect_sends(s2.port(0))
            .connect_events(s1.port(0), SINK.port(0))
            .connect_sends(SINK.port(0))
            .connect_events(s2.port(0), SINK.port(0))
            .connect_output(SINK.port(0), 0);
        control.publish(d, When::Asap).expect("compiles");
        let at = Time::Processing(40);
        assert_eq!(control.send(s2, 0, 1, at), Ok(()));
        assert_eq!(control.send(SINK, 0, 2, at), Ok(()));
        assert_eq!(control.send(s1, 0, 3, at), Ok(()));
        assert_eq!(control.send(s1, 0, 4, Time::Processing(10)), Ok(()));
        assert_eq!(control.reset_all(at), Ok(()));
        blocks(&mut audio, 4);
        assert_eq!(
            log.take(),
            vec![
                on(10, 4),
                on(40, SEEK),
                rec(40, 0, 3, false, false),
                rec(40, 1, 2, false, false),
                rec(40, 2, 1, false, false),
            ]
        );
        assert_eq!(control.status().delivery.resets, 3, "one per input");
        assert_eq!(control.reset_all(at), Ok(()), "the seek credit came back");
    }

    #[test]
    fn a_removed_connection_cuts_its_items_and_resets_its_destination() {
        let log = Log::new();
        let (mut control, mut audio) = engine(cfg());
        control
            .publish(delayed(&log, true), When::Asap)
            .expect("compiles");
        assert_eq!(control.send(SEQ, 0, 9, Time::Processing(10)), Ok(()));
        blocks(&mut audio, 1);
        assert!(log.take().is_empty(), "the item is still in the ring");
        control
            .publish(delayed(&log, false), When::Asap)
            .expect("compiles");
        blocks(&mut audio, 2);
        assert_eq!(log.take(), vec![on(16, FEED_CHANGED)]);
        assert_eq!(control.status().delivery.events_cut_by_edit, 1);
    }

    #[test]
    fn a_removed_node_is_told_it_is_leaving() {
        let log = Log::new();
        let (mut control, mut audio) = engine(cfg());
        let mut d = Description::new();
        d.add(SINK, T::Sink(log.clone()))
            .connect_sends(SINK.port(0))
            .connect_output(SINK.port(0), 0);
        control.publish(d, When::Asap).expect("compiles");
        blocks(&mut audio, 1);
        assert!(log.take().is_empty());
        let info = control
            .publish(Description::new(), When::Asap)
            .expect("compiles");
        assert_eq!(info.fading_nodes, 1);
        blocks(&mut audio, 2);
        assert_eq!(log.take(), vec![on(16, LEAVING)]);
    }

    #[test]
    fn deferral_and_lateness_are_flagged_and_counted_apart() {
        let log = Log::new();
        let mut c = cfg();
        c.max_events_per_input = 2;
        let (mut control, mut audio) = engine(c);
        let mut d = Description::new();
        d.add(SINK, T::Sink(log.clone()))
            .connect_sends(SINK.port(0))
            .connect_output(SINK.port(0), 0);
        control.publish(d, When::Asap).expect("compiles");
        for v in 1..=3 {
            assert_eq!(control.send(SINK, 0, v, Time::Processing(5)), Ok(()));
        }
        blocks(&mut audio, 1);
        assert_eq!(control.send(SINK, 0, 4, Time::Processing(3)), Ok(()));
        blocks(&mut audio, 1);
        assert_eq!(
            log.take(),
            vec![
                on(5, 1),
                on(5, 2),
                rec(16, 0, 4, true, false),
                rec(16, 0, 3, false, true),
            ]
        );
        let s = control.status().delivery;
        assert_eq!((s.events_late, s.events_deferred), (1, 1));
    }

    #[test]
    fn a_full_delay_ring_refuses_pushes() {
        let log = Log::new();
        let mut c = cfg();
        c.delayed_events_per_connection = 2;
        let (mut control, mut audio) = engine(c);
        control
            .publish(delayed(&log, true), When::Asap)
            .expect("compiles");
        for v in 1..=3 {
            let at = Time::Processing(u64::from(v));
            assert_eq!(control.send(SEQ, 0, v, at), Ok(()));
        }
        blocks(&mut audio, 2);
        assert_eq!(log.take(), vec![on(11, 1), on(12, 2)]);
        assert_eq!(control.status().pushes.delay_full, 1);
    }

    // ===== the early return of `edit_events` (version 0.3.1) =====

    /// `src (10) -> sink` and `src -> out`; control feeds `seq`, which feeds
    /// the sink through a connection delayed by 10. The sink reaches no
    /// output, so it leaves no ghost when it is removed.
    fn unheard(log: &StdArc<Log>) -> Description<T> {
        let mut d = Description::new();
        d.add(SRC, T::Src(10))
            .add(SEQ, T::Seq)
            .add(SINK, T::Sink(log.clone()))
            .connect(SRC.port(0), SINK.port(0))
            .connect_output(SRC.port(0), 0)
            .connect_sends(SEQ.port(0))
            .connect_events(SEQ.port(0), SINK.port(0));
        d
    }

    /// `src (10) -> out` alone: no event input anywhere.
    fn no_event_inputs(_log: &StdArc<Log>) -> Description<T> {
        let mut d = Description::new();
        d.add(SRC, T::Src(10)).connect_output(SRC.port(0), 0);
        d
    }

    /// `src (10) -> sink -> out`, control feeds the sink.
    fn fed_sink(log: &StdArc<Log>) -> Description<T> {
        let mut d = Description::new();
        d.add(SRC, T::Src(10))
            .add(SINK, T::Sink(log.clone()))
            .connect(SRC.port(0), SINK.port(0))
            .connect_output(SINK.port(0), 0)
            .connect_sends(SINK.port(0));
        d
    }

    /// A plan to adopt after `unheard`.
    type Edit = fn(&StdArc<Log>) -> Description<T>;

    /// Adopts `to` after `unheard` while an item is still in the delayed ring,
    /// with the early return of `edit_events`, or, with `full_walk`, without
    /// it. Returns what the sink saw, the delivery counts, and whether the
    /// plan had no fading node.
    fn edit(to: Edit, full_walk: bool) -> (Vec<u64>, [u64; 5], bool) {
        events::FULL_WALK.with(|f| f.set(full_walk));
        let log = Log::new();
        let (mut control, mut audio) = engine(cfg());
        control
            .publish(unheard(&log), When::Asap)
            .expect("compiles");
        assert_eq!(control.send(SEQ, 0, 9, Time::Processing(10)), Ok(()));
        // Pushed at 10, due at 10 + 10 = 20: still in the ring at 16.
        blocks(&mut audio, 1);
        let info = control.publish(to(&log), When::Asap).expect("compiles");
        // Refused when the plan has no sink; delivered at 40 otherwise.
        let _ = control.send(SINK, 0, 7, Time::Processing(40));
        blocks(&mut audio, 3);
        events::FULL_WALK.with(|f| f.set(false));
        let d = control.status().delivery;
        let counts = [
            d.events_cut_by_edit,
            d.resets,
            d.events_late,
            d.events_deferred,
            d.events_dropped_gone,
        ];
        (log.take(), counts, info.fading_nodes == 0)
    }

    #[test]
    fn the_early_return_of_edit_events_changes_nothing() {
        for to in [no_event_inputs as Edit, fed_sink] {
            assert_eq!(edit(to, false), edit(to, true));
        }
    }

    #[test]
    fn a_plan_without_event_inputs_still_cuts_the_dropped_rings() {
        let (seen, counts, no_ghost) = edit(no_event_inputs, false);
        assert!(no_ghost, "the removed nodes could not be heard");
        assert!(seen.is_empty());
        assert_eq!(counts[0], 1, "the item in the ring is cut and counted");
    }

    // ===== groups, end to end =====

    /// What a member saw.
    #[derive(Default)]
    struct Seen {
        processed: StdAtomicUsize,
        resumes: StdAtomicUsize,
        resumed_frames: StdAtomicU64,
        resumed_since: StdAtomicU64,
        adopted_at: StdAtomicU64,
    }

    enum Gn {
        /// Runs its group while parameter 0 is above 0.5.
        Gate,
        /// Outputs 1.0, and records what it sees.
        Member(StdArc<Seen>),
    }

    impl Node for Gn {
        type State = ();
        type Event = ();
        fn ports(&self) -> Ports<'_> {
            match self {
                Gn::Gate => Ports::NONE,
                Gn::Member(_) => Ports::new(&[], &[1]),
            }
        }
        fn param_count(&self) -> u16 {
            match self {
                Gn::Gate => 1,
                Gn::Member(_) => 0,
            }
        }
        fn param_default(&self, _index: crate::ids::ParamIndex) -> f64 {
            1.0
        }
        fn compatible_with(&self, older: &Self) -> bool {
            core::mem::discriminant(self) == core::mem::discriminant(older)
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), cx: &mut Process<'_>) {
            if let Gn::Member(seen) = self {
                seen.processed.fetch_add(1, StdOrdering::SeqCst);
                seen.adopted_at.store(cx.adopted_at(), StdOrdering::SeqCst);
                cx.outputs().port(0).fill(1.0);
            }
        }
        fn gate(&self, _state: &(), cx: &GateContext<'_>) -> bool {
            cx.param(0) > 0.5
        }
        fn resume(&self, _state: &mut (), resume: Resume) {
            if let Gn::Member(seen) = self {
                seen.resumes.fetch_add(1, StdOrdering::SeqCst);
                seen.resumed_frames
                    .store(resume.frames, StdOrdering::SeqCst);
                seen.resumed_since.store(resume.since, StdOrdering::SeqCst);
            }
        }
    }

    const GATE: NodeId = NodeId(10);
    const MEMBER: NodeId = NodeId(11);

    fn gn_block(audio: &mut Audio<Gn>) -> [f32; 16] {
        let mut out = [9.0_f32; 16];
        let inputs: [&[f32]; 0] = [];
        let mut outs: [&mut [f32]; 1] = [&mut out];
        let done = audio.process(Io::new(16, &inputs, &mut outs));
        assert_eq!(done, Processed::Rendered);
        out
    }

    #[test]
    fn a_gate_suspends_and_resumes_its_group() {
        let mut c = Config::new(48_000, 16);
        c.fade_frames = 0;
        c.max_nodes = 4;
        c.max_connections = 4;
        c.max_fading_nodes = 4;
        c.max_fading_connections = 4;
        c.max_delay_lines = 4;
        let (mut control, mut audio) = crate::new::<Gn>(c).expect("a valid config");
        let seen = StdArc::new(Seen::default());
        let mut d = Description::new();
        d.add(GATE, Gn::Gate)
            .add(MEMBER, Gn::Member(seen.clone()))
            .connect_output(MEMBER.port(0), 0)
            .group(GroupId(1), GATE, [MEMBER]);
        control.publish(d, When::Asap).expect("compiles");
        assert_eq!(gn_block(&mut audio), [1.0; 16]);
        assert_eq!(seen.adopted_at.load(StdOrdering::SeqCst), 0);
        MEMBER_VISITS.with(|v| v.set(0));

        let off = Change::Step(0.0);
        assert_eq!(control.set_param(GATE, 0, off, Time::Now), Ok(()));
        assert_eq!(
            gn_block(&mut audio),
            [1.0; 16],
            "decided at 16 with the records before the change"
        );
        let before = seen.processed.load(StdOrdering::SeqCst);
        assert_eq!(gn_block(&mut audio), [0.0; 16], "suspended at 32");
        let on = Change::Step(1.0);
        assert_eq!(control.set_param(GATE, 0, on, Time::Now), Ok(()));
        assert_eq!(gn_block(&mut audio), [0.0; 16], "still suspended at 48");
        assert_eq!(seen.processed.load(StdOrdering::SeqCst), before);
        assert_eq!(MEMBER_VISITS.with(Cell::get), 0, "no member op was visited");
        assert_eq!(gn_block(&mut audio), [1.0; 16], "resumed at 64");
        assert_eq!(seen.resumes.load(StdOrdering::SeqCst), 1);
        assert_eq!(seen.resumed_frames.load(StdOrdering::SeqCst), 32);
        assert_eq!(seen.resumed_since.load(StdOrdering::SeqCst), 32);
        let stats = control.group_stats(GroupId(1)).expect("the group exists");
        assert_eq!((stats.suspended_runs, stats.frames_skipped), (2, 32));
        assert_eq!(stats.wakes, 0);
    }
}
