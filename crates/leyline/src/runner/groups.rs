//! Groups at run time: decisions, suspension, boundary silence, resume, and
//! carrying groups across an adoption.
//!
//! # Decisions
//!
//! At each decision point `D` ([`begin_run`] with `decide` set), before any
//! op of the run starting at `D`, each group of the running plan is taken in
//! table order. A group whose `forced` flag is set skips this decision, and
//! the flag is cleared: a plan changed its member set, so it runs from the
//! adoption frame until the next decision point. Any other group asks its
//! gate through [`Node::gate`], with the gate's state and its parameter
//! records as of `D`. Under `ParamVisibility::FromRunStart` those records
//! include the on-time frame-`D` changes, found with the same walk and room
//! as `take_params` and applied to the records first.
//!
//! # Suspension
//!
//! A group that goes from running to suspended at `D`, once:
//! - marks every member slot asleep from `D`;
//! - sets `caught_up = D` on every edge slot read by a member;
//! - releases every ghost absorbed into its segment, under R1 → R3.
//!
//! While suspended, a run skips the segment in one jump (`runner.rs`), and
//! [`suspended_run`] writes at the segment's end: zeros into the boundary
//! buffers, silence into the boundary lines, the boundary application
//! edges advanced without mixing, and no pushes on the boundary event
//! outputs. It counts the run and its frames.
//!
//! # Resume
//!
//! A member resumes at run start `r` when its group's gate runs it again,
//! when a plan changes its group's member set, or when the plan no longer
//! runs it inside a suspended group. In that order, before any op of the
//! run: its in-edges are caught up to `r`; the parameter changes due before
//! `r` are applied to its records; the events due before `r`, in the store
//! and in the rings that feed it, are dropped and counted; `Node::resume` is
//! called; each fed event input gets a `Suspended` reset at frame 0; its
//! seek sequence skips the markers before `r`; and its asleep flag is
//! cleared. No fade is applied.

use core::slice;

use super::{Ctx, Records, Run, Scratch, Wires, feeds_of, inc_of, mix, op_of, release_now};
use crate::ids::ParamIndex;
use crate::node::{GateContext, GateParams, Node, Resume};
use crate::params::{ParamRecords, Window};
use crate::plan::{Edge, GroupLists, GroupMember, InKind, NONE, Op, Plan, PlanGroup, Span};
use crate::process::ParamValue;
use crate::shared::{EventSlot, GroupSlot, Reporter, SlotData, SlotParts, UNSET};

/// Mutant: under `AfterRun`, the gate already sees the changes at the
/// decision frame.
const MUTANT_GATE_READS_PARAM_EARLY: bool = cfg!(leyline_mutant = "gate_reads_param_early");
/// Mutant: under `FromRunStart`, the frame-`D` changes are applied after the
/// gate decided.
const MUTANT_PARAM_APPLIED_AFTER_GATE: bool = cfg!(leyline_mutant = "param_applied_after_gate");
/// Mutant: the boundary buffers of a suspended group are not zeroed.
const MUTANT_SUSPENDED_BOUNDARY_STALE: bool = cfg!(leyline_mutant = "suspended_boundary_stale");
/// Mutant: the lines a suspended group shares with the outside are not
/// written with silence.
const MUTANT_SUSPENDED_BOUNDARY_LINE_UNWRITTEN: bool =
    cfg!(leyline_mutant = "suspended_boundary_line_unwritten");
/// Mutant: a resuming member's state is made anew.
const MUTANT_SUSPENDED_STATE_RESET: bool = cfg!(leyline_mutant = "suspended_state_reset");
/// Mutant: `Node::resume` is not called.
const MUTANT_RESUME_NOT_TOLD: bool = cfg!(leyline_mutant = "resume_not_told");
/// Mutant: `Resume::frames` is counted from the running plan's adoption.
const MUTANT_RESUME_FRAMES_FROM_ADOPTION: bool =
    cfg!(leyline_mutant = "resume_frames_from_adoption");
