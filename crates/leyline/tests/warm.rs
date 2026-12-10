//! Warming the scheduled plan (version 0.3.1).
//!
//! In the chunks between taking a plan scheduled ahead and adopting it, the
//! runner warms a share of the plan's ops and calls `Node::warm` for each.
//! These tests count those calls: warming never changes the output, a plan
//! adopted in the chunk that took it is not warmed, and no chunk warms more
//! than its share or `Config::warm_ops_per_chunk`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use leyline::{
    Audio, Config, Control, Description, Env, Io, Node, NodeId, Ports, Process, Processed, When,
};

/// The block length, and `max_block`: one chunk per call.
const BLOCK: usize = 64;
/// The nodes of the plans in the counting tests.
const NODES: u128 = 10;

/// A mono source of `level × (frames rendered mod 97)`. Its state counts
/// the frames it rendered, so a kept state shows. `warm` counts its calls.
struct W {
    level: f32,
    warmed: Arc<AtomicUsize>,
}

impl Node for W {
    type State = u64;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        Ports::new(&[], &[1])
    }

    fn compatible_with(&self, _older: &Self) -> bool {
        true
    }

    fn make_state(&self, _env: &Env) -> u64 {
        0
    }

    fn process(&self, state: &mut u64, cx: &mut Process<'_>) {
        let level = self.level;
        let mut t = *state;
        let mut outputs = cx.outputs();
        let mut port = outputs.port(0);
        for s in port.channel(0).iter_mut() {
            *s = level * (t % 97) as f32;
            t += 1;
        }
        *state = t;
    }

    fn warm(&self) {
        self.warmed.fetch_add(1, Ordering::SeqCst);
    }
}

fn config(warm: bool, cap: u32) -> Config {
    let mut c = Config::new(48_000, BLOCK as u32);
    c.warm_scheduled = warm;
    c.warm_ops_per_chunk = cap;
    c
}

fn engine(cfg: Config) -> (Control<W>, Audio<W>) {
    leyline::new::<W>(cfg).expect("a valid config")
}

/// Nodes `1..=count` to output 0, node `n` at level `n × scale`.
fn plan(count: u128, scale: f32, warmed: &Arc<AtomicUsize>) -> Description<W> {
    let mut d = Description::new();
    for n in 1..=count {
        let node = W {
            level: n as f32 * scale,
            warmed: warmed.clone(),
        };
        d.add(NodeId(n), node).connect_output(NodeId(n).port(0), 0);
    }
    d
}

/// Renders one block of output 0.
fn block(audio: &mut Audio<W>) -> Vec<f32> {
    let mut out = vec![f32::NAN; BLOCK];
    let inputs: [&[f32]; 0] = [];
    let done = {
        let mut outs: [&mut [f32]; 1] = [&mut out];
        audio.process(Io::new(BLOCK, &inputs, &mut outs))
    };
    assert_eq!(done, Processed::Rendered);
    out
}

/// Renders one block and returns how many ops it warmed.
fn warmed_in(audio: &mut Audio<W>, warmed: &AtomicUsize) -> usize {
    let before = warmed.load(Ordering::SeqCst);
    let _ = block(audio);
    warmed.load(Ordering::SeqCst) - before
}

/// The edits of `session`, as `(block, nodes, scale, blocks ahead)`: each
/// plan is published before that block, for frame 5 of the block `ahead`
/// blocks later. The last is adopted in the block that takes it.
const EDITS: [(usize, u128, f32, u64); 4] = [
    (2, 10, 0.5, 3),
    (8, 6, 0.25, 2),
    (14, 10, 2.0, 1),
    (20, 8, 1.5, 0),
];

