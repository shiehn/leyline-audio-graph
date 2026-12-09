//! Compiling a description into a plan, against the latest published plan.
//!
//! # The book
//!
//! [`Book`] is the control thread's record of everything the audio thread
//! shares with it. It never touches audio-private state. It holds:
//! - which state, edge, line and event-edge slots are free;
//! - how many plans in flight refer to each slot;
//! - each slot's incarnation;
//! - which fade, growth and ring requests may still be running;
//! - a snapshot of the latest published plan, the *base*.
//!
//! # The steps
//!
//! [`Book::prepare`] runs every check and allocates nothing the engine
//! keeps. Its steps, in order:
//!
//! 1. **Caps, identities, ports, channels and parameters**, in description
//!    order. Event connections and control feeds are checked after the audio
//!    connections.
//! 2. **Topological order** of the description (Kahn), over audio and event
//!    connections. A cycle is reported with its nodes.
//! 3. **Delay compensation** of the description alone (`latency.rs`). Event
//!    connections are timing edges like audio ones. Each node's **lead** is
//!    then `L - t(v)` if it reaches an application output through audio or
//!    event connections, and 0 otherwise.
//! 4. **Matching against the base.**
//!    - A node whose identity stays and whose new value is compatible keeps
//!      its slot, and with it its state.
//!    - Every other node of the base, unless its fade-out is known to be
//!      complete, is a *ghost candidate*. A ghost keeps its last live lead.
//! 5. **Connections.**
//!    - A connection whose ends both survive is looked up by its key:
//!      `(source slot, port, destination slot, port, channels, n-th
//!      duplicate)`.
//!    - If the key is found, the edge slot continues. It gets a fade-in if it
//!      was fading out, or a retap if its delay changed.
//!    - Otherwise, the edge is fresh.
//!    - A delay change on an edge that is still fading gets a fresh slot,
//!      and the old slot fades out beside it.
//! 6. **Ghost edges.** Base edges that do not continue are kept when both of
//!    their ends are still in the combined graph, and they are not known to
//!    be finished.
//!    - Edges into ghosts are kept as they are.
//!    - Other edges fade out, unless the connection opted out of fades, in
//!      which case they stop at once.
//! 7. **Audibility.** A ghost is kept only if it reaches a surviving node or
//!    an application output through a fading edge, directly or through other
//!    ghosts.
//! 8. **Cuts.** Tarjan's components of the combined graph, event connections
//!    included. Ghost edges inside a component are cut, and reported in
//!    [`PlanInfo::cut_edges`](crate::PlanInfo::cut_edges).
//!    - **Why this suffices.** The description alone is acyclic, so every
//!      cycle contains at least one ghost edge.
//!    - Audibility is then recomputed.
//! 9. **Fading capacity and free slots.** If either is short, the result is
//!    [`CompileError::FadeCapacity`].
//! 10. **Levels.** Longest path over the combined graph, event connections
//!     included. Ops run by level, then by description order. Ghosts come
//!     after the description's nodes, in base order.
//! 11. **Delay lines.**
//!     - **Which sources get lines:** every source port, and the application
//!       inputs, that is read with a tap above 0, that already has lines, or
//!       that feeds anything while history is on.
//!     - **Ring length:** one per group, and growth only by a request that
//!       audio completes in bounded steps.
//!     - **Caps:** lines and bytes are checked here.
//! 12. **Event-edge slots and rings.** Each node-to-node event connection has
//!     a slot that continues under `(source slot, port, destination slot,
//!     port, n-th duplicate)`. Only a delayed or draining connection has a
//!     ring. Fresh slots and new rings are checked here
//!     ([`CompileError::EventSlotsBusy`], [`CompileError::EventDelayMemory`]).
//! 13. **Input ports.**
//!     - **Silent:** nothing is connected.
//!     - **Direct:** exactly one settled connection with tap 0, read without
//!       copying.
//!     - **Mix:** everything else.
//! 14. **Buffers.** Liveness over levels (`buffers.rs`). The application
//!     input feeds count as level −1.
//!
//! [`Book::build`] then allocates:
//! - the plan, its arena, its event arena, grown rings and the rings that
//!   attach requests carry;
//! - the lists of fresh slots control must initialise.
//!
//! [`Build::make_states`] then runs the app's `make_state` for the fresh
//! slots, still without changing the book, and [`Book::commit`] records the
//! result.
//!
//! # Knowing when a fade has ended
//!
//! Control cannot read an edge's fade position. Instead, every request
//! carries a *bound*: the most frames after adoption it can take.
//! - In or out: one fade.
//! - Retap: three fades, plus the growth it waits for, at `max_block` frames
//!   per growth step.
//!
//! When control learns that the plan carrying the request was adopted at
//! frame `a`, the request is certainly finished at `a + bound`. This is
//! counted in rendered frames, because the edge stays in every plan until
//! then.
//!
//! A request whose plan is displaced is repeated, under the same generation,
//! in every later plan until an adoption confirms it. Audio ignores a
//! generation it has already applied.
//!
//! # Event rings
//!
//! - A fresh slot whose connection is delayed gets a fresh ring, stored by
//!   control before publishing (R2).
//! - A continuing slot whose delay goes from 0 to above 0 gets an *attach*
//!   request, repeated with a ring of its own until an adoption confirms it.
//!   The ring travels inside the request. If the request never applies, the
//!   ring is freed with its plan.
//! - A slot whose delay goes to 0 keeps its ring while it *drains*. Once the
//!   plan that set the delay to 0 is adopted at `a`, every item in it is
//!   delivered by `a + d + max_block`, where `d` is the longest delay the
//!   ring served. After that, the next plan carries a *detach* request,
//!   repeated until the ring comes back.
//! - Every ring counts against `max_event_delay_bytes` from the commit of the
//!   plan that brings it until control reports it freed.

mod buffers;
mod latency;
mod topo;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::config::{Config, Env};
use crate::desc::{Description, EventSource, Sink, Source};
use crate::error::CompileError;
use crate::event::EventIn;
use crate::fade::Fade;
use crate::ids::{Endpoint, NodeId, PlanId, PortRef};
use crate::node::Node;
use crate::plan::{
    AppFeed, Edge, EdgeStart, EventEdge, EventFeed, EventInKind, EventInPort, EventOutPort,
    EventRingReq, InKind, InPort, LineGrow, NONE, Op, OpIndex, OutPort, Plan, PlanInfo, Refs,
    RingKind, SlotRef, Span, StartKind, Watch, When,
};
use crate::shared::EventRing;
use crate::time;

use self::buffers::{EventArena, Interval};
use self::latency::{LatEdge, LatError, Limits};
use self::topo::Csr;

/// Bytes per sample in a delay ring.
const SAMPLE_BYTES: u64 = core::mem::size_of::<f32>() as u64;

/// Mutant: event connections do not order nodes, so a cycle through them is
/// not refused.
const MUTANT_EVENT_CYCLE_UNCHECKED: bool = cfg!(leyline_mutant = "event_cycle_unchecked");
/// Mutant: the caps on event ports and event connections are not checked.
const MUTANT_EVENT_CAP_UNCHECKED: bool = cfg!(leyline_mutant = "event_cap_unchecked");
/// Mutant: the cap on event delay ring memory is not checked.
const MUTANT_EVENT_RING_CAP_UNCHECKED: bool = cfg!(leyline_mutant = "event_ring_cap_unchecked");
/// Mutant: an event-edge slot is freed when any plan referring to it is
/// released, even while others still do, so control may initialise it while
/// a plan in flight refers to it.
const MUTANT_EVENT_SLOT_EARLY: bool = cfg!(leyline_mutant = "event_slot_init_while_referenced");

// ===== keys =====

/// Where an edge comes from, by state slot rather than identity, so that an
/// incompatible replacement is a different source.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
enum SrcKey {
    Node { slot: u32, port: u16 },
    App { channel: u16 },
}

/// Where an edge goes, by state slot.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
enum SinkKey {
    Node { slot: u32, port: u16 },
    App { channel: u16 },
}

/// The key under which an edge slot continues across plans.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
struct EdgeKey {
    from: SrcKey,
    to: SinkKey,
    channels: u16,
    /// Which of several identical connections this is, in description order.
    dup: u32,
}

/// The key under which an event-edge slot continues across plans, by state
/// slot, so that a replaced source or destination is a different connection.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
struct EventKey {
    from_slot: u32,
    from_port: u16,
    to_slot: u32,
    to_port: u16,
    /// Which of several identical connections this is, in description order.
    dup: u32,
}

/// The source of a mono delay line.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
enum LineSrc {
    Node { slot: u32, port: u16 },
    App,
}

/// The key under which a delay line keeps its contents across plans.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
struct LineKey {
    src: LineSrc,
    /// The port channel, or the application channel.
    channel: u16,
}

type DupMap = HashMap<(SrcKey, SinkKey, u16), u32>;

// ===== the book's records =====

#[derive(Copy, Clone, Debug, Default)]
struct SlotBook {
    inc: u32,
    refs: u32,
    live: bool,
    /// Audio reported the ghost finished. Its state has been, or is being,
    /// dropped by control.
    done: bool,
}

/// The last thing requested of an edge.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Last {
    Steady,
    In,
    Out,
    Retap,
}

/// A request not yet confirmed by an adoption.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Pending {
    generation: u32,
    /// `None` for the initial state of a fresh edge, which needs no request.
    kind: Option<StartKind>,
    tap: u32,
    wait_line: u32,
    /// The most frames after adoption until it is finished.
    bound: u64,
}

#[derive(Copy, Clone, Debug)]
struct EdgeBook {
    live: bool,
    refs: u32,
    /// The steady tap last requested.
    tap: u32,
    /// The connection's fade option.
    fade: bool,
    generation: u32,
    last: Last,
    pending: Option<Pending>,
    /// Every confirmed request is finished at this frame.
    busy_until: u64,
}

impl EdgeBook {
    const EMPTY: EdgeBook = EdgeBook {
        live: false,
        refs: 0,
        tap: 0,
        fade: true,
        generation: 0,
        last: Last::Steady,
        pending: None,
        busy_until: 0,
    };

    /// Whether every request is known to be finished at frame `now`.
    fn settled(&self, now: u64) -> bool {
        self.pending.is_none() && self.busy_until <= now
    }
}

/// A ring request to an event-edge slot, not yet confirmed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum RingPending {
    /// Confirmed when a plan carrying it is adopted.
    Attach(u32),
    /// Confirmed when the ring comes back to control.
    Detach(u32),
}

/// Whether an event-edge slot's ring is draining after its delay went to 0.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
enum DrainState {
    /// Not draining.
    #[default]
    Idle,
    /// Draining, from an adoption not yet confirmed.
    Waiting,
    /// Every item in the ring is delivered by this engine frame.
    Until(u64),
}

/// The control thread's record of one event-edge slot.
#[derive(Copy, Clone, Debug, Default)]
struct EventBook {
    refs: u32,
    /// The tap last requested.
    tap: u32,
    /// The slot holds a ring, or will once a pending attach applies.
    ring: bool,
    /// The longest tap requested since the ring was attached.
    max_tap: u32,
    /// The last ring request's generation.
    generation: u32,
    pending: Option<RingPending>,
    drain: DrainState,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct PendingGrow {
    generation: u32,
    len: u32,
    copy: u32,
}

#[derive(Copy, Clone, Debug)]
struct LineBook {
    live: bool,
    refs: u32,
    /// The ring length known to be in the slot.
    len: u32,
    /// The longest tap ever requested of an edge reading this line.
    max_tap: u32,
    generation: u32,
    pending: Option<PendingGrow>,
}

impl LineBook {
    const EMPTY: LineBook = LineBook {
        live: false,
        refs: 0,
        len: 0,
        max_tap: 0,
        generation: 0,
        pending: None,
    };

    /// The ring length the line has, or will have, once its pending growth
    /// completes.
    fn have(&self) -> u32 {
        self.pending.map_or(self.len, |p| p.len.max(self.len))
    }
}

/// One instance of the base plan.
#[derive(Copy, Clone, Debug)]
struct BaseNode {
    id: NodeId,
    slot: u32,
    inc: u32,
    table: u32,
    node: u32,
    ghost: bool,
    params: u16,
    /// Event inputs.
    events_in: u16,
    /// The lead: for a ghost, its last live lead.
    lead: u64,
}

/// One edge of the base plan, in summation order.
#[derive(Copy, Clone, Debug)]
struct BaseEdge {
    slot: u32,
    from: SrcKey,
    to: SinkKey,
    channels: u16,
    /// `None` for an edge split off by a retap while fading. It can only
    /// fade out.
    key: Option<EdgeKey>,
}

/// A snapshot of the latest published plan.
struct Base<N: Node> {
    id: PlanId,
    tables: Vec<Arc<[N]>>,
    nodes: Vec<BaseNode>,
    by_id: HashMap<NodeId, u32>,
    edges: Vec<BaseEdge>,
    edge_by_key: HashMap<EdgeKey, u32>,
    line_by_key: HashMap<LineKey, u32>,
    /// The slot of each event connection.
    event_by_key: HashMap<EventKey, u32>,
    /// The event inputs control feeds.
    fed: HashSet<(NodeId, u16)>,
}

// ===== what compiling hands to control =====

/// A node instance that [`Control::set_param`](crate::Control::set_param)
/// addresses.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
    pub(crate) params: u16,
    pub(crate) event_inputs: u16,
    /// The node's lead in the latest published plan.
    pub(crate) lead: u64,
}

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
    /// A line slot whose growth must complete before the edge sounds, or
    /// `NONE`. Until then the edge is silent and its fade does not advance.
    pub(crate) wait_line: u32,
}

/// A fresh delay line to store before publishing. The ring is zeroed, and its
/// length is a power of two.
#[derive(Debug)]
pub(crate) struct FreshLine {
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

/// The fresh slots control initialises before it publishes the plan.
///
/// No plan in flight refers to any of them, so control may write them
/// without coordination. The mailbox's Release publishes the writes.
#[derive(Debug, Default)]
pub(crate) struct Init {
    pub(crate) states: Vec<FreshState>,
    pub(crate) edges: Vec<FreshEdge>,
    pub(crate) lines: Vec<FreshLine>,
    pub(crate) event_slots: Vec<FreshEventSlot>,
}

/// A request a plan carries that is not yet confirmed.
#[derive(Copy, Clone, Debug)]
struct PendingRef {
    slot: u32,
    generation: u32,
    bound: u64,
}

/// What a plan's adoption confirms about an event-edge slot.
#[derive(Copy, Clone, Debug)]
struct EventRef {
    slot: u32,
    /// An attach request of this generation.
    attach: Option<u32>,
    /// The slot drains from this plan on.
    drain: bool,
}

/// What control keeps per plan in flight, to confirm requests when the plan
/// is adopted.
#[derive(Clone, Debug)]
pub(crate) struct Record {
    pub(crate) id: PlanId,
    edges: Vec<PendingRef>,
    events: Vec<EventRef>,
}

/// Slots whose last plan has returned.
#[derive(Clone, Debug, Default)]
pub(crate) struct Released {
    /// State slots whose state control must now drop.
    pub(crate) states: Vec<u32>,
    /// Line slots whose ring control must now drop.
    pub(crate) lines: Vec<u32>,
    /// Event-edge slots that may hold a ring control must now free.
    pub(crate) event_rings: Vec<u32>,
}

/// The book changes that a successful build implies.
struct Commit<N: Node> {
    base: Base<N>,
    fresh_slots: Vec<(u32, u32)>,
    edges: Vec<(u32, EdgeBook)>,
    fresh_edges: usize,
    lines: Vec<(u32, LineBook)>,
    fresh_lines: usize,
    bytes: u64,
    events: Vec<(u32, EventBook)>,
    fresh_events: usize,
    event_bytes: u64,
}

/// A compiled plan with everything needed to publish it. Hand it to
/// [`Book::commit`].
pub(crate) struct Build<N: Node> {
    plan: Box<Plan<N>>,
    init: Init,
    record: Record,
    commit: Commit<N>,
}

impl<N: Node> Build<N> {
    /// The plan's facts.
    pub(crate) fn info(&self) -> &PlanInfo {
        &self.plan.info
    }

