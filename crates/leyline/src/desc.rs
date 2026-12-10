//! The description an application builds: nodes, audio and event
//! connections, control feeds, initial and carried parameter values, and
//! groups.

use core::fmt;

use crate::ids::{Endpoint, NodeId, ParamIndex, PortRef};
use crate::node::Node;

/// Mutant: a connection made with the default options is unaligned.
const MUTANT_CONNECT_DEFAULT_UNALIGNED: bool = cfg!(leyline_mutant = "connect_default_unaligned");

/// Whether a connection takes part in delay compensation.
///
/// - An aligned connection is delayed so that it lines up with its
///   destination's latest aligned input, and raises the destination's
///   arrival time.
/// - An unaligned connection is never delayed and does not count toward its
///   destination's arrival time. A node whose inputs are all unaligned has
///   arrival time 0, so its outputs arrive at its own latency.
/// - An unaligned connection to an application output is allowed. It has
///   tap 0, is not counted in the total latency, and is not lined up with the
///   other outputs. Its source's lead is its source's latency.
///
/// **Switching across plans.** A connection that switches between aligned
/// and unaligned keeps its slot and line, and every tap that changes
/// crossfades. Under [`FreshLine::Silence`](crate::FreshLine::Silence), a
/// tap that grows from 0 on a line without history crossfades into silence
/// and the signal returns `d` frames later without a ramp. For a node whose
/// inputs switch alignment across plans, set
/// [`Config::history_frames`](crate::Config::history_frames) at least to the
/// largest tap that appears, or choose
/// [`FreshLine::Prefill`](crate::FreshLine::Prefill) or
/// [`FreshLine::DirectUntilFilled`](crate::FreshLine::DirectUntilFilled).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Align {
    /// Follow the destination's [`NodeOptions::align_inputs`] (aligned for
    /// application outputs). Default.
    #[default]
    Inherit,
    /// Delayed to line up with the destination's latest aligned input.
    Aligned,
    /// Never delayed; does not count toward the destination's arrival time.
    Unaligned,
}

/// Options for one audio connection.
///
/// ```
/// let quiet = leyline::ConnectOptions::new().with_fade(false);
/// assert!(!quiet.fade);
/// ```
///
/// **Several connections into one input port** are summed in summation
/// order: the description's connections in description order, then ghost
/// connections (fading out) in the order of the previous plan. The first
/// contribution of a run is copied and the others are added, so a lone
/// `-0.0` stays `-0.0` on a node input. A connection that sounds in a run is
/// one that reads anything; in particular a fresh delayed connection under
/// [`FreshLine::Silence`](crate::FreshLine::Silence) that reads its zeroed
/// line **sounds**, and is copied as `+0.0` in its turn. A connection that is
/// *waiting* for its delay line to grow takes no turn under
/// [`SilentTurn::Skip`](crate::SilentTurn::Skip), the default, so the next
/// sounding connection is copied first. Under
/// [`SilentTurn::WriteZero`](crate::SilentTurn::WriteZero) it takes its turn
/// with `+0.0`. A connection whose fade-out has ended takes no turn under
/// either value. At the application's outputs every contribution is added
/// to zeroed buffers, so a lone `-0.0` there becomes `+0.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// Fade this connection in when it appears and out when it goes.
    ///
    /// The default is `true`. With `false`, the connection starts and stops
    /// at once, even if its node would fade.
    pub fade: bool,
    /// Whether the connection takes part in delay compensation. The default
    /// is [`Align::Inherit`].
    pub align: Align,
}

impl ConnectOptions {
    /// The defaults: fade in and out, and inherit the alignment.
    #[must_use]
    pub const fn new() -> Self {
        ConnectOptions {
            fade: true,
            align: if MUTANT_CONNECT_DEFAULT_UNALIGNED {
                Align::Unaligned
            } else {
                Align::Inherit
            },
        }
    }

    /// Sets whether the connection fades.
    #[must_use]
    pub const fn with_fade(mut self, fade: bool) -> Self {
        self.fade = fade;
        self
    }