/// Renders 30 blocks with the edits of `EDITS`, and returns the bit
/// patterns of output 0 and the ops warmed.
fn session(warm: bool) -> (Vec<u32>, usize) {
    let warmed = Arc::new(AtomicUsize::new(0));
    let (mut control, mut audio) = engine(config(warm, 4));
    control
        .publish(plan(NODES, 1.0, &warmed), When::Asap)
        .expect("compiles");
    let mut bits = Vec::new();
    for b in 0..30 {
        for &(at, count, scale, ahead) in &EDITS {
            if at == b {
                let frame = (b as u64 + ahead) * BLOCK as u64 + 5;
                control
                    .publish(plan(count, scale, &warmed), When::AtFrame(frame))
                    .expect("compiles");
            }
        }
        bits.extend(block(&mut audio).iter().map(|s| s.to_bits()));
        control.collect();
    }
    (bits, warmed.load(Ordering::SeqCst))
}

#[test]
fn warming_never_changes_the_output() {
    let (on, warmed_on) = session(true);
    let (off, warmed_off) = session(false);
    assert_eq!(on.len(), 30 * BLOCK);
    if let Some(i) = on.iter().zip(&off).position(|(a, b)| a != b) {
        panic!(
            "frame {i} differs: {:#010x} with warming, {:#010x} without",
            on[i],
            off[i]
        );
    }
    assert!(warmed_on > 0, "the plans scheduled ahead were warmed");
    assert_eq!(warmed_off, 0, "warm_scheduled false warms nothing");
}

#[test]
fn a_plan_adopted_in_the_chunk_that_took_it_is_not_warmed() {
    let warmed = Arc::new(AtomicUsize::new(0));
    let (mut control, mut audio) = engine(config(true, 512));
    control
        .publish(plan(NODES, 1.0, &warmed), When::Asap)
        .expect("compiles");
    assert_eq!(warmed_in(&mut audio, &warmed), 0, "the first plan, Asap");
    control
        .publish(plan(NODES, 0.5, &warmed), When::Asap)
        .expect("compiles");
    assert_eq!(warmed_in(&mut audio, &warmed), 0, "Asap");
    // The next block is [128, 192).
    control
        .publish(plan(NODES, 0.25, &warmed), When::AtFrame(168))
        .expect("compiles");
    assert_eq!(warmed_in(&mut audio, &warmed), 0, "inside the block");
    control
        .publish(plan(NODES, 2.0, &warmed), When::AtFrame(10))
        .expect("compiles");
    assert_eq!(warmed_in(&mut audio, &warmed), 0, "already passed");
    assert_eq!(warmed.load(Ordering::SeqCst), 0);
}

#[test]
fn no_chunk_warms_more_than_its_share_or_its_cap() {
    // Taken at 64 for frame 192: two chunks ahead, ten ops. The first
    // chunk's share is ceil(10 / 2) = 5, the second's what is left over one
    // chunk, each at most the cap. The adopting chunk warms nothing.
    let cases: [(u32, [usize; 3]); 3] = [(2, [2, 2, 0]), (100, [5, 5, 0]), (0, [0, 0, 0])];
    for (cap, want) in cases {
        let warmed = Arc::new(AtomicUsize::new(0));
        let (mut control, mut audio) = engine(config(true, cap));
        control
            .publish(plan(NODES, 1.0, &warmed), When::Asap)
            .expect("compiles");
        let _ = block(&mut audio);
        control.collect();
        control
            .publish(plan(NODES, 0.5, &warmed), When::AtFrame(192))
            .expect("compiles");
        let got: Vec<usize> = (0..3).map(|_| warmed_in(&mut audio, &warmed)).collect();
        assert_eq!(got, want, "cap {cap}");
    }
}

#[test]
fn warm_scheduled_false_warms_nothing() {
    let warmed = Arc::new(AtomicUsize::new(0));
    let (mut control, mut audio) = engine(config(false, 512));
    control
        .publish(plan(NODES, 1.0, &warmed), When::Asap)
        .expect("compiles");
    let _ = block(&mut audio);
    control
        .publish(plan(NODES, 0.5, &warmed), When::AtFrame(192))
        .expect("compiles");
    let got: Vec<usize> = (0..3).map(|_| warmed_in(&mut audio, &warmed)).collect();
    assert_eq!(got, [0, 0, 0]);
}
