//! The block: everything the audio thread does in one call.
//!
//! # One call of `process`
//!
//! 1. **Zero every application output** for the call's frames.
//! 2. **Pop messages from control** into the private inbox. This comes
//!    before step 3, so a message sent after a publish is judged against
//!    that plan.
//! 3. **Take from the mailbox.** A plan already waiting is retired.
//! 4. **Cut the call into chunks** of at most `max_block` frames. For each
//!    chunk:
//!    1. find the adoption point of the scheduled plan, and adopt at 0 if
//!       that is the point;
//!    2. take one growth step on every line the running plan grows;
//!    3. route the collected messages into the timed-send store, the
//!       retractions and the seek ring;
//!    4. run, split at the adoption point if it falls inside;
//!    5. end the chunk: retire seek markers every op is past, give credits
//!       back, and add the chunk's counts to the statistics.
//! 5. **Publish the engine frame.**
//!
//! # Adoption
//!
//! Besides growths, edge requests and ring requests, an adoption:
//! - discards the items still in the rings of event connections the new
//!   plan drops, and counts them;
//! - records an edit reset for every event input whose feeds changed
//!   (`FeedChanged`: a connection or control feed removed, a source removed
//!   or replaced, or the feeds reordered), or whose live instance became a
//!   ghost (`Leaving`). The new plan's first run delivers them at frame 0;
//! - sets each event connection's tap;
//! - fixes the frames of `Now` sends that waited for it, and drops the sends
//!   it shows gone.
//!
//! # One op's events in a run
//!
//! 1. **Outputs.** Each output's room is its region and the free entries of
//!    every ring it feeds.
//! 2. **Inputs.** A direct input with no reset reads its source's output
//!    region. Every other input is merged into its own region: the waiting
//!    sources (rings, control's sends, a detached ring's source) are staged
//!    at the region's end, within `max_events_per_input`, then everything is
//!    merged from the region's start by (frame, resets first, feed). The
//!    writes never overtake an unread staged item, because the region has
//!    room for every item.
//! 3. **Parameters** due in the run are taken from the store.
//! 4. **The node runs.** Then each push goes into every ring its port feeds,
//!    at `max(frame + tap, last)`, so one connection never reorders.
//!
//! # Safety
//!
//! Every access to the shared tables is made with the *runner role*. Each
//! access cites rule R1 of `shared.rs`: a plan the runner holds refers to the
//! slot. The audio buffer views rest on `Plan::validate`, and so do the
//! event views: the regions an op writes are disjoint from each other and
//! from every region it reads.

use core::mem::MaybeUninit;

use crate::audio::{Io, Processed};
use crate::config::Config;
use crate::control::DeliveryStats;
use crate::delay::{Gain, mix_slice};
use crate::event::{
    EventIn, EventInputs, EventOutputs, InSpan, Incoming, OutCursor, PushTally, ResetCause,
};
use crate::fade::FadeTable;
use crate::node::Node;
use crate::params::{Chunk, Lookup, Pipeline, Window, apply_events};
use crate::plan::{
    Edge, EventEdge, EventFeed, EventInKind, EventInPort, EventOutPort, InKind, InPort, NONE, Op,
    OpIndex, OutPort, Plan, RingKind, Watch, When,
};
use crate::process::{Arena, ParamEvent, Process, ProcessParts};
use crate::shared::{Core, EdgeSlot, EventSlot, Report, Reporter, SlotData, Tables, newer};
use crate::sync::UnsafeCell;

/// Mutant: hand a retired plan back before the runner's last access to its slots.
const MUTANT_RETIRE_PUSH_EARLY: bool = cfg!(leyline_mutant = "retire_push_early");
/// Mutant: report a released ghost before the runner's last access to its state.
const MUTANT_GHOST_DONE_EARLY: bool = cfg!(leyline_mutant = "ghost_done_early");
/// Mutant: at one frame, a higher feed position merges first.
const MUTANT_FEED_ORDER_REVERSED: bool = cfg!(leyline_mutant = "merge_feed_order_reversed");
/// Mutant: at one frame, resets merge after the events.
const MUTANT_RESET_AFTER_EVENTS: bool = cfg!(leyline_mutant = "merge_reset_after_events");
/// Mutant: a push enters a ring without its connection's tap.
const MUTANT_EDGE_UNCOMPENSATED: bool = cfg!(leyline_mutant = "event_edge_uncompensated");
/// Mutant: a push enters a ring at `frame + tap`, even before the last item
/// of its connection.
const MUTANT_SKIP_ORDER_CLAMP: bool = cfg!(leyline_mutant = "delay_skip_order_clamp");
/// Mutant: a draining connection (tap 0, ring not yet detached) delivers new
/// pushes directly instead of behind the ring.
const MUTANT_DRAIN_BYPASSES_RING: bool = cfg!(leyline_mutant = "drain_bypasses_ring");
/// Mutant: a removed connection or control feed resets nothing.
const MUTANT_RESET_SKIP_REMOVED: bool = cfg!(leyline_mutant = "reset_skip_connection_removed");
/// Mutant: a removed or replaced source resets nothing.
const MUTANT_RESET_SKIP_REPLACED: bool = cfg!(leyline_mutant = "reset_skip_source_replaced");
/// Mutant: reordered feeds reset nothing.
const MUTANT_RESET_SKIP_REORDER: bool = cfg!(leyline_mutant = "reset_skip_reorder");
/// Mutant: an instance that becomes a ghost is not told it is leaving.
const MUTANT_RESET_SKIP_LEAVING: bool = cfg!(leyline_mutant = "reset_skip_leaving");
/// Mutant: a detach takes the ring out even while it holds events, which are
/// lost with it.
const MUTANT_DETACH_NONEMPTY: bool = cfg!(leyline_mutant = "event_ring_detach_nonempty");
/// Mutant: a ring handed back by a ring request is freed on the audio thread.
const MUTANT_RING_DROPPED_ON_AUDIO: bool = cfg!(leyline_mutant = "event_ring_dropped_on_audio");