    /// Makes the fresh states with [`Node::make_state`], in the order of the
    /// fresh-state list that [`Book::commit`] hands back in [`Init`].
    ///
    /// It reads only this build, so it changes nothing in the book or the
    /// engine. If `make_state` panics, the states made so far and the build
    /// are dropped while unwinding, on the calling (control) thread.
    pub(crate) fn make_states(&self, env: &Env) -> Vec<N::State> {
        let table = &self.plan.tables[0];
        self.init
            .states
            .iter()
            .map(|fs| table[fs.node as usize].make_state(env))
            .collect()
    }
}

// ===== the combined graph =====

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CKind {
    /// The node at this index of the description.
    New(u32),
    /// The base node at this index.
    Ghost(u32),
}

#[derive(Clone, Debug)]
struct CNode {
    kind: CKind,
    id: NodeId,
    slot: u32,
    inc: u32,
    fresh: bool,
    fade_on_insert: bool,
    ins: Vec<u16>,
    outs: Vec<u16>,
    latency: u32,
    params: u16,
    event_inputs: u16,
    event_outputs: u16,
    /// The lead: computed for the description's nodes, carried for ghosts.
    lead: u64,
    level: u32,
    alive: bool,
}

impl CNode {
    fn describe<N: Node>(node: &N, id: NodeId, kind: CKind) -> CNode {
        let ports = node.ports();
        let events = node.event_ports();
        CNode {
            kind,
            id,
            slot: NONE,
            inc: 0,
            fresh: true,
            fade_on_insert: node.fade_on_insert(),
            ins: ports.inputs.to_vec(),
            outs: ports.outputs.to_vec(),
            latency: node.latency(),
            params: node.param_count(),
            event_inputs: events.inputs,
            event_outputs: events.outputs,
            lead: 0,
            level: 0,
            alive: true,
        }
    }

    fn is_ghost(&self) -> bool {
        matches!(self.kind, CKind::Ghost(_))
    }

    /// Checks the caps on ports, channels, parameters and event ports.
    fn check(&self, cfg: &Config) -> Result<(), CompileError> {
        let max_ports = usize::from(cfg.max_ports_per_node);
        if self.ins.len() > max_ports || self.outs.len() > max_ports {
            return Err(CompileError::TooManyPorts(self.id));
        }
        for (p, &ch) in self.ins.iter().enumerate() {
            if ch > cfg.max_channels_per_port {
                return Err(CompileError::TooManyChannels(Endpoint::NodeInput(
                    PortRef::new(self.id, p as u16),
                )));
            }
        }
        for (p, &ch) in self.outs.iter().enumerate() {
            if ch > cfg.max_channels_per_port {
                return Err(CompileError::TooManyChannels(Endpoint::NodeOutput(
                    PortRef::new(self.id, p as u16),
                )));
            }
        }
        if self.params > cfg.max_params_per_node {
            return Err(CompileError::TooManyParams(self.id));
        }
        let max_events = cfg.max_event_ports_per_node;
        if !MUTANT_EVENT_CAP_UNCHECKED
            && (self.event_inputs > max_events || self.event_outputs > max_events)
        {
            return Err(CompileError::TooManyEventPorts(self.id));
        }
        Ok(())
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CFrom {
    Node { n: u32, port: u16 },
    App { channel: u16 },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CTo {
    Node { n: u32, port: u16 },
    App { channel: u16 },
}

/// What this plan does to an edge slot.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Act {
    /// Nothing new. Any unconfirmed request is repeated.
    Keep,
    /// A fresh slot. `fade` is the effective fade-in.
    Fresh { fade: bool },
    /// A new request under the next generation.
    Start(StartKind),
}

#[derive(Copy, Clone, Debug)]
struct CEdge {
    from: CFrom,
    to: CTo,
    channels: u16,
    slot: u32,
    key: Option<EdgeKey>,
    /// The steady tap this plan wants.
    tap: u32,
    /// The tap the slot may still be reading: the old tap of a retap.
    old_tap: u32,
    act: Act,
    /// Not from the description: fading out, or feeding a ghost.
    ghostish: bool,
    /// Summation order: the connection's index, or the number of connections
    /// plus the base edge's index.
    order: u32,
    alive: bool,
    fade_opt: bool,
    direct_ok: bool,
    wait_line: u32,
    /// The book entry after this plan.
    book: EdgeBook,
}

impl CEdge {
    fn new(
        from: CFrom,
        to: CTo,
        channels: u16,
        tap: u32,
        order: u32,
        fade_opt: bool,
        act: Act,
    ) -> CEdge {
        CEdge {
            from,
            to,
            channels,
            slot: NONE,
            key: None,
            tap,
            old_tap: tap,
            act,
            ghostish: false,
            order,
            alive: true,
            fade_opt,
            direct_ok: false,
            wait_line: NONE,
            book: EdgeBook::EMPTY,
        }
    }

    fn node_pair(&self) -> Option<(u32, u32)> {
        match (self.from, self.to) {
            (CFrom::Node { n: u, .. }, CTo::Node { n: v, .. }) => Some((u, v)),
            _ => None,
        }
    }
}

/// One event connection of the plan being compiled.
#[derive(Copy, Clone, Debug)]
struct PEvent {
    from_n: u32,
    from_port: u16,
    to_n: u32,
    to_port: u16,
    key: EventKey,
    slot: u32,
    tap: u32,
    fresh: bool,
    /// It delivers through a ring: delayed, draining, or detaching.
    through_ring: bool,
    /// The ring request this plan carries.
    req: Option<(u32, RingKind)>,
    /// The slot drains from this plan on, from an adoption not yet confirmed.
    drain: bool,
    /// The book entry after this plan.
    book: EventBook,
}

/// One mono delay line of the plan being compiled.
#[derive(Copy, Clone, Debug)]
struct PlanLine {
    key: LineKey,
    slot: u32,
    /// The ring length of a fresh line.
    len: u32,
    fresh: bool,
    /// A growth to carry: new, or repeated until confirmed.
    grow: Option<PendingGrow>,
    book: LineBook,
}

/// The result of [`Book::prepare`]: every check passed, and every decision
/// made. Nothing is allocated for the engine yet.
pub(crate) struct Prepared {
    nodes: Vec<CNode>,
    n_new: usize,
    edges: Vec<CEdge>,
    by_order: Vec<u32>,
    order: Vec<u32>,
    levels: u32,
    latency: u32,
    clamped: u32,
    cut: Vec<(PortRef, PortRef)>,
    kept: u32,
    fresh_slots: Vec<(u32, u32)>,
    fresh_edges: usize,
    lines: Vec<PlanLine>,
    fresh_lines: usize,
    line_refs: Vec<u32>,
    port_base: Vec<u32>,
    in_port_base: Vec<u32>,
    port_lines: Vec<u32>,
    app_region: u32,
    app_lined: Vec<bool>,
    by_out: Csr,
    by_in: Csr,
    in_kind: Vec<InKind>,
    feed_iv: Vec<u32>,
    out_iv: Vec<u32>,
    scratch_iv: Vec<u32>,
    iv_buf: Vec<u32>,
    buffer_count: u32,
    new_bytes: u64,
    grown: u32,
    growth_blocks: u32,
    ghosts: u32,
    ghost_edges: u32,
    events: Vec<PEvent>,
    /// Every feed of every event input, in description order: the
    /// destination node, its port, and the event connection or `NONE` for a
    /// control feed.
    ev_feeds: Vec<(u32, u16, u32)>,
    fresh_events: usize,
    event_ring_bytes: u64,
    ring_entries: u32,
    max_lead: u64,
}

// ===== small helpers =====

fn src_key(nodes: &[CNode], from: CFrom) -> SrcKey {
    match from {
        CFrom::Node { n, port } => SrcKey::Node {
            slot: nodes[n as usize].slot,
            port,
        },
        CFrom::App { channel } => SrcKey::App { channel },
    }
}

fn sink_key(nodes: &[CNode], to: CTo) -> SinkKey {
    match to {
        CTo::Node { n, port } => SinkKey::Node {
            slot: nodes[n as usize].slot,
            port,
        },
        CTo::App { channel } => SinkKey::App { channel },
    }
}

fn edge_key(nodes: &[CNode], from: CFrom, to: CTo, channels: u16, dups: &mut DupMap) -> EdgeKey {
    let f = src_key(nodes, from);
    let t = sink_key(nodes, to);
    let d = dups.entry((f, t, channels)).or_insert(0);
    let dup = *d;
    *d += 1;
    EdgeKey {
        from: f,
        to: t,
        channels,
        dup,
    }
}

/// The node ends of an edge, as combined-graph indices.
fn ends(from: CFrom, to: CTo) -> [Option<usize>; 2] {
    let a = match from {
        CFrom::Node { n, .. } => Some(n as usize),
        CFrom::App { .. } => None,
    };
    let b = match to {
        CTo::Node { n, .. } => Some(n as usize),
        CTo::App { .. } => None,
    };
    [a, b]
}

fn touches_fresh(nodes: &[CNode], from: CFrom, to: CTo) -> bool {
    ends(from, to).iter().flatten().any(|&n| nodes[n].fresh)
}

/// Whether every fresh end of the edge wants its new connections faded in.
fn insert_fade(nodes: &[CNode], from: CFrom, to: CTo) -> bool {
    ends(from, to)
        .iter()
        .flatten()
        .all(|&n| !nodes[n].fresh || nodes[n].fade_on_insert)
}

fn resolve_src(key: SrcKey, slot_cn: &HashMap<u32, u32>) -> Option<CFrom> {
    match key {
        SrcKey::Node { slot, port } => slot_cn.get(&slot).map(|&n| CFrom::Node { n, port }),
        SrcKey::App { channel } => Some(CFrom::App { channel }),
    }
}

fn resolve_sink(key: SinkKey, slot_cn: &HashMap<u32, u32>) -> Option<CTo> {
    match key {
        SinkKey::Node { slot, port } => slot_cn.get(&slot).map(|&n| CTo::Node { n, port }),
        SinkKey::App { channel } => Some(CTo::App { channel }),
    }
}

/// Whether both node ends still have the ports an old edge used, with the
/// same channel counts.
fn ports_match(nodes: &[CNode], from: CFrom, to: CTo, channels: u16) -> bool {
    let from_ok = match from {
        CFrom::Node { n, port } => nodes[n as usize].outs.get(usize::from(port)) == Some(&channels),
        CFrom::App { .. } => true,
    };
    let to_ok = match to {
        CTo::Node { n, port } => nodes[n as usize].ins.get(usize::from(port)) == Some(&channels),
        CTo::App { .. } => true,
    };
    from_ok && to_ok
}

/// The ring length for `hist` frames of history: a power of two that holds
/// the history plus one block.
fn ring_len(hist: u32, max_block: u32) -> u32 {
    let len = (u64::from(hist) + u64::from(max_block)).next_power_of_two();
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The blocks a copy of `copy` frames takes, at least one.
fn growth_blocks(copy: u32, max_block: u32) -> u32 {
    copy.div_ceil(max_block.max(1)).max(1)
}

fn zeros(len: u32) -> Box<[f32]> {
    vec![0.0_f32; len as usize].into_boxed_slice()
}

/// What a plan does with a continuing event connection whose slot's book
/// entry is `old`, at tap `tap` and engine frame `now`.
///
/// Returns the slot's book entry after this plan, and the ring request the
/// plan carries, if any:
/// - an attach not yet confirmed is repeated;
/// - a delay above 0 without a ring gets an attach under the next
///   generation;
/// - a delay of 0 with a ring drains, and gets a detach under the next
///   generation once the drain is known to be finished;
/// - a detach not yet confirmed is repeated.
fn step_event(old: EventBook, tap: u32, now: u64) -> (EventBook, Option<(u32, RingKind)>) {
    let mut b = old;
    b.tap = tap;
    if tap > 0 {
        b.drain = DrainState::Idle;
        b.max_tap = b.max_tap.max(tap);
    } else if b.ring && b.drain == DrainState::Idle {
        b.drain = DrainState::Waiting;
    }
    if let Some(RingPending::Attach(g)) = b.pending {
        return (b, Some((g, RingKind::Attach)));
    }
    if tap > 0 {
        if b.ring {
            return (b, None);
        }
        let g = b.generation.wrapping_add(1);
        b.generation = g;
        b.ring = true;
        b.pending = Some(RingPending::Attach(g));
        return (b, Some((g, RingKind::Attach)));
    }
    if b.ring {
        if let DrainState::Until(until) = b.drain
            && until <= now
        {
            let g = b.generation.wrapping_add(1);
            b.generation = g;
            b.ring = false;
            b.pending = Some(RingPending::Detach(g));
            b.drain = DrainState::Idle;
            b.max_tap = 0;
            return (b, Some((g, RingKind::Detach)));
        }
        return (b, None);
    }
    match b.pending {
        Some(RingPending::Detach(g)) => (b, Some((g, RingKind::Detach))),
        _ => (b, None),
    }
}

/// Kills every ghost that cannot be heard, and every edge that touches a dead
/// ghost.
///
/// A ghost is heard if it has a live edge to a node of the description or to
/// an application output, or a live edge to a ghost that is heard.
fn prune(nodes: &mut [CNode], edges: &mut [CEdge], n_new: usize) {
    let total = nodes.len();
    if total == n_new {
        return;
    }
    let mut audible = vec![false; total];
    let mut feeds: Vec<(u32, u32)> = Vec::new();
    for e in edges.iter().filter(|e| e.alive) {
        let CFrom::Node { n: u, .. } = e.from else {
            continue;
        };
        let u = u as usize;
        if u < n_new || !nodes[u].alive {
            continue;
        }
        match e.to {
            CTo::App { .. } => audible[u] = true,
            CTo::Node { n: v, .. } => {
                let v = v as usize;
                if v < n_new {
                    audible[u] = true;
                } else if nodes[v].alive {
                    feeds.push((v as u32, u as u32));
                }
            }
        }
    }
    let up = Csr::from_edges(total, &feeds);
    let mut stack: Vec<u32> = (n_new..total)
        .filter(|&g| audible[g])
        .map(|g| g as u32)
        .collect();
    while let Some(v) = stack.pop() {
        for &u in up.succ(v as usize) {
            if !audible[u as usize] {
                audible[u as usize] = true;
                stack.push(u);
            }
        }
    }
    for (i, x) in nodes.iter_mut().enumerate().skip(n_new) {
        if !audible[i] {
            x.alive = false;
        }
    }
    for e in edges.iter_mut().filter(|e| e.alive) {
        if ends(e.from, e.to)
            .iter()
            .flatten()
            .any(|&n| !nodes[n].alive)
        {
            e.alive = false;
        }
    }
}

/// Cuts every ghost edge that lies inside a strongly connected component of
/// the combined graph, whose edges are the live audio edges plus `extra`
/// (the event connections). Returns the cuts as (output port, input port).
fn cut_cycles(
    nodes: &[CNode],
    edges: &mut [CEdge],
    extra: &[(u32, u32)],
) -> Vec<(PortRef, PortRef)> {
    let mut pairs: Vec<(u32, u32)> = edges
        .iter()
        .filter(|e| e.alive)
        .filter_map(CEdge::node_pair)
        .collect();
    pairs.extend_from_slice(extra);
    let g = Csr::from_edges(nodes.len(), &pairs);
    let comp = topo::scc(&g);
    let mut cut = Vec::new();
    for e in edges.iter_mut().filter(|e| e.alive && e.ghostish) {
        if let (CFrom::Node { n: u, port: pu }, CTo::Node { n: v, port: pv }) = (e.from, e.to)
            && comp[u as usize] == comp[v as usize]
        {
            e.alive = false;
            cut.push((
                PortRef::new(nodes[u as usize].id, pu),
                PortRef::new(nodes[v as usize].id, pv),
            ));
        }
    }
    cut
}

/// The tables `build` reads while wiring edges.
struct Wiring<'a> {
    port_base: &'a [u32],
    port_lines: &'a [u32],
    app_region: u32,
    app_lined: &'a [bool],
    feed_iv: &'a [u32],
    iv_buf: &'a [u32],
}

impl Wiring<'_> {
    /// The start in `bufs` of the source's buffers.
    ///
    /// For a node, these are its output port's list, already pushed. For the
    /// application inputs, a fresh list of feed buffers is pushed.
    fn src_bufs(&self, e: &CEdge, out_start: &[u32], bufs: &mut Vec<u32>) -> u32 {
        match e.from {
            CFrom::Node { n, port } => {
                out_start[(self.port_base[n as usize] + u32::from(port)) as usize]
            }
            CFrom::App { channel } => {
                let s = bufs.len() as u32;
                let c = usize::from(channel);
                let feeds = &self.feed_iv[c..c + usize::from(e.channels)];
                bufs.extend(feeds.iter().map(|&iv| self.iv_buf[iv as usize]));
                s
            }
        }
    }

    /// The start in `line_refs` of the source's lines, or `NONE`.
    fn src_lines(&self, e: &CEdge) -> u32 {
        match e.from {
            CFrom::Node { n, port } => {
                self.port_lines[(self.port_base[n as usize] + u32::from(port)) as usize]
            }
            CFrom::App { channel } => {
                let c = usize::from(channel);
                let all = self.app_lined[c..c + usize::from(e.channels)]
                    .iter()
                    .all(|&l| l);
                if self.app_region != NONE && all {
                    self.app_region + u32::from(channel)
                } else {
                    NONE
                }
            }
        }
    }

    fn record(&self, e: &CEdge, out_start: &[u32], bufs: &mut Vec<u32>) -> Edge {
        Edge {
            channels: e.channels,
            src_bufs: self.src_bufs(e, out_start, bufs),
            src_lines: self.src_lines(e),
            tap: e.tap,
            slot: e.slot,
            dest: match e.to {
                CTo::App { channel } => u32::from(channel),
                CTo::Node { .. } => 0,
            },
        }
    }
}

// ===== the book =====

/// The control thread's record of the shared tables and the latest plan.
pub(crate) struct Book<N: Node> {
    cfg: Config,
    slots: Vec<SlotBook>,
    free_slots: Vec<u32>,
    edges: Vec<EdgeBook>,
    free_edges: Vec<u32>,
    lines: Vec<LineBook>,
    free_lines: Vec<u32>,
    delay_bytes: u64,
    events: Vec<EventBook>,
    free_events: Vec<u32>,
    event_delay_bytes: u64,
    base: Option<Base<N>>,
    next_id: u64,
}

impl<N: Node> Book<N> {
    /// The state slots of the latest published plan, ghosts included. Only
    /// the `free_before_pop` mutant uses it.
    pub(crate) fn base_slots(&self) -> Vec<u32> {
        self.base
            .as_ref()
            .map_or_else(Vec::new, |b| b.nodes.iter().map(|n| n.slot).collect())
    }
    /// An empty book, with every slot free, sized from `config`.
    pub(crate) fn new(config: &Config) -> Self {
        let slots = config.slot_capacity();
        let edges = config.edge_capacity();
        let lines = config.line_capacity();
        let events = config.event_slot_capacity();
        Book {
            cfg: config.clone(),
            slots: vec![SlotBook::default(); slots],
            free_slots: (0..slots as u32).rev().collect(),
            edges: vec![EdgeBook::EMPTY; edges],
            free_edges: (0..edges as u32).rev().collect(),
            lines: vec![LineBook::EMPTY; lines],
            free_lines: (0..lines as u32).rev().collect(),
            delay_bytes: 0,
            events: vec![EventBook::default(); events],
            free_events: (0..events as u32).rev().collect(),
            event_delay_bytes: 0,
            base: None,
            next_id: 1,
        }
    }

