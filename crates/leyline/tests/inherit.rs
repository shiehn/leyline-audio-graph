//! Inheriting replacements (version 0.4): a node that keeps its identity
//! but is not compatible may start its fresh state from the older one at
//! the adoption frame (`Node::adopts_from`, `Node::adopt_from`).
//!
//! The node under test is a delay line with a buffer of its own. A
//! replacement with a larger buffer copies the older buffer's newest
//! history, so the delayed signal has no hole. A ramp feeds it, so every
//! sample tells the frame it came from.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use common::assert_bits;
use leyline::{
    Audio, CompileError, Config, Control, Description, Env, Io, Node, NodeId, Offline, Ports,
    Process, Processed, When,
};

const RAMP: NodeId = NodeId(1);
const DELAY: NodeId = NodeId(2);
const BLOCK: usize = 64;
const SEQ: Ordering = Ordering::SeqCst;

/// What the instances made from one node value did.
struct Seen {
    made: AtomicUsize,
    dropped: AtomicUsize,
    hooks: AtomicUsize,
    /// The older state's next frame when the hook ran.
    hook_saw: AtomicU64,
    /// The first frame processed, or `u64::MAX`.
    first: AtomicU64,
    /// The frame after the last one processed.
    end: AtomicU64,
}

impl Seen {
    fn new() -> Arc<Seen> {
        Arc::new(Seen {
            made: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            hooks: AtomicUsize::new(0),
            hook_saw: AtomicU64::new(u64::MAX),
            first: AtomicU64::new(u64::MAX),
            end: AtomicU64::new(0),
        })
    }

    fn made(&self) -> usize {
        self.made.load(SEQ)
    }

    fn dropped(&self) -> usize {
        self.dropped.load(SEQ)
    }

    fn hooks(&self) -> usize {
        self.hooks.load(SEQ)
    }
}

/// A ramp of engine frames, or a delay of `delay` frames on a buffer of
/// `len` frames. A delay inherits from an older delay whose buffer is not
/// larger, if `inherit`.
#[derive(Clone)]
enum Dl {
    Ramp,
    Delay {
        len: usize,
        delay: usize,
        inherit: bool,
        seen: Arc<Seen>,
    },
}

fn delay(len: usize, delay: usize, inherit: bool, seen: &Arc<Seen>) -> Dl {
    Dl::Delay {
        len,
        delay,
        inherit,
        seen: seen.clone(),
    }
}

/// A delay's buffer holds frame `t` at `t % len`; `written` counts the
/// frames written, `end` is the frame after the last run.
struct DlState {
    ring: Box<[f32]>,
    written: u64,
    end: u64,
    seen: Option<Arc<Seen>>,
}

impl Drop for DlState {
    fn drop(&mut self) {
        if let Some(s) = &self.seen {
            s.dropped.fetch_add(1, SEQ);
        }
    }
}

const MONO: &[u16] = &[1];

impl Node for Dl {
    type State = DlState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        match self {
            Dl::Ramp => Ports::new(&[], MONO),
            Dl::Delay { .. } => Ports::new(MONO, MONO),
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        match (self, older) {
            (Dl::Ramp, Dl::Ramp) => true,
            (
                Dl::Delay { len, delay, .. },
                Dl::Delay {
                    len: l, delay: d, ..
                },
            ) => len == l && delay == d,
            _ => false,
        }
    }

    fn adopts_from(&self, older: &Self) -> bool {
        match (self, older) {
            (Dl::Delay { len, inherit, .. }, Dl::Delay { len: l, .. }) => *inherit && len >= l,
            _ => false,
        }
    }

    fn adopt_from(&self, state: &mut DlState, _older: &Self, older_state: &mut DlState) {
        if let Dl::Delay { seen, .. } = self {
            seen.hooks.fetch_add(1, SEQ);
            seen.hook_saw.store(older_state.end, SEQ);
        }
        // The newest history, at the same positions modulo the new length.
        let (len, old) = (state.ring.len() as u64, older_state.ring.len() as u64);
        let w = older_state.written;
        for k in 1..=len.min(old).min(w) {
            let t = w - k;
            state.ring[(t % len) as usize] = older_state.ring[(t % old) as usize];
        }
        state.written = w;
    }