/// What an edge reads in one run: up to two taps with their gains, in
/// summation order.
type Reads = [Option<(u32, Gain)>; 2];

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
/// engine frame `start`.
fn adoption_point(when: When, start: u64, len: usize) -> Option<(u32, u64)> {
    match when {
        When::Asap => Some((0, 0)),
        When::AtFrame(f) if f <= start => Some((0, start - f)),
        When::AtFrame(f) if f - start < len as u64 => Some(((f - start) as u32, 0)),
        When::AtFrame(_) => None,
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
}

impl<'r, N: Node> Ctx<'r, N> {
    fn new(core: &'r Core<N>) -> Self {
        Ctx {
            core,
            t: &core.tables,
            fades: &core.fades,
            fl: core.fades.frames(),
            block: core.config.max_block as usize,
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

/// The runner's per-run event records, sized at creation.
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
    /// Event-edge slots of the plan being adopted.
    mark: Box<[bool]>,
    params: Vec<ParamEvent>,
    params_cap: usize,
    /// `max_events_per_input`.
    wait_room: usize,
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
            resets: Vec::with_capacity(seeks + 1),
            seeks: Vec::with_capacity(seeks),
            edit: vec![None; ops * ports].into_boxed_slice(),
            edit_live: false,
            mark: vec![false; config.event_slot_capacity()].into_boxed_slice(),
            params: Vec::with_capacity(params),
            params_cap: params,
            wait_room: wait,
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

/// Prepares edge `slot` for one run. Returns what it reads, or `None` if it
/// is silent in this run, in which case it must not be advanced.
///
/// # Safety
///
/// R1 for `slot` and for every line slot the edge may wait on.
#[inline]
unsafe fn begin_edge<N: Node>(cx: &Ctx<'_, N>, slot: u32) -> Option<Reads> {
    let t = cx.t;
    let line_len = |line: u32| {
        // SAFETY: R1. A line an edge waits on belongs to the edge's source,
        // and every plan holding the edge holds that line. No mutable access
        // to any line is in progress while an edge is prepared.
        unsafe { t.line_len(line) }
    };
    let (block, frames) = (cx.block, cx.fl);
    let body = |e: &mut EdgeSlot| {
        if e.prepare(line_len, block, frames) {
            Some(e.reads())
        } else {
            None
        }
    };
    // SAFETY: R1 for `slot`, by the caller. `body` touches only line cells,
    // never this edge cell.
    unsafe { t.with_edge(slot, body) }
}

/// Advances edge `slot` by `n` rendered frames.
///
/// # Safety
///
/// R1 for `slot`.
#[inline]
unsafe fn end_edge<N: Node>(cx: &Ctx<'_, N>, slot: u32, n: usize) {
    let frames = cx.fl;
    // SAFETY: R1 for `slot`, by the caller. The closure touches nothing else.
    unsafe { cx.t.with_edge(slot, |e| e.advance(n as u32, frames)) };
}

/// Mixes channel `c` of edge `e`, read as `reads`, into `dst`.
///
/// It writes if `first` is set, and adds otherwise. If `dst` is shorter than
/// the run, it takes the run's first `dst.len()` frames; a line read then
/// uses a tap later by the difference, so the alignment is kept.
///
/// # Safety
///
/// - R1 for the line slots of `e`.
/// - No mutable slice of `e`'s source buffers is alive.
/// - `dst` is not one of those buffers.
#[inline]
unsafe fn mix_channel<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    e: &Edge,
    c: usize,
    reads: &Reads,
    dst: &mut [f32],
    first: bool,
) {
    let m = dst.len().min(w.n);
    let dst = &mut dst[..m];
    let shift = (w.n - m) as u32;
    let mut first = first;
    for &(tap, gain) in reads.iter().flatten() {
        if tap == 0 && e.src_bufs != NONE {
            let b = w.bufs[e.src_bufs as usize + c];
            // SAFETY: by the caller, no mutable slice of the source buffer
            // is alive, and `dst` is a different buffer or lies outside the
            // arena.
            let src = unsafe { w.arena.read(b, m) };
            mix_slice(cx.fades, dst, src, gain, first);
        } else {
            let slot = if e.src_lines == NONE {
                NONE
            } else {
                w.line_refs[e.src_lines as usize + c]
            };
            if slot == NONE {
                if first {
                    dst.fill(0.0);
                }
            } else {
                let fades = cx.fades;
                // SAFETY: R1 for the line, by the caller. Lines are written
                // only between ops, never while a mix is in progress, so no
                // mutable access to this line exists now.
                unsafe {
                    cx.t.with_line_ref(slot, |l| {
                        l.mix_tap(fades, dst, tap + shift, gain, first);
                    });
                };
            }
        }
        first = false;
    }
}

/// Sums every edge of mixed input `port` into its scratch buffers.
///
/// # Safety
///
/// - R1 for the port's edges and their lines.
/// - No slice of the arena is alive.
/// - The scratch buffers are distinct from every source the port reads
///   (`Plan::validate`).
unsafe fn mix_port<N: Node>(cx: &Ctx<'_, N>, w: Wires<'_>, edges: &[Edge], port: &InPort) {
    let scratch = &w.bufs[port.bufs as usize..][..usize::from(port.channels)];
    if cfg!(debug_assertions) {
        for &b in scratch {
            // SAFETY: no other slice of the arena is alive (caller), and this
            // slice dies at the end of the statement.
            unsafe { w.arena.write(b, w.n) }.fill(f32::NAN);
        }
    }
    let mut first = true;
    for e in &edges[port.edges.range()] {
        // SAFETY: R1 for the edge and the lines it waits on (caller).
        let reads = unsafe { begin_edge(cx, e.slot) };
        let Some(reads) = reads else {
            continue;
        };
        for (c, &b) in scratch.iter().enumerate() {
            // SAFETY: the scratch buffers are written only by this op and are
            // distinct from every source it reads (`Plan::validate`). This is
            // the only slice of `b` alive.
            let dst = unsafe { w.arena.write(b, w.n) };
            // SAFETY: R1 for the edge's lines (caller). No mutable slice of a
            // source buffer is alive, and `dst` is not a source.
            unsafe { mix_channel(cx, w, e, c, &reads, dst, first) };
        }
        first = false;
        // SAFETY: R1 for the edge (caller).
        unsafe { end_edge(cx, e.slot, w.n) };
    }
    if first {
        for &b in scratch {
            // SAFETY: as above. The slice dies at the end of the statement.
            unsafe { w.arena.write(b, w.n) }.fill(0.0);
        }
    }
}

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

/// Adds an op's application-output edges into the application's buffers.
///
/// They were zeroed at the start of the call, so every contribution adds.
///
/// # Safety
///
/// - R1 for the edges and their lines.
/// - No mutable slice of the op's output buffers is alive.
unsafe fn mix_app_outs<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    edges: &[Edge],
    io: &mut Io<'_, '_>,
    start: usize,
) {
    for e in edges {
        // SAFETY: R1 for the edge and the lines it waits on (caller).
        let reads = unsafe { begin_edge(cx, e.slot) };
        let Some(reads) = reads else {
            continue;
        };
        for c in 0..usize::from(e.channels) {
            let Some(out) = io.outputs.get_mut(e.dest as usize + c) else {
                continue;
            };
            if start >= out.len() {
                continue;
            }
            let end = (start + w.n).min(out.len());
            // SAFETY: R1 for the lines (caller). The destination lies in the
            // application's memory, not the arena, and no mutable slice of a
            // source buffer is alive.
            unsafe { mix_channel(cx, w, e, c, &reads, &mut out[start..end], false) };
        }
        // SAFETY: R1 for the edge (caller).
        unsafe { end_edge(cx, e.slot, w.n) };
    }
}

/// Decides whether ghost `op` is released, releasing it now if it should be.
///
/// # Safety
///
/// R1 for `op.slot` and for every watched slot. If this returns `true`, the
/// caller must not touch `op.slot`'s state cell again.
unsafe fn ghost_released<N: Node>(
    cx: &Ctx<'_, N>,
    node: &N,
    op: &Op,
    watches: &[Watch],
    reporter: &mut Reporter<N>,
) -> bool {
    let t = cx.t;
    // SAFETY: R1: the running plan refers to `op.slot` (caller).
    let released = unsafe { t.released(op.slot) };
    if released {
        return true;
    }
    let mut quiet = true;
    for watch in watches {
        let done = match *watch {
            Watch::Edge(slot) => {
                // SAFETY: R1: a plan holding a ghost holds every edge it
                // watches.
                unsafe { t.edge_gone(slot) }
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

// ===== events =====

/// Opens every event output of `op` for one run: its cursor, with the room
/// left in the rings it feeds, into `sc.cursors`. Its pushes start at 0.
///
/// # Safety
///
/// R1 for every event-edge slot the op's outputs feed.
unsafe fn open_outputs<N: Node>(cx: &Ctx<'_, N>, ev: &Ev<'_, N::Event>, op: &Op, sc: &mut Scratch) {
    sc.cursors.clear();
    for g in op.event_outs.range() {
        let port = ev.outs[g];
        let mut ring_room = u32::MAX;
        for &e in &ev.out_edges[port.edges.range()] {
            let edge = ev.edges[e as usize];
            if !edge.ring {
                continue;
            }
            let room = |s: &mut EventSlot<N::Event>| s.ring.as_ref().map_or(0, |r| r.room());
            // SAFETY: R1: the running plan refers to every event-edge slot
            // of its connections (caller). The closure touches only this
            // slot.
            let room = unsafe { cx.core.event_slots.with_slot(edge.slot, room) };
            ring_room = ring_room.min(u32::try_from(room).unwrap_or(u32::MAX));
        }
        sc.cursors.push(OutCursor {
            start: port.region.start,
            cap: port.region.len,
            ring_room,
            pushed: 0,
            last: 0,
        });
        if let Some(x) = sc.out_pushed.get_mut(g) {
            *x = 0;
        }
    }
}

/// Builds every event input of `op` for one run, into `sc.spans`.
///
/// # Safety
///
/// - R1 for every event-edge slot the op's feeds name.
/// - No reference into the event arena is alive.
/// - Every op upstream of `op` has run in this run and recorded its pushes
///   in `sc.out_pushed`.
unsafe fn open_inputs<N: Node>(
    cx: &Ctx<'_, N>,
    ev: &Ev<'_, N::Event>,
    pipeline: &mut Pipeline<N::Event>,
    sc: &mut Scratch,
    d: &mut DeliveryStats,
    op: &Op,
    win: Window,
) {
    sc.spans.clear();
    sc.seeks.clear();
    if op.event_inputs == 0 {
        return;
    }
    let seeks = &mut sc.seeks;
    pipeline.take_seeks(op.slot, op.lead, win.start, win.end, |frame, late| {
        if seeks.len() < seeks.capacity() {
            seeks.push(ResetItem {
                frame,
                cause: ResetCause::Seek,
                late,
            });
        }
    });
    // The merge keys: frame, then resets before events, then feed.
    let reset_key = |frame: u32| {
        if MUTANT_RESET_AFTER_EVENTS {
            (frame, true, u16::MAX)
        } else {
            (frame, false, 0)
        }
    };
    let feed_key = |feed: u16| {
        if MUTANT_FEED_ORDER_REVERSED {
            u16::MAX - feed
        } else {
            feed
        }
    };
    for (p, g) in op.event_ins.range().enumerate() {
        let port = ev.ins[g];
        let feeds = &ev.feeds[port.feeds.range()];
        let fed = !feeds.is_empty();
        sc.resets.clear();
        if sc.edit_live
            && let Some(Some(cause)) = sc.edit.get(g).copied()
        {
            sc.resets.push(ResetItem {
                frame: 0,
                cause,
                late: false,
            });
        }
        sc.resets.extend_from_slice(&sc.seeks);
        d.resets += sc.resets.len() as u64;

        if sc.resets.is_empty() {
            match port.kind {
                EventInKind::Unfed => {
                    sc.spans.push(InSpan {
                        start: port.region.start,
                        len: 0,
                        fed,
                    });
                    continue;
                }
                EventInKind::Direct => {
                    if let Some(f) = feeds.first()
                        && let Some(e) = ev.edges.get(f.edge as usize)
                    {
                        let from = e.from as usize;
                        sc.spans.push(InSpan {
                            start: ev.outs[from].region.start,
                            len: sc.out_pushed.get(from).copied().unwrap_or(0),
                            fed,
                        });
                        continue;
                    }
                }
                EventInKind::Mixed => {}
            }
        }

        // Stage the waiting sources at the region's end, then merge.
        let rstart = port.region.start as usize;
        let rend = rstart + port.region.len as usize;
        let stage = rend.saturating_sub(sc.wait_room).max(rstart);
        let mut staged = 0_usize;
        sc.heads.clear();
        for (pos, f) in feeds.iter().enumerate() {
            let feed = pos as u16;
            if f.edge == NONE {
                let at = stage + staged;
                let room = sc.wait_room.saturating_sub(staged);
                let mut k = 0_usize;
                let n = pipeline.take_events(&win, p as u16, feed, room, d, |item| {
                    // SAFETY: `at + k` lies in this input's staging area,
                    // inside its region (`k` stays below `room`), and nothing
                    // references it.
                    unsafe { ev.put(at + k, item) };
                    k += 1;
                });
                if sc.heads.len() < sc.heads.capacity() {
                    sc.heads.push(Head {
                        pos: at as u32,
                        end: (at + n) as u32,
                        feed,
                    });
                }
                staged += n;
                continue;
            }
            let Some(e) = ev.edges.get(f.edge as usize).copied() else {
                continue;
            };
            if e.ring {
                let at = stage + staged;
                let room = sc.wait_room.saturating_sub(staged);
                let (start, end) = (win.start, win.end);
                let drain = |s: &mut EventSlot<N::Event>| -> (usize, u32) {
                    let tap = s.tap;
                    let Some(ring) = s.ring.as_mut() else {
                        return (0, tap);
                    };
                    let mut n = 0;
                    while n < room {
                        let Some(front) = ring.front() else {
                            break;
                        };
                        if front.frame >= end {
                            break;
                        }
                        let _ = ring.pop();
                        let deferred = front.frame < start;
                        d.events_deferred += u64::from(deferred);
                        let item = EventIn {
                            frame: front.frame.saturating_sub(start) as u32,
                            late: false,
                            deferred,
                            feed,
                            kind: Incoming::Event(front.event),
                        };
                        // SAFETY: `at + n` lies in this input's staging area,
                        // inside its region (`n` stays below `room`), and
                        // nothing references it.
                        unsafe { ev.put(at + n, item) };
                        n += 1;
                    }
                    (n, tap)
                };
                // SAFETY: R1: the running plan refers to the connection's
                // slot (caller). The closure touches only this slot.
                let (n, tap) = unsafe { cx.core.event_slots.with_slot(e.slot, drain) };
                if sc.heads.len() < sc.heads.capacity() {
                    sc.heads.push(Head {
                        pos: at as u32,
                        end: (at + n) as u32,
                        feed,
                    });
                }
                staged += n;
                if MUTANT_DRAIN_BYPASSES_RING && tap == 0 {
                    // The mutant reads a draining connection's new pushes
                    // directly, beside the ring.
                    let from = e.from as usize;
                    let src = ev.outs[from].region.start;
                    let pushed = sc.out_pushed.get(from).copied().unwrap_or(0);
                    if sc.heads.len() < sc.heads.capacity() {
                        sc.heads.push(Head {
                            pos: src,
                            end: src + pushed,
                            feed,
                        });
                    }
                }
            } else {
                let from = e.from as usize;
                let src = ev.outs[from].region.start;
                let pushed = sc.out_pushed.get(from).copied().unwrap_or(0);
                if sc.heads.len() < sc.heads.capacity() {
                    sc.heads.push(Head {
                        pos: src,
                        end: src + pushed,
                        feed,
                    });
                }
            }
        }

        let mut w = rstart;
        let mut ri = 0_usize;
        loop {
            let mut best: Option<((u32, bool, u16), usize)> =
                sc.resets.get(ri).map(|r| (reset_key(r.frame), usize::MAX));
            for (h, head) in sc.heads.iter().enumerate() {
                if head.pos >= head.end {
                    continue;
                }
                // SAFETY: the item lies in an initialised prefix: pushed by
                // an upstream op in this run, or staged above. No mutable
                // reference into the arena is alive.
                let item = unsafe { ev.get(head.pos as usize) };
                let key = (item.frame, true, feed_key(head.feed));
                if best.is_none_or(|(b, _)| key < b) {
                    best = Some((key, h));
                }
            }
            let Some((_, which)) = best else {
                break;
            };
            let item = if which == usize::MAX {
                let r = sc.resets[ri];
                ri += 1;
                EventIn {
                    frame: r.frame,
                    late: r.late,
                    deferred: false,
                    feed: 0,
                    kind: Incoming::Reset(r.cause),
                }
            } else {
                let head = &mut sc.heads[which];
                // SAFETY: as above.
                let mut item = unsafe { ev.get(head.pos as usize) };
                head.pos += 1;
                item.feed = head.feed;
                item
            };
            if w >= rend {
                break;
            }
            // SAFETY: `w` lies in this input's region. It never passes an
            // unread staged item, because the region has room for every
            // item of every source (see the module documentation), and no
            // reference into the arena is alive.
            unsafe { ev.put(w, item) };
            w += 1;
        }
        sc.spans.push(InSpan {
            start: port.region.start,
            len: (w - rstart) as u32,
            fed,
        });
    }
}

/// Closes every event output of `op` after its run: records its pushes, and
/// copies them into every ring the port feeds.
///
/// # Safety
///
/// - R1 for every event-edge slot the op's outputs feed.
/// - No mutable reference into the event arena is alive.
unsafe fn close_outputs<N: Node>(
    cx: &Ctx<'_, N>,
    ev: &Ev<'_, N::Event>,
    op: &Op,
    sc: &mut Scratch,
    run_frame: u64,
    d: &mut DeliveryStats,
) {
    for (k, g) in op.event_outs.range().enumerate() {
        let Some(cur) = sc.cursors.get(k).copied() else {
            continue;
        };
        if let Some(x) = sc.out_pushed.get_mut(g) {
            *x = cur.pushed;
        }
        if cur.pushed == 0 {
            continue;
        }
        let port = ev.outs[g];
        for &e in &ev.out_edges[port.edges.range()] {
            let edge = ev.edges[e as usize];
            if !edge.ring {
                continue;
            }
            let push = |s: &mut EventSlot<N::Event>| -> u64 {
                if MUTANT_DRAIN_BYPASSES_RING && s.tap == 0 {
                    // The mutant delivers these pushes directly instead.
                    return 0;
                }
                let tap = if MUTANT_EDGE_UNCOMPENSATED {
                    0
                } else {
                    u64::from(s.tap)
                };
                let mut held = 0_u64;
                for i in 0..cur.pushed as usize {
                    // SAFETY: the pushed prefix of the port's region is
                    // initialised, and the node's views are gone.
                    let item = unsafe { ev.get(cur.start as usize + i) };
                    let Incoming::Event(event) = item.kind else {
                        continue;
                    };
                    let due = run_frame + u64::from(item.frame) + tap;
                    let deliver = if MUTANT_SKIP_ORDER_CLAMP {
                        due
                    } else {
                        due.max(s.last)
                    };
                    let Some(ring) = s.ring.as_mut() else {
                        break;
                    };
                    if !ring.push(deliver, event) {
                        break;
                    }
                    s.last = deliver;
                    held += u64::from(deliver > due);
                }
                held
            };
            // SAFETY: R1 for the slot (caller). The closure touches only it.
            d.events_held_for_order += unsafe { cx.core.event_slots.with_slot(edge.slot, push) };
        }
    }
}

/// Whether the source of `old`'s feed `f` no longer runs, as the same live
/// instance, in `new`: it was removed or replaced. A control feed has no
/// source, so this is `false` for it.
fn source_gone<N: Node>(old: &Plan<N>, new: &Plan<N>, f: &EventFeed) -> bool {
    let Some(e) = old.event_edges.get(f.edge as usize) else {
        return false;
    };
    let from = e.from as usize;
    let Some(src) = old
        .ops
        .iter()
        .find(|o| o.event_outs.range().contains(&from))
    else {
        return true;
    };
    let inc = inc_of(&old.op_index, src.slot);
    !op_of(new, src.slot, inc).is_some_and(|o| !o.ghost)
}

/// The edit reset of an event input whose feeds were `before` in `old` and
/// are `after` in `new`, if any.
///
/// Feeds are kept when `before` is a prefix of `after` (by slot). Otherwise
/// the input is told `FeedChanged`, for one of three causes: a connection
/// or control feed was removed, a source was removed or replaced, or the
/// same feeds were reordered.
fn feed_change<N: Node>(
    old: &Plan<N>,
    new: &Plan<N>,
    before: &[EventFeed],
    after: &[EventFeed],
) -> Option<ResetCause> {
    let kept =
        after.len() >= before.len() && before.iter().zip(after).all(|(a, b)| a.slot == b.slot);
    if kept {
        return None;
    }
    let (mut removed, mut replaced) = (false, false);
    for a in before {
        if after.iter().any(|b| b.slot == a.slot) {
            continue;
        }
        if source_gone(old, new, a) {
            replaced = true;
        } else {
            removed = true;
        }
    }
    let reordered = !removed && !replaced;
    let told = (removed && !MUTANT_RESET_SKIP_REMOVED)
        || (replaced && !MUTANT_RESET_SKIP_REPLACED)
        || (reordered && !MUTANT_RESET_SKIP_REORDER);
    told.then_some(ResetCause::FeedChanged)
}

/// The event side of adopting `new` after `old`: discards what the rings of
/// dropped connections still carry, and records the edit reset of every
/// event input of `new`.
///
/// # Safety
///
/// R1 for the event-edge slots of `old` and of `new`: the runner holds both.
unsafe fn edit_events<N: Node>(
    cx: &Ctx<'_, N>,
    old: Option<&Plan<N>>,
    new: &Plan<N>,
    sc: &mut Scratch,
    d: &mut DeliveryStats,
) {
    let n_in = new.event_ins.len().min(sc.edit.len());
    sc.edit[..n_in].fill(None);
    sc.edit_live = true;
    let Some(old) = old else {
        return;
    };
    for e in new.event_edges.iter() {
        if let Some(m) = sc.mark.get_mut(e.slot as usize) {
            *m = true;
        }
    }
    for e in old.event_edges.iter() {
        if sc.mark.get(e.slot as usize).copied().unwrap_or(false) {
            continue;
        }
        let clear = |s: &mut EventSlot<N::Event>| s.ring.as_mut().map_or(0, |r| r.clear());
        // SAFETY: R1: the runner still holds `old`, which refers to the slot
        // (caller). The closure touches only this slot.
        let cut = unsafe { cx.core.event_slots.with_slot(e.slot, clear) };
        d.events_cut_by_edit += cut as u64;
    }
    for e in new.event_edges.iter() {
        if let Some(m) = sc.mark.get_mut(e.slot as usize) {
            *m = false;
        }
    }
    for o in new.op_index.iter() {
        let Some(new_op) = new.ops.get(o.op as usize) else {
            continue;
        };
        if new_op.event_inputs == 0 {
            continue;
        }
        let Some(old_op) = op_of(old, o.slot, o.inc) else {
            // A fresh instance: nothing ever came through it.
            continue;
        };
        let leaving = new_op.ghost && !old_op.ghost;
        for p in 0..usize::from(new_op.event_inputs) {
            let before = if p < usize::from(old_op.event_inputs) {
                feeds_of(old, old_op, p)
            } else {
                &[]
            };
            if before.is_empty() {
                continue;
            }
            let cause = if leaving {
                (!MUTANT_RESET_SKIP_LEAVING).then_some(ResetCause::Leaving)
            } else {
                feed_change(old, new, before, feeds_of(new, new_op, p))
            };
            let g = new_op.event_ins.start as usize + p;
            if let Some(x) = sc.edit.get_mut(g) {
                *x = cause;
            }
        }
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
    let NodeEvents { params, ins, outs } = events;
    let body = |d: &mut SlotData<N::State>| -> bool {
        let parts = d.parts();
        let Some(state) = parts.state else {
            return false;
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
                    env,
                    arena: w.arena,
                    inputs: ports.ins,
                    outputs: ports.outs,
                    bufs: w.bufs,
                    params: &*parts.params,
                    ramps: &*parts.ramps,
                    since: &*parts.since,
                    events: params,
                    lead: op.lead,
                    events_in: ins,
                    events_out: outs,
                })
            };
            node.process(state, &mut pcx);
        }
        apply_events(parts.params, parts.ramps, parts.since, w.frame, params);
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
/// # Safety
///
/// The caller holds the runner role and holds `plan` as its running plan
/// (R1 for every slot the plan refers to).
unsafe fn run_plan<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &mut Plan<N>,
    rec: &mut Records<'_, N::Event>,
    reporter: &mut Reporter<N>,
    io: &mut Io<'_, '_>,
    run: Run,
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

    for f in feeds.iter() {
        // SAFETY: feed buffers are pairwise distinct and never the silent
        // buffer (`Plan::validate`), and no other slice of the arena is alive.
        let dst = unsafe { arena.write(f.buf, run.n) };
        match io.inputs.get(usize::from(f.channel)) {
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

    for op in ops.iter() {
        let node = &tables[op.table as usize][op.node as usize];
        let ports = OpPorts {
            ins: &in_ports[op.inputs.range()],
            outs: &out_ports[op.outputs.range()],
        };
        let silent = if op.ghost {
            // SAFETY: R1 for the op's slot and its watches, all held by this
            // plan. A released ghost's state is not touched below.
            unsafe { ghost_released(cx, node, op, &watches[op.watch.range()], reporter) }
        } else {
            false
        };
        for p in ports.ins.iter().filter(|p| p.kind == InKind::Mix) {
            // SAFETY: R1 for the port's edges and lines. No arena slice is
            // alive, and scratch is distinct from sources (`Plan::validate`).
            unsafe { mix_port(cx, w, edges, p) };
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
                unsafe { open_outputs(cx, &ev, op, rec.sc) };
                // SAFETY: as above. No reference into the event arena is
                // alive, and every upstream op ran earlier in this run.
                unsafe { open_inputs(cx, &ev, rec.pipeline, rec.sc, rec.delivery, op, win) };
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
                unsafe { close_outputs(cx, &ev, op, rec.sc, run.frame, rec.delivery) };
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
        // SAFETY: R1 for the edges and lines. No mutable arena slice is alive.
        unsafe { mix_app_outs(cx, w, &edges[op.app_out.range()], io, io_start) };
    }
}

// ===== the runner =====

/// The audio-private state: the running and scheduled plans, the message
/// pipeline, the event scratch, the refused pushes, the delivery counts and
/// the frame counter.
///
/// It lives in an [`Engine`] and is reached only with the runner role.
pub(crate) struct Runner<N: Node> {
    current: Option<Box<Plan<N>>>,
    scheduled: Option<Box<Plan<N>>>,
    reporter: Reporter<N>,
    pipeline: Pipeline<N::Event>,
    sc: Scratch,
    pushes: PushTally,
    delivery: DeliveryStats,
    frame: u64,
}

impl<N: Node> Runner<N> {
    /// A runner with no plan, every list allocated from `config`.
    pub(crate) fn new(
        config: &Config,
        reporter: Reporter<N>,
        pipeline: Pipeline<N::Event>,
    ) -> Self {
        Runner {
            current: None,
            scheduled: None,
            reporter,
            pipeline,
            sc: Scratch::new(config),
            pushes: PushTally::default(),
            delivery: DeliveryStats::default(),
            frame: 0,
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
    /// # Safety
    ///
    /// - The caller holds the runner role for `core`: the callback inside the
    ///   ownership word, or control after a successful `try_take`.
    /// - This runner is the only one ever created for `core`.
    pub(crate) unsafe fn process(&mut self, core: &Core<N>, io: &mut Io<'_, '_>) -> Processed {
        let frames = io.frames;
        silence(io);
        self.pipeline.collect();
        if let Some(plan) = core.mailbox.take()
            && let Some(old) = self.scheduled.replace(plan)
        {
            self.reporter.send(Report::Retired(old), &core.stats);
        }
        let block = core.config.max_block as usize;
        let mut any = self.current.is_some();
        let mut done = 0;
        while done < frames {
            let len = block.min(frames - done);
            // SAFETY: forwarded from the caller.
            any |= unsafe { self.chunk(core, io, done, len) };
            done += len;
        }
        core.stats.set_frame(self.frame);
        if any {
            Processed::Rendered
        } else {
            Processed::SilentNoPlan
        }
    }

    /// Renders one chunk of `len` frames at offset `off` of the call. Returns
    /// whether a plan rendered any of it.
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
    ) -> bool {
        let cx = Ctx::new(core);
        let start = self.frame;
        let split = self
            .scheduled
            .as_deref()
            .and_then(|p| adoption_point(p.when, start, len));
        if let Some((0, late)) = split {
            // SAFETY: forwarded from the caller (runner role).
            unsafe { self.adopt(&cx, start, late, start) };
        }
        // SAFETY: forwarded from the caller.
        unsafe { self.step_growth(&cx) };

        let mid = split.map(|(k, _)| k).filter(|&k| k > 0);
        let c = Chunk {
            cur: self.current.as_deref().map(|p| p as &dyn Lookup),
            next: self.scheduled.as_deref().map(|p| p as &dyn Lookup),
            split: mid,
            start,
        };
        self.pipeline.route(&c, &mut self.delivery);

        let rendered = match mid {
            Some(k) => {
                let k = k as usize;
                let first = Run {
                    off,
                    a: 0,
                    n: k,
                    frame: start,
                };
                // SAFETY: forwarded from the caller.
                unsafe { self.run_current(&cx, io, first) };
                let at = start + k as u64;
                // SAFETY: forwarded from the caller.
                unsafe { self.adopt(&cx, at, 0, start) };
                // SAFETY: forwarded. Growths that just started take their
                // first step before the new plan writes anything.
                unsafe { self.step_growth(&cx) };
                let second = Run {
                    off,
                    a: k,
                    n: len - k,
                    frame: at,
                };
                // SAFETY: forwarded from the caller.
                unsafe { self.run_current(&cx, io, second) };
                true
            }
            None => {
                let had = self.current.is_some();
                let whole = Run {
                    off,
                    a: 0,
                    n: len,
                    frame: start,
                };
                // SAFETY: forwarded from the caller.
                unsafe { self.run_current(&cx, io, whole) };
                had
            }
        };
        let end = start + len as u64;
        self.pipeline
            .end_chunk(end, &core.credits, &core.seek_credits);
        let pushes = core::mem::take(&mut self.pushes);
        core.stats.add_pushes(&pushes);
        let delivery = core::mem::take(&mut self.delivery);
        core.stats.add_delivery(&delivery);
        self.frame = end;
        rendered
    }

    /// Runs the current plan, if any, over `run`.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn run_current(&mut self, cx: &Ctx<'_, N>, io: &mut Io<'_, '_>, run: Run) {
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
            ..
        } = self;
        let Some(plan) = current.as_deref_mut() else {
            return;
        };
        let mut rec = Records {
            pipeline,
            sc,
            pushes,
            delivery,
        };
        // SAFETY: the caller holds the runner role, and the runner holds
        // `plan` as its running plan, which gives R1 for its slots.
        unsafe { run_plan(cx, plan, &mut rec, reporter, io, run) };
        self.sc.edit_live = false;
    }

    /// Makes the scheduled plan current at engine frame `frame`, `late` frames
    /// after its requested frame, in the chunk that starts at `start`.
    ///
    /// It starts the plan's growths, discards what dropped event connections
    /// carry, records the edit resets, applies its event ring requests, its
    /// taps and its edge requests, settles the timed sends, reports the
    /// adoption and retires the previous plan.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn adopt(&mut self, cx: &Ctx<'_, N>, frame: u64, late: u64, start: u64) {
        let Some(mut plan) = self.scheduled.take() else {
            return;
        };
        debug_assert!(
            plan.ops.windows(2).all(|w| w[0].level <= w[1].level),
            "ops run level by level"
        );
        debug_assert!(
            plan.op_index
                .iter()
                .all(|o| plan.refs.contains(o.slot, o.inc)),
            "every instance a plan runs is one it refers to"
        );
        let stats = &cx.core.stats;
        for g in plan.grows.iter_mut() {
            let line = g.line;
            // SAFETY: R1: the runner now holds `plan`, which refers to
            // `line`. The closure touches only this line.
            let back = unsafe { cx.t.with_line(line, |l| l.start_growth(g)) };
            if let Some(ring) = back {
                self.reporter.send(Report::RingBack(ring), stats);
            }
        }
        // SAFETY: R1: the runner holds both the plan it runs and `plan`, so
        // every event-edge slot either refers to.
        unsafe {
            edit_events(
                cx,
                self.current.as_deref(),
                &plan,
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
        let fl = cx.fl;
        for s in plan.starts.iter() {
            // SAFETY: R1: the runner holds `plan`, which refers to every edge
            // its requests name. The closure touches only this edge.
            unsafe { cx.t.with_edge(s.slot, |e| e.apply(s, fl)) };
        }
        self.pipeline
            .adopt(&*plan, frame, start, &mut self.delivery);
        let id = plan.id;
        let old = self.current.replace(plan);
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
    }

    /// Takes one growth step on every line the current plan grows. It reports
    /// each growth that completes.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn step_growth(&mut self, cx: &Ctx<'_, N>) {
        let Some(plan) = self.current.as_deref() else {
            return;
        };
        for g in plan.grows.iter() {
            let block = cx.block;
            // SAFETY: R1: the current plan refers to the line. The closure
            // touches only this line.
            let grown = unsafe { cx.t.with_line(g.line, |l| l.step(block)) };
            if let Some(gr) = grown {
                self.reporter.send(
                    Report::LineGrown {
                        line: g.line,
                        generation: gr.generation,
                        len: gr.len,
                        old: gr.old,
                    },
                    &cx.core.stats,
                );
            }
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

    /// The device callback.
    ///
    /// It renders if control does not own the runner. Otherwise it writes
    /// silence and counts the call.
    pub(crate) fn callback(&self, mut io: Io<'_, '_>) -> Processed {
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
                unsafe { runner.process(core, &mut io) }
            })
        });
        match result {
            Some(done) => done,
            None => {
                silence(&mut io);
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
    use crate::desc::Description;
    use crate::ids::NodeId;
    use crate::node::{EventPorts, Ports};
    use crate::time::Time;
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

    // ===== events, end to end =====

    const LOG: usize = 32;
    const FEED_CHANGED: u16 = 201;
    const LEAVING: u16 = 202;
    const SEEK: u16 = 203;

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
}