    /// The instance that `id` names in the latest published plan.
    pub(crate) fn resolve(&self, id: NodeId) -> Option<Target> {
        let base = self.base.as_ref()?;
        let &i = base.by_id.get(&id)?;
        let bn = &base.nodes[i as usize];
        Some(Target {
            slot: bn.slot,
            inc: bn.inc,
            params: bn.params,
            event_inputs: bn.events_in,
            lead: bn.lead,
        })
    }

    /// Whether control feeds event input `port` of node `id` in the latest
    /// published plan.
    pub(crate) fn fed_by_sends(&self, id: NodeId, port: u16) -> bool {
        self.base
            .as_ref()
            .is_some_and(|b| b.fed.contains(&(id, port)))
    }

    /// The latest published plan.
    pub(crate) fn latest(&self) -> Option<PlanId> {
        self.base.as_ref().map(|b| b.id)
    }

    /// Bytes of delay ring that exist anywhere: in slots, in plans in flight
    /// and in the return ring.
    pub(crate) fn delay_bytes(&self) -> u64 {
        self.delay_bytes
    }

    /// Bytes of event delay rings that exist anywhere: in slots, in plans in
    /// flight and in the return ring.
    pub(crate) fn event_delay_bytes(&self) -> u64 {
        self.event_delay_bytes
    }

