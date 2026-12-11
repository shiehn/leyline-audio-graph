//! The adoption callback (version 0.6): `Audio::process_with` and
//! `Offline::render_with` run the host's code at the frame a plan takes over.
//!
//! The node under test reads a value the host owns. A counter advances by the
//! host's rate at every frame, so a rate that switches one frame early or late
//! changes every later sample. Each run, gate decision, resume and hand-over
//! is also recorded, in the order it happened.

mod common;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use common::{
    EvNode, Item, Log, Rec, Renderer, SEQ, SINK, TestNode, What, assert_bits, config, delayed,
    ev_config, id, render, render_calls,
};
use leyline::{
    Adoption, Align, Audio, Change, Config, ConnectOptions, Control, Description, Env, GateContext,
    GroupId, Io, Node, NodeId, Offline, PlanId, PlanInfo, Ports, Process, Processed, Resume,
    TapCrossing, Time, When,
};

const ORD: Ordering = Ordering::SeqCst;
/// The host's rate before its callback switches it, and after.
const SLOW: u64 = 1;
const FAST: u64 = 3;

// What a node or the host recorded.
const RUN: u64 = 1;
const GATE: u64 = 2;
const RESUME: u64 = 3;
const HAND_OVER: u64 = 4;
const CALLBACK: u64 = 5;

/// One recorded thing, with the host's rate at that moment.
#[derive(Copy, Clone, Debug)]
struct Step {
    what: u64,
    name: u64,
    frame: u64,
    frames: u64,
    rate: u64,
}

/// What the host owns and its nodes read.
struct Host {
    rate: AtomicU64,
    /// The count an inheriting counter took over.
    held: AtomicU64,
    steps: Arc<Rec>,
}

impl Host {
    fn new() -> Arc<Host> {
        Arc::new(Host {
            rate: AtomicU64::new(SLOW),
            held: AtomicU64::new(u64::MAX),
            steps: Rec::new(1_024),
        })
    }

    fn note(&self, what: u64, name: u64, frame: u64, frames: u64) {
        let rate = self.rate.load(ORD);
        self.steps.push([(what << 32) | name, frame, frames, rate]);
    }

    /// Everything recorded so far, in order.
    fn trace(&self) -> Vec<Step> {
        let step = |w: &[u64; 4]| Step {
            what: w[0] >> 32,
            name: w[0] & 0xFFFF_FFFF,
            frame: w[1],
            frames: w[2],
            rate: w[3],
        };
        self.steps.take().iter().map(step).collect()
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum Kind {
    /// Outputs a count that advances by the host's rate at every frame. A
    /// counter of another tag inherits the count.
    Counter(u32),
    /// Outputs the host's rate.
    Level,
    /// Copies its input, and reports this latency.
    Lag(u32),
    /// A gate that always answers this.
    Gate(bool),
}

struct HostNode {
    name: u64,
    kind: Kind,
    host: Arc<Host>,
}

struct HostState {
    count: u64,
    /// The frame after the last run.
    end: u64,
}

const MONO: &[u16] = &[1];

impl Node for HostNode {
    type State = HostState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        match self.kind {
            Kind::Counter(_) | Kind::Level => Ports::new(&[], MONO),
            Kind::Lag(_) => Ports::new(MONO, MONO),
            Kind::Gate(_) => Ports::NONE,
        }
    }

    fn latency(&self) -> u32 {
        match self.kind {
            Kind::Lag(frames) => frames,
            _ => 0,
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        match (self.kind, older.kind) {
            (Kind::Lag(_), Kind::Lag(_)) => true,
            (new, old) => new == old,
        }
    }

    fn adopts_from(&self, older: &Self) -> bool {
        matches!(
            (self.kind, older.kind),
            (Kind::Counter(_), Kind::Counter(_))
        )
    }

    fn adopt_from(&self, state: &mut HostState, _older: &Self, older_state: &mut HostState) {
        state.count = older_state.count;
        self.host.held.store(state.count, ORD);
        self.host.note(HAND_OVER, self.name, older_state.end, 0);
    }

    fn make_state(&self, _env: &Env) -> HostState {
        HostState { count: 0, end: 0 }
    }

    fn process(&self, state: &mut HostState, cx: &mut Process<'_>) {
        let rate = self.host.rate.load(ORD);
        let (frame, frames) = (cx.frame(), cx.frames() as u64);
        self.host.note(RUN, self.name, frame, frames);
        state.end = frame + frames;
        match self.kind {
            Kind::Counter(_) => {
                for s in cx.outputs().port(0).channel(0).iter_mut() {
                    *s = state.count as f32;
                    state.count += rate;
                }
            }
            Kind::Level => cx.outputs().port(0).fill(rate as f32),
            Kind::Lag(_) => {
                let (inputs, mut outputs) = cx.split();
                let input = inputs.port(0).channel(0);
                outputs.port(0).channel(0).copy_from_slice(input);
            }
            Kind::Gate(_) => {}
        }
    }

    fn gate(&self, _state: &HostState, cx: &GateContext<'_>) -> bool {
        self.host.note(GATE, self.name, cx.frame(), 0);
        self.kind != Kind::Gate(false)
    }

    fn resume(&self, _state: &mut HostState, resume: Resume) {
        self.host
            .note(RESUME, self.name, resume.since, resume.frames);
    }
}

impl Renderer for Audio<HostNode> {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        self.process(io)
    }
}

/// Renders through a closure, such as one that calls `process_with`.
struct By<F>(F);

impl<F: FnMut(Io<'_, '_>) -> Processed> Renderer for By<F> {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        (self.0)(io)
    }
}

