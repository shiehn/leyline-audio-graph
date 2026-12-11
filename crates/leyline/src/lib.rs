//! # leyline
//!
//! The *mechanism* of a realtime audio graph. It covers:
//! - compiling a description of nodes and connections into an immutable plan;
//! - delay compensation, with connections inside or outside it;
//! - keeping each node's state across edits;
//! - handing new plans to the audio thread without locks;
//! - timed delivery of parameter changes and of application-defined events
//!   between nodes;
//! - parameter values set from the audio thread for the next call, and
//!   values a plan carries for its nodes;
//! - groups of nodes that a gate node may suspend.
//!
//! It ships no DSP, no node kinds, no audio device, no files and no clock. It
//! counts frames. Your application defines the nodes, usually as one `enum`,
//! and calls [`Audio::process`] from its own device callback or render loop.
//!
//! ## The two halves
//!
//! [`new`] returns a [`Control`] and an [`Audio`]:
//!
//! - **Control** runs on any one thread at a time.
//!   - It builds a [`Description`] and calls [`Control::publish`], which
//!     compiles the description, creates fresh node states and hands the plan
//!     over.
//!   - It sends parameter changes with [`Control::set_param`] and events with
//!     [`Control::send`], and calls [`Control::collect`] to free what the
//!     audio thread has returned.
//!   - States are created and dropped only here.
//! - **Audio** runs in the realtime callback. [`Audio::process`]:
//!   - adopts new plans at a block start or at an exact frame;
//!   - applies parameter changes, from control and from
//!     [`Audio::queue_param`];
//!   - asks gates whether their groups run;
//!   - runs the nodes and writes the outputs.
//!
//!   It never allocates, frees, locks or makes a system call.
//!
//! ## Timed delivery
//!
//! Control sends events and parameter changes at a [`Time`]:
//! - a heard frame, converted per node by its lead;
//! - a processing frame;
//! - [`Time::Now`], or [`Time::NowPlus`] an offset.
//!
//! **Delivery does not depend on how blocks are cut** when all of these hold:
//! 1. every send arrives before it is due;
//! 2. no event buffer refuses a push or defers an item;
//! 3. plans are adopted with [`When::AtFrame`];
//! 4. no event reaches a suspended group member (those are dropped, counted
//!    and replaced by [`ResetCause::Suspended`]).
//!
//! `Now`, `NowPlus`, late sends, refusals and deferrals are outside this
//! guarantee.
//!
//! ## The lead
//!
//! The lead seen through a connection `e` from node `u` to `w` is
//! `latency(u) + tap(e) + lead(w)`, with the lead of an application output
//! being 0. A node's lead is:
//! 1. `L - t(u)` if it reaches an application output through **aligned**
//!    connections only: the graph's total latency minus the node's input
//!    arrival time;
//! 2. the **largest** path value, if it reaches an output only through paths
//!    that contain an unaligned connection (see [`Align`]); events and
//!    parameters sent with [`Time::Heard`] to it are timed for its slowest
//!    path;
//! 3. 0 for a node that reaches no application output.
//!
//! It assumes the node's latency applies to its events and parameters as it
//! does to its audio input. See [`Control::lead`] and
//! [`PlanInfo::max_lead`].
//!
//! ## Recommended settings for a music app
//!
//! **Set [`Config::fixed_latency`] to `Some(L)`.** The graph's total latency
//! then stays at `L` frames whatever the user inserts. Your transport
//! compensation never changes, and the app outputs never shift in time when a
//! plug-in with latency is added or removed. Choose `L` larger than the worst
//! plug-in chain you expect. A description that would need more is refused
//! with [`CompileError::FixedLatencyExceeded`].
//!
//! ```
//! let mut config = leyline::Config::new(48_000, 256);
//! config.fixed_latency = Some(4_800); // 100 ms of headroom for plug-in latency
//! assert!(config.validate().is_ok());
//! ```
//!
//! For a game or a live tool, the default `None` gives the smallest latency
//! the graph allows.
//!
//! ## What happens on an edit
//!
//! **Node states**
//! - A node whose identity stays and whose new value says it is
//!   [`Node::compatible_with`] the old one keeps its state. It is the same
//!   value at the same address.
//! - A new identity gets a fresh state.
//! - An incompatible change crossfades: the old instance becomes a *ghost* and
//!   fades out while the new one fades in.
//! - An incompatible change whose new value [`Node::adopts_from`] the old one
//!   *inherits* instead: the new state is made on control, and at the
//!   adoption frame [`Node::adopt_from`] moves what it keeps from the old
//!   state, on the audio thread. Nothing fades because of it; its
//!   connections and the delay lines of its outputs continue; the old state
//!   is dropped on control. Each inheriting replacement takes one place of
//!   [`Config::max_fading_nodes`], counted with the ghosts, or the plan is
//!   refused with [`CompileError::InheritCapacity`].
//! - A node that leaves the graph is faded out as a ghost over
//!   [`Config::fade_frames`] and then released. It is released at once if it
//!   cannot be heard, if it is asleep in a suspended group, or as soon as
//!   [`Node::is_silent`] says so.
//! - A plan may carry parameter values ([`Description::set_param`]). A node
//!   with one takes it at the adoption frame, whether its state is kept,
//!   inheriting or fresh.
//!
//! **Connections**
//! - Added audio connections fade in, and removed ones fade out.
//! - A node may opt out with [`Node::fade_on_insert`], and separately for
//!   replacements with [`Node::fade_on_replace`]. A single connection may opt
//!   out with [`ConnectOptions`]. With [`Config::fade_first_plan`] false, the
//!   first plan starts at full level.
//! - When the fading capacity is full, `publish` refuses with
//!   [`CompileError::FadeCapacity`]. A fade is never cut short.
//! - [`Config::fade_placement`] chooses whether a fade sits where the
//!   destination reads, or at the source before the delay.
//!
//! **Delay compensation**
//! - Every aligned path into a node is delayed so that its inputs line up
//!   with the latest one. An unaligned connection is never delayed.
//! - A change of delay is a crossfade between the old and the new tap. Under
//!   [`TapCrossing::AtAdoption`] it crosses at the adoption frame, which a
//!   node reads with [`Process::adopted_at`].
//! - A delay line that must grow gets its larger ring allocated on the control
//!   thread. The audio thread copies the history across in steps of at most
//!   [`Config::max_block`] samples per line per block, and the old tap keeps
//!   playing until the copy is complete.
//! - The worst case is [`Config::worst_case_growth_blocks`] blocks.
//! - A tap that grows on a line without history reads by
//!   [`Config::fresh_line`]: silence, history written ahead of adoption, or
//!   the undelayed signal until the line is filled.
//! - A delay over [`Config::max_delay_frames`] is refused by default. See
//!   [`DelayOverflow`].
//!
//! **Groups**
//! - A plan that changes a group's member set runs the group from its
//!   adoption frame, waking it if it was suspended (counted). The gate decides
//!   again at the next decision point. See [`Description::group`].
//!
//! **Host state that switches with a plan**
//! - [`Audio::process_with`] is `process` with a callback, called on the audio
//!   thread at the frame the call adopts a plan: after the old plan's last
//!   frame and before any node of the new plan runs. It receives an
//!   [`Adoption`]. What it writes is read by the new plan's nodes from that
//!   frame on.
//! - A call adopts one plan at most, so it runs at most once per call. It must
//!   not allocate, free, lock, block or make a system call.
//! - [`Offline::render_with`] calls it at the same frames.
//!
//! ## Parameters
//!
//! [`Control::set_param`] addresses a node *instance*: the identity, resolved
//! at the time of the call against the latest published plan.
//! - A change is a [`Change::Step`] or a [`Change::Ramp`]. Smoothing is the
//!   node's job: it reads the target and the length.
//! - If that instance is running, a change at [`Time::NowPlus`] applies in the
//!   next block, at the offset you give.
//! - If it exists only in a plan that has not been adopted yet, the change
//!   waits for that plan.
//! - Changes are never dropped silently. A full queue returns
//!   [`SendError::QueueFull`], and a full room for waiting changes returns
//!   [`SendError::RoomFull`]. Each case is counted in [`Status`].
//! - [`Config::param_visibility`] chooses whether a change at a run's first
//!   frame is visible through [`Process::param`] in that run.
//!
//! ### From the audio thread
//!
//! Some hosts drain their own command ring on the audio thread at the start
//! of each call, and only then know where a value lands. Between calls they
//! queue what they find with [`Audio::queue_param`], from the next call's
//! first frame, or [`Audio::queue_param_in_run`], at an offset into it:
//! - A value names the plan whose table it changes. It reaches that plan if
//!   it runs at the call's first frame, or if the call adopts it, from the
//!   adoption frame and after the plan's carried values. A value for any
//!   other plan, an unknown node or an unknown index is discarded and
//!   counted.
//! - A run-start value is visible through [`Process::param`] from the
//!   call's first frame, whatever [`Config::param_visibility`] says.
//! - A later value for the same parameter supersedes values queued at its
//!   offset or later. Applied values hold in later calls.
//! - The queue holds [`Config::audio_param_capacity`] values, allocated at
//!   creation, and empties at every call. A value past it is refused with
//!   [`QueueFull`] and counted. Queueing never blocks or allocates.
//!
//! ## Offline rendering, and bit-exactness
//!
//! [`Offline`] drives the same plan and the same node code from your own loop.
//! Offline and live output are equal, bit for bit, when all of these hold:
//! - the descriptions are the same, with [`When::AtFrame`] adoption frames;
//! - the same messages are drained in the same blocks;
//! - the same values are queued from the audio thread before the same calls,
//!   or before the same offline renders;
//! - a callback given to [`Audio::process_with`] and one given to
//!   [`Offline::render_with`] do the same;
//! - the sequence of block lengths is the same, unless your nodes do not
//!   depend on it;
//! - with groups and [`Config::gate_period`] `None`, the sequence of call
//!   lengths is the same, whatever your nodes do;
//! - under [`TapCrossing::AtAdoption`], no adoption is counted late;
//! - under [`FreshLine::Prefill`], no prefill is counted short;
//! - the build and the machine are the same;
//! - **the floating-point environment is the same.**
//!
//! Some platforms run device threads with denormals flushed to zero. If yours
//! does, your offline thread must do the same. This crate does not change the
//! floating-point mode for you.
//!
//! ## Caps
//!
//! Everything the audio thread touches is sized at creation from [`Config`].
//! A description over a cap is refused with a typed error, and nothing
//! changes. Tables are never grown.
//!
//! ## Platforms
//!
//! - It runs on macOS, Windows, Linux, Android and iOS.
//! - It runs on wasm32 with control and audio on **one thread**, which is
//!   required, because nothing ever waits. Threads with shared memory are
//!   optional.
//! - It needs no CPU feature and uses only `std`.
//!
//! ## Safety
//!
//! `unsafe` is used only in:
//! - the lock-free ring and mailbox;
//! - the cells that hold node states, delay lines, group slots and
//!   audio-private records;
//! - the split borrow of a plan's buffer arena.
//!
//! Each block states why it is sound. The protocols are checked with `loom`,
//! and the tests that exercise them pass under Miri.

