//! The description an application builds: nodes, audio and event
//! connections, control feeds and initial parameter values.

use core::fmt;

use crate::ids::{Endpoint, NodeId, ParamIndex, PortRef};
use crate::node::Node;

/// Options for one audio connection.
///
/// ```
/// let quiet = leyline::ConnectOptions::new().with_fade(false);
/// assert!(!quiet.fade);
/// ```
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// Fade this connection in when it appears and out when it goes.
    ///
    /// The default is `true`. With `false`, the connection starts and stops
    /// at once, even if its node would fade.
    pub fade: bool,
}

impl ConnectOptions {
    /// The defaults: fade in and out.
    #[must_use]
    pub const fn new() -> Self {
        ConnectOptions { fade: true }
    }

    /// Sets whether the connection fades.
    #[must_use]
    pub const fn with_fade(mut self, fade: bool) -> Self {
        self.fade = fade;
        self
    }
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self::new()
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
}

/// An initial parameter value, applied only to a fresh state.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct InitParam {
    pub(crate) id: NodeId,
    pub(crate) index: ParamIndex,
    pub(crate) value: f64,
}

/// A graph to compile: nodes with identities, audio connections, event
/// connections, control feeds, and connections to and from the
/// application's buffers.
///
/// It is plain data: nothing is checked until
/// [`Control::publish`](crate::Control::publish) or
/// [`Control::check`](crate::Control::check).
/// - **Summing.** Several audio connections into one input port, or into one
///   application output channel, are summed in the order they were added.
///   That order is part of what makes rendering bit-exact.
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
        }
    }

    /// Adds a node under identity `id`.
    ///
    /// Adding two nodes under one identity is refused when the description is
    /// compiled.
    pub fn add(&mut self, id: NodeId, node: N) -> &mut Self {
        self.nodes.push(NodeEntry { id, node });
        self
    }

    /// Sets the value parameter `index` of node `id` takes when a fresh state
    /// is made for it.
    ///
    /// A kept state keeps its current values. Use
    /// [`Control::set_param`](crate::Control::set_param) to change those.
    pub fn set_initial_param(&mut self, id: NodeId, index: ParamIndex, value: f64) -> &mut Self {
        self.params.push(InitParam { id, index, value });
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
    /// This makes `from`'s node one of the graph's outputs.
    pub fn connect_output(&mut self, from: PortRef, first_app_channel: u16) -> &mut Self {
        self.connect_output_with(from, first_app_channel, ConnectOptions::new())
    }

    /// Like [`connect_output`](Self::connect_output), with `options`.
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

    /// Connects event output `from` to event input `to`.
    ///
    /// - **Fan-in and fan-out** are allowed. Several connections into one
    ///   input are merged (see [`EventIn`](crate::EventIn)).
    /// - **Ordering.** Event connections order nodes like audio connections
    ///   do, so a cycle through them is refused.
    /// - **Compensation.** An event connection is delayed by the same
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
        self.events.push(EventConn {
            from: EventSource::Node(from),
            to,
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
        });
        self
    }

    /// Removes node `id` and everything that touches it: audio and event
    /// connections, control feeds and initial parameters. Returns the node,
    /// or `None` if it was not there.
    ///
    /// The other nodes keep their order. This takes time linear in the size
    /// of the description.
    pub fn remove(&mut self, id: NodeId) -> Option<N> {
        let index = self.nodes.iter().position(|e| e.id == id)?;
        let entry = self.nodes.remove(index);
        self.conns.retain(|c| !c.touches(id));
        self.events.retain(|c| !c.touches(id));
        self.params.retain(|p| p.id != id);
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

    /// Removes everything and keeps the allocations.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.conns.clear();
        self.events.clear();
        self.params.clear();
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
            .set_initial_param(NodeId(2), 0, 1.0);
        assert_eq!(d.remove(NodeId(2)).map(|n| n.0), Some(2));
        assert_eq!(d.node_count(), 2);
        assert_eq!(d.connection_count(), 1);
        assert!(d.params.is_empty());
        assert!(d.remove(NodeId(2)).is_none());
        d.clear();
        assert_eq!(d.node_count(), 0);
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
}