/// Mutant: a resuming member's in-edges are not caught up.
const MUTANT_ASLEEP_EDGE_NOT_CAUGHT_UP: bool = cfg!(leyline_mutant = "asleep_edge_not_caught_up");
/// Mutant: a resuming member gets no `Suspended` reset.
const MUTANT_SUSPENDED_RESET_MISSING: bool = cfg!(leyline_mutant = "suspended_reset_missing");
/// Mutant: suspended runs are not counted.
const MUTANT_SUSPENDED_RUNS_UNCOUNTED: bool = cfg!(leyline_mutant = "suspended_runs_uncounted");
/// Mutant: skipped frames are not counted.
const MUTANT_SKIPPED_FRAMES_UNCOUNTED: bool = cfg!(leyline_mutant = "skipped_frames_uncounted");
/// Mutant: a member that leaves a suspended group stays asleep.
const MUTANT_LEFT_MEMBER_STAYS_ASLEEP: bool = cfg!(leyline_mutant = "left_member_stays_asleep");
/// Mutant: a plan that changes a group's member set does not wake it.
const MUTANT_MEMBERSHIP_CHANGE_KEEPS_SUSPENDED: bool =
    cfg!(leyline_mutant = "membership_change_keeps_suspended");
/// Mutant: a wake by a plan clears the asleep flags without the resume
/// steps.
const MUTANT_EDIT_WAKE_SKIPS_RESUME: bool = cfg!(leyline_mutant = "edit_wake_skips_resume");
/// Mutant: wakes by a plan are not counted.
const MUTANT_EDIT_WAKE_UNCOUNTED: bool = cfg!(leyline_mutant = "edit_wake_uncounted");
/// Mutant: ring events due during a suspension are kept and delivered late.
const MUTANT_SUSPENDED_EVENTS_DELIVERED: bool = cfg!(leyline_mutant = "suspended_events_delivered");
/// Mutant: ring events dropped at resume are not counted.
const MUTANT_SUSPENDED_DROP_UNCOUNTED: bool = cfg!(leyline_mutant = "suspended_drop_uncounted");
/// Mutant: at resume, ring events due at or after the resume frame are
/// dropped too.
const MUTANT_SUSPENDED_WAKE_EVENT_DROPPED: bool =
    cfg!(leyline_mutant = "suspended_wake_event_dropped");

/// The part of `v` that `s` names, or nothing if it is out of range.
#[inline]
fn list<T>(v: &[T], s: Span) -> &[T] {
    v.get(s.range()).unwrap_or(&[])
}

/// Whether two member lists name the same instances.
fn same_members(a: &[GroupMember], b: &[GroupMember]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| (x.slot, x.inc) == (y.slot, y.inc))
}

/// A gate's parameter records, as its decision sees them.
struct GateView<'a> {
    targets: &'a [f64],
    ramps: &'a [u32],
    since: &'a [u64],
}

impl GateParams for GateView<'_> {
    fn targets(&self) -> &[f64] {
        self.targets
    }

    fn target(&self, index: ParamIndex) -> f64 {
        self.targets.get(usize::from(index)).copied().unwrap_or(0.0)
    }

    fn value(&self, index: ParamIndex) -> ParamValue {
        let i = usize::from(index);
        ParamValue {
            target: self.targets.get(i).copied().unwrap_or(0.0),
            ramp_frames: self.ramps.get(i).copied().unwrap_or(0),
            since: self.since.get(i).copied().unwrap_or(0),
        }
    }
}

