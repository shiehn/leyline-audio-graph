//! The compiled plan: immutable data the audio thread follows, plus the
//! buffer arenas it renders into.
//!
//! **Ownership.** A plan is owned by exactly one side at a time. Control
//! builds it and hands it over through the mailbox. Audio owns it while it
//! is scheduled or running, then returns it through the return ring. Control
//! frees it.
//!
//! **Node values** live in `Arc<[N]>` tables shared with control.
//! - Control keeps its own clone of the latest table, to call
//!   `compatible_with` without touching a plan that audio owns.
//! - Audio only reads through the `Arc`. It never clones or drops one.
//!
//! **What a plan does not hold.** Node states, edge fade states, event-edge
//! slots and delay rings live in shared slot tables (`shared.rs`). A plan
//! holds only their indices, so replacing a plan never moves or drops state.
//!
//! **Requests.** Changes to slots that older plans also use are carried as
//! requests with a generation number: `EdgeStart` for edges, `LineGrow` for
//! lines and `EventRingReq` for event rings.
//! - Audio applies a request only if its generation is newer than the one the
//!   slot last applied.
//! - Control can therefore repeat a request in later plans, until it knows
//!   the request took effect.
//! - Fresh slots are not requests: control initialises them before publish,
//!   because no plan in flight refers to them.
//! - A request that brings memory (a grown line, an attached event ring)
//!   carries it. If it never applies, the memory is freed with the plan.
//!
//! **Events.** Each event output has a region of `max_events_per_output`
//! items in the plan's event arena, and each event input a region of its own
//! (see `EventInPort`). No two regions overlap. Each event input lists its
//! feeds in merge order: the feed's position is `EventIn::feed`.

use core::mem::MaybeUninit;
use core::ops::Range;
use std::sync::Arc;

use crate::event::EventIn;
use crate::ids::{PlanId, PortRef};
use crate::node::Node;
use crate::shared::EventRing;

/// "No index" in the `u32` index fields.
pub(crate) const NONE: u32 = u32::MAX;

/// When a published plan takes over.
///
/// **`Asap`** takes over at the start of the next block the audio thread
/// renders.
///
/// **`AtFrame(f)`** takes over exactly at engine frame `f`.
/// - If `f` falls inside a block, the block is split there: the old plan
///   renders the frames before `f` and the new plan the frames from `f`, on
///   the same node states.
/// - If `f` has already passed when the audio thread sees the plan, it takes
///   over at the next block start. The lateness is counted in
///   [`Status`](crate::Status).
///
/// One plan at most waits at a time. Publishing again replaces a plan that
/// has not taken over yet.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
pub enum When {
    /// At the next block start.
    #[default]
    Asap,
    /// At this engine frame.
    AtFrame(u64),
}

/// Facts about a published plan, returned by
/// [`Control::publish`](crate::Control::publish).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanInfo {
    /// The plan's identity.
    pub id: PlanId,
    /// When it was asked to take over.
    pub when: When,
    /// The graph's total latency in frames, from application input to
    /// application output.
    ///
    /// It equals [`Config::fixed_latency`](crate::Config::fixed_latency) when
    /// that is set.
    pub latency: u32,
    /// The number of levels. Nodes within one level do not depend on each
    /// other.
    pub levels: u32,
    /// Nodes from the description.
    pub nodes: u32,
    /// Mono audio buffers in the arena, counting the silent buffer.
    pub buffers: u32,
    /// Mono audio delay lines the plan uses.
    pub delay_lines: u32,
    /// Bytes of audio delay-line memory in use when this plan was published,
    /// counting rings still being grown.
    pub delay_bytes: u64,
    /// Nodes that kept their state from the previous plan.
    pub kept_states: u32,
    /// Nodes that got a fresh state.
    pub fresh_states: u32,
    /// Ghosts: nodes kept only to fade out.
    pub fading_nodes: u32,
    /// Audio connections kept only to fade out.
    pub fading_connections: u32,
    /// Ghost audio connections cut because keeping them would have made a
    /// cycle.
    pub cut_connections: u32,
    /// The ghost connections that were cut, as (output port, input port).
    pub cut_edges: Vec<(PortRef, PortRef)>,
    /// Audio and event inputs whose delay was clamped under
    /// [`DelayOverflow::Clamp`](crate::DelayOverflow::Clamp), and so are
    /// misaligned.
    pub clamped_delays: u32,
    /// Audio delay lines that must grow, copying history on the audio thread.
    pub grown_lines: u32,
    /// The most blocks any of those copies can take, counting the first block
    /// at or after the adoption point as block 1.
    ///
    /// It is never more than
    /// [`Config::worst_case_growth_blocks`](crate::Config::worst_case_growth_blocks),
    /// and it is 0 when nothing grows.
    pub growth_blocks: u32,
    /// Event connections, not counting control feeds.
    pub event_connections: u32,
    /// Event connections that deliver through a ring (delayed, or draining
    /// after their delay went to 0).
    pub ring_event_connections: u32,
    /// Event inputs fed by control.
    pub send_feeds: u32,
    /// The largest lead of any node. Timeline sends should be at least this
    /// far ahead.
    pub max_lead: u64,
    /// Bytes of this plan's event buffers.
    pub event_bytes: u64,
    /// Bytes of event delay rings in use when this plan was published,
    /// counting rings still on their way back.
    pub event_delay_bytes: u64,
}