    /// Sets whether the connection takes part in delay compensation.
    #[must_use]
    pub const fn with_align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// Options for one event connection.
///
/// An unaligned event connection has tap 0 and does not raise its
/// destination's arrival time: an event pushed at frame `f` arrives at frame
/// `f`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct EventConnectOptions {
    /// Whether the connection takes part in delay compensation. The default
    /// is [`Align::Inherit`].
    pub align: Align,
}

impl EventConnectOptions {
    /// The defaults: inherit the alignment.
    #[must_use]
    pub const fn new() -> Self {
        EventConnectOptions {
            align: Align::Inherit,
        }
    }

    /// Sets whether the connection takes part in delay compensation.
    #[must_use]
    pub const fn with_align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }
}

/// Options for one node, chosen in the description.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct NodeOptions {
    /// With `false`, every audio and event input connection with
    /// [`Align::Inherit`] is unaligned, and the node's arrival time is 0
    /// unless an explicitly aligned connection raises it. Default `true`.
    ///
    /// For a node whose inputs switch between aligned and unaligned across
    /// plans, set [`Config::history_frames`](crate::Config::history_frames)
    /// at least to the largest tap that appears, or choose
    /// [`FreshLine::Prefill`](crate::FreshLine::Prefill) or
    /// [`FreshLine::DirectUntilFilled`](crate::FreshLine::DirectUntilFilled).
    pub align_inputs: bool,
}

impl NodeOptions {
    /// The defaults: inputs aligned.
    #[must_use]
    pub const fn new() -> Self {
        NodeOptions { align_inputs: true }
    }

    /// Sets whether inheriting inputs are aligned.
    #[must_use]
    pub const fn with_align_inputs(mut self, align: bool) -> Self {
        self.align_inputs = align;
        self
    }
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// The identity of a group, chosen by the application. A group keeps its
/// suspension and its counters while its identity stays.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct GroupId(pub u128);

impl From<u128> for GroupId {
    fn from(value: u128) -> Self {
        GroupId(value)
    }
}

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// Where a connection comes from.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Source {
    /// An output port of a node.
    Node(PortRef),
    /// The application's input channels, starting at this one.
    App(u16),
}

impl Source {
    pub(crate) fn endpoint(self) -> Endpoint {
        match self {
            Source::Node(p) => Endpoint::NodeOutput(p),
            Source::App(channel) => Endpoint::GraphInput { channel },
        }
    }
}

/// Where a connection goes.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Sink {
    /// An input port of a node.
    Node(PortRef),
    /// The application's output channels, starting at this one.
    App(u16),
}

impl Sink {
    pub(crate) fn endpoint(self) -> Endpoint {
        match self {
            Sink::Node(p) => Endpoint::NodeInput(p),
            Sink::App(channel) => Endpoint::GraphOutput { channel },
        }
    }
}

/// One audio connection, as described.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Conn {
    pub(crate) from: Source,
    pub(crate) to: Sink,
    pub(crate) opts: ConnectOptions,
}

impl Conn {
    fn touches(&self, id: NodeId) -> bool {
        matches!(self.from, Source::Node(p) if p.node == id)
            || matches!(self.to, Sink::Node(p) if p.node == id)
    }
}

/// Where an event connection comes from.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EventSource {
    /// An event output of a node.
    Node(PortRef),
    /// Control's timed sends.
    Sends,
}

/// One event connection or control feed, as described, in call order.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct EventConn {
    pub(crate) from: EventSource,
    /// The event input it feeds.
    pub(crate) to: PortRef,
    /// The connection's alignment. Unused for control feeds.
    pub(crate) align: Align,
}

impl EventConn {
    fn touches(&self, id: NodeId) -> bool {
        self.to.node == id || matches!(self.from, EventSource::Node(p) if p.node == id)
    }
}

/// One node, as described.
#[derive(Clone)]
pub(crate) struct NodeEntry<N> {
    pub(crate) id: NodeId,
    pub(crate) node: N,
    pub(crate) options: NodeOptions,
}

