//! What a node sees while it processes one run: frames, audio and event
//! ports, and parameters.
//!
//! **Buffers**
//! - All audio buffers live in one arena per plan. Each buffer is mono and
//!   [`Config::max_block`](crate::Config::max_block) frames long.
//! - A node reads and writes them through [`Arena`], which hands out slices
//!   by buffer index.
//!
//! **Why it is sound.** The slices handed to one node never overlap in a
//! harmful way, because the plan builder guarantees, and
//! `Plan::validate` re-checks, that:
//! - the buffers a node may write are pairwise distinct;
//! - none of them is the silent buffer;
//! - none of them is also read by that node.

use core::marker::PhantomData;
use core::ptr::NonNull;

use crate::config::Env;
use crate::event::{EventInputs, EventOutputs};
use crate::ids::ParamIndex;
use crate::plan::{InKind, InPort, OutPort};
use crate::time::Change;

/// A parameter change inside the current run.
///
/// **Changed in version 2:** `value` is replaced by `change`, and `late` and
/// `deferred` are added.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ParamEvent {
    /// The frame within the run at which the change starts.
    pub frame: u32,
    /// The parameter.
    pub index: ParamIndex,
    /// A step, or a ramp with its target and length.
    pub change: Change,
    /// Its frame had passed when it could first be delivered. It sits at
    /// frame 0 and is counted.
    pub late: bool,
    /// It was due in an earlier run but did not fit that run's room. It sits
    /// at frame 0 and is counted.
    pub deferred: bool,
}

/// A parameter's last change, as the engine records it.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ParamValue {
    /// The step value or ramp target of the last change.
    pub target: f64,
    /// The last change's ramp length, 0 for a step.
    pub ramp_frames: u32,
    /// The engine frame at which the last change started. With
    /// [`Process::frame`], a node can resume a ramp across runs, including
    /// one that started while its group was suspended.
    pub since: u64,
}

/// Everything a node can touch in one run, borrowed at once.
pub struct Parts<'a, E: Copy + 'static> {
    /// Audio inputs.
    pub inputs: Inputs<'a>,
    /// Audio outputs.
    pub outputs: Outputs<'a>,
    /// Event inputs.
    pub events_in: EventInputs<'a, E>,
    /// Event outputs.
    pub events_out: EventOutputs<'a, E>,
}

/// A view of a plan's buffer arena, handing out slices by buffer index.
///
/// It is `Copy`, and it does not track borrows itself: the caller of the
/// unsafe accessors guarantees that a buffer is never written while any other
/// slice of it is alive.
#[derive(Copy, Clone)]
pub(crate) struct Arena<'a> {
    base: NonNull<f32>,
    stride: usize,
    count: usize,
    _memory: PhantomData<&'a [f32]>,
}

impl<'a> Arena<'a> {
    /// Views `memory` as buffers of `stride` frames each.
    ///
    /// Taking `&'a mut` ensures that nothing else accesses the memory while
    /// the view, or any slice derived from it, is alive.
    pub(crate) fn new(memory: &'a mut [f32], stride: usize) -> Self {
        let count = memory.len().checked_div(stride).unwrap_or(0);
        Arena {
            base: NonNull::from(memory).cast::<f32>(),
            stride,
            count,
            _memory: PhantomData,
        }
    }

    /// The number of whole buffers in the arena.
    #[inline]
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// A pointer to the start of buffer `buf`, after checking that `len`
    /// frames of it lie inside the arena.
    #[inline]
    fn start(self, buf: u32, len: usize) -> *mut f32 {
        let buf = buf as usize;
        assert!(
            buf < self.count && len <= self.stride,
            "buffer {buf} (len {len}) is outside the arena"
        );
        // SAFETY: `buf < count` and `count * stride <= memory.len()`, so the
        // offset `buf * stride` lies inside the allocation borrowed in `new`,
        // and `buf * stride + len <= count * stride` keeps the whole slice
        // inside it too.
        unsafe { self.base.as_ptr().add(buf * self.stride) }
    }

