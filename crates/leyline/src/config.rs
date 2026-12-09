//! The caps set at creation, from which every table is sized.

use crate::error::ConfigError;

/// The largest accepted `max_block`.
pub(crate) const MAX_BLOCK_LIMIT: u32 = 8_192;
const MAX_NODES_LIMIT: u32 = 1 << 20;
const MAX_CONNECTIONS_LIMIT: u32 = 1 << 22;
const MAX_DELAY_LIMIT: u32 = 1 << 24;
const MAX_FADE_LIMIT: u32 = 1 << 20;
const MAX_QUEUE_LIMIT: u32 = 1 << 20;
const MAX_LINES_LIMIT: u32 = 1 << 20;
const MAX_PARAMS_LIMIT: u16 = 4_096;
const MAX_CHANNELS_LIMIT: u16 = 1_024;
const MIN_PLAN_DEPTH: u8 = 3;
const MAX_PLAN_DEPTH: u8 = 64;

/// What to do when a path needs a longer delay than
/// [`Config::max_delay_frames`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum DelayOverflow {
    /// Refuse the description with
    /// [`CompileError::DelayTooLong`](crate::CompileError::DelayTooLong).
    /// Nothing changes. This is the default.
    #[default]
    Refuse,
    /// Clamp the delay to the maximum and publish anyway.
    ///
    /// The affected inputs are misaligned, and
    /// [`PlanInfo::clamped_delays`](crate::PlanInfo::clamped_delays) counts
    /// them.
    Clamp,
}

/// Read-only facts given to nodes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Env {
    /// Frames per second.
    pub sample_rate: u32,
    /// The longest run a node will ever be asked to process.
    pub max_block: u32,
}

/// The caps of one engine, set at creation.
///
/// Start from [`Config::new`] and change the fields you need. Nothing the
/// audio thread touches is allocated after creation. A description over a cap
/// is refused, never grown.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
    /// Frames per second, from 8,000 to 192,000.
    pub sample_rate: u32,
    /// The most frames in one run of the nodes, from 1 to 8,192.
    ///
    /// Longer device blocks are accepted and cut into runs of this length.
    pub max_block: u32,
    /// The most nodes in one description.
    pub max_nodes: u32,
    /// The most connections in one description, counting connections from
    /// application inputs and to application outputs.
    pub max_connections: u32,
    /// The longest delay a single path may need, in frames.
    pub max_delay_frames: u32,
    /// The length of every fade, in frames. `0` disables all fades.
    pub fade_frames: u32,
    /// The most input ports, and separately the most output ports, of one
    /// node.
    pub max_ports_per_node: u16,
    /// The most channels on one port.
    pub max_channels_per_port: u16,
    /// The most parameters of one node.
    pub max_params_per_node: u16,
    /// Channels in the application's input buffers.
    pub input_channels: u16,
    /// Channels in the application's output buffers.
    pub output_channels: u16,
    /// Room in the parameter queue.
    ///
    /// The hold list, for changes that wait for a plan, has the same room.
    pub param_queue_len: u32,
    /// The most ghost nodes that may be fading at once, beyond `max_nodes`.
    pub max_fading_nodes: u32,
    /// The most connections that may be fading out at once, beyond
    /// `max_connections`.
    pub max_fading_connections: u32,
    /// The most mono delay lines in one plan.
    pub max_delay_lines: u32,
    /// The most bytes of delay-line memory at once, counting rings that are
    /// still being grown.
    pub max_delay_bytes: u64,
    /// The history kept on every source that feeds a connection, in frames.
    /// `0` turns history off, which is the default.
    ///
    /// With history, a connection whose delay grows from 0 reads real past
    /// signal instead of silence, so the change is a crossfade rather than a
    /// faded dip. It costs one ring and one write per source channel.
    pub history_frames: u32,
    /// Plans in flight: published but not yet returned and freed. At least 3.
    pub plan_depth: u8,
    /// What to do when a needed delay exceeds `max_delay_frames`.
    pub delay_overflow: DelayOverflow,
    /// Pad the graph's total latency to exactly this many frames.
    ///
    /// **Recommended for music apps.** The total latency then never changes
    /// across edits. A description that would need more is refused.
    pub fixed_latency: Option<u32>,
}

