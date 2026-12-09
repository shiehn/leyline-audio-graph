//! When control's sends take effect, and what a parameter change is.

/// Mutant: a node that reaches no output still gets `L - t(v)` as its lead.
const MUTANT_UNREACHABLE_LEAD: bool = cfg!(leyline_mutant = "unreachable_lead_nonzero");

/// When a send, a parameter change, a retraction or a seek takes effect.
///
/// Frames are engine frames, as counted by
/// [`Audio::frame`](crate::Audio::frame).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Time {
    /// The frame at which the effect should reach the graph's output. **The
    /// default for timeline content.**
    ///
    /// **Conversion.** Each node converts it to `frame - lead`, using the
    /// lead in the plan running at delivery (see
    /// [`Control::lead`](crate::Control::lead)). It therefore stays lined up
    /// with the compensated audio after an edit changes the latency.
    ///
    /// **Late delivery.** If an edit moves the frame into the past, the send
    /// is delivered late (see [`EventIn::late`](crate::EventIn::late)).
    ///
    /// **Nodes without an output.** For a node that reaches no output, the
    /// lead is 0.
    Heard(u64),
    /// The frame at which the node processes it. Use it for live input.
    Processing(u64),
    /// The first frame of the next block the target instance runs in.
    ///
    /// If the instance waits for a plan not yet adopted, this is the adoption
    /// point, and the send is not late.
    Now,
    /// [`Now`](Self::Now) plus this many frames, below
    /// [`Config::max_block`](crate::Config::max_block).
    ///
    /// This keeps version 1's sub-block offsets for live control.
    NowPlus(u32),
}

impl Time {
    /// The offset from the first frame of the block the target first runs
    /// in, for [`Now`](Self::Now) and [`NowPlus`](Self::NowPlus). `None` for
    /// an absolute frame.
    #[must_use]
    pub(crate) const fn now_offset(self) -> Option<u32> {
        match self {
            Time::Now => Some(0),
            Time::NowPlus(offset) => Some(offset),
            Time::Heard(_) | Time::Processing(_) => None,
        }
    }

    /// The processing frame at a node whose lead is `lead`.
    ///
    /// - A heard frame becomes `frame - lead`, or 0 if that lies before the
    ///   first frame: it has passed, so the item will be late.
    /// - A processing frame is unchanged.
    /// - `Now` and `NowPlus` have no frame until the audio thread fixes one,
    ///   so they give `None`.
    #[must_use]
    #[allow(dead_code, reason = "used by timed delivery")]
    pub(crate) const fn processing_frame(self, lead: u64) -> Option<u64> {
        match self {
            Time::Heard(frame) => Some(frame.saturating_sub(lead)),
            Time::Processing(frame) => Some(frame),
            Time::Now | Time::NowPlus(_) => None,
        }
    }
}

/// A node's lead: the graph's total latency `total` minus the node's input
/// arrival time `arrival`, for a node that reaches an application output, and
/// 0 for one that does not.
///
/// Heard frame `h` reaches the node at processing frame `h - lead`.
#[must_use]
#[allow(dead_code, reason = "used by timed delivery")]
pub(crate) const fn lead(total: u64, arrival: u64, reaches_output: bool) -> u64 {
    if reaches_output || MUTANT_UNREACHABLE_LEAD {
        total.saturating_sub(arrival)
    } else {
        0
    }
}

/// A parameter change.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Change {
    /// Jump to the value.
    Step(f64),
    /// Move to `to` over `frames` frames, starting at the change's frame.
    ///
    /// The engine does not interpolate: the node receives the target and the
    /// duration, and smooths as it likes. `frames == 0` is a step.
    Ramp {
        /// The target value.
        to: f64,
        /// The ramp's length, in frames.
        frames: u32,
    },
}

impl Change {
    /// The value the change ends at.
    #[must_use]
    pub const fn target(&self) -> f64 {
        match *self {
            Change::Step(value) => value,
            Change::Ramp { to, .. } => to,
        }
    }

    /// The ramp's length in frames, 0 for a step.
    #[must_use]
    pub const fn frames(&self) -> u32 {
        match *self {
            Change::Step(_) => 0,
            Change::Ramp { frames, .. } => frames,
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn heard_frames_follow_the_lead() {
        // The worked example: seq -> synth -> fx (latency 64) -> out.
        let before = lead(64, 0, true);
        assert_eq!(before, 64);
        assert_eq!(Time::Heard(1_000).processing_frame(before), Some(936));
        // A node of latency 32 is inserted after fx.
        let after = lead(96, 0, true);
        assert_eq!(Time::Heard(1_000).processing_frame(after), Some(904));
        assert_eq!(lead(96, 64, true), 32);
        assert_eq!(lead(96, 0, false), 0, "a node that reaches no output");
        // A heard frame already behind the lead has passed.
        assert_eq!(Time::Heard(10).processing_frame(64), Some(0));
        assert_eq!(Time::Processing(500).processing_frame(64), Some(500));
        assert_eq!(Time::Now.processing_frame(64), None);
        assert_eq!(Time::NowPlus(3).processing_frame(64), None);
    }

    #[test]
    fn now_offsets() {
        assert_eq!(Time::Now.now_offset(), Some(0));
        assert_eq!(Time::NowPlus(7).now_offset(), Some(7));
        assert_eq!(Time::Heard(7).now_offset(), None);
        assert_eq!(Time::Processing(7).now_offset(), None);
    }

    #[test]
    fn changes_report_their_target_and_length() {
        assert_eq!(Change::Step(0.5).target(), 0.5);
        assert_eq!(Change::Step(0.5).frames(), 0);
        let ramp = Change::Ramp { to: 1.0, frames: 8 };
        assert_eq!((ramp.target(), ramp.frames()), (1.0, 8));
        let zero = Change::Ramp { to: 2.0, frames: 0 };
        assert_eq!((zero.target(), zero.frames()), (2.0, 0));
    }
}
