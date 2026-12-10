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
//! slots, group slots and delay rings live in shared slot tables
//! (`shared.rs`). A plan holds only their indices, so replacing a plan never
//! moves or drops state.
//!
//! **Requests.** Changes to slots that older plans also use are carried as
//! requests with a generation number: `EdgeStart` for edges, `LineGrow` for
//! lines and `EventRingReq` for event rings.
//! - Audio applies a request only if its generation is newer than the one the
//!   slot last applied.
//! - Control can therefore repeat a request in later plans, until it knows
//!   the request took effect.
//! - Fresh slots are not requests: control initialises them before publish,
//!   because no plan in flight refers to them. Their records are in [`Init`].
//! - A request that brings memory (a grown line, an attached event ring)
//!   carries it. If it never applies, the memory is freed with the plan.
//!
//! **Events.** Each event output has a region of `max_events_per_output`
//! items in the plan's event arena, and each event input a region of its own
//! (see `EventInPort`). No two regions overlap. Each event input lists its
//! feeds in merge order: the feed's position is `EventIn::feed`.
//!
//! **Groups** (version 0.3). Each group is one contiguous *segment* of ops
//! that the runner skips in one jump while the group is suspended. The
//! tables around it (`PlanGroup`, `GroupLists`) list what the runner must
//! write at the segment's end so that the outside hears silence, and what it
//! must catch up when the members resume.
//!
//! **Inheritance** (version 0.4). An inheriting replacement is an ordinary
//! op with a fresh state slot, listed in `Plan::inherits` with the older
//! instances it may start from. The plan holds those in `Refs::inherited`,
//! so control drops no state the runner may still read.
//!
//! **Parameter tables** (version 0.5). A plan travels as a [`Handed`]: the
//! compiled plan, its live nodes by identity, which values queued on the
//! audio thread are resolved with, and the parameter values it carries
//! (`Description::set_param`). Control fills both tables before it publishes
//! the plan, and the runner only reads them. At adoption it applies the
//! carried values before anything else due at that frame.

use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut, Range};
use std::sync::Arc;

use crate::desc::GroupId;
use crate::event::EventIn;
use crate::fade::Fade;
use crate::ids::{NodeId, ParamIndex, PlanId, PortRef};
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
/// - Under [`TapCrossing::AtAdoption`](crate::TapCrossing::AtAdoption), it
///   also waits for its delay lines to finish growing (counted late).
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
    /// application output, over aligned connections.
    ///
    /// It equals [`Config::fixed_latency`](crate::Config::fixed_latency) when
    /// that is set. Unaligned connections to application outputs are not
    /// counted.
    pub latency: u32,
    /// The number of levels: the longest path, counted in nodes. Nodes within
    /// one level do not depend on each other.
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
    /// Nodes that got a fresh state, counting inheriting replacements.
    pub fresh_states: u32,
    /// Inheriting replacements this plan decided: nodes whose fresh state
    /// starts from the older instance's state at adoption, without fades
    /// (see [`Node::adopts_from`](crate::Node::adopts_from)). They are also
    /// counted in `fresh_states`.
    pub inherited_states: u32,
    /// Ghosts: nodes kept only to fade out.
    pub fading_nodes: u32,
    /// Audio connections kept only to fade out.
    pub fading_connections: u32,
    /// Ghost audio connections cut because keeping them would have made a
    /// cycle, run against the description order, or entered a group from
    /// outside.
    pub cut_connections: u32,
    /// The ghost connections that were cut, as (output port, input port).
    pub cut_edges: Vec<(PortRef, PortRef)>,
    /// Aligned audio and event inputs whose delay was clamped under
    /// [`DelayOverflow::Clamp`](crate::DelayOverflow::Clamp), and so are
    /// misaligned.
    pub clamped_delays: u32,
    /// Audio delay lines that must grow, copying history on the audio thread.
    pub grown_lines: u32,
    /// The most blocks any of those copies can take, counting the first copy
    /// block as block 1.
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
    ///
    /// A node that reaches an output only through unaligned connections
    /// takes the largest lead among its paths. Events and parameters sent
    /// with [`Time::Heard`](crate::Time::Heard) to it are timed for its
    /// slowest path.
    pub max_lead: u64,
    /// Bytes of this plan's event buffers.
    pub event_bytes: u64,
    /// Bytes of event delay rings in use when this plan was published,
    /// counting rings still on their way back.
    pub event_delay_bytes: u64,
    /// Groups in the description.
    pub groups: u32,
    /// Audio and event connections that are unaligned, after
    /// [`Align::Inherit`](crate::Align::Inherit) is resolved.
    pub unaligned_connections: u32,
    /// Fresh delay lines this plan writes from the moment the audio thread
    /// takes it, under [`FreshLine::Prefill`](crate::FreshLine::Prefill).
    pub prefilled_lines: u32,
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
    /// For `Mix`, the connections to sum, in `Plan::edges`, in summation
    /// order: description order, then ghost connections in base order.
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
    /// reading at tap 0, and for the undelayed section of a fill. `NONE` if
    /// the edge reads only from lines.
    pub(crate) src_bufs: u32,
    /// The start in `Plan::line_refs` of the source's delay lines. `NONE` if
    /// the source has no line.
    pub(crate) src_lines: u32,
    /// The steady delay this plan wants, in frames. The tap actually read is
    /// in the edge slot, which may still lag behind while a retap waits. An
    /// unaligned edge wants 0.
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
    Edge {
        /// The edge slot.
        slot: u32,
        /// The state slot of the edge's destination node, or `NONE` for an
        /// application output. If that slot is asleep in a suspended group,
        /// an edge fading out counts as done, so a frozen fade never pins
        /// the ghost.
        dest_slot: u32,
    },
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
    /// The group whose member it is, as an index into `Plan::groups`, or
    /// `NONE`. Ghosts absorbed into a segment are not members: they have
    /// `NONE` and are listed in their group's `absorbed`.
    pub(crate) group: u32,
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
    /// An unaligned connection wants 0.
    pub(crate) tap: u32,
    /// It delivers through the slot's ring: delayed, draining or detaching.
    pub(crate) ring: bool,
    /// The source output, in `Plan::event_outs`.
    pub(crate) from: u32,
    /// The destination input, in `Plan::event_ins`.
    pub(crate) to: u32,
    /// Its position among the destination's feeds.
    pub(crate) feed: u32,
    /// The group of the destination node, as an index into `Plan::groups`,
    /// or `NONE`. Events into an asleep member are dropped and counted.
    pub(crate) dest_group: u32,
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

