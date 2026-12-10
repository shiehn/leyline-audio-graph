//! The caps set at creation, from which every table is sized, and the
//! behaviour options of version 0.3.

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
const MAX_GROUPS_LIMIT: u32 = 1 << 16;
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
    /// them. Only aligned connections are counted.
    Clamp,
}

/// When a tap change of a plan takes effect.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum TapCrossing {
    /// Today: a tap change waits for its delay line's growth, which starts at
    /// adoption, and for a steady edge.
    #[default]
    Settle,
    /// Growth runs ahead from the moment the audio thread takes the plan.
    /// Tap changes cross at the adoption frame, which waits for growth if
    /// needed (counted late, and in `Status::adoptions_waited_for_growth`).
    /// A certain shortfall is refused at publish with
    /// [`CompileError::GrowthTooSlow`](crate::CompileError::GrowthTooSlow).
    AtAdoption,
}

/// A tap change that reaches an edge still fading, under
/// [`TapCrossing::AtAdoption`]. It is not read under `Settle`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum BusyRetap {
    /// Keep the old tap until the running fade ends, then crossfade from that
    /// exact frame. Counted in `Status::retaps_deferred`.
    #[default]
    Defer,
    /// Refuse at publish with
    /// [`CompileError::RetapWhileFading`](crate::CompileError::RetapWhileFading)
    /// when control cannot prove the edge settled at the adoption frame.
    /// Control's bounds are conservative, so this may refuse where the audio
    /// thread would have managed.
    Refuse,
}

/// The order in which nodes run.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum RunOrder {
    /// Today: by level, then description order.
    #[default]
    Levels,
    /// In description order. A description out of topological order is
    /// refused with [`CompileError::OutOfOrder`](crate::CompileError::OutOfOrder),
    /// and the members of a group must be contiguous
    /// ([`CompileError::GroupNotContiguous`](crate::CompileError::GroupNotContiguous)).
    /// Each ghost runs just before its earliest live consumer. A ghost
    /// connection against the resulting order is cut and reported in
    /// [`PlanInfo::cut_edges`](crate::PlanInfo::cut_edges).
    Description,
}

/// Where an audio connection's level fade sits.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FadePlacement {
    /// Today: the gain applies where the destination reads the delayed
    /// signal, from the adoption frame.
    #[default]
    AtRead,
    /// The gain applies at the source, before the connection's delay: a read
    /// at tap `k` sees the level ramp `k` frames later, so the faded section
    /// travels with the signal. Tap and fill crossfades stay at the read.
    ///
    /// Fading connections, and the ghosts that wait for them, live longer by
    /// the connection's tap, and occupy the fading capacity that much longer.
    AtSource,
}

/// What a connection reads when its delay becomes `d > 0` on a delay line
/// holding fewer than `d` frames of history: a fresh line, or a retap from a
/// smaller delay.
///
/// **The rules**
/// - `Silence`: the read sees the line's zeroed ring. A fresh delayed
///   connection plays `d` frames of silence. A retap from 0 crossfades into
///   silence, and the signal returns `d` frames later without a ramp.
/// - `Prefill`: fresh lines of a waiting plan are written from the moment the
///   audio thread takes it, so a delay change reads real history when the
///   take precedes the adoption by at least `d`.
/// - `DirectUntilFilled`: until the line holds `d` frames, the connection
///   passes its source's undelayed signal; from that frame (the *fill
///   frame*) it crossfades to tap `d` over `fade_frames`. A retap from a
///   nonzero tap `d_old` keeps `d_old` until the fill frame, then crossfades
///   `d_old → d`. A retap on a busy connection first waits for its running
///   fade; the crossfade starts at the later of that frame and the fill
///   frame. Under `TapCrossing::Settle`, it also waits for a growing line's
///   larger ring, and stays undelayed meanwhile. If the connection also fades
///   in, the level fade multiplies the crossfade, and the two may overlap.
/// - `DirectUnlessFadingIn`: chosen per connection and per plan. A connection
///   with no level fade-in at this plan behaves exactly as under
///   `DirectUntilFilled`. A connection that fades in (an insertion or a
///   replacement fade, see [`Node::fade_on_insert`](crate::Node::fade_on_insert)
///   and [`Node::fade_on_replace`](crate::Node::fade_on_replace)) reads its
///   fresh line as under `Silence`, the zeroed ring, under its fade; it never
///   has an undelayed section.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FreshLine {
    /// Today: the line's silence.
    #[default]
    Silence,
    /// Fresh lines of a waiting plan are written from the moment the audio
    /// thread takes it. Shortfalls are counted in `Status::prefill_short`.
    Prefill,
    /// The undelayed signal until the line holds `d` frames, then a crossfade
    /// to tap `d` over `fade_frames`. Counted in `Status::fill_crossfades`
    /// when it crosses after the adoption frame.
    DirectUntilFilled,
    /// As `DirectUntilFilled` for a connection that does not fade in at this
    /// plan; as `Silence` for one that does.
    DirectUnlessFadingIn,
}