impl Config {
    /// Returns a configuration with generous defaults for every cap other than
    /// the two given.
    ///
    /// | Field | Default |
    /// |---|---|
    /// | nodes | 1,024 |
    /// | connections | 4,096 |
    /// | delay | one second |
    /// | fades | 5 ms |
    /// | ports per node | 16 |
    /// | channels per port | 8 |
    /// | parameters per node | 64 |
    /// | application channels | stereo in and out |
    /// | parameter queue | 1,024 |
    /// | fading nodes | as many as `max_nodes` |
    /// | fading connections | as many as `max_connections` |
    /// | delay lines | 2,048 |
    /// | delay memory | 256 MiB |
    /// | history | none |
    /// | plan depth | 4 |
    /// | delay overflow | refuse |
    /// | latency | not fixed |
    #[must_use]
    pub fn new(sample_rate: u32, max_block: u32) -> Self {
        Config {
            sample_rate,
            max_block,
            max_nodes: 1_024,
            max_connections: 4_096,
            max_delay_frames: sample_rate,
            fade_frames: sample_rate / 200,
            max_ports_per_node: 16,
            max_channels_per_port: 8,
            max_params_per_node: 64,
            input_channels: 2,
            output_channels: 2,
            param_queue_len: 1_024,
            max_fading_nodes: 1_024,
            max_fading_connections: 4_096,
            max_delay_lines: 2_048,
            max_delay_bytes: 256 << 20,
            history_frames: 0,
            plan_depth: 4,
            delay_overflow: DelayOverflow::Refuse,
            fixed_latency: None,
        }
    }

    /// Checks every cap against its limits.
    ///
    /// # Errors
    ///
    /// Returns the first cap that is out of range.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(8_000..=192_000).contains(&self.sample_rate) {
            return Err(ConfigError::SampleRate(self.sample_rate));
        }
        if !(1..=MAX_BLOCK_LIMIT).contains(&self.max_block) {
            return Err(ConfigError::MaxBlock(self.max_block));
        }
        bounded(self.max_nodes, 1, MAX_NODES_LIMIT, "max_nodes")?;
        bounded(
            self.max_connections,
            1,
            MAX_CONNECTIONS_LIMIT,
            "max_connections",
        )?;
        bounded(
            self.max_delay_frames,
            0,
            MAX_DELAY_LIMIT,
            "max_delay_frames",
        )?;
        bounded(self.fade_frames, 0, MAX_FADE_LIMIT, "fade_frames")?;
        bounded(
            u32::from(self.max_ports_per_node),
            1,
            u32::from(MAX_CHANNELS_LIMIT),
            "max_ports_per_node",
        )?;
        bounded(
            u32::from(self.max_channels_per_port),
            1,
            u32::from(MAX_CHANNELS_LIMIT),
            "max_channels_per_port",
        )?;
        bounded(
            u32::from(self.max_params_per_node),
            0,
            u32::from(MAX_PARAMS_LIMIT),
            "max_params_per_node",
        )?;
        bounded(
            u32::from(self.input_channels),
            0,
            u32::from(MAX_CHANNELS_LIMIT),
            "input_channels",
        )?;
        bounded(
            u32::from(self.output_channels),
            0,
            u32::from(MAX_CHANNELS_LIMIT),
            "output_channels",
        )?;
        bounded(self.param_queue_len, 1, MAX_QUEUE_LIMIT, "param_queue_len")?;
        bounded(
            self.max_fading_nodes,
            0,
            MAX_NODES_LIMIT,
            "max_fading_nodes",
        )?;
        bounded(
            self.max_fading_connections,
            0,
            MAX_CONNECTIONS_LIMIT,
            "max_fading_connections",
        )?;
        bounded(self.max_delay_lines, 0, MAX_LINES_LIMIT, "max_delay_lines")?;
        if self.history_frames > self.max_delay_frames {
            return Err(ConfigError::TooLarge("history_frames"));
        }
        if let Some(fixed) = self.fixed_latency
            && fixed > self.max_delay_frames
        {
            return Err(ConfigError::TooLarge("fixed_latency"));
        }
        if !(MIN_PLAN_DEPTH..=MAX_PLAN_DEPTH).contains(&self.plan_depth) {
            return Err(ConfigError::PlanDepth(self.plan_depth));
        }
        Ok(())
    }

    /// The facts given to nodes.
    #[must_use]
    pub fn env(&self) -> Env {
        Env {
            sample_rate: self.sample_rate,
            max_block: self.max_block,
        }
    }

    /// The length of the largest ring a delay line may need, in frames.
    ///
    /// It is the next power of two at or above the longest delay (or history)
    /// plus one block.
    #[must_use]
    pub fn max_ring_frames(&self) -> u64 {
        let longest = u64::from(self.max_delay_frames.max(self.history_frames));
        (longest + u64::from(self.max_block)).next_power_of_two()
    }

    /// The worst case, in blocks, before a grown delay takes effect.
    ///
    /// **How it is counted**
    /// - The audio thread copies a growing line's history at the start of
    ///   each block, at most `max_block` samples per line, starting with the
    ///   first block whose start is at or after the adoption point.
    /// - Until the copy is complete, the old ring and the old tap keep
    ///   playing.
    /// - The grown tap is used from the run that follows the last copy step,
    ///   in the same block.
    /// - The value is therefore the 1-based index of that block, counting the
    ///   first copy block as block 1.
    ///
    /// **The bound.** The history copied is at most the smaller of:
    /// - the old ring, which is at most half of
    ///   [`max_ring_frames`](Self::max_ring_frames);
    /// - the longest delay.
    ///
    /// The value is that length divided by `max_block`, rounded up, and at
    /// least 1.
    #[must_use]
    pub fn worst_case_growth_blocks(&self) -> u32 {
        let longest = u64::from(self.max_delay_frames.max(self.history_frames));
        let history = longest.min(self.max_ring_frames() / 2);
        let block = u64::from(self.max_block.max(1));
        let blocks = history.div_ceil(block).max(1);
        u32::try_from(blocks).unwrap_or(u32::MAX)
    }

    /// State slots.
    ///
    /// Room for one full description, one full set of ghosts, and the
    /// instances still referenced by older plans in flight.
    pub(crate) fn slot_capacity(&self) -> usize {
        2 * self.max_nodes as usize + self.max_fading_nodes as usize
    }

    /// Edge slots, sized on the same reasoning as the state slots.
    pub(crate) fn edge_capacity(&self) -> usize {
        2 * self.max_connections as usize + self.max_fading_connections as usize
    }

    /// Delay-line slots: room for one plan's lines plus those still
    /// referenced by older plans.
    pub(crate) fn line_capacity(&self) -> usize {
        2 * self.max_delay_lines as usize
    }

    /// Entries in the ring from audio to control.
    ///
    /// **Who can push.** Messages come from adoptions, retirements and
    /// delay-line growth. One adoption and one retirement per plan. At most
    /// two ring hand-backs per line: an abandoned growth and a completed one.
    ///
    /// **How many can be outstanding.** The pool holds `plan_depth` plans, and
    /// a place is reused only after its plan's messages are collected. So at
    /// most `plan_depth + 1` plans' worth of messages are ever outstanding.
    ///
    /// This bound is why the audio side's push cannot fail.
    pub(crate) fn return_capacity(&self) -> usize {
        let depth = self.plan_depth as usize + 1;
        depth * (2 + 2 * self.line_capacity())
    }

    /// Entries in the parameter hold list. It has the same room as the queue.
    pub(crate) fn hold_capacity(&self) -> usize {
        self.param_queue_len as usize
    }

    /// The most parameter events one block can carry.
    ///
    /// They come from three places: changes drained from the queue, changes
    /// released from the hold list, and changes carried over from the
    /// previous block.
    pub(crate) fn event_capacity(&self) -> usize {
        3 * self.param_queue_len as usize
    }
}