/// An inheriting replacement: an op whose fresh state starts from an older
/// instance's state at the adoption frame (`Node::adopt_from`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Inherit {
    /// The new instance's op, in `Plan::ops`.
    pub(crate) op: u32,
    /// The new instance's state slot.
    pub(crate) slot: u32,
    /// Its incarnation.
    pub(crate) inc: u32,
    /// The older instances it may start from, in `Plan::inherit_sources`,
    /// newest first, never empty.
    ///
    /// At adoption, if the new instance already runs as a live op of the
    /// plan the runner is playing, it has inherited and nothing is done.
    /// Otherwise the runner takes the first source that runs there as a
    /// live op. If none does, nothing is done and the state starts as made.
    pub(crate) sources: Span,
}

/// An older instance an inheriting replacement may start from. It runs in
/// no op of the plan.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct InheritSource {
    /// Its state slot.
    pub(crate) slot: u32,
    /// Its incarnation.
    pub(crate) inc: u32,
    /// The index into `Plan::tables` of the table holding its node value.
    pub(crate) table: u32,
    /// The index of its node within that table.
    pub(crate) node: u32,
}

/// A parameter value the plan carries for one of its live ops
/// (`Description::set_param`), applied to the op's instance at the adoption
/// frame, kept, inheriting or fresh.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct CarriedParam {
    /// The op's state slot. Never a ghost's.
    pub(crate) slot: u32,
    /// Its incarnation.
    pub(crate) inc: u32,
    /// Its lead in the plan.
    pub(crate) lead: u64,
    /// The parameter, below the op's `params`.
    pub(crate) index: ParamIndex,
    /// The value.
    pub(crate) value: f64,
}

/// Where a live node of a plan runs, by its identity.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeTarget {
    pub(crate) id: NodeId,
    /// Its state slot.
    pub(crate) slot: u32,
    /// Its incarnation.
    pub(crate) inc: u32,
    /// Its parameter count in the plan.
    pub(crate) params: u16,
    /// Its lead in the plan.
    pub(crate) lead: u64,
}

impl NodeTarget {
    /// A free place of a [`NodeTable`].
    const FREE: Self = NodeTarget {
        id: NodeId(0),
        slot: NONE,
        inc: 0,
        params: 0,
        lead: 0,
    };
}

/// A hash of `id` whose low bits depend on all of it.
#[inline]
pub(crate) fn hash_id(id: NodeId) -> u64 {
    let high = ((id.0 >> 64) as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    let h = ((id.0 as u64) ^ high).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 32)
}

/// The live nodes of a plan, found by identity in constant time.
///
/// An open-addressed table, at most half full, built by control. Ghosts are
/// not in it.
pub(crate) struct NodeTable {
    /// A power of two of places.
    places: Box<[NodeTarget]>,
}

impl NodeTable {
    /// A table of `nodes`, whose identities are distinct. This allocates, so
    /// only control calls it.
    pub(crate) fn new(nodes: &[NodeTarget]) -> Self {
        let len = (2 * nodes.len()).next_power_of_two();
        let mut places = vec![NodeTarget::FREE; len].into_boxed_slice();
        for n in nodes {
            let mut at = hash_id(n.id) as usize & (len - 1);
            while places[at].slot != NONE {
                at = (at + 1) & (len - 1);
            }
            places[at] = *n;
        }
        NodeTable { places }
    }

    /// The live node `id` names, if any.
    #[inline]
    pub(crate) fn find(&self, id: NodeId) -> Option<NodeTarget> {
        let mask = self.places.len() - 1;
        let mut at = hash_id(id) as usize & mask;
        loop {
            // At least half the places are free, so this ends.
            let n = self.places[at];
            if n.slot == NONE {
                return None;
            }
            if n.id == id {
                return Some(n);
            }
            at = (at + 1) & mask;
        }
    }

    /// Every node, in no particular order.
    fn iter(&self) -> impl Iterator<Item = &NodeTarget> {
        self.places.iter().filter(|n| n.slot != NONE)
    }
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

/// What an edge reads while its tap is `d > 0` and its line holds fewer than
/// `d` frames of history (§1.8 of the design). Chosen per edge and per plan
/// by the compiler from `Config::fresh_line`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub(crate) enum FreshRead {
    /// The line's zeroed ring, as in version 0.2. Used under
    /// `FreshLine::Silence` and `FreshLine::Prefill`, under
    /// `FreshLine::DirectUnlessFadingIn` for an edge that fades in at this
    /// plan, and for every edge whose tap is 0.
    #[default]
    Silence,
    /// The fill rule: before the fill frame, read the source's undelayed
    /// buffers (a fresh edge) or keep the old tap (a retap); from the fill
    /// frame, crossfade to the new tap over `fade_frames` with the retap
    /// curve. The fill frame is `F + (d + n).saturating_sub(written)` at a
    /// run of `n` frames starting at `F`. Used under
    /// `FreshLine::DirectUntilFilled`, and under
    /// `FreshLine::DirectUnlessFadingIn` for an edge with no level fade-in at
    /// this plan.
    Fill,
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
    /// The state slot of the edge's destination node, or `NONE` for an
    /// application output. If that slot is asleep at adoption, the edge is
    /// caught up to the adoption frame before the request applies.
    pub(crate) dest_slot: u32,
    /// For `In` and `Out` under `FadePlacement::AtSource`, the edge's steady
    /// tap: the level ramp reaches the steady read this many frames after
    /// the request applies. 0 otherwise. Every read at tap `k` sees the
    /// level ramp `k` frames late under `AtSource`.
    pub(crate) level_delay: u32,
    /// For `Retap`, what the edge reads while the line lacks history for the
    /// new tap. `Silence` for `In` and `Out`.
    pub(crate) fresh: FreshRead,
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
    /// Group slots, sorted, one per group of the plan.
    pub(crate) groups: Box<[u32]>,
    /// The older instances the plan's inheriting replacements may start
    /// from, sorted, each once. Control holds one count per plan in flight
    /// on each, as on the state slots, so their states are dropped on
    /// control only when no plan may still read them.
    pub(crate) inherited: Box<[SlotRef]>,
}

impl Refs {
    /// Whether this plan contains instance `slot` at incarnation `inc`.
    #[inline]
    pub(crate) fn contains(&self, slot: u32, inc: u32) -> bool {
        self.slots.binary_search(&SlotRef { slot, inc }).is_ok()
    }