/// Asks the gate of `g` whether its group runs in `run`. Returns `true` to
/// run.
///
/// # Safety
///
/// R1 for the gate's slot: the running plan refers to it, and a gate is a
/// live op, never released.
unsafe fn decide_gate<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &Plan<N>,
    g: &PlanGroup,
    run: Run,
    adopted_at: u64,
    gs: GroupSlot,
    rec: &mut Records<'_, N::Event>,
) -> bool {
    let Some(op) = plan.ops.get(g.gate_op as usize) else {
        return true;
    };
    let node = &plan.tables[op.table as usize][op.node as usize];
    let win = Window {
        slot: op.slot,
        inc: inc_of(&plan.op_index, op.slot),
        lead: op.lead,
        start: run.frame,
        end: run.frame + run.n as u64,
    };
    let cap = rec.sc.params_cap.min(rec.sc.params.capacity());
    let peek_before = if cx.from_run_start {
        !MUTANT_PARAM_APPLIED_AFTER_GATE
    } else {
        MUTANT_GATE_READS_PARAM_EARLY
    };
    let peek_after = cx.from_run_start && MUTANT_PARAM_APPLIED_AFTER_GATE;
    let suspended_for = gs.suspended.then(|| run.frame.saturating_sub(gs.since));
    let pipeline = &mut *rec.pipeline;
    let body = |d: &mut SlotData<N::State>| -> bool {
        let SlotParts {
            state,
            params,
            ramps,
            since,
        } = d.parts();
        if peek_before {
            let mut r = ParamRecords {
                params: &mut *params,
                ramps: &mut *ramps,
                since: &mut *since,
            };
            pipeline.peek_params(&win, cap, |i, c, f| r.record(i, c, f));
        }
        let decision = match state {
            Some(s) => {
                let view = GateView {
                    targets: &*params,
                    ramps: &*ramps,
                    since: &*since,
                };
                let gcx = GateContext::new(g.id, run.frame, adopted_at, suspended_for, &view);
                node.gate(&*s, &gcx)
            }
            None => true,
        };
        if peek_after {
            let mut r = ParamRecords {
                params,
                ramps,
                since,
            };
            pipeline.peek_params(&win, cap, |i, c, f| r.record(i, c, f));
        }
        decision
    };
    // SAFETY: R1 for the gate's slot with its released flag clear (caller).
    // `body` touches the pipeline and the node, never the tables.
    unsafe { cx.t.with_state(op.slot, body) }
}

/// Releases every ghost absorbed into `g`'s segment that is not released
/// yet.
///
/// # Safety
///
/// R1 for the absorbed ghosts' slots and the edges they feed: `plan` is held
/// by the runner.
unsafe fn release_absorbed<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &Plan<N>,
    g: &PlanGroup,
    reporter: &mut Reporter<N>,
) {
    let t = cx.t;
    for &a in list(&plan.group_lists.ops, g.absorbed) {
        let Some(op) = plan.ops.get(a as usize) else {
            continue;
        };
        // SAFETY: R1: the plan refers to the ghost's slot.
        if unsafe { t.released(op.slot) } {
            continue;
        }
        let watches = list(&plan.watches, op.watch);
        let app_out = list(&plan.edges, op.app_out);
        // SAFETY: R1 for the slot and its edges (caller); the released flag
        // is clear (checked above), and nothing touches the state again.
        unsafe { release_now(cx, op.slot, watches, app_out, reporter) };
    }
}

/// Group `g` goes from running to suspended at engine frame `d`.
///
/// # Safety
///
/// R1 for every slot the group names: `plan` is the running plan.
unsafe fn suspend<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &Plan<N>,
    g: &PlanGroup,
    d: u64,
    reporter: &mut Reporter<N>,
) {
    let t = cx.t;
    let gl = &plan.group_lists;
    for m in list(&gl.members, g.members) {
        // SAFETY: R1: the plan refers to every member's slot.
        unsafe { t.set_asleep(m.slot, d) };
    }
    for &s in list(&gl.edges, g.in_edges) {
        // SAFETY: R1: the plan refers to every edge read by a member. The
        // closure touches only this edge.
        unsafe { t.with_edge(s, |e| e.caught_up = d) };
    }
    // SAFETY: forwarded from the caller.
    unsafe { release_absorbed(cx, plan, g, reporter) };
}

/// Catches edge `slot`, whose source line list starts at `src_lines` in
/// `plan`, up to engine frame `to`.
///
/// # Safety
///
/// R1 for the edge and its lines. No line is being written.
unsafe fn catch_up_edge<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &Plan<N>,
    slot: u32,
    src_lines: u32,
    to: u64,
) {
    let t = cx.t;
    let line = if src_lines == NONE {
        NONE
    } else {
        plan.line_refs
            .get(src_lines as usize)
            .copied()
            .unwrap_or(NONE)
    };
    let written = if line == NONE {
        u64::MAX
    } else {
        // SAFETY: R1 for the line (caller), no writer in progress.
        unsafe { t.line_written(line) }
    };
    let line_len = |l: u32| {
        // SAFETY: R1. A line an edge waits on belongs to the edge's source,
        // and every plan holding the edge holds that line. No mutable access
        // to any line is in progress.
        unsafe { t.line_len(l) }
    };
    let (block, fl) = (cx.block, cx.fl);
    // SAFETY: R1 for the edge (caller). The closure touches only line cells.
    unsafe { t.with_edge(slot, |e| e.catch_up(to, written, line_len, block, fl)) };
}

