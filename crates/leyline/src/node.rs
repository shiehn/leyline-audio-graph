//! The trait the application's node type implements.

use crate::config::Env;
use crate::ids::ParamIndex;
use crate::process::Process;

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
    /// No ports at all.
    pub const NONE: Ports<'static> = Ports {
        inputs: &[],
        outputs: &[],
    };
}

/// The application's node type.
///
/// Implement it once, usually for an `enum` of every kind of node your
/// application has. The compiled plan then holds your values directly, with
/// no trait objects, and the call to [`Node::process`] is a `match`.
///
/// # Threads
///
/// - The methods that describe a node run on the control thread, during
///   [`Control::publish`](crate::Control::publish): `ports`, `latency`,
///   `param_count`, `param_default`, `compatible_with`, `fade_on_insert` and
///   `make_state`.
/// - [`process`](Node::process) and [`is_silent`](Node::is_silent) run on the
///   audio thread. They must not allocate, free, lock, wait or make system
///   calls.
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

    /// The node's audio ports and their channel counts.
    ///
    /// It is read once, when the node is compiled into a plan.
    fn ports(&self) -> Ports<'_>;

    /// The node's latency in frames, used for delay compensation.
    ///
    /// The default is 0.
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
    /// - If the answer is `false`, a fresh state is made, and the old instance
    ///   fades out as a ghost while the new one fades in.
    ///
    /// The ports may differ between `older` and `self`. Connections to ports
    /// that changed fade in and out like any other change of connections.
    fn compatible_with(&self, older: &Self) -> bool;

    /// Whether this node's connections fade in when the node is inserted.
    ///
    /// The default is `true`. Return `false` for sounds whose attack must stay
    /// sharp, such as a game's one-shot effects. Removal still fades out,
    /// unless the connection itself opts out with
    /// [`ConnectOptions`](crate::ConnectOptions).
    fn fade_on_insert(&self) -> bool {
        true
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
    /// - **Write every frame of every output channel.** Output buffers hold
    ///   stale data. In debug builds they hold NaN, so a skipped frame is
    ///   heard.
    ///
    /// **When it is called**
    /// - A block whose adoption point falls inside it, or one longer than
    ///   [`Config::max_block`](crate::Config::max_block), is processed as
    ///   several shorter runs.
    /// - [`Process::frame`] tells where each run starts.
    fn process(&self, state: &mut Self::State, cx: &mut Process<'_>);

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
}
