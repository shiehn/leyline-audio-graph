//! Offline rendering: the same plans and node code, driven by the
//! application's own loop, with no device.

use core::fmt;

use crate::audio::{Audio, Io, Processed};
use crate::config::Config;
use crate::control::Control;
use crate::error::ConfigError;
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
/// - the sequence of call lengths is the same, unless your nodes do not
///   depend on it;
/// - the build and the machine are the same;
/// - **the floating-point environment is the same.** If your device thread
///   flushes denormals to zero, set the same mode on the thread that renders
///   offline. This crate does not change it.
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
    pub fn render(&mut self, io: Io<'_, '_>) -> Processed {
        let done = self.audio.process(io);
        self.control.collect();
        done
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
