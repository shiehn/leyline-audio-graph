//! The caps set at creation, from which every table is sized.

use crate::error::ConfigError;
use crate::process::ParamEvent;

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
const MAX_EVENTS_LIMIT: u32 = 1 << 20;
const MAX_SENDS_LIMIT: u32 = 1 << 22;
const MAX_SEEKS_LIMIT: u16 = 4_096;
const MIN_PLAN_DEPTH: u8 = 3;
const MAX_PLAN_DEPTH: u8 = 64;

/// Estimated bytes of one event-edge slot record, without its ring.
const EVENT_SLOT_BYTES: u64 = 32;
/// Estimated bytes of one entry of the timed-send store, beside its event.
const SEND_ENTRY_BYTES: u64 = 40;
/// Estimated bytes of one message on the queue from control, beside its event.
const MESSAGE_BYTES: u64 = 48;
/// Bytes of one parameter's record: its target, ramp length and start frame.
const PARAM_RECORD_BYTES: u64 = 24;
/// Estimated bytes of one queued seek marker.
const SEEK_ENTRY_BYTES: u64 = 16;

/// What to do when a path needs a longer delay than
/// [`Config::max_delay_frames`]. It applies to event connections too.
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
    /// The most audio connections in one description, counting connections
    /// from application inputs and to application outputs.
    pub max_connections: u32,
    /// The longest delay a single path may need, in frames, for audio and
    /// events.
    pub max_delay_frames: u32,
    /// The length of every audio fade, in frames. `0` disables all fades.
    pub fade_frames: u32,
    /// The most audio input ports, and separately the most audio output
    /// ports, of one node.
    pub max_ports_per_node: u16,
    /// The most channels on one audio port.
    pub max_channels_per_port: u16,
    /// The most parameters of one node.
    pub max_params_per_node: u16,
    /// Channels in the application's input buffers.
    pub input_channels: u16,
    /// Channels in the application's output buffers.
    pub output_channels: u16,
    /// The most ghost nodes that may be fading at once, beyond `max_nodes`.
    pub max_fading_nodes: u32,
    /// The most audio connections that may be fading out at once, beyond
    /// `max_connections`.
    pub max_fading_connections: u32,
    /// The most mono audio delay lines in one plan.
    pub max_delay_lines: u32,
    /// The most bytes of audio delay-line memory at once, counting rings that
    /// are still being grown.
    pub max_delay_bytes: u64,
    /// The history kept on every audio source that feeds a connection, in
    /// frames. `0` turns history off, which is the default.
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

    // ----- new in version 2 -----
    /// The most event inputs, and separately event outputs, of one node.
    pub max_event_ports_per_node: u16,
    /// The most event connections in one description, counting control feeds.
    pub max_event_connections: u32,
    /// The most events one event output accepts per run.
    pub max_events_per_output: u32,
    /// Room per event input, per run, for the waiting sources: delayed or
    /// draining connections and control's sends.
    ///
    /// - The same room bounds the parameter events one node receives per run.
    /// - Undelayed node-to-node connections and resets have room of their
    ///   own.
    /// - Items beyond this room are delivered in a later run, flagged
    ///   [`deferred`](crate::EventIn::deferred) and counted.
    pub max_events_per_input: u32,
    /// The room of each event delay ring, in events (rounded up to a power of
    /// two).
    ///
    /// It does not depend on the delay. A full ring refuses the push.
    pub delayed_events_per_connection: u32,
    /// The most bytes of event delay rings at once, counting rings in plans
    /// in flight and rings on their way back.
    ///
    /// Rings exist only for delayed or draining event connections. Control
    /// allocates and frees them. A description over the cap is refused with
    /// [`CompileError::EventDelayMemory`](crate::CompileError::EventDelayMemory).
    pub max_event_delay_bytes: u64,
    /// The room for timed sends: events and parameter changes sent by control
    /// and not yet delivered or retracted.
    pub timed_send_capacity: u32,
    /// Room in the message queue from control to audio, shared by sends,
    /// parameter changes, retractions and seeks. **Replaces
    /// `param_queue_len`.**
    pub send_queue_len: u32,
    /// Seeks waiting to reach every node.
    pub seek_queue_len: u16,
}

