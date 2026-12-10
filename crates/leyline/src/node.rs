//! The trait the application's node type implements, and what a gate sees.

use crate::config::Env;
use crate::desc::GroupId;
use crate::ids::ParamIndex;
use crate::process::{ParamValue, Process};

/// The audio ports of a node: the channel count of each input port and of
/// each output port.
///
/// Input and output ports are numbered separately, from 0.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ports<'a> {
    /// The channel count of each input port.
    pub inputs: &'a [u16],
    /// The channel count of each output port.
    pub outputs: &'a [u16],
}

impl<'a> Ports<'a> {
    /// Builds a port list from channel counts.
    #[must_use]
    pub const fn new(inputs: &'a [u16], outputs: &'a [u16]) -> Self {
        Ports { inputs, outputs }
    }
}

impl Ports<'static> {
    /// No audio ports.
    pub const NONE: Ports<'static> = Ports {
        inputs: &[],
        outputs: &[],
    };
}

/// The event ports of a node.
///
/// Event ports are numbered from 0, separately from audio ports, and inputs
/// separately from outputs.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct EventPorts {
    /// Event inputs.
    pub inputs: u16,
    /// Event outputs.
    pub outputs: u16,
}

impl EventPorts {
    /// No event ports. Such a node behaves exactly as in version 1.
    pub const NONE: EventPorts = EventPorts {
        inputs: 0,
        outputs: 0,
    };

    /// `inputs` event inputs and `outputs` event outputs.
    #[must_use]
    pub const fn new(inputs: u16, outputs: u16) -> Self {
        EventPorts { inputs, outputs }
    }
}