    /// Reads the first `len` frames of buffer `buf`.
    ///
    /// # Safety
    ///
    /// For as long as the returned slice is alive, no slice of the same
    /// buffer obtained from [`Arena::write`] may be alive.
    #[inline]
    pub(crate) unsafe fn read(self, buf: u32, len: usize) -> &'a [f32] {
        let p = self.start(buf, len);
        // SAFETY: `p .. p + len` lies inside the borrowed memory (checked in
        // `start`), the memory is initialised `f32`s, and the caller
        // guarantees that no mutable slice of it is alive.
        unsafe { core::slice::from_raw_parts(p, len) }
    }

    /// Writes the first `len` frames of buffer `buf`.
    ///
    /// # Safety
    ///
    /// For as long as the returned slice is alive, no other slice of the same
    /// buffer, from [`Arena::read`] or [`Arena::write`], may be alive.
    #[inline]
    #[allow(
        clippy::mut_from_ref,
        reason = "exclusivity is the caller's documented obligation; `self` is a copyable view"
    )]
    pub(crate) unsafe fn write(self, buf: u32, len: usize) -> &'a mut [f32] {
        let p = self.start(buf, len);
        // SAFETY: as in `read`, plus the caller guarantees that this is the
        // only slice of the buffer that is alive.
        unsafe { core::slice::from_raw_parts_mut(p, len) }
    }
}

/// The parts from which the runner builds a [`Process`].
pub(crate) struct ProcessParts<'a, E> {
    /// Frames in this run.
    pub(crate) frames: usize,
    /// The engine frame of the run's first sample.
    pub(crate) frame: u64,
    /// The engine frame at which the running plan was adopted.
    pub(crate) adopted_at: u64,
    /// The environment.
    pub(crate) env: &'a Env,
    /// The plan's arena.
    pub(crate) arena: Arena<'a>,
    /// This node's input ports.
    pub(crate) inputs: &'a [InPort],
    /// This node's output ports.
    pub(crate) outputs: &'a [OutPort],
    /// The plan's buffer index lists.
    pub(crate) bufs: &'a [u32],
    /// Parameter targets at the start of the run.
    pub(crate) params: &'a [f64],
    /// Parameter ramp lengths at the start of the run.
    pub(crate) ramps: &'a [u32],
    /// The engine frames at which the parameters' last changes started.
    pub(crate) since: &'a [u64],
    /// Parameter changes inside the run, sorted by frame, then arrival.
    pub(crate) events: &'a [ParamEvent],
    /// The node's lead in the running plan.
    pub(crate) lead: u64,
    /// The node's event inputs.
    pub(crate) events_in: EventInputs<'a, E>,
    /// The node's event outputs.
    pub(crate) events_out: EventOutputs<'a, E>,
}

/// What a node sees while it processes one run.
///
/// It is passed to [`Node::process`](crate::Node::process).
///
/// **Changed in version 2:** it is generic over the event type, which
/// defaults to `()`. A version 1 node with `type Event = ();` keeps writing
/// `&mut Process<'_>`.
///
/// **Inputs**
/// - An unconnected input reads silence.
/// - An input with several connections reads their sum (see
///   [`ConnectOptions`](crate::ConnectOptions) for the summation rule).
///
/// **Outputs** must be written completely.
pub struct Process<'a, E: Copy + 'static = ()> {
    frames: usize,
    frame: u64,
    adopted_at: u64,
    env: &'a Env,
    arena: Arena<'a>,
    inputs: &'a [InPort],
    outputs: &'a [OutPort],
    bufs: &'a [u32],
    params: &'a [f64],
    ramps: &'a [u32],
    since: &'a [u64],
    events: &'a [ParamEvent],
    lead: u64,
    events_in: EventInputs<'a, E>,
    events_out: EventOutputs<'a, E>,
}

