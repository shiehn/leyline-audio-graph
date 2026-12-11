//! The speed measurements of the brief. They are ignored by default.
//!
//! ```text
//! cargo test --release --test bench -- --ignored --nocapture
//! LEYLINE_BENCH_BLOCKS=100000 cargo test --release --test bench -- --ignored --nocapture
//! ```
//!
//! **The graphs.** There are three graphs of 1,000 nodes whose processing
//! does nothing, so only the engine's own work is timed:
//! - **chain:** one path through every node. This is the reference for the
//!   2 % budget.
//! - **fan-in:** 999 sources summed into one bus. This is reported
//!   separately, because summing 999 inputs is engine work.
//! - **random DAG:** each node reads one to three random earlier nodes.
//!
//! **The budgets**
//! - `Audio::process` should take at most 2 % of a 128-frame block at
//!   48 kHz, which is 53.3 µs. The test prints the median and the 99.9th
//!   percentile.
//! - Compiling and publishing a changed graph should take at most 5 ms on
//!   the control thread. The change is one node toggled between two
//!   incompatible values. The test prints the median and the maximum.
//!
//! The thread is not pinned, because `std` cannot pin it. Pin it with
//! `taskset` on Linux when you compare against the budget.

use std::time::{Duration, Instant};

use leyline::{Audio, Config, Description, Env, Io, Node, NodeId, Ports, Process, When};

const BLOCK: usize = 128;
const N: usize = 1_000;

/// A node that does no work. Its outputs keep whatever the buffer held.
struct Noop {
    source: bool,
    tag: u32,
}

impl Node for Noop {
    type State = ();
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        if self.source {
            Ports::new(&[], &[1])
        } else {
            Ports::new(&[1], &[1])
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.tag == older.tag && self.source == older.source
    }

    fn make_state(&self, _env: &Env) {}

    fn process(&self, _state: &mut (), _cx: &mut Process<'_>) {}
}

fn node(i: usize) -> NodeId {
    NodeId(i as u128)
}

/// The middle node carries `variant`, so changing it forces a fresh state.
fn tag(i: usize, variant: u32) -> u32 {
    if i == N / 2 { variant } else { 0 }
}

fn chain(variant: u32) -> Description<Noop> {
    let mut d = Description::with_capacity(N, N);
    for i in 0..N {
        d.add(
            node(i),
            Noop {
                source: i == 0,
                tag: tag(i, variant),
            },
        );
    }
    for i in 1..N {
        d.connect(node(i - 1).port(0), node(i).port(0));
    }
    d.connect_output(node(N - 1).port(0), 0);
    d
}

fn fan_in(variant: u32) -> Description<Noop> {
    let bus = N - 1;
    let mut d = Description::with_capacity(N, N);
    for i in 0..N {
        d.add(
            node(i),
            Noop {
                source: i != bus,
                tag: tag(i, variant),
            },
        );
    }
    for i in 0..bus {
        d.connect(node(i).port(0), node(bus).port(0));
    }
    d.connect_output(node(bus).port(0), 0);
    d
}

fn random_dag(variant: u32) -> Description<Noop> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut rand = move |m: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % m as u64) as usize
    };
    let mut d = Description::with_capacity(N, 3 * N);
    for i in 0..N {
        d.add(
            node(i),
            Noop {
                source: i == 0,
                tag: tag(i, variant),
            },
        );
    }
    for i in 1..N {
        for _ in 0..1 + rand(3) {
            let j = rand(i);
            d.connect(node(j).port(0), node(i).port(0));
        }
    }
    d.connect_output(node(N - 1).port(0), 0);
    for i in (0..N - 1).step_by(100) {
        d.connect_output(node(i).port(0), 1);
    }
    d
}

fn percentile(sorted: &[Duration], per_mille: usize) -> Duration {
    sorted[(sorted.len() * per_mille / 1_000).min(sorted.len() - 1)]
}

