//! Shared helpers for the integration tests:
//! - a node type that covers every audio feature the engine has, including
//!   gates (scripted or parameter-driven), resume recording and a node that
//!   shows the bit pattern of its input;
//! - an event-port node that logs what it sees without allocating, and can
//!   also gate a group;
//! - counters and allocation-free recorders for checking what nodes did;
//! - render helpers that work the same for `Audio`, `Offline` and
//!   `Stopped`;
//! - the fade gains of the read model, computed as the engine computes its
//!   tables, and small builders shared by several files.

#![allow(
    dead_code,
    reason = "each test binary uses a different subset of these helpers"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use leyline::{
    Align, Audio, Change, Config, ConnectOptions, Description, Env, EventIn, EventPorts,
    GateContext, Incoming, Io, Node, NodeId, Offline, ParamEvent, ParamIndex, ParamValue, Ports,
    Process, Processed, ResetCause, Resume, Stopped,
};

/// Shorthand for a node identity.
#[must_use]
pub fn id(n: u128) -> NodeId {
    NodeId(n)
}

/// A configuration for tests.
/// - 48 kHz, with blocks of `block` frames.
/// - Fades of 16 frames.
/// - Stereo in and out, with roomy caps.
#[must_use]
pub fn config(block: u32) -> Config {
    let mut c = Config::new(48_000, block);
    c.fade_frames = 16;
    c.max_nodes = 64;
    c.max_connections = 256;
    c.max_fading_nodes = 64;
    c.max_fading_connections = 256;
    c.max_delay_frames = 4_096;
    c.max_delay_lines = 256;
    c.send_queue_len = 64;
    c
}

/// What a node instance has done, observed from the test.
#[derive(Debug, Default)]
pub struct Probe {
    made: AtomicUsize,
    dropped: AtomicUsize,
    runs: AtomicUsize,
    state_addr: AtomicUsize,
    last_frame: AtomicU64,
    resumes: AtomicUsize,
    silent_calls: AtomicUsize,
}

impl Probe {
    /// A fresh probe.
    #[must_use]
    pub fn new() -> Arc<Probe> {
        Arc::new(Probe::default())
    }

    /// States made for nodes carrying this probe.
    #[must_use]
    pub fn made(&self) -> usize {
        self.made.load(Ordering::SeqCst)
    }

    /// States dropped.
    #[must_use]
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    /// Runs processed.
    #[must_use]
    pub fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    /// The address of the state in the last run.
    ///
    /// Equal addresses across plans mean the same state value, not a copy.
    #[must_use]
    pub fn state_addr(&self) -> usize {
        self.state_addr.load(Ordering::SeqCst)
    }

    /// The engine frame at which the last run started.
    #[must_use]
    pub fn last_frame(&self) -> u64 {
        self.last_frame.load(Ordering::SeqCst)
    }

    /// Calls to `Node::resume`.
    #[must_use]
    pub fn resumes(&self) -> usize {
        self.resumes.load(Ordering::SeqCst)
    }

    /// Calls to `Node::is_silent`.
    #[must_use]
    pub fn silent_calls(&self) -> usize {
        self.silent_calls.load(Ordering::SeqCst)
    }
}

/// An allocation-free recorder of four-word entries, written on the audio
/// thread and read by the test.
#[derive(Debug)]
pub struct Rec {
    entries: Box<[[AtomicU64; 4]]>,
    len: AtomicUsize,
}

impl Rec {
    /// A recorder with room for `capacity` entries.
    #[must_use]
    pub fn new(capacity: usize) -> Arc<Rec> {
        Arc::new(Rec {
            entries: (0..capacity)
                .map(|_| core::array::from_fn(|_| AtomicU64::new(0)))
                .collect(),
            len: AtomicUsize::new(0),
        })
    }

    /// Records one entry. Entries beyond the room are counted, not stored.
    pub fn push(&self, words: [u64; 4]) {
        let i = self.len.fetch_add(1, Ordering::SeqCst);
        if let Some(e) = self.entries.get(i) {
            for (a, w) in e.iter().zip(words) {
                a.store(w, Ordering::SeqCst);
            }
        }
    }

    /// Everything recorded since the last call, in order.
    ///
    /// # Panics
    ///
    /// If more entries were recorded than the recorder holds.
    pub fn take(&self) -> Vec<[u64; 4]> {
        let n = self.len.swap(0, Ordering::SeqCst);
        assert!(
            n <= self.entries.len(),
            "the recorder overflowed: {n} entries"
        );
        self.entries[..n]
            .iter()
            .map(|e| core::array::from_fn(|k| e[k].load(Ordering::SeqCst)))
            .collect()
    }
}

/// A gate's decision table: `(frame, run)`, sorted by frame. The decision
/// at frame `D` is the entry with the largest frame not above `D`, and
/// "run" before the first entry.
pub type Script = &'static [(u64, bool)];

/// The value a gate records as `suspended_for` while its group runs.
pub const NOT_SUSPENDED: u64 = u64::MAX;

/// The decision of a scripted table at frame `d`.
#[must_use]
pub fn lookup(script: &[(u64, bool)], d: u64) -> bool {
    script.iter().rev().find(|e| e.0 <= d).is_none_or(|e| e.1)
}