fn by<F: FnMut(Io<'_, '_>) -> Processed>(render: F) -> By<F> {
    By(render)
}

/// An adoption as the callback got it: the plan, the offset and the frame.
type Seen = (PlanId, u32, u64);

fn seen(a: Adoption) -> Seen {
    (a.plan, a.offset, a.frame)
}

fn publish<N: Node>(control: &mut Control<N>, desc: Description<N>, when: When) -> PlanInfo {
    control
        .publish(desc, when)
        .unwrap_or_else(|e| panic!("refused: {:?}", e.error))
}

/// Appends each channel of `more` to `out`.
fn append(out: &mut [Vec<f32>], more: Vec<Vec<f32>>) {
    for (o, m) in out.iter_mut().zip(more) {
        o.extend(m);
    }
}

fn node(d: &mut Description<HostNode>, host: &Arc<Host>, name: u64, kind: Kind) -> NodeId {
    let n = id(u128::from(name));
    let host = host.clone();
    d.add(n, HostNode { name, kind, host });
    n
}

fn cfg() -> Config {
    let mut c = config(64);
    c.max_delay_frames = 1_024;
    c.fade_first_plan = false;
    c.tap_crossing = TapCrossing::AtAdoption;
    c
}

fn engine() -> (Control<HostNode>, Audio<HostNode>) {
    leyline::new::<HostNode>(cfg()).expect("a valid config")
}

const COUNT: u64 = 1;
/// The transport's lag before any growth.
const LAG: u32 = 10;

/// The host's transport: counter `COUNT` to output 0, delayed to line up with
/// output 1, which it reaches through a lag of `lag` frames. With `level`, a
/// new node that reads the host's rate also goes to output 1, undelayed.
fn transport(host: &Arc<Host>, lag: u32, level: bool) -> Description<HostNode> {
    let mut d = Description::new();
    let count = node(&mut d, host, COUNT, Kind::Counter(0));
    let lagged = node(&mut d, host, 2, Kind::Lag(lag));
    d.connect(count.port(0), lagged.port(0))
        .connect_output(count.port(0), 0)
        .connect_output(lagged.port(0), 1);
    if level {
        let level = node(&mut d, host, 3, Kind::Level);
        let undelayed = ConnectOptions::new().with_align(Align::Unaligned);
        d.connect_output_with(level.port(0), 1, undelayed);
    }
    d
}