/// When a parameter change becomes visible through `Process::param`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ParamVisibility {
    /// Today: `param()` shows changes from the run after the one containing
    /// their frame.
    #[default]
    AfterRun,
    /// A change at a run's first frame is visible through `param()` and
    /// `GateContext::param()` in that run. It is still delivered in
    /// `param_events` at frame 0.
    FromRunStart,
}

/// How a connection that is silent in a run takes part in summing an input
/// port.
///
/// **The rule.** The connections into one input port are summed in
/// summation order: the description's connections in description order, then
/// ghost connections in base order. The first contribution is copied, the
/// others are added.
///
/// **Sounding and silent.** A connection *sounds* in a run if it reads
/// anything. A fresh delayed connection under [`FreshLine::Silence`] that
/// reads its zeroed line **sounds**: it is copied as `+0.0` in its turn. A
/// connection is *waiting* while its delay line must finish growing before it
/// may sound (it is silent, and its fade does not advance). A connection
/// whose fade has ended (`Gone`) has left: it takes no turn under either
/// value.
///
/// Neither value affects an input with a single settled connection, which is
/// read directly, an unconnected input, which reads `+0.0`, or the
/// application's outputs, which are zeroed and then added to.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SilentTurn {
    /// Today: a waiting connection is skipped, and the next sounding one is
    /// copied.
    #[default]
    Skip,
    /// Every connection of the port in the running plan takes its turn in
    /// summation order. A waiting one contributes `+0.0`: copied if it is
    /// first, added otherwise. "First" is always the first connection in
    /// order.
    WriteZero,
}

/// Read-only facts given to nodes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Env {
    /// Frames per second.
    pub sample_rate: u32,
    /// The longest run a node will ever be asked to process.
    pub max_block: u32,
}