/// How the test gates decide: by `script` at the decision frame, or, with
/// no script, by parameter 0 (run at 0.5 and above).
#[must_use]
pub fn decide(script: Option<Script>, cx: &GateContext<'_>) -> bool {
    match script {
        Some(s) => lookup(s, cx.frame()),
        None => cx.param(0) >= 0.5,
    }
}

/// What a [`TestNode`] does.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// A source that outputs parameter 0, sample-accurately. The default is
    /// `level`.
    Dc {
        /// The value of parameter 0 in a fresh state.
        level: f64,
    },
    /// A source that outputs 1.0 at engine frame `at` and 0 elsewhere.
    Impulse {
        /// The engine frame of the impulse.
        at: u64,
    },
    /// A source that outputs each sample's engine frame as `f32`.
    Ramp,
    /// Multiplies its input by parameter 0, sample-accurately. The default is
    /// 1.0.
    Gain,
    /// Delays its input by `frames`, and reports that latency.
    Delay {
        /// The delay and the latency, in frames.
        frames: u32,
    },
    /// A source that writes silence and says it is silent.
    Silent,
    /// A gate: writes silence, and decides its groups by `script`, or by
    /// parameter 0 (default `open`) without one.
    Gate {
        /// The default of parameter 0.
        open: f64,
        /// The decision table, if any.
        script: Option<Script>,
    },
    /// Writes the bit pattern of each input sample as a value:
    /// `+0.0` becomes `0.0` and `-0.0` becomes `2147483648.0`.
    Bits,
}

impl Kind {
    fn has_input(&self) -> bool {
        matches!(self, Kind::Gain | Kind::Delay { .. } | Kind::Bits)
    }
}

/// The node type of the integration tests.
#[derive(Clone, Debug)]
pub struct TestNode {
    /// What it does.
    pub kind: Kind,
    /// Channels on each port.
    pub channels: u16,
    /// Two values are compatible only if their `compat` values are equal, and
    /// their kinds have the same shape (for a delay, the same length).
    pub compat: u32,
    /// The answer to `fade_on_insert`.
    pub fade: bool,
    /// The answer to `fade_on_replace`, or `None` for the default.
    pub replace_fade: Option<bool>,
    /// For a delay: a replacement by another delay of as many channels,
    /// under the same identity, inherits its history (`Node::adopts_from`).
    /// A constant inherits from a constant likewise, with nothing to move.
    pub inherit: bool,
    /// Where to record what it does, if anywhere.
    pub probe: Option<Arc<Probe>>,
    /// Records each run: `[frame, frames, adopted_at, param(0) bits]`.
    pub runs: Option<Arc<Rec>>,
    /// Records each gate decision:
    /// `[frame, run, suspended_for or NOT_SUSPENDED, adopted_at]`.
    pub decisions: Option<Arc<Rec>>,
    /// Records each resume: `[frames, since, 0, 0]`.
    pub resumes: Option<Arc<Rec>>,
    ins: Vec<u16>,
    outs: Vec<u16>,
}

impl TestNode {
    /// A node of `kind` with `channels` channels per port.
    #[must_use]
    pub fn new(kind: Kind, channels: u16) -> Self {
        let ins = if kind.has_input() {
            vec![channels]
        } else {
            Vec::new()
        };
        TestNode {
            kind,
            channels,
            compat: 0,
            fade: true,
            replace_fade: None,
            inherit: false,
            probe: None,
            runs: None,
            decisions: None,
            resumes: None,
            ins,
            outs: vec![channels],
        }
    }

    /// A constant source at `level`, which parameter 0 can change.
    #[must_use]
    pub fn dc(level: f64, channels: u16) -> Self {
        Self::new(Kind::Dc { level }, channels)
    }

    /// A mono impulse at engine frame `at`.
    #[must_use]
    pub fn impulse(at: u64) -> Self {
        Self::new(Kind::Impulse { at }, 1)
    }

    /// A mono ramp of engine frame numbers.
    #[must_use]
    pub fn ramp() -> Self {
        Self::new(Kind::Ramp, 1)
    }

    /// A gain, controlled by parameter 0.
    #[must_use]
    pub fn gain(channels: u16) -> Self {
        Self::new(Kind::Gain, channels)
    }

    /// A mono delay of `frames`, which reports that latency.
    #[must_use]
    pub fn delay(frames: u32) -> Self {
        Self::new(Kind::Delay { frames }, 1)
    }

    /// A mono source that is silent and says so.
    #[must_use]
    pub fn silent() -> Self {
        Self::new(Kind::Silent, 1)
    }

    /// A gate driven by parameter 0, whose default is `open`: it runs its
    /// groups while the parameter is at least 0.5.
    #[must_use]
    pub fn gate(open: f64) -> Self {
        Self::new(Kind::Gate { open, script: None }, 1)
    }

    /// A gate driven by a decision table.
    #[must_use]
    pub fn gate_script(script: Script) -> Self {
        Self::new(
            Kind::Gate {
                open: 1.0,
                script: Some(script),
            },
            1,
        )
    }

    /// A mono node that writes the bit pattern of its input as a value.
    #[must_use]
    pub fn bits() -> Self {
        Self::new(Kind::Bits, 1)
    }