/// Resumes the asleep instance of `op` at engine frame `r`. Nothing happens
/// if it is not asleep.
///
/// # Safety
///
/// R1 for the op's slot, its edges, its lines and its event-edge slots: the
/// runner holds `plan`. The op is live, so its released flag is clear.
unsafe fn resume_member<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &Plan<N>,
    op: &Op,
    r: u64,
    adopted_at: u64,
    rec: &mut Records<'_, N::Event>,
) {
    let t = cx.t;
    let slot = op.slot;
    // SAFETY: R1: the plan refers to the slot (caller).
    if !unsafe { t.asleep(slot) } {
        return;
    }
    // SAFETY: as above.
    let asleep_since = unsafe { t.asleep_since(slot) };

    // 1. Catch up every in-edge.
    if !MUTANT_ASLEEP_EDGE_NOT_CAUGHT_UP {
        for p in list(&plan.in_ports, op.inputs) {
            if p.kind != InKind::Mix {
                continue;
            }
            for e in list(&plan.edges, p.edges) {
                // SAFETY: R1 for the edge and its lines (caller); no line is
                // being written between runs.
                unsafe { catch_up_edge(cx, plan, e.slot, e.src_lines, r) };
            }
        }
    }

    // 3a. Drop what the rings feeding it hold for before `r`.
    for p in 0..usize::from(op.event_inputs) {
        for f in feeds_of(plan, op, p) {
            if f.edge == NONE {
                continue;
            }
            let Some(e) = plan.event_edges.get(f.edge as usize) else {
                continue;
            };
            if !e.ring {
                continue;
            }
            let cut = |s: &mut EventSlot<N::Event>| -> usize {
                let Some(ring) = s.ring.as_mut() else {
                    return 0;
                };
                if MUTANT_SUSPENDED_EVENTS_DELIVERED {
                    0
                } else if MUTANT_SUSPENDED_WAKE_EVENT_DROPPED {
                    ring.clear()
                } else {
                    ring.drop_before(r)
                }
            };
            // SAFETY: R1: the plan refers to the slot of each of its event
            // connections (caller). The closure touches only this slot.
            let n = unsafe { cx.core.event_slots.with_slot(e.slot, cut) };
            if !MUTANT_SUSPENDED_DROP_UNCOUNTED {
                rec.delivery.events_dropped_suspended += n as u64;
            }
        }
    }

    // 2, 3b and 4. Parameters, store events, and the node.
    let node = &plan.tables[op.table as usize][op.node as usize];
    let env = &cx.core.env;
    let win = Window {
        slot,
        inc: inc_of(&plan.op_index, slot),
        lead: op.lead,
        start: r,
        end: r,
    };
    let pipeline = &mut *rec.pipeline;
    let delivery = &mut *rec.delivery;
    let body = |d: &mut SlotData<N::State>| {
        let SlotParts {
            state,
            params,
            ramps,
            since,
        } = d.parts();
        let records = ParamRecords {
            params,
            ramps,
            since,
        };
        let _ = pipeline.resume(&win, records, delivery);
        if let Some(s) = state {
            if MUTANT_SUSPENDED_STATE_RESET {
                *s = node.make_state(env);
            }
            if !MUTANT_RESUME_NOT_TOLD {
                let frames = if MUTANT_RESUME_FRAMES_FROM_ADOPTION {
                    r.saturating_sub(adopted_at)
                } else {
                    r.saturating_sub(asleep_since)
                };
                node.resume(s, Resume::new(frames, asleep_since));
            }
        }
    };
    // SAFETY: R1 for the slot with its released flag clear (caller). `body`
    // touches the pipeline and the node, never the tables.
    unsafe { t.with_state(slot, body) };

    // 5. One `Suspended` reset per fed event input.
    if !MUTANT_SUSPENDED_RESET_MISSING {
        for p in 0..usize::from(op.event_inputs) {
            if feeds_of(plan, op, p).is_empty() {
                continue;
            }
            let g = op.event_ins.start as usize + p;
            if let Some(x) = rec.sc.susp_reset.get_mut(g) {
                *x = true;
            }
        }
    }

    // 6. The `Suspended` reset subsumes the seeks before `r`.
    rec.pipeline.skip_seeks(slot, op.lead, r);

    // 7. Awake.
    // SAFETY: R1, as above.
    let _ = unsafe { t.clear_asleep(slot) };
}