    /// Whether this plan contains any instance in state slot `slot`.
    #[inline]
    pub(crate) fn has_slot(&self, slot: u32) -> bool {
        self.slots.binary_search_by(|r| r.slot.cmp(&slot)).is_ok()
    }
}

/// One member of a group.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupMember {
    /// Its op, in `Plan::ops`, inside the group's segment.
    pub(crate) op: u32,
    /// Its state slot.
    pub(crate) slot: u32,
    /// Its incarnation.
    pub(crate) inc: u32,
}

/// One group of the plan.
///
/// The spans index the lists in `Plan::group_lists`, except `segment`, which
/// is a range of `Plan::ops`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by the runner")]
pub(crate) struct PlanGroup {
    /// The group's identity, for `GateContext::group` and the statistics.
    pub(crate) id: GroupId,
    /// The group slot, continuing under the identity across plans. Groups
    /// of one plan are sorted by slot.
    pub(crate) slot: u32,
    /// The gate's op. It lies outside every segment and in no group.
    pub(crate) gate_op: u32,
    /// The group's ops, contiguous, in run order: its members and the ghosts
    /// absorbed into it. Empty (at any position) for an empty group.
    pub(crate) segment: Span,
    /// Its members, in `GroupLists::members`, sorted by `(slot, inc)`. Two
    /// plans' member sets are equal exactly when these lists are.
    pub(crate) members: Span,
    /// The ghost ops absorbed into the segment, in `GroupLists::ops`. They
    /// are released at once when the group suspends.
    pub(crate) absorbed: Span,
    /// Member output buffers read outside the group (direct inputs, mix
    /// sources, application edges), in `GroupLists::bufs`. Filled with `0.0`
    /// at the segment's end while suspended.
    pub(crate) boundary_bufs: Span,
    /// Line slots fed by members and read by any non-member, in
    /// `GroupLists::lines`. Written with silence while suspended.
    pub(crate) boundary_lines: Span,
    /// Member application-output edges, as indices into `Plan::edges`, in
    /// `GroupLists::app`. Their fades advance without mixing while
    /// suspended.
    pub(crate) boundary_app: Span,
    /// Member event outputs read outside the group, as indices into
    /// `Plan::event_outs`, in `GroupLists::events`. Their `pushed` count is
    /// set to 0 while suspended.
    pub(crate) boundary_events: Span,
    /// Edge slots read by members, in `GroupLists::edges`. Caught up at
    /// resume, and given `caught_up` at suspension.
    pub(crate) in_edges: Span,
    /// Event connections read by members, as indices into
    /// `Plan::event_edges`, in `GroupLists::event_edges`.
    pub(crate) in_event_edges: Span,
}

/// The flat lists the groups of a plan refer to.
#[derive(Debug, Default)]
#[allow(dead_code, reason = "read by the runner")]
pub(crate) struct GroupLists {
    pub(crate) members: Box<[GroupMember]>,
    /// Absorbed ghost ops.
    pub(crate) ops: Box<[u32]>,
    /// Boundary buffers.
    pub(crate) bufs: Box<[u32]>,
    /// Boundary line slots.
    pub(crate) lines: Box<[u32]>,
    /// Boundary application edges, into `Plan::edges`.
    pub(crate) app: Box<[u32]>,
    /// Boundary event outputs, into `Plan::event_outs`.
    pub(crate) events: Box<[u32]>,
    /// Edge slots read by members.
    pub(crate) edges: Box<[u32]>,
    /// Event connections read by members, into `Plan::event_edges`.
    pub(crate) event_edges: Box<[u32]>,
}

/// Where a prefilled line takes its signal.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by the runner")]
pub(crate) enum PrefillSource {
    /// Channel `channel` of output port `port` of the instance `(slot, inc)`,
    /// which also runs in the plan the runner is playing at the take. Found
    /// through that plan's op index. If it does not run there, or is asleep
    /// in a suspended segment, the line is written with silence.
    Node {
        slot: u32,
        inc: u32,
        port: u16,
        channel: u16,
    },
    /// The application input channel, written from the feed.
    App { channel: u16 },
}

/// A fresh line this plan writes from the moment the audio thread takes it,
/// under `FreshLine::Prefill`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "read by the runner")]
pub(crate) struct Prefill {
    pub(crate) source: PrefillSource,
    /// The fresh line slot, initialised by control before publish.
    pub(crate) line: u32,
    /// The largest tap of any edge of this plan reading the line. If
    /// `adoption - take` is smaller, `Status::prefill_short` counts 1.
    pub(crate) max_tap: u32,
}

/// A compiled plan.
pub(crate) struct Plan<N: Node> {
    pub(crate) id: PlanId,
    pub(crate) when: When,
    /// Node value tables. Table 0 is this description's nodes. The others are
    /// older tables that ghosts come from.
    pub(crate) tables: Box<[Arc<[N]>]>,
    /// The ops in run order: by level then description order under
    /// `RunOrder::Levels` without groups; by contracted level order with
    /// groups; in description order under `RunOrder::Description`.
    pub(crate) ops: Box<[Op]>,
    /// The first op of each level, when the ops run level by level. Empty
    /// when they do not (groups, or `RunOrder::Description`). The runner must
    /// not rely on it beyond debug checks.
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
    /// The groups, sorted by slot. Empty without groups.
    pub(crate) groups: Box<[PlanGroup]>,
    /// The lists the groups refer to.
    pub(crate) group_lists: GroupLists,
    /// The fresh lines to write from the take, under `FreshLine::Prefill`.
    /// Empty otherwise.
    pub(crate) prefill: Box<[Prefill]>,
    /// The inheriting replacements, sorted by op. Empty without any.
    pub(crate) inherits: Box<[Inherit]>,
    /// The sources the inheriting replacements list.
    pub(crate) inherit_sources: Box<[InheritSource]>,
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

/// A plan as it travels: control hands it over through the mailbox, and
/// gets it back, whole, through the return ring.
pub(crate) struct Handed<N: Node> {
    /// The compiled plan.
    pub(crate) plan: Plan<N>,
    /// Its live nodes, by identity.
    pub(crate) nodes: NodeTable,
    /// The values it carries, in description call order. Empty without any.
    pub(crate) carried: Box<[CarriedParam]>,
}

impl<N: Node> Deref for Handed<N> {
    type Target = Plan<N>;

    #[inline]
    fn deref(&self) -> &Plan<N> {
        &self.plan
    }
}

impl<N: Node> DerefMut for Handed<N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Plan<N> {
        &mut self.plan
    }
}