impl Config {
    /// Returns a configuration with generous defaults for every cap other than
    /// the two given.
    ///
    /// | Field | Default |
    /// |---|---|
    /// | nodes, connections | 1,024; 4,096 |
    /// | delay | one second |
    /// | fades | 5 ms |
    /// | ports, channels, parameters | 16; 8; 64 |
    /// | application channels | 2 in, 2 out |
    /// | fading nodes, connections | 1,024; 4,096 |
    /// | delay lines, delay memory | 2,048; 256 MiB |
    /// | history | none |
    /// | plan depth | 4 |
    /// | delay overflow | refuse |
    /// | latency | not fixed |
    /// | event ports per node | 8 |
    /// | event connections | 1,024 |
    /// | events per output, per input | 256; 1,024 |
    /// | delayed events per connection | 256 |
    /// | event delay memory | 4 MiB |
    /// | timed sends | 8,192 |
    /// | send queue | 1,024 |
    /// | seek queue | 8 |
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
            max_fading_nodes: 1_024,
            max_fading_connections: 4_096,
            max_delay_lines: 2_048,
            max_delay_bytes: 256 << 20,
            history_frames: 0,
            plan_depth: 4,
            delay_overflow: DelayOverflow::Refuse,
            fixed_latency: None,
            max_event_ports_per_node: 8,
            max_event_connections: 1_024,
            max_events_per_output: 256,
            max_events_per_input: 1_024,
            delayed_events_per_connection: 256,
            max_event_delay_bytes: 4 << 20,
            timed_send_capacity: 8_192,
            send_queue_len: 1_024,
            seek_queue_len: 8,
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
        bounded(self.send_queue_len, 1, MAX_QUEUE_LIMIT, "send_queue_len")?;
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
        bounded(
            u32::from(self.max_event_ports_per_node),
            0,
            u32::from(MAX_CHANNELS_LIMIT),
            "max_event_ports_per_node",
        )?;
        bounded(
            self.max_event_connections,
            0,
            MAX_CONNECTIONS_LIMIT,
            "max_event_connections",
        )?;
        bounded(
            self.max_events_per_output,
            1,
            MAX_EVENTS_LIMIT,
            "max_events_per_output",
        )?;
        bounded(
            self.max_events_per_input,
            1,
            MAX_EVENTS_LIMIT,
            "max_events_per_input",
        )?;
        bounded(
            self.delayed_events_per_connection,
            1,
            MAX_EVENTS_LIMIT,
            "delayed_events_per_connection",
        )?;
        bounded(
            self.timed_send_capacity,
            1,
            MAX_SENDS_LIMIT,
            "timed_send_capacity",
        )?;
        bounded(
            u32::from(self.seek_queue_len),
            1,
            u32::from(MAX_SEEKS_LIMIT),
            "seek_queue_len",
        )?;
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

    /// The length of the largest ring an audio delay line may need, in
    /// frames.
    ///
    /// It is the next power of two at or above the longest delay (or history)
    /// plus one block.
    #[must_use]
    pub fn max_ring_frames(&self) -> u64 {
        let longest = u64::from(self.max_delay_frames.max(self.history_frames));
        (longest + u64::from(self.max_block)).next_power_of_two()
    }

    /// The worst case, in blocks, before a grown audio delay takes effect.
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

    /// Bytes allocated at creation for event delivery, for an event type of
    /// `event_size` bytes.
    ///
    /// It counts the event-edge slot records, the timed-send store and its
    /// list heads, the message queue, the parameter records, the parameter
    /// scratch and the seek queue. Rings are not included: they are capped by
    /// `max_event_delay_bytes`. Per-plan event buffers are reported in
    /// [`PlanInfo::event_bytes`](crate::PlanInfo::event_bytes).
    #[must_use]
    pub fn event_bytes(&self, event_size: usize) -> u64 {
        let event = event_size as u64;
        let slots = self.slot_capacity() as u64;
        let param_event = core::mem::size_of::<ParamEvent>() as u64;
        let records = 2 * u64::from(self.max_event_connections) * EVENT_SLOT_BYTES;
        let store = u64::from(self.timed_send_capacity) * (SEND_ENTRY_BYTES + event);
        let heads = 4 * slots * 4;
        let queue = u64::from(self.send_queue_len) * (MESSAGE_BYTES + event);
        let params = PARAM_RECORD_BYTES * u64::from(self.max_params_per_node) * slots;
        let scratch = u64::from(self.max_events_per_input) * param_event;
        let seeks = u64::from(self.seek_queue_len) * SEEK_ENTRY_BYTES + slots * 4;
        records + store + heads + queue + params + scratch + seeks
    }

