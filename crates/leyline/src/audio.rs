//! The audio half: what the application calls from its device callback.

use core::fmt;

use crate::config::Config;
use crate::error::QueueFull;
use crate::ids::{NodeId, ParamIndex, PlanId};
use crate::node::Node;
use crate::params::KeyTable;
use crate::runner::Engine;
use crate::sync::Arc;

/// Mutant: values that name a plan not adopted yet stay queued for a later
/// call.
const MUTANT_AUDIO_PARAM_HELD_FOR_PLAN: bool = cfg!(leyline_mutant = "audio_param_held_for_plan");
/// Mutant: a full queue drops the value without an error or a count.
const MUTANT_AUDIO_PARAM_FULL_SILENT: bool = cfg!(leyline_mutant = "audio_param_full_silent");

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

/// What [`Audio::process_with`] reports at an adoption.
///
/// [`Offline::render_with`](crate::Offline::render_with) reports the same.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Adoption {
    /// The plan that took over.
    pub plan: PlanId,
    /// The frame it took over at, counted from the start of this call: 0 to
    /// the call's length − 1.
    pub offset: u32,
    /// The same frame on the engine's timeline, as [`Audio::frame`] counts
    /// and [`Process::adopted_at`](crate::Process::adopted_at) reports.
    pub frame: u64,
}

/// One value queued from the audio thread for the next call.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct QueuedParam {
    /// The plan whose table it changes.
    pub(crate) plan: PlanId,
    /// The node, in that plan.
    pub(crate) id: NodeId,
    /// The parameter.
    pub(crate) index: ParamIndex,
    /// The value.
    pub(crate) value: f64,
    /// Frames into the call; 0 for a run-start value.
    pub(crate) offset: u32,
    /// Whether it was queued with `queue_param`, as a run-start value.
    pub(crate) start: bool,
}

/// The audio half of an engine. Call [`process`](Audio::process) from your
/// device callback or render loop.
///
/// **Parameters from the audio thread.** A host that drains its own command
/// ring on the audio thread queues what it finds with
/// [`queue_param`](Audio::queue_param) and
/// [`queue_param_in_run`](Audio::queue_param_in_run) between calls; the
/// values land in the next call.
///
/// **Dropping it.** Normally [`Control`](crate::Control) is dropped or shut
/// down first, and frees everything on its own thread, so dropping `Audio`
/// then frees nothing. If `Audio` is the last half alive, dropping it frees
/// the remaining plans and states on the current thread, which is **not**
/// realtime-safe.
pub struct Audio<N: Node> {
    engine: Arc<Engine<N>>,
    /// The values queued for the next call, in queue order. Allocated at
    /// creation with room for `capacity` values, and never grown.
    queued: Vec<QueuedParam>,
    /// `Config::audio_param_capacity`.
    capacity: usize,
    /// Finds, at each call, the queued values a later one supersedes.
    keys: KeyTable,
    /// Mutant: the values of the previous call, which this one applies.
    #[cfg(leyline_mutant = "audio_param_one_run_late")]
    late: Vec<QueuedParam>,
}