    /// Sets the compatibility tag. A different tag forces a fresh state.
    #[must_use]
    pub fn with_compat(mut self, compat: u32) -> Self {
        self.compat = compat;
        self
    }

    /// Records what instances of this node do into `probe`.
    #[must_use]
    pub fn with_probe(mut self, probe: &Arc<Probe>) -> Self {
        self.probe = Some(probe.clone());
        self
    }

    /// Opts out of fading in on insertion.
    #[must_use]
    pub fn without_insert_fade(mut self) -> Self {
        self.fade = false;
        self
    }

    /// Sets the answer to `fade_on_replace`.
    #[must_use]
    pub fn with_replace_fade(mut self, fade: bool) -> Self {
        self.replace_fade = Some(fade);
        self
    }

    /// Lets a replacement of this delay under the same identity start from
    /// the older delay's history (see the field `inherit`).
    #[must_use]
    pub fn with_inherit(mut self) -> Self {
        self.inherit = true;
        self
    }

    /// Records each run into `rec`.
    #[must_use]
    pub fn with_runs(mut self, rec: &Arc<Rec>) -> Self {
        self.runs = Some(rec.clone());
        self
    }

    /// Records each gate decision into `rec`.
    #[must_use]
    pub fn with_decisions(mut self, rec: &Arc<Rec>) -> Self {
        self.decisions = Some(rec.clone());
        self
    }

    /// Records each resume into `rec`.
    #[must_use]
    pub fn with_resumes(mut self, rec: &Arc<Rec>) -> Self {
        self.resumes = Some(rec.clone());
        self
    }

    fn same_shape(&self, older: &Self) -> bool {
        match (&self.kind, &older.kind) {
            (Kind::Delay { frames: a }, Kind::Delay { frames: b }) => a == b,
            (a, b) => core::mem::discriminant(a) == core::mem::discriminant(b),
        }
    }
}

/// The state of a [`TestNode`].
pub struct TestState {
    probe: Option<Arc<Probe>>,
    /// For a delay: one ring per channel, `frames` long.
    rings: Vec<Box<[f32]>>,
    pos: usize,
}