    /// Runs every check on `desc` against the latest published plan, at
    /// engine frame `now`.
    ///
    /// Nothing changes, whatever the result.
    pub(crate) fn prepare(
        &self,
        desc: &Description<N>,
        now: u64,
    ) -> Result<Prepared, CompileError> {
        let cfg = &self.cfg;
        let n = desc.nodes.len();
        let m = desc.conns.len();
        let ne = desc.events.len();
        if n > cfg.max_nodes as usize {
            return Err(CompileError::TooManyNodes {
                count: n,
                cap: cfg.max_nodes,
            });
        }
        if m > cfg.max_connections as usize {
            return Err(CompileError::TooManyConnections {
                count: m,
                cap: cfg.max_connections,
            });
        }
        if !MUTANT_EVENT_CAP_UNCHECKED && ne > cfg.max_event_connections as usize {
            return Err(CompileError::TooManyEventConnections {
                count: ne,
                cap: cfg.max_event_connections,
            });
        }

        // 1. Nodes.
        let mut index: HashMap<NodeId, u32> = HashMap::with_capacity(n);
        let mut nodes: Vec<CNode> = Vec::with_capacity(n);
        for (i, entry) in desc.nodes.iter().enumerate() {
            if index.insert(entry.id, i as u32).is_some() {
                return Err(CompileError::DuplicateNode(entry.id));
            }
            let x = CNode::describe(&entry.node, entry.id, CKind::New(i as u32));
            x.check(cfg)?;
            nodes.push(x);
        }

        // 2. Connections.
        let mut conn_ch: Vec<u16> = Vec::with_capacity(m);
        let mut lat_edges: Vec<LatEdge> = Vec::with_capacity(m + ne);
        let mut node_pairs: Vec<(u32, u32)> = Vec::with_capacity(m + ne);
        for c in &desc.conns {
            let from = match c.from {
                Source::Node(p) => {
                    let u = *index
                        .get(&p.node)
                        .ok_or(CompileError::UnknownNode(p.node))?;
                    let ch = nodes[u as usize]
                        .outs
                        .get(usize::from(p.port))
                        .copied()
                        .ok_or(CompileError::NoSuchPort(Endpoint::NodeOutput(p)))?;
                    Some((u, ch))
                }
                Source::App(_) => None,
            };
            let to = match c.to {
                Sink::Node(p) => {
                    let v = *index
                        .get(&p.node)
                        .ok_or(CompileError::UnknownNode(p.node))?;
                    let ch = nodes[v as usize]
                        .ins
                        .get(usize::from(p.port))
                        .copied()
                        .ok_or(CompileError::NoSuchPort(Endpoint::NodeInput(p)))?;
                    Some((v, ch))
                }
                Sink::App(_) => None,
            };
            let channels = match (from, to) {
                (Some((_, a)), Some((_, b))) => {
                    if a != b {
                        return Err(CompileError::ChannelMismatch {
                            from: c.from.endpoint(),
                            to: c.to.endpoint(),
                            from_channels: a,
                            to_channels: b,
                        });
                    }
                    a
                }
                (Some((_, a)), None) => {
                    if let Sink::App(first) = c.to
                        && u32::from(first) + u32::from(a) > u32::from(cfg.output_channels)
                    {
                        return Err(CompileError::AppChannelOutOfRange(c.to.endpoint()));
                    }
                    a
                }
                (None, Some((_, b))) => {
                    if let Source::App(first) = c.from
                        && u32::from(first) + u32::from(b) > u32::from(cfg.input_channels)
                    {
                        return Err(CompileError::AppChannelOutOfRange(c.from.endpoint()));
                    }
                    b
                }
                (None, None) => return Err(CompileError::NoSuchPort(c.to.endpoint())),
            };
            if let (Some((u, _)), Some((v, _))) = (from, to) {
                node_pairs.push((u, v));
            }
            conn_ch.push(channels);
            lat_edges.push(LatEdge {
                from: from.map(|f| f.0),
                to: to.map(|t| t.0),
            });
        }

        // 2b. Event connections and control feeds, in description order.
        // Each event connection is a timing edge after the audio ones.
        let mut ev_conns: Vec<(u32, u16, u32, u16)> = Vec::new();
        let mut ev_feeds: Vec<(u32, u16, u32)> = Vec::with_capacity(ne);
        let mut fed: HashSet<(u32, u16)> = HashSet::new();
        for c in &desc.events {
            let to = c.to;
            match c.from {
                EventSource::Node(p) => {
                    let u = *index
                        .get(&p.node)
                        .ok_or(CompileError::UnknownNode(p.node))?;
                    if p.port >= nodes[u as usize].event_outputs {
                        return Err(CompileError::NoSuchPort(Endpoint::EventOutput(p)));
                    }
                    let v = *index
                        .get(&to.node)
                        .ok_or(CompileError::UnknownNode(to.node))?;
                    if to.port >= nodes[v as usize].event_inputs {
                        return Err(CompileError::NoSuchPort(Endpoint::EventInput(to)));
                    }
                    ev_feeds.push((v, to.port, ev_conns.len() as u32));
                    ev_conns.push((u, p.port, v, to.port));
                    if !MUTANT_EVENT_CYCLE_UNCHECKED {
                        node_pairs.push((u, v));
                    }
                    lat_edges.push(LatEdge {
                        from: Some(u),
                        to: Some(v),
                    });
                }
                EventSource::Sends => {
                    let v = *index
                        .get(&to.node)
                        .ok_or(CompileError::UnknownNode(to.node))?;
                    if to.port >= nodes[v as usize].event_inputs {
                        return Err(CompileError::NoSuchPort(Endpoint::SendFeed(to)));
                    }
                    if !fed.insert((v, to.port)) {
                        return Err(CompileError::DuplicateSendFeed(to));
                    }
                    ev_feeds.push((v, to.port, NONE));
                }
            }
        }
        let ev_pairs: Vec<(u32, u32)> = ev_conns.iter().map(|&(u, _, v, _)| (u, v)).collect();

        // 3. Initial parameters.
        for p in &desc.params {
            let u = *index.get(&p.id).ok_or(CompileError::UnknownNode(p.id))?;
            if p.index >= nodes[u as usize].params {
                return Err(CompileError::NoSuchParam {
                    node: p.id,
                    index: p.index,
                });
            }
        }

        // 4. Order and cycles, over audio and event connections.
        let graph = Csr::from_edges(n, &node_pairs);
        let new_order = match topo::kahn(&graph) {
            Ok(o) => o,
            Err(remaining) => {
                let cycle = topo::find_cycle(&graph, &remaining);
                return Err(CompileError::Cycle(
                    cycle.iter().map(|&v| nodes[v as usize].id).collect(),
                ));
            }
        };

        // 5. Delay compensation.
        let lat: Vec<u32> = nodes.iter().map(|x| x.latency).collect();
        let limits = Limits {
            max_delay: cfg.max_delay_frames,
            overflow: cfg.delay_overflow,
            fixed: cfg.fixed_latency,
        };
        let timing =
            latency::compute(&lat, &new_order, &lat_edges, limits).map_err(|e| match e {
                LatError::TooLong { edge, needed } => {
                    let to = if edge < m {
                        desc.conns[edge].to.endpoint()
                    } else {
                        let (_, _, v, port) = ev_conns[edge - m];
                        Endpoint::EventInput(PortRef::new(nodes[v as usize].id, port))
                    };
                    CompileError::DelayTooLong {
                        to,
                        needed,
                        max: cfg.max_delay_frames,
                    }
                }
                LatError::Fixed { needed } => CompileError::FixedLatencyExceeded {
                    needed,
                    fixed: cfg.fixed_latency.unwrap_or(0),
                },
            })?;

        // 5b. Leads: `L - t(v)` for a node that reaches an application output
        // through audio or event connections, and 0 for any other.
        let mut seeds = vec![false; n];
        for e in &lat_edges[..m] {
            if let (Some(u), None) = (e.from, e.to) {
                seeds[u as usize] = true;
            }
        }
        let reach = topo::reaching(&graph, &seeds);
        let mut max_lead = 0_u64;
        for (i, x) in nodes.iter_mut().enumerate() {
            x.lead = time::lead(timing.total, timing.arrival[i], reach[i]);
            max_lead = max_lead.max(x.lead);
        }

        // 6. Matching against the base.
        let base = self.base.as_ref();
        let base_nodes = base.map_or(0, |b| b.nodes.len());
        let base_edges = base.map_or(0, |b| b.edges.len());
        let mut kept_base = vec![false; base_nodes];
        let mut kept = 0_u32;
        if let Some(b) = base {
            for (i, entry) in desc.nodes.iter().enumerate() {
                let Some(&bi) = b.by_id.get(&entry.id) else {
                    continue;
                };
                let bn = &b.nodes[bi as usize];
                let old = &b.tables[bn.table as usize][bn.node as usize];
                if entry.node.compatible_with(old) {
                    let x = &mut nodes[i];
                    x.slot = bn.slot;
                    x.inc = bn.inc;
                    x.fresh = false;
                    kept_base[bi as usize] = true;
                    kept += 1;
                }
            }
        }
        let mut slot_cn: HashMap<u32, u32> = HashMap::with_capacity(n + base_nodes);
        for (i, x) in nodes.iter().enumerate() {
            if !x.fresh {
                slot_cn.insert(x.slot, i as u32);
            }
        }
        if let Some(b) = base {
            for (j, bn) in b.nodes.iter().enumerate() {
                if kept_base[j] || self.slots[bn.slot as usize].done {
                    continue;
                }
                let value = &b.tables[bn.table as usize][bn.node as usize];
                let mut x = CNode::describe(value, bn.id, CKind::Ghost(j as u32));
                x.slot = bn.slot;
                x.inc = bn.inc;
                x.fresh = false;
                x.lead = bn.lead;
                slot_cn.insert(bn.slot, nodes.len() as u32);
                nodes.push(x);
            }
        }

        // 7. The description's connections.
        let fade_on = cfg.fade_frames > 0;
        let mut edges: Vec<CEdge> = Vec::with_capacity(m + base_edges);
        let mut continued = vec![false; base_edges];
        let mut dups: DupMap = HashMap::with_capacity(m);
        for (i, c) in desc.conns.iter().enumerate() {
            let from = match c.from {
                Source::Node(p) => CFrom::Node {
                    n: index[&p.node],
                    port: p.port,
                },
                Source::App(channel) => CFrom::App { channel },
            };
            let to = match c.to {
                Sink::Node(p) => CTo::Node {
                    n: index[&p.node],
                    port: p.port,
                },
                Sink::App(channel) => CTo::App { channel },
            };
            let channels = conn_ch[i];
            let tap = timing.taps[i];
            let wants_fade = fade_on && c.opts.fade && insert_fade(&nodes, from, to);
            let mut edge = CEdge::new(
                from,
                to,
                channels,
                tap,
                i as u32,
                c.opts.fade,
                Act::Fresh { fade: wants_fade },
            );
            edge.direct_ok = !wants_fade && tap == 0;
            if touches_fresh(&nodes, from, to) {
                // Keyed after slots are allocated.
                edges.push(edge);
                continue;
            }
            let key = edge_key(&nodes, from, to, channels, &mut dups);
            edge.key = Some(key);
            let found = base.and_then(|b| {
                b.edge_by_key
                    .get(&key)
                    .map(|&bei| (bei, b.edges[bei as usize].slot))
            });
            let Some((bei, slot)) = found else {
                edges.push(edge);
                continue;
            };
            continued[bei as usize] = true;
            let e = self.edges[slot as usize];
            let settled = e.settled(now);
            let split = if e.last == Last::Out {
                tap != e.tap
            } else {
                tap != e.tap && e.last == Last::In && !settled
            };
            if split {
                if e.last == Last::Out || e.fade {
                    let act = if e.last == Last::Out {
                        Act::Keep
                    } else {
                        Act::Start(StartKind::Out)
                    };
                    let mut old =
                        CEdge::new(from, to, channels, e.tap, m as u32 + bei, e.fade, act);
                    old.slot = slot;
                    old.ghostish = true;
                    edges.push(old);
                }
                edges.push(edge);
                continue;
            }
            edge.slot = slot;
            edge.old_tap = e.tap;
            edge.act = if e.last == Last::Out {
                Act::Start(StartKind::In)
            } else if tap == e.tap {
                Act::Keep
            } else {
                Act::Start(StartKind::Retap)
            };
            edge.direct_ok = edge.act == Act::Keep && settled && e.last != Last::Out && tap == 0;
            edges.push(edge);
        }

        // 8. Ghost edges: base edges that do not continue.
        if let Some(b) = base {
            for (bei, be) in b.edges.iter().enumerate() {
                if continued[bei] {
                    continue;
                }
                let (Some(from), Some(to)) = (
                    resolve_src(be.from, &slot_cn),
                    resolve_sink(be.to, &slot_cn),
                ) else {
                    continue;
                };
                if !ports_match(&nodes, from, to, be.channels) {
                    continue;
                }
                let e = self.edges[be.slot as usize];
                if e.last == Last::Out && e.settled(now) {
                    continue;
                }
                let to_ghost = matches!(to, CTo::Node { n, .. } if nodes[n as usize].is_ghost());
                let act = if to_ghost || e.last == Last::Out {
                    Act::Keep
                } else if e.fade {
                    Act::Start(StartKind::Out)
                } else {
                    continue;
                };
                let mut g = CEdge::new(from, to, be.channels, e.tap, (m + bei) as u32, e.fade, act);
                g.slot = be.slot;
                g.key = be.key;
                g.ghostish = true;
                edges.push(g);
            }
        }

        // 9. Audibility, cuts, audibility again.
        prune(&mut nodes, &mut edges, n);
        let cut = cut_cycles(&nodes, &mut edges, &ev_pairs);
        if !cut.is_empty() {
            prune(&mut nodes, &mut edges, n);
        }

        // 10. Fading capacity and free slots.
        let ghosts = nodes[n..].iter().filter(|x| x.alive).count();
        let ghost_edges = edges.iter().filter(|e| e.alive && e.ghostish).count();
        let fresh_nodes = nodes[..n].iter().filter(|x| x.fresh).count();
        let is_fresh = |e: &CEdge| e.alive && matches!(e.act, Act::Fresh { .. });
        let fresh_edges = edges.iter().filter(|e| is_fresh(e)).count();
        if ghosts > cfg.max_fading_nodes as usize
            || ghost_edges > cfg.max_fading_connections as usize
            || fresh_nodes > self.free_slots.len()
            || fresh_edges > self.free_edges.len()
        {
            return Err(CompileError::FadeCapacity {
                nodes: ghosts as u32,
                connections: ghost_edges as u32,
            });
        }

        // 11. Slots for fresh nodes and edges, then the remaining keys.
        let mut fresh_slots: Vec<(u32, u32)> = Vec::with_capacity(fresh_nodes);
        for x in nodes[..n].iter_mut().filter(|x| x.fresh) {
            let slot = self.free_slots[self.free_slots.len() - 1 - fresh_slots.len()];
            let inc = self.slots[slot as usize].inc.wrapping_add(1);
            x.slot = slot;
            x.inc = inc;
            fresh_slots.push((slot, inc));
        }
        for (k, e) in edges.iter_mut().filter(|e| is_fresh(e)).enumerate() {
            e.slot = self.free_edges[self.free_edges.len() - 1 - k];
        }
        for e in edges.iter_mut().filter(|e| !e.ghostish && e.key.is_none()) {
            e.key = Some(edge_key(&nodes, e.from, e.to, e.channels, &mut dups));
        }

        // 12. Levels of the combined graph, event connections included.
        let total = nodes.len();
        let mut pairs: Vec<(u32, u32)> = edges
            .iter()
            .filter(|e| e.alive)
            .filter_map(CEdge::node_pair)
            .collect();
        pairs.extend_from_slice(&ev_pairs);
        let combined = Csr::from_edges(total, &pairs);
        let corder = topo::kahn(&combined)
            .expect("leyline: internal error: the combined graph has a cycle after the cuts");
        let lv = topo::levels(&combined, &corder);
        for (x, &l) in nodes.iter_mut().zip(&lv) {
            x.level = l;
        }
        let mut order: Vec<u32> = (0..total as u32)
            .filter(|&i| nodes[i as usize].alive)
            .collect();
        order.sort_by_key(|&i| (nodes[i as usize].level, i));
        let levels = order.last().map_or(0, |&i| nodes[i as usize].level + 1);

        // Ports, numbered globally, and edges grouped by port in summation
        // order.
        let mut port_base = Vec::with_capacity(total + 1);
        let mut in_port_base = Vec::with_capacity(total + 1);
        {
            let (mut o, mut i) = (0_u32, 0_u32);
            for x in &nodes {
                port_base.push(o);
                in_port_base.push(i);
                o += x.outs.len() as u32;
                i += x.ins.len() as u32;
            }
            port_base.push(o);
            in_port_base.push(i);
        }
        let out_ports = port_base[total] as usize;
        let in_ports = in_port_base[total] as usize;
        let mut by_order: Vec<u32> = (0..edges.len() as u32)
            .filter(|&i| edges[i as usize].alive)
            .collect();
        by_order.sort_by_key(|&i| edges[i as usize].order);
        let mut out_pairs = Vec::new();
        let mut in_pairs = Vec::new();
        let mut app_edges = Vec::new();
        for &ei in &by_order {
            let e = &edges[ei as usize];
            match e.from {
                CFrom::Node { n, port } => {
                    out_pairs.push((port_base[n as usize] + u32::from(port), ei));
                }
                CFrom::App { .. } => app_edges.push(ei),
            }
            if let CTo::Node { n, port } = e.to {
                in_pairs.push((in_port_base[n as usize] + u32::from(port), ei));
            }
        }
        let by_out = Csr::from_edges(out_ports, &out_pairs);
        let by_in = Csr::from_edges(in_ports, &in_pairs);

        // 13. Delay lines.
        let empty: HashMap<LineKey, u32> = HashMap::new();
        let line_by_key = base.map_or(&empty, |b| &b.line_by_key);
        let mut plan_lines: Vec<PlanLine> = Vec::new();
        let mut port_group: Vec<Option<(u32, u32)>> = vec![None; out_ports];
        let mut port_wait: Vec<(u32, u32)> = vec![(NONE, 0); out_ports];
        for &cn in &order {
            let x = &nodes[cn as usize];
            for (p, &channels) in x.outs.iter().enumerate() {
                if channels == 0 {
                    continue;
                }
                let gp = port_base[cn as usize] as usize + p;
                let readers = by_out.succ(gp);
                if readers.is_empty() {
                    continue;
                }
                let port = p as u16;
                let keys: Vec<LineKey> = (0..channels)
                    .map(|channel| LineKey {
                        src: LineSrc::Node { slot: x.slot, port },
                        channel,
                    })
                    .collect();
                let existing: Vec<Option<u32>> =
                    keys.iter().map(|k| line_by_key.get(k).copied()).collect();
                let reader_hist = readers
                    .iter()
                    .map(|&ei| {
                        let e = &edges[ei as usize];
                        e.tap.max(e.old_tap)
                    })
                    .max()
                    .unwrap_or(0);
                if cfg.history_frames == 0
                    && reader_hist == 0
                    && existing.iter().all(Option::is_none)
                {
                    continue;
                }
                port_group[gp] = Some((plan_lines.len() as u32, u32::from(channels)));
                port_wait[gp] = self.size_group(&keys, &existing, reader_hist, &mut plan_lines);
            }
        }
        let ic = usize::from(cfg.input_channels);
        let mut app_lined = vec![false; ic];
        let mut app_hist = 0_u32;
        for &ei in &app_edges {
            let e = &edges[ei as usize];
            let CFrom::App { channel } = e.from else {
                continue;
            };
            let range = usize::from(channel)..usize::from(channel) + usize::from(e.channels);
            let has_existing = range.clone().any(|ch| {
                line_by_key.contains_key(&LineKey {
                    src: LineSrc::App,
                    channel: ch as u16,
                })
            });
            let h = e.tap.max(e.old_tap);
            if cfg.history_frames > 0 || h > 0 || has_existing {
                app_lined[range].fill(true);
                app_hist = app_hist.max(h);
            }
        }
        let app_keys: Vec<LineKey> = app_lined
            .iter()
            .enumerate()
            .filter(|&(_, &l)| l)
            .map(|(ch, _)| LineKey {
                src: LineSrc::App,
                channel: ch as u16,
            })
            .collect();
        let mut app_first = NONE;
        let mut app_wait = (NONE, 0);
        if !app_keys.is_empty() {
            let existing: Vec<Option<u32>> = app_keys
                .iter()
                .map(|k| line_by_key.get(k).copied())
                .collect();
            app_first = plan_lines.len() as u32;
            app_wait = self.size_group(&app_keys, &existing, app_hist, &mut plan_lines);
        }

        let fresh_lines = plan_lines.iter().filter(|l| l.fresh).count();
        if plan_lines.len() > cfg.max_delay_lines as usize || fresh_lines > self.free_lines.len() {
            return Err(CompileError::TooManyDelayLines {
                count: plan_lines.len(),
                cap: cfg.max_delay_lines,
            });
        }
        let new_frames: u64 = plan_lines
            .iter()
            .map(|l| {
                if l.fresh {
                    u64::from(l.len)
                } else {
                    l.grow.map_or(0, |g| u64::from(g.len))
                }
            })
            .sum();
        let new_bytes = new_frames * SAMPLE_BYTES;
        let needed = self.delay_bytes + new_bytes;
        if needed > cfg.max_delay_bytes {
            return Err(CompileError::DelayMemory {
                needed,
                max: cfg.max_delay_bytes,
            });
        }

        // 13b. Event-edge slots and rings.
        let ring_entries = cfg.delayed_events_per_connection.max(1).next_power_of_two();
        let ring_bytes = cfg.event_ring_bytes(core::mem::size_of::<N::Event>());
        let no_events: HashMap<EventKey, u32> = HashMap::new();
        let event_by_key = base.map_or(&no_events, |b| &b.event_by_key);
        let mut ev_dups: HashMap<EventKey, u32> = HashMap::with_capacity(ev_conns.len());
        let mut events: Vec<PEvent> = Vec::with_capacity(ev_conns.len());
        let mut fresh_events = 0_usize;
        let mut event_ring_bytes = 0_u64;
        for (j, &(u, from_port, v, to_port)) in ev_conns.iter().enumerate() {
            let tap = timing.taps[m + j];
            let (nu, nv) = (&nodes[u as usize], &nodes[v as usize]);
            let mut key = EventKey {
                from_slot: nu.slot,
                from_port,
                to_slot: nv.slot,
                to_port,
                dup: 0,
            };
            let count = ev_dups.entry(key).or_insert(0);
            key.dup = *count;
            *count += 1;
            let old = if nu.fresh || nv.fresh {
                None
            } else {
                event_by_key.get(&key).copied()
            };
            let (slot, fresh, book, req) = match old {
                Some(slot) => {
                    let (book, req) = step_event(self.events[slot as usize], tap, now);
                    (slot, false, book, req)
                }
                None => {
                    let book = EventBook {
                        tap,
                        ring: tap > 0,
                        max_tap: tap,
                        ..EventBook::default()
                    };
                    (NONE, true, book, None)
                }
            };
            if fresh {
                fresh_events += 1;
            }
            if (fresh && tap > 0) || matches!(req, Some((_, RingKind::Attach))) {
                event_ring_bytes += ring_bytes;
            }
            let detaching = matches!(book.pending, Some(RingPending::Detach(_)));
            events.push(PEvent {
                from_n: u,
                from_port,
                to_n: v,
                to_port,
                key,
                slot,
                tap,
                fresh,
                through_ring: book.ring || detaching,
                req,
                drain: book.drain == DrainState::Waiting,
                book,
            });
        }
        if fresh_events > self.free_events.len() {
            return Err(CompileError::EventSlotsBusy);
        }
        let needed = self.event_delay_bytes + event_ring_bytes;
        if !MUTANT_EVENT_RING_CAP_UNCHECKED && needed > cfg.max_event_delay_bytes {
            return Err(CompileError::EventDelayMemory {
                needed,
                max: cfg.max_event_delay_bytes,
            });
        }
        for (k, e) in events.iter_mut().filter(|e| e.fresh).enumerate() {
            e.slot = self.free_events[self.free_events.len() - 1 - k];
        }

        for (k, l) in plan_lines.iter_mut().filter(|l| l.fresh).enumerate() {
            l.slot = self.free_lines[self.free_lines.len() - 1 - k];
        }
        let mut line_refs: Vec<u32> = Vec::new();
        let mut port_lines = vec![NONE; out_ports];
        for (gp, g) in port_group.iter().enumerate() {
            if let Some((first, count)) = *g {
                port_lines[gp] = line_refs.len() as u32;
                let group = &plan_lines[first as usize..(first + count) as usize];
                line_refs.extend(group.iter().map(|l| l.slot));
            }
        }
        let mut app_region = NONE;
        if app_first != NONE {
            app_region = line_refs.len() as u32;
            let start = line_refs.len();
            line_refs.resize(start + ic, NONE);
            let group = &plan_lines[app_first as usize..app_first as usize + app_keys.len()];
            for l in group {
                line_refs[start + usize::from(l.key.channel)] = l.slot;
            }
        }
        let grown = plan_lines.iter().filter(|l| l.grow.is_some()).count() as u32;
        let max_growth = plan_lines
            .iter()
            .filter_map(|l| l.grow)
            .map(|g| growth_blocks(g.copy, cfg.max_block))
            .max()
            .unwrap_or(0);

        // 14. Waits and book entries for every edge.
        let block = u64::from(cfg.max_block);
        let fade = u64::from(cfg.fade_frames);
        for e in edges.iter_mut().filter(|e| e.alive) {
            let needs_wait =
                e.tap > 0 && matches!(e.act, Act::Fresh { .. } | Act::Start(StartKind::Retap));
            let (wait, blocks) = if needs_wait {
                match e.from {
                    CFrom::Node { n, port } => {
                        port_wait[(port_base[n as usize] + u32::from(port)) as usize]
                    }
                    CFrom::App { .. } => app_wait,
                }
            } else {
                (NONE, 0)
            };
            e.wait_line = wait;
            let wait_frames = if wait == NONE {
                0
            } else {
                u64::from(blocks) * block
            };
            e.book = match e.act {
                Act::Fresh { fade: f } => {
                    let bound = (if f { fade } else { 0 }) + wait_frames;
                    EdgeBook {
                        live: true,
                        refs: 0,
                        tap: e.tap,
                        fade: e.fade_opt,
                        generation: 0,
                        last: if f { Last::In } else { Last::Steady },
                        pending: (bound > 0 || wait != NONE).then_some(Pending {
                            generation: 0,
                            kind: None,
                            tap: e.tap,
                            wait_line: wait,
                            bound,
                        }),
                        busy_until: 0,
                    }
                }
                Act::Start(kind) => {
                    let old = self.edges[e.slot as usize];
                    let generation = old.generation.wrapping_add(1);
                    let (last, tap, bound) = match kind {
                        StartKind::In => (Last::In, old.tap, fade),
                        StartKind::Out => (Last::Out, old.tap, fade),
                        StartKind::Retap => (Last::Retap, e.tap, 3 * fade + wait_frames),
                    };
                    EdgeBook {
                        tap,
                        fade: e.fade_opt,
                        generation,
                        last,
                        pending: Some(Pending {
                            generation,
                            kind: Some(kind),
                            tap,
                            wait_line: wait,
                            bound,
                        }),
                        ..old
                    }
                }
                Act::Keep => EdgeBook {
                    fade: e.fade_opt,
                    ..self.edges[e.slot as usize]
                },
            };
        }

        // 15. Input port kinds.
        let mut in_kind = vec![InKind::Silent; in_ports];
        for (gip, kind) in in_kind.iter_mut().enumerate() {
            *kind = match by_in.succ(gip) {
                [] => InKind::Silent,
                [only] if !edges[*only as usize].ghostish && edges[*only as usize].direct_ok => {
                    InKind::Direct
                }
                _ => InKind::Mix,
            };
        }

        // 16. Buffers by liveness. Feeds are level 0, node level l is l + 1.
        let mut intervals: Vec<Interval> = Vec::new();
        let mut feed_iv = vec![NONE; ic];
        {
            let mut feed_end: Vec<Option<u32>> = vec![None; ic];
            for &ei in &app_edges {
                let e = &edges[ei as usize];
                let CFrom::App { channel } = e.from else {
                    continue;
                };
                let end = match e.to {
                    CTo::Node { n, .. } => nodes[n as usize].level + 1,
                    CTo::App { .. } => 0,
                };
                let c = usize::from(channel);
                for fe in &mut feed_end[c..c + usize::from(e.channels)] {
                    *fe = Some(fe.map_or(end, |x| x.max(end)));
                }
            }
            for (ch, end) in feed_end.iter().enumerate() {
                if let Some(end) = *end {
                    feed_iv[ch] = intervals.len() as u32;
                    intervals.push(Interval { def: 0, end });
                }
            }
        }
        let mut out_iv = vec![NONE; out_ports];
        let mut scratch_iv = vec![NONE; in_ports];
        for &cn in &order {
            let x = &nodes[cn as usize];
            let lv = x.level + 1;
            for (p, &ch) in x.outs.iter().enumerate() {
                let gp = port_base[cn as usize] as usize + p;
                let end = by_out
                    .succ(gp)
                    .iter()
                    .fold(lv, |acc, &ei| match edges[ei as usize].to {
                        CTo::Node { n, .. } => acc.max(nodes[n as usize].level + 1),
                        CTo::App { .. } => acc,
                    });
                out_iv[gp] = intervals.len() as u32;
                intervals.extend(std::iter::repeat_n(
                    Interval { def: lv, end },
                    usize::from(ch),
                ));
            }
            for (p, &ch) in x.ins.iter().enumerate() {
                let gip = in_port_base[cn as usize] as usize + p;
                if in_kind[gip] == InKind::Mix {
                    scratch_iv[gip] = intervals.len() as u32;
                    intervals.extend(std::iter::repeat_n(
                        Interval { def: lv, end: lv },
                        usize::from(ch),
                    ));
                }
            }
        }
        let (iv_buf, buffer_count) = buffers::assign(&intervals, 1);

        Ok(Prepared {
            nodes,
            n_new: n,
            edges,
            by_order,
            order,
            levels,
            latency: timing.latency,
            clamped: timing.clamped,
            cut,
            kept,
            fresh_slots,
            fresh_edges,
            lines: plan_lines,
            fresh_lines,
            line_refs,
            port_base,
            in_port_base,
            port_lines,
            app_region,
            app_lined,
            by_out,
            by_in,
            in_kind,
            feed_iv,
            out_iv,
            scratch_iv,
            iv_buf,
            buffer_count,
            new_bytes,
            grown,
            growth_blocks: max_growth,
            ghosts: ghosts as u32,
            ghost_edges: ghost_edges as u32,
            events,
            ev_feeds,
            fresh_events,
            event_ring_bytes,
            ring_entries,
            max_lead,
        })
    }