/// The caps of one engine, set at creation, and its behaviour options.
///
/// Start from [`Config::new`] and change the fields you need. Nothing the
/// audio thread touches is allocated after creation. A description over a cap
/// is refused, never grown. Every option defaults to the behaviour of
/// version 0.2.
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
    ///
    /// Inheriting replacements (see
    /// [`Node::adopts_from`](crate::Node::adopts_from)) share it: a plan's
    /// ghosts and inheriting replacements together may not exceed it.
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

    // ----- new in version 0.3 -----
    /// The most groups in one description, at most 65,536. `0` refuses every
    /// group.
    pub max_groups: u32,
    /// The most group memberships in one description, across all groups.
    pub max_group_members: u32,
    /// Where groups are decided.
    ///
    /// - `None` (default): at every run start. Suspension spans then depend
    ///   on how calls are cut, and offline equals live only for the same
    ///   sequence of call lengths.
    /// - `Some(p)`: at every engine frame that is a multiple of `p`, and at
    ///   every adoption frame. When the running plan has groups, runs are
    ///   also cut at multiples of `p`, so decisions do not depend on cuts.
    pub gate_period: Option<u32>,
    /// When tap changes cross. See [`TapCrossing`].
    pub tap_crossing: TapCrossing,
    /// What a tap change does to an edge still fading, under
    /// [`TapCrossing::AtAdoption`]. See [`BusyRetap`].
    pub busy_retap: BusyRetap,
    /// The order in which nodes run. See [`RunOrder`].
    pub run_order: RunOrder,
    /// Whether the first plan fades its connections in.
    ///
    /// With `false`, a plan compiled against no plan, or against a plan with
    /// no audio connections, starts every connection at full level. "First"
    /// is decided by the latest published plan, because control cannot know
    /// whether an earlier plan was adopted: a first plan displaced before
    /// adoption makes its successor fade.
    pub fade_first_plan: bool,
    /// Where level fades sit. See [`FadePlacement`].
    pub fade_placement: FadePlacement,
    /// What a connection reads from a delay line without enough history. See
    /// [`FreshLine`].
    pub fresh_line: FreshLine,
    /// When parameter changes become visible through `param()`. See
    /// [`ParamVisibility`].
    pub param_visibility: ParamVisibility,
    /// How a silent connection takes part in summing an input. See
    /// [`SilentTurn`].
    pub silent_turn: SilentTurn,

    // ----- new in version 0.5 -----
    /// The most parameter values the audio thread may queue for one
    /// [`Audio::process`](crate::Audio::process) call, with
    /// [`Audio::queue_param`](crate::Audio::queue_param) and
    /// [`Audio::queue_param_in_run`](crate::Audio::queue_param_in_run).
    ///
    /// The queue is allocated at creation and emptied at every call. A value
    /// past it is refused with [`QueueFull`](crate::QueueFull) and counted.
    /// `0` disables the queue: every value is refused. Default 256.
    pub audio_param_capacity: u32,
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
    /// | groups, group memberships | 64; 1,024 |
    /// | gate period | every run start |
    /// | tap crossing, busy retap | settle; defer |
    /// | run order | levels |
    /// | fade first plan, placement | yes; at the read |
    /// | fresh line | silence |
    /// | parameter visibility | after the run |
    /// | silent turn | skip |
    /// | audio parameter queue | 256 values a call |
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
            max_groups: 64,
            max_group_members: 1_024,
            gate_period: None,
            tap_crossing: TapCrossing::Settle,
            busy_retap: BusyRetap::Defer,
            run_order: RunOrder::Levels,
            fade_first_plan: true,
            fade_placement: FadePlacement::AtRead,
            fresh_line: FreshLine::Silence,
            param_visibility: ParamVisibility::AfterRun,
            silent_turn: SilentTurn::Skip,
            audio_param_capacity: 256,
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
        bounded(self.max_groups, 0, MAX_GROUPS_LIMIT, "max_groups")?;
        bounded(
            self.max_group_members,
            0,
            MAX_NODES_LIMIT,
            "max_group_members",
        )?;
        if self.gate_period == Some(0) {
            return Err(ConfigError::Zero("gate_period"));
        }
        bounded(
            self.audio_param_capacity,
            0,
            MAX_QUEUE_LIMIT,
            "audio_param_capacity",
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
    ///   first block whose start is at or after the adoption point (under
    ///   [`TapCrossing::AtAdoption`], from the block in which the audio
    ///   thread takes the plan).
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

    /// Group slots: room for one description's groups plus those still
    /// referenced by older plans in flight. Groups have no ghosts.
    pub(crate) fn group_capacity(&self) -> usize {
        2 * self.max_groups as usize
    }

    /// Entries in the ring from audio to control.
    ///
    /// **Who can push.** Messages come from adoptions, retirements, delay-line
    /// growth and event rings. One adoption and one retirement per plan. At
    /// most two ring hand-backs per line: an abandoned growth and a completed
    /// one. At most two per event-edge slot: an abandoned attach and a
    /// detach. Groups push nothing of their own: early ghost releases use the
    /// existing ghost message, already counted with the plan.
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
    fn group_caps_and_gate_period_are_enforced() {
        let mut c = Config::new(48_000, 128);
        c.gate_period = Some(0);
        assert_eq!(c.validate(), Err(ConfigError::Zero("gate_period")));
        c.gate_period = Some(64);
        assert_eq!(c.validate(), Ok(()));
        let mut c = Config::new(48_000, 128);
        c.max_groups = (1 << 16) + 1;
        assert_eq!(c.validate(), Err(ConfigError::TooLarge("max_groups")));
        let mut c = Config::new(48_000, 128);
        c.max_group_members = (1 << 20) + 1;
        assert_eq!(
            c.validate(),
            Err(ConfigError::TooLarge("max_group_members"))
        );
        let mut c = Config::new(48_000, 128);
        c.max_groups = 0;
        c.max_group_members = 0;
        assert_eq!(c.validate(), Ok(()), "an engine without groups is valid");
        assert_eq!(c.group_capacity(), 0);
        assert_eq!(Config::new(48_000, 128).group_capacity(), 128);
    }

    #[test]
    fn the_new_options_default_to_version_two() {
        let c = Config::new(48_000, 128);
        assert_eq!(c.gate_period, None);
        assert_eq!(c.tap_crossing, TapCrossing::Settle);
        assert_eq!(c.busy_retap, BusyRetap::Defer);
        assert_eq!(c.run_order, RunOrder::Levels);
        assert!(c.fade_first_plan);
        assert_eq!(c.fade_placement, FadePlacement::AtRead);
        assert_eq!(c.fresh_line, FreshLine::Silence);
        assert_eq!(c.param_visibility, ParamVisibility::AfterRun);
        assert_eq!(c.silent_turn, SilentTurn::Skip);
        assert_eq!(c.max_group_members, c.max_nodes);
    }

    #[test]
    fn the_audio_parameter_queue_defaults_to_256() {
        let mut c = Config::new(48_000, 128);
        assert_eq!(c.audio_param_capacity, 256);
        c.audio_param_capacity = 0;
        assert_eq!(c.validate(), Ok(()), "a disabled queue is valid");
        c.audio_param_capacity = (1 << 20) + 1;
        assert_eq!(
            c.validate(),
            Err(ConfigError::TooLarge("audio_param_capacity"))
        );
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
    fn groups_do_not_change_the_return_capacity() {
        let c = Config::new(48_000, 128);
        let mut d = c.clone();
        d.max_groups = 0;
        assert_eq!(c.return_capacity(), d.return_capacity());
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
