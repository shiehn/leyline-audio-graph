//! Mixing connections segment by segment, silent turns, and prefill writes.
//!
//! # Segmented mixing
//!
//! Each edge is planned once per run ([`EdgeSlot::plan_run`]), which also
//! advances it. Its segments are mixed channel by channel: within a segment
//! every gain is one ramp position or a constant, so each read is one call of
//! the existing kernels (`copy`, `add`, one ramp, or a product of two). With
//! every option at its default an edge has exactly one segment and reads
//! exactly as in version 0.2.
//!
//! A read at tap 0 of an edge that has its source's buffers reads them; any
//! other read reads the source's line, at a tap shifted so that a segment
//! `[a, b)` of a run of `n` frames reads the frames ending `n - b` before the
//! run's end.
//!
//! # Turns
//!
//! The edges of a mixed port are summed in summation order. The first
//! contribution is written, the others added. An edge that sounds takes its
//! turn. A *silent* edge (waiting for its line, or before an `AtSource`
//! countdown reaches it) takes no turn under `SilentTurn::Skip`, and a
//! `+0.0` turn under `SilentTurn::WriteZero`: written if it is first, added
//! otherwise. A `Gone` edge takes no turn under either value.
//!
//! # Prefill
//!
//! Under `FreshLine::Prefill`, the fresh lines of a scheduled plan are
//! written from the running plan's buffers: application feeds right after
//! the feeds, node outputs right after their op writes its own lines, and
//! silence for sources the running plan does not run or that are asleep in
//! a suspended segment.

use super::{Ctx, Wires};
use crate::audio::Io;
use crate::config::SilentTurn;
use crate::delay::mix_slice;
use crate::node::Node;
use crate::plan::{Edge, InPort, NONE};
use crate::shared::{Cross, EdgeSlot, FillArm, Queued, Read, RunCtx, Segment, Segments, Turn};

/// Mutant: `SilentTurn::WriteZero` acts as `Skip`.
const MUTANT_SILENT_TURN_IGNORED: bool = cfg!(leyline_mutant = "silent_turn_ignored");
/// Mutant: the silent turn writes or adds `-0.0`.
const MUTANT_SILENT_TURN_NEGATIVE_ZERO: bool = cfg!(leyline_mutant = "silent_turn_negative_zero");
/// Mutant: a `Gone` edge takes a `+0.0` turn under `WriteZero`.
const MUTANT_SILENT_TURN_GONE_TAKES_TURN: bool =
    cfg!(leyline_mutant = "silent_turn_gone_takes_turn");
/// Mutant: prefilled lines are not written.
const MUTANT_PREFILL_UNWRITTEN: bool = cfg!(leyline_mutant = "prefill_unwritten");

/// One prefilled line, mapped onto the running plan.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct PrefillEntry {
    /// When it is written in a run: [`FEEDS`](Self::FEEDS), after an op
    /// ([`after_op`](Self::after_op)), or [`SILENT`](Self::SILENT) at the end.
    pub(super) key: u64,
    /// The line slot of the scheduled plan.
    pub(super) line: u32,
    /// The running plan's buffer to copy, or `NONE`.
    pub(super) buf: u32,
    /// The application input channel to copy when `buf` is `NONE`, or `NONE`
    /// for silence.
    pub(super) app: u32,
}

impl PrefillEntry {
    /// An unused entry.
    pub(super) const EMPTY: PrefillEntry = PrefillEntry {
        key: Self::SILENT,
        line: NONE,
        buf: NONE,
        app: NONE,
    };
    /// Written right after the application feeds.
    pub(super) const FEEDS: u64 = 0;
    /// Written with silence after every op.
    pub(super) const SILENT: u64 = 2 << 32;

    /// Written right after op `op` writes its own lines.
    #[inline]
    pub(super) const fn after_op(op: u32) -> u64 {
        (1 << 32) | op as u64
    }
}

/// Whether the parts of an edge slot are consistent: a waiting fill and a
/// running crossfade never coexist, a gone edge crosses nothing, and a retap
/// waits in at most one place.
fn consistent(e: &EdgeSlot) -> bool {
    let cross: Option<Cross> = e.cross;
    let fill: Option<FillArm> = e.fill;
    let waits: [Option<Queued>; 2] = [e.queued, e.next];
    !(fill.is_some() && cross.is_some())
        && !(e.is_gone() && cross.is_some())
        && !(waits[0].is_some() && waits[1].is_some())
}