impl<'a, E: Copy + 'static> Process<'a, E> {
    /// Builds the view for one node.
    ///
    /// # Safety
    ///
    /// For the whole lifetime `'a`, both of these must hold:
    /// - the buffers listed by `outputs` are pairwise distinct;
    /// - every buffer listed by `outputs` is distinct from every buffer
    ///   listed by `inputs`.
    ///
    /// Also, no other code may access any buffer listed by `outputs`, or
    /// write any buffer listed by `inputs`. `Plan::validate` checks the first
    /// two conditions for every op. The runner ensures the last.
    pub(crate) unsafe fn from_parts(parts: ProcessParts<'a, E>) -> Self {
        Process {
            frames: parts.frames,
            frame: parts.frame,
            adopted_at: parts.adopted_at,
            env: parts.env,
            arena: parts.arena,
            inputs: parts.inputs,
            outputs: parts.outputs,
            bufs: parts.bufs,
            params: parts.params,
            ramps: parts.ramps,
            since: parts.since,
            events: parts.events,
            lead: parts.lead,
            events_in: parts.events_in,
            events_out: parts.events_out,
        }
    }

    /// The number of frames in this run.
    ///
    /// It is never 0, and never more than
    /// [`Env::max_block`](crate::Env::max_block).
    #[inline]
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// The engine frame of this run's first sample, counted from the first
    /// processed block.
    #[inline]
    #[must_use]
    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// The engine frame at which the plan this node runs under was adopted:
    /// the frame its first run started. A late adoption reports the frame it
    /// actually happened. Tap changes of that plan cross at this frame,
    /// except deferred retaps and fill crossfades, which are counted
    /// (`Status::retaps_deferred`, `Status::fill_crossfades`).
    ///
    /// Every op of the plan sees the same value, ghosts included.
    #[inline]
    #[must_use]
    pub fn adopted_at(&self) -> u64 {
        self.adopted_at
    }

    /// The sample rate and the longest possible run.
    #[inline]
    #[must_use]
    pub fn env(&self) -> &Env {
        self.env
    }

    /// The audio input ports, for reading.
    #[inline]
    #[must_use]
    pub fn inputs(&self) -> Inputs<'_> {
        Inputs {
            arena: self.arena,
            ports: self.inputs,
            bufs: self.bufs,
            frames: self.frames,
        }
    }

    /// The audio output ports, for writing.
    #[inline]
    pub fn outputs(&mut self) -> Outputs<'_> {
        Outputs {
            arena: self.arena,
            ports: self.outputs,
            bufs: self.bufs,
            frames: self.frames,
        }
    }

    /// The audio inputs and outputs at once, to read one while writing the
    /// other.
    #[inline]
    pub fn split(&mut self) -> (Inputs<'_>, Outputs<'_>) {
        let inputs = Inputs {
            arena: self.arena,
            ports: self.inputs,
            bufs: self.bufs,
            frames: self.frames,
        };
        let outputs = Outputs {
            arena: self.arena,
            ports: self.outputs,
            bufs: self.bufs,
            frames: self.frames,
        };
        (inputs, outputs)
    }

    /// Audio and event ports at once, to read some while writing others.
    pub fn parts(&mut self) -> Parts<'_, E> {
        Parts {
            inputs: Inputs {
                arena: self.arena,
                ports: self.inputs,
                bufs: self.bufs,
                frames: self.frames,
            },
            outputs: Outputs {
                arena: self.arena,
                ports: self.outputs,
                bufs: self.bufs,
                frames: self.frames,
            },
            events_in: self.events_in,
            events_out: self.events_out.reborrow(),
        }
    }

    /// Parameter `index`'s target at the start of this run.
    ///
    /// **Which changes it shows** depends on
    /// [`Config::param_visibility`](crate::Config::param_visibility):
    /// - `AfterRun` (the default): the last change whose frame is **before**
    ///   the run's first frame. A change inside the run, even at its first
    ///   frame, is seen here from the next run on.
    /// - `FromRunStart`: also a change **at** the run's first frame that is
    ///   neither late nor deferred. It is still delivered in
    ///   [`param_events`](Self::param_events) at frame 0.
    ///
    /// **In both modes** it also shows:
    /// - a value queued on the audio thread
    ///   ([`Audio::queue_param`](crate::Audio::queue_param)) that applies at
    ///   the run's first frame. It is also delivered in `param_events` at
    ///   frame 0, after control's changes there;
    /// - a value the plan carries
    ///   ([`Description::set_param`](crate::Description::set_param)), from
    ///   the adoption frame on. It is not delivered in `param_events`.
    ///
    /// **It depends on how runs are cut**, in both modes: it is a function of
    /// the run's start frame, and which frames start runs depends on the
    /// cuts. `param()` at the run start plus `param_events()` within the run
    /// reconstructs the exact trajectory, whatever the cuts.
    ///
    /// Changes sent while the node's group was suspended are applied before
    /// its first run, and show here then.
    ///
    /// For an index at or above [`Node::param_count`](crate::Node::param_count),
    /// it returns 0.
    #[inline]
    #[must_use]
    pub fn param(&self, index: ParamIndex) -> f64 {
        self.params.get(usize::from(index)).copied().unwrap_or(0.0)
    }

    /// Every parameter's target at the start of this run, by index, as
    /// [`param`](Self::param) gives them.
    #[inline]
    #[must_use]
    pub fn params(&self) -> &[f64] {
        self.params
    }

    /// Parameter `index`'s last change as of the start of this run, as
    /// [`param`](Self::param) defines it. Past
    /// [`Node::param_count`](crate::Node::param_count), every field is 0.
    #[must_use]
    pub fn param_value(&self, index: ParamIndex) -> ParamValue {
        let i = usize::from(index);
        ParamValue {
            target: self.params.get(i).copied().unwrap_or(0.0),
            ramp_frames: self.ramps.get(i).copied().unwrap_or(0),
            since: self.since.get(i).copied().unwrap_or(0),
        }
    }

    /// The parameter changes inside this run, sorted by frame, then by send
    /// order. It is the same under both parameter visibility modes.
    ///
    /// At each frame, values queued on the audio thread follow control's
    /// changes.
    ///
    /// Smoothing is up to the node. After the run, each parameter records its
    /// last change.
    #[inline]
    #[must_use]
    pub fn param_events(&self) -> &[ParamEvent] {
        self.events
    }

    /// The node's lead in the running plan.
    ///
    /// `frame() + lead()` is the heard frame of this run's first sample. The
    /// lead is 0 for a node that reaches no output.
    #[inline]
    #[must_use]
    pub fn lead(&self) -> u64 {
        self.lead
    }

    /// The event inputs.
    #[inline]
    #[must_use]
    pub fn events_in(&self) -> EventInputs<'_, E> {
        self.events_in
    }

    /// The event outputs.
    #[inline]
    pub fn events_out(&mut self) -> EventOutputs<'_, E> {
        self.events_out.reborrow()
    }
}