    fn make_state(&self, _env: &Env) -> DlState {
        let (len, seen) = match self {
            Dl::Ramp => (0, None),
            Dl::Delay { len, seen, .. } => {
                seen.made.fetch_add(1, SEQ);
                (*len, Some(seen.clone()))
            }
        };
        DlState {
            ring: vec![0.0; len].into_boxed_slice(),
            written: 0,
            end: 0,
            seen,
        }
    }

    fn process(&self, state: &mut DlState, cx: &mut Process<'_>) {
        let frame = cx.frame();
        let n = cx.frames() as u64;
        match self {
            Dl::Ramp => {
                let mut outputs = cx.outputs();
                let mut port = outputs.port(0);
                for (i, s) in port.channel(0).iter_mut().enumerate() {
                    *s = (frame + i as u64) as f32;
                }
            }
            Dl::Delay { delay, seen, .. } => {
                seen.first.fetch_min(frame, SEQ);
                seen.end.store(frame + n, SEQ);
                let (d, len) = (*delay as u64, state.ring.len() as u64);
                let (inputs, mut outputs) = cx.split();
                let src = inputs.port(0).channel(0);
                let mut port = outputs.port(0);
                for (o, &x) in port.channel(0).iter_mut().zip(src) {
                    let w = state.written;
                    *o = if w >= d {
                        state.ring[((w - d) % len) as usize]
                    } else {
                        0.0
                    };
                    state.ring[(w % len) as usize] = x;
                    state.written = w + 1;
                }
            }
        }
        state.end = frame + n;
    }
}

fn cfg() -> Config {
    let mut c = Config::new(48_000, BLOCK as u32);
    c.fade_frames = 16;
    c.fade_first_plan = false;
    c.max_nodes = 16;
    c.max_connections = 32;
    c.max_fading_nodes = 8;
    c.max_fading_connections = 32;
    c.max_delay_lines = 16;
    c.input_channels = 0;
    c.output_channels = 1;
    c
}

fn engine() -> (Control<Dl>, Audio<Dl>) {
    leyline::new::<Dl>(cfg()).expect("a valid config")
}

/// The ramp into the delay `node`, to output 0.
fn graph(node: Dl) -> Description<Dl> {
    let mut d = Description::new();
    d.add(RAMP, Dl::Ramp)
        .add(DELAY, node)
        .connect(RAMP.port(0), DELAY.port(0))
        .connect_output(DELAY.port(0), 0);
    d
}

/// Output 0 of one call per entry of `sizes`.
fn run(audio: &mut Audio<Dl>, sizes: &[usize]) -> Vec<f32> {
    let mut all = Vec::new();
    for &n in sizes {
        let mut out = vec![f32::NAN; n];
        let inputs: [&[f32]; 0] = [];
        let mut outs: [&mut [f32]; 1] = [&mut out];
        assert_eq!(
            audio.process(Io::new(n, &inputs, &mut outs)),
            Processed::Rendered
        );
        all.extend(out);
    }
    all
}

/// The ramp delayed by `before` frames until frame `at`, by `after` from it.
fn delayed(len: usize, at: u64, before: u64, after: u64) -> Vec<f32> {
    (0..len as u64)
        .map(|t| {
            let d = if t < at { before } else { after };
            if t >= d { (t - d) as f32 } else { 0.0 }
        })
        .collect()
}

#[test]
fn a_growing_delay_line_is_continuous() {
    for at in [128_u64, 100] {
        let (mut control, mut audio) = engine();
        let small = delay(64, 16, false, &Seen::new());
        control.publish(graph(small), When::Asap).expect("compiles");
        let mut grown = run(&mut audio, &[BLOCK]);
        let big = delay(256, 16, true, &Seen::new());
        let info = control
            .publish(graph(big), When::AtFrame(at))
            .expect("compiles");
        let counts = (info.inherited_states, info.fresh_states, info.fading_nodes);
        assert_eq!(counts, (1, 1, 0), "at {at}");
        grown.extend(run(&mut audio, &[BLOCK; 7]));
        assert_eq!(control.collect().last_adopted.map(|a| a.1), Some(at));

        // The larger buffer from the start.
        let (mut rc, mut ra) = engine();
        let seen = Seen::new();
        rc.publish(graph(delay(256, 16, false, &seen)), When::Asap)
            .expect("compiles");
        let mut reference = run(&mut ra, &[BLOCK]);
        let info = rc
            .publish(graph(delay(256, 16, false, &seen)), When::AtFrame(at))
            .expect("compiles");
        assert_eq!(info.kept_states, 2);
        reference.extend(run(&mut ra, &[BLOCK; 7]));
        assert_bits(&grown, &reference, &format!("grown at {at}"));
        let want = delayed(8 * BLOCK, at, 16, 16);
        assert_bits(&grown, &want, &format!("the ramp, delayed, at {at}"));
    }
}

