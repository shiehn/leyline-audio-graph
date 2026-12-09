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