/// A parameter value named in a description: an initial value, applied only
/// to a fresh state, or a carried value, applied to the instance at adoption.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct InitParam {
    pub(crate) id: NodeId,
    pub(crate) index: ParamIndex,
    pub(crate) value: f64,
}

/// One group, as described.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupEntry {
    pub(crate) id: GroupId,
    pub(crate) gate: NodeId,
    /// The members, in the order given.
    pub(crate) members: Vec<NodeId>,
}

/// A graph to compile: nodes with identities, audio connections, event
/// connections, control feeds, connections to and from the application's
/// buffers, and groups.
///
/// It is plain data: nothing is checked until
/// [`Control::publish`](crate::Control::publish) or
/// [`Control::check`](crate::Control::check).
/// - **Summing.** Several audio connections into one input port, or into one
///   application output channel, are summed in the order they were added.
///   That order is part of what makes rendering bit-exact. See
///   [`ConnectOptions`] for the rule on the first contribution.
/// - **Errors.** If the description is refused, the error is the first
///   problem found, in the order things were added.
///
/// ```
/// # use leyline::{Description, NodeId, Node, Ports, Process, Env};
/// # struct Pass;
/// # impl Node for Pass {
/// #     type State = ();
/// #     type Event = ();
/// #     fn ports(&self) -> Ports<'_> { Ports::new(&[2], &[2]) }
/// #     fn compatible_with(&self, _: &Self) -> bool { true }
/// #     fn make_state(&self, _: &Env) {}
/// #     fn process(&self, _: &mut (), cx: &mut Process<'_>) {
/// #         let (i, mut o) = cx.split();
/// #         for c in 0..2 { o.port(0).channel(c).copy_from_slice(i.port(0).channel(c)); }
/// #     }
/// # }
/// let (a, b) = (NodeId(1), NodeId(2));
/// let mut desc = Description::new();
/// desc.add(a, Pass)
///     .add(b, Pass)
///     .connect_input(0, a.port(0))
///     .connect(a.port(0), b.port(0))
///     .connect_output(b.port(0), 0);
/// assert_eq!(desc.node_count(), 2);
/// assert_eq!(desc.connection_count(), 3);
/// ```
pub struct Description<N: Node> {
    pub(crate) nodes: Vec<NodeEntry<N>>,
    pub(crate) conns: Vec<Conn>,
    pub(crate) events: Vec<EventConn>,
    pub(crate) params: Vec<InitParam>,
    /// Values the plan carries for its instances (`set_param`), in call
    /// order.
    pub(crate) carried: Vec<InitParam>,
    pub(crate) groups: Vec<GroupEntry>,
}

impl<N: Node> Description<N> {
    /// Creates an empty description.
    #[must_use]
    pub fn new() -> Self {
        Description {
            nodes: Vec::new(),
            conns: Vec::new(),
            events: Vec::new(),
            params: Vec::new(),
            carried: Vec::new(),
            groups: Vec::new(),
        }
    }

    /// Creates an empty description with room for `nodes` nodes and
    /// `connections` audio connections.
    #[must_use]
    pub fn with_capacity(nodes: usize, connections: usize) -> Self {
        Description {
            nodes: Vec::with_capacity(nodes),
            conns: Vec::with_capacity(connections),
            events: Vec::new(),
            params: Vec::new(),
            carried: Vec::new(),
            groups: Vec::new(),
        }
    }

    /// Adds a node under identity `id`, with the default options.
    ///
    /// Adding two nodes under one identity is refused when the description is
    /// compiled.
    pub fn add(&mut self, id: NodeId, node: N) -> &mut Self {
        self.add_with(id, node, NodeOptions::new())
    }

    /// Adds a node under identity `id`, with `options`.
    pub fn add_with(&mut self, id: NodeId, node: N, options: NodeOptions) -> &mut Self {
        self.nodes.push(NodeEntry { id, node, options });
        self
    }