/// A range into one of the plan's flat arrays.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) start: u32,
    pub(crate) len: u32,
}

impl Span {
    /// An empty range.
    pub(crate) const EMPTY: Span = Span { start: 0, len: 0 };

    /// The range `start .. start + len`. The caps keep both in `u32`.
    pub(crate) fn new(start: usize, len: usize) -> Span {
        debug_assert!(start <= u32::MAX as usize && len <= u32::MAX as usize);
        Span {
            start: start as u32,
            len: len as u32,
        }
    }

    /// As a `usize` range.
    #[inline]
    pub(crate) fn range(self) -> Range<usize> {
        let s = self.start as usize;
        s..s + self.len as usize
    }

    /// Whether the range is empty.
    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// How an input port gets its signal.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum InKind {
    /// Nothing is connected. Every channel reads the silent buffer.
    Silent,
    /// One settled connection with no delay and no fade. The node reads the
    /// source's buffers directly.
    Direct,
    /// Everything else. The connections are mixed into scratch buffers
    /// before the node runs.
    Mix,
}

/// One input port of one op.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct InPort {
    pub(crate) channels: u16,
    pub(crate) kind: InKind,
    /// The start in `Plan::bufs` of `channels` buffer indices the node reads:
    /// the silent buffer, the source's buffers, or the scratch buffers.
    pub(crate) bufs: u32,
    /// For `Mix`, the connections to sum, in `Plan::edges`, in description
    /// order.
    pub(crate) edges: Span,
}

/// One output port of one op.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutPort {
    pub(crate) channels: u16,
    /// The start in `Plan::bufs` of `channels` buffer indices the node writes.
    pub(crate) bufs: u32,
    /// The start in `Plan::line_refs` of `channels` delay-line slots, written
    /// right after the node runs. `NONE` if the port feeds no line.
    pub(crate) lines: u32,
}

/// One connection being mixed: into an input port's scratch buffers, or into
/// the application's outputs.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Edge {
    pub(crate) channels: u16,
    /// The start in `Plan::bufs` of the source's buffers in this run, for
    /// reading at tap 0. `NONE` if the edge reads only from lines.
    pub(crate) src_bufs: u32,
    /// The start in `Plan::line_refs` of the source's delay lines. `NONE` if
    /// the source has no line.
    pub(crate) src_lines: u32,
    /// The steady delay this plan wants, in frames. The tap actually read is
    /// in the edge slot, which may still lag behind while a retap waits.
    pub(crate) tap: u32,
    /// The edge slot holding the fade state and the taps.
    pub(crate) slot: u32,
    /// For an application output edge, the first application channel.
    /// Unused for input edges.
    pub(crate) dest: u32,
}

/// What a ghost waits for before it is released.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Watch {
    /// An edge slot that must reach `Gone`.
    Edge(u32),
    /// Another ghost's state slot that must be released first.
    Ghost(u32),
}