    /// Sizes one group of lines that share a ring length: the channels of one
    /// source port, or the application inputs.
    ///
    /// **Ring length.** The group gets the largest of:
    /// - the length its history needs: taps, old taps, earlier taps and the
    ///   configured history;
    /// - the length its existing lines already have.
    ///
    /// **Lines**
    /// - An existing line that is shorter gets a growth request under its
    ///   next generation.
    /// - An existing line whose earlier growth is unconfirmed carries that
    ///   growth again.
    /// - Fresh lines start at the group's length.
    ///
    /// Returns the growing line with the longest copy, which is the one
    /// edges should wait for, and its block count.
    fn size_group(
        &self,
        keys: &[LineKey],
        existing: &[Option<u32>],
        reader_hist: u32,
        out: &mut Vec<PlanLine>,
    ) -> (u32, u32) {
        let block = self.cfg.max_block;
        let mut hist = self.cfg.history_frames.max(reader_hist);
        for &s in existing.iter().flatten() {
            hist = hist.max(self.lines[s as usize].max_tap);
        }
        let required = ring_len(hist, block);
        let cur = existing
            .iter()
            .flatten()
            .map(|&s| self.lines[s as usize].have())
            .max()
            .unwrap_or(0);
        let target = required.max(cur);
        let (mut wait, mut wait_copy, mut blocks) = (NONE, 0_u32, 0_u32);
        for (key, ex) in keys.iter().zip(existing) {
            match *ex {
                Some(s) => {
                    let lb = self.lines[s as usize];
                    let have = lb.have();
                    let mut book = lb;
                    book.max_tap = book.max_tap.max(hist);
                    let grow = if have < target {
                        let g = PendingGrow {
                            generation: lb.generation.wrapping_add(1),
                            len: target,
                            copy: have.min(hist),
                        };
                        book.generation = g.generation;
                        book.pending = Some(g);
                        Some(g)
                    } else {
                        lb.pending
                    };
                    if let Some(g) = grow {
                        let b = growth_blocks(g.copy, block);
                        if wait == NONE || g.copy > wait_copy {
                            wait = s;
                            wait_copy = g.copy;
                            blocks = b;
                        }
                    }
                    out.push(PlanLine {
                        key: *key,
                        slot: s,
                        len: target,
                        fresh: false,
                        grow,
                        book,
                    });
                }
                None => out.push(PlanLine {
                    key: *key,
                    slot: NONE,
                    len: target,
                    fresh: true,
                    grow: None,
                    book: LineBook {
                        live: true,
                        refs: 0,
                        len: target,
                        max_tap: hist,
                        generation: 0,
                        pending: None,
                    },
                }),
            }
        }
        (wait, blocks)
    }