#[test]
fn a_longer_delay_reads_inherited_history() {
    for at in [128_u64, 100] {
        let (mut control, mut audio) = engine();
        let small = delay(64, 16, false, &Seen::new());
        control.publish(graph(small), When::Asap).expect("compiles");
        let mut out = run(&mut audio, &[BLOCK]);
        // 48 frames back from the adoption lie in the 64 inherited.
        let longer = delay(256, 48, true, &Seen::new());
        let info = control
            .publish(graph(longer), When::AtFrame(at))
            .expect("compiles");
        assert_eq!(info.inherited_states, 1);
        out.extend(run(&mut audio, &[BLOCK; 7]));
        let want = delayed(8 * BLOCK, at, 16, 48);
        assert_bits(&out, &want, &format!("a longer delay at {at}"));
    }
}

#[test]
fn the_hook_runs_once_at_the_adoption_frame() {
    for (at, again) in [(128_u64, false), (100, false), (100, true)] {
        let (old, new) = (Seen::new(), Seen::new());
        let (mut control, mut audio) = engine();
        control
            .publish(graph(delay(64, 16, false, &old)), When::Asap)
            .expect("compiles");
        run(&mut audio, &[BLOCK]);
        let next = || graph(delay(256, 16, true, &new));
        let info = control
            .publish(next(), When::AtFrame(at))
            .expect("compiles");
        assert_eq!(info.inherited_states, 1);
        if again {
            // Repeated before any adoption: the first plan is displaced.
            control
                .publish(next(), When::AtFrame(at))
                .expect("compiles");
        }
        run(&mut audio, &[BLOCK; 3]);
        let what = format!("at {at}, again {again}");
        assert_eq!((new.hooks(), old.hooks()), (1, 0), "{what}");
        assert_eq!(
            old.end.load(SEQ),
            at,
            "the older instance ran up to it: {what}"
        );
        assert_eq!(
            new.hook_saw.load(SEQ),
            at,
            "the hook came after that: {what}"
        );
        assert_eq!(
            new.first.load(SEQ),
            at,
            "the new instance runs from it: {what}"
        );
        // A later plan keeps the new instance and calls nothing.
        control.publish(next(), When::Asap).expect("compiles");
        run(&mut audio, &[BLOCK; 2]);
        assert_eq!(new.hooks(), 1, "{what}");
    }
}

#[test]
fn the_hook_is_not_called_otherwise() {
    // Compatible: the state is kept.
    let (a, b) = (Seen::new(), Seen::new());
    let (mut control, mut audio) = engine();
    control
        .publish(graph(delay(64, 16, true, &a)), When::Asap)
        .expect("compiles");
    run(&mut audio, &[BLOCK]);
    let info = control
        .publish(graph(delay(64, 16, true, &b)), When::Asap)
        .expect("compiles");
    assert_eq!((info.kept_states, info.inherited_states), (2, 0));
    run(&mut audio, &[BLOCK; 2]);
    assert_eq!((a.hooks(), b.hooks(), b.made()), (0, 0, 0), "kept");

    // `adopts_from` false: a crossfade through a ghost, as before.
    let (a, b) = (Seen::new(), Seen::new());
    let (mut control, mut audio) = engine();
    control
        .publish(graph(delay(64, 16, false, &a)), When::Asap)
        .expect("compiles");
    run(&mut audio, &[BLOCK]);
    let info = control
        .publish(graph(delay(256, 16, false, &b)), When::Asap)
        .expect("compiles");
    assert_eq!((info.inherited_states, info.fading_nodes), (0, 1));
    run(&mut audio, &[BLOCK; 2]);
    assert_eq!((a.hooks(), b.hooks()), (0, 0), "a plain replacement");

    // A new identity.
    let (a, b) = (Seen::new(), Seen::new());
    let (mut control, mut audio) = engine();
    control
        .publish(graph(delay(64, 16, false, &a)), When::Asap)
        .expect("compiles");
    run(&mut audio, &[BLOCK]);
    let other = NodeId(9);
    let mut d = Description::new();
    d.add(RAMP, Dl::Ramp)
        .add(other, delay(256, 16, true, &b))
        .connect(RAMP.port(0), other.port(0))
        .connect_output(other.port(0), 0);
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.inherited_states, 0);
    run(&mut audio, &[BLOCK; 2]);
    assert_eq!(b.hooks(), 0, "a new identity");

    // Superseded before its adoption: its fresh state goes back to control.
    let (a, b, c) = (Seen::new(), Seen::new(), Seen::new());
    let (mut control, mut audio) = engine();
    control
        .publish(graph(delay(64, 16, false, &a)), When::Asap)
        .expect("compiles");
    run(&mut audio, &[BLOCK]);
    let far = When::AtFrame(1 << 40);
    let info = control
        .publish(graph(delay(256, 16, true, &b)), far)
        .expect("compiles");
    assert_eq!(info.inherited_states, 1);
    run(&mut audio, &[BLOCK]);
    let back = || graph(delay(64, 16, false, &c));
    control.publish(back(), When::Asap).expect("compiles");
    run(&mut audio, &[BLOCK; 4]);
    control.publish(back(), When::Asap).expect("compiles");
    run(&mut audio, &[BLOCK; 2]);
    control.collect();
    assert_eq!(b.hooks(), 0, "a superseded plan");
    assert_eq!(
        (b.made(), b.dropped()),
        (1, 1),
        "its fresh state, dropped on control"
    );
}