/// One node to run.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Op {
    /// The index into `Plan::tables` of the table holding the node value.
    pub(crate) table: u32,
    /// The index of the node within that table.
    pub(crate) node: u32,
    /// The state slot.
    pub(crate) slot: u32,
    /// The longest-path level.
    pub(crate) level: u32,
    /// Its input ports, in `Plan::in_ports`.
    pub(crate) inputs: Span,
    /// Its output ports, in `Plan::out_ports`.
    pub(crate) outputs: Span,
    /// Edges from its outputs to the application's outputs, in `Plan::edges`.
    pub(crate) app_out: Span,
    /// For a ghost, what it waits for, in `Plan::watches`. Empty otherwise.
    pub(crate) watch: Span,
    /// Whether this op is a ghost.
    pub(crate) ghost: bool,
    /// Its event inputs.
    pub(crate) event_inputs: u16,
    /// Its event outputs.
    pub(crate) event_outputs: u16,
    /// Its parameter count in this plan, read on the control thread at
    /// compile time. A timed change of a higher index is dropped at
    /// adoption.
    pub(crate) params: u16,
    /// Its lead in this plan: heard frame `h` reaches it at processing frame
    /// `h - lead`. A ghost keeps its last live lead.
    pub(crate) lead: u64,
    /// Its event inputs, in `Plan::event_ins`.
    pub(crate) event_ins: Span,
    /// Its event outputs, in `Plan::event_outs`.
    pub(crate) event_outs: Span,
}

/// How an event input gets its items in a run.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum EventInKind {
    /// Nothing feeds it. Its region holds only resets.
    Unfed,
    /// One undelayed node feed, with no ring and no ring request. The node
    /// reads the source's output region directly, unless resets fall in the
    /// run, when the items are merged into the region.
    Direct,
    /// Everything else: the feeds are merged into the region.
    Mixed,
}

/// One event input of one op.
///
/// **Its region**, in order: `max_events_per_output` items for each
/// undelayed node feed, in feed order; `max_events_per_input` items for the
/// waiting sources if it has any; then `1 + seek_queue_len` items for resets.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by event delivery")]
pub(crate) struct EventInPort {
    pub(crate) kind: EventInKind,
    /// Its region in `Plan::event_arena`.
    pub(crate) region: Span,
    /// Its feeds, in `Plan::event_feeds`, in merge order.
    pub(crate) feeds: Span,
}

/// One feed of an event input.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by event delivery and edit resets")]
pub(crate) struct EventFeed {
    /// The event connection, in `Plan::event_edges`, or `NONE` for control's
    /// feed.
    pub(crate) edge: u32,
    /// Its event-edge slot, or `NONE` for control's feed. Two plans' feed
    /// lists are equal exactly when these lists are.
    pub(crate) slot: u32,
}

/// One event output of one op.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by event delivery")]
pub(crate) struct EventOutPort {
    /// Its region in `Plan::event_arena`.
    pub(crate) region: Span,
    /// The event connections it feeds, in `Plan::event_out_edges`.
    pub(crate) edges: Span,
}

/// One event connection.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by event delivery")]
pub(crate) struct EventEdge {
    /// The event-edge slot: tap, last delivery frame and ring.
    pub(crate) slot: u32,
    /// The compensating delay this plan wants, from the adoption frame on.
    pub(crate) tap: u32,
    /// It delivers through the slot's ring: delayed, draining or detaching.
    pub(crate) ring: bool,
    /// The source output, in `Plan::event_outs`.
    pub(crate) from: u32,
    /// The destination input, in `Plan::event_ins`.
    pub(crate) to: u32,
    /// Its position among the destination's feeds.
    pub(crate) feed: u32,
}

/// What an event ring request does.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum RingKind {
    /// Gives the slot a ring of `entries` entries, allocated by control.
    Attach,
    /// Takes the slot's ring out if it is empty, and hands it back.
    Detach,
}

/// A ring request to an event-edge slot that older plans also use.
#[derive(Debug)]
pub(crate) struct EventRingReq<E> {
    pub(crate) slot: u32,
    /// Applied only if newer than the slot's last applied generation.
    pub(crate) generation: u32,
    pub(crate) kind: RingKind,
    /// For `Attach`, the ring's entries: a power of two.
    pub(crate) entries: u32,
    /// For `Attach`, the ring, allocated on the control thread.
    ///
    /// Audio moves it into the slot when the request applies. If the request
    /// never applies, the ring stays here and is freed with the plan.
    pub(crate) ring: Option<EventRing<E>>,
}

/// Where an instance runs in a plan, for finding it by binary search.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpIndex {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
    /// Its op, in `Plan::ops`.
    pub(crate) op: u32,
}

/// One application input channel, copied into a buffer at the start of each
/// run.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppFeed {
    /// The application channel.
    pub(crate) channel: u16,
    /// The buffer it is copied into.
    pub(crate) buf: u32,
    /// The delay-line slot it also feeds, or `NONE`.
    pub(crate) line: u32,
}