/// `sizes`, which start at frame `start`, cut at frame `at`.
fn cut(sizes: &[usize], start: u64, at: u64) -> (Vec<usize>, Vec<usize>) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut frame = start;
    for &n in sizes {
        let end = frame + n as u64;
        let head = (at.clamp(frame, end) - frame) as usize;
        if head > 0 {
            before.push(head);
        }
        if head < n {
            after.push(n - head);
        }
        frame = end;
    }
    (before, after)
}

/// Publishes an edit of the transport at frame 512, and renders `sizes` from
/// there. Its plan takes over at frame `at`, `offset` frames into a call. With
/// `lag` above `LAG`, a delay line must grow first.
fn twin(what: &str, lag: u32, when: When, at: u64, offset: u32, sizes: &[usize]) {
    // Both engines run the first plan to frame 512, then publish the second.
    let start = || {
        let host = Host::new();
        let (mut control, mut audio) = engine();
        publish(&mut control, transport(&host, LAG, false), When::Asap);
        let out = render_calls(&mut audio, &[64; 8], 2);
        control.collect();
        let plan = publish(&mut control, transport(&host, lag, true), when).id;
        (host, control, audio, plan, out)
    };

    // The callback switches the rate.
    let (host, mut control, mut audio, plan, mut got) = start();
    let mut calls = Vec::new();
    let mut hooked = by(|io| {
        audio.process_with(io, &mut |a| {
            host.rate.store(FAST, ORD);
            calls.push(seen(a));
        })
    });
    append(&mut got, render_calls(&mut hooked, sizes, 2));
    assert_eq!(calls, vec![(plan, offset, at)], "{what}");
    assert_eq!(control.collect().last_adopted, Some((plan, at)), "{what}");
    let waited = control.status().adoptions_waited_for_growth;
    assert_eq!(waited, u64::from(lag > LAG), "{what}");

    // The reference knows the frame: it cuts its calls there, and switches the
    // rate between them.
    let (host, mut control, mut audio, plan, mut want) = start();
    let (before, after) = cut(sizes, 512, at);
    append(&mut want, render_calls(&mut audio, &before, 2));
    host.rate.store(FAST, ORD);
    append(&mut want, render_calls(&mut audio, &after, 2));
    assert_eq!(control.collect().last_adopted, Some((plan, at)), "{what}");

    for (c, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_bits(g, w, &format!("{what}, output {c}"));
    }
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn a_host_transport_matches_a_reference_that_cuts_its_calls() {
    let blocks = [64; 6];
    let long = [256, 64];
    let at = When::AtFrame;
    twin("the next frame", LAG, at(512), 512, 0, &blocks);
    twin("a later call's start", LAG, at(576), 576, 0, &blocks);
    twin("inside a call", LAG, at(549), 549, 37, &blocks);
    twin("a chunk boundary", LAG, at(576), 576, 64, &long);
    twin("inside a later chunk", LAG, at(613), 613, 101, &long);
    // The longer lag grows the counter's line in two steps, at 512 and at 576.
    twin("after growth", 300, When::Asap, 576, 0, &[64; 10]);
    twin("growth inside a call", 300, When::Asap, 576, 64, &[256; 3]);
}

const SLEEPER: u64 = 4;
const JOINER: u64 = 5;
const AWAKE: u64 = 6;
const LEAVER: u64 = 7;
const CLOSED: u64 = 10;
const OPEN: u64 = 11;

/// Counter `COUNT` to output 0, and to output 1:
/// - `SLEEPER`, in a group that gate `CLOSED` suspends;
/// - `AWAKE`, in a group that gate `OPEN` runs;
/// - `LEAVER`, in no group.
///
/// With `next`, the counter is an inheriting replacement, `JOINER` joins the
/// suspended group, which wakes it, and `LEAVER` is gone, so it fades out.
fn replacing(host: &Arc<Host>, next: bool) -> Description<HostNode> {
    let mut d = Description::new();
    let count = node(&mut d, host, COUNT, Kind::Counter(u32::from(next)));
    d.connect_output(count.port(0), 0);
    let closed = node(&mut d, host, CLOSED, Kind::Gate(false));
    let open = node(&mut d, host, OPEN, Kind::Gate(true));
    let mut level = |name: u64| {
        let n = node(&mut d, host, name, Kind::Level);
        d.connect_output(n.port(0), 1);
        n
    };
    let mut sleepers = vec![level(SLEEPER)];
    let awake = level(AWAKE);
    sleepers.extend(next.then(|| level(JOINER)));
    if !next {
        level(LEAVER);
    }
    d.group(GroupId(1), closed, sleepers)
        .group(GroupId(2), open, [awake]);
    d
}

#[test]
fn it_runs_between_the_old_plan_and_the_new() {
    // At the call's first frame, inside its first chunk, on a chunk boundary
    // and inside a later chunk.
    for at in [128_u64, 165, 192, 229] {
        let host = Host::new();
        let (mut control, mut audio) = engine();
        publish(&mut control, replacing(&host, false), When::Asap);
        let mut out = render_calls(&mut audio, &[64, 64], 2);
        let info = publish(&mut control, replacing(&host, true), When::AtFrame(at));
        assert_eq!((info.inherited_states, info.fading_nodes), (1, 1));
        let mut held = 0;
        let mut hooked = by(|io| {
            audio.process_with(io, &mut |a| {
                held = host.held.load(ORD);
                host.note(CALLBACK, 0, a.frame, 0);
                host.rate.store(FAST, ORD);
            })
        });
        append(&mut out, render_calls(&mut hooked, &[256], 2));
        assert_eq!(held, at, "the new counter held the older one's count");
        assert_eq!(control.status().group_wakes, 1, "at {at}");

        let trace = host.trace();
        let callback = trace.iter().position(|s| s.what == CALLBACK);
        let callback = callback.expect("the callback ran");
        let (before, after) = (&trace[..callback], &trace[callback + 1..]);
        let has = |steps: &[Step], what: u64, name: u64, frame: u64| {
            let found = |s: &&Step| (s.what, s.name, s.frame) == (what, name, frame);
            steps.iter().filter(found).count() == 1
        };

        // The adoption's own work is done: the counter took over its count, at
        // the older one's last frame, and the sleeper, asleep since 64, woke.
        assert!(has(before, HAND_OVER, COUNT, at), "{before:?}");
        assert!(has(before, RESUME, SLEEPER, 64), "{before:?}");
        // The old plan ran up to `at`, at the old rate, and nothing ran past it.
        for name in [COUNT, AWAKE, LEAVER] {
            let runs = before.iter().filter(|s| s.what == RUN && s.name == name);
            let end = runs.fold(0, |end, s| {
                assert_eq!(s.frame, end, "node {name} ran without a gap");
                end + s.frames
            });
            assert_eq!(end, at, "node {name} finished the old plan");
        }
        let ran = |s: &&Step| s.what == RUN || s.what == GATE;
        for s in before.iter().filter(ran) {
            assert!(s.frame < at && s.rate == SLOW, "at {at}: {s:?}");
        }
        // Every gate and node of the new plan, the ghost included, comes after
        // it, and sees the new rate.
        for s in after {
            assert!(ran(&s), "at {at}: {s:?}");
            assert!(s.frame >= at && s.rate == FAST, "at {at}: {s:?}");
        }
        assert!(has(after, GATE, OPEN, at), "{after:?}");
        for name in [COUNT, SLEEPER, JOINER, AWAKE, LEAVER] {
            assert!(has(after, RUN, name, at), "node {name}: {after:?}");
        }

        let counted = |t: u64| if t < at { t } else { at + FAST * (t - at) };
        let want: Vec<f32> = (0..384).map(|t| counted(t) as f32).collect();
        assert_bits(&out[0], &want, &format!("the count, at {at}"));
    }
}

/// The adoptions the callback got in one call.
fn call(audio: &mut Audio<TestNode>, frames: usize) -> (Processed, Vec<Seen>) {
    let mut calls = Vec::new();
    let mut hooked = by(|io| audio.process_with(io, &mut |a| calls.push(seen(a))));
    let (done, _) = render(&mut hooked, frames, &[], 2);
    (done, calls)
}

#[test]
fn it_runs_once_per_adoption_and_never_otherwise() {
    let none = |audio: &mut Audio<TestNode>, frames: usize| {
        assert_eq!(call(audio, frames), (Processed::Rendered, vec![]));
    };
    let runs = Rec::new(256);
    let plan = || {
        let mut d = Description::new();
        d.add(id(1), TestNode::dc(0.5, 1).with_runs(&runs))
            .connect_output(id(1).port(0), 0);
        d
    };
    // One call that adopts `plan` at `offset`, as the nodes and control see it.
    let once = |control: &mut Control<TestNode>,
                audio: &mut Audio<TestNode>,
                frames: usize,
                plan: PlanId,
                offset: u32| {
        let at = audio.frame() + u64::from(offset);
        let want = (Processed::Rendered, vec![(plan, offset, at)]);
        assert_eq!(call(audio, frames), want);
        assert_eq!(control.collect().last_adopted, Some((plan, at)));
        let first = runs.take().into_iter().find(|w| w[2] == at);
        assert_eq!(first.map(|w| w[0]), Some(at), "`Process::adopted_at`");
    };
    let cfg = config(64);
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");

    // No plan at all.
    let silent = (Processed::SilentNoPlan, vec![]);
    assert_eq!(call(&mut audio, 64), silent);
    let p = publish(&mut control, plan(), When::Asap).id;
    once(&mut control, &mut audio, 64, p, 0);
    none(&mut audio, 64);
    none(&mut audio, 200);

    // A plan taken in one call, and adopted inside the next.
    let at = When::AtFrame(audio.frame() + 64 + 37);
    let p = publish(&mut control, plan(), at).id;
    none(&mut audio, 64);
    once(&mut control, &mut audio, 64, p, 37);
    none(&mut audio, 64);

    // Only the plan that takes over is told, not the one it displaced.
    publish(&mut control, plan(), When::Asap);
    let p = publish(&mut control, plan(), When::Asap).id;
    once(&mut control, &mut audio, 64, p, 0);

    // A late plan, told at the frame it really takes over.
    let p = publish(&mut control, plan(), When::AtFrame(0)).id;
    once(&mut control, &mut audio, 64, p, 0);

    // On a later chunk boundary of a long call.
    let at = When::AtFrame(audio.frame() + 128);
    let p = publish(&mut control, plan(), at).id;
    once(&mut control, &mut audio, 200, p, 128);

    // Control owns the engine: the call is silent, and the plan waits.
    let p = publish(&mut control, plan(), When::Asap).id;
    let stopped = control.try_take().expect("no callback is running");
    let silent = (Processed::SilentControlOwns, vec![]);
    assert_eq!(call(&mut audio, 64), silent);
    stopped.resume();
    once(&mut control, &mut audio, 64, p, 0);

    // A plan that control's own rendering adopts is not told later.
    let p = publish(&mut control, plan(), When::Asap).id;
    let mut stopped = control.try_take().expect("no callback is running");
    let _ = render(&mut stopped, 64, &[], 2);
    stopped.resume();
    none(&mut audio, 64);
    let adopted = control.collect().last_adopted;
    assert_eq!(adopted.map(|a| a.0), Some(p));
}

/// Call lengths, some longer than `max_block` (64).
const SIZES: [usize; 8] = [64, 100, 17, 128, 1, 200, 63, 65];

/// Constant 1 through gain 2 to both outputs, and input 1 through gain 6 to
/// output 1. In stages 1 and 2, ramp 3 also feeds gain 6, through a delay of
/// 10 frames, then of 100: the delay is replaced, and the input's line grows.
fn stage(n: u8) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 2))
        .add(id(2), TestNode::gain(2))
        .add(id(6), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0)
        .connect_input(1, id(6).port(0))
        .connect_output(id(6).port(0), 1);
    if n < 3 {
        let delay = if n == 1 { 10 } else { 100 };
        d.add(id(3), TestNode::ramp())
            .add(id(4), TestNode::delay(delay))
            .connect(id(3).port(0), id(4).port(0))
            .connect(id(4).port(0), id(6).port(0));
    }
    d
}

