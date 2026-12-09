//! Typed errors.

use core::fmt;

use crate::desc::Description;
use crate::ids::{Endpoint, NodeId, ParamIndex};
use crate::node::Node;

/// A [`Config`](crate::Config) cap is out of range.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigError {
    /// The sample rate is outside 8,000 to 192,000 Hz.
    SampleRate(u32),
    /// `max_block` is outside 1 to 8,192.
    MaxBlock(u32),
    /// The named cap must not be zero.
    Zero(&'static str),
    /// The named cap is above its limit.
    TooLarge(&'static str),
    /// `plan_depth` is outside 3 to 64.
    PlanDepth(u8),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::SampleRate(r) => {
                write!(f, "sample rate {r} Hz is outside 8000..=192000")
            }
            ConfigError::MaxBlock(b) => write!(f, "max_block {b} is outside 1..=8192"),
            ConfigError::Zero(name) => write!(f, "{name} must not be zero"),
            ConfigError::TooLarge(name) => write!(f, "{name} is above its limit"),
            ConfigError::PlanDepth(d) => write!(f, "plan_depth {d} is outside 3..=64"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// A description cannot be compiled. Nothing has changed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompileError {
    /// Two nodes share an identity.
    DuplicateNode(NodeId),
    /// A connection or an initial parameter names a node that is not in the
    /// description.
    UnknownNode(NodeId),
    /// A connection names a port the node does not have.
    NoSuchPort(Endpoint),
    /// A connection reaches past the application's input or output channels.
    AppChannelOutOfRange(Endpoint),
    /// The two ends of a connection have different channel counts.
    ChannelMismatch {
        /// The source.
        from: Endpoint,
        /// The destination.
        to: Endpoint,
        /// Channels at the source.
        from_channels: u16,
        /// Channels at the destination.
        to_channels: u16,
    },
    /// The connections form a cycle. One cycle is listed, in order.
    Cycle(Vec<NodeId>),
    /// More nodes than `max_nodes`.
    TooManyNodes {
        /// Nodes in the description.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// More connections than `max_connections`.
    TooManyConnections {
        /// Connections in the description.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// A node has more input or output ports than `max_ports_per_node`.
    TooManyPorts(NodeId),
    /// A port has more channels than `max_channels_per_port`.
    TooManyChannels(Endpoint),
    /// A node has more parameters than `max_params_per_node`.
    TooManyParams(NodeId),
    /// An initial parameter is out of the node's range.
    NoSuchParam {
        /// The node.
        node: NodeId,
        /// The index.
        index: ParamIndex,
    },
    /// A path needs a longer delay than `max_delay_frames`, and the policy is
    /// [`DelayOverflow::Refuse`](crate::DelayOverflow::Refuse).
    DelayTooLong {
        /// The input that would need the delay.
        to: Endpoint,
        /// The delay it needs, in frames.
        needed: u64,
        /// The cap.
        max: u32,
    },
    /// The graph needs more latency than `fixed_latency`.
    FixedLatencyExceeded {
        /// The latency the graph needs.
        needed: u64,
        /// The fixed latency.
        fixed: u32,
    },
    /// The fading capacity is full. Publish again after the current fades
    /// finish and [`collect`](crate::Control::collect) has run.
    FadeCapacity {
        /// Fading nodes this plan would need.
        nodes: u32,
        /// Fading connections this plan would need.
        connections: u32,
    },
    /// More mono delay lines than `max_delay_lines`, or no free line slot.
    TooManyDelayLines {
        /// Lines this plan would need.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// The delay lines would use more than `max_delay_bytes`.
    DelayMemory {
        /// Bytes this plan would need.
        needed: u64,
        /// The cap.
        max: u64,
    },
    /// Every plan place is in flight, even after collecting.
    PlanPoolExhausted,
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompileError::DuplicateNode(id) => write!(f, "node {id} is added twice"),
            CompileError::UnknownNode(id) => write!(f, "node {id} is not in the description"),
            CompileError::NoSuchPort(e) => write!(f, "{e} does not exist"),
            CompileError::AppChannelOutOfRange(e) => write!(f, "{e} is out of range"),
            CompileError::ChannelMismatch {
                from,
                to,
                from_channels,
                to_channels,
            } => write!(
                f,
                "{from} has {from_channels} channels but {to} has {to_channels}"
            ),
            CompileError::Cycle(ids) => {
                write!(f, "cycle:")?;
                for id in ids {
                    write!(f, " {id} ->")?;
                }
                match ids.first() {
                    Some(first) => write!(f, " {first}"),
                    None => Ok(()),
                }
            }
            CompileError::TooManyNodes { count, cap } => {
                write!(f, "{count} nodes exceed the cap of {cap}")
            }
            CompileError::TooManyConnections { count, cap } => {
                write!(f, "{count} connections exceed the cap of {cap}")
            }
            CompileError::TooManyPorts(id) => write!(f, "node {id} has too many ports"),
            CompileError::TooManyChannels(e) => write!(f, "{e} has too many channels"),
            CompileError::TooManyParams(id) => write!(f, "node {id} has too many parameters"),
            CompileError::NoSuchParam { node, index } => {
                write!(f, "node {node} has no parameter {index}")
            }
            CompileError::DelayTooLong { to, needed, max } => {
                write!(f, "{to} needs a delay of {needed} frames; the cap is {max}")
            }
            CompileError::FixedLatencyExceeded { needed, fixed } => {
                write!(
                    f,
                    "the graph needs {needed} frames of latency; fixed at {fixed}"
                )
            }
            CompileError::FadeCapacity { nodes, connections } => write!(
                f,
                "fading capacity is full ({nodes} nodes, {connections} connections would fade)"
            ),
            CompileError::TooManyDelayLines { count, cap } => {
                write!(f, "{count} delay lines exceed the cap of {cap}")
            }
            CompileError::DelayMemory { needed, max } => {
                write!(f, "delay lines need {needed} bytes; the cap is {max}")
            }
            CompileError::PlanPoolExhausted => write!(f, "every plan place is in flight"),
        }
    }
}

impl std::error::Error for CompileError {}

/// [`Control::publish`](crate::Control::publish) failed.
///
/// The description is handed back unchanged, and nothing changed in the
/// engine.
pub struct PublishError<N: Node> {
    /// Why the description was refused.
    pub error: CompileError,
    /// The description, returned so it can be fixed and published again.
    pub description: Description<N>,
}

impl<N: Node> fmt::Debug for PublishError<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublishError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<N: Node> fmt::Display for PublishError<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "publish refused: {}", self.error)
    }
}