fn bounded(value: u32, min: u32, max: u32, name: &'static str) -> Result<(), ConfigError> {
    if value < min {
        Err(ConfigError::Zero(name))
    } else if value > max {
        Err(ConfigError::TooLarge(name))
    } else {
        Ok(())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate() {
        for rate in [8_000, 44_100, 48_000, 96_000, 192_000] {
            assert_eq!(Config::new(rate, 128).validate(), Ok(()));
        }
    }

    #[test]
    fn limits_are_enforced() {
        assert_eq!(
            Config::new(7_999, 128).validate(),
            Err(ConfigError::SampleRate(7_999))
        );
        assert_eq!(
            Config::new(48_000, 0).validate(),
            Err(ConfigError::MaxBlock(0))
        );
        assert_eq!(
            Config::new(48_000, 8_193).validate(),
            Err(ConfigError::MaxBlock(8_193))
        );
        let mut c = Config::new(48_000, 128);
        c.plan_depth = 2;
        assert_eq!(c.validate(), Err(ConfigError::PlanDepth(2)));
        let mut c = Config::new(48_000, 128);
        c.fixed_latency = Some(c.max_delay_frames + 1);
        assert_eq!(c.validate(), Err(ConfigError::TooLarge("fixed_latency")));
        let mut c = Config::new(48_000, 128);
        c.max_nodes = 0;
        assert_eq!(c.validate(), Err(ConfigError::Zero("max_nodes")));
    }

    #[test]
    fn growth_bound() {
        let mut c = Config::new(48_000, 128);
        c.max_delay_frames = 1_000;
        // 1,000 + 128 rounds up to 2,048; the old ring holds at most 1,024;
        // the copy is at most min(1,000, 1,024) = 1,000 frames, which is
        // ceil(1,000 / 128) = 8 blocks.
        assert_eq!(c.max_ring_frames(), 2_048);
        assert_eq!(c.worst_case_growth_blocks(), 8);
        c.max_delay_frames = 0;
        assert_eq!(c.worst_case_growth_blocks(), 1);
    }
}