    /// Sets the value parameter `index` of node `id` takes when a fresh state
    /// is made for it.
    ///
    /// A kept state keeps its current values. Use
    /// [`Control::set_param`](crate::Control::set_param) to change those, or
    /// carry a value in the plan with [`set_param`](Self::set_param).
    pub fn set_initial_param(&mut self, id: NodeId, index: ParamIndex, value: f64) -> &mut Self {
        self.params.push(InitParam { id, index, value });
        self
    }

    /// A value this plan carries for parameter `index` of node `id`.
    ///
    /// When the plan is adopted, the node's instance takes it at the
    /// adoption frame, whether its state is kept, inheriting or fresh. A
    /// fresh state also starts with it, as with
    /// [`set_initial_param`](Self::set_initial_param), which it overrides.
    /// A node without a carried value keeps today's behaviour: a kept state
    /// keeps its values.
    ///
    /// - At the adoption frame, carried values apply first: before
    ///   control's timed changes due at that frame, and before values queued
    ///   on the audio thread for the adopted plan (see
    ///   [`Audio::queue_param`](crate::Audio::queue_param)), which override
    ///   them.
    /// - Several values for one node and index apply in call order, so the
    ///   last one stays.
    /// - A node or index not in the description is refused when the
    ///   description is compiled, as with `set_initial_param`.
    /// - Ghosts take no carried value.
    pub fn set_param(&mut self, id: NodeId, index: ParamIndex, value: f64) -> &mut Self {
        self.carried.push(InitParam { id, index, value });
        self
    }

    /// Connects audio output `from` to audio input `to`, with fades.
    pub fn connect(&mut self, from: PortRef, to: PortRef) -> &mut Self {
        self.connect_with(from, to, ConnectOptions::new())
    }

    /// Connects audio output `from` to audio input `to`, with `options`.
    pub fn connect_with(
        &mut self,
        from: PortRef,
        to: PortRef,
        options: ConnectOptions,
    ) -> &mut Self {
        self.conns.push(Conn {
            from: Source::Node(from),
            to: Sink::Node(to),
            opts: options,
        });
        self
    }

    /// Feeds the application's input channels `first_app_channel ..` into
    /// audio input `to`, one application channel per port channel, with
    /// fades.
    pub fn connect_input(&mut self, first_app_channel: u16, to: PortRef) -> &mut Self {
        self.connect_input_with(first_app_channel, to, ConnectOptions::new())
    }

    /// Like [`connect_input`](Self::connect_input), with `options`.
    pub fn connect_input_with(
        &mut self,
        first_app_channel: u16,
        to: PortRef,
        options: ConnectOptions,
    ) -> &mut Self {
        self.conns.push(Conn {
            from: Source::App(first_app_channel),
            to: Sink::Node(to),
            opts: options,
        });
        self
    }

    /// Sends audio output `from` to the application's output channels
    /// `first_app_channel ..`, one port channel per application channel, with
    /// fades.
    ///
    /// This makes `from`'s node one of the graph's outputs. Application
    /// outputs are zeroed at the start of each call and every contribution is
    /// added, so a lone `-0.0` reaching an application output becomes `+0.0`.
    pub fn connect_output(&mut self, from: PortRef, first_app_channel: u16) -> &mut Self {
        self.connect_output_with(from, first_app_channel, ConnectOptions::new())
    }

    /// Like [`connect_output`](Self::connect_output), with `options`.
    ///
    /// An unaligned output connection is not counted in the total latency;
    /// see [`Align::Unaligned`].
    pub fn connect_output_with(
        &mut self,
        from: PortRef,
        first_app_channel: u16,
        options: ConnectOptions,
    ) -> &mut Self {
        self.conns.push(Conn {
            from: Source::Node(from),
            to: Sink::App(first_app_channel),
            opts: options,
        });
        self
    }