/// Prepares one run of the running plan `plan`: decides its groups if
/// `decide`, suspends and resumes accordingly, and records in
/// `rec.sc.gsusp` which groups are suspended in this run.
///
/// With no groups, this is an empty loop.
///
/// # Safety
///
/// The caller holds the runner role and holds `plan` as its running plan
/// (R1 for every slot it refers to).
pub(super) unsafe fn begin_run<N: Node>(
    cx: &Ctx<'_, N>,
    plan: &Plan<N>,
    run: Run,
    decide: bool,
    adopted_at: u64,
    rec: &mut Records<'_, N::Event>,
    reporter: &mut Reporter<N>,
) {
    let gt = &cx.core.groups;
    for (gi, g) in plan.groups.iter().enumerate() {
        // SAFETY: R1: the running plan refers to its group slots. The
        // closure touches only this slot.
        let gs = unsafe { gt.with_group(g.slot, |s| *s) };
        let mut suspended = gs.suspended;
        if decide {
            if gs.forced {
                // SAFETY: as above.
                unsafe { gt.with_group(g.slot, |s| s.forced = false) };
            } else {
                // SAFETY: R1 for the gate's slot (caller); a gate is live.
                let run_it = unsafe { decide_gate(cx, plan, g, run, adopted_at, gs, rec) };
                if run_it && gs.suspended {
                    // SAFETY: as above, for the group slot.
                    unsafe { gt.with_group(g.slot, |s| s.suspended = false) };
                    for m in list(&plan.group_lists.members, g.members) {
                        if let Some(op) = plan.ops.get(m.op as usize) {
                            // SAFETY: R1 for the member and its connections
                            // (caller).
                            unsafe { resume_member(cx, plan, op, run.frame, adopted_at, rec) };
                        }
                    }
                } else if !run_it && !gs.suspended {
                    // SAFETY: as above, for the group slot.
                    unsafe {
                        gt.with_group(g.slot, |s| {
                            s.suspended = true;
                            s.since = run.frame;
                        });
                    };
                    // SAFETY: R1 for every slot the group names (caller).
                    unsafe { suspend(cx, plan, g, run.frame, reporter) };
                }
                suspended = !run_it;
            }
        }
        if let Some(x) = rec.sc.gsusp.get_mut(gi) {
            *x = suspended;
        }
    }
}

/// Writes what a suspended group `pg` shows the outside at the end of its
/// skipped segment, and counts the run.
///
/// # Safety
///
/// - R1 for the group's boundary lines and edges.
/// - No slice of the arena is alive.
pub(super) unsafe fn suspended_run<N: Node>(
    cx: &Ctx<'_, N>,
    w: Wires<'_>,
    pg: &PlanGroup,
    gl: &GroupLists,
    edges: &[Edge],
    sc: &mut Scratch,
) {
    if !MUTANT_SUSPENDED_BOUNDARY_STALE {
        for &b in list(&gl.bufs, pg.boundary_bufs) {
            // SAFETY: no other slice of the arena is alive (caller). A
            // boundary buffer is a member output; liveness guarantees that
            // nothing alive at the segment's end shares it.
            unsafe { w.arena.write(b, w.n) }.fill(0.0);
        }
    }
    if !MUTANT_SUSPENDED_BOUNDARY_LINE_UNWRITTEN {
        let n = w.n;
        for &l in list(&gl.lines, pg.boundary_lines) {
            // SAFETY: R1 for the line (caller). The closure touches only it.
            unsafe { cx.t.with_line(l, |x| x.write_zeros(n)) };
        }
    }
    for &e in list(&gl.app, pg.boundary_app) {
        if let Some(edge) = edges.get(e as usize) {
            // SAFETY: R1 for the edge and its lines (caller); no line is
            // being written.
            unsafe { mix::advance_edges(cx, w, slice::from_ref(edge)) };
        }
    }
    for &e in list(&gl.events, pg.boundary_events) {
        if let Some(x) = sc.out_pushed.get_mut(e as usize) {
            *x = 0;
        }
    }
    let runs = u64::from(!MUTANT_SUSPENDED_RUNS_UNCOUNTED);
    let frames = if MUTANT_SKIPPED_FRAMES_UNCOUNTED {
        0
    } else {
        w.n as u64
    };
    cx.core.stats.add_suspended(pg.slot, runs, frames);
}

