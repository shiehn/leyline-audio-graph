//! Offline rendering: the same plans and node code, driven by the
//! application's own loop, with no device.

use core::fmt;

use crate::audio::{Adoption, Audio, Io, Processed};
use crate::config::Config;
use crate::control::Control;
use crate::error::{ConfigError, QueueFull};
use crate::ids::{NodeId, ParamIndex, PlanId};
use crate::node::Node;

/// Both halves of an engine on one thread, for rendering without a device.
///
/// **It is not a separate engine.** `render` calls [`Audio::process`], then
/// [`Control::collect`], so the plans, the node code and the arithmetic are
/// exactly those of a live engine. Publish and set parameters through
/// [`control`](Self::control) as usual.
///
/// **Bit-exactness with a live engine.** Offline output equals live output,
/// bit for bit, when all of these hold:
/// - the same descriptions are published with
///   [`When::AtFrame`](crate::When::AtFrame);
/// - the same parameter changes are sent before the same calls;
/// - the same values are queued with [`queue_param`](Self::queue_param) and
///   [`queue_param_in_run`](Self::queue_param_in_run) before the same calls;
/// - a callback given to [`render_with`](Self::render_with) does what the
///   live one given to [`Audio::process_with`] does;
/// - the sequence of call lengths is the same, unless your nodes do not
///   depend on it;
/// - with groups and [`Config::gate_period`] `None`, the sequence of call
///   lengths is the same, whatever your nodes do: suspension spans follow
///   run starts;
/// - under [`TapCrossing::AtAdoption`](crate::TapCrossing::AtAdoption), no
///   adoption is counted late (`Status::late_adoptions` unchanged over the
///   render);
/// - under [`FreshLine::Prefill`](crate::FreshLine::Prefill), no prefill is
///   counted short (`Status::prefill_short` unchanged);
/// - the build and the machine are the same;
/// - **the floating-point environment is the same.** If your device thread
///   flushes denormals to zero, set the same mode on the thread that renders
///   offline. This crate does not change it.
///
/// Deferred retaps, fill crossfades, `ParamVisibility::FromRunStart`,
/// `FadePlacement::AtSource` and `gate_period: Some(p)` add no condition:
/// each depends only on frames.
///
/// Inheriting replacements ([`Node::adopts_from`]) add none either: this is
/// the same runner, so [`Node::adopt_from`] runs at the same adoption frame,
/// in-block adoptions included, and the older state is dropped by
/// [`render`](Self::render)'s collection, on this thread.
pub struct Offline<N: Node> {
    /// The control half: publish, set parameters, collect.
    pub control: Control<N>,
    /// The audio half, called by [`render`](Self::render).
    pub audio: Audio<N>,
}

impl<N: Node> Offline<N> {
    /// Creates an engine for offline rendering.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] if `config` fails
    /// [`Config::validate`].
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        let (control, audio) = crate::new(config)?;
        Ok(Offline { control, audio })
    }

    /// Renders one call into `io`, then frees what the audio side returned.
    ///
    /// The rendering is exactly [`Audio::process`]. The collection only frees
    /// memory and updates control's records, so it does not change the
    /// output.
    ///
    /// It is [`render_with`](Self::render_with) with a callback that does
    /// nothing.
    pub fn render(&mut self, io: Io<'_, '_>) -> Processed {
        self.render_with(io, &mut |_| {})
    }

    /// [`render`](Self::render), calling `on_adopt` on this thread at the frame
    /// a plan is adopted, if one is adopted in this call.
    ///
    /// It runs at the same frames, and in the same order against the nodes, as
    /// with [`Audio::process_with`], so offline and live agree: once at an
    /// adoption, the call's first frame included, and at most once per call.
    ///
    /// **The realtime duty.** A callback that is also given to
    /// [`Audio::process_with`] runs on the audio thread there: it must not
    /// allocate, free, lock, block or make a system call. Keep to that here
    /// too, so that one callback serves both.
    ///
    /// **If it panics,** the panic propagates out of this call, as one in a
    /// node's [`process`](Node::process) does (see [`Audio::process_with`]).
    /// The collection is then left to the next one.
    pub fn render_with(
        &mut self,
        io: Io<'_, '_>,
        on_adopt: &mut impl FnMut(Adoption),
    ) -> Processed {
        let done = self.audio.process_with(io, on_adopt);
        self.control.collect();
        done
    }

    /// Queues a parameter value for the next [`render`](Self::render), from
    /// its first frame, exactly as [`Audio::queue_param`].
    ///
    /// # Errors
    ///
    /// As [`Audio::queue_param`].
    pub fn queue_param(
        &mut self,
        plan: PlanId,
        id: NodeId,
        index: ParamIndex,
        value: f64,
    ) -> Result<(), QueueFull> {
        self.audio.queue_param(plan, id, index, value)
    }

    /// Queues a parameter value at `offset` frames into the next
    /// [`render`](Self::render), exactly as [`Audio::queue_param_in_run`].
    ///
    /// # Errors
    ///
    /// As [`Audio::queue_param_in_run`].
    pub fn queue_param_in_run(
        &mut self,
        plan: PlanId,
        id: NodeId,
        index: ParamIndex,
        value: f64,
        offset: u32,
    ) -> Result<(), QueueFull> {
        self.audio
            .queue_param_in_run(plan, id, index, value, offset)
    }

    /// The engine frame at the end of the last call.
    #[must_use]
    pub fn frame(&self) -> u64 {
        self.audio.frame()
    }
}

impl<N: Node> fmt::Debug for Offline<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Offline")
            .field("frame", &self.frame())
            .finish_non_exhaustive()
    }
}
