//! Shared helpers for the integration tests:
//! - a node type that covers every feature the engine has;
//! - counters for checking state survival;
//! - render helpers that work the same for `Audio`, `Offline` and
//!   `Stopped`.

#![allow(
    dead_code,
    reason = "each test binary uses a different subset of these helpers"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use leyline::{
    Audio, Config, Env, Io, Node, NodeId, Offline, ParamEvent, ParamIndex, Ports, Process,
    Processed, Stopped,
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
    c.param_queue_len = 64;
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
}

impl Kind {
    fn has_input(&self) -> bool {
        matches!(self, Kind::Gain | Kind::Delay { .. })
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
    /// Where to record what it does, if anywhere.
    pub probe: Option<Arc<Probe>>,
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
            probe: None,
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
                v = events[e].value;
            }
            e += 1;
        }
        *s = v as f32;
    }
}

impl Node for TestNode {
    type State = TestState;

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
            Kind::Dc { .. } | Kind::Gain => 1,
            _ => 0,
        }
    }

    fn param_default(&self, _index: ParamIndex) -> f64 {
        match self.kind {
            Kind::Dc { level } => level,
            _ => 1.0,
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.compat == older.compat && self.channels == older.channels && self.same_shape(older)
    }

    fn fade_on_insert(&self) -> bool {
        self.fade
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
        let mut events = [ParamEvent {
            frame: 0,
            index: 0,
            value: 0.0,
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
            Kind::Silent => {
                let mut outputs = cx.outputs();
                for mut port in outputs.iter_mut() {
                    port.fill(0.0);
                }
            }
        }
    }

    fn is_silent(&self, _state: &TestState) -> bool {
        matches!(self.kind, Kind::Silent)
    }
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

/// The bit patterns of `samples`, for exact comparisons that also tell
/// `-0.0` from `0.0`.
#[must_use]
pub fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}
