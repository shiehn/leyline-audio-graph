//! The audio half: what the application calls from its device callback.

use core::fmt;

use crate::config::Config;
use crate::node::Node;
use crate::runner::Engine;
use crate::sync::Arc;

/// The application's buffers for one call: non-interleaved `f32` channels.
///
/// **Outputs**
/// - Every output channel's first `frames` samples are overwritten.
/// - Outputs are zeroed at the start of the call, then every contribution is
///   added. So a lone `-0.0` reaching an application output becomes `+0.0`,
///   unlike a node input, where the first contribution is copied (see
///   [`ConnectOptions`](crate::ConnectOptions)).
/// - Channels the graph does not feed are zeroed.
/// - A channel shorter than `frames` is written over its own length, and the
///   graph's timing is kept.
///
/// **Inputs**
/// - A missing input channel reads as silence.
/// - A channel shorter than `frames` is padded with silence.
///
/// ```
/// let input = [0.0_f32; 64];
/// let mut left = [0.0_f32; 64];
/// let mut right = [0.0_f32; 64];
/// let inputs: [&[f32]; 1] = [&input];
/// let mut outputs: [&mut [f32]; 2] = [&mut left, &mut right];
/// let io = leyline::Io::new(64, &inputs, &mut outputs);
/// assert_eq!(io.frames, 64);
/// ```
pub struct Io<'a, 'b> {
    /// Frames in this call.
    ///
    /// Any number is accepted. Calls longer than
    /// [`Config::max_block`] are processed in runs of at most that length.
    pub frames: usize,
    /// The application's input channels.
    pub inputs: &'a [&'b [f32]],
    /// The application's output channels.
    pub outputs: &'a mut [&'b mut [f32]],
}

impl<'a, 'b> Io<'a, 'b> {
    /// Bundles the buffers for one call.
    pub fn new(frames: usize, inputs: &'a [&'b [f32]], outputs: &'a mut [&'b mut [f32]]) -> Self {
        Io {
            frames,
            inputs,
            outputs,
        }
    }
}

impl fmt::Debug for Io<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Io")
            .field("frames", &self.frames)
            .field("inputs", &self.inputs.len())
            .field("outputs", &self.outputs.len())
            .finish()
    }
}

/// What a call to [`Audio::process`] did.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Processed {
    /// A plan rendered at least part of the call.
    Rendered,
    /// Control owns the engine (see
    /// [`Control::try_take`](crate::Control::try_take)). Silence was written,
    /// and the call was counted.
    SilentControlOwns,
    /// No plan has taken over yet. Silence was written.
    SilentNoPlan,
}

/// The audio half of an engine. Call [`process`](Audio::process) from your
/// device callback or render loop.
///
/// **Dropping it.** Normally [`Control`](crate::Control) is dropped or shut
/// down first, and frees everything on its own thread, so dropping `Audio`
/// then frees nothing. If `Audio` is the last half alive, dropping it frees
/// the remaining plans and states on the current thread, which is **not**
/// realtime-safe.
pub struct Audio<N: Node> {
    engine: Arc<Engine<N>>,
}

impl<N: Node> Audio<N> {
    pub(crate) fn new(engine: Arc<Engine<N>>) -> Self {
        Audio { engine }
    }

    /// Renders one call into `io`, overwriting every output frame.
    ///
    /// **Realtime-safe.** It never allocates, frees, locks, waits or makes a
    /// system call. The only code it runs that it does not own is your
    /// nodes' [`process`](crate::Node::process),
    /// [`is_silent`](crate::Node::is_silent), [`gate`](crate::Node::gate) and
    /// [`resume`](crate::Node::resume).
    ///
    /// **What it does**
    /// - It adopts a newly published plan at the next block start, or exactly
    ///   at its [`When::AtFrame`](crate::When::AtFrame) frame, splitting the
    ///   call there. Under
    ///   [`TapCrossing::AtAdoption`](crate::TapCrossing::AtAdoption) it first
    ///   lets the plan's delay lines finish growing.
    /// - It asks gates whether their groups run, at each decision point (see
    ///   [`Config::gate_period`]), and skips suspended groups.
    /// - It applies parameter changes and returns finished resources to
    ///   control.
    /// - If control has taken ownership, it writes silence and returns
    ///   [`Processed::SilentControlOwns`].
    pub fn process(&mut self, io: Io<'_, '_>) -> Processed {
        self.engine.callback(io)
    }

    /// The engine frame at the end of the last call: the total frames
    /// rendered.
    #[must_use]
    pub fn frame(&self) -> u64 {
        self.engine.core.stats.frame()
    }

    /// The engine's configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.engine.core.config
    }
}

impl<N: Node> fmt::Debug for Audio<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Audio")
            .field("frame", &self.frame())
            .finish_non_exhaustive()
    }
}