    /// Builds the plan from a successful [`prepare`](Self::prepare), taking
    /// the node values out of `desc`.
    ///
    /// It allocates the arenas and the rings, including the ring each attach
    /// request carries, and it runs `Plan::validate`, so a bug in the
    /// compiler panics here, on the control thread. Call it with the same,
    /// unchanged book that prepared.
    pub(crate) fn build(&self, p: Prepared, desc: Description<N>, when: When) -> Build<N> {
        let cfg = &self.cfg;
        let id = PlanId::new(self.next_id);
        let Prepared {
            nodes,
            n_new,
            edges,
            by_order,
            order,
            levels: level_count,
            latency,
            clamped,
            cut,
            kept,
            fresh_slots,
            fresh_edges: fresh_edge_count,
            lines,
            fresh_lines: fresh_line_count,
            line_refs,
            port_base,
            in_port_base,
            port_lines,
            app_region,
            app_lined,
            by_out,
            by_in,
            in_kind,
            feed_iv,
            out_iv,
            scratch_iv,
            iv_buf,
            buffer_count,
            new_bytes,
            grown,
            growth_blocks: growth,
            ghosts,
            ghost_edges,
            events,
            ev_feeds,
            fresh_events: fresh_event_count,
            event_ring_bytes,
            ring_entries,
            max_lead,
        } = p;

        // Fresh parameter values, before the node values move.
        let mut fresh_states: Vec<FreshState> = Vec::new();
        let mut fresh_of: Vec<Option<usize>> = vec![None; n_new];
        for x in nodes[..n_new].iter().filter(|x| x.fresh) {
            let CKind::New(i) = x.kind else { continue };
            let node = &desc.nodes[i as usize].node;
            fresh_of[i as usize] = Some(fresh_states.len());
            fresh_states.push(FreshState {
                slot: x.slot,
                inc: x.inc,
                node: i,
                params: (0..x.params).map(|k| node.param_default(k)).collect(),
            });
        }
        if !desc.params.is_empty() {
            let pos: HashMap<NodeId, usize> = desc
                .nodes
                .iter()
                .enumerate()
                .map(|(i, e)| (e.id, i))
                .collect();
            for ip in &desc.params {
                if let Some(&i) = pos.get(&ip.id)
                    && let Some(fi) = fresh_of[i]
                {
                    fresh_states[fi].params[usize::from(ip.index)] = ip.value;
                }
            }
        }

        // Node tables: this description's, then those ghosts come from.
        let values: Vec<N> = desc.nodes.into_iter().map(|e| e.node).collect();
        let mut tables: Vec<Arc<[N]>> = vec![Arc::from(values)];
        let mut table_of: Vec<u32> = vec![NONE; self.base.as_ref().map_or(0, |b| b.tables.len())];
        let place =
            |x: &CNode, tables: &mut Vec<Arc<[N]>>, table_of: &mut Vec<u32>| -> (u32, u32) {
                match x.kind {
                    CKind::New(i) => (0, i),
                    CKind::Ghost(j) => {
                        let b = self
                            .base
                            .as_ref()
                            .expect("leyline: internal error: a ghost without a base");
                        let bn = &b.nodes[j as usize];
                        let t = bn.table as usize;
                        if table_of[t] == NONE {
                            table_of[t] = tables.len() as u32;
                            tables.push(b.tables[t].clone());
                        }
                        (table_of[t], bn.node)
                    }
                }
            };

        let wiring = Wiring {
            port_base: &port_base,
            port_lines: &port_lines,
            app_region,
            app_lined: &app_lined,
            feed_iv: &feed_iv,
            iv_buf: &iv_buf,
        };
        let silent = 0_u32;
        let mut bufs: Vec<u32> = Vec::new();
        let mut out_start = vec![NONE; port_base[nodes.len()] as usize];

        let mut feeds = Vec::new();
        for (ch, &fi) in feed_iv.iter().enumerate() {
            if fi == NONE {
                continue;
            }
            let line = if app_region != NONE && app_lined[ch] {
                app_region + ch as u32
            } else {
                NONE
            };
            feeds.push(AppFeed {
                channel: ch as u16,
                buf: iv_buf[fi as usize],
                line,
            });
        }

        // Event ports, numbered in run order, with their feeds and regions.
        let m_out = u64::from(cfg.max_events_per_output);
        let mut ein_base = vec![NONE; nodes.len()];
        let mut eout_base = vec![NONE; nodes.len()];
        let (mut n_ein, mut n_eout) = (0_usize, 0_usize);
        for &cn in &order {
            let x = &nodes[cn as usize];
            ein_base[cn as usize] = n_ein as u32;
            eout_base[cn as usize] = n_eout as u32;
            n_ein += usize::from(x.event_inputs);
            n_eout += usize::from(x.event_outputs);
        }
        let mut in_feeds: Vec<Vec<u32>> = vec![Vec::new(); n_ein];
        let mut feed_pos = vec![0_u32; events.len()];
        for &(v, port, j) in &ev_feeds {
            let g = (ein_base[v as usize] + u32::from(port)) as usize;
            if j != NONE {
                feed_pos[j as usize] = in_feeds[g].len() as u32;
            }
            in_feeds[g].push(j);
        }
        let mut out_of: Vec<Vec<u32>> = vec![Vec::new(); n_eout];
        for (j, e) in events.iter().enumerate() {
            let g = (eout_base[e.from_n as usize] + u32::from(e.from_port)) as usize;
            out_of[g].push(j as u32);
        }
        let direct_ok = |e: &PEvent| e.tap == 0 && !e.through_ring && e.req.is_none();
        let through = |j: u32| j == NONE || events[j as usize].through_ring;
        let mut arena = EventArena::default();
        let mut ev_ins: Vec<EventInPort> = Vec::with_capacity(n_ein);
        let mut ev_outs: Vec<EventOutPort> = Vec::with_capacity(n_eout);
        let mut ev_feed_list: Vec<EventFeed> = Vec::with_capacity(ev_feeds.len());
        let mut ev_out_edges: Vec<u32> = Vec::with_capacity(events.len());
        let mut op_ev: Vec<(Span, Span)> = Vec::with_capacity(order.len());
        for &cn in &order {
            let x = &nodes[cn as usize];
            let out_first = ev_outs.len();
            for p in 0..x.event_outputs {
                let edges_of = &out_of[(eout_base[cn as usize] + u32::from(p)) as usize];
                let es = ev_out_edges.len();
                ev_out_edges.extend_from_slice(edges_of);
                ev_outs.push(EventOutPort {
                    region: arena.take(m_out),
                    edges: Span::new(es, edges_of.len()),
                });
            }
            let in_first = ev_ins.len();
            for p in 0..x.event_inputs {
                let feeds = &in_feeds[(ein_base[cn as usize] + u32::from(p)) as usize];
                let node_feeds = feeds.iter().filter(|&&j| !through(j)).count();
                let waiting = feeds.iter().any(|&j| through(j));
                let kind = match feeds.as_slice() {
                    [] => EventInKind::Unfed,
                    [j] if *j != NONE && direct_ok(&events[*j as usize]) => EventInKind::Direct,
                    _ => EventInKind::Mixed,
                };
                let room = buffers::event_input_room(
                    node_feeds,
                    waiting,
                    cfg.max_events_per_output,
                    cfg.max_events_per_input,
                    cfg.seek_queue_len,
                );
                let fs = ev_feed_list.len();
                for &j in feeds {
                    let slot = events.get(j as usize).map_or(NONE, |e| e.slot);
                    ev_feed_list.push(EventFeed { edge: j, slot });
                }
                ev_ins.push(EventInPort {
                    kind,
                    region: arena.take(room),
                    feeds: Span::new(fs, feeds.len()),
                });
            }
            let ins = Span::new(in_first, usize::from(x.event_inputs));
            let outs = Span::new(out_first, usize::from(x.event_outputs));
            op_ev.push((ins, outs));
        }
        let mut event_edges: Vec<EventEdge> = Vec::with_capacity(events.len());
        for (e, &feed) in events.iter().zip(&feed_pos) {
            event_edges.push(EventEdge {
                slot: e.slot,
                tap: e.tap,
                ring: e.through_ring,
                from: eout_base[e.from_n as usize] + u32::from(e.from_port),
                to: ein_base[e.to_n as usize] + u32::from(e.to_port),
                feed,
            });
        }
        let arena_len = arena.total();
        let event_arena = Box::<[EventIn<N::Event>]>::new_uninit_slice(arena_len);
        let item_bytes = core::mem::size_of::<EventIn<N::Event>>() as u64;

        let mut ops: Vec<Op> = Vec::with_capacity(order.len());
        let mut level_starts: Vec<u32> = Vec::with_capacity(level_count as usize);
        let mut in_ports: Vec<InPort> = Vec::new();
        let mut out_ports: Vec<OutPort> = Vec::new();
        let mut plan_edges: Vec<Edge> = Vec::new();
        let mut watches: Vec<Watch> = Vec::new();
        let mut base_nodes: Vec<BaseNode> = Vec::with_capacity(order.len());
        for (oi, &cn) in order.iter().enumerate() {
            let x = &nodes[cn as usize];
            while level_starts.len() <= x.level as usize {
                level_starts.push(oi as u32);
            }
            let (table, node) = place(x, &mut tables, &mut table_of);

            let out_first = out_ports.len();
            for (pi, &ch) in x.outs.iter().enumerate() {
                let gp = port_base[cn as usize] as usize + pi;
                let s = bufs.len() as u32;
                let first = out_iv[gp];
                bufs.extend((0..u32::from(ch)).map(|c| iv_buf[(first + c) as usize]));
                out_start[gp] = s;
                out_ports.push(OutPort {
                    channels: ch,
                    bufs: s,
                    lines: port_lines[gp],
                });
            }

            let in_first = in_ports.len();
            for (pi, &ch) in x.ins.iter().enumerate() {
                let gip = in_port_base[cn as usize] as usize + pi;
                let readers = by_in.succ(gip);
                let port = match in_kind[gip] {
                    InKind::Silent => {
                        let s = bufs.len() as u32;
                        bufs.extend(std::iter::repeat_n(silent, usize::from(ch)));
                        InPort {
                            channels: ch,
                            kind: InKind::Silent,
                            bufs: s,
                            edges: Span::EMPTY,
                        }
                    }
                    InKind::Direct => {
                        let e = &edges[readers[0] as usize];
                        InPort {
                            channels: ch,
                            kind: InKind::Direct,
                            bufs: wiring.src_bufs(e, &out_start, &mut bufs),
                            edges: Span::EMPTY,
                        }
                    }
                    InKind::Mix => {
                        let s = bufs.len() as u32;
                        let first = scratch_iv[gip];
                        bufs.extend((0..u32::from(ch)).map(|c| iv_buf[(first + c) as usize]));
                        let es = plan_edges.len();
                        for &ei in readers {
                            let rec = wiring.record(&edges[ei as usize], &out_start, &mut bufs);
                            plan_edges.push(rec);
                        }
                        InPort {
                            channels: ch,
                            kind: InKind::Mix,
                            bufs: s,
                            edges: Span::new(es, readers.len()),
                        }
                    }
                };
                in_ports.push(port);
            }

            let app_first = plan_edges.len();
            let watch_first = watches.len();
            for pi in 0..x.outs.len() {
                let gp = port_base[cn as usize] as usize + pi;
                for &ei in by_out.succ(gp) {
                    let e = &edges[ei as usize];
                    if matches!(e.to, CTo::App { .. }) {
                        let rec = wiring.record(e, &out_start, &mut bufs);
                        plan_edges.push(rec);
                    }
                }
            }
            if x.is_ghost() {
                for pi in 0..x.outs.len() {
                    let gp = port_base[cn as usize] as usize + pi;
                    for &ei in by_out.succ(gp) {
                        let e = &edges[ei as usize];
                        watches.push(match e.to {
                            CTo::Node { n, .. } if nodes[n as usize].is_ghost() => {
                                Watch::Ghost(nodes[n as usize].slot)
                            }
                            _ => Watch::Edge(e.slot),
                        });
                    }
                }
            }

            let (event_ins, event_outs) = op_ev[oi];
            ops.push(Op {
                table,
                node,
                slot: x.slot,
                level: x.level,
                inputs: Span::new(in_first, x.ins.len()),
                outputs: Span::new(out_first, x.outs.len()),
                app_out: Span::new(app_first, plan_edges.len() - app_first),
                watch: Span::new(watch_first, watches.len() - watch_first),
                ghost: x.is_ghost(),
                event_inputs: x.event_inputs,
                event_outputs: x.event_outputs,
                params: x.params,
                lead: x.lead,
                event_ins,
                event_outs,
            });
            base_nodes.push(BaseNode {
                id: x.id,
                slot: x.slot,
                inc: x.inc,
                table,
                node,
                ghost: x.is_ghost(),
                params: x.params,
                events_in: x.event_inputs,
                lead: x.lead,
            });
        }

        // Edge requests, fresh edges, records and the base's edges.
        let mut starts: Vec<EdgeStart> = Vec::new();
        let mut pending: Vec<PendingRef> = Vec::new();
        let mut edge_slots: Vec<u32> = Vec::with_capacity(by_order.len());
        let mut edge_updates: Vec<(u32, EdgeBook)> = Vec::with_capacity(by_order.len());
        let mut fresh_edges: Vec<FreshEdge> = Vec::with_capacity(fresh_edge_count);
        let mut base_edges: Vec<BaseEdge> = Vec::with_capacity(by_order.len());
        let mut edge_by_key: HashMap<EdgeKey, u32> = HashMap::with_capacity(by_order.len());
        for &ei in &by_order {
            let e = &edges[ei as usize];
            edge_slots.push(e.slot);
            edge_updates.push((e.slot, e.book));
            if let Some(pd) = e.book.pending {
                pending.push(PendingRef {
                    slot: e.slot,
                    generation: pd.generation,
                    bound: pd.bound,
                });
                if let Some(kind) = pd.kind {
                    starts.push(EdgeStart {
                        slot: e.slot,
                        generation: pd.generation,
                        kind,
                        tap: pd.tap,
                        wait_line: pd.wait_line,
                    });
                }
            }
            if let Act::Fresh { fade } = e.act {
                fresh_edges.push(FreshEdge {
                    slot: e.slot,
                    fade: Fade::fresh(fade, cfg.fade_frames),
                    tap: e.tap,
                    wait_line: e.wait_line,
                });
            }
            if let Some(key) = e.key {
                edge_by_key.insert(key, base_edges.len() as u32);
            }
            base_edges.push(BaseEdge {
                slot: e.slot,
                from: src_key(&nodes, e.from),
                to: sink_key(&nodes, e.to),
                channels: e.channels,
                key: e.key,
            });
        }

        // Event-edge slots: fresh slots, ring requests with the rings attach
        // requests carry, records and keys.
        let mut event_refs: Vec<u32> = Vec::with_capacity(events.len());
        let mut event_updates: Vec<(u32, EventBook)> = Vec::with_capacity(events.len());
        let mut fresh_event_slots: Vec<FreshEventSlot> = Vec::with_capacity(fresh_event_count);
        let mut event_rings: Vec<EventRingReq<N::Event>> = Vec::new();
        let mut event_records: Vec<EventRef> = Vec::new();
        let mut event_by_key: HashMap<EventKey, u32> = HashMap::with_capacity(events.len());
        for e in &events {
            event_refs.push(e.slot);
            event_updates.push((e.slot, e.book));
            event_by_key.insert(e.key, e.slot);
            if e.fresh {
                let entries = if e.through_ring { ring_entries } else { 0 };
                fresh_event_slots.push(FreshEventSlot {
                    slot: e.slot,
                    tap: e.tap,
                    ring_entries: entries,
                });
            }
            if let Some((generation, kind)) = e.req {
                // An attach brings its own ring, allocated here on the
                // control thread. It is freed with the plan if the request
                // never applies.
                let ring =
                    (kind == RingKind::Attach).then(|| EventRing::new(ring_entries as usize));
                event_rings.push(EventRingReq {
                    slot: e.slot,
                    generation,
                    kind,
                    entries: ring_entries,
                    ring,
                });
            }
            let attach = match e.req {
                Some((g, RingKind::Attach)) => Some(g),
                _ => None,
            };
            if attach.is_some() || e.drain {
                event_records.push(EventRef {
                    slot: e.slot,
                    attach,
                    drain: e.drain,
                });
            }
        }
        #[cfg(leyline_mutant = "event_ring_attach_relaxed")]
        crate::mailbox::ATTACH_PENDING.store(
            event_rings.iter().any(|r| r.kind == RingKind::Attach),
            std::sync::atomic::Ordering::Relaxed,
        );
        let rings_used = events.iter().filter(|e| e.through_ring).count() as u32;
        let mut send_feeds = 0_u32;
        let mut fed: HashSet<(NodeId, u16)> = HashSet::new();
        for &(v, port, j) in &ev_feeds {
            if j == NONE {
                send_feeds += 1;
                fed.insert((nodes[v as usize].id, port));
            }
        }

        // Lines: fresh rings, grown rings and the base's lines.
        let mut line_slots: Vec<u32> = Vec::with_capacity(lines.len());
        let mut line_updates: Vec<(u32, LineBook)> = Vec::with_capacity(lines.len());
        let mut fresh_lines: Vec<FreshLine> = Vec::with_capacity(fresh_line_count);
        let mut grows: Vec<LineGrow> = Vec::new();
        let mut line_by_key: HashMap<LineKey, u32> = HashMap::with_capacity(lines.len());
        for l in &lines {
            line_slots.push(l.slot);
            line_updates.push((l.slot, l.book));
            line_by_key.insert(l.key, l.slot);
            if l.fresh {
                fresh_lines.push(FreshLine {
                    slot: l.slot,
                    ring: zeros(l.len),
                });
            } else if let Some(g) = l.grow {
                grows.push(LineGrow {
                    line: l.slot,
                    generation: g.generation,
                    ring: Some(zeros(g.len)),
                    copy: g.copy,
                });
            }
        }

        let mut slot_refs: Vec<SlotRef> = base_nodes
            .iter()
            .map(|b| SlotRef {
                slot: b.slot,
                inc: b.inc,
            })
            .collect();
        slot_refs.sort_unstable();
        let mut op_index: Vec<OpIndex> = base_nodes
            .iter()
            .enumerate()
            .map(|(i, b)| OpIndex {
                slot: b.slot,
                inc: b.inc,
                op: i as u32,
            })
            .collect();
        op_index.sort_unstable_by_key(|o| (o.slot, o.inc));
        let by_id: HashMap<NodeId, u32> = base_nodes
            .iter()
            .enumerate()
            .filter(|(_, b)| !b.ghost)
            .map(|(i, b)| (b.id, i as u32))
            .collect();

        let info = PlanInfo {
            id,
            when,
            latency,
            levels: level_count,
            nodes: n_new as u32,
            buffers: buffer_count,
            delay_lines: lines.len() as u32,
            delay_bytes: self.delay_bytes + new_bytes,
            kept_states: kept,
            fresh_states: fresh_slots.len() as u32,
            fading_nodes: ghosts,
            fading_connections: ghost_edges,
            cut_connections: cut.len() as u32,
            cut_edges: cut,
            clamped_delays: clamped,
            grown_lines: grown,
            growth_blocks: growth,
            event_connections: events.len() as u32,
            ring_event_connections: rings_used,
            send_feeds,
            max_lead,
            event_bytes: arena_len as u64 * item_bytes,
            event_delay_bytes: self.event_delay_bytes + event_ring_bytes,
        };
        let stride = cfg.max_block as usize;
        let plan = Plan {
            id,
            when,
            tables: tables.clone().into_boxed_slice(),
            ops: ops.into(),
            levels: level_starts.into(),
            in_ports: in_ports.into(),
            out_ports: out_ports.into(),
            edges: plan_edges.into(),
            watches: watches.into(),
            bufs: bufs.into(),
            line_refs: line_refs.into(),
            feeds: feeds.into(),
            starts: starts.into(),
            grows: grows.into(),
            refs: Refs {
                slots: slot_refs.into(),
                edges: edge_slots.into(),
                lines: line_slots.into(),
            },
            event_ins: ev_ins.into(),
            event_outs: ev_outs.into(),
            event_edges: event_edges.into(),
            event_feeds: ev_feed_list.into(),
            event_out_edges: ev_out_edges.into(),
            event_rings: event_rings.into(),
            event_refs: event_refs.into(),
            op_index: op_index.into(),
            event_arena,
            silent_buf: silent,
            buffer_count,
            stride,
            arena: vec![0.0_f32; buffer_count as usize * stride].into(),
            info,
        };
        if let Err(why) = plan.validate() {
            panic!("leyline: internal error: compiled an invalid plan: {why}");
        }

        Build {
            plan: Box::new(plan),
            init: Init {
                states: fresh_states,
                edges: fresh_edges,
                lines: fresh_lines,
                event_slots: fresh_event_slots,
            },
            record: Record {
                id,
                edges: pending,
                events: event_records,
            },
            commit: Commit {
                base: Base {
                    id,
                    tables,
                    nodes: base_nodes,
                    by_id,
                    edges: base_edges,
                    edge_by_key,
                    line_by_key,
                    event_by_key,
                    fed,
                },
                fresh_slots,
                edges: edge_updates,
                fresh_edges: fresh_edge_count,
                lines: line_updates,
                fresh_lines: fresh_line_count,
                bytes: new_bytes,
                events: event_updates,
                fresh_events: fresh_event_count,
                event_bytes: event_ring_bytes,
            },
        }
    }

    /// Records a build as the latest published plan. Call it just before
    /// publishing, after [`Build::make_states`] has succeeded.
    ///
    /// It takes the fresh slots off the free lists, counts one reference from
    /// the plan on every slot it uses, and returns what control needs:
    /// - the plan to publish;
    /// - the fresh slots to initialise first;
    /// - the record to keep until the plan is adopted or displaced.
    pub(crate) fn commit(&mut self, build: Build<N>) -> (Box<Plan<N>>, Init, Record) {
        let Build {
            plan,
            init,
            record,
            commit,
        } = build;
        let k = commit.fresh_slots.len();
        debug_assert!(
            self.free_slots
                .iter()
                .rev()
                .zip(&commit.fresh_slots)
                .all(|(&a, &(b, _))| a == b),
            "the book changed between prepare and commit"
        );
        self.free_slots.truncate(self.free_slots.len() - k);
        for &(slot, inc) in &commit.fresh_slots {
            let s = &mut self.slots[slot as usize];
            s.inc = inc;
            s.live = true;
            s.done = false;
        }
        self.free_edges
            .truncate(self.free_edges.len() - commit.fresh_edges);
        for &(slot, book) in &commit.edges {
            let e = &mut self.edges[slot as usize];
            let refs = e.refs;
            *e = EdgeBook { refs, ..book };
        }
        self.free_lines
            .truncate(self.free_lines.len() - commit.fresh_lines);
        for &(slot, book) in &commit.lines {
            let l = &mut self.lines[slot as usize];
            let refs = l.refs;
            *l = LineBook { refs, ..book };
        }
        self.free_events
            .truncate(self.free_events.len() - commit.fresh_events);
        for &(slot, book) in &commit.events {
            let e = &mut self.events[slot as usize];
            let refs = e.refs;
            *e = EventBook { refs, ..book };
        }
        for r in plan.refs.slots.iter() {
            self.slots[r.slot as usize].refs += 1;
        }
        for &e in plan.refs.edges.iter() {
            self.edges[e as usize].refs += 1;
        }
        for &l in plan.refs.lines.iter() {
            self.lines[l as usize].refs += 1;
        }
        for &e in plan.event_refs.iter() {
            self.events[e as usize].refs += 1;
        }
        self.delay_bytes += commit.bytes;
        self.event_delay_bytes += commit.event_bytes;
        self.next_id += 1;
        self.base = Some(commit.base);
        (plan, init, record)
    }

    /// Drops one plan's references, for a plan that has returned or been
    /// displaced. `events` is the plan's event-edge slots.
    ///
    /// Returns the slots that no plan refers to any more. Control drops their
    /// states and rings before it compiles again.
    pub(crate) fn release(&mut self, refs: &Refs, events: &[u32]) -> Released {
        let mut out = Released::default();
        for r in refs.slots.iter() {
            let s = &mut self.slots[r.slot as usize];
            s.refs -= 1;
            if s.refs == 0 {
                if !s.done {
                    out.states.push(r.slot);
                }
                s.live = false;
                self.free_slots.push(r.slot);
            }
        }
        for &slot in refs.edges.iter() {
            let e = &mut self.edges[slot as usize];
            e.refs -= 1;
            if e.refs == 0 {
                e.live = false;
                self.free_edges.push(slot);
            }
        }
        for &slot in refs.lines.iter() {
            let l = &mut self.lines[slot as usize];
            l.refs -= 1;
            if l.refs == 0 {
                l.live = false;
                l.pending = None;
                self.free_lines.push(slot);
                out.lines.push(slot);
            }
        }
        for &slot in events {
            let e = &mut self.events[slot as usize];
            e.refs = if MUTANT_EVENT_SLOT_EARLY {
                e.refs.saturating_sub(1)
            } else {
                e.refs - 1
            };
            if e.refs == 0 || MUTANT_EVENT_SLOT_EARLY {
                if e.ring || e.pending.is_some() {
                    out.event_rings.push(slot);
                }
                *e = EventBook::default();
                self.free_events.push(slot);
            }
        }
        out
    }