impl<N: Node> Handed<N> {
    /// Checks the parameter tables: each node and each carried value names an
    /// instance the plan runs as a live op, and each carried index is below
    /// that op's parameter count.
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let params = |slot: u32, inc: u32| {
            let index = &self.plan.op_index;
            let i = index
                .binary_search_by_key(&(slot, inc), |o| (o.slot, o.inc))
                .ok()?;
            let op = self.plan.ops.get(index[i].op as usize)?;
            (!op.ghost).then_some(op.params)
        };
        for n in self.nodes.iter() {
            if params(n.slot, n.inc).is_none() {
                return Err("a node's instance");
            }
        }
        for c in self.carried.iter() {
            match params(c.slot, c.inc) {
                None => return Err("a carried value's instance"),
                Some(count) if c.index >= count => return Err("a carried value's index"),
                Some(_) => {}
            }
        }
        Ok(())
    }
}

// ===== fresh slots, initialised by control before publish =====

/// A fresh state to make with `make_state` and store before publishing.
#[derive(Clone, Debug)]
pub(crate) struct FreshState {
    pub(crate) slot: u32,
    #[allow(dead_code)] // kept for the record of what was installed
    pub(crate) inc: u32,
    /// The node's index in table 0 of the plan.
    pub(crate) node: u32,
    /// The initial parameter values, `param_count` long.
    pub(crate) params: Vec<f64>,
}

/// A fresh edge slot to initialise before publishing.
#[derive(Copy, Clone, Debug)]
pub(crate) struct FreshEdge {
    pub(crate) slot: u32,
    pub(crate) fade: Fade,
    pub(crate) tap: u32,
    /// A line slot whose growth must complete before the edge reads its
    /// line, or `NONE`. With `fresh == Silence`, the edge is silent and its
    /// fade does not advance until then (it is *waiting*). With
    /// `fresh == Fill`, it reads its source undelayed meanwhile, and its fill
    /// crossfade starts at the later of the fill frame and the first run
    /// start with the line grown.
    pub(crate) wait_line: u32,
    /// Under `FadePlacement::AtSource`, for an edge that fades in, its tap:
    /// the level ramp reaches the steady read that many frames late. 0
    /// otherwise.
    pub(crate) level_delay: u32,
    /// What the edge reads before its line holds `tap` frames.
    pub(crate) fresh: FreshRead,
}

/// A fresh delay line to store before publishing. The ring is zeroed, and its
/// length is a power of two. Its `written` count starts at 0.
#[derive(Debug)]
pub(crate) struct FreshRing {
    pub(crate) slot: u32,
    pub(crate) ring: Box<[f32]>,
}

/// A fresh event-edge slot to initialise before publishing, under R2.
///
/// Its request generation starts at 0, and its last delivery frame at 0.
#[derive(Copy, Clone, Debug)]
pub(crate) struct FreshEventSlot {
    pub(crate) slot: u32,
    pub(crate) tap: u32,
    /// The entries of a fresh ring for a delayed connection, a power of two,
    /// or 0 for no ring.
    pub(crate) ring_entries: u32,
}

/// A fresh group slot to initialise before publishing, under R2: not
/// suspended, not forced, and its counters zeroed.
#[derive(Copy, Clone, Debug)]
pub(crate) struct FreshGroup {
    pub(crate) slot: u32,
    #[allow(dead_code)] // kept for the record of what was installed
    pub(crate) id: GroupId,
}

/// The fresh slots control initialises before it publishes the plan.
///
/// No plan in flight refers to any of them, so control may write them
/// without coordination. The mailbox's Release publishes the writes.
#[derive(Debug, Default)]
pub(crate) struct Init {
    pub(crate) states: Vec<FreshState>,
    pub(crate) edges: Vec<FreshEdge>,
    pub(crate) lines: Vec<FreshRing>,
    pub(crate) event_slots: Vec<FreshEventSlot>,
    pub(crate) groups: Vec<FreshGroup>,
}