/// The kind of change requested of an existing edge slot.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum StartKind {
    /// Fade in. A connection that was fading out comes back.
    In,
    /// Fade out. The connection is gone from the description, or its ghost is
    /// leaving.
    Out,
    /// Crossfade to the tap in `EdgeStart::tap`.
    Retap,
}

/// A request to an edge slot that older plans also use.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct EdgeStart {
    pub(crate) slot: u32,
    /// Applied only if newer than the slot's last applied generation.
    pub(crate) generation: u32,
    pub(crate) kind: StartKind,
    /// For `Retap`, the new tap.
    pub(crate) tap: u32,
    /// For `Retap`, a line slot that must finish growing first, or `NONE`.
    pub(crate) wait_line: u32,
}

/// A request to grow a delay line that older plans also use.
#[derive(Debug)]
pub(crate) struct LineGrow {
    pub(crate) line: u32,
    /// Applied only if newer than the line's last applied generation.
    pub(crate) generation: u32,
    /// The larger ring, allocated on the control thread, with a power-of-two
    /// length.
    ///
    /// Audio moves it into the line slot when the request applies. The ring
    /// it replaces goes back to control through the return ring. If the
    /// request never applies, the ring stays here and is freed with the plan.
    pub(crate) ring: Option<Box<[f32]>>,
    /// Frames of history to copy from the old ring, in steps of at most
    /// `max_block` per block.
    pub(crate) copy: u32,
}

/// A state slot a plan refers to, with the incarnation it expects.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SlotRef {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
}

/// Every slot a plan refers to. Control holds one count per plan in flight on
/// each, and frees a slot only when the count reaches 0.
#[derive(Debug, Default)]
pub(crate) struct Refs {
    /// State slots, sorted by slot. The audio thread searches it to decide
    /// whether a parameter change must wait for this plan.
    pub(crate) slots: Box<[SlotRef]>,
    /// Edge slots.
    pub(crate) edges: Box<[u32]>,
    /// Delay-line slots.
    pub(crate) lines: Box<[u32]>,
}

impl Refs {
    /// Whether this plan contains instance `slot` at incarnation `inc`.
    #[inline]
    pub(crate) fn contains(&self, slot: u32, inc: u32) -> bool {
        self.slots.binary_search(&SlotRef { slot, inc }).is_ok()
    }
}

/// A compiled plan.
pub(crate) struct Plan<N: Node> {
    pub(crate) id: PlanId,
    pub(crate) when: When,
    /// Node value tables. Table 0 is this description's nodes. The others are
    /// older tables that ghosts come from.
    pub(crate) tables: Box<[Arc<[N]>]>,
    /// The ops in run order: by level, then by description order.
    pub(crate) ops: Box<[Op]>,
    /// The first op of each level. They run in order.
    pub(crate) levels: Box<[u32]>,
    pub(crate) in_ports: Box<[InPort]>,
    pub(crate) out_ports: Box<[OutPort]>,
    pub(crate) edges: Box<[Edge]>,
    pub(crate) watches: Box<[Watch]>,
    /// Buffer index lists, referred to by ports and edges.
    pub(crate) bufs: Box<[u32]>,
    /// Delay-line slot lists, referred to by ports, edges and feeds.
    pub(crate) line_refs: Box<[u32]>,
    pub(crate) feeds: Box<[AppFeed]>,
    pub(crate) starts: Box<[EdgeStart]>,
    pub(crate) grows: Box<[LineGrow]>,
    pub(crate) refs: Refs,
    /// Event inputs of every op, in run order.
    pub(crate) event_ins: Box<[EventInPort]>,
    /// Event outputs of every op, in run order.
    pub(crate) event_outs: Box<[EventOutPort]>,
    /// Event connections, in description order.
    pub(crate) event_edges: Box<[EventEdge]>,
    /// Feed lists, referred to by event inputs.
    pub(crate) event_feeds: Box<[EventFeed]>,
    /// Event connection lists, referred to by event outputs.
    pub(crate) event_out_edges: Box<[u32]>,
    /// Ring requests to continuing event-edge slots, with the rings that
    /// attach requests bring.
    pub(crate) event_rings: Box<[EventRingReq<N::Event>]>,
    /// The event-edge slots this plan refers to, one per event connection.
    /// Control holds one count per plan in flight on each.
    pub(crate) event_refs: Box<[u32]>,
    /// The ops by `(slot, incarnation)`.
    pub(crate) op_index: Box<[OpIndex]>,
    /// The event regions. Only initialised prefixes are ever read.
    pub(crate) event_arena: Box<[MaybeUninit<EventIn<N::Event>>]>,
    /// The buffer that is always zero and never written.
    pub(crate) silent_buf: u32,
    pub(crate) buffer_count: u32,
    /// Frames per buffer: `max_block`.
    pub(crate) stride: usize,
    /// `buffer_count * stride` samples. Zero-filled at build time. Only the
    /// owner of the plan touches it.
    pub(crate) arena: Box<[f32]>,
    pub(crate) info: PlanInfo,
}