#[test]
fn an_inheriting_replacement_does_not_fade() {
    // A replacement fades by default; an inheriting one does not.
    let (mut control, mut audio) = engine();
    control
        .publish(graph(delay(64, 16, false, &Seen::new())), When::Asap)
        .expect("compiles");
    let mut out = run(&mut audio, &[BLOCK]);
    let info = control
        .publish(
            graph(delay(256, 16, true, &Seen::new())),
            When::AtFrame(100),
        )
        .expect("compiles");
    let fading = (info.fading_nodes, info.fading_connections);
    assert_eq!((fading, info.inherited_states), ((0, 0), 1));
    out.extend(run(&mut audio, &[BLOCK; 3]));
    assert_bits(&out, &delayed(4 * BLOCK, 100, 16, 16), "no fade, no hole");
}

#[test]
fn the_older_state_is_dropped_on_control() {
    let (old, new) = (Seen::new(), Seen::new());
    let (mut control, mut audio) = engine();
    control
        .publish(graph(delay(64, 16, false, &old)), When::Asap)
        .expect("compiles");
    run(&mut audio, &[BLOCK]);
    control.collect();
    let keep = || graph(delay(256, 16, true, &new));
    control.publish(keep(), When::Asap).expect("compiles");
    run(&mut audio, &[BLOCK]);
    assert_eq!(new.hooks(), 1);
    assert_eq!(old.dropped(), 0, "never dropped on the audio thread");
    let mut dropped = control.collect().states_dropped;
    control.publish(keep(), When::Asap).expect("compiles");
    run(&mut audio, &[BLOCK; 2]);
    dropped += control.collect().states_dropped;
    assert_eq!(dropped, 1, "the older state, on control");
    assert_eq!((old.made(), old.dropped()), (1, 1));
    assert_eq!(new.dropped(), 0, "the new state runs on");
    drop(control);
    assert_eq!(new.dropped(), 1);
}

/// The ramp into three delays `10`, `11` and `12`, of buffers `lens`, to
/// output 0.
fn three(lens: [usize; 3], seen: &Arc<Seen>) -> Description<Dl> {
    let mut d = Description::new();
    d.add(RAMP, Dl::Ramp);
    for (k, len) in lens.into_iter().enumerate() {
        let n = NodeId(10 + k as u128);
        d.add(n, delay(len, 16, true, seen))
            .connect(RAMP.port(0), n.port(0))
            .connect_output(n.port(0), 0);
    }
    d
}

#[test]
fn capacity_is_refused_above_the_reserve() {
    let mut c = cfg();
    c.max_fading_nodes = 2;
    let seen = Seen::new();
    let (mut control, mut audio) = leyline::new::<Dl>(c).expect("a valid config");
    control
        .publish(three([64; 3], &seen), When::Asap)
        .expect("compiles");
    run(&mut audio, &[BLOCK]);
    let err = control
        .publish(three([256; 3], &seen), When::Asap)
        .expect_err("three inheriting replacements exceed a reserve of two");
    let want = CompileError::InheritCapacity {
        inheriting: 3,
        ghosts: 0,
        cap: 2,
    };
    assert_eq!(err.error, want);
    let info = control
        .publish(three([256, 256, 64], &seen), When::Asap)
        .expect("two fill the reserve exactly");
    assert_eq!(info.inherited_states, 2);
    run(&mut audio, &[BLOCK; 2]);
    assert_eq!(seen.hooks(), 2);
}