    /// Connects event output `from` to event input `to`, with the default
    /// options.
    ///
    /// - **Fan-in and fan-out** are allowed. Several connections into one
    ///   input are merged (see [`EventIn`](crate::EventIn)).
    /// - **Ordering.** Event connections order nodes like audio connections
    ///   do, so a cycle through them is refused.
    /// - **Compensation.** An aligned event connection is delayed by the same
    ///   compensation as an audio connection between the same nodes, and
    ///   raises the arrival time of `to`'s node like one. A delayed event
    ///   connection gets a delay ring, allocated at publish under
    ///   [`Config::max_event_delay_bytes`](crate::Config::max_event_delay_bytes).
    /// - **Changes of delay.** When an edit changes the delay, events
    ///   already on their way keep their times, and the events of one
    ///   connection never overtake each other. The delay switches at the
    ///   adoption frame, whereas audio crossfades between its old and new
    ///   delay over `fade_frames`. For that one fade, events and audio may
    ///   differ by the change in delay.
    /// - **No fades.** An event connection appears and disappears at the
    ///   adoption frame. A disappearing one discards what it still carries
    ///   (counted) and resets its destination input.
    pub fn connect_events(&mut self, from: PortRef, to: PortRef) -> &mut Self {
        self.connect_events_with(from, to, EventConnectOptions::new())
    }

    /// Like [`connect_events`](Self::connect_events), with `options`.
    pub fn connect_events_with(
        &mut self,
        from: PortRef,
        to: PortRef,
        options: EventConnectOptions,
    ) -> &mut Self {
        self.events.push(EventConn {
            from: EventSource::Node(from),
            to,
            align: options.align,
        });
        self
    }

    /// Lets control's timed sends ([`Control::send`](crate::Control::send))
    /// feed event input `to`.
    ///
    /// The feed takes part in `to`'s merge order at the position of this call
    /// among the connections into `to`. It counts against
    /// [`Config::max_event_connections`](crate::Config::max_event_connections).
    /// A port fed by control twice is refused.
    pub fn connect_sends(&mut self, to: PortRef) -> &mut Self {
        self.events.push(EventConn {
            from: EventSource::Sends,
            to,
            align: Align::Inherit,
        });
        self
    }

    /// Declares group `id`: `members` may be suspended by `gate`.
    ///
    /// - The gate must not belong to any group; there is no nesting.
    /// - Members must form a convex part of the graph: no path, audio or
    ///   event, leaves the group and re-enters it.
    /// - A node may belong to one group only. An empty group is accepted: its
    ///   gate is called, and it suspends nothing.
    /// - The gate decides through [`Node::gate`](crate::Node::gate) at each
    ///   decision point (see
    ///   [`Config::gate_period`](crate::Config::gate_period)). Members are
    ///   told through [`Node::resume`](crate::Node::resume).
    /// - While suspended, members are not processed; their outputs read as
    ///   silence outside the group; lines read only inside stay frozen; lines
    ///   read inside and outside are written with silence, so an inner
    ///   reader with tap `d` hears up to `d` frames of that silence after
    ///   resume. Ghosts that the compiler placed inside the group's run are
    ///   released at once when it suspends.
    /// - Parameter changes sent to a suspended member are applied, collapsed
    ///   to the latest change, and are visible through `param()` in its first
    ///   run.
    /// - A plan that changes the member set runs the group from its adoption
    ///   frame; the gate decides again at the next decision point.
    /// - Events that reach a suspended member are dropped, counted, and
    ///   replaced by [`ResetCause::Suspended`](crate::ResetCause::Suspended)
    ///   at resume. A timed event reaches a member at its heard frame minus
    ///   the member's lead: wake the group at least that lead before the
    ///   first event that must not be lost, plus one decision interval (and
    ///   one run under
    ///   [`ParamVisibility::AfterRun`](crate::ParamVisibility::AfterRun)).
    pub fn group(
        &mut self,
        id: GroupId,
        gate: NodeId,
        members: impl IntoIterator<Item = NodeId>,
    ) -> &mut Self {
        self.groups.push(GroupEntry {
            id,
            gate,
            members: members.into_iter().collect(),
        });
        self
    }