/// A node's audio input ports.
#[derive(Copy, Clone)]
pub struct Inputs<'a> {
    arena: Arena<'a>,
    ports: &'a [InPort],
    bufs: &'a [u32],
    frames: usize,
}

impl<'a> Inputs<'a> {
    /// The number of input ports.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.ports.len()
    }

    /// Whether the node has no input ports.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty()
    }

    /// Input port `port`.
    ///
    /// # Panics
    ///
    /// Panics if `port` is not below [`len`](Self::len).
    #[inline]
    #[must_use]
    pub fn port(&self, port: usize) -> Input<'a> {
        let p = &self.ports[port];
        let start = p.bufs as usize;
        Input {
            arena: self.arena,
            bufs: &self.bufs[start..start + usize::from(p.channels)],
            frames: self.frames,
            connected: p.kind != InKind::Silent,
        }
    }

    /// Every input port, in order.
    pub fn iter(&self) -> impl Iterator<Item = Input<'a>> + use<'a> {
        let this = *self;
        (0..this.len()).map(move |i| this.port(i))
    }
}

/// One audio input port.
#[derive(Copy, Clone)]
pub struct Input<'a> {
    arena: Arena<'a>,
    bufs: &'a [u32],
    frames: usize,
    connected: bool,
}

impl<'a> Input<'a> {
    /// The number of channels.
    #[inline]
    #[must_use]
    pub fn channels(&self) -> usize {
        self.bufs.len()
    }