fn measure(name: &str, make: fn(u32) -> Description<Noop>, blocks: usize) {
    let cfg = Config::new(48_000, BLOCK as u32);
    let (mut control, mut audio) = leyline::new::<Noop>(cfg).expect("a valid config");
    let mut left = vec![0.0_f32; BLOCK];
    let mut right = vec![0.0_f32; BLOCK];
    let mut run = |audio: &mut Audio<Noop>| {
        let inputs: [&[f32]; 0] = [];
        let mut outputs: [&mut [f32]; 2] = [left.as_mut_slice(), right.as_mut_slice()];
        audio.process(Io::new(BLOCK, &inputs, &mut outputs));
    };

    // Compile and publish a changed graph, letting each change settle.
    control.publish(make(0), When::Asap).expect("compiles");
    let mut publish = Vec::new();
    let mut last = 0;
    for v in 1..=41_u32 {
        for _ in 0..4 {
            run(&mut audio);
        }
        control.collect();
        last = v % 2;
        let t = Instant::now();
        control.publish(make(last), When::Asap).expect("compiles");
        publish.push(t.elapsed());
    }

    // Settle, then republish, so settled connections are read directly.
    for _ in 0..8 {
        run(&mut audio);
    }
    control.collect();
    control.publish(make(last), When::Asap).expect("compiles");
    for _ in 0..8 {
        run(&mut audio);
    }
    control.collect();
    let info = control.latest().cloned().expect("published");

    for _ in 0..1_000 {
        run(&mut audio);
    }
    let mut times = Vec::with_capacity(blocks);
    for _ in 0..blocks {
        let t = Instant::now();
        run(&mut audio);
        times.push(t.elapsed());
    }
    control.collect();
    times.sort_unstable();
    publish.sort_unstable();

    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let budget = BLOCK as f64 / 48_000.0 * 1e6;
    let pct = |d: Duration| 100.0 * us(d) / budget;
    let median = percentile(&times, 500);
    let tail = percentile(&times, 999);
    println!(
        "{name:<10} nodes {:>5} levels {:>5} buffers {:>5} | process median {:>8.2} µs ({:>6.3} %), \
         p99.9 {:>8.2} µs ({:>6.3} %) | publish median {:>7.3} ms, max {:>7.3} ms",
        info.nodes,
        info.levels,
        info.buffers,
        us(median),
        pct(median),
        us(tail),
        pct(tail),
        ms(percentile(&publish, 500)),
        ms(publish[publish.len() - 1]),
    );
    control.shutdown().expect("no callback is running");
}