/// Carries the groups across the adoption of `new` after `old` at engine
/// frame `a`. Call it before the edge requests of `new` apply.
///
/// - A group whose member set changed, or whose slot is new, runs from `a`:
///   not suspended, its decision at `a` skipped. A suspended one counts a
///   wake, and its asleep members resume at `a`.
/// - A group that stays suspended gives its fresh in-edges `caught_up = a`,
///   and releases the ghosts absorbed into its segment.
/// - Every asleep member of `old` that `new` runs live, outside any
///   suspended group, resumes at `a`. A group that vanished while suspended
///   counts one wake.
/// - Every edge named by a request whose destination is still asleep is
///   caught up to `a`.
///
/// # Safety
///
/// The caller holds the runner role, and holds both `old` (running) and
/// `new` (being adopted): R1 for every slot either refers to.
pub(super) unsafe fn adopt_groups<N: Node>(
    cx: &Ctx<'_, N>,
    old: Option<&Plan<N>>,
    new: &Plan<N>,
    a: u64,
    rec: &mut Records<'_, N::Event>,
    reporter: &mut Reporter<N>,
) {
    let t = cx.t;
    let gt = &cx.core.groups;
    let stats = &cx.core.stats;
    let gl = &new.group_lists;
    for g in new.groups.iter() {
        let prev = old.and_then(|o| {
            let k = o.groups.binary_search_by_key(&g.slot, |x| x.slot).ok()?;
            Some((o, &o.groups[k]))
        });
        let changed = match prev {
            None => true,
            Some((o, p)) => !same_members(
                list(&o.group_lists.members, p.members),
                list(&gl.members, g.members),
            ),
        };
        if changed && !MUTANT_MEMBERSHIP_CHANGE_KEEPS_SUSPENDED {
            // SAFETY: R1: `new` refers to its group slots. The closure
            // touches only this slot.
            let was = unsafe {
                gt.with_group(g.slot, |s| {
                    let was = s.suspended;
                    s.suspended = false;
                    s.forced = true;
                    was
                })
            };
            if was && !MUTANT_EDIT_WAKE_UNCOUNTED {
                stats.add_group_wake(Some(g.slot));
            }
            for m in list(&gl.members, g.members) {
                // SAFETY: R1: `new` refers to every member's slot.
                if !unsafe { t.asleep(m.slot) } {
                    continue;
                }
                if MUTANT_EDIT_WAKE_SKIPS_RESUME {
                    // SAFETY: as above.
                    let _ = unsafe { t.clear_asleep(m.slot) };
                } else if let Some(op) = new.ops.get(m.op as usize) {
                    // SAFETY: R1 for the member and its connections (caller).
                    unsafe { resume_member(cx, new, op, a, a, rec) };
                }
            }
        } else {
            // SAFETY: R1, as above.
            let suspended = unsafe { gt.with_group(g.slot, |s| s.suspended) };
            if suspended {
                for &s in list(&gl.edges, g.in_edges) {
                    // SAFETY: R1: `new` refers to every edge read by a
                    // member. The closure touches only this edge.
                    unsafe {
                        t.with_edge(s, |e| {
                            if e.caught_up == UNSET {
                                e.caught_up = a;
                            }
                        });
                    };
                }
                // SAFETY: R1 for the absorbed ghosts and their edges (caller).
                unsafe { release_absorbed(cx, new, g, reporter) };
            }
        }
    }
    if let Some(o) = old {
        for og in o.groups.iter() {
            let vanished = new
                .groups
                .binary_search_by_key(&og.slot, |x| x.slot)
                .is_err();
            let vanished_suspended = if vanished {
                // SAFETY: R1: the runner still holds `old`, which refers to
                // the slot. The closure touches only this slot.
                unsafe { gt.with_group(og.slot, |s| s.suspended) }
            } else {
                false
            };
            if vanished_suspended && !MUTANT_EDIT_WAKE_UNCOUNTED {
                stats.add_group_wake(None);
            }
            for m in list(&o.group_lists.members, og.members) {
                // SAFETY: R1: `old` refers to every member's slot.
                if !unsafe { t.asleep(m.slot) } {
                    continue;
                }
                let Some(op) = op_of(new, m.slot, m.inc).filter(|op| !op.ghost) else {
                    continue;
                };
                let in_suspended = op.group != NONE
                    && new.groups.get(op.group as usize).is_some_and(|ng| {
                        // SAFETY: R1: `new` refers to its group slots.
                        unsafe { gt.with_group(ng.slot, |s| s.suspended) }
                    });
                if in_suspended || MUTANT_LEFT_MEMBER_STAYS_ASLEEP {
                    continue;
                }
                // SAFETY: R1 for the instance and its connections in `new`
                // (caller).
                unsafe { resume_member(cx, new, op, a, a, rec) };
            }
        }
    }
    for s in new.starts.iter() {
        if s.dest_slot == NONE {
            continue;
        }
        // SAFETY: R1: `new` refers to every request's destination slot
        // (`Plan::validate`).
        if !unsafe { t.asleep(s.dest_slot) } {
            continue;
        }
        let src_lines = new
            .edges
            .iter()
            .find(|e| e.slot == s.slot)
            .map_or(NONE, |e| e.src_lines);
        // SAFETY: R1 for the edge and its lines (caller); no line is being
        // written during an adoption.
        unsafe { catch_up_edge(cx, new, s.slot, src_lines, a) };
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::audio::{Audio, Io, Processed};
    use crate::config::{Config, Env};
    use crate::desc::{Description, GroupId};
    use crate::event::{Incoming, ResetCause};
    use crate::ids::NodeId;
    use crate::node::{EventPorts, Ports};
    use crate::plan::When;
    use crate::process::Process;
    use crate::time::{Change, Time};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{
        AtomicU64 as StdAtomicU64, AtomicUsize as StdAtomicUsize, Ordering as StdOrdering,
    };

    #[test]
    fn member_lists_compare_by_instance() {
        let m = |op, slot, inc| GroupMember { op, slot, inc };
        assert!(same_members(&[m(1, 2, 3)], &[m(7, 2, 3)]), "ops may move");
        assert!(!same_members(&[m(1, 2, 3)], &[m(1, 2, 4)]), "a replacement");
        assert!(!same_members(&[m(1, 2, 3)], &[]), "a member left");
        assert!(same_members(&[], &[]));
    }

    #[test]
    fn a_gate_view_reads_like_process() {
        let targets = [0.5, 2.0];
        let ramps = [0, 64];
        let since = [3, 9];
        let v = GateView {
            targets: &targets,
            ramps: &ramps,
            since: &since,
        };
        assert_eq!(v.targets(), &[0.5, 2.0]);
        assert_eq!(v.target(1), 2.0);
        assert_eq!(v.target(5), 0.0);
        let p = v.value(1);
        assert_eq!((p.target, p.ramp_frames, p.since), (2.0, 64, 9));
        assert_eq!(v.value(5).ramp_frames, 0);
    }

    // ===== events into a suspended member, end to end =====

    const SUSPENDED: u64 = 1_000;

    struct Log {
        items: [StdAtomicU64; 16],
        len: StdAtomicUsize,
    }

    impl Log {
        fn new() -> StdArc<Log> {
            StdArc::new(Log {
                items: core::array::from_fn(|_| StdAtomicU64::new(0)),
                len: StdAtomicUsize::new(0),
            })
        }
        fn push(&self, frame: u64, code: u64) {
            let i = self.len.fetch_add(1, StdOrdering::SeqCst);
            if let Some(s) = self.items.get(i) {
                s.store((frame << 16) | code, StdOrdering::SeqCst);
            }
        }
        fn take(&self) -> Vec<(u64, u64)> {
            let n = self.len.swap(0, StdOrdering::SeqCst).min(16);
            (0..n)
                .map(|i| {
                    let v = self.items[i].load(StdOrdering::SeqCst);
                    (v >> 16, v & 0xffff)
                })
                .collect()
        }
    }

    enum G {
        Gate,
        Sink(StdArc<Log>),
    }

    impl Node for G {
        type State = ();
        type Event = u8;
        fn ports(&self) -> Ports<'_> {
            match self {
                G::Gate => Ports::NONE,
                G::Sink(_) => Ports::new(&[], &[1]),
            }
        }
        fn event_ports(&self) -> EventPorts {
            match self {
                G::Gate => EventPorts::NONE,
                G::Sink(_) => EventPorts::new(1, 0),
            }
        }
        fn param_count(&self) -> u16 {
            match self {
                G::Gate => 1,
                G::Sink(_) => 0,
            }
        }
        fn param_default(&self, _index: ParamIndex) -> f64 {
            1.0
        }
        fn compatible_with(&self, older: &Self) -> bool {
            core::mem::discriminant(self) == core::mem::discriminant(older)
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), cx: &mut Process<'_, u8>) {
            if let G::Sink(log) = self {
                let base = cx.frame();
                for e in cx.events_in().port(0) {
                    let code = match e.kind {
                        Incoming::Event(v) => u64::from(v),
                        Incoming::Reset(ResetCause::Suspended) => SUSPENDED,
                        Incoming::Reset(_) => 999,
                    };
                    log.push(base + u64::from(e.frame), code);
                }
                cx.outputs().port(0).fill(0.0);
            }
        }
        fn gate(&self, _state: &(), cx: &GateContext<'_>) -> bool {
            cx.param(0) > 0.5
        }
    }

    fn block(audio: &mut Audio<G>) {
        let mut out = [0.0_f32; 16];
        let inputs: [&[f32]; 0] = [];
        let mut outs: [&mut [f32]; 1] = [&mut out];
        assert_eq!(
            audio.process(Io::new(16, &inputs, &mut outs)),
            Processed::Rendered
        );
    }

    #[test]
    fn events_into_a_suspended_member_are_dropped_and_replaced_by_a_reset() {
        let (gate, sink) = (NodeId(1), NodeId(2));
        let mut c = Config::new(48_000, 16);
        c.fade_frames = 0;
        c.max_nodes = 4;
        c.max_connections = 4;
        c.max_fading_nodes = 4;
        c.max_fading_connections = 4;
        c.max_event_connections = 4;
        let (mut control, mut audio) = crate::new::<G>(c).expect("a valid config");
        let log = Log::new();
        let mut d = Description::new();
        d.add(gate, G::Gate)
            .add(sink, G::Sink(log.clone()))
            .connect_output(sink.port(0), 0)
            .connect_sends(sink.port(0))
            .group(GroupId(5), gate, [sink]);
        control.publish(d, When::Asap).expect("compiles");
        block(&mut audio);
        assert_eq!(
            control.set_param(gate, 0, Change::Step(0.0), Time::Now),
            Ok(())
        );
        block(&mut audio);
        block(&mut audio);
        assert_eq!(control.send(sink, 0, 5, Time::Processing(40)), Ok(()));
        assert_eq!(
            control.set_param(gate, 0, Change::Step(1.0), Time::Now),
            Ok(())
        );
        assert_eq!(control.send(sink, 0, 6, Time::Processing(70)), Ok(()));
        block(&mut audio);
        block(&mut audio);
        assert_eq!(
            log.take(),
            vec![(64, SUSPENDED), (70, 6)],
            "the reset at resume, then the event due after it"
        );
        let s = control.status().delivery;
        assert_eq!(s.events_dropped_suspended, 1);
        assert_eq!(s.events_late, 0);
    }
}