/// The application's node type.
///
/// Implement it once, usually for an `enum` of every kind of node your
/// application has. The compiled plan then holds your values directly, with
/// no trait objects, and the call to [`Node::process`] is a `match`.
///
/// **New in version 2:** [`Event`](Node::Event) and
/// [`event_ports`](Node::event_ports). An application with no events writes
/// `type Event = ();`.
///
/// **New in version 0.3:** the provided methods
/// [`fade_on_replace`](Node::fade_on_replace), [`gate`](Node::gate) and
/// [`resume`](Node::resume). Existing implementations compile unchanged.
///
/// **New in version 0.4:** the provided methods
/// [`adopts_from`](Node::adopts_from) and [`adopt_from`](Node::adopt_from).
/// Existing implementations compile unchanged and behave as before.
///
/// # Threads
///
/// - The methods that describe a node run on the control thread, during
///   [`Control::publish`](crate::Control::publish): `ports`, `event_ports`,
///   `latency`, `param_count`, `param_default`, `compatible_with`,
///   `adopts_from`, `fade_on_insert`, `fade_on_replace` and `make_state`.
/// - [`process`](Node::process), [`is_silent`](Node::is_silent),
///   [`gate`](Node::gate), [`resume`](Node::resume) and
///   [`adopt_from`](Node::adopt_from) run on the audio thread. They must not
///   allocate, free, lock, wait or make system calls.
/// - The control thread may read a node value while the audio thread
///   processes it, so `Self: Sync` is required.
///
/// # Example
///
/// ```
/// use leyline::{Env, Node, ParamIndex, Ports, Process};
///
/// enum MyNode {
///     Gain,
///     Sine { freq: f64 },
/// }
///
/// enum MyState {
///     Gain,
///     Sine { phase: f64 },
/// }
///
/// impl Node for MyNode {
///     type State = MyState;
///     type Event = ();
///
///     fn ports(&self) -> Ports<'_> {
///         match self {
///             MyNode::Gain => Ports::new(&[2], &[2]),
///             MyNode::Sine { .. } => Ports::new(&[], &[2]),
///         }
///     }
///
///     fn param_count(&self) -> u16 {
///         match self {
///             MyNode::Gain => 1,
///             MyNode::Sine { .. } => 0,
///         }
///     }
///
///     fn param_default(&self, _index: ParamIndex) -> f64 {
///         1.0
///     }
///
///     fn compatible_with(&self, older: &Self) -> bool {
///         core::mem::discriminant(self) == core::mem::discriminant(older)
///     }
///
///     fn make_state(&self, _env: &Env) -> MyState {
///         match self {
///             MyNode::Gain => MyState::Gain,
///             MyNode::Sine { .. } => MyState::Sine { phase: 0.0 },
///         }
///     }
///
///     fn process(&self, state: &mut MyState, cx: &mut Process<'_>) {
///         match (self, state) {
///             (MyNode::Gain, MyState::Gain) => {
///                 let gain = cx.param(0) as f32;
///                 let (inputs, mut outputs) = cx.split();
///                 let input = inputs.port(0);
///                 let mut out = outputs.port(0);
///                 for ch in 0..out.channels() {
///                     let src = input.channel(ch);
///                     for (o, i) in out.channel(ch).iter_mut().zip(src) {
///                         *o = gain * *i;
///                     }
///                 }
///             }
///             (MyNode::Sine { freq }, MyState::Sine { phase }) => {
///                 let step = freq / f64::from(cx.env().sample_rate);
///                 let start = *phase;
///                 let mut outputs = cx.outputs();
///                 let mut out = outputs.port(0);
///                 let mut end = start;
///                 for ch in 0..out.channels() {
///                     let mut p = start;
///                     for s in out.channel(ch).iter_mut() {
///                         *s = (p * core::f64::consts::TAU).sin() as f32;
///                         p = (p + step).fract();
///                     }
///                     end = p;
///                 }
///                 *phase = end;
///             }
///             _ => unreachable!("a state always matches its node"),
///         }
///     }
/// }
/// ```
pub trait Node: Send + Sync + 'static {
    /// The mutable data of one instance, for example filter memory or a
    /// phase.
    ///
    /// It is created on the control thread by
    /// [`make_state`](Node::make_state), lives at a fixed address while the
    /// instance exists, and is dropped on the control thread.
    type State: Send + 'static;

    /// The events of this graph: what nodes push and read on event ports, and
    /// what [`Control::send`](crate::Control::send) delivers.
    ///
    /// - An app with no events writes `type Event = ();`.
    /// - For nodes from different authors to interoperate, use
    ///   `leyline_notes::NoteEvent`, or an enum that wraps it.
    ///
    /// Events are copied by value and never boxed. Keep the type small: every
    /// event buffer and ring is sized in units of it.
    type Event: Copy + Send + 'static;

    /// The node's audio ports and their channel counts.
    ///
    /// It is read once, when the node is compiled into a plan.
    fn ports(&self) -> Ports<'_>;

    /// The node's event ports. Read once, at compile time.
    ///
    /// The default is [`EventPorts::NONE`].
    fn event_ports(&self) -> EventPorts {
        EventPorts::NONE
    }

    /// The node's latency in frames, used for delay compensation.
    ///
    /// The default is 0.
    ///
    /// **Version 2 also uses it for events and parameters.** Something that
    /// reaches the node's input at frame `p` is assumed heard `latency`
    /// frames later at its output, like its audio. Event outputs are
    /// compensated as if they were audio outputs. Version 2 has no
    /// per-parameter or per-port latency.
    fn latency(&self) -> u32 {
        0
    }

    /// The number of parameters, numbered from 0.
    ///
    /// The default is 0.
    fn param_count(&self) -> u16 {
        0
    }

    /// The value parameter `index` takes in a fresh state.
    ///
    /// [`Description::set_initial_param`](crate::Description::set_initial_param)
    /// overrides it. The default is 0.
    fn param_default(&self, index: ParamIndex) -> f64 {
        let _ = index;
        0.0
    }

    /// May the state made for `older` be kept for `self`?
    ///
    /// This is asked when a node keeps its identity across two descriptions.
    /// `older` is the value from the latest published plan, and `self` is the
    /// new one.
    /// - If the answer is `true`, the state survives: it is the same value,
    ///   not a copy.
    /// - If the answer is `false` and [`adopts_from`](Node::adopts_from) is
    ///   `false` too, a fresh state is made, and the old instance fades out
    ///   as a ghost while the new one fades in (see
    ///   [`fade_on_replace`](Node::fade_on_replace)).
    /// - If the answer is `false` and `adopts_from` is `true`, a fresh state
    ///   is made that starts from the old one at the adoption frame (see
    ///   [`adopt_from`](Node::adopt_from)), and nothing fades.
    ///
    /// The ports may differ between `older` and `self`. Audio connections to
    /// ports that changed fade in and out like any other change of
    /// connections. An event input whose feeds change is told with
    /// [`ResetCause::FeedChanged`](crate::ResetCause::FeedChanged). An
    /// incompatible replacement that does not inherit tells the old
    /// instance's inputs
    /// [`ResetCause::Leaving`](crate::ResetCause::Leaving).
    fn compatible_with(&self, older: &Self) -> bool;

    /// May a replacement under the same identity start from the older
    /// instance's state?
    ///
    /// Asked on the control thread, during
    /// [`Control::publish`](crate::Control::publish), only when
    /// [`compatible_with(older)`](Node::compatible_with) is `false`. If it is
    /// `true`, the new state is made as usual ([`make_state`](Node::make_state),
    /// on control), and at the adoption frame the runner calls
    /// [`adopt_from`](Node::adopt_from) once, instead of fading the old
    /// instance out and the new one in. The default is `false`: today's
    /// behaviour.
    ///
    /// **An inheriting replacement**
    /// - Nothing fades because of it, whatever
    ///   [`fade_on_replace`](Node::fade_on_replace) says: no ghost for the old
    ///   instance and no fade-in of the new one. Its connections, the delay
    ///   lines of its outputs and its event connections continue from the
    ///   old instance's. Connections it gains or loses fade as any change of
    ///   connections does.
    /// - The old state is dropped later, on the control thread.
    /// - It takes one place of
    ///   [`Config::max_fading_nodes`](crate::Config::max_fading_nodes),
    ///   counted with the ghosts of its plan. A plan over that is refused with
    ///   [`CompileError::InheritCapacity`](crate::CompileError::InheritCapacity).
    /// - A plan replaced before it is adopted never calls `adopt_from`.
    ///
    /// **Plans not yet adopted.** If `older` was published in a plan that has
    /// not been adopted yet, the instance running at the adoption frame may
    /// be an older one still. The replacement inherits only if this method
    /// is `true` for `older` and for each such instance, and `adopt_from` is
    /// then called with whichever of them is running.
    fn adopts_from(&self, older: &Self) -> bool {
        let _ = older;
        false
    }

    /// Moves what the new state keeps from the older instance's state, at
    /// the adoption frame.
    ///
    /// Called on the audio thread, once, before the new instance's first
    /// [`process`](Node::process), after the older instance has processed
    /// every frame before the adoption frame, also when the adoption falls
    /// inside a block. The older instance does not run at or after that
    /// frame. It is called only when [`adopts_from`](Node::adopts_from) was
    /// `true`.
    ///
    /// **Realtime rules.** It must not allocate, free, lock, wait or make a
    /// system call: move or copy into memory both states already own.
    /// `older_state` is dropped later, on the control thread. The default
    /// does nothing.
    fn adopt_from(&self, state: &mut Self::State, older: &Self, older_state: &mut Self::State) {
        let _ = (state, older, older_state);
    }

    /// Whether this node's audio connections fade in when the node is
    /// inserted under a new identity. Event connections never fade.
    ///
    /// The default is `true`. Return `false` for sounds whose attack must stay
    /// sharp, such as a game's one-shot effects. Removal still fades out,
    /// unless the connection itself opts out with
    /// [`ConnectOptions`](crate::ConnectOptions).
    fn fade_on_insert(&self) -> bool {
        true
    }

    /// Whether this node's audio connections fade in when the node replaces
    /// an incompatible node under the same identity.
    ///
    /// The default is [`fade_on_insert`](Node::fade_on_insert), which keeps
    /// version 2's behaviour. An application that wants sharp insertions but
    /// smooth replacements returns `false` from `fade_on_insert` and `true`
    /// here.
    fn fade_on_replace(&self) -> bool {
        self.fade_on_insert()
    }

    /// Makes a fresh state.
    ///
    /// It is called on the control thread only, during
    /// [`Control::publish`](crate::Control::publish), after the description
    /// has passed every check. Allocate everything the state will ever need
    /// here.
    fn make_state(&self, env: &Env) -> Self::State;

    /// Processes one run of [`Process::frames`] frames.
    ///
    /// **Realtime rules.** It must not allocate, free, lock, wait or make a
    /// system call.
    ///
    /// **What it must do**
    /// - Read its inputs and parameters, and update `state`.
    /// - **Write every frame of every audio output channel.** Output buffers
    ///   hold stale data. In debug builds they hold NaN, so a skipped frame
    ///   is heard.
    /// - Read its event inputs and push to its event outputs through `cx`
    ///   (see [`Process::parts`]). A node that keeps notes sounding should
    ///   release them when it reads an
    ///   [`Incoming::Reset`](crate::Incoming::Reset).
    ///
    /// **When it is called**
    /// - A block whose adoption point falls inside it, or one longer than
    ///   [`Config::max_block`](crate::Config::max_block), is processed as
    ///   several shorter runs. With groups and
    ///   [`Config::gate_period`](crate::Config::gate_period), runs are also
    ///   cut at multiples of the period.
    /// - [`Process::frame`] tells where each run starts.
    fn process(&self, state: &mut Self::State, cx: &mut Process<'_, Self::Event>);

    /// Whether this instance has stopped sounding.
    ///
    /// The engine asks this on the audio thread of a node that has left the
    /// graph and is fading out. If it returns `true`, the ghost is released
    /// at once instead of at the end of its fade. It must follow the same
    /// realtime rules as [`process`](Node::process).
    ///
    /// The default is `false`: a ghost always fades out completely.
    fn is_silent(&self, state: &Self::State) -> bool {
        let _ = state;
        false
    }

    /// Called on the audio thread at each decision point of every group this
    /// node gates. `true` runs the group, `false` suspends it.
    ///
    /// It runs before any node of the run starting at the decision frame. It
    /// sees the gate's own state and parameters (see [`GateContext`]); a
    /// parameter change on the gate is how the application wakes a group.
    /// Realtime rules apply. The default is `true`.
    fn gate(&self, state: &Self::State, cx: &GateContext<'_>) -> bool {
        let _ = (state, cx);
        true
    }

    /// Called on the audio thread before the first `process` after this
    /// instance was suspended.
    ///
    /// By then, the parameter changes due during the suspension have been
    /// applied, and each fed event input holds one
    /// [`ResetCause::Suspended`](crate::ResetCause::Suspended) at frame 0.
    /// Realtime rules apply. The default does nothing.
    fn resume(&self, state: &mut Self::State, resume: Resume) {
        let _ = (state, resume);
    }
}