#[test]
#[ignore = "benchmark: cargo test --release --test bench -- --ignored --nocapture"]
fn speed() {
    let blocks = std::env::var("LEYLINE_BENCH_BLOCKS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let budget = BLOCK as f64 / 48_000.0 * 1e6;
    println!(
        "budgets: process <= 2 % of {BLOCK} frames at 48 kHz = {:.1} µs (chain is the reference); \
         publish <= 5 ms; {blocks} blocks per graph",
        0.02 * budget
    );
    measure("chain", chain, blocks);
    measure("fan-in", fan_in, blocks);
    measure("random DAG", random_dag, blocks);
}

// ===== adoption cost of inheriting replacements (version 0.4) =====

/// A node that does no work. A replacement under another tag inherits,
/// with a hook that does nothing.
struct Rep {
    source: bool,
    tag: u32,
}

impl Node for Rep {
    type State = ();
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        if self.source {
            Ports::new(&[], &[1])
        } else {
            Ports::new(&[1], &[1])
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.tag == older.tag && self.source == older.source
    }

    fn adopts_from(&self, older: &Self) -> bool {
        self.source == older.source
    }

    fn make_state(&self, _env: &Env) {}

    fn process(&self, _state: &mut (), _cx: &mut Process<'_>) {}
}

/// A chain of `N` nodes, `k` of which, spread along it, carry `variant`.
fn rep_chain(k: usize, variant: u32) -> Description<Rep> {
    let step = (N - 1) / k.max(1);
    let mut d = Description::with_capacity(N, N);
    for i in 0..N {
        let picked = k > 0 && i > 0 && (i - 1) % step == 0 && (i - 1) / step < k;
        let tag = if picked { variant } else { 0 };
        d.add(
            node(i),
            Rep {
                source: i == 0,
                tag,
            },
        );
    }
    for i in 1..N {
        d.connect(node(i - 1).port(0), node(i).port(0));
    }
    d.connect_output(node(N - 1).port(0), 0);
    d
}

/// The adopting block's excess over the steady block, in µs: the median
/// and the 99th percentile over `rounds` adoptions, and the count of
/// inheriting replacements of the last plan. With `inherit`, each round
/// changes the tag of the `k` picked nodes; otherwise every state is kept.
fn adoption_case(k: usize, inherit: bool, rounds: usize) -> (f64, f64, u32) {
    let cfg = Config::new(48_000, BLOCK as u32);
    let (mut control, mut audio) = leyline::new::<Rep>(cfg).expect("a valid config");
    let mut left = vec![0.0_f32; BLOCK];
    let mut right = vec![0.0_f32; BLOCK];
    let mut run = |audio: &mut Audio<Rep>| {
        let inputs: [&[f32]; 0] = [];
        let mut outputs: [&mut [f32]; 2] = [left.as_mut_slice(), right.as_mut_slice()];
        let t = Instant::now();
        audio.process(Io::new(BLOCK, &inputs, &mut outputs));
        t.elapsed().as_secs_f64() * 1e6
    };
    control
        .publish(rep_chain(k, 0), When::Asap)
        .expect("compiles");
    for _ in 0..1_000 {
        run(&mut audio);
    }
    control.collect();
    let mut excess: Vec<f64> = Vec::with_capacity(rounds);
    let (mut inherited, mut variant) = (0, 0);
    for _ in 0..rounds {
        if inherit {
            variant ^= 1;
        }
        let info = control
            .publish(rep_chain(k, variant), When::Asap)
            .expect("compiles");
        inherited = info.inherited_states;
        let adopting = run(&mut audio);
        let mut steady = [0.0_f64; 5];
        for s in &mut steady {
            *s = run(&mut audio);
        }
        steady.sort_unstable_by(f64::total_cmp);
        excess.push(adopting - steady[2]);
        control.collect();
    }
    excess.sort_unstable_by(f64::total_cmp);
    let at = |per_mille: usize| excess[(excess.len() * per_mille / 1_000).min(excess.len() - 1)];
    let result = (at(500), at(990), inherited);
    control.shutdown().expect("no callback is running");
    result
}

/// Adoption cost on the audio thread for 1,000 nodes with 0, 1 and 64
/// inheriting replacements, against the same plans with kept states.
///
/// **Budget:** with no node inheriting, adoption cost is unchanged within
/// noise; each inheriting replacement adds under 0.5 µs beyond its hook's
/// own work (the hook here does nothing).
#[test]
#[ignore = "benchmark: cargo test --release --test bench -- --ignored --nocapture"]
fn adoption_with_inheriting_replacements() {
    let rounds = std::env::var("LEYLINE_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    println!(
        "budget: each inheriting replacement adds < 0.5 µs to the adopting block; {rounds} rounds"
    );
    for k in [0_usize, 1, 64] {
        let (kept50, kept99, _) = adoption_case(k, false, rounds);
        let (inh50, inh99, n) = adoption_case(k, true, rounds);
        let per = if k > 0 {
            (inh50 - kept50) / k as f64
        } else {
            0.0
        };
        println!(
            "inheriting {k:>3} (plan: {n:>3}) | kept: excess p50 {kept50:>8.2} µs, p99 {kept99:>8.2} µs \
             | inheriting: p50 {inh50:>8.2} µs, p99 {inh99:>8.2} µs | per replacement {per:>6.3} µs"
        );
    }
}

// ===== parameters from the audio thread (version 0.5) =====

/// A node with one parameter that does no work.
struct Par {
    source: bool,
}

impl Node for Par {
    type State = ();
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        if self.source {
            Ports::new(&[], &[1])
        } else {
            Ports::new(&[1], &[1])
        }
    }

    fn param_count(&self) -> u16 {
        1
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.source == older.source
    }

    fn make_state(&self, _env: &Env) {}

    fn process(&self, _state: &mut (), _cx: &mut Process<'_>) {}
}

/// A chain of `N` nodes. With `value`, the plan carries it for every node.
fn par_chain(value: Option<f64>) -> Description<Par> {
    let mut d = Description::with_capacity(N, N);
    for i in 0..N {
        d.add(node(i), Par { source: i == 0 });
        if i > 0 {
            d.connect(node(i - 1).port(0), node(i).port(0));
        }
        if let Some(v) = value {
            d.set_param(node(i), 0, v);
        }
    }
    d.connect_output(node(N - 1).port(0), 0);
    d
}

/// One measured kind of call.
#[derive(Copy, Clone)]
struct ParamCase {
    /// `Config::audio_param_capacity`.
    capacity: u32,
    /// Values queued before the call, each for its own node.
    queued: usize,
    /// Whether they are in-run values, spread over the call.
    in_run: bool,
    /// Whether the call adopts a plan, and whether that plan carries a value
    /// for every node.
    adopt: Option<bool>,
}

/// The median and the 99th percentile of `times`.
fn p50_p99(times: &mut [f64]) -> (f64, f64) {
    times.sort_unstable_by(f64::total_cmp);
    let at = |per_mille: usize| times[(times.len() * per_mille / 1_000).min(times.len() - 1)];
    (at(500), at(990))
}

/// Measures `case` over `rounds` calls: the call's excess over the steady
/// call, the time to queue its values, and the time to publish its plan, in
/// µs, each as median and 99th percentile.
fn param_case(case: ParamCase, rounds: usize) -> [(f64, f64); 3] {
    let mut cfg = Config::new(48_000, BLOCK as u32);
    cfg.audio_param_capacity = case.capacity;
    let (mut control, mut audio) = leyline::new::<Par>(cfg).expect("a valid config");
    let mut left = vec![0.0_f32; BLOCK];
    let mut right = vec![0.0_f32; BLOCK];
    let us = |t: Instant| t.elapsed().as_secs_f64() * 1e6;
    let mut run = |audio: &mut Audio<Par>| {
        let inputs: [&[f32]; 0] = [];
        let mut outputs: [&mut [f32]; 2] = [left.as_mut_slice(), right.as_mut_slice()];
        let t = Instant::now();
        audio.process(Io::new(BLOCK, &inputs, &mut outputs));
        us(t)
    };
    let first = control.publish(par_chain(None), When::Asap);
    let mut plan = first.expect("compiles").id;
    for _ in 0..1_000 {
        run(&mut audio);
    }
    control.collect();
    let mut excess = Vec::with_capacity(rounds);
    let mut queueing = Vec::with_capacity(rounds);
    let mut publishing = Vec::with_capacity(rounds);
    for round in 0..rounds {
        let value = round as f64;
        let t = if let Some(carried) = case.adopt {
            let desc = par_chain(carried.then_some(value));
            let t = Instant::now();
            plan = control.publish(desc, When::Asap).expect("compiles").id;
            us(t)
        } else {
            0.0
        };
        publishing.push(t);
        let t = Instant::now();
        for i in 0..case.queued {
            let id = node(i * N / case.queued);
            let done = if case.in_run {
                audio.queue_param_in_run(plan, id, 0, value, (i % BLOCK) as u32)
            } else {
                audio.queue_param(plan, id, 0, value)
            };
            done.expect("the queue has room");
        }
        queueing.push(us(t));
        let call = run(&mut audio);
        let mut steady = [0.0_f64; 5];
        for s in &mut steady {
            *s = run(&mut audio);
        }
        steady.sort_unstable_by(f64::total_cmp);
        excess.push(call - steady[2]);
        control.collect();
    }
    assert_eq!(control.status().params_discarded, 0, "every value applied");
    control.shutdown().expect("no callback is running");
    [&mut excess, &mut queueing, &mut publishing].map(|times| p50_p99(times))
}

/// The cost of values queued on the audio thread and of carried values, at
/// 1,000 nodes, against the same calls with no queue.
///
/// **Budget:** under 0.1 µs for each applied value, and nothing beyond noise
/// with nothing queued.
#[test]
#[ignore = "benchmark: cargo test --release --test bench -- --ignored --nocapture"]
fn audio_param_queue() {
    let rounds = std::env::var("LEYLINE_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    println!("budget: < 0.1 µs for each applied value; {N} nodes, {rounds} rounds");
    for adopt in [None, Some(false), Some(true)] {
        let call = match adopt {
            None => "steady",
            Some(false) => "adopting",
            Some(true) => "adopting, full table",
        };
        let base = ParamCase {
            capacity: 0,
            queued: 0,
            in_run: false,
            adopt,
        };
        let [(base50, base99), _, (publish50, _)] = param_case(base, rounds);
        println!(
            "{call:<20} | no queue           | excess p50 {base50:>8.2} µs, p99 {base99:>8.2} µs \
             | publish p50 {publish50:>8.1} µs"
        );
        for (queued, in_run) in [
            (0, false),
            (16, false),
            (16, true),
            (256, false),
            (256, true),
        ] {
            let case = ParamCase {
                capacity: 256,
                queued,
                in_run,
                adopt,
            };
            let [(p50, p99), (queue50, _), _] = param_case(case, rounds);
            let each = queued.max(1) as f64;
            println!(
                "{call:<20} | {queued:>3} {} | excess p50 {p50:>8.2} µs, p99 {p99:>8.2} µs \
                 | each: applied {:>6.3} µs, queued {:>6.3} µs",
                if in_run {
                    "in-run values "
                } else {
                    "run-start     "
                },
                (p50 - base50) / each,
                queue50 / each,
            );
        }
    }
}

// ===== the adoption callback (version 0.6) =====

/// How a measured call is made.
#[derive(Copy, Clone)]
enum Way {
    Process,
    /// `process_with` with an empty closure.
    Empty,
    /// `process_with` with a closure that counts adoptions.
    Counting,
}

const WAYS: [(&str, Way); 3] = [
    ("process", Way::Process),
    ("with, empty", Way::Empty),
    ("with, counting", Way::Counting),
];

/// The times of steady and of adopting calls, in µs, for each of [`WAYS`].
///
/// Every round measures each way once, in turn, on the same engine, so drift
/// reaches all of them alike. A steady time is the mean of 16 calls, which is
/// finer than the clock. Every adopted plan keeps every state.
fn callback_times(rounds: usize) -> [[Vec<f64>; 2]; 3] {
    let cfg = Config::new(48_000, BLOCK as u32);
    let (mut control, mut audio) = leyline::new::<Rep>(cfg).expect("a valid config");
    let mut left = vec![0.0_f32; BLOCK];
    let mut right = vec![0.0_f32; BLOCK];
    let mut adopted = 0;
    let mut run = |audio: &mut Audio<Rep>, way: Way, calls: u32| {
        let t = Instant::now();
        for _ in 0..calls {
            let inputs: [&[f32]; 0] = [];
            let mut outputs: [&mut [f32]; 2] = [left.as_mut_slice(), right.as_mut_slice()];
            let io = Io::new(BLOCK, &inputs, &mut outputs);
            match way {
                Way::Process => audio.process(io),
                Way::Empty => audio.process_with(io, &mut |_| {}),
                Way::Counting => audio.process_with(io, &mut |a| adopted += a.offset + 1),
            };
        }
        t.elapsed().as_secs_f64() * 1e6 / f64::from(calls)
    };
    control
        .publish(rep_chain(0, 0), When::Asap)
        .expect("compiles");
    run(&mut audio, Way::Process, 1_000);
    control.collect();
    let mut times: [[Vec<f64>; 2]; 3] = Default::default();
    for round in 0..rounds {
        for turn in 0..WAYS.len() {
            let w = (round + turn) % WAYS.len();
            let way = WAYS[w].1;
            control
                .publish(rep_chain(0, 0), When::Asap)
                .expect("compiles");
            times[w][1].push(run(&mut audio, way, 1));
            run(&mut audio, way, 4);
            times[w][0].push(run(&mut audio, way, 16));
            control.collect();
        }
    }
    assert_eq!(adopted as usize, rounds, "one callback for each adoption");
    control.shutdown().expect("no callback is running");
    times
}

/// The cost of the adoption callback at 1,000 nodes.
///
/// **Budget:** no measurable difference between `process` and `process_with`
/// with an empty closure, and under 0.1 µs for the call of a closure.
#[test]
#[ignore = "benchmark: cargo test --release --test bench -- --ignored --nocapture"]
fn adoption_callback() {
    let rounds = std::env::var("LEYLINE_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    println!(
        "budget: no measurable difference with an empty closure, < 0.1 µs for the call; \
         {N} nodes, {rounds} rounds"
    );
    let times = callback_times(rounds).map(|way| way.map(|mut t| p50_p99(&mut t)));
    for (kind, call) in ["steady", "adopting"].iter().enumerate() {
        let base = times[0][kind].0;
        for ((name, _), way) in WAYS.iter().zip(&times) {
            let (p50, p99) = way[kind];
            println!(
                "{call:<8} | {name:<14} | p50 {p50:>8.3} µs, p99 {p99:>8.3} µs \
                 | over process {:>7.3} µs",
                p50 - base,
            );
        }
    }
}