/// Plans edge `e` for this run and advances it. Counts a fill crossfade that
/// starts after the plan's adoption frame.
///
/// # Safety
///
/// R1 for the edge's slot and lines. No mutable access to its lines is in
/// progress.
pub(super) unsafe fn plan_edge<N: Node>(cx: &Ctx<'_, N>, w: Wires<'_>, e: &Edge) -> Segments {
    let t = cx.t;
    let line = if e.src_lines == NONE {
        NONE
    } else {
        w.line_refs[e.src_lines as usize]
    };
    let written = if line == NONE {
        u64::MAX
    } else {
        // SAFETY: R1 for the edge's lines (caller), no writer in progress.
        unsafe { t.line_written(line) }
    };
    let line_len = |l: u32| {
        // SAFETY: R1. A line an edge waits on belongs to the edge's source,
        // and every plan holding the edge holds that line. No mutable access
        // to any line is in progress while an edge is planned.
        unsafe { t.line_len(l) }
    };
    let rc = RunCtx {
        n: w.n as u32,
        written,
        line_len,
        block: cx.block,
        fl: cx.fl,
    };
    let body = |s: &mut EdgeSlot| {
        let segs = s.plan_run(&rc);
        debug_assert!(consistent(s), "inconsistent edge slot {s:?}");
        segs
    };
    // SAFETY: R1 for the edge slot (caller). `body` touches only line cells,
    // never this edge cell.
    let segs = unsafe { t.with_edge(e.slot, body) };
    if let Some(off) = segs.fill_start
        && w.frame + u64::from(off) > w.adopted_at
    {
        cx.fills.set(cx.fills.get() + 1);
    }
    segs
}

/// Mixes one read of channel `c` of `e` into `part`, which covers frames
/// `a..b` of the run.
///
/// # Safety
///
/// - R1 for the line slots of `e`.
/// - No mutable slice of `e`'s source buffers is alive.
/// - `part` is not one of those buffers.
#[allow(clippy::too_many_arguments, reason = "one read's whole context")]
unsafe fn mix_read<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    e: &Edge,
    c: usize,
    r: Read,
    a: usize,
    b: usize,
    part: &mut [f32],
    first: bool,
) {
    if r.tap == 0 && e.src_bufs != NONE {
        let buf = w.bufs[e.src_bufs as usize + c];
        // SAFETY: by the caller, no mutable slice of the source buffer is
        // alive, and `part` is a different buffer or lies outside the arena.
        let src = unsafe { w.arena.read(buf, b) };
        mix_slice(cx.fades, part, &src[a..b], r.gain, first);
        return;
    }
    let slot = if e.src_lines == NONE {
        NONE
    } else {
        w.line_refs[e.src_lines as usize + c]
    };
    if slot == NONE {
        if first {
            part.fill(0.0);
        }
        return;
    }
    let tap = r.tap + (w.n - b) as u32;
    let fades = cx.fades;
    // SAFETY: R1 for the line (caller). Lines are written only between ops,
    // never while a mix is in progress, so no mutable access to this line
    // exists now.
    unsafe {
        cx.t.with_line_ref(slot, |l| {
            l.mix_tap(fades, part, tap, r.gain, first);
        });
    };
}

/// Mixes one segment of channel `c` of `e` into `dst`, which holds the run's
/// first `dst.len()` frames.
///
/// # Safety
///
/// As [`mix_read`].
unsafe fn mix_segment<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    e: &Edge,
    c: usize,
    s: &Segment,
    dst: &mut [f32],
    first: bool,
) {
    let m = dst.len();
    let a = s.off as usize;
    if a >= m {
        return;
    }
    let b = (a + s.len as usize).min(m);
    let part = &mut dst[a..b];
    let mut first = first;
    let mut read = false;
    for r in s.reads.iter().flatten() {
        // SAFETY: forwarded from the caller.
        unsafe { mix_read(cx, w, e, c, *r, a, b, part, first) };
        first = false;
        read = true;
    }
    if !read && first {
        part.fill(0.0);
    }
}

