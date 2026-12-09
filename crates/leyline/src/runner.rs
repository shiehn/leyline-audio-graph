//! The block: everything the audio thread does in one call.
//!
//! # One call of `process`
//!
//! 1. **Zero every application output** for the call's frames.
//! 2. **Pop parameter messages** into the private inbox
//!    ([`Pipeline::collect`]). This comes before step 3: a message sent after
//!    a publish is then judged against that plan (see `params.rs`).
//! 3. **Take from the mailbox.** A plan already waiting is retired, so at
//!    most one plan is scheduled.
//! 4. **Cut the call into chunks** of at most `max_block` frames. For each
//!    chunk starting at engine frame `s`:
//!    1. **Find the adoption point** of the scheduled plan:
//!       - `Asap`, or a frame at or before `s`: adopt at 0 (a frame before
//!         `s` is late, and counted);
//!       - a frame inside the chunk: adopt there, splitting the chunk;
//!       - a later frame: wait.
//!    2. **Adopt at 0**, if that is the point. The new plan's growth requests
//!       start (their rings move into the lines), and its edge requests
//!       apply.
//!    3. **Take one growth step** on every line the running plan grows.
//!    4. **Route parameter messages** for this chunk ([`Pipeline::route`]).
//!    5. **Run.** Unsplit: one run over the whole chunk. Split at `k`:
//!       - the old plan runs `[0, k)`;
//!       - the event table moves to `k`;
//!       - the new plan is adopted and its new growths take their first
//!         step;
//!       - the new plan runs `[k, len)`.
//!    6. **Close the chunk's events,** counting those whose node did not run.
//! 5. **Publish the engine frame.**
//!
//! # One run of a plan
//!
//! A run covers `n` frames, each op is visited in plan order, and every
//! buffer is `max_block` frames long, of which the first `n` are used.
//!
//! **Before the ops.** Each application-input feed copies its channel into
//! its buffer, and into its delay line if it has one.
//!
//! **Each op, in order:**
//! 1. **A ghost is checked first.** It is released when every connection it
//!    watches has faded out, or its downstream ghosts are released, or
//!    [`Node::is_silent`] says so. A released ghost writes zeros and never
//!    touches its state again. `GhostDone` goes to control after the flag is
//!    set.
//! 2. **Mixed inputs** are summed into their scratch buffers, in description
//!    order. Each connection is prepared once, read at up to two taps with
//!    their gains, then advanced by `n`. A port with nothing sounding is
//!    zeroed.
//! 3. **The node processes the run,** with its events. Afterwards, each
//!    parameter keeps the value of its last event. In debug builds, its
//!    output buffers hold NaN until it writes them.
//! 4. **Each output port with delay lines** writes the run into them.
//! 5. **Its connections to the application outputs** are added into the
//!    application's buffers.
//!
//! # Safety
//!
//! Every access to the shared tables is made with the *runner role*: the
//! callback inside the ownership word, or control holding `Stopped`. Each
//! access cites rule R1 of `shared.rs`: the running plan refers to the slot.
//! The buffer views rest on `Plan::validate`, which compile runs on every
//! plan.

use crate::audio::{Io, Processed};
use crate::config::Config;
use crate::delay::{Gain, mix_slice};
use crate::fade::FadeTable;
use crate::node::Node;
use crate::params::{EventTable, Pipeline, View, apply_events};
use crate::plan::{Edge, InKind, InPort, NONE, Op, OutPort, Plan, Watch, When};
use crate::process::{Arena, Process, ProcessParts};
use crate::shared::{Core, EdgeSlot, Report, Reporter, SlotData, Tables};
use crate::sync::UnsafeCell;

/// Mutant: hand a retired plan back before the runner's last access to its slots.
const MUTANT_RETIRE_PUSH_EARLY: bool = cfg!(leyline_mutant = "retire_push_early");
/// Mutant: report a released ghost before the runner's last access to its state.
const MUTANT_GHOST_DONE_EARLY: bool = cfg!(leyline_mutant = "ghost_done_early");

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
///
/// Returns the frame within the chunk and the lateness in frames, or `None`
/// if it takes over after this chunk.
fn adoption_point(when: When, start: u64, len: usize) -> Option<(u32, u64)> {
    match when {
        When::Asap => Some((0, 0)),
        When::AtFrame(f) if f <= start => Some((0, start - f)),
        When::AtFrame(f) if f - start < len as u64 => Some(((f - start) as u32, 0)),
        When::AtFrame(_) => None,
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
/// It writes if `first` is set, and adds otherwise.
///
/// **A short `dst`.** If `dst` is shorter than the run, it takes the run's
/// first `dst.len()` frames. For a line read, that means a tap later by the
/// difference, so the alignment is kept.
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

/// Calls the node of `op` for one run, then stores its last event values.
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
    ins: &[InPort],
    outs: &[OutPort],
    events: &mut EventTable,
) {
    let ev = events.get(op.slot, w.n as u32);
    let env = &cx.core.env;
    let body = |d: &mut SlotData<N::State>| -> bool {
        let (state, params) = d.split();
        let Some(state) = state else {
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
                    inputs: ins,
                    outputs: outs,
                    bufs: w.bufs,
                    params: &*params,
                    events: ev,
                })
            };
            node.process(state, &mut pcx);
        }
        apply_events(params, ev);
        true
    };
    // SAFETY: R1 for `op.slot` with the released flag clear (caller). `body`
    // does not touch the tables: the node cannot reach them.
    let ran = unsafe { cx.t.with_state(op.slot, body) };
    if !ran {
        // SAFETY: no slice of the arena is alive (caller).
        unsafe { fill_outputs(w, outs, 0.0) };
    }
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
    events: &mut EventTable,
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
        ..
    } = plan;
    let arena = Arena::new(&mut arena[..], *stride);
    debug_assert_eq!(arena.count(), *buffer_count as usize);
    let edges: &[Edge] = &edges[..];
    let watches: &[Watch] = &watches[..];
    let line_refs: &[u32] = &line_refs[..];
    let w = Wires {
        arena,
        bufs: &bufs[..],
        line_refs,
        n: run.n,
        frame: run.frame,
    };
    let io_start = run.off + run.a;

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
        let ins = &in_ports[op.inputs.range()];
        let outs = &out_ports[op.outputs.range()];
        let silent = if op.ghost {
            // SAFETY: R1 for the op's slot and its watches, all held by this
            // plan. A released ghost's state is not touched below.
            unsafe { ghost_released(cx, node, op, &watches[op.watch.range()], reporter) }
        } else {
            false
        };
        for p in ins.iter().filter(|p| p.kind == InKind::Mix) {
            // SAFETY: R1 for the port's edges and lines. No arena slice is
            // alive, and scratch is distinct from sources (`Plan::validate`).
            unsafe { mix_port(cx, w, edges, p) };
        }
        if silent {
            // SAFETY: no arena slice is alive.
            unsafe { fill_outputs(w, outs, 0.0) };
        } else {
            if cfg!(debug_assertions) {
                // SAFETY: no arena slice is alive.
                unsafe { fill_outputs(w, outs, f32::NAN) };
            }
            // SAFETY: R1 for the op's slot. Only ghosts are ever released,
            // and this one is not (checked above). No arena slice is alive.
            unsafe { call_node(cx, w, node, op, ins, outs, events) };
        }
        // SAFETY: R1 for the lines. No mutable arena slice is alive.
        unsafe { write_lines(cx, w, outs) };
        // SAFETY: R1 for the edges and lines. No mutable arena slice is alive.
        unsafe { mix_app_outs(cx, w, &edges[op.app_out.range()], io, io_start) };
    }
}