impl Drop for TestState {
    fn drop(&mut self) {
        if let Some(p) = &self.probe {
            p.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// The most parameter events one run reads. The tests stay well below it.
const MAX_EVENTS: usize = 64;

/// Writes the value of parameter 0 into each sample of `values`, starting
/// from `start` and following `events`.
fn param_curve(values: &mut [f32], start: f64, events: &[ParamEvent]) {
    let mut v = start;
    let mut e = 0;
    for (i, s) in values.iter_mut().enumerate() {
        while e < events.len() && events[e].frame as usize <= i {
            if events[e].index == 0 {
                v = events[e].change.target();
            }
            e += 1;
        }
        *s = v as f32;
    }
}

impl Node for TestNode {
    type State = TestState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        Ports::new(&self.ins, &self.outs)
    }

    fn latency(&self) -> u32 {
        match self.kind {
            Kind::Delay { frames } => frames,
            _ => 0,
        }
    }

    fn param_count(&self) -> u16 {
        match self.kind {
            Kind::Dc { .. } | Kind::Gain | Kind::Gate { .. } => 1,
            _ => 0,
        }
    }

    fn param_default(&self, _index: ParamIndex) -> f64 {
        match self.kind {
            Kind::Dc { level } => level,
            Kind::Gate { open, .. } => open,
            _ => 1.0,
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.compat == older.compat && self.channels == older.channels && self.same_shape(older)
    }

    fn fade_on_insert(&self) -> bool {
        self.fade
    }

    fn fade_on_replace(&self) -> bool {
        self.replace_fade.unwrap_or(self.fade)
    }

    fn adopts_from(&self, older: &Self) -> bool {
        self.inherit
            && self.channels == older.channels
            && matches!(
                (&self.kind, &older.kind),
                (Kind::Delay { .. }, Kind::Delay { .. }) | (Kind::Dc { .. }, Kind::Dc { .. })
            )
    }

    fn adopt_from(&self, state: &mut TestState, _older: &Self, older_state: &mut TestState) {
        // The newest samples of the older ring go, oldest first, to the end
        // of the new ring, which is read from its start: the delayed signal
        // continues where the older delay left off.
        let from = older_state.pos;
        for (new, old) in state.rings.iter_mut().zip(&older_state.rings) {
            let (l, n) = (new.len(), old.len());
            let m = l.min(n);
            for (k, s) in new[l - m..].iter_mut().enumerate() {
                *s = old[(from + n - m + k) % n];
            }
        }
        state.pos = 0;
    }

    fn make_state(&self, _env: &Env) -> TestState {
        if let Some(p) = &self.probe {
            p.made.fetch_add(1, Ordering::SeqCst);
        }
        let rings = match self.kind {
            Kind::Delay { frames } if frames > 0 => (0..self.channels)
                .map(|_| vec![0.0_f32; frames as usize].into_boxed_slice())
                .collect(),
            _ => Vec::new(),
        };
        TestState {
            probe: self.probe.clone(),
            rings,
            pos: 0,
        }
    }

    fn process(&self, state: &mut TestState, cx: &mut Process<'_>) {
        let frame = cx.frame();
        let n = cx.frames();
        if let Some(p) = &self.probe {
            p.runs.fetch_add(1, Ordering::SeqCst);
            p.state_addr.store(
                std::ptr::from_ref::<TestState>(state) as usize,
                Ordering::SeqCst,
            );
            p.last_frame.store(frame, Ordering::SeqCst);
        }
        if let Some(r) = &self.runs {
            r.push([frame, n as u64, cx.adopted_at(), cx.param(0).to_bits()]);
        }
        let mut events = [ParamEvent {
            frame: 0,
            index: 0,
            change: Change::Step(0.0),
            late: false,
            deferred: false,
        }; MAX_EVENTS];
        let count = cx.param_events().len().min(MAX_EVENTS);
        events[..count].copy_from_slice(&cx.param_events()[..count]);
        let events = &events[..count];
        let start = cx.param(0);

        match self.kind {
            Kind::Dc { .. } => {
                let mut outputs = cx.outputs();
                for mut port in outputs.iter_mut() {
                    for ch in port.iter_mut() {
                        param_curve(ch, start, events);
                    }
                }
            }
            Kind::Impulse { at } => {
                let mut outputs = cx.outputs();
                let mut port = outputs.port(0);
                for ch in port.iter_mut() {
                    for (i, s) in ch.iter_mut().enumerate() {
                        *s = if frame + i as u64 == at { 1.0 } else { 0.0 };
                    }
                }
            }
            Kind::Ramp => {
                let mut outputs = cx.outputs();
                let mut port = outputs.port(0);
                for ch in port.iter_mut() {
                    for (i, s) in ch.iter_mut().enumerate() {
                        *s = (frame + i as u64) as f32;
                    }
                }
            }
            Kind::Gain => {
                let (inputs, mut outputs) = cx.split();
                let input = inputs.port(0);
                let mut out = outputs.port(0);
                for c in 0..out.channels() {
                    let src = input.channel(c);
                    let dst = out.channel(c);
                    // The gain curve is written first, then multiplied in
                    // place.
                    param_curve(dst, start, events);
                    for (d, s) in dst.iter_mut().zip(src) {
                        *d *= *s;
                    }
                }
            }
            Kind::Delay { frames } => {
                let len = frames as usize;
                let (inputs, mut outputs) = cx.split();
                let input = inputs.port(0);
                let mut out = outputs.port(0);
                for c in 0..out.channels() {
                    let src = input.channel(c);
                    let dst = out.channel(c);
                    if len == 0 {
                        dst.copy_from_slice(src);
                        continue;
                    }
                    let ring = &mut state.rings[c];
                    let mut p = state.pos;
                    for (d, s) in dst.iter_mut().zip(src) {
                        *d = ring[p];
                        ring[p] = *s;
                        p += 1;
                        if p == len {
                            p = 0;
                        }
                    }
                }
                if len > 0 {
                    state.pos = (state.pos + n) % len;
                }
            }
            Kind::Silent | Kind::Gate { .. } => {
                let mut outputs = cx.outputs();
                for mut port in outputs.iter_mut() {
                    port.fill(0.0);
                }
            }
            Kind::Bits => {
                let (inputs, mut outputs) = cx.split();
                let input = inputs.port(0);
                let mut out = outputs.port(0);
                for c in 0..out.channels() {
                    let src = input.channel(c);
                    for (d, s) in out.channel(c).iter_mut().zip(src) {
                        *d = s.to_bits() as f32;
                    }
                }
            }
        }
    }

    fn is_silent(&self, _state: &TestState) -> bool {
        if let Some(p) = &self.probe {
            p.silent_calls.fetch_add(1, Ordering::SeqCst);
        }
        matches!(self.kind, Kind::Silent)
    }

    fn gate(&self, _state: &TestState, cx: &GateContext<'_>) -> bool {
        let script = match self.kind {
            Kind::Gate { script, .. } => script,
            _ => None,
        };
        let open = decide(script, cx);
        if let Some(r) = &self.decisions {
            r.push([
                cx.frame(),
                u64::from(open),
                cx.suspended_for().unwrap_or(NOT_SUSPENDED),
                cx.adopted_at(),
            ]);
        }
        open
    }

    fn resume(&self, _state: &mut TestState, resume: Resume) {
        if let Some(p) = &self.probe {
            p.resumes.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(r) = &self.resumes {
            r.push([resume.frames, resume.since, 0, 0]);
        }
    }
}

// ===== an event-port node =====

/// The event type of [`EvNode`].
pub type Ev = u32;

/// What an [`EvNode`] saw on an event input, or a parameter change it got.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum What {
    /// An event.
    Event(Ev),
    /// A reset.
    Reset(ResetCause),
    /// A parameter change.
    Param {
        /// The parameter.
        index: ParamIndex,
        /// The step value or ramp target.
        target: f64,
        /// The ramp length, 0 for a step.
        ramp: u32,
    },
}

/// One thing an [`EvNode`] logged.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Item {
    /// The engine frame: the run's first frame plus the item's frame.
    pub frame: u64,
    /// What it was.
    pub what: What,
    /// Its feed (0 for a parameter change).
    pub feed: u16,
    /// Its `late` flag.
    pub late: bool,
    /// Its `deferred` flag.
    pub deferred: bool,
}

impl Item {
    /// The same item, from feed `feed`.
    #[must_use]
    pub fn feed(mut self, feed: u16) -> Self {
        self.feed = feed;
        self
    }

    /// The same item, flagged late.
    #[must_use]
    pub fn late(mut self) -> Self {
        self.late = true;
        self
    }

    /// The same item, flagged deferred.
    #[must_use]
    pub fn deferred(mut self) -> Self {
        self.deferred = true;
        self
    }
}

fn item(frame: u64, what: What) -> Item {
    Item {
        frame,
        what,
        feed: 0,
        late: false,
        deferred: false,
    }
}

/// Event `code` at engine frame `frame`, from feed 0, unflagged.
#[must_use]
pub fn ev(frame: u64, code: Ev) -> Item {
    item(frame, What::Event(code))
}

/// A reset for `cause` at engine frame `frame`.
#[must_use]
pub fn reset(frame: u64, cause: ResetCause) -> Item {
    item(frame, What::Reset(cause))
}

/// A parameter change at engine frame `frame`.
#[must_use]
pub fn param(frame: u64, index: ParamIndex, target: f64, ramp: u32) -> Item {
    item(
        frame,
        What::Param {
            index,
            target,
            ramp,
        },
    )
}

const TAG_RESET: u64 = 1;
const TAG_PARAM: u64 = 2;

/// What an [`EvNode`] saw, recorded with atomics only, so the audio thread
/// never allocates for it.
pub struct Log {
    entries: Box<[[AtomicU64; 3]]>,
    len: AtomicUsize,
    value: [AtomicU64; 3],
}

impl Log {
    /// A log with room for `capacity` items.
    #[must_use]
    pub fn new(capacity: usize) -> Arc<Log> {
        Arc::new(Log {
            entries: (0..capacity)
                .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
                .collect(),
            len: AtomicUsize::new(0),
            value: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
        })
    }

    fn push(&self, words: [u64; 3]) {
        let i = self.len.fetch_add(1, Ordering::SeqCst);
        if let Some(e) = self.entries.get(i) {
            for (a, w) in e.iter().zip(words) {
                a.store(w, Ordering::SeqCst);
            }
        }
    }

    fn seen(&self, base: u64, e: &EventIn<Ev>) {
        let (tag, value) = match e.kind {
            Incoming::Event(v) => (0, u64::from(v)),
            Incoming::Reset(cause) => (
                TAG_RESET,
                match cause {
                    ResetCause::FeedChanged => 0,
                    ResetCause::Leaving => 1,
                    ResetCause::Seek => 2,
                    ResetCause::Suspended => 3,
                    _ => 4,
                },
            ),
        };
        let word = tag
            | (u64::from(e.late) << 2)
            | (u64::from(e.deferred) << 3)
            | (u64::from(e.feed) << 8)
            | (value << 32);
        self.push([base + u64::from(e.frame), word, 0]);
    }

    fn param(&self, base: u64, e: &ParamEvent) {
        let word = TAG_PARAM
            | (u64::from(e.late) << 2)
            | (u64::from(e.deferred) << 3)
            | (u64::from(e.index) << 8)
            | (u64::from(e.change.frames()) << 32);
        self.push([base + u64::from(e.frame), word, e.change.target().to_bits()]);
    }

    fn set_value(&self, v: ParamValue) {
        self.value[0].store(v.target.to_bits(), Ordering::SeqCst);
        self.value[1].store(u64::from(v.ramp_frames), Ordering::SeqCst);
        self.value[2].store(v.since, Ordering::SeqCst);
    }

    /// Parameter 0's last change, as the node read it at the start of its
    /// latest run.
    #[must_use]
    pub fn value(&self) -> ParamValue {
        ParamValue {
            target: f64::from_bits(self.value[0].load(Ordering::SeqCst)),
            ramp_frames: self.value[1].load(Ordering::SeqCst) as u32,
            since: self.value[2].load(Ordering::SeqCst),
        }
    }

    /// Everything logged since the last call, in order.
    ///
    /// # Panics
    ///
    /// If more items were logged than the log holds.
    pub fn take(&self) -> Vec<Item> {
        let n = self.len.swap(0, Ordering::SeqCst);
        assert!(n <= self.entries.len(), "the log overflowed: {n} items");
        self.entries[..n]
            .iter()
            .map(|e| {
                decode([
                    e[0].load(Ordering::SeqCst),
                    e[1].load(Ordering::SeqCst),
                    e[2].load(Ordering::SeqCst),
                ])
            })
            .collect()
    }
}

fn decode(words: [u64; 3]) -> Item {
    let [frame, word, target] = words;
    let mid = ((word >> 8) & 0xFFFF) as u16;
    let hi = (word >> 32) as u32;
    let what = match word & 3 {
        0 => What::Event(hi),
        TAG_RESET => What::Reset(match hi {
            0 => ResetCause::FeedChanged,
            1 => ResetCause::Leaving,
            2 => ResetCause::Seek,
            3 => ResetCause::Suspended,
            _ => panic!("an unknown reset cause"),
        }),
        _ => What::Param {
            index: mid,
            target: f64::from_bits(target),
            ramp: hi,
        },
    };
    let is_param = matches!(what, What::Param { .. });
    Item {
        frame,
        what,
        feed: if is_param { 0 } else { mid },
        late: (word >> 2) & 1 == 1,
        deferred: (word >> 3) & 1 == 1,
    }
}

const MONO: &[u16] = &[1];
const NO_PORTS: &[u16] = &[];

/// A node with event ports.
///
/// - With a log, it logs every parameter change and every item on every
///   event input, and parameter 0's last change at each run.
/// - With a script, it pushes the script to event output 0 in its first
///   run, ignoring the results.
/// - Otherwise, with an event output, it forwards every event of input 0,
///   `copies` times at the same frame (codes `v * 10 + k` when `copies > 1`).
/// - It writes silence on its audio outputs.
/// - As a gate ([`EvNode::gate`]) it decides its groups by a decision table
///   or by parameter 0.
#[derive(Clone)]
pub struct EvNode {
    latency: u32,
    compat: u32,
    audio_in: bool,
    audio_out: bool,
    events: EventPorts,
    params: u16,
    copies: u32,
    script: Option<&'static [(u32, Ev)]>,
    log: Option<Arc<Log>>,
    is_gate: bool,
    gate_script: Option<Script>,
    runs: Option<Arc<Rec>>,
    resumes: Option<Arc<Rec>>,
}

/// The state of an [`EvNode`].
pub struct EvState {
    ran: bool,
}

impl EvNode {
    fn base() -> Self {
        EvNode {
            latency: 0,
            compat: 0,
            audio_in: false,
            audio_out: false,
            events: EventPorts::NONE,
            params: 0,
            copies: 1,
            script: None,
            log: None,
            is_gate: false,
            gate_script: None,
            runs: None,
            resumes: None,
        }
    }

    /// An audio source of latency `latency`, without event ports.
    #[must_use]
    pub fn src(latency: u32) -> Self {
        EvNode {
            latency,
            audio_out: true,
            ..Self::base()
        }
    }

    /// An audio effect of latency `latency`, without event ports.
    #[must_use]
    pub fn fx(latency: u32) -> Self {
        EvNode {
            latency,
            audio_in: true,
            audio_out: true,
            ..Self::base()
        }
    }

    /// One event input forwarded to one event output, without audio.
    #[must_use]
    pub fn relay() -> Self {
        EvNode {
            events: EventPorts::new(1, 1),
            ..Self::base()
        }
    }

    /// One logged event input and one audio output.
    #[must_use]
    pub fn sink(log: &Arc<Log>) -> Self {
        EvNode {
            events: EventPorts::new(1, 0),
            audio_out: true,
            log: Some(log.clone()),
            ..Self::base()
        }
    }

    /// One event output that pushes `script` in its first run.
    #[must_use]
    pub fn pusher(script: &'static [(u32, Ev)]) -> Self {
        EvNode {
            events: EventPorts::new(0, 1),
            script: Some(script),
            ..Self::base()
        }
    }

    /// A gate without ports: by `script`, or, with `None`, by parameter 0
    /// (one parameter, 0 in a fresh state, so the gate starts closed).
    #[must_use]
    pub fn gate(script: Option<Script>) -> Self {
        EvNode {
            is_gate: true,
            gate_script: script,
            params: u16::from(script.is_none()),
            ..Self::base()
        }
    }

    /// Logs into `log`.
    #[must_use]
    pub fn logged(mut self, log: &Arc<Log>) -> Self {
        self.log = Some(log.clone());
        self
    }

    /// Reports `latency`.
    #[must_use]
    pub fn with_latency(mut self, latency: u32) -> Self {
        self.latency = latency;
        self
    }

    /// Adds a mono audio input.
    #[must_use]
    pub fn with_audio_in(mut self) -> Self {
        self.audio_in = true;
        self
    }

    /// Adds a mono audio output.
    #[must_use]
    pub fn with_audio_out(mut self) -> Self {
        self.audio_out = true;
        self
    }

    /// Sets the compatibility tag. A different tag forces a fresh state.
    #[must_use]
    pub fn with_compat(mut self, compat: u32) -> Self {
        self.compat = compat;
        self
    }

    /// Declares `params` parameters, each 0 in a fresh state.
    #[must_use]
    pub fn with_params(mut self, params: u16) -> Self {
        self.params = params;
        self
    }

    /// Forwards each event `copies` times.
    #[must_use]
    pub fn with_copies(mut self, copies: u32) -> Self {
        self.copies = copies;
        self
    }

    /// Declares `inputs` event inputs and `outputs` event outputs.
    #[must_use]
    pub fn with_event_ports(mut self, inputs: u16, outputs: u16) -> Self {
        self.events = EventPorts::new(inputs, outputs);
        self
    }

    /// Records each run into `rec`: `[frame, frames, adopted_at, param(0)
    /// bits]`.
    #[must_use]
    pub fn with_runs(mut self, rec: &Arc<Rec>) -> Self {
        self.runs = Some(rec.clone());
        self
    }

    /// Records each resume into `rec`: `[frames, since, 0, 0]`.
    #[must_use]
    pub fn with_resumes(mut self, rec: &Arc<Rec>) -> Self {
        self.resumes = Some(rec.clone());
        self
    }
}

impl Node for EvNode {
    type State = EvState;
    type Event = Ev;

    fn ports(&self) -> Ports<'_> {
        Ports::new(
            if self.audio_in { MONO } else { NO_PORTS },
            if self.audio_out { MONO } else { NO_PORTS },
        )
    }

    fn event_ports(&self) -> EventPorts {
        self.events
    }

    fn latency(&self) -> u32 {
        self.latency
    }

    fn param_count(&self) -> u16 {
        self.params
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.compat == older.compat
            && self.audio_in == older.audio_in
            && self.audio_out == older.audio_out
            && self.script.is_some() == older.script.is_some()
            && self.is_gate == older.is_gate
    }

    fn make_state(&self, _env: &Env) -> EvState {
        EvState { ran: false }
    }

    fn process(&self, state: &mut EvState, cx: &mut Process<'_, Ev>) {
        let base = cx.frame();
        if let Some(r) = &self.runs {
            r.push([
                base,
                cx.frames() as u64,
                cx.adopted_at(),
                cx.param(0).to_bits(),
            ]);
        }
        if let Some(log) = &self.log {
            for e in cx.param_events() {
                log.param(base, e);
            }
            log.set_value(cx.param_value(0));
            let ins = cx.events_in();
            for p in 0..ins.len() {
                for e in ins.port(p) {
                    log.seen(base, e);
                }
            }
        }
        let mut parts = cx.parts();
        if !parts.events_out.is_empty() {
            let ins = parts.events_in;
            let mut out = parts.events_out.port(0);
            if let Some(script) = self.script {
                if !state.ran {
                    for &(frame, code) in script {
                        let _ = out.push(frame, code);
                    }
                }
            } else if !ins.is_empty() {
                for e in ins.port(0) {
                    if let Incoming::Event(v) = e.kind {
                        for k in 0..self.copies {
                            let code = if self.copies == 1 { v } else { v * 10 + k };
                            let _ = out.push(e.frame, code);
                        }
                    }
                }
            }
        }
        for mut port in parts.outputs.iter_mut() {
            port.fill(0.0);
        }
        state.ran = true;
    }

    fn gate(&self, _state: &EvState, cx: &GateContext<'_>) -> bool {
        if self.is_gate {
            decide(self.gate_script, cx)
        } else {
            true
        }
    }

    fn resume(&self, _state: &mut EvState, resume: Resume) {
        if let Some(r) = &self.resumes {
            r.push([resume.frames, resume.since, 0, 0]);
        }
    }
}

/// A configuration for event tests: [`config`] with room for events.
#[must_use]
pub fn ev_config(block: u32) -> Config {
    let mut c = config(block);
    c.max_event_connections = 64;
    c.max_events_per_output = 64;
    c.max_events_per_input = 64;
    c.timed_send_capacity = 256;
    c.send_queue_len = 256;
    c.seek_queue_len = 4;
    c
}

/// The audio source of [`delayed`].
pub const SRC: u128 = 1;
/// The control-fed relay of [`delayed`].
pub const SEQ: u128 = 2;
/// The logged sink of [`delayed`].
pub const SINK: u128 = 3;

/// `src (latency lat)` feeds the audio input of `sink`, which goes to
/// output 0. Control feeds `seq`. With `events`, `seq` feeds `sink`'s
/// events, through a connection delayed by `lat`.
#[must_use]
pub fn delayed(lat: u32, seq: EvNode, log: &Arc<Log>, events: bool) -> Description<EvNode> {
    let (src, s, sink) = (id(SRC), id(SEQ), id(SINK));
    let mut d = Description::new();
    d.add(src, EvNode::src(lat))
        .add(s, seq)
        .add(sink, EvNode::sink(log).with_audio_in())
        .connect(src.port(0), sink.port(0))
        .connect_sends(s.port(0))
        .connect_output(sink.port(0), 0);
    if events {
        d.connect_events(s.port(0), sink.port(0));
    }
    d
}

/// Anything that renders a call: a live `Audio`, an `Offline` engine, or a
/// `Stopped` guard.
pub trait Renderer {
    /// Renders one call.
    fn call(&mut self, io: Io<'_, '_>) -> Processed;
}

impl Renderer for Audio<TestNode> {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        self.process(io)
    }
}

