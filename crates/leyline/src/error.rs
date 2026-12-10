//! Typed errors.

use core::fmt;

use crate::desc::{Description, GroupId};
use crate::ids::{Endpoint, NodeId, ParamIndex, PortRef};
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
    /// A connection, feed, initial or carried parameter, or group names a
    /// node that is not in the description.
    UnknownNode(NodeId),
    /// A connection or feed names a port the node does not have. Event ports
    /// are reported as `EventInput`, `EventOutput` or `SendFeed`.
    NoSuchPort(Endpoint),
    /// A connection reaches past the application's input or output channels.
    AppChannelOutOfRange(Endpoint),
    /// The two ends of an audio connection have different channel counts.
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
    /// Audio or event connections form a cycle. One cycle is listed, in
    /// order.
    Cycle(Vec<NodeId>),
    /// More nodes than `max_nodes`.
    TooManyNodes {
        /// Nodes in the description.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// More audio connections than `max_connections`.
    TooManyConnections {
        /// Connections in the description.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// A node has more audio input or output ports than
    /// `max_ports_per_node`.
    TooManyPorts(NodeId),
    /// A port has more channels than `max_channels_per_port`.
    TooManyChannels(Endpoint),
    /// A node has more parameters than `max_params_per_node`.
    TooManyParams(NodeId),
    /// An initial or carried parameter is out of the node's range.
    NoSuchParam {
        /// The node.
        node: NodeId,
        /// The index.
        index: ParamIndex,
    },
    /// An audio or event connection needs a longer delay than
    /// `max_delay_frames`, and the policy is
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
    /// The audio fading capacity is full. Publish again after the current
    /// fades finish and [`collect`](crate::Control::collect) has run.
    FadeCapacity {
        /// Fading nodes this plan would need.
        nodes: u32,
        /// Fading connections this plan would need.
        connections: u32,
    },
    /// More mono audio delay lines than `max_delay_lines`, or no free line
    /// slot.
    TooManyDelayLines {
        /// Lines this plan would need.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// The audio delay lines would use more than `max_delay_bytes`.
    DelayMemory {
        /// Bytes this plan would need.
        needed: u64,
        /// The cap.
        max: u64,
    },
    /// Every plan place is in flight, even after collecting.
    PlanPoolExhausted,
    /// A node has more event inputs or outputs than
    /// `max_event_ports_per_node`.
    TooManyEventPorts(NodeId),
    /// More event connections, counting control feeds, than
    /// `max_event_connections`.
    TooManyEventConnections {
        /// Event connections.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// No free event-edge slot, because older plans in flight still hold
    /// them. Publish again after [`collect`](crate::Control::collect).
    EventSlotsBusy,
    /// An event input is fed by control twice.
    DuplicateSendFeed(PortRef),
    /// Event delay rings would use more than `max_event_delay_bytes`,
    /// counting rings that still exist.
    EventDelayMemory {
        /// Bytes needed.
        needed: u64,
        /// The cap.
        max: u64,
    },

    // ----- new in version 0.3 -----
    /// Two groups share an identity.
    DuplicateGroup(GroupId),
    /// A node is a member of two groups, or is listed twice in one, in which
    /// case `first` and `second` are equal.
    NodeInTwoGroups {
        /// The node.
        node: NodeId,
        /// The group that lists it first.
        first: GroupId,
        /// The group that lists it again.
        second: GroupId,
    },
    /// A gate is a member of a group, its own or another. Groups do not nest.
    GateInGroup {
        /// The group the gate decides.
        group: GroupId,
        /// The gate.
        gate: NodeId,
    },
    /// A path, audio or event, leaves the group and re-enters it.
    GroupNotConvex {
        /// The group.
        group: GroupId,
        /// The first node outside the group on such a path.
        via: NodeId,
    },
    /// Under [`RunOrder::Description`](crate::RunOrder::Description), the
    /// members of a group are not contiguous in description order.
    GroupNotContiguous(GroupId),
    /// More groups than `max_groups`.
    TooManyGroups {
        /// Groups in the description.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// More group memberships than `max_group_members`.
    TooManyGroupMembers {
        /// Memberships in the description.
        count: usize,
        /// The cap.
        cap: u32,
    },
    /// No free group slot, because older plans in flight still hold them.
    /// Publish again after [`collect`](crate::Control::collect).
    GroupSlotsBusy,
    /// Under [`RunOrder::Description`](crate::RunOrder::Description), a
    /// connection runs from a node to an earlier one. The first such
    /// connection is named: audio connections first, then event connections,
    /// each in description order.
    OutOfOrder {
        /// The connection's source.
        from: Endpoint,
        /// The connection's destination.
        to: Endpoint,
    },
    /// Under [`TapCrossing::AtAdoption`](crate::TapCrossing::AtAdoption), a
    /// plan scheduled with [`When::AtFrame`](crate::When::AtFrame) cannot
    /// finish growing its delay lines before its frame, even if the audio
    /// thread takes it at once.
    GrowthTooSlow {
        /// The blocks its growth takes.
        blocks: u32,
        /// Frames from now to the scheduled frame.
        frames_left: u64,
    },
    /// Under [`BusyRetap::Refuse`](crate::BusyRetap::Refuse), a tap change
    /// targets a connection that control cannot prove settled at the
    /// adoption frame.
    RetapWhileFading {
        /// The destination of the connection.
        to: Endpoint,
    },

    // ----- new in version 0.4 -----
    /// The plan's ghosts and inheriting replacements together exceed the
    /// retire capacity, [`Config::max_fading_nodes`](crate::Config::max_fading_nodes).
    /// Each inheriting replacement (see
    /// [`Node::adopts_from`](crate::Node::adopts_from)) takes one place,
    /// counted with the ghosts. Publish again after the current fades finish
    /// and [`collect`](crate::Control::collect) has run, or spread the
    /// replacements over several plans.
    InheritCapacity {
        /// Inheriting replacements this plan carries.
        inheriting: u32,
        /// Ghosts this plan carries.
        ghosts: u32,
        /// The cap: `max_fading_nodes`.
        cap: u32,
    },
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
            CompileError::TooManyEventPorts(id) => write!(f, "node {id} has too many event ports"),
            CompileError::TooManyEventConnections { count, cap } => {
                write!(f, "{count} event connections exceed the cap of {cap}")
            }
            CompileError::EventSlotsBusy => {
                write!(f, "every event-edge slot is held by a plan in flight")
            }
            CompileError::DuplicateSendFeed(p) => {
                write!(f, "{} is fed by control twice", Endpoint::EventInput(*p))
            }
            CompileError::EventDelayMemory { needed, max } => {
                write!(f, "event rings need {needed} bytes; the cap is {max}")
            }
            CompileError::DuplicateGroup(id) => write!(f, "group {id} is declared twice"),
            CompileError::NodeInTwoGroups {
                node,
                first,
                second,
            } => {
                if first == second {
                    write!(f, "node {node} is listed twice in group {first}")
                } else {
                    write!(f, "node {node} is in groups {first} and {second}")
                }
            }
            CompileError::GateInGroup { group, gate } => {
                write!(
                    f,
                    "the gate {gate} of group {group} is itself a group member"
                )
            }
            CompileError::GroupNotConvex { group, via } => {
                write!(
                    f,
                    "a path leaves group {group} through node {via} and re-enters it"
                )
            }
            CompileError::GroupNotContiguous(id) => {
                write!(
                    f,
                    "the members of group {id} are not contiguous in description order"
                )
            }
            CompileError::TooManyGroups { count, cap } => {
                write!(f, "{count} groups exceed the cap of {cap}")
            }
            CompileError::TooManyGroupMembers { count, cap } => {
                write!(f, "{count} group memberships exceed the cap of {cap}")
            }
            CompileError::GroupSlotsBusy => {
                write!(f, "every group slot is held by a plan in flight")
            }
            CompileError::OutOfOrder { from, to } => {
                write!(
                    f,
                    "the connection from {from} to {to} runs against description order"
                )
            }
            CompileError::GrowthTooSlow {
                blocks,
                frames_left,
            } => write!(
                f,
                "delay lines need {blocks} blocks to grow, but only {frames_left} frames remain"
            ),
            CompileError::RetapWhileFading { to } => {
                write!(
                    f,
                    "a delay change into {to} would land while it is still fading"
                )
            }
            CompileError::InheritCapacity {
                inheriting,
                ghosts,
                cap,
            } => write!(
                f,
                "{inheriting} inheriting replacements and {ghosts} ghosts exceed the cap of {cap}"
            ),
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

/// A send, parameter change, retraction, reset or seek failed. Nothing was
/// sent. **Replaces `ParamError`.**
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SendError {
    /// Nothing has been published yet.
    NoPlan,
    /// The latest plan has no node with this identity.
    UnknownNode(NodeId),
    /// The node has no such event input.
    NoSuchEventPort {
        /// The node.
        node: NodeId,
        /// The event input.
        port: u16,
    },
    /// The event input is not fed by control in the latest plan.
    NotFed {
        /// The node.
        node: NodeId,
        /// The event input.
        port: u16,
    },
    /// The node has no such parameter.
    NoSuchParam(ParamIndex),
    /// `Time::NowPlus(offset)` with `offset ≥ max_block`.
    OffsetOutOfRange(u32),
    /// The message queue is full. Counted in `Status::queue_full`.
    QueueFull,
    /// The room for timed sends, or the seek queue, is full. Counted in
    /// `Status::room_full`.
    RoomFull,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::NoPlan => write!(f, "nothing has been published"),
            SendError::UnknownNode(id) => write!(f, "node {id} is not in the latest plan"),
            SendError::NoSuchEventPort { node, port } => {
                write!(f, "node {node} has no event input {port}")
            }
            SendError::NotFed { node, port } => {
                write!(f, "event input {port} of node {node} is not fed")
            }
            SendError::NoSuchParam(i) => write!(f, "no parameter {i}"),
            SendError::OffsetOutOfRange(o) => write!(f, "offset {o} is not below max_block"),
            SendError::QueueFull => write!(f, "the message queue is full"),
            SendError::RoomFull => write!(f, "the room for timed sends is full"),
        }
    }
}

impl std::error::Error for SendError {}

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

/// [`Audio::queue_param`](crate::Audio::queue_param) or
/// [`Audio::queue_param_in_run`](crate::Audio::queue_param_in_run) found the
/// queue full: [`Config::audio_param_capacity`](crate::Config::audio_param_capacity)
/// values are already queued for the next call, or the capacity is 0.
/// Nothing was queued. Counted in [`Status`](crate::Status).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct QueueFull;

impl fmt::Display for QueueFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the audio parameter queue is full")
    }
}

impl std::error::Error for QueueFull {}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn group_errors_display() {
        let twice = CompileError::NodeInTwoGroups {
            node: NodeId(1),
            first: GroupId(2),
            second: GroupId(2),
        };
        assert!(twice.to_string().contains("listed twice"));
        let two = CompileError::NodeInTwoGroups {
            node: NodeId(1),
            first: GroupId(2),
            second: GroupId(3),
        };
        assert!(two.to_string().contains("in groups"));
        let slow = CompileError::GrowthTooSlow {
            blocks: 3,
            frames_left: 10,
        };
        assert!(slow.to_string().contains("3 blocks"));
        let order = CompileError::OutOfOrder {
            from: Endpoint::NodeOutput(NodeId(2).port(0)),
            to: Endpoint::NodeInput(NodeId(1).port(0)),
        };
        assert!(order.to_string().contains("description order"));
    }

    #[test]
    fn inherit_capacity_displays_its_counts() {
        let e = CompileError::InheritCapacity {
            inheriting: 3,
            ghosts: 2,
            cap: 4,
        };
        let s = e.to_string();
        assert!(s.contains("3 inheriting") && s.contains("2 ghosts") && s.contains("4"));
    }

    #[test]
    fn queue_full_displays() {
        assert!(QueueFull.to_string().contains("full"));
    }
}