    /// Channel `ch`: [`Process::frames`] samples.
    ///
    /// # Panics
    ///
    /// Panics if `ch` is not below [`channels`](Self::channels).
    #[inline]
    #[must_use]
    pub fn channel(&self, ch: usize) -> &'a [f32] {
        let buf = self.bufs[ch];
        // SAFETY: `buf` is listed by this node's input ports. By the contract
        // of `Process::from_parts`, no buffer listed by the input ports is
        // written by anyone while `'a` lasts: the node's own outputs are
        // distinct from it, and the runner writes nothing else during the
        // node's call.
        unsafe { self.arena.read(buf, self.frames) }
    }

    /// Whether no connection reaches this port, so it reads silence.
    #[inline]
    #[must_use]
    pub fn is_unconnected(&self) -> bool {
        !self.connected
    }
}

/// A node's audio output ports.
pub struct Outputs<'a> {
    arena: Arena<'a>,
    ports: &'a [OutPort],
    bufs: &'a [u32],
    frames: usize,
}

impl<'a> Outputs<'a> {
    /// The number of output ports.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.ports.len()
    }

    /// Whether the node has no output ports.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty()
    }

    /// Shortens every lifetime to the borrow of `self`, so that the views
    /// handed out cannot outlive it.
    #[inline]
    fn parts(&mut self) -> (Arena<'_>, &[OutPort], &[u32], usize) {
        (self.arena, self.ports, self.bufs, self.frames)
    }

    /// Output port `port`.
    ///
    /// # Panics
    ///
    /// Panics if `port` is not below [`len`](Self::len).
    #[inline]
    pub fn port(&mut self, port: usize) -> Output<'_> {
        let (arena, ports, bufs, frames) = self.parts();
        Output::new(arena, bufs, &ports[port], frames)
    }

    /// Every output port at once, in order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = Output<'_>> {
        let (arena, ports, bufs, frames) = self.parts();
        ports
            .iter()
            .map(move |p| Output::new(arena, bufs, p, frames))
    }
}

/// One audio output port.
pub struct Output<'a> {
    arena: Arena<'a>,
    bufs: &'a [u32],
    frames: usize,
    _exclusive: PhantomData<&'a mut [f32]>,
}

impl<'a> Output<'a> {
    #[inline]
    fn new(arena: Arena<'a>, bufs: &'a [u32], port: &OutPort, frames: usize) -> Self {
        let start = port.bufs as usize;
        Output {
            arena,
            bufs: &bufs[start..start + usize::from(port.channels)],
            frames,
            _exclusive: PhantomData,
        }
    }

    /// The number of channels.
    #[inline]
    #[must_use]
    pub fn channels(&self) -> usize {
        self.bufs.len()
    }

    /// Channel `ch`: [`Process::frames`] samples, all of which must be
    /// written.
    ///
    /// # Panics
    ///
    /// Panics if `ch` is not below [`channels`](Self::channels).
    #[inline]
    pub fn channel(&mut self, ch: usize) -> &mut [f32] {
        let buf = self.bufs[ch];
        // SAFETY: `buf` is listed by this node's output ports. By the contract
        // of `Process::from_parts`, it is distinct from every other output
        // buffer and every input buffer of this node, and nobody else
        // accesses it during the call. The returned slice borrows `self`
        // mutably, so no second slice of this channel can be obtained from
        // this `Output` while it lives. Other `Output`s of the same node
        // cover other buffers.
        unsafe { self.arena.write(buf, self.frames) }
    }