impl Renderer for Audio<EvNode> {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        self.process(io)
    }
}

impl Renderer for Offline<TestNode> {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        self.render(io)
    }
}

impl Renderer for Stopped<'_, TestNode> {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        self.process(io)
    }
}

/// Renders one call of `frames` frames with `inputs`, into `outputs` fresh
/// channels.
///
/// The output buffers start as NaN, so a frame the engine fails to write
/// shows up in the result.
pub fn render(
    r: &mut impl Renderer,
    frames: usize,
    inputs: &[Vec<f32>],
    outputs: usize,
) -> (Processed, Vec<Vec<f32>>) {
    let mut outs: Vec<Vec<f32>> = vec![vec![f32::NAN; frames]; outputs];
    let ins: Vec<&[f32]> = inputs.iter().map(Vec::as_slice).collect();
    let done = {
        let mut refs: Vec<&mut [f32]> = outs.iter_mut().map(Vec::as_mut_slice).collect();
        r.call(Io::new(frames, &ins, &mut refs))
    };
    (done, outs)
}

/// Renders `blocks` calls of `block` frames with no inputs, and returns each
/// output channel concatenated.
pub fn render_blocks(
    r: &mut impl Renderer,
    block: usize,
    blocks: usize,
    outputs: usize,
) -> Vec<Vec<f32>> {
    let mut all = vec![Vec::with_capacity(block * blocks); outputs];
    for _ in 0..blocks {
        let (_, outs) = render(r, block, &[], outputs);
        for (a, c) in all.iter_mut().zip(outs) {
            a.extend(c);
        }
    }
    all
}

