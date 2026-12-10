//! The event half of a run: opening and closing an op's event outputs,
//! building its event inputs, and the event side of an adoption.
//!
//! # One op's events in a run
//!
//! 1. **Outputs.** Each output's room is its region and the free entries of
//!    every ring it feeds. A ring that feeds a member of a group suspended in
//!    this run first drops the entries due before the run's end: the member
//!    resumes no earlier than the next run, so these are certain drops,
//!    counted in `events_dropped_suspended`. The source never sees
//!    `DelayFull` because of a sleeping reader.
//! 2. **Inputs.** A direct input with no reset reads its source's output
//!    region. Every other input is merged into its own region: the waiting
//!    sources (rings, control's sends, a detached ring's source) are staged
//!    at the region's end, within `max_events_per_input`, then everything is
//!    merged from the region's start by (frame, resets first, feed). The
//!    writes never overtake an unread staged item, because the region has
//!    room for every item.
//!
//!    The resets of an input in a run are: one `Suspended` reset at frame 0
//!    if the instance has just resumed (it subsumes the edit reset), or else
//!    the edit reset of the plan's first run, then the seeks due in the run.
//! 3. **The node runs** (in `runner.rs`).
//! 4. **Close.** Each push goes into every ring its port feeds, at
//!    `max(frame + tap, last)`, so one connection never reorders. Pushes on
//!    an undelayed connection into a member of a suspended group are not
//!    delivered, and are counted in `events_dropped_suspended`.
//!
//! # The edit resets of an adoption
//!
//! [`edit_events`] discards the items still in the rings of event
//! connections the new plan drops, and counts them. It records an edit reset
//! for every event input whose feeds changed (`FeedChanged`: a connection or
//! control feed removed, a source removed or replaced, or the feeds
//! reordered), or whose live instance became a ghost (`Leaving`). The new
//! plan's first run delivers them at frame 0.

use super::{Ctx, Ev, Head, ResetItem, Scratch, feeds_of, inc_of, op_of};
use crate::control::DeliveryStats;
use crate::event::{EventIn, InSpan, Incoming, OutCursor, ResetCause};
use crate::node::Node;
use crate::params::{Pipeline, Window};
use crate::plan::{EventFeed, EventInKind, NONE, Op, Plan};
use crate::shared::EventSlot;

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
/// Mutant: events on their way to a suspended member are kept, and delivered
/// late at resume, instead of dropped.
const MUTANT_SUSPENDED_EVENTS_DELIVERED: bool = cfg!(leyline_mutant = "suspended_events_delivered");
/// Mutant: events dropped for a suspended member are not counted.
const MUTANT_SUSPENDED_DROP_UNCOUNTED: bool = cfg!(leyline_mutant = "suspended_drop_uncounted");
/// Mutant: `edit_events` returns for a plan without event inputs before it
/// clears the rings of the connections that plan drops.
const MUTANT_RETURN_BEFORE_CLEAR: bool = cfg!(leyline_mutant = "edit_events_return_before_clear");

#[cfg(test)]
thread_local! {
    /// On this thread, `edit_events` walks a plan without event inputs as
    /// any other, so a test can compare the early return with the full walk.
    pub(super) static FULL_WALK: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether `edit_events` may skip the walk of a plan without event inputs.
#[cfg(test)]
fn may_skip_walk() -> bool {
    !FULL_WALK.with(core::cell::Cell::get)
}

/// Whether `edit_events` may skip the walk of a plan without event inputs.
#[cfg(not(test))]
fn may_skip_walk() -> bool {
    true
}

/// Whether `group` (an index into the running plan's groups, or `NONE`) is
/// suspended in this run.
#[inline]
fn suspended(sc: &Scratch, group: u32) -> bool {
    group != NONE && sc.gsusp.get(group as usize).copied().unwrap_or(false)
}

/// Opens every event output of `op` for one run that ends at engine frame
/// `end`: its cursor, with the room left in the rings it feeds, into
/// `sc.cursors`. Its pushes start at 0.
///
/// A ring into a member of a group suspended in this run first drops the
/// entries due before `end`, counted in `events_dropped_suspended`.
///
/// # Safety
///
/// R1 for every event-edge slot the op's outputs feed.
pub(super) unsafe fn open_outputs<N: Node>(
    cx: &Ctx<'_, N>,
    ev: &Ev<'_, N::Event>,
    op: &Op,
    end: u64,
    sc: &mut Scratch,
    d: &mut DeliveryStats,
) {
    sc.cursors.clear();
    for g in op.event_outs.range() {
        let port = ev.outs[g];
        let mut ring_room = u32::MAX;
        for &e in &ev.out_edges[port.edges.range()] {
            let edge = ev.edges[e as usize];
            if !edge.ring {
                continue;
            }
            let drop_due = suspended(sc, edge.dest_group) && !MUTANT_SUSPENDED_EVENTS_DELIVERED;
            let open = |s: &mut EventSlot<N::Event>| -> (usize, usize) {
                let Some(r) = s.ring.as_mut() else {
                    return (0, 0);
                };
                let dropped = if drop_due { r.drop_before(end) } else { 0 };
                (r.room(), dropped)
            };
            // SAFETY: R1: the running plan refers to every event-edge slot
            // of its connections (caller). The closure touches only this
            // slot.
            let (room, dropped) = unsafe { cx.core.event_slots.with_slot(edge.slot, open) };
            if !MUTANT_SUSPENDED_DROP_UNCOUNTED {
                d.events_dropped_suspended += dropped as u64;
            }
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
pub(super) unsafe fn open_inputs<N: Node>(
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
        let resumed = sc.susp_reset.get(g).copied().unwrap_or(false);
        if resumed {
            sc.susp_reset[g] = false;
            sc.resets.push(ResetItem {
                frame: 0,
                cause: ResetCause::Suspended,
                late: false,
            });
        } else if sc.edit_live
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
/// copies them into every ring the port feeds. Pushes on an undelayed
/// connection into a member of a suspended group are counted as dropped.
///
/// # Safety
///
/// - R1 for every event-edge slot the op's outputs feed.
/// - No mutable reference into the event arena is alive.
pub(super) unsafe fn close_outputs<N: Node>(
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
                if suspended(sc, edge.dest_group) && !MUTANT_SUSPENDED_DROP_UNCOUNTED {
                    d.events_dropped_suspended += u64::from(cur.pushed);
                }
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
/// A plan without event inputs has no edit reset to record: once the rings
/// are cleared, its ops are not walked.
///
/// # Safety
///
/// R1 for the event-edge slots of `old` and of `new`: the runner holds both.
pub(super) unsafe fn edit_events<N: Node>(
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
    if MUTANT_RETURN_BEFORE_CLEAR && new.event_ins.is_empty() {
        return;
    }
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
    // No op of a plan without event inputs has any, so the walk below would
    // record nothing.
    if new.event_ins.is_empty() && may_skip_walk() {
        return;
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

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn only_a_suspended_group_index_is_suspended() {
        let mut c = Config::new(48_000, 16);
        c.max_groups = 4;
        let mut sc = Scratch::new(&c);
        sc.gsusp[2] = true;
        assert!(suspended(&sc, 2));
        assert!(!suspended(&sc, 1));
        assert!(!suspended(&sc, NONE), "no group");
        assert!(!suspended(&sc, 99), "out of range");
    }
}