    /// The bytes of one event delay ring, for an event of `event_size` bytes.
    ///
    /// The ring holds `delayed_events_per_connection` entries rounded up to a
    /// power of two. Each entry is a delivery frame of 8 bytes and the event,
    /// padded to a multiple of 8 bytes.
    #[must_use]
    pub fn event_ring_bytes(&self, event_size: usize) -> u64 {
        let room = self.delayed_events_per_connection.max(1);
        let entries = u64::from(room).next_power_of_two();
        let entry = 8 + (event_size as u64).next_multiple_of(8);
        entries * entry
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

    /// Event-edge slots: room for one description's event connections plus
    /// those still referenced by older plans in flight.
    pub(crate) fn event_slot_capacity(&self) -> usize {
        2 * self.max_event_connections as usize
    }

    /// Entries in the ring from audio to control.
    ///
    /// **Who can push.** Messages come from adoptions, retirements, delay-line
    /// growth and event rings. One adoption and one retirement per plan. At
    /// most two ring hand-backs per line: an abandoned growth and a completed
    /// one. At most two per event-edge slot: an abandoned attach and a
    /// detach.
    ///
    /// **How many can be outstanding.** The pool holds `plan_depth` plans, and
    /// a place is reused only after its plan's messages are collected. So at
    /// most `plan_depth + 1` plans' worth of messages are ever outstanding.
    ///
    /// This bound is why the audio side's push cannot fail.
    pub(crate) fn return_capacity(&self) -> usize {
        let depth = self.plan_depth as usize + 1;
        depth * (2 + 2 * self.line_capacity()) + 2 * self.event_slot_capacity()
    }

    /// The most parameter events one block can carry: every timed send the
    /// runner can hold, which is one per credit, plus a full queue of
    /// messages collected in the block.
    pub(crate) fn event_capacity(&self) -> usize {
        self.timed_send_capacity as usize + self.send_queue_len as usize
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
    fn event_caps_are_enforced() {
        let mut c = Config::new(48_000, 128);
        c.send_queue_len = 0;
        assert_eq!(c.validate(), Err(ConfigError::Zero("send_queue_len")));
        let mut c = Config::new(48_000, 128);
        c.seek_queue_len = 0;
        assert_eq!(c.validate(), Err(ConfigError::Zero("seek_queue_len")));
        let mut c = Config::new(48_000, 128);
        c.max_events_per_output = 0;
        assert_eq!(
            c.validate(),
            Err(ConfigError::Zero("max_events_per_output"))
        );
        let mut c = Config::new(48_000, 128);
        c.timed_send_capacity = 1 << 23;
        assert_eq!(
            c.validate(),
            Err(ConfigError::TooLarge("timed_send_capacity"))
        );
        let mut c = Config::new(48_000, 128);
        c.delayed_events_per_connection = 1 << 21;
        assert_eq!(
            c.validate(),
            Err(ConfigError::TooLarge("delayed_events_per_connection"))
        );
        let mut c = Config::new(48_000, 128);
        c.max_event_ports_per_node = 1_025;
        assert_eq!(
            c.validate(),
            Err(ConfigError::TooLarge("max_event_ports_per_node"))
        );
        let mut c = Config::new(48_000, 128);
        c.max_event_connections = 0;
        c.max_event_ports_per_node = 0;
        assert_eq!(c.validate(), Ok(()), "an engine without events is valid");
    }

    #[test]
    fn event_ring_bytes() {
        let mut c = Config::new(48_000, 128);
        // 256 entries of 8 + 16 bytes.
        let one = c.event_ring_bytes(16);
        assert_eq!(one, 6_144);
        // The default cap holds about 680 such rings.
        assert_eq!(c.max_event_delay_bytes / one, 682);
        // A 3-byte event is padded to 8 bytes.
        assert_eq!(c.event_ring_bytes(3), 4_096);
        // 300 entries round up to 512.
        c.delayed_events_per_connection = 300;
        assert_eq!(c.event_ring_bytes(16), 512 * 24);
    }

    #[test]
    fn event_bytes_add_up() {
        let mut c = Config::new(48_000, 128);
        c.max_nodes = 1;
        c.max_fading_nodes = 0;
        c.max_event_connections = 1;
        c.timed_send_capacity = 2;
        c.send_queue_len = 1;
        c.max_params_per_node = 1;
        c.max_events_per_input = 1;
        c.seek_queue_len = 1;
        // Two state slots. Slot records 2 x 32, store 2 x (40 + 8), list
        // heads 4 x 2 x 4, queue 48 + 8, parameter records 24 x 1 x 2, seek
        // ring 16 plus 2 x 4: 320 bytes, plus one parameter event.
        let event = core::mem::size_of::<ParamEvent>() as u64;
        assert_eq!(c.event_bytes(8), 320 + event);
    }

    #[test]
    fn capacities_cover_events() {
        let mut c = Config::new(48_000, 128);
        c.max_event_connections = 3;
        c.timed_send_capacity = 10;
        c.send_queue_len = 4;
        assert_eq!(c.event_slot_capacity(), 6);
        assert_eq!(c.event_capacity(), 14);
        let mut d = c.clone();
        d.max_event_connections = 0;
        assert_eq!(c.return_capacity(), d.return_capacity() + 12);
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