/// Renders one call per entry of `sizes`, with no inputs, and returns each
/// output channel concatenated.
pub fn render_calls(r: &mut impl Renderer, sizes: &[usize], outputs: usize) -> Vec<Vec<f32>> {
    let mut all = vec![Vec::new(); outputs];
    for &n in sizes {
        let (_, outs) = render(r, n, &[], outputs);
        for (a, c) in all.iter_mut().zip(outs) {
            a.extend(c);
        }
    }
    all
}

/// Renders `blocks` calls of `block` frames of an event engine.
pub fn ev_blocks(audio: &mut Audio<EvNode>, block: usize, blocks: usize) {
    let _ = render_blocks(audio, block, blocks, 2);
}

/// The bit patterns of `samples`, for exact comparisons that also tell
/// `-0.0` from `0.0`.
#[must_use]
pub fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

/// Asserts that `got` equals `want` bit for bit, naming the first frame
/// that differs.
///
/// # Panics
///
/// If the lengths or any bit pattern differ.
pub fn assert_bits(got: &[f32], want: &[f32], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: length");
    if let Some(i) = got
        .iter()
        .zip(want)
        .position(|(g, w)| g.to_bits() != w.to_bits())
    {
        panic!(
            "{what}: frame {i} differs: got {} ({:#010x}), want {} ({:#010x})",
            got[i],
            got[i].to_bits(),
            want[i],
            want[i].to_bits()
        );
    }
}