    /// Every channel at once, in order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut [f32]> {
        let (arena, bufs, frames) = self.parts();
        // SAFETY: the channels of one port are distinct buffers (see
        // `Process::from_parts`), so the slices yielded never overlap. All of
        // them borrow `self` mutably.
        bufs.iter().map(move |&b| unsafe { arena.write(b, frames) })
    }

    /// Writes `value` to every frame of every channel.
    pub fn fill(&mut self, value: f32) {
        for ch in self.iter_mut() {
            ch.fill(value);
        }
    }

    #[inline]
    fn parts(&mut self) -> (Arena<'_>, &[u32], usize) {
        (self.arena, self.bufs, self.frames)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::event::{EventIn, Incoming, OutCursor, PushError, PushTally};
    use crate::plan::{NONE, Span};
    use core::mem::MaybeUninit;

    fn env() -> Env {
        Env {
            sample_rate: 48_000,
            max_block: 4,
        }
    }

    #[test]
    fn split_reads_inputs_while_writing_outputs() {
        let env = env();
        // Buffers, each 4 frames long:
        // 0 holds the input, 1 and 2 are the stereo output, 3 is silent.
        let mut memory = vec![0.0_f32; 4 * 4];
        memory[0..4].copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        let ins = [
            InPort {
                channels: 1,
                kind: InKind::Direct,
                bufs: 0,
                edges: Span::EMPTY,
            },
            InPort {
                channels: 1,
                kind: InKind::Silent,
                bufs: 1,
                edges: Span::EMPTY,
            },
        ];
        let outs = [OutPort {
            channels: 2,
            bufs: 2,
            lines: NONE,
        }];
        let bufs = [0_u32, 3, 1, 2];
        let params = [0.5_f64];
        let ramps = [64_u32];
        let since = [7_u64];
        let events = [ParamEvent {
            frame: 1,
            index: 0,
            change: Change::Step(0.25),
            late: false,
            deferred: false,
        }];
        let items = [EventIn {
            frame: 2,
            late: false,
            deferred: false,
            feed: 0,
            kind: Incoming::Event(()),
        }];
        let in_ports: [&[EventIn<()>]; 1] = [&items];
        let fed = [true];
        let mut tally = PushTally::default();
        let mut no_items: [MaybeUninit<EventIn<()>>; 0] = [];
        let mut no_ports: [OutCursor; 0] = [];
        {
            let arena = Arena::new(&mut memory, 4);
            assert_eq!(arena.count(), 4);
            let events_in = EventInputs::new(2, &in_ports, &fed);
            let events_out = EventOutputs::new(1, &mut no_items, &mut no_ports, 3, &mut tally);
            // SAFETY: the output buffers 1 and 2 are distinct and are not
            // read as inputs (0 and 3), and nothing else touches `memory`
            // while `cx` lives.
            let mut cx = unsafe {
                Process::from_parts(ProcessParts {
                    frames: 3,
                    frame: 10,
                    adopted_at: 6,
                    env: &env,
                    arena,
                    inputs: &ins,
                    outputs: &outs,
                    bufs: &bufs,
                    params: &params,
                    ramps: &ramps,
                    since: &since,
                    events: &events,
                    lead: 0,
                    events_in,
                    events_out,
                })
            };
            assert_eq!(cx.frames(), 3);
            assert_eq!(cx.frame(), 10);
            assert_eq!(cx.adopted_at(), 6);
            assert_eq!(cx.param(0), 0.5);
            assert_eq!(cx.param(9), 0.0);
            let v = cx.param_value(0);
            assert_eq!((v.target, v.ramp_frames, v.since), (0.5, 64, 7));
            assert_eq!(cx.param_value(9).target, 0.0);
            assert_eq!(cx.param_events().len(), 1);
            assert_eq!(cx.lead(), 0);
            assert_eq!(cx.events_in().len(), 2);
            assert_eq!(cx.events_in().port(0).len(), 1);
            assert!(cx.events_in().is_unfed(1));
            assert_eq!(cx.events_out().len(), 1);
            assert_eq!(cx.events_out().port(0).push(0, ()), Err(PushError::Full));
            let gain = cx.param(0) as f32;
            let (inputs, mut outputs) = cx.split();
            assert_eq!(inputs.len(), 2);
            assert!(!inputs.port(0).is_unconnected());
            assert!(inputs.port(1).is_unconnected());
            assert_eq!(inputs.port(1).channel(0), &[0.0, 0.0, 0.0]);
            let src = inputs.port(0).channel(0);
            let mut out = outputs.port(0);
            assert_eq!(out.channels(), 2);
            for (o, i) in out.channel(0).iter_mut().zip(src) {
                *o = gain * *i;
            }
            for (o, i) in out.channel(1).iter_mut().zip(src) {
                *o = -*i;
            }
            let collected: usize = inputs.iter().map(|i| i.channels()).sum();
            assert_eq!(collected, 2);
        }
        assert_eq!(tally.full, 1, "the refused push was counted");
        assert_eq!(&memory[4..8], &[0.5, 1.0, 1.5, 0.0], "frame 4 untouched");
        assert_eq!(&memory[8..12], &[-1.0, -2.0, -3.0, 0.0]);
        assert_eq!(&memory[12..16], &[0.0; 4], "silent buffer untouched");
    }

    #[test]
    fn iter_mut_yields_disjoint_channels() {
        let env = env();
        let mut memory = vec![9.0_f32; 3 * 4];
        let outs = [
            OutPort {
                channels: 1,
                bufs: 0,
                lines: NONE,
            },
            OutPort {
                channels: 2,
                bufs: 1,
                lines: NONE,
            },
        ];
        let bufs = [0_u32, 1, 2];
        let mut tally = PushTally::default();
        let mut no_items: [MaybeUninit<EventIn<()>>; 0] = [];
        let mut no_ports: [OutCursor; 0] = [];
        {
            let arena = Arena::new(&mut memory, 4);
            let events_out = EventOutputs::new(0, &mut no_items, &mut no_ports, 4, &mut tally);
            // SAFETY: the output buffers 0, 1 and 2 are distinct, there are
            // no inputs, and nothing else touches `memory` while `cx` lives.
            let mut cx = unsafe {
                Process::from_parts(ProcessParts {
                    frames: 4,
                    frame: 0,
                    adopted_at: 0,
                    env: &env,
                    arena,
                    inputs: &[],
                    outputs: &outs,
                    bufs: &bufs,
                    params: &[],
                    ramps: &[],
                    since: &[],
                    events: &[],
                    lead: 0,
                    events_in: EventInputs::new(0, &[], &[]),
                    events_out,
                })
            };
            let mut parts = cx.parts();
            assert!(parts.events_in.is_empty() && parts.events_out.is_empty());
            let mut ports: Vec<Output<'_>> = parts.outputs.iter_mut().collect();
            for (n, port) in ports.iter_mut().enumerate() {
                for (c, ch) in port.iter_mut().enumerate() {
                    ch.fill((10 * n + c) as f32);
                }
            }
            drop(ports);
            parts.outputs.port(0).fill(-1.0);
        }
        assert_eq!(&memory[0..4], &[-1.0; 4]);
        assert_eq!(&memory[4..8], &[10.0; 4]);
        assert_eq!(&memory[8..12], &[11.0; 4]);
    }

    #[test]
    #[should_panic(expected = "outside the arena")]
    fn out_of_range_buffer_panics() {
        let mut memory = vec![0.0_f32; 4];
        let arena = Arena::new(&mut memory, 4);
        // SAFETY: no other slice of the memory is alive. The call panics
        // before creating one.
        let _ = unsafe { arena.read(1, 4) };
    }
}