    /// Removes node `id` and everything that touches it: audio and event
    /// connections, control feeds, initial and carried parameters, its group
    /// membership, and any group it gates. Returns the node, or `None` if it
    /// was not there.
    ///
    /// The other nodes keep their order. This takes time linear in the size
    /// of the description.
    pub fn remove(&mut self, id: NodeId) -> Option<N> {
        let index = self.nodes.iter().position(|e| e.id == id)?;
        let entry = self.nodes.remove(index);
        self.conns.retain(|c| !c.touches(id));
        self.events.retain(|c| !c.touches(id));
        self.params.retain(|p| p.id != id);
        self.carried.retain(|p| p.id != id);
        self.groups.retain(|g| g.gate != id);
        for g in &mut self.groups {
            g.members.retain(|&m| m != id);
        }
        Some(entry.node)
    }

    /// The node under identity `id`, if any. This is a linear search.
    #[must_use]
    pub fn get(&self, id: NodeId) -> Option<&N> {
        self.nodes.iter().find(|e| e.id == id).map(|e| &e.node)
    }

    /// The node under identity `id`, for changing, if any. This is a linear
    /// search.
    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut N> {
        self.nodes
            .iter_mut()
            .find(|e| e.id == id)
            .map(|e| &mut e.node)
    }

    /// Every node with its identity, in the order added.
    pub fn iter(&self) -> impl Iterator<Item = (NodeId, &N)> {
        self.nodes.iter().map(|e| (e.id, &e.node))
    }

    /// The number of nodes.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// The number of audio connections, counting those from application
    /// inputs and to application outputs.
    #[must_use]
    pub fn connection_count(&self) -> usize {
        self.conns.len()
    }

    /// The number of event connections, counting control feeds.
    #[must_use]
    pub fn event_connection_count(&self) -> usize {
        self.events.len()
    }

    /// The number of groups.
    #[must_use]
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Removes everything and keeps the allocations.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.conns.clear();
        self.events.clear();
        self.params.clear();
        self.carried.clear();
        self.groups.clear();
    }
}

impl<N: Node> Default for Description<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<N: Node + Clone> Clone for Description<N> {
    fn clone(&self) -> Self {
        Description {
            nodes: self.nodes.clone(),
            conns: self.conns.clone(),
            events: self.events.clone(),
            params: self.params.clone(),
            carried: self.carried.clone(),
            groups: self.groups.clone(),
        }
    }
}