mod sync;

mod config;
mod error;
mod ids;
mod mailbox;
mod owner;
mod ring;

mod desc;
mod event;
mod fade;
mod node;
mod plan;
mod process;
mod time;

mod compile;

mod delay;
mod params;
mod shared;

mod audio;
mod control;
mod offline;
mod runner;

#[cfg(all(test, loom))]
mod loom_models;

pub use crate::audio::{Adoption, Audio, Io, Processed};
pub use crate::config::{
    BusyRetap, Config, DelayOverflow, Env, FadePlacement, FreshLine, ParamVisibility, RunOrder,
    SilentTurn, TapCrossing,
};
pub use crate::control::{
    Collected, Control, DeliveryStats, GroupStats, PushStats, Retract, Status, Stopped,
};
pub use crate::desc::{
    Align, ConnectOptions, Description, EventConnectOptions, GroupId, NodeOptions,
};
pub use crate::error::{CompileError, ConfigError, PublishError, QueueFull, SendError, TakeError};
pub use crate::event::{
    EventIn, EventInputs, EventOutput, EventOutputs, Incoming, PushError, ResetCause,
};
pub use crate::ids::{Endpoint, NodeId, ParamIndex, PlanId, PortRef};
pub use crate::node::{EventPorts, GateContext, Node, Ports, Resume};
pub use crate::offline::Offline;
pub use crate::plan::{PlanInfo, When};
pub use crate::process::{Input, Inputs, Output, Outputs, ParamEvent, ParamValue, Parts, Process};
pub use crate::time::{Change, Time};

/// Creates an engine from `config` and returns its two halves.
///
/// Every table the audio thread will ever touch is allocated here, sized from
/// the caps in `config`. No plan is running yet. Until the first
/// [`Control::publish`] is adopted, [`Audio::process`] writes silence and
/// returns [`Processed::SilentNoPlan`].
///
/// # Errors
///
/// Returns a [`ConfigError`] if `config` fails [`Config::validate`].
pub fn new<N: Node>(config: Config) -> Result<(Control<N>, Audio<N>), ConfigError> {
    control::create(config)
}

/// Compiles the repository's README.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct Readme;