impl<N: Node> Plan<N> {
    /// The node value of `op`.
    #[inline]
    #[cfg(test)]
    pub(crate) fn node(&self, op: &Op) -> &N {
        &self.tables[op.table as usize][op.node as usize]
    }

    /// The buffer list starting at `start`, `channels` long.
    #[inline]
    fn buf_list(&self, start: u32, channels: u16) -> Option<&[u32]> {
        let s = start as usize;
        self.bufs.get(s..s.checked_add(usize::from(channels))?)
    }

    /// Whether a line list starting at `start` is `NONE` or fits.
    fn line_list_ok(&self, start: u32, channels: u16) -> bool {
        start == NONE || start as usize + usize::from(channels) <= self.line_refs.len()
    }

    fn edge_source_ok(&self, e: &Edge) -> Result<(), &'static str> {
        if e.src_bufs == NONE && e.src_lines == NONE {
            return Err("edge without a source");
        }
        if e.src_bufs != NONE && self.buf_list(e.src_bufs, e.channels).is_none() {
            return Err("edge source buffers out of range");
        }
        if !self.line_list_ok(e.src_lines, e.channels) {
            return Err("edge source lines out of range");
        }
        Ok(())
    }

    /// Checks every invariant that the `unsafe` buffer views rely on, plus
    /// the index ranges.
    ///
    /// Compile runs it on every plan before publishing, so a bug in the plan
    /// builder becomes a panic on the control thread, never undefined
    /// behaviour on the audio thread.
    ///
    /// **For each op**
    /// - The buffers it may write (outputs, and scratch for mixed inputs) are
    ///   pairwise distinct.
    /// - None of them is the silent buffer.
    /// - None of them is read by the same op, through a direct input or the
    ///   source of a mixed edge.
    ///
    /// Application-output edges read the op's own outputs after the op has
    /// run, so they are excluded from that check.
    ///
    /// **Events:** see `validate_events`.
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let count = self.buffer_count as usize;
        if self.stride == 0 {
            return Err("zero stride");
        }
        let expected = count
            .checked_mul(self.stride)
            .ok_or("arena size overflows")?;
        if self.arena.len() != expected {
            return Err("arena length");
        }
        if self.silent_buf as usize >= count {
            return Err("silent buffer out of range");
        }
        if self.bufs.iter().any(|&b| b as usize >= count) {
            return Err("buffer index out of range");
        }
        if self.levels.windows(2).any(|w| w[0] > w[1])
            || self.levels.iter().any(|&l| l as usize > self.ops.len())
        {
            return Err("level boundaries");
        }
        let mut written: Vec<u32> = Vec::new();
        let mut read: Vec<u32> = Vec::new();
        for op in self.ops.iter() {
            written.clear();
            read.clear();
            let table = self.tables.get(op.table as usize).ok_or("node table")?;
            if op.node as usize >= table.len() {
                return Err("node index");
            }
            let outs = self
                .out_ports
                .get(op.outputs.range())
                .ok_or("output ports")?;
            for p in outs {
                written
                    .extend_from_slice(self.buf_list(p.bufs, p.channels).ok_or("output buffers")?);
                if !self.line_list_ok(p.lines, p.channels) {
                    return Err("output lines out of range");
                }
            }
            let ins = self.in_ports.get(op.inputs.range()).ok_or("input ports")?;
            for p in ins {
                let b = self.buf_list(p.bufs, p.channels).ok_or("input buffers")?;
                match p.kind {
                    InKind::Silent => {
                        if b.iter().any(|&x| x != self.silent_buf) {
                            return Err("silent input not on the silent buffer");
                        }
                        read.extend_from_slice(b);
                    }
                    InKind::Direct => {
                        if !p.edges.is_empty() {
                            return Err("direct input with edges");
                        }
                        read.extend_from_slice(b);
                    }
                    InKind::Mix => {
                        written.extend_from_slice(b);
                        let edges = self.edges.get(p.edges.range()).ok_or("input edges")?;
                        for e in edges {
                            if e.channels != p.channels {
                                return Err("edge channel count");
                            }
                            self.edge_source_ok(e)?;
                            if e.src_bufs != NONE {
                                read.extend_from_slice(
                                    self.buf_list(e.src_bufs, e.channels)
                                        .ok_or("edge buffers")?,
                                );
                            }
                        }
                    }
                }
            }
            for e in self.edges.get(op.app_out.range()).ok_or("output edges")? {
                self.edge_source_ok(e)?;
            }
            if self.watches.get(op.watch.range()).is_none() {
                return Err("watches");
            }
            written.sort_unstable();
            if written.windows(2).any(|w| w[0] == w[1]) {
                return Err("a buffer is written twice by one op");
            }
            if written.binary_search(&self.silent_buf).is_ok() {
                return Err("the silent buffer is written");
            }
            if read.iter().any(|r| written.binary_search(r).is_ok()) {
                return Err("a buffer is read and written by one op");
            }
        }
        written.clear();
        for f in self.feeds.iter() {
            if f.buf as usize >= count {
                return Err("feed buffer out of range");
            }
            if f.line != NONE && f.line as usize >= self.line_refs.len() {
                return Err("feed line out of range");
            }
            written.push(f.buf);
        }
        written.sort_unstable();
        if written.windows(2).any(|w| w[0] == w[1]) {
            return Err("two feeds share a buffer");
        }
        if written.binary_search(&self.silent_buf).is_ok() {
            return Err("a feed writes the silent buffer");
        }
        if self.refs.slots.windows(2).any(|w| w[0] >= w[1]) {
            return Err("slot references not sorted");
        }
        self.validate_events()
    }

    /// Checks the event ports, connections and regions:
    /// - every index is in range, and each event connection sits at its
    ///   feed position in its destination's list;
    /// - every region lies in the event arena, and no two regions overlap,
    ///   so the regions an op writes are disjoint and none is read by the
    ///   same op;
    /// - a direct input reads the output of another op;
    /// - every slot named is one the plan refers to, once;
    /// - every attach request carries its ring, and no detach request does;
    /// - the op index is sorted and points at the right ops.
    fn validate_events(&self) -> Result<(), &'static str> {
        let mut refs: Vec<u32> = self.event_refs.to_vec();
        refs.sort_unstable();
        if refs.windows(2).any(|w| w[0] == w[1]) {
            return Err("an event slot is referred to twice");
        }
        let mut regions: Vec<(usize, usize)> = Vec::new();
        for (i, p) in self.event_outs.iter().enumerate() {
            let r = p.region.range();
            regions.push((r.start, r.end));
            let edges = self
                .event_out_edges
                .get(p.edges.range())
                .ok_or("event output edges")?;
            for &e in edges {
                let edge = self.event_edges.get(e as usize).ok_or("event edge index")?;
                if edge.from as usize != i {
                    return Err("an event edge listed on the wrong output");
                }
            }
        }
        for p in self.event_ins.iter() {
            let r = p.region.range();
            regions.push((r.start, r.end));
            let feeds = self.event_feeds.get(p.feeds.range()).ok_or("event feeds")?;
            for f in feeds {
                if f.edge != NONE && f.edge as usize >= self.event_edges.len() {
                    return Err("event feed edge out of range");
                }
            }
            match p.kind {
                EventInKind::Unfed => {
                    if !feeds.is_empty() {
                        return Err("an unfed event input with feeds");
                    }
                }
                EventInKind::Direct => {
                    let [only] = feeds else {
                        return Err("a direct event input without exactly one feed");
                    };
                    let e = self
                        .event_edges
                        .get(only.edge as usize)
                        .ok_or("a direct event input fed by control")?;
                    if e.ring {
                        return Err("a direct event input through a ring");
                    }
                }
                EventInKind::Mixed => {
                    if feeds.is_empty() {
                        return Err("a mixed event input without feeds");
                    }
                }
            }
        }
        regions.retain(|r| r.0 < r.1);
        regions.sort_unstable();
        if regions.last().is_some_and(|r| r.1 > self.event_arena.len()) {
            return Err("an event region lies outside the arena");
        }
        if regions.windows(2).any(|w| w[0].1 > w[1].0) {
            return Err("event regions overlap");
        }
        for (j, e) in self.event_edges.iter().enumerate() {
            if e.from as usize >= self.event_outs.len() {
                return Err("event edge source out of range");
            }
            let port = self
                .event_ins
                .get(e.to as usize)
                .ok_or("event edge destination out of range")?;
            let feeds = self
                .event_feeds
                .get(port.feeds.range())
                .ok_or("event feeds")?;
            match feeds.get(e.feed as usize) {
                Some(f) if f.edge == j as u32 && f.slot == e.slot => {}
                _ => return Err("event edge feed position"),
            }
            if refs.binary_search(&e.slot).is_err() {
                return Err("an event edge slot is not referred to");
            }
            if e.tap > 0 && !e.ring {
                return Err("a delayed event edge without a ring");
            }
        }
        for r in self.event_rings.iter() {
            if refs.binary_search(&r.slot).is_err() {
                return Err("a ring request to a slot not referred to");
            }
            let ring = r.ring.as_ref().map(|g| g.capacity());
            match r.kind {
                RingKind::Attach => {
                    if !r.entries.is_power_of_two() {
                        return Err("an attached ring is not a power of two");
                    }
                    if ring != Some(r.entries as usize) {
                        return Err("an attach request without its ring");
                    }
                }
                RingKind::Detach => {
                    if ring.is_some() {
                        return Err("a detach request with a ring");
                    }
                }
            }
        }
        for op in self.ops.iter() {
            if op.event_ins.len != u32::from(op.event_inputs)
                || op.event_outs.len != u32::from(op.event_outputs)
            {
                return Err("event port counts");
            }
            let outs = op.event_outs.range();
            if outs.end > self.event_outs.len() {
                return Err("event outputs");
            }
            let ins = self
                .event_ins
                .get(op.event_ins.range())
                .ok_or("event inputs")?;
            for p in ins.iter().filter(|p| p.kind == EventInKind::Direct) {
                let f = self.event_feeds[p.feeds.start as usize];
                let e = self.event_edges[f.edge as usize];
                if outs.contains(&(e.from as usize)) {
                    return Err("an event region is read and written by one op");
                }
            }
        }
        if self.op_index.len() != self.ops.len() {
            return Err("op index length");
        }
        let unsorted = self
            .op_index
            .windows(2)
            .any(|w| (w[0].slot, w[0].inc) >= (w[1].slot, w[1].inc));
        if unsorted {
            return Err("op index not sorted");
        }
        for o in self.op_index.iter() {
            if self.ops.get(o.op as usize).map(|op| op.slot) != Some(o.slot) {
                return Err("op index entry");
            }
        }
        Ok(())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::config::Env;
    use crate::node::Ports;
    use crate::process::Process;

    struct Pass;

    impl Node for Pass {
        type State = ();
        type Event = ();
        fn ports(&self) -> Ports<'_> {
            Ports::new(&[1], &[1])
        }
        fn compatible_with(&self, _older: &Self) -> bool {
            true
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), cx: &mut Process<'_>) {
            cx.outputs().port(0).fill(0.0);
        }
    }

    fn info() -> PlanInfo {
        PlanInfo {
            id: PlanId::new(1),
            when: When::Asap,
            latency: 0,
            levels: 1,
            nodes: 1,
            buffers: 3,
            delay_lines: 0,
            delay_bytes: 0,
            kept_states: 0,
            fresh_states: 1,
            fading_nodes: 0,
            fading_connections: 0,
            cut_connections: 0,
            cut_edges: Vec::new(),
            clamped_delays: 0,
            grown_lines: 0,
            growth_blocks: 0,
            event_connections: 0,
            ring_event_connections: 0,
            send_feeds: 0,
            max_lead: 0,
            event_bytes: 0,
            event_delay_bytes: 0,
        }
    }

    /// One op reading buffer `input` and writing buffer `output`; buffer 0 is
    /// silent.
    fn plan(input: u32, output: u32) -> Plan<Pass> {
        let tables: Box<[Arc<[Pass]>]> = vec![Arc::from(vec![Pass])].into_boxed_slice();
        Plan {
            id: PlanId::new(1),
            when: When::Asap,
            tables,
            ops: vec![Op {
                table: 0,
                node: 0,
                slot: 0,
                level: 0,
                inputs: Span::new(0, 1),
                outputs: Span::new(0, 1),
                app_out: Span::EMPTY,
                watch: Span::EMPTY,
                ghost: false,
                event_inputs: 0,
                event_outputs: 0,
                params: 0,
                lead: 0,
                event_ins: Span::EMPTY,
                event_outs: Span::EMPTY,
            }]
            .into(),
            levels: vec![0].into(),
            in_ports: vec![InPort {
                channels: 1,
                kind: InKind::Direct,
                bufs: 0,
                edges: Span::EMPTY,
            }]
            .into(),
            out_ports: vec![OutPort {
                channels: 1,
                bufs: 1,
                lines: NONE,
            }]
            .into(),
            edges: Box::new([]),
            watches: Box::new([]),
            bufs: vec![input, output].into(),
            line_refs: Box::new([]),
            feeds: vec![AppFeed {
                channel: 0,
                buf: 1,
                line: NONE,
            }]
            .into(),
            starts: Box::new([]),
            grows: Box::new([]),
            refs: Refs {
                slots: vec![SlotRef { slot: 0, inc: 1 }].into(),
                edges: Box::new([]),
                lines: Box::new([]),
            },
            event_ins: Box::new([]),
            event_outs: Box::new([]),
            event_edges: Box::new([]),
            event_feeds: Box::new([]),
            event_out_edges: Box::new([]),
            event_rings: Box::new([]),
            event_refs: Box::new([]),
            op_index: vec![OpIndex {
                slot: 0,
                inc: 1,
                op: 0,
            }]
            .into(),
            event_arena: Box::new([]),
            silent_buf: 0,
            buffer_count: 3,
            stride: 4,
            arena: vec![0.0; 12].into(),
            info: info(),
        }
    }

    #[test]
    fn a_good_plan_validates() {
        let p = plan(1, 2);
        assert_eq!(p.validate(), Ok(()));
        assert!(p.refs.contains(0, 1));
        assert!(!p.refs.contains(0, 2));
        let op = p.ops[0];
        let _node: &Pass = p.node(&op);
    }

    #[test]
    fn aliasing_is_refused() {
        assert_eq!(
            plan(2, 2).validate(),
            Err("a buffer is read and written by one op")
        );
        assert_eq!(plan(1, 0).validate(), Err("the silent buffer is written"));
        assert_eq!(plan(1, 3).validate(), Err("buffer index out of range"));
    }

    #[test]
    fn event_regions_must_lie_in_the_arena() {
        let mut p = plan(1, 2);
        p.ops[0].event_outputs = 1;
        p.ops[0].event_outs = Span::new(0, 1);
        p.event_outs = vec![EventOutPort {
            region: Span::new(0, 4),
            edges: Span::EMPTY,
        }]
        .into();
        assert_eq!(p.validate(), Err("an event region lies outside the arena"));
        p.event_arena = Box::new([MaybeUninit::uninit(); 4]);
        assert_eq!(p.validate(), Ok(()));
    }

    #[test]
    fn ring_requests_must_carry_their_rings() {
        let mut p = plan(1, 2);
        p.event_refs = vec![5].into();
        let attach = |ring: Option<usize>| EventRingReq {
            slot: 5,
            generation: 1,
            kind: RingKind::Attach,
            entries: 4,
            ring: ring.map(EventRing::new),
        };
        p.event_rings = vec![attach(None)].into();
        assert_eq!(p.validate(), Err("an attach request without its ring"));
        p.event_rings = vec![attach(Some(8))].into();
        assert_eq!(p.validate(), Err("an attach request without its ring"));
        p.event_rings = vec![attach(Some(4))].into();
        assert_eq!(p.validate(), Ok(()));
        let detach = EventRingReq {
            slot: 5,
            generation: 2,
            kind: RingKind::Detach,
            entries: 4,
            ring: Some(EventRing::new(4)),
        };
        p.event_rings = vec![detach].into();
        assert_eq!(p.validate(), Err("a detach request with a ring"));
    }

    #[test]
    fn spans() {
        let s = Span::new(3, 2);
        assert_eq!(s.range(), 3..5);
        assert!(!s.is_empty());
        assert!(Span::EMPTY.is_empty());
    }
}