impl<N: Node> fmt::Debug for Description<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Description")
            .field("nodes", &self.nodes.len())
            .field("connections", &self.conns.len())
            .field("event_connections", &self.events.len())
            .field("initial_params", &self.params.len())
            .field("carried_params", &self.carried.len())
            .field("groups", &self.groups.len())
            .finish()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::config::Env;
    use crate::node::Ports;
    use crate::process::Process;

    struct Dummy(u8);

    impl Node for Dummy {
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

    #[test]
    fn builds_in_order() {
        let mut d = Description::new();
        d.add(NodeId(1), Dummy(1))
            .add(NodeId(2), Dummy(2))
            .connect(NodeId(1).port(0), NodeId(2).port(0))
            .connect_output_with(NodeId(2).port(0), 1, ConnectOptions::new().with_fade(false))
            .set_initial_param(NodeId(2), 0, 0.5);
        assert_eq!(d.node_count(), 2);
        assert_eq!(d.connection_count(), 2);
        assert!(!d.conns[1].opts.fade);
        assert_eq!(d.get(NodeId(2)).map(|n| n.0), Some(2));
        let ids: Vec<NodeId> = d.iter().map(|(id, _)| id).collect();
        assert_eq!(ids, [NodeId(1), NodeId(2)]);
    }

    #[test]
    fn remove_takes_connections_and_params() {
        let mut d = Description::new();
        d.add(NodeId(1), Dummy(1))
            .add(NodeId(2), Dummy(2))
            .add(NodeId(3), Dummy(3))
            .connect(NodeId(1).port(0), NodeId(2).port(0))
            .connect(NodeId(2).port(0), NodeId(3).port(0))
            .connect_input(0, NodeId(3).port(0))
            .set_initial_param(NodeId(2), 0, 1.0)
            .set_param(NodeId(2), 0, 2.0)
            .set_param(NodeId(3), 0, 3.0);
        assert_eq!(d.remove(NodeId(2)).map(|n| n.0), Some(2));
        assert_eq!(d.node_count(), 2);
        assert_eq!(d.connection_count(), 1);
        assert!(d.params.is_empty());
        assert_eq!(d.carried.len(), 1);
        assert_eq!(d.carried[0].id, NodeId(3));
        assert!(d.remove(NodeId(2)).is_none());
        d.clear();
        assert_eq!(d.node_count(), 0);
        assert!(d.carried.is_empty());
    }

    #[test]
    fn event_connections_and_feeds_are_kept_in_order() {
        let mut d = Description::new();
        d.add(NodeId(1), Dummy(1))
            .add(NodeId(2), Dummy(2))
            .connect_sends(NodeId(1).port(0))
            .connect_events(NodeId(1).port(0), NodeId(2).port(0))
            .connect_sends(NodeId(2).port(0));
        assert_eq!(d.event_connection_count(), 3);
        assert_eq!(d.connection_count(), 0);
        assert_eq!(d.events[0].from, EventSource::Sends);
        assert_eq!(d.events[1].from, EventSource::Node(NodeId(1).port(0)));
        assert_eq!(d.remove(NodeId(1)).map(|n| n.0), Some(1));
        assert_eq!(d.event_connection_count(), 1);
        assert_eq!(d.events[0].to, NodeId(2).port(0));
        d.clear();
        assert_eq!(d.event_connection_count(), 0);
    }

    #[test]
    fn options_default_to_aligned_and_fading() {
        let c = ConnectOptions::new();
        assert!(c.fade);
        assert_eq!(c.align, Align::Inherit);
        assert_eq!(ConnectOptions::default(), c);
        let u = c.with_align(Align::Unaligned);
        assert_eq!(u.align, Align::Unaligned);
        assert_eq!(EventConnectOptions::new().align, Align::Inherit);
        assert_eq!(EventConnectOptions::default(), EventConnectOptions::new());
        assert!(NodeOptions::new().align_inputs);
        assert!(NodeOptions::default().align_inputs);
        assert!(!NodeOptions::new().with_align_inputs(false).align_inputs);
    }

    #[test]
    fn options_are_recorded() {
        let mut d = Description::new();
        d.add_with(
            NodeId(1),
            Dummy(1),
            NodeOptions::new().with_align_inputs(false),
        )
        .add(NodeId(2), Dummy(2))
        .connect_with(
            NodeId(2).port(0),
            NodeId(1).port(0),
            ConnectOptions::new().with_align(Align::Aligned),
        )
        .connect_events_with(
            NodeId(1).port(0),
            NodeId(2).port(0),
            EventConnectOptions::new().with_align(Align::Unaligned),
        );
        assert!(!d.nodes[0].options.align_inputs);
        assert!(d.nodes[1].options.align_inputs);
        assert_eq!(d.conns[0].opts.align, Align::Aligned);
        assert_eq!(d.events[0].align, Align::Unaligned);
    }

    #[test]
    fn remove_takes_group_memberships_and_gated_groups() {
        let mut d = Description::new();
        d.add(NodeId(1), Dummy(1))
            .add(NodeId(2), Dummy(2))
            .add(NodeId(3), Dummy(3))
            .add(NodeId(4), Dummy(4))
            .group(GroupId(7), NodeId(1), [NodeId(2), NodeId(3)])
            .group(GroupId(8), NodeId(4), []);
        assert_eq!(d.group_count(), 2);
        assert_eq!(d.groups[0].members, vec![NodeId(2), NodeId(3)]);
        d.remove(NodeId(2));
        assert_eq!(d.groups[0].members, vec![NodeId(3)]);
        d.remove(NodeId(1));
        assert_eq!(d.group_count(), 1, "the group gated by node 1 goes");
        assert_eq!(d.groups[0].id, GroupId(8));
        d.clear();
        assert_eq!(d.group_count(), 0);
    }

    #[test]
    fn group_ids_display_as_hex() {
        assert_eq!(GroupId(255).to_string(), format!("{:032x}", 255));
        assert_eq!(GroupId::from(3_u128), GroupId(3));
    }
}