/// A piecewise-constant signal of `len` frames: from each `(frame, value)`,
/// sorted by frame, the value holds until the next entry.
#[must_use]
pub fn steps(len: usize, at: &[(u64, f32)]) -> Vec<f32> {
    (0..len as u64)
        .map(|t| at.iter().rev().find(|e| e.0 <= t).map_or(0.0, |e| e.1))
        .collect()
}

// ===== the read model's gains =====

/// The fade-in gain at position `i` of a fade of `frames` frames (also the
/// retap and fill crossfade's rising gain), computed exactly as the engine
/// computes its table.
#[must_use]
pub fn fade_in(i: u64, frames: u64) -> f32 {
    let x = core::f64::consts::PI * (i as f64 + 0.5) / frames as f64;
    (0.5 - 0.5 * x.cos()) as f32
}

/// The fade-out gain at position `i`: the fade-in curve, mirrored.
#[must_use]
pub fn fade_out(i: u64, frames: u64) -> f32 {
    fade_in(frames - 1 - i, frames)
}

/// The gain of one read: a level gain (`None` for unity) times a cross gain
/// (`None` for unity), in that order, with no unity gain multiplied in.
#[must_use]
pub fn read_gain(level: Option<f32>, cross: Option<f32>) -> Option<f32> {
    match (level, cross) {
        (None, None) => None,
        (Some(l), None) => Some(l),
        (None, Some(c)) => Some(c),
        (Some(l), Some(c)) => Some(l * c),
    }
}