impl<N: Node> std::error::Error for PublishError<N> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// [`Control::set_param`](crate::Control::set_param) failed. Nothing was sent.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParamError {
    /// The latest published plan has no node with this identity.
    UnknownNode(NodeId),
    /// The node has no parameter with this index.
    NoSuchParam(ParamIndex),
    /// The offset is not below `max_block`.
    OffsetOutOfRange(u32),
    /// Either the queue or the hold list for changes that wait for a plan is
    /// full. Each case is counted in [`Status`](crate::Status). Retry after
    /// the audio thread has run.
    QueueFull,
    /// Nothing has been published yet.
    NoPlan,
}

impl fmt::Display for ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParamError::UnknownNode(id) => write!(f, "node {id} is not in the latest plan"),
            ParamError::NoSuchParam(i) => write!(f, "no parameter {i}"),
            ParamError::OffsetOutOfRange(o) => write!(f, "offset {o} is not below max_block"),
            ParamError::QueueFull => write!(f, "the parameter queue or hold list is full"),
            ParamError::NoPlan => write!(f, "nothing has been published"),
        }
    }
}

impl std::error::Error for ParamError {}

/// [`Control::try_take`](crate::Control::try_take) could not take ownership.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TakeError {
    /// A callback is running right now. Retry. After the device has stopped,
    /// this can only happen while a stray callback is running.
    CallbackRunning,
}

impl fmt::Display for TakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TakeError::CallbackRunning => write!(f, "an audio callback is running"),
        }
    }
}

impl std::error::Error for TakeError {}