    /// The plan of `record` was adopted at engine frame `frame`.
    ///
    /// - Each edge request it carried is now known to be finished by
    ///   `frame + bound`.
    /// - Each event ring it attaches is now in its slot.
    /// - Each event ring that drains from it is empty by `frame` plus the
    ///   longest delay the ring served plus one block.
    pub(crate) fn on_adopted(&mut self, record: &Record, frame: u64) {
        for r in &record.edges {
            let e = &mut self.edges[r.slot as usize];
            if let Some(pd) = e.pending
                && pd.generation == r.generation
            {
                e.pending = None;
                e.busy_until = e.busy_until.max(frame.saturating_add(r.bound));
            }
        }
        let block = u64::from(self.cfg.max_block);
        for r in &record.events {
            let e = &mut self.events[r.slot as usize];
            if let Some(g) = r.attach
                && e.pending == Some(RingPending::Attach(g))
            {
                e.pending = None;
            }
            if r.drain && e.drain == DrainState::Waiting {
                let until = frame.saturating_add(u64::from(e.max_tap));
                e.drain = DrainState::Until(until.saturating_add(block));
            }
        }
    }

    /// The audio thread handed back a ring of event-edge slot `slot`, under
    /// request `generation`: detached by it, or displaced by an attach of
    /// that generation. A detach of that generation is now confirmed.
    ///
    /// The ring's bytes are freed separately, with
    /// [`event_ring_freed`](Self::event_ring_freed).
    pub(crate) fn on_event_ring_back(&mut self, slot: u32, generation: u32) {
        let e = &mut self.events[slot as usize];
        if e.pending == Some(RingPending::Detach(generation)) {
            e.pending = None;
        }
    }

    /// An event ring of `bytes` bytes was freed on the control thread.
    pub(crate) fn event_ring_freed(&mut self, bytes: u64) {
        self.event_delay_bytes = self.event_delay_bytes.saturating_sub(bytes);
    }

    /// Audio reported the ghost in `slot` released. It will never touch that
    /// state again.
    ///
    /// Returns whether control should drop the state now. It returns `false`
    /// for a repeated report.
    pub(crate) fn on_ghost_done(&mut self, slot: u32) -> bool {
        let s = &mut self.slots[slot as usize];
        if s.live && !s.done {
            s.done = true;
            true
        } else {
            false
        }
    }

    /// Audio completed growth `generation` of `line`, which now has a ring of `len`
    /// frames.
    pub(crate) fn on_line_grown(&mut self, line: u32, generation: u32, len: u32) {
        let l = &mut self.lines[line as usize];
        l.len = l.len.max(len);
        if let Some(p) = l.pending
            && p.generation <= generation
        {
            l.pending = None;
        }
    }

    /// A ring of `frames` samples was freed on the control thread.
    pub(crate) fn ring_freed(&mut self, frames: usize) {
        self.delay_bytes = self
            .delay_bytes
            .saturating_sub(frames as u64 * SAMPLE_BYTES);
    }
}

#[cfg(all(test, not(loom), not(miri)))] // no unsafe code here, and too slow under Miri
mod tests {
    use super::*;
    use crate::config::DelayOverflow;
    use crate::desc::ConnectOptions;
    use crate::node::{EventPorts, Ports};
    use crate::process::Process;
    use crate::time::Time;

    #[derive(Clone)]
    struct T {
        ins: &'static [u16],
        outs: &'static [u16],
        lat: u32,
        kind: u8,
        ev_in: u16,
        ev_out: u16,
    }

    const SRC: T = T {
        ins: &[],
        outs: &[1],
        lat: 0,
        kind: 0,
        ev_in: 0,
        ev_out: 0,
    };
    const FX: T = T {
        ins: &[1],
        outs: &[1],
        lat: 0,
        kind: 1,
        ev_in: 0,
        ev_out: 0,
    };
    /// Events in and out, no audio.
    const SEQ: T = T {
        ins: &[],
        outs: &[],
        lat: 0,
        kind: 2,
        ev_in: 1,
        ev_out: 1,
    };
    /// Events in, audio out.
    const SYNTH: T = T {
        ins: &[],
        outs: &[1],
        lat: 0,
        kind: 3,
        ev_in: 1,
        ev_out: 0,
    };
    /// Audio and events in, audio out.
    const MIX: T = T {
        ins: &[1],
        outs: &[1],
        lat: 0,
        kind: 4,
        ev_in: 1,
        ev_out: 0,
    };
    /// Audio and events in and out.
    const PROC: T = T {
        ins: &[1],
        outs: &[1],
        lat: 0,
        kind: 5,
        ev_in: 1,
        ev_out: 1,
    };

    fn src_lat(lat: u32) -> T {
        T { lat, ..SRC }
    }

    fn fx_lat(lat: u32) -> T {
        T { lat, ..FX }
    }

    impl Node for T {
        type State = ();
        type Event = ();
        fn ports(&self) -> Ports<'_> {
            Ports::new(self.ins, self.outs)
        }
        fn event_ports(&self) -> EventPorts {
            EventPorts::new(self.ev_in, self.ev_out)
        }
        fn latency(&self) -> u32 {
            self.lat
        }
        fn param_count(&self) -> u16 {
            1
        }
        fn compatible_with(&self, older: &Self) -> bool {
            self.kind == older.kind
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), cx: &mut Process<'_>) {
            let mut outs = cx.outputs();
            for mut o in outs.iter_mut() {
                o.fill(0.0);
            }
        }
    }

    fn id(n: u128) -> NodeId {
        NodeId(n)
    }

    fn book() -> Book<T> {
        Book::new(&Config::new(48_000, 128))
    }

    fn book_with(cfg: Config) -> Book<T> {
        Book::new(&cfg)
    }

    fn publish(book: &mut Book<T>, desc: Description<T>, now: u64) -> (Box<Plan<T>>, Init, Record) {
        let prepared = book.prepare(&desc, now).expect("compiles");
        let build = book.build(prepared, desc, When::Asap);
        book.commit(build)
    }

    fn chain() -> Description<T> {
        let mut d = Description::new();
        d.add(id(1), SRC)
            .add(id(2), FX)
            .add(id(3), FX)
            .connect(id(1).port(0), id(2).port(0))
            .connect(id(2).port(0), id(3).port(0))
            .connect_output(id(3).port(0), 0);
        d
    }

    fn lead_of(b: &Book<T>, n: u128) -> Option<u64> {
        b.resolve(id(n)).map(|t| t.lead)
    }

