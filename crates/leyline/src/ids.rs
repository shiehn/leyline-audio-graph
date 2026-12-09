//! Identities: nodes, ports, plans and endpoints.

use core::fmt;

/// The identity of a node, chosen by the application.
///
/// A node keeps its state across plans while its identity stays and its new
/// value is [`compatible_with`](crate::Node::compatible_with) the old one. Any
/// 128-bit key works, for example a UUID or a hash of a project path.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct NodeId(pub u128);

impl NodeId {
    /// Returns a reference to port `port` of this node.
    ///
    /// Whether it is an audio or event port, and an input or an output,
    /// depends on where it is used.
    #[must_use]
    pub const fn port(self, port: u16) -> PortRef {
        PortRef { node: self, port }
    }
}

impl From<u128> for NodeId {
    fn from(value: u128) -> Self {
        NodeId(value)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// One port of one node: an input in the `to` position of a connection, an
/// output in the `from` position.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct PortRef {
    /// The node.
    pub node: NodeId,
    /// The port index, counted separately for inputs and outputs, and for
    /// audio and event ports.
    pub port: u16,
}

impl PortRef {
    /// Builds a port reference.
    #[must_use]
    pub const fn new(node: NodeId, port: u16) -> Self {
        PortRef { node, port }
    }
}

/// The identity of a published plan.
///
/// Identities increase with every successful [`publish`](crate::Control::publish)
/// on one engine.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct PlanId(u64);

impl PlanId {
    /// Returns the number behind this identity.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    pub(crate) const fn new(value: u64) -> Self {
        PlanId(value)
    }
}

impl fmt::Display for PlanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "plan #{}", self.0)
    }
}

/// The index of a parameter, numbered per node from 0.
pub type ParamIndex = u16;

/// One end of a connection, used in error reports.
///
/// **Changed in version 2:** it is `#[non_exhaustive]`, with three new
/// variants for event ports.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
#[non_exhaustive]
pub enum Endpoint {
    /// An audio input port of a node.
    NodeInput(PortRef),
    /// An audio output port of a node.
    NodeOutput(PortRef),
    /// A channel of the application's input buffers.
    GraphInput {
        /// The first application channel.
        channel: u16,
    },
    /// A channel of the application's output buffers.
    GraphOutput {
        /// The first application channel.
        channel: u16,
    },
    /// An event input of a node.
    EventInput(PortRef),
    /// An event output of a node.
    EventOutput(PortRef),
    /// Control's feed into an event input.
    SendFeed(PortRef),
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::NodeInput(p) => write!(f, "input {} of node {}", p.port, p.node),
            Endpoint::NodeOutput(p) => write!(f, "output {} of node {}", p.port, p.node),
            Endpoint::GraphInput { channel } => write!(f, "application input channel {channel}"),
            Endpoint::GraphOutput { channel } => {
                write!(f, "application output channel {channel}")
            }
            Endpoint::EventInput(p) => write!(f, "event input {} of node {}", p.port, p.node),
            Endpoint::EventOutput(p) => write!(f, "event output {} of node {}", p.port, p.node),
            Endpoint::SendFeed(p) => write!(f, "send feed into {}", Endpoint::EventInput(*p)),
        }
    }
}