/// Mixes channel `c` of edge `e`, planned as `segs`, into `dst`.
///
/// It writes if `first` is set, and adds otherwise. If `dst` is shorter than
/// the run, it takes the run's first `dst.len()` frames; a line read then
/// uses a tap later by the difference, so the alignment is kept.
///
/// # Safety
///
/// As [`mix_read`].
unsafe fn mix_channel<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    e: &Edge,
    c: usize,
    segs: &Segments,
    dst: &mut [f32],
    first: bool,
) {
    let m = dst.len().min(w.n);
    let dst = &mut dst[..m];
    for s in segs.as_slice() {
        // SAFETY: forwarded from the caller.
        unsafe { mix_segment(cx, w, e, c, s, dst, first) };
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
pub(super) unsafe fn mix_port<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    edges: &[Edge],
    port: &InPort,
) {
    let scratch = &w.bufs[port.bufs as usize..][..usize::from(port.channels)];
    if cfg!(debug_assertions) {
        for &b in scratch {
            // SAFETY: no other slice of the arena is alive (caller), and this
            // slice dies at the end of the statement.
            unsafe { w.arena.write(b, w.n) }.fill(f32::NAN);
        }
    }
    let write_zero = cx.silent_turn == SilentTurn::WriteZero && !MUTANT_SILENT_TURN_IGNORED;
    let zero = if MUTANT_SILENT_TURN_NEGATIVE_ZERO {
        -0.0_f32
    } else {
        0.0_f32
    };
    let mut first = true;
    for e in &edges[port.edges.range()] {
        // SAFETY: R1 for the edge and its lines (caller); no line is being
        // written.
        let segs = unsafe { plan_edge(cx, w, e) };
        let zero_turn = match segs.turn {
            Turn::Sound => false,
            Turn::Silent => write_zero,
            Turn::Gone => write_zero && MUTANT_SILENT_TURN_GONE_TAKES_TURN,
        };
        if zero_turn {
            for &b in scratch {
                // SAFETY: the scratch buffers are written only by this op;
                // this is the only slice of `b` alive.
                let dst = unsafe { w.arena.write(b, w.n) };
                if first {
                    dst.fill(zero);
                } else {
                    for d in dst.iter_mut() {
                        *d += zero;
                    }
                }
            }
            first = false;
            continue;
        }
        if segs.turn != Turn::Sound {
            continue;
        }
        for (c, &b) in scratch.iter().enumerate() {
            // SAFETY: the scratch buffers are written only by this op and are
            // distinct from every source it reads (`Plan::validate`). This is
            // the only slice of `b` alive.
            let dst = unsafe { w.arena.write(b, w.n) };
            // SAFETY: R1 for the edge's lines (caller). No mutable slice of a
            // source buffer is alive, and `dst` is not a source.
            unsafe { mix_channel(cx, w, e, c, &segs, dst, first) };
        }
        first = false;
    }
    if first {
        for &b in scratch {
            // SAFETY: as above. The slice dies at the end of the statement.
            unsafe { w.arena.write(b, w.n) }.fill(0.0);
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
pub(super) unsafe fn mix_app_outs<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    edges: &[Edge],
    io: &mut Io<'_, '_>,
    start: usize,
) {
    for e in edges {
        // SAFETY: R1 for the edge and its lines (caller).
        let segs = unsafe { plan_edge(cx, w, e) };
        if segs.turn != Turn::Sound {
            continue;
        }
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
            unsafe { mix_channel(cx, w, e, c, &segs, &mut out[start..end], false) };
        }
    }
}

/// Advances edges without mixing them: the application edges of a
/// suspended group's members. Skipping the add is identical to adding
/// silence to outputs that were zeroed.
///
/// # Safety
///
/// R1 for the edges and their lines. No line is being written.
pub(super) unsafe fn advance_edges<N: Node>(cx: &Ctx<'_, N>, w: Wires<'_>, edges: &[Edge]) {
    for e in edges {
        // SAFETY: forwarded from the caller.
        let _ = unsafe { plan_edge(cx, w, e) };
    }
}

/// Writes the prefilled lines of `entries` for this run.
///
/// # Safety
///
/// - R1 for the lines (the runner holds the scheduled plan).
/// - No mutable slice of the buffers named is alive.
pub(super) unsafe fn write_prefill<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    entries: &[PrefillEntry],
    inputs: &[&[f32]],
    io_start: usize,
) {
    if MUTANT_PREFILL_UNWRITTEN {
        return;
    }
    let n = w.n;
    for p in entries {
        if p.buf != NONE {
            // SAFETY: no mutable slice of the buffer is alive (caller).
            let src = unsafe { w.arena.read(p.buf, n) };
            // SAFETY: R1 for the line (caller). Its memory is separate from
            // the arena.
            unsafe { cx.t.with_line(p.line, |l| l.write(src)) };
        } else if p.app != NONE {
            let avail = inputs
                .get(p.app as usize)
                .and_then(|s| s.get(io_start..))
                .unwrap_or(&[]);
            let m = avail.len().min(n);
            // SAFETY: R1 for the line (caller).
            unsafe {
                cx.t.with_line(p.line, |l| {
                    l.write(&avail[..m]);
                    l.write_zeros(n - m);
                });
            };
        } else {
            // SAFETY: R1 for the line (caller).
            unsafe { cx.t.with_line(p.line, |l| l.write_zeros(n)) };
        }
    }
}

/// Writes `n` frames of silence into each prefilled line of `entries`: their
/// sources are asleep in a suspended segment.
///
/// # Safety
///
/// R1 for the lines (the runner holds the scheduled plan).
pub(super) unsafe fn write_prefill_zeros<N: Node>(
    cx: &Ctx<'_, N>,
    n: usize,
    entries: &[PrefillEntry],
) {
    if MUTANT_PREFILL_UNWRITTEN {
        return;
    }
    for p in entries {
        // SAFETY: R1 for the line (caller).
        unsafe { cx.t.with_line(p.line, |l| l.write_zeros(n)) };
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn prefill_keys_order_feeds_ops_then_silence() {
        assert!(PrefillEntry::FEEDS < PrefillEntry::after_op(0));
        assert!(PrefillEntry::after_op(3) < PrefillEntry::after_op(4));
        assert!(PrefillEntry::after_op(u32::MAX) < PrefillEntry::SILENT);
        assert_eq!(PrefillEntry::EMPTY.key, PrefillEntry::SILENT);
    }

    #[test]
    fn an_empty_edge_slot_is_consistent() {
        assert!(consistent(&EdgeSlot::EMPTY));
    }
}