/// Fades, ghosts, growth, retaps and parameters, with inputs.
fn audio_run(control: &mut Control<TestNode>, r: &mut impl Renderer) -> Vec<Vec<f32>> {
    let mut out = vec![Vec::new(); 2];
    for (n, ahead) in [(1_u8, 0_u64), (2, 50), (3, 64), (1, 150)] {
        let at = When::AtFrame(control.status().frame + ahead);
        publish(control, stage(n), at);
        let gain = Change::Step(0.25 * f64::from(n));
        control
            .set_param(id(2), 0, gain, Time::NowPlus(5))
            .expect("a change");
        for frames in SIZES {
            let start = control.status().frame;
            let input = |k: u64| (start + k) as f32 * 0.01;
            let ins: Vec<Vec<f32>> = vec![(0..frames as u64).map(input).collect(); 2];
            append(&mut out, render(r, frames, &ins, 2).1);
        }
        control.collect();
    }
    out
}

/// Events, a ring that comes and goes, and a gated group.
fn event_run(control: &mut Control<EvNode>, r: &mut impl Renderer, log: &Arc<Log>) -> Vec<Item> {
    let gate = id(10);
    for (code, lat, ahead) in [(0_u32, 0, 0), (1, 20, 50), (2, 0, 64), (3, 20, 150)] {
        let mut d = delayed(lat, EvNode::relay(), log, true);
        d.add(gate, EvNode::gate(None))
            .group(GroupId(1), gate, [id(SINK)]);
        let at = When::AtFrame(control.status().frame + ahead);
        publish(control, d, at);
        let open = Change::Step(f64::from((code + 1) % 2));
        control
            .set_param(gate, 0, open, Time::Now)
            .expect("a change");
        control
            .send(id(SEQ), 0, code, Time::NowPlus(5))
            .expect("a send");
        render_calls(r, &SIZES, 2);
        control.collect();
    }
    log.take()
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn an_empty_callback_changes_nothing() {
    let start = || leyline::new::<TestNode>(config(64)).expect("valid");
    let (mut control, mut audio) = start();
    let plain = audio_run(&mut control, &mut audio);
    let plain_status = control.status();
    let (mut control, mut audio) = start();
    let mut hooked = by(|io| audio.process_with(io, &mut |_| {}));
    let empty = audio_run(&mut control, &mut hooked);
    assert_eq!(control.status(), plain_status);
    for (e, p) in empty.iter().zip(&plain) {
        assert!(p.iter().any(|&s| s != 0.0), "the output carries signal");
        assert_bits(e, p, "an empty callback");
    }

    let start = || leyline::new::<EvNode>(ev_config(64)).expect("valid");
    let (plain_log, log) = (Log::new(4_096), Log::new(4_096));
    let (mut control, mut audio) = start();
    let plain = event_run(&mut control, &mut audio, &plain_log);
    let plain_status = control.status();
    let (mut control, mut audio) = start();
    let mut hooked = by(|io| audio.process_with(io, &mut |_| {}));
    let empty = event_run(&mut control, &mut hooked, &log);
    assert_eq!(control.status(), plain_status);
    assert!(plain.iter().any(|i| matches!(i.what, What::Event(_))));
    assert_eq!(empty, plain);
}

/// One way of rendering the same script.
trait Drive {
    fn control(&mut self) -> &mut Control<HostNode>;
    fn call(&mut self, n: usize, on_adopt: &mut (impl FnMut(Adoption) + Send)) -> Vec<Vec<f32>>;
}

/// A live engine, each call of which runs on a thread of its own.
struct Live(Control<HostNode>, Audio<HostNode>);

impl Drive for Live {
    fn control(&mut self) -> &mut Control<HostNode> {
        &mut self.0
    }

    fn call(&mut self, n: usize, on_adopt: &mut (impl FnMut(Adoption) + Send)) -> Vec<Vec<f32>> {
        let audio = &mut self.1;
        let work = || {
            let mut hooked = by(|io| audio.process_with(io, on_adopt));
            render(&mut hooked, n, &[], 2).1
        };
        thread::scope(|s| s.spawn(work).join()).expect("the audio thread panicked")
    }
}

impl Drive for Offline<HostNode> {
    fn control(&mut self) -> &mut Control<HostNode> {
        &mut self.control
    }

    fn call(&mut self, n: usize, on_adopt: &mut (impl FnMut(Adoption) + Send)) -> Vec<Vec<f32>> {
        let mut hooked = by(|io| self.render_with(io, on_adopt));
        render(&mut hooked, n, &[], 2).1
    }
}

/// Adopts at a call's first frame, inside a call and on a chunk boundary. The
/// callback derives the rate from the frame it is given.
fn session(e: &mut impl Drive) -> (Vec<Vec<f32>>, Vec<Seen>) {
    let host = Host::new();
    let (mut out, mut calls) = (vec![Vec::new(); 2], Vec::new());
    let script: [(bool, u64, [usize; 3]); 4] = [
        (false, 0, [64, 100, 17]),
        (true, 0, [128, 1, 64]),
        (false, 37, [64, 100, 200]),
        (true, 64, [200, 63, 65]),
    ];
    for (level, ahead, sizes) in script {
        let at = When::AtFrame(e.control().status().frame + ahead);
        publish(e.control(), transport(&host, LAG, level), at);
        for n in sizes {
            let more = e.call(n, &mut |a| {
                host.rate.store(a.frame % 7 + 2, ORD);
                calls.push(seen(a));
            });
            append(&mut out, more);
        }
    }
    (out, calls)
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn offline_equals_live_with_a_callback() {
    let (control, audio) = engine();
    let (live, live_calls) = session(&mut Live(control, audio));
    let mut off = Offline::<HostNode>::new(cfg()).expect("a valid config");
    let (offline, calls) = session(&mut off);
    assert_eq!(off.control.status().late_adoptions, 0);
    let offsets: Vec<u32> = calls.iter().map(|c| c.1).collect();
    assert_eq!(offsets, [0, 0, 37, 64]);
    assert_eq!(calls, live_calls);
    for (o, l) in offline.iter().zip(&live) {
        assert_bits(o, l, "offline against live");
    }
}

#[test]
fn a_panic_leaves_the_call_after_the_adoption() {
    let at = 64 + 37;
    let host = Host::new();
    let (mut control, mut audio) = engine();
    publish(&mut control, transport(&host, LAG, false), When::Asap);
    render_calls(&mut audio, &[64], 2);
    let next = transport(&host, LAG, true);
    let plan = publish(&mut control, next, When::AtFrame(at)).id;
    let mut calls = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut hooked = by(|io| {
            audio.process_with(io, &mut |a| {
                calls.push(seen(a));
                panic!("the host panics on purpose");
            })
        });
        render(&mut hooked, 64, &[], 2)
    }));
    assert!(result.is_err(), "the panic leaves the call");
    assert_eq!(calls, vec![(plan, 37, at)]);
    assert_eq!(audio.frame(), 64, "the call is not counted");
    assert_eq!(control.collect().last_adopted, Some((plan, at)));
    // The old plan ran up to the adoption, and the new plan did not run.
    let trace = host.trace();
    let runs = trace.iter().filter(|s| s.what == RUN);
    assert_eq!(runs.map(|s| s.frame + s.frames).max(), Some(at));

    // Offline, the adoption is left for the next collection.
    let mut off = Offline::<HostNode>::new(cfg()).expect("a valid config");
    publish(&mut off.control, transport(&host, LAG, false), When::Asap);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut hooked = by(|io| off.render_with(io, &mut |_| panic!("on purpose")));
        render(&mut hooked, 64, &[], 2)
    }));
    assert!(result.is_err(), "the panic leaves the render");
    assert_eq!(off.frame(), 0, "the render is not counted");
    assert!(off.control.collect().last_adopted.is_some());
}