    /// Event input `port` of node `n`'s op in `plan`.
    fn event_in<'p>(plan: &'p Plan<T>, b: &Book<T>, n: u128, port: u16) -> &'p EventInPort {
        let slot = b.resolve(id(n)).expect("a live node").slot;
        let op = plan
            .ops
            .iter()
            .find(|o| o.slot == slot && !o.ghost)
            .expect("an op");
        &plan.event_ins[op.event_ins.start as usize + usize::from(port)]
    }

    /// A ring request as plain data: slot, generation, kind, entries and the
    /// capacity of the ring it carries.
    type ReqView = (u32, u32, RingKind, u32, Option<usize>);

    /// The ring requests of `plan`.
    fn reqs(plan: &Plan<T>) -> Vec<ReqView> {
        plan.event_rings
            .iter()
            .map(|r| {
                let ring = r.ring.as_ref().map(|g| g.capacity());
                (r.slot, r.generation, r.kind, r.entries, ring)
            })
            .collect()
    }

    #[test]
    fn a_chain_compiles_into_levels_and_buffers() {
        let mut b = book();
        let (plan, init, _) = publish(&mut b, chain(), 0);
        assert_eq!(plan.info.levels, 3);
        assert_eq!(plan.info.fresh_states, 3);
        assert_eq!(init.states.len(), 3);
        assert_eq!(init.edges.len(), 3);
        assert_eq!(plan.info.buffers, 4, "fading edges mix through scratch");
        assert!(plan.in_ports.iter().all(|p| p.kind == InKind::Mix));
        assert_eq!(b.resolve(id(2)).map(|t| t.params), Some(1));
        assert!(plan.ops.iter().all(|o| o.params == 1));
    }

    #[test]
    fn a_settled_republish_keeps_states_and_reads_directly() {
        let mut b = book();
        let (p1, _, r1) = publish(&mut b, chain(), 0);
        b.on_adopted(&r1, 0);
        let (p2, init, _) = publish(&mut b, chain(), 10_000);
        assert_eq!(p2.info.kept_states, 3);
        assert_eq!(p2.info.fresh_states, 0);
        assert!(init.states.is_empty() && init.edges.is_empty());
        assert_eq!(p1.refs.slots, p2.refs.slots, "same slots, same states");
        assert!(p2.in_ports.iter().all(|p| p.kind == InKind::Direct));
        assert_eq!(p2.info.buffers, 3);
        assert!(p2.starts.is_empty());
    }

    #[test]
    fn errors_are_typed_and_change_nothing() {
        let b = book();
        let mut d = Description::new();
        d.add(id(1), FX)
            .add(id(2), FX)
            .connect(id(1).port(0), id(2).port(0))
            .connect(id(2).port(0), id(1).port(0));
        assert_eq!(
            b.prepare(&d, 0).err(),
            Some(CompileError::Cycle(vec![id(1), id(2)]))
        );

        let mut d = Description::new();
        d.add(id(1), FX).add(id(1), FX);
        assert_eq!(
            b.prepare(&d, 0).err(),
            Some(CompileError::DuplicateNode(id(1)))
        );

        let mut d = Description::new();
        d.add(id(1), SRC).connect(id(1).port(0), id(9).port(0));
        assert_eq!(
            b.prepare(&d, 0).err(),
            Some(CompileError::UnknownNode(id(9)))
        );

        let mut d = Description::new();
        d.add(id(1), SRC).connect_output(id(1).port(0), 2);
        assert!(matches!(
            b.prepare(&d, 0).err(),
            Some(CompileError::AppChannelOutOfRange(_))
        ));
        assert!(b.latest().is_none());
    }

    #[test]
    fn delays_align_paths() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), src_lat(64))
            .add(id(2), SRC)
            .add(id(3), FX)
            .connect(id(1).port(0), id(3).port(0))
            .connect(id(2).port(0), id(3).port(0))
            .connect_output(id(3).port(0), 0);
        let (plan, init, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.latency, 64);
        assert_eq!(plan.info.delay_lines, 1);
        assert_eq!(init.lines.len(), 1);
        assert_eq!(init.lines[0].ring.len(), 256);
        let delayed: Vec<&Edge> = plan.edges.iter().filter(|e| e.tap == 64).collect();
        assert_eq!(delayed.len(), 1);
        assert_ne!(delayed[0].src_lines, NONE);
    }

    fn delay_desc(lat: u32) -> Description<T> {
        let mut d = Description::new();
        d.add(id(1), src_lat(lat))
            .add(id(2), SRC)
            .add(id(3), FX)
            .connect(id(1).port(0), id(3).port(0))
            .connect(id(2).port(0), id(3).port(0))
            .connect_output(id(3).port(0), 0);
        d
    }

    #[test]
    fn a_longer_delay_grows_in_bounded_blocks() {
        let mut b = book();
        let (_, init, r1) = publish(&mut b, delay_desc(10), 0);
        let line = init.lines[0].slot;
        b.on_adopted(&r1, 0);
        let (plan, _, _) = publish(&mut b, delay_desc(1_000), 10_000);
        assert_eq!(plan.info.grown_lines, 1);
        // The old ring is 256 frames; the copy is min(256, 1000) = 256
        // frames, which is 2 blocks of 128.
        assert_eq!(plan.info.growth_blocks, 2);
        assert!(plan.info.growth_blocks <= Config::new(48_000, 128).worst_case_growth_blocks());
        assert_eq!(plan.grows[0].copy, 256);
        assert_eq!(plan.grows[0].ring.as_ref().map(|r| r.len()), Some(2_048));
        let retap = plan
            .starts
            .iter()
            .find(|s| s.kind == StartKind::Retap)
            .expect("a retap");
        assert_eq!(retap.tap, 1_000);
        assert_eq!(retap.wait_line, line);
    }

    #[test]
    fn a_removed_node_becomes_a_ghost() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), SRC).connect_output(id(1).port(0), 0);
        publish(&mut b, d, 0);
        let (plan, _, _) = publish(&mut b, Description::new(), 0);
        assert_eq!(plan.info.fading_nodes, 1);
        assert_eq!(plan.info.fading_connections, 1);
        assert!(plan.ops[0].ghost);
        assert_eq!(plan.ops[0].watch.len, 1);
        assert_eq!(plan.starts[0].kind, StartKind::Out);
        assert!(b.resolve(id(1)).is_none(), "a ghost cannot be addressed");
    }

    #[test]
    fn ghost_edges_that_close_a_cycle_are_cut() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), FX)
            .add(id(2), FX)
            .connect(id(1).port(0), id(2).port(0));
        publish(&mut b, d, 0);
        let mut d = Description::new();
        d.add(id(1), FX)
            .add(id(2), FX)
            .connect(id(2).port(0), id(1).port(0));
        let (plan, _, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.cut_connections, 1);
        assert_eq!(plan.info.cut_edges, vec![(id(1).port(0), id(2).port(0))]);
        assert_eq!(plan.info.fading_connections, 0);
    }

    #[test]
    fn a_ghost_edge_that_closes_a_cycle_with_events_is_cut() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), PROC)
            .add(id(2), PROC)
            .connect(id(1).port(0), id(2).port(0))
            .connect_output(id(2).port(0), 0);
        publish(&mut b, d, 0);
        let mut d = Description::new();
        d.add(id(1), PROC)
            .add(id(2), PROC)
            .connect_events(id(2).port(0), id(1).port(0))
            .connect_output(id(2).port(0), 0);
        let (plan, _, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.cut_edges, vec![(id(1).port(0), id(2).port(0))]);
    }

    #[test]
    fn full_fading_capacity_refuses() {
        let mut cfg = Config::new(48_000, 128);
        cfg.max_fading_nodes = 0;
        let mut b: Book<T> = Book::new(&cfg);
        let mut d = Description::new();
        d.add(id(1), SRC).connect_output(id(1).port(0), 0);
        publish(&mut b, d, 0);
        let before = b.latest();
        assert_eq!(
            b.prepare(&Description::new(), 0).err(),
            Some(CompileError::FadeCapacity {
                nodes: 1,
                connections: 1
            })
        );
        assert_eq!(b.latest(), before);
    }

    #[test]
    fn a_connection_may_opt_out_of_fades() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), SRC).add(id(2), FX).connect_with(
            id(1).port(0),
            id(2).port(0),
            ConnectOptions::new().with_fade(false),
        );
        let (plan, init, _) = publish(&mut b, d, 0);
        assert_eq!(plan.in_ports[0].kind, InKind::Direct);
        assert_eq!(init.edges[0].fade, Fade::STEADY);
    }

    #[test]
    fn released_slots_return_to_the_free_lists() {
        let mut b = book();
        let (p1, _, _) = publish(&mut b, chain(), 0);
        let (p2, _, _) = publish(&mut b, chain(), 0);
        let r = b.release(&p1.refs, &p1.event_refs);
        assert!(
            r.states.is_empty(),
            "the next plan still refers to every slot"
        );
        let (_p3, _, _) = publish(&mut b, Description::new(), 0);
        let r = b.release(&p2.refs, &p2.event_refs);
        assert!(r.states.is_empty(), "the ghosts still hold their slots");
    }

    // ===== events =====

    /// The worked example: `seq -> synth -> fx (64) -> out`, and optionally
    /// `verb (32)` after `fx`. Control feeds the sequencer.
    fn song(verb: bool) -> Description<T> {
        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(2), SYNTH)
            .add(id(3), fx_lat(64))
            .connect_sends(id(1).port(0))
            .connect_events(id(1).port(0), id(2).port(0))
            .connect(id(2).port(0), id(3).port(0));
        if verb {
            d.add(id(4), fx_lat(32))
                .connect(id(3).port(0), id(4).port(0))
                .connect_output(id(4).port(0), 0);
        } else {
            d.connect_output(id(3).port(0), 0);
        }
        d
    }

    #[test]
    fn the_worked_example_of_leads() {
        let mut b = book();
        let (p1, _, _) = publish(&mut b, song(false), 0);
        assert_eq!(p1.info.latency, 64);
        assert_eq!(lead_of(&b, 2), Some(64));
        assert_eq!(lead_of(&b, 3), Some(64));
        assert_eq!(
            lead_of(&b, 1),
            Some(64),
            "the sequencer reaches the output through events"
        );
        assert_eq!(p1.info.max_lead, 64);
        let synth = b.resolve(id(2)).expect("live").slot;
        let op = p1.ops.iter().find(|o| o.slot == synth).expect("an op");
        assert_eq!(op.lead, 64, "the plan carries the lead to the node");
        assert_eq!(Time::Heard(1_000).processing_frame(64), Some(936));

        let (p2, _, _) = publish(&mut b, song(true), 0);
        assert_eq!(p2.info.latency, 96);
        let lead = lead_of(&b, 2).expect("live");
        assert_eq!(lead, 96);
        assert_eq!(Time::Heard(1_000).processing_frame(lead), Some(904));
        assert_eq!(lead_of(&b, 3), Some(96));
        assert_eq!(lead_of(&b, 4), Some(32));
        assert_eq!(p2.info.max_lead, 96);
        assert_eq!(p2.info.event_connections, 1);
        assert_eq!(p2.info.send_feeds, 1);
    }

    #[test]
    fn a_node_that_reaches_no_output_has_no_lead() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), SRC)
            .add(id(2), fx_lat(64))
            .add(id(3), SEQ)
            .add(id(4), SYNTH)
            .add(id(5), FX)
            .connect(id(1).port(0), id(2).port(0))
            .connect_output(id(2).port(0), 0)
            .connect_events(id(3).port(0), id(4).port(0))
            .connect(id(1).port(0), id(5).port(0));
        let (plan, _, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.latency, 64);
        assert_eq!(lead_of(&b, 1), Some(64));
        assert_eq!(lead_of(&b, 2), Some(64));
        for n in [3, 4, 5] {
            assert_eq!(lead_of(&b, n), Some(0), "node {n}");
        }
        assert_eq!(plan.info.max_lead, 64);
    }

    #[test]
    fn a_fixed_latency_sets_every_lead() {
        let mut cfg = Config::new(48_000, 128);
        cfg.fixed_latency = Some(100);
        let mut b = book_with(cfg);
        let mut d = song(false);
        d.add(id(5), SEQ);
        let (plan, _, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.latency, 100);
        assert_eq!(lead_of(&b, 1), Some(100));
        assert_eq!(lead_of(&b, 2), Some(100));
        assert_eq!(lead_of(&b, 3), Some(100));
        assert_eq!(lead_of(&b, 5), Some(0));
    }

    #[test]
    fn an_event_connection_raises_the_arrival_time() {
        let mut b = book();
        let seq = T { lat: 20, ..SEQ };
        let mut d = Description::new();
        d.add(id(1), seq)
            .add(id(2), SRC)
            .add(id(3), MIX)
            .connect(id(2).port(0), id(3).port(0))
            .connect_events(id(1).port(0), id(3).port(0))
            .connect_output(id(3).port(0), 0);
        let (plan, _, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.latency, 20);
        assert!(
            plan.edges.iter().any(|e| e.tap == 20),
            "the audio connection waits for the events"
        );
        let e = plan.event_edges[0];
        assert_eq!((e.tap, e.ring), (0, false));
        assert_eq!(lead_of(&b, 1), Some(20));
        assert_eq!(lead_of(&b, 2), Some(20));
        assert_eq!(lead_of(&b, 3), Some(0));
    }

    /// `a (lat) -> c` in audio, `b -> c` in events, `c -> out`. The event
    /// connection is delayed by `lat`.
    fn delayed(lat: u32) -> Description<T> {
        let mut d = Description::new();
        d.add(id(1), src_lat(lat))
            .add(id(2), SEQ)
            .add(id(3), MIX)
            .connect(id(1).port(0), id(3).port(0))
            .connect_events(id(2).port(0), id(3).port(0))
            .connect_output(id(3).port(0), 0);
        d
    }

    #[test]
    fn a_delayed_event_connection_gets_a_ring() {
        let mut b = book();
        let ring = Config::new(48_000, 128).event_ring_bytes(0);
        let (plan, init, _) = publish(&mut b, delayed(10), 0);
        let e = plan.event_edges[0];
        assert_eq!((e.tap, e.ring), (10, true));
        assert_eq!(plan.info.event_connections, 1);
        assert_eq!(plan.info.ring_event_connections, 1);
        assert_eq!(init.event_slots.len(), 1);
        assert_eq!(init.event_slots[0].ring_entries, 256);
        assert_eq!(plan.info.event_delay_bytes, ring);
        assert_eq!(b.event_delay_bytes(), ring);
        assert!(plan.event_rings.is_empty(), "a fresh ring needs no request");
        let port = event_in(&plan, &b, 3, 0);
        assert_eq!(port.kind, EventInKind::Mixed);
        assert_eq!(port.region.len, 1_024 + 1 + 8);

        let mut b = book();
        let (plan, init, _) = publish(&mut b, delayed(0), 0);
        assert!(
            !plan.event_edges[0].ring,
            "an undelayed connection has none"
        );
        assert_eq!(init.event_slots[0].ring_entries, 0);
        assert_eq!(plan.info.ring_event_connections, 0);
        assert_eq!(plan.info.event_delay_bytes, 0);
        assert_eq!(event_in(&plan, &b, 3, 0).kind, EventInKind::Direct);
    }

    #[test]
    fn feeds_keep_description_order_and_inputs_get_their_room() {
        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(2), SEQ)
            .add(id(3), SYNTH)
            .connect_events(id(1).port(0), id(3).port(0))
            .connect_sends(id(3).port(0))
            .connect_events(id(2).port(0), id(3).port(0));
        let (plan, _, _) = publish(&mut b, d, 0);
        assert_eq!(plan.info.send_feeds, 1);
        assert_eq!(plan.info.event_connections, 2);
        let port = *event_in(&plan, &b, 3, 0);
        assert_eq!(port.kind, EventInKind::Mixed);
        let feeds = &plan.event_feeds[port.feeds.range()];
        let order: Vec<u32> = feeds.iter().map(|f| f.edge).collect();
        assert_eq!(
            order,
            vec![0, NONE, 1],
            "the control feed sits where it was added"
        );
        assert_eq!(feeds[0].slot, plan.event_edges[0].slot);
        assert_eq!(feeds[1].slot, NONE);
        assert_eq!(feeds[2].slot, plan.event_edges[1].slot);
        assert_eq!(plan.event_edges[0].feed, 0);
        assert_eq!(plan.event_edges[1].feed, 2);
        assert_eq!(port.region.len, 2 * 256 + 1_024 + 1 + 8);
        assert!(b.fed_by_sends(id(3), 0));
        assert!(!b.fed_by_sends(id(1), 0));
        let seq_in = event_in(&plan, &b, 1, 0);
        assert_eq!(seq_in.kind, EventInKind::Unfed);
        assert_eq!(seq_in.region.len, 1 + 8, "room for resets only");

        let mut b = book();
        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(3), SYNTH)
            .connect_events(id(1).port(0), id(3).port(0));
        let (plan, _, _) = publish(&mut b, d, 0);
        let port = event_in(&plan, &b, 3, 0);
        assert_eq!(port.kind, EventInKind::Direct);
        assert_eq!(port.region.len, 256 + 1 + 8);
    }

    #[test]
    fn the_event_arena_is_sized_from_the_caps() {
        let mut b = book();
        let (plan, _, _) = publish(&mut b, song(false), 0);
        // The sequencer's output (256), its control-fed input (1,024 + 9) and
        // the synthesizer's direct input (256 + 9).
        assert_eq!(plan.event_arena.len(), 256 + 1_033 + 265);
        let item = core::mem::size_of::<EventIn<()>>() as u64;
        assert_eq!(plan.info.event_bytes, 1_554 * item);
        let mut b = book();
        let (plan, _, _) = publish(&mut b, chain(), 0);
        assert!(plan.event_arena.is_empty());
        assert_eq!(plan.info.event_bytes, 0);
    }

    #[test]
    fn a_ring_drains_after_its_delay_goes_to_zero_then_detaches() {
        let mut b = book();
        let ring = Config::new(48_000, 128).event_ring_bytes(0);
        let (p1, init, r1) = publish(&mut b, delayed(10), 0);
        let slot = p1.event_edges[0].slot;
        assert_eq!(init.event_slots[0].ring_entries, 256);
        b.on_adopted(&r1, 0);

        let (p2, init, r2) = publish(&mut b, delayed(0), 50);
        assert!(init.event_slots.is_empty(), "the slot continues");
        let e = p2.event_edges[0];
        assert_eq!((e.slot, e.tap, e.ring), (slot, 0, true), "it drains");
        assert_eq!(p2.info.ring_event_connections, 1);
        assert!(p2.event_rings.is_empty());
        assert_eq!(event_in(&p2, &b, 3, 0).kind, EventInKind::Mixed);
        b.on_adopted(&r2, 100);
        let drain = b.events[slot as usize].drain;
        assert_eq!(drain, DrainState::Until(100 + 10 + 128));

        let (p3, _, _) = publish(&mut b, delayed(0), 200);
        assert!(p3.event_rings.is_empty(), "not drained yet");
        assert!(p3.event_edges[0].ring);

        let (p4, _, _) = publish(&mut b, delayed(0), 300);
        let detach: ReqView = (slot, 1, RingKind::Detach, 256, None);
        assert_eq!(reqs(&p4), vec![detach], "a detach carries no ring");
        assert!(p4.event_edges[0].ring, "until the detach applies");
        assert_eq!(event_in(&p4, &b, 3, 0).kind, EventInKind::Mixed);

        let (p5, _, _) = publish(&mut b, delayed(0), 400);
        assert_eq!(reqs(&p5), vec![detach], "the detach is repeated");

        b.on_event_ring_back(slot, 1);
        let (p6, _, _) = publish(&mut b, delayed(0), 500);
        assert!(p6.event_rings.is_empty());
        assert!(!p6.event_edges[0].ring);
        assert_eq!(p6.info.ring_event_connections, 0);
        assert_eq!(event_in(&p6, &b, 3, 0).kind, EventInKind::Direct);
        assert_eq!(p6.info.event_delay_bytes, ring, "no ring was freed yet");
        b.event_ring_freed(ring);
        assert_eq!(b.event_delay_bytes(), 0);

        let (p7, _, r7) = publish(&mut b, delayed(20), 600);
        let attach: ReqView = (slot, 2, RingKind::Attach, 256, Some(256));
        assert_eq!(reqs(&p7), vec![attach], "the attach carries its ring");
        assert!(p7.event_edges[0].ring);
        assert_eq!(p7.info.event_delay_bytes, ring);
        let (p8, _, _) = publish(&mut b, delayed(20), 650);
        assert_eq!(
            reqs(&p8),
            vec![attach],
            "a repeat carries a ring of its own"
        );
        assert_eq!(p8.info.event_delay_bytes, 2 * ring);
        b.on_adopted(&r7, 700);
        assert_eq!(b.events[slot as usize].pending, None, "attached");
    }

    #[test]
    fn event_descriptions_are_checked() {
        let b = book();
        let check = |d: Description<T>| b.prepare(&d, 0).err();

        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(2), SEQ)
            .connect_events(id(1).port(0), id(2).port(0))
            .connect_events(id(2).port(0), id(1).port(0));
        assert_eq!(check(d), Some(CompileError::Cycle(vec![id(1), id(2)])));

        let mut d = Description::new();
        d.add(id(1), PROC)
            .add(id(2), PROC)
            .connect(id(1).port(0), id(2).port(0))
            .connect_events(id(2).port(0), id(1).port(0));
        assert_eq!(check(d), Some(CompileError::Cycle(vec![id(1), id(2)])));

        let mut d = Description::new();
        d.add(id(1), SEQ)
            .connect_events(id(1).port(0), id(7).port(0));
        assert_eq!(check(d), Some(CompileError::UnknownNode(id(7))));

        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(2), SYNTH)
            .connect_events(id(2).port(0), id(1).port(0));
        let out = Endpoint::EventOutput(id(2).port(0));
        assert_eq!(check(d), Some(CompileError::NoSuchPort(out)));

        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(2), SYNTH)
            .connect_events(id(1).port(0), id(2).port(1));
        let input = Endpoint::EventInput(id(2).port(1));
        assert_eq!(check(d), Some(CompileError::NoSuchPort(input)));

        let mut d = Description::new();
        d.add(id(1), SEQ).connect_sends(id(1).port(1));
        let feed = Endpoint::SendFeed(id(1).port(1));
        assert_eq!(check(d), Some(CompileError::NoSuchPort(feed)));

        let mut d = Description::new();
        d.add(id(1), SEQ)
            .connect_sends(id(1).port(0))
            .connect_sends(id(1).port(0));
        let twice = CompileError::DuplicateSendFeed(id(1).port(0));
        assert_eq!(check(d), Some(twice));
        assert!(b.latest().is_none());
    }

    #[test]
    fn event_caps_are_checked() {
        let mut cfg = Config::new(48_000, 128);
        cfg.max_event_connections = 1;
        let b = book_with(cfg);
        let mut d = Description::new();
        d.add(id(1), SEQ)
            .add(id(2), SEQ)
            .connect_sends(id(1).port(0))
            .connect_events(id(1).port(0), id(2).port(0));
        assert_eq!(
            b.prepare(&d, 0).err(),
            Some(CompileError::TooManyEventConnections { count: 2, cap: 1 })
        );

        let mut cfg = Config::new(48_000, 128);
        cfg.max_event_ports_per_node = 0;
        let b = book_with(cfg);
        let mut d = Description::new();
        d.add(id(1), SEQ);
        let err = CompileError::TooManyEventPorts(id(1));
        assert_eq!(b.prepare(&d, 0).err(), Some(err));

        let mut cfg = Config::new(48_000, 128);
        cfg.max_event_delay_bytes = 1_000;
        let b = book_with(cfg);
        assert_eq!(
            b.prepare(&delayed(10), 0).err(),
            Some(CompileError::EventDelayMemory {
                needed: 2_048,
                max: 1_000
            })
        );
        assert!(b.prepare(&delayed(0), 0).is_ok(), "no ring, no memory");

        let mut cfg = Config::new(48_000, 128);
        cfg.max_delay_frames = 5;
        let b = book_with(cfg.clone());
        assert_eq!(
            b.prepare(&delayed(10), 0).err(),
            Some(CompileError::DelayTooLong {
                to: Endpoint::EventInput(id(3).port(0)),
                needed: 10,
                max: 5
            })
        );
        cfg.delay_overflow = DelayOverflow::Clamp;
        let mut b = book_with(cfg);
        let (plan, _, _) = publish(&mut b, delayed(10), 0);
        assert_eq!(plan.info.clamped_delays, 1);
        assert_eq!(plan.event_edges[0].tap, 5);
    }

    #[test]
    fn event_slots_held_by_plans_in_flight_are_busy() {
        let mut cfg = Config::new(48_000, 128);
        cfg.max_event_connections = 1;
        let mut b = book_with(cfg);
        let pair = |src: u128| {
            let mut d = Description::new();
            d.add(id(src), SEQ)
                .add(id(9), SYNTH)
                .connect_events(id(src).port(0), id(9).port(0));
            d
        };
        let (p1, _, _) = publish(&mut b, pair(1), 0);
        publish(&mut b, pair(2), 0);
        let busy = b.prepare(&pair(3), 0).err();
        assert_eq!(busy, Some(CompileError::EventSlotsBusy));
        let released = b.release(&p1.refs, &p1.event_refs);
        assert!(released.event_rings.is_empty(), "the slot had no ring");
        publish(&mut b, pair(3), 0);
    }

    #[test]
    fn a_released_slot_with_a_ring_is_handed_to_control() {
        let mut b = book();
        let (p1, _, _) = publish(&mut b, delayed(10), 0);
        let slot = p1.event_edges[0].slot;
        let mut d = Description::new();
        d.add(id(1), src_lat(10));
        publish(&mut b, d, 0);
        let released = b.release(&p1.refs, &p1.event_refs);
        assert_eq!(released.event_rings, vec![slot]);
    }
}