/// The audio-private state: the running and scheduled plans, the parameter
/// pipeline, the event table and the frame counter.
///
/// It lives in an [`Engine`] and is reached only with the runner role.
pub(crate) struct Runner<N: Node> {
    current: Option<Box<Plan<N>>>,
    scheduled: Option<Box<Plan<N>>>,
    reporter: Reporter<N>,
    pipeline: Pipeline,
    events: EventTable,
    frame: u64,
}

impl<N: Node> Runner<N> {
    /// A runner with no plan, every list allocated from `config`.
    pub(crate) fn new(config: &Config, reporter: Reporter<N>, pipeline: Pipeline) -> Self {
        Runner {
            current: None,
            scheduled: None,
            reporter,
            pipeline,
            events: EventTable::new(config.slot_capacity(), config.event_capacity()),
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
            unsafe { self.adopt(&cx, start, late) };
        }
        // SAFETY: forwarded from the caller.
        unsafe { self.step_growth(&cx) };

        let mid = split.map(|(k, _)| k).filter(|&k| k > 0);
        let view = View {
            first: self.current.as_deref().map(|p| &p.refs),
            second: mid.and_then(|k| self.scheduled.as_deref().map(|p| (&p.refs, k))),
            later: if split.is_none() {
                self.scheduled.as_deref().map(|p| &p.refs)
            } else {
                None
            },
            frames: len as u32,
        };
        let mut dropped = self.pipeline.route(&view, &mut self.events, &core.credits);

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
                dropped += self.events.advance(k as u32);
                let at = start + k as u64;
                // SAFETY: forwarded from the caller.
                unsafe { self.adopt(&cx, at, 0) };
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
        dropped += self.events.end();
        core.stats.add_dropped(dropped);
        self.frame += len as u64;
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
            events,
            reporter,
            ..
        } = self;
        let Some(plan) = current.as_deref_mut() else {
            return;
        };
        // SAFETY: the caller holds the runner role, and the runner holds
        // `plan` as its running plan, which gives R1 for its slots.
        unsafe { run_plan(cx, plan, events, reporter, io, run) };
    }

    /// Makes the scheduled plan current at engine frame `frame`, `late` frames
    /// after its requested frame.
    ///
    /// It starts the plan's growths, applies its edge requests, reports the
    /// adoption and retires the previous plan.
    ///
    /// # Safety
    ///
    /// As [`process`](Self::process).
    unsafe fn adopt(&mut self, cx: &Ctx<'_, N>, frame: u64, late: u64) {
        let Some(mut plan) = self.scheduled.take() else {
            return;
        };
        debug_assert!(
            plan.ops.windows(2).all(|w| w[0].level <= w[1].level),
            "ops run level by level"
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
        let fl = cx.fl;
        for s in plan.starts.iter() {
            // SAFETY: R1: the runner holds `plan`, which refers to every edge
            // its requests name. The closure touches only this edge.
            unsafe { cx.t.with_edge(s.slot, |e| e.apply(s, fl)) };
        }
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
    /// drops every waiting parameter change, returning its credit.
    ///
    /// Control calls it at shutdown while it holds the runner role, then
    /// collects the reports on its own thread. The runner then renders
    /// silence until a new plan arrives.
    pub(crate) fn retire_all(&mut self, core: &Core<N>) {
        for plan in [self.scheduled.take(), self.current.take()]
            .into_iter()
            .flatten()
        {
            self.reporter.send(Report::Retired(plan), &core.stats);
        }
        let view = View {
            first: None,
            second: None,
            later: None,
            frames: 0,
        };
        let dropped = self.pipeline.route(&view, &mut self.events, &core.credits);
        let unclaimed = self.events.end();
        core.stats.add_dropped(dropped + unclaimed);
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
}