/// One read's contribution: `gain × x`, or `x` itself at unity.
#[must_use]
pub fn read(gain: Option<f32>, x: f32) -> f32 {
    gain.map_or(x, |g| g * x)
}

// ===== shared builders =====

/// Connection options without fades.
#[must_use]
pub fn quiet() -> ConnectOptions {
    ConnectOptions::new().with_fade(false)
}

/// A ramp straight to output 0, and through a delay of `delay` frames to
/// output 1. Output 0 is compensated by a line on the ramp's port.
#[must_use]
pub fn ramp_through(delay: u32) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp())
        .add(id(2), TestNode::delay(delay))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(1).port(0), 0)
        .connect_output(id(2).port(0), 1);
    d
}

/// The alignment switch of design §1.1: ramp `1` into delay `2` (10 frames)
/// and gain `3`; `2 -> 3` first, then `1 -> 3`, aligned (tap 10) or
/// unaligned (tap 0); `3` to output 0. Only `1 -> 3` fades.
#[must_use]
pub fn align_switch(aligned: bool) -> Description<TestNode> {
    let align = if aligned {
        Align::Aligned
    } else {
        Align::Unaligned
    };
    let (src, delay, gain) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(src, TestNode::ramp())
        .add(delay, TestNode::delay(10))
        .add(gain, TestNode::gain(1))
        .connect_with(src.port(0), delay.port(0), quiet())
        .connect_with(delay.port(0), gain.port(0), quiet())
        .connect_with(
            src.port(0),
            gain.port(0),
            ConnectOptions::new().with_align(align),
        )
        .connect_output_with(gain.port(0), 0, quiet());
    d
}