/// One way of rendering the same script.
trait Drive {
    fn control(&mut self) -> &mut Control<Dl>;
    fn call(&mut self, frames: usize) -> Vec<f32>;
}

struct Off(Offline<Dl>);

impl Drive for Off {
    fn control(&mut self) -> &mut Control<Dl> {
        &mut self.0.control
    }

    fn call(&mut self, frames: usize) -> Vec<f32> {
        let mut out = vec![f32::NAN; frames];
        let inputs: [&[f32]; 0] = [];
        let mut outs: [&mut [f32]; 1] = [&mut out];
        let done = self.0.render(Io::new(frames, &inputs, &mut outs));
        assert_eq!(done, Processed::Rendered);
        out
    }
}

/// A live engine with its audio half on another thread.
struct Live {
    control: Control<Dl>,
    requests: Sender<usize>,
    replies: Receiver<Vec<f32>>,
    player: JoinHandle<Audio<Dl>>,
}

impl Live {
    fn new() -> Self {
        let (control, mut audio) = engine();
        let (requests, rx) = mpsc::channel::<usize>();
        let (tx, replies) = mpsc::channel();
        let player = thread::spawn(move || {
            for frames in rx {
                if tx.send(run(&mut audio, &[frames])).is_err() {
                    break;
                }
            }
            audio
        });
        Live {
            control,
            requests,
            replies,
            player,
        }
    }

    fn finish(self) {
        drop(self.requests);
        let audio = self.player.join().expect("the audio thread panicked");
        self.control
            .shutdown()
            .expect("the audio thread has stopped");
        drop(audio);
    }
}

impl Drive for Live {
    fn control(&mut self) -> &mut Control<Dl> {
        &mut self.control
    }

    fn call(&mut self, frames: usize) -> Vec<f32> {
        self.requests
            .send(frames)
            .expect("the audio thread is alive");
        self.replies.recv().expect("the audio thread replied")
    }
}

/// Renders `n` calls, of lengths above and below `max_block`.
fn calls<D: Drive>(d: &mut D, n: usize, out: &mut Vec<f32>) {
    const SIZES: [usize; 6] = [64, 100, 17, 128, 1, 63];
    for _ in 0..n {
        let frames = SIZES[out.len() % SIZES.len()];
        out.extend(d.call(frames));
    }
}

/// Grows, inheriting, at a frame inside a call, then lengthens the delay
/// into the inherited history, then keeps it.
fn session<D: Drive>(d: &mut D) -> Vec<f32> {
    let mut out = Vec::new();
    let at = |len: usize, ahead: u64| When::AtFrame(len as u64 + ahead);
    let first = graph(delay(64, 16, false, &Seen::new()));
    d.control()
        .publish(first, When::AtFrame(0))
        .expect("compiles");
    calls(d, 4, &mut out);
    let grow = graph(delay(256, 16, true, &Seen::new()));
    d.control()
        .publish(grow, at(out.len(), 37))
        .expect("compiles");
    calls(d, 6, &mut out);
    let seen = Seen::new();
    let longer = || graph(delay(1_024, 200, true, &seen));
    let info = d
        .control()
        .publish(longer(), at(out.len(), 50))
        .expect("compiles");
    assert_eq!(info.inherited_states, 1);
    calls(d, 8, &mut out);
    d.control()
        .publish(longer(), at(out.len(), 3))
        .expect("compiles");
    calls(d, 4, &mut out);
    out
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn offline_equals_live_with_inheriting_replacements() {
    let mut live = Live::new();
    let live_out = session(&mut live);
    live.finish();
    let mut off = Off(Offline::new(cfg()).expect("a valid config"));
    let off_out = session(&mut off);
    assert_eq!(off.0.control.status().late_adoptions, 0);
    assert!(
        off_out.iter().any(|&s| s != 0.0),
        "the output carries signal"
    );
    assert_bits(&off_out, &live_out, "offline against live");
}