/// The parameter records a gate reads. The runner implements it over the
/// gate's records as recorded at the decision frame.
pub(crate) trait GateParams {
    /// Every parameter's target, as [`Process::params`] returns them.
    fn targets(&self) -> &[f64];
    /// One parameter's target, as [`Process::param`] returns it.
    fn target(&self, index: ParamIndex) -> f64;
    /// One parameter's record, as [`Process::param_value`] returns it.
    fn value(&self, index: ParamIndex) -> ParamValue;
}

/// What a gate sees when it decides. See [`Node::gate`].
pub struct GateContext<'a> {
    group: GroupId,
    frame: u64,
    adopted_at: u64,
    suspended_for: Option<u64>,
    params: &'a (dyn GateParams + 'a),
}

impl<'a> GateContext<'a> {
    /// A context for a decision of `group` at `frame`.
    pub(crate) fn new(
        group: GroupId,
        frame: u64,
        adopted_at: u64,
        suspended_for: Option<u64>,
        params: &'a (dyn GateParams + 'a),
    ) -> Self {
        GateContext {
            group,
            frame,
            adopted_at,
            suspended_for,
            params,
        }
    }

    /// The group being decided.
    #[must_use]
    pub fn group(&self) -> GroupId {
        self.group
    }

    /// The engine frame of the decision.
    #[must_use]
    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// The engine frame at which the running plan was actually adopted: the
    /// frame its first run started. See [`Process::adopted_at`].
    #[must_use]
    pub fn adopted_at(&self) -> u64 {
        self.adopted_at
    }

    /// Frames the group has been suspended, or `None` if it is running.
    #[must_use]
    pub fn suspended_for(&self) -> Option<u64> {
        self.suspended_for
    }

    /// As [`Process::param`], under
    /// [`Config::param_visibility`](crate::Config::param_visibility): under
    /// `AfterRun`, the last change before the decision frame; under
    /// `FromRunStart`, also a change at it.
    #[must_use]
    pub fn param(&self, index: ParamIndex) -> f64 {
        self.params.target(index)
    }

    /// Every parameter's value, as [`param`](Self::param) gives them.
    #[must_use]
    pub fn params(&self) -> &[f64] {
        self.params.targets()
    }

    /// As [`Process::param_value`]: the target, the ramp and the frame the
    /// change started.
    #[must_use]
    pub fn param_value(&self, index: ParamIndex) -> ParamValue {
        self.params.value(index)
    }
}

/// How long an instance was suspended. See [`Node::resume`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Resume {
    /// Frames skipped.
    pub frames: u64,
    /// The engine frame at which it stopped running.
    pub since: u64,
}

impl Resume {
    /// A resume after `frames` frames suspended from `since`.
    pub(crate) const fn new(frames: u64, since: u64) -> Self {
        Resume { frames, since }
    }
}