impl<N: Node> Audio<N> {
    pub(crate) fn new(engine: Arc<Engine<N>>) -> Self {
        let capacity = engine.core.config.audio_param_capacity as usize;
        Audio {
            engine,
            queued: Vec::with_capacity(capacity),
            capacity,
            keys: KeyTable::new(capacity),
            #[cfg(leyline_mutant = "audio_param_one_run_late")]
            late: Vec::with_capacity(capacity),
        }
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
    ///
    /// **The audio parameter queue** empties at every call: the values
    /// queued since the previous call (see [`queue_param`](Audio::queue_param))
    /// apply in this one or are discarded and counted. None is kept for a
    /// later call.
    ///
    /// It is [`process_with`](Audio::process_with) with a callback that does
    /// nothing.
    pub fn process(&mut self, io: Io<'_, '_>) -> Processed {
        self.process_with(io, &mut |_| {})
    }

    /// [`process`](Audio::process), calling `on_adopt` on this thread at the
    /// frame a plan is adopted, if one is adopted in this call.
    ///
    /// Use it for host state that must switch exactly when a plan takes over
    /// and that your nodes read while they run. The callback only says when:
    /// the host owns the state and what it does with it.
    ///
    /// **When it runs.** At an adoption at frame `k` of the call, 0 included,
    /// it runs exactly once:
    /// - after the replaced plan has rendered every frame before `k`;
    /// - after the adoption's own work: delay lines have started to grow,
    ///   inheriting replacements hold what they took over
    ///   ([`Node::adopt_from`](crate::Node::adopt_from)), groups the plan
    ///   wakes have resumed ([`Node::resume`](crate::Node::resume)), and the
    ///   plan's carried parameter values are in place;
    /// - before any gate or node of the new plan runs at `k`.
    ///
    /// So what it writes where your nodes read, such as an atomic, is seen
    /// from `k` on by every node that runs under the new plan, instances
    /// fading out under it included, and by no run of the replaced plan.
    ///
    /// **At most once per call.** A call takes at most one plan from control
    /// and holds a single waiting plan, so it adopts one at most. Debug
    /// builds assert it. A call that adopts nothing never calls `on_adopt`:
    /// neither does one that only takes a plan whose frame lies in a later
    /// call, nor one that returns [`Processed::SilentControlOwns`].
    ///
    /// **Your realtime duty.** `on_adopt` runs on the audio thread, inside
    /// the call. It must not allocate, free, lock, block or make a system
    /// call. Nothing of the kind happens around it either.
    ///
    /// **If it panics,** the panic unwinds as one in a node's
    /// [`process`](crate::Node::process) does: it is not caught here, and
    /// propagates out of this call to your code. The plan has taken over by
    /// then. The rest of the call is not rendered, and
    /// [`frame`](Audio::frame) does not count the call.
    pub fn process_with(
        &mut self,
        io: Io<'_, '_>,
        on_adopt: &mut impl FnMut(Adoption),
    ) -> Processed {
        #[cfg(leyline_mutant = "audio_param_one_run_late")]
        core::mem::swap(&mut self.queued, &mut self.late);
        self.keys.supersede(&mut self.queued);
        let done = self.engine.callback(io, &self.queued, on_adopt);
        if MUTANT_AUDIO_PARAM_HELD_FOR_PLAN {
            let current = self.engine.core.stats.snapshot().current;
            self.queued.retain(|q| Some(q.plan) > current);
        } else {
            self.queued.clear();
        }
        done
    }

    /// Queues a value for parameter `index` of node `id` in plan `plan`, to
    /// take effect in the next [`process`](Audio::process) call from that
    /// call's first frame. It is visible through
    /// [`Process::param`](crate::Process::param) and
    /// [`GateContext::param`](crate::GateContext::param) in that call,
    /// whatever [`ParamVisibility`](crate::ParamVisibility) says.
    /// It is also delivered in
    /// [`Process::param_events`](crate::Process::param_events) at that frame,
    /// after control's changes there.
    ///
    /// Call it on the audio thread, between `process` calls. It takes O(1)
    /// and never allocates, locks, waits or makes a system call.
    ///
    /// **Which plan a value reaches**, at the next call:
    /// - The plan running at the call's first frame: the value applies to it
    ///   from frame 0.
    /// - The plan the call adopts, at frame `k` (0 included): the value
    ///   applies to that plan's nodes from `k`, after the plan's carried
    ///   values (see [`Description::set_param`](crate::Description::set_param)),
    ///   which it overrides. A node kept across the adoption takes it at `k`.
    ///   Before `k`, the running plan's nodes see only values for the running
    ///   plan.
    /// - Any other plan, older or published but not adopted in the call: the
    ///   value is discarded and counted. It is never held for a later call.
    ///
    /// **Other rules**
    /// - A node not in `plan`, or an index past its parameter count: the
    ///   value is discarded and counted.
    /// - Ghosts and silent instances never receive a queued value; a
    ///   fading-out instance keeps what it had.
    /// - A member of a suspended group is still a live node: its parameter
    ///   takes the value, and shows it once the group resumes.
    /// - At one frame, values apply in this order: the adopted plan's
    ///   carried values, control's timed changes due at that frame, run-start
    ///   values in queue order, then in-run values at that offset in queue
    ///   order.
    /// - A later value supersedes: queuing a value for one (plan, node,
    ///   index) at offset `o` removes the values queued earlier in the same
    ///   call for it at offset `o` or later. A run-start value is offset 0,
    ///   so it removes all of them. Earlier offsets stay.
    /// - A value holds: it stays the parameter's value in later calls, until
    ///   something changes it.
    /// - The queue empties at every call. Discards and refusals are counted
    ///   in [`Status`](crate::Status), readable from control.
    ///
    /// # Errors
    ///
    /// [`QueueFull`] if [`Config::audio_param_capacity`] values are already
    /// queued for the next call, or the capacity is 0. Nothing is queued and
    /// the refusal is counted. It never blocks and never drops a value
    /// silently.
    pub fn queue_param(
        &mut self,
        plan: PlanId,
        id: NodeId,
        index: ParamIndex,
        value: f64,
    ) -> Result<(), QueueFull> {
        self.push(QueuedParam {
            plan,
            id,
            index,
            value,
            offset: 0,
            start: true,
        })
    }

    /// As [`queue_param`](Audio::queue_param), at `offset` frames into the
    /// next [`process`](Audio::process) call.
    ///
    /// `offset` must be below that call's length: a later offset is
    /// discarded and counted at the call. For the plan the call adopts at
    /// frame `k`, a value at an offset before `k` applies at `k`. Every rule
    /// of `queue_param` holds, with the value's offset in place of frame 0.
    ///
    /// The value is delivered in
    /// [`Process::param_events`](crate::Process::param_events) at its frame.
    /// If that frame starts a run, [`Process::param`](crate::Process::param)
    /// shows it in that run; otherwise it does from the next run on.
    ///
    /// # Errors
    ///
    /// As [`queue_param`](Audio::queue_param).
    pub fn queue_param_in_run(
        &mut self,
        plan: PlanId,
        id: NodeId,
        index: ParamIndex,
        value: f64,
        offset: u32,
    ) -> Result<(), QueueFull> {
        self.push(QueuedParam {
            plan,
            id,
            index,
            value,
            offset,
            start: false,
        })
    }

    /// Appends `param` if there is room. It never allocates: the room was
    /// reserved at creation and the queue is never grown.
    fn push(&mut self, param: QueuedParam) -> Result<(), QueueFull> {
        if self.queued.len() >= self.capacity {
            if MUTANT_AUDIO_PARAM_FULL_SILENT {
                return Ok(());
            }
            self.engine.core.stats.add_params_queue_full();
            return Err(QueueFull);
        }
        self.queued.push(param);
        Ok(())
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

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::config::Env;
    use crate::node::Ports;
    use crate::process::Process;

    struct Quiet;

    impl Node for Quiet {
        type State = ();
        type Event = ();
        fn ports(&self) -> Ports<'_> {
            Ports::NONE
        }
        fn compatible_with(&self, _older: &Self) -> bool {
            true
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), _cx: &mut Process<'_>) {}
    }

    fn config(capacity: u32) -> Config {
        let mut config = Config::new(48_000, 64);
        config.audio_param_capacity = capacity;
        config
    }

    #[test]
    fn the_queue_refuses_past_its_capacity_and_empties_at_each_call() {
        let (_control, mut audio) = crate::new::<Quiet>(config(2)).expect("a valid config");
        let plan = PlanId::new(1);
        assert_eq!(audio.queue_param(plan, NodeId(1), 0, 0.5), Ok(()));
        assert_eq!(
            audio.queue_param_in_run(plan, NodeId(1), 0, 0.25, 3),
            Ok(())
        );
        assert_eq!(audio.queue_param(plan, NodeId(1), 0, 1.0), Err(QueueFull));
        assert_eq!(audio.queued.len(), 2);
        assert!(!audio.queued[1].start);
        let inputs: [&[f32]; 0] = [];
        let mut outputs: [&mut [f32]; 0] = [];
        audio.process(Io::new(0, &inputs, &mut outputs));
        assert!(audio.queued.is_empty());
        assert_eq!(audio.queue_param(plan, NodeId(1), 0, 1.0), Ok(()));
    }

    #[test]
    fn a_capacity_of_zero_refuses_every_value() {
        let (_control, mut audio) = crate::new::<Quiet>(config(0)).expect("a valid config");
        let plan = PlanId::new(1);
        assert_eq!(audio.queue_param(plan, NodeId(1), 0, 0.5), Err(QueueFull));
        assert_eq!(
            audio.queue_param_in_run(plan, NodeId(1), 0, 0.5, 0),
            Err(QueueFull)
        );
    }

    /// Supersession at the call, against the rule applied at each push.
    #[test]
    fn supersession_matches_the_rule_applied_at_each_push() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let plans = [PlanId::new(1), PlanId::new(2)];
        let mut keys = KeyTable::new(64);
        for _ in 0..200 {
            let mut queue = Vec::new();
            let mut want: Vec<QueuedParam> = Vec::new();
            for i in 0..below(65) {
                let start = below(4) == 0;
                let q = QueuedParam {
                    plan: plans[below(2) as usize],
                    id: NodeId(u128::from(below(3))),
                    index: below(2) as ParamIndex,
                    value: i as f64,
                    offset: if start { 0 } else { below(8) as u32 },
                    start,
                };
                let key = (q.plan, q.id, q.index);
                want.retain(|w| (w.plan, w.id, w.index) != key || w.offset < q.offset);
                want.push(q);
                queue.push(q);
            }
            keys.supersede(&mut queue);
            assert_eq!(queue, want);
        }
    }
}