/// A sorted copy of `items`.
fn sorted(items: &[u32]) -> Vec<u32> {
    let mut v = items.to_vec();
    v.sort_unstable();
    v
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

    /// The line list starting at `start`, `channels` long, or `None`.
    #[inline]
    fn line_list(&self, start: u32, channels: u16) -> Option<&[u32]> {
        if start == NONE {
            return None;
        }
        let s = start as usize;
        self.line_refs.get(s..s.checked_add(usize::from(channels))?)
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

    /// Whether some edge of the plan with slot `slot` can read its source
    /// undelayed.
    fn edge_has_source_bufs(&self, slot: u32) -> bool {
        self.edges
            .iter()
            .any(|e| e.slot == slot && e.src_bufs != NONE)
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
    /// **Events:** see `validate_events`. **Groups:** see
    /// `validate_groups`. **Inheritance:** see `validate_inherits`.
    /// **Requests, watches and prefill:** see `validate_requests`.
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
        self.validate_events()?;
        self.validate_groups()?;
        self.validate_inherits()?;
        self.validate_requests()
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

    /// Checks the groups:
    /// - groups are sorted by slot, and each slot is referred to;
    /// - segments lie in the ops and are pairwise disjoint;
    /// - each gate is a live op in no group, outside every segment;
    /// - members are sorted by `(slot, inc)`, lie in their segment, are live,
    ///   carry their group in `Op::group`, and are referred to; no other op
    ///   carries the group;
    /// - absorbed ops lie in their segment, are ghosts and carry no group;
    /// - every op of a segment is a member or absorbed, once;
    /// - boundary buffers are output buffers of members, boundary lines are
    ///   lines fed by members, boundary application edges and event outputs
    ///   belong to members;
    /// - in-edges are referred to, and in-event-edges feed members;
    /// - every event connection's `dest_group` is its destination's group.
    fn validate_groups(&self) -> Result<(), &'static str> {
        let n = self.ops.len();
        let gl = &self.group_lists;
        if self.groups.windows(2).any(|w| w[0].slot >= w[1].slot) {
            return Err("groups not sorted by slot");
        }
        if self.refs.groups.windows(2).any(|w| w[0] >= w[1]) {
            return Err("group references not sorted");
        }
        if self.refs.groups.len() != self.groups.len() {
            return Err("group references");
        }
        let mut per_group = vec![0_usize; self.groups.len()];
        for op in self.ops.iter() {
            if op.group != NONE {
                *per_group
                    .get_mut(op.group as usize)
                    .ok_or("op group out of range")? += 1;
            }
        }
        let edge_refs = sorted(&self.refs.edges);
        let line_refs = sorted(&self.refs.lines);
        let mut ein_op = vec![NONE; self.event_ins.len()];
        for (i, op) in self.ops.iter().enumerate() {
            for p in op.event_ins.range() {
                if let Some(x) = ein_op.get_mut(p) {
                    *x = i as u32;
                }
            }
        }
        let mut segments: Vec<(usize, usize)> = Vec::with_capacity(self.groups.len());
        let mut outs: Vec<u32> = Vec::new();
        let mut lines: Vec<u32> = Vec::new();
        for (gi, g) in self.groups.iter().enumerate() {
            let group = gi as u32;
            if self.refs.groups.binary_search(&g.slot).is_err() {
                return Err("a group slot is not referred to");
            }
            let seg = g.segment.range();
            if seg.end > n {
                return Err("group segment out of range");
            }
            let gate = self
                .ops
                .get(g.gate_op as usize)
                .ok_or("gate op out of range")?;
            if seg.contains(&(g.gate_op as usize)) {
                return Err("a gate inside its own segment");
            }
            if gate.ghost || gate.group != NONE {
                return Err("a gate that is a ghost or a member");
            }
            let members = gl.members.get(g.members.range()).ok_or("group members")?;
            if members
                .windows(2)
                .any(|w| (w[0].slot, w[0].inc) >= (w[1].slot, w[1].inc))
            {
                return Err("group members not sorted");
            }
            if per_group[gi] != members.len() {
                return Err("an op carries a group it is not a member of");
            }
            let absorbed = gl.ops.get(g.absorbed.range()).ok_or("absorbed ghosts")?;
            let mut covered = vec![false; seg.len()];
            outs.clear();
            lines.clear();
            for m in members {
                let i = m.op as usize;
                if !seg.contains(&i) {
                    return Err("a member outside its segment");
                }
                let op = &self.ops[i];
                if op.ghost || op.group != group {
                    return Err("a member op of another group");
                }
                if op.slot != m.slot || !self.refs.contains(m.slot, m.inc) {
                    return Err("a member's slot");
                }
                if core::mem::replace(&mut covered[i - seg.start], true) {
                    return Err("an op listed twice in a group");
                }
                let ports = self
                    .out_ports
                    .get(op.outputs.range())
                    .ok_or("output ports")?;
                for p in ports {
                    outs.extend_from_slice(
                        self.buf_list(p.bufs, p.channels).ok_or("output buffers")?,
                    );
                    if let Some(l) = self.line_list(p.lines, p.channels) {
                        lines.extend_from_slice(l);
                    }
                }
            }
            for &a in absorbed {
                let i = a as usize;
                if !seg.contains(&i) {
                    return Err("an absorbed op outside its segment");
                }
                let op = &self.ops[i];
                if !op.ghost {
                    return Err("an absorbed op is not a ghost");
                }
                if op.group != NONE {
                    return Err("an absorbed op carries a group");
                }
                if core::mem::replace(&mut covered[i - seg.start], true) {
                    return Err("an op listed twice in a group");
                }
            }
            if covered.iter().any(|&c| !c) {
                return Err("a segment op is neither member nor absorbed");
            }
            outs.sort_unstable();
            lines.sort_unstable();
            for &b in gl
                .bufs
                .get(g.boundary_bufs.range())
                .ok_or("boundary buffers")?
            {
                if outs.binary_search(&b).is_err() {
                    return Err("a boundary buffer is not a member output");
                }
            }
            for &l in gl
                .lines
                .get(g.boundary_lines.range())
                .ok_or("boundary lines")?
            {
                if lines.binary_search(&l).is_err() || line_refs.binary_search(&l).is_err() {
                    return Err("a boundary line is not fed by a member");
                }
            }
            let member_ops = || members.iter().map(|m| &self.ops[m.op as usize]);
            for &e in gl.app.get(g.boundary_app.range()).ok_or("boundary edges")? {
                if !member_ops().any(|op| op.app_out.range().contains(&(e as usize))) {
                    return Err("a boundary edge is not a member's output edge");
                }
            }
            for &e in gl
                .events
                .get(g.boundary_events.range())
                .ok_or("boundary events")?
            {
                if !member_ops().any(|op| op.event_outs.range().contains(&(e as usize))) {
                    return Err("a boundary event output is not a member's");
                }
            }
            for &s in gl.edges.get(g.in_edges.range()).ok_or("in-edges")? {
                if edge_refs.binary_search(&s).is_err() {
                    return Err("an in-edge slot is not referred to");
                }
            }
            for &j in gl
                .event_edges
                .get(g.in_event_edges.range())
                .ok_or("in-event-edges")?
            {
                let e = self
                    .event_edges
                    .get(j as usize)
                    .ok_or("in-event-edge out of range")?;
                let op = ein_op.get(e.to as usize).copied().unwrap_or(NONE);
                if op == NONE || self.ops[op as usize].group != group {
                    return Err("an in-event-edge does not feed a member");
                }
            }
            if !seg.is_empty() {
                segments.push((seg.start, seg.end));
            }
        }
        segments.sort_unstable();
        if segments.windows(2).any(|w| w[0].1 > w[1].0) {
            return Err("group segments overlap");
        }
        for g in self.groups.iter() {
            let gate = g.gate_op as usize;
            let k = segments.partition_point(|s| s.0 <= gate);
            if k > 0 && segments[k - 1].1 > gate {
                return Err("a gate inside a segment");
            }
        }
        for e in self.event_edges.iter() {
            let op = ein_op.get(e.to as usize).copied().unwrap_or(NONE);
            let expected = if op == NONE {
                NONE
            } else {
                self.ops[op as usize].group
            };
            if e.dest_group != expected {
                return Err("an event edge's destination group");
            }
        }
        Ok(())
    }

    /// Checks the inheriting replacements:
    /// - each names a live op of the plan, holding its instance, and no op
    ///   is named twice;
    /// - each lists at least one source, in range;
    /// - each source is held in `Refs::inherited`, runs in no op of the plan,
    ///   and names a node value of the plan's tables;
    /// - `Refs::inherited` is sorted, holds each instance once, and holds
    ///   only sources.
    fn validate_inherits(&self) -> Result<(), &'static str> {
        let held = &self.refs.inherited;
        if held.windows(2).any(|w| w[0] >= w[1]) {
            return Err("inherited references not sorted");
        }
        let mut used = vec![false; held.len()];
        let mut ops: Vec<u32> = Vec::with_capacity(self.inherits.len());
        for h in self.inherits.iter() {
            let op = self
                .ops
                .get(h.op as usize)
                .ok_or("an inheriting op out of range")?;
            if op.ghost || op.slot != h.slot || !self.refs.contains(h.slot, h.inc) {
                return Err("an inheriting op's instance");
            }
            ops.push(h.op);
            let sources = self
                .inherit_sources
                .get(h.sources.range())
                .ok_or("inherit sources")?;
            if sources.is_empty() {
                return Err("an inheriting op without a source");
            }
            for s in sources {
                let key = SlotRef {
                    slot: s.slot,
                    inc: s.inc,
                };
                let k = held
                    .binary_search(&key)
                    .map_err(|_| "an inherit source is not held")?;
                used[k] = true;
                if self.refs.has_slot(s.slot) {
                    return Err("an inherit source runs in the plan");
                }
                let table = self
                    .tables
                    .get(s.table as usize)
                    .ok_or("an inherit source's table")?;
                if s.node as usize >= table.len() {
                    return Err("an inherit source's node");
                }
            }
        }
        ops.sort_unstable();
        if ops.windows(2).any(|w| w[0] == w[1]) {
            return Err("an op inherits twice");
        }
        if used.iter().any(|&u| !u) {
            return Err("a held instance is no source");
        }
        Ok(())
    }

    /// Checks the edge requests, the watches and the prefill table:
    /// - every request names an edge slot of the plan, a destination slot of
    ///   the plan or `NONE`, and a wait line of the plan or `NONE`;
    /// - a fill request is a retap to a tap above 0 on an edge that can read
    ///   its source undelayed; a level delay never exceeds its tap;
    /// - every watch names an edge slot, a destination slot or a ghost slot
    ///   of the plan;
    /// - every prefill names a distinct line slot the plan refers to.
    fn validate_requests(&self) -> Result<(), &'static str> {
        let edge_refs = sorted(&self.refs.edges);
        let line_refs = sorted(&self.refs.lines);
        let has_edge = |s: u32| edge_refs.binary_search(&s).is_ok();
        let has_line = |s: u32| line_refs.binary_search(&s).is_ok();
        for s in self.starts.iter() {
            if !has_edge(s.slot) {
                return Err("a request to an edge not referred to");
            }
            if s.dest_slot != NONE && !self.refs.has_slot(s.dest_slot) {
                return Err("a request names a destination not in the plan");
            }
            if s.wait_line != NONE && !has_line(s.wait_line) {
                return Err("a request waits for a line not referred to");
            }
            if s.fresh == FreshRead::Fill
                && (s.kind != StartKind::Retap || s.tap == 0 || !self.edge_has_source_bufs(s.slot))
            {
                return Err("a fill request that cannot fill");
            }
            if s.kind == StartKind::Retap && s.level_delay != 0 {
                return Err("a retap with a level delay");
            }
        }
        for w in self.watches.iter() {
            match *w {
                Watch::Edge { slot, dest_slot } => {
                    if !has_edge(slot) {
                        return Err("a watched edge is not referred to");
                    }
                    if dest_slot != NONE && !self.refs.has_slot(dest_slot) {
                        return Err("a watch names a slot not in the plan");
                    }
                }
                Watch::Ghost(slot) => {
                    if !self.refs.has_slot(slot) {
                        return Err("a watch names a slot not in the plan");
                    }
                }
            }
        }
        let mut prefilled: Vec<u32> = self.prefill.iter().map(|p| p.line).collect();
        prefilled.sort_unstable();
        if prefilled.windows(2).any(|w| w[0] == w[1]) {
            return Err("a line is prefilled twice");
        }
        if prefilled.iter().any(|&l| !has_line(l)) {
            return Err("a prefilled line is not referred to");
        }
        Ok(())
    }

    /// Checks the fresh slots against the plan: each names a slot the plan
    /// refers to; each fresh edge's wait line is a line of the plan; a fill
    /// edge has a tap above 0 and can read its source undelayed; a level
    /// delay never exceeds its tap; fresh rings have power-of-two lengths.
    ///
    /// Compile runs it with `validate` before publishing.
    pub(crate) fn validate_init(&self, init: &Init) -> Result<(), &'static str> {
        let edge_refs = sorted(&self.refs.edges);
        let line_refs = sorted(&self.refs.lines);
        let event_refs = sorted(&self.event_refs);
        for s in &init.states {
            if !self.refs.has_slot(s.slot) {
                return Err("a fresh state not in the plan");
            }
        }
        for e in &init.edges {
            if edge_refs.binary_search(&e.slot).is_err() {
                return Err("a fresh edge not referred to");
            }
            if e.wait_line != NONE && line_refs.binary_search(&e.wait_line).is_err() {
                return Err("a fresh edge waits for a line not referred to");
            }
            if e.fresh == FreshRead::Fill && (e.tap == 0 || !self.edge_has_source_bufs(e.slot)) {
                return Err("a fresh fill edge that cannot fill");
            }
            if e.level_delay > e.tap {
                return Err("a level delay above the tap");
            }
        }
        for l in &init.lines {
            if line_refs.binary_search(&l.slot).is_err() {
                return Err("a fresh line not referred to");
            }
            if !l.ring.len().is_power_of_two() {
                return Err("a fresh ring is not a power of two");
            }
        }
        for e in &init.event_slots {
            if event_refs.binary_search(&e.slot).is_err() {
                return Err("a fresh event slot not referred to");
            }
        }
        for g in &init.groups {
            if self.refs.groups.binary_search(&g.slot).is_err() {
                return Err("a fresh group not referred to");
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
            inherited_states: 0,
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
            groups: 0,
            unaligned_connections: 0,
            prefilled_lines: 0,
        }
    }

    fn op(slot: u32, inputs: Span, outputs: Span, group: u32) -> Op {
        Op {
            table: 0,
            node: 0,
            slot,
            level: slot,
            inputs,
            outputs,
            app_out: Span::EMPTY,
            watch: Span::EMPTY,
            ghost: false,
            event_inputs: 0,
            event_outputs: 0,
            params: 0,
            lead: 0,
            event_ins: Span::EMPTY,
            event_outs: Span::EMPTY,
            group,
        }
    }

    /// One op reading buffer `input` and writing buffer `output`; buffer 0 is
    /// silent.
    fn plan(input: u32, output: u32) -> Plan<Pass> {
        let tables: Box<[Arc<[Pass]>]> = vec![Arc::from(vec![Pass])].into_boxed_slice();
        let mut first = op(0, Span::new(0, 1), Span::new(0, 1), NONE);
        first.level = 0;
        Plan {
            id: PlanId::new(1),
            when: When::Asap,
            tables,
            ops: vec![first].into(),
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
                groups: Box::new([]),
                inherited: Box::new([]),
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
            groups: Box::new([]),
            group_lists: GroupLists::default(),
            prefill: Box::new([]),
            inherits: Box::new([]),
            inherit_sources: Box::new([]),
            event_arena: Box::new([]),
            silent_buf: 0,
            buffer_count: 3,
            stride: 4,
            arena: vec![0.0; 12].into(),
            info: info(),
        }
    }

    /// Three ops: a gate (op 0) writing buffer 1; a member (op 1) of group
    /// slot 4 writing buffer 2; and an outside reader (op 2) of buffer 2
    /// writing buffer 3.
    fn grouped() -> Plan<Pass> {
        let mut p = plan(1, 2);
        p.ops = vec![
            op(0, Span::EMPTY, Span::new(0, 1), NONE),
            op(1, Span::EMPTY, Span::new(1, 1), 0),
            op(2, Span::new(0, 1), Span::new(2, 1), NONE),
        ]
        .into();
        p.levels = vec![0, 1, 2].into();
        p.in_ports = vec![InPort {
            channels: 1,
            kind: InKind::Direct,
            bufs: 2,
            edges: Span::EMPTY,
        }]
        .into();
        let out = |bufs| OutPort {
            channels: 1,
            bufs,
            lines: NONE,
        };
        p.out_ports = vec![out(0), out(1), out(3)].into();
        p.bufs = vec![1, 2, 2, 3].into();
        p.feeds = Box::new([]);
        p.buffer_count = 4;
        p.arena = vec![0.0; 16].into();
        p.refs.slots = (0..3).map(|slot| SlotRef { slot, inc: 1 }).collect();
        p.refs.groups = vec![4].into();
        p.op_index = (0..3)
            .map(|slot| OpIndex {
                slot,
                inc: 1,
                op: slot,
            })
            .collect();
        p.groups = vec![PlanGroup {
            id: GroupId(9),
            slot: 4,
            gate_op: 0,
            segment: Span::new(1, 1),
            members: Span::new(0, 1),
            absorbed: Span::EMPTY,
            boundary_bufs: Span::new(0, 1),
            boundary_lines: Span::EMPTY,
            boundary_app: Span::EMPTY,
            boundary_events: Span::EMPTY,
            in_edges: Span::EMPTY,
            in_event_edges: Span::EMPTY,
        }]
        .into();
        p.group_lists.members = vec![GroupMember {
            op: 1,
            slot: 1,
            inc: 1,
        }]
        .into();
        p.group_lists.bufs = vec![2].into();
        p
    }

    #[test]
    fn a_good_plan_validates() {
        let p = plan(1, 2);
        assert_eq!(p.validate(), Ok(()));
        assert!(p.refs.contains(0, 1));
        assert!(!p.refs.contains(0, 2));
        assert!(p.refs.has_slot(0));
        assert!(!p.refs.has_slot(1));
        let op = p.ops[0];
        let _node: &Pass = p.node(&op);
        assert_eq!(p.validate_init(&Init::default()), Ok(()));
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

    #[test]
    fn a_good_group_validates() {
        assert_eq!(grouped().validate(), Ok(()));
    }

    #[test]
    fn a_gate_must_stay_outside_its_segment() {
        let mut p = grouped();
        p.groups[0].segment = Span::new(0, 2);
        assert_eq!(p.validate(), Err("a gate inside its own segment"));
    }

    #[test]
    fn members_must_carry_their_group() {
        let mut p = grouped();
        p.ops[1].group = NONE;
        assert_eq!(
            p.validate(),
            Err("an op carries a group it is not a member of")
        );
        let mut p = grouped();
        p.ops[2].group = 0;
        assert_eq!(
            p.validate(),
            Err("an op carries a group it is not a member of")
        );
        let mut p = grouped();
        p.ops[1].group = 3;
        assert_eq!(p.validate(), Err("op group out of range"));
    }

    #[test]
    fn every_segment_op_is_a_member_or_absorbed() {
        let mut p = grouped();
        p.groups[0].segment = Span::new(1, 2);
        assert_eq!(
            p.validate(),
            Err("a segment op is neither member nor absorbed")
        );
        p.group_lists.ops = vec![2].into();
        p.groups[0].absorbed = Span::new(0, 1);
        assert_eq!(p.validate(), Err("an absorbed op is not a ghost"));
        p.ops[2].ghost = true;
        assert_eq!(p.validate(), Ok(()), "an absorbed ghost");
    }

    #[test]
    fn boundaries_belong_to_members() {
        let mut p = grouped();
        p.group_lists.bufs = vec![3].into();
        assert_eq!(
            p.validate(),
            Err("a boundary buffer is not a member output")
        );
        let mut p = grouped();
        p.group_lists.edges = vec![7].into();
        p.groups[0].in_edges = Span::new(0, 1);
        assert_eq!(p.validate(), Err("an in-edge slot is not referred to"));
        p.refs.edges = vec![7].into();
        assert_eq!(p.validate(), Ok(()));
    }

    #[test]
    fn segments_must_not_overlap_and_refs_must_match() {
        let mut p = grouped();
        p.refs.groups = Box::new([]);
        assert_eq!(p.validate(), Err("group references"));

        // A second group on slot 5 that copies group 0's segment but has no
        // members: its member count (0) matches, and op 1 is then neither a
        // member of it nor absorbed into it.
        let mut p = grouped();
        let mut second = p.groups[0];
        second.slot = 5;
        second.members = Span::EMPTY;
        second.boundary_bufs = Span::EMPTY;
        p.groups = vec![p.groups[0], second].into();
        p.refs.groups = vec![4, 5].into();
        assert_eq!(
            p.validate(),
            Err("a segment op is neither member nor absorbed")
        );
        p.groups[1].segment = Span::new(3, 0);
        assert_eq!(p.validate(), Ok(()), "an empty group");
        p.groups[1].gate_op = 1;
        assert_eq!(p.validate(), Err("a gate that is a ghost or a member"));

        // Two segments, each consistent on its own, that overlap: group 0
        // covers ops 1..3 (member 1, absorbed ghost 2) and group 1 covers op
        // 2 (the same absorbed ghost). Only the overlap check refuses them.
        let mut p = grouped();
        p.ops[2].ghost = true;
        p.group_lists.ops = vec![2].into();
        p.groups[0].segment = Span::new(1, 2);
        p.groups[0].absorbed = Span::new(0, 1);
        let mut second = p.groups[0];
        second.slot = 5;
        second.segment = Span::new(2, 1);
        second.members = Span::EMPTY;
        second.boundary_bufs = Span::EMPTY;
        p.groups = vec![p.groups[0], second].into();
        p.refs.groups = vec![4, 5].into();
        assert_eq!(p.validate(), Err("group segments overlap"));
    }

    #[test]
    fn watches_and_requests_name_slots_of_the_plan() {
        let mut p = plan(1, 2);
        p.watches = vec![Watch::Edge {
            slot: 5,
            dest_slot: NONE,
        }]
        .into();
        assert_eq!(p.validate(), Err("a watched edge is not referred to"));
        p.refs.edges = vec![5].into();
        assert_eq!(p.validate(), Ok(()));
        p.watches = vec![Watch::Edge {
            slot: 5,
            dest_slot: 9,
        }]
        .into();
        assert_eq!(p.validate(), Err("a watch names a slot not in the plan"));
        p.watches = Box::new([]);
        let start = EdgeStart {
            slot: 5,
            generation: 1,
            kind: StartKind::Retap,
            tap: 8,
            wait_line: NONE,
            dest_slot: 0,
            level_delay: 0,
            fresh: FreshRead::Fill,
        };
        p.starts = vec![start].into();
        assert_eq!(p.validate(), Err("a fill request that cannot fill"));
        p.starts = vec![EdgeStart {
            fresh: FreshRead::Silence,
            ..start
        }]
        .into();
        assert_eq!(p.validate(), Ok(()));
    }

    #[test]
    fn prefilled_lines_are_referred_to_once() {
        let mut p = plan(1, 2);
        let entry = Prefill {
            source: PrefillSource::App { channel: 0 },
            line: 3,
            max_tap: 10,
        };
        p.prefill = vec![entry].into();
        assert_eq!(p.validate(), Err("a prefilled line is not referred to"));
        p.refs.lines = vec![3].into();
        assert_eq!(p.validate(), Ok(()));
        p.prefill = vec![entry, entry].into();
        assert_eq!(p.validate(), Err("a line is prefilled twice"));
    }

    #[test]
    fn fresh_slots_are_checked_against_the_plan() {
        let mut p = plan(1, 2);
        p.refs.edges = vec![5].into();
        let edge = FreshEdge {
            slot: 5,
            fade: Fade::STEADY,
            tap: 0,
            wait_line: NONE,
            level_delay: 0,
            fresh: FreshRead::Fill,
        };
        let init = Init {
            edges: vec![edge],
            ..Init::default()
        };
        assert_eq!(
            p.validate_init(&init),
            Err("a fresh fill edge that cannot fill")
        );
        let init = Init {
            edges: vec![FreshEdge {
                fresh: FreshRead::Silence,
                level_delay: 1,
                ..edge
            }],
            ..Init::default()
        };
        assert_eq!(p.validate_init(&init), Err("a level delay above the tap"));
        let init = Init {
            groups: vec![FreshGroup {
                slot: 2,
                id: GroupId(1),
            }],
            ..Init::default()
        };
        assert_eq!(p.validate_init(&init), Err("a fresh group not referred to"));
    }

    #[test]
    fn inheriting_ops_name_held_sources() {
        let mut p = plan(1, 2);
        p.inherits = vec![Inherit {
            op: 0,
            slot: 0,
            inc: 1,
            sources: Span::new(0, 1),
        }]
        .into();
        let source = InheritSource {
            slot: 5,
            inc: 3,
            table: 0,
            node: 0,
        };
        p.inherit_sources = vec![source].into();
        assert_eq!(p.validate(), Err("an inherit source is not held"));
        p.refs.inherited = vec![SlotRef { slot: 5, inc: 3 }].into();
        assert_eq!(p.validate(), Ok(()));
        p.inherit_sources = vec![InheritSource { node: 1, ..source }].into();
        assert_eq!(p.validate(), Err("an inherit source's node"));
        p.inherit_sources = vec![InheritSource { slot: 0, ..source }].into();
        p.refs.inherited = vec![SlotRef { slot: 0, inc: 3 }].into();
        assert_eq!(p.validate(), Err("an inherit source runs in the plan"));
        p.inherit_sources = vec![source].into();
        p.refs.inherited = vec![SlotRef { slot: 5, inc: 3 }, SlotRef { slot: 6, inc: 1 }].into();
        assert_eq!(p.validate(), Err("a held instance is no source"));
    }

    #[test]
    fn the_parameter_tables_name_live_instances_and_their_params() {
        let mut p = plan(1, 2);
        p.ops[0].params = 2;
        let target = NodeTarget {
            id: NodeId(7),
            slot: 0,
            inc: 1,
            params: 2,
            lead: 0,
        };
        let carried = CarriedParam {
            slot: 0,
            inc: 1,
            lead: 0,
            index: 1,
            value: 0.5,
        };
        let mut h = Handed {
            plan: p,
            nodes: NodeTable::new(&[target]),
            carried: vec![carried].into(),
        };
        assert_eq!(h.validate(), Ok(()));
        h.carried[0].index = 2;
        assert_eq!(h.validate(), Err("a carried value's index"));
        h.carried[0] = carried;
        h.carried[0].inc = 2;
        assert_eq!(h.validate(), Err("a carried value's instance"));
        h.carried[0] = carried;
        h.plan.ops[0].ghost = true;
        assert_eq!(h.validate(), Err("a node's instance"));
    }

    #[test]
    fn a_node_table_finds_exactly_its_nodes() {
        assert_eq!(NodeTable::new(&[]).find(NodeId(0)), None);
        // Identities that differ only in their low, middle or high bits.
        let ids = (0..300_u128).map(|i| NodeId((i / 3) << (60 * (i % 3)) | (i % 3) << 40));
        let nodes: Vec<NodeTarget> = ids
            .zip(0_u32..)
            .map(|(id, slot)| NodeTarget {
                id,
                slot,
                ..NodeTarget::FREE
            })
            .collect();
        let table = NodeTable::new(&nodes);
        for n in &nodes {
            assert_eq!(table.find(n.id), Some(*n));
        }
        assert_eq!(table.find(NodeId(u128::MAX)), None);
        assert_eq!(table.iter().count(), 300);
    }
}
