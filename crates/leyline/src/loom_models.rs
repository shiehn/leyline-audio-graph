//! Loom models of every protocol that crosses threads.
//!
//! Run them with:
//!
//! ```text
//! RUSTFLAGS="--cfg loom" cargo test --lib --release loom_models
//! ```
//!
//! Under `--cfg loom`, every atomic and every `UnsafeCell` in the crate is
//! loom's, so the models drive the real code. That covers:
//! - the real mailbox, ring, ownership word, credits and message pipeline;
//! - for the engine models, the real `Control` and `Audio`, on a tiny graph,
//!   with or without event connections, groups or delay lines.
//!
//! **Two rules apply to every model**
//! - It runs twice, without and with `loom::thread::yield_now()` right after
//!   the last spawn.
//! - It asserts that loom explored more than a minimum number of executions,
//!   so a model that accidentally serialises its threads fails instead of
//!   passing vacuously.
//!
//! **Yields inside the threads.** Loom adds a backtracking point for a thread
//! only from the operation that thread is about to perform. A thread parked
//! in `yield_now()` has no pending operation, so loom never inserts it into
//! another thread's run. So where a model needs the other side to act
//! *between* two steps, the steps are separated by a yield. A yield stands
//! for the time between two device callbacks, or between two control events.
//!
//! **How mutants are caught.** `scripts/mutants.sh` builds the crate with
//! each `--cfg leyline_mutant="…"` and expects at least one of the models
//! listed for it to fail.
//!
//! The engine models and the message models use a preemption bound of 2, so
//! they finish in minutes. `LOOM_MAX_PREEMPTIONS` overrides it.

use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

use loom::model::Builder;
use loom::thread;

use crate::audio::{Audio, Io, Processed};
use crate::config::{Config, Env, FreshLine, TapCrossing};
use crate::control::{DeliveryStats, GroupStats, Stopped};
use crate::desc::{Description, GroupId};
use crate::error::TakeError;
use crate::event::Incoming;
use crate::ids::{NodeId, ParamIndex, PlanId};
use crate::mailbox::Mailbox;
use crate::node::{EventPorts, GateContext, Node, Ports};
use crate::owner::Owner;
use crate::params::{Body, Chunk, Credits, Lookup, Msg, Pipeline, Timed, Window, message_channel};
use crate::plan::When;
use crate::process::Process;
use crate::ring;
use crate::shared::Stats;
use crate::sync::{Arc, UnsafeCell};
use crate::time::{Change, Time};

// ===== the harness =====

/// Runs `f` under loom twice: once without and once with a
/// `yield_now()` after the last spawn (the `bool` argument).
///
/// Each run must explore more than `min` executions. `bound` is the
/// preemption bound, unless `LOOM_MAX_PREEMPTIONS` sets one.
fn explore<F>(name: &'static str, min: usize, bound: Option<usize>, f: F)
where
    F: Fn(bool) + Sync + Send + 'static,
{
    let f = StdArc::new(f);
    for yield_after in [false, true] {
        let runs = StdArc::new(StdAtomicUsize::new(0));
        let mut builder = Builder::new();
        if builder.preemption_bound.is_none() {
            builder.preemption_bound = bound;
        }
        builder.max_branches = builder.max_branches.max(20_000);
        let (body, counter) = (f.clone(), runs.clone());
        builder.check(move || {
            counter.fetch_add(1, StdOrdering::Relaxed);
            body(yield_after);
        });
        let n = runs.load(StdOrdering::Relaxed);
        assert!(
            n > min,
            "{name} (yield after spawn: {yield_after}) explored only {n} executions; \
             expected more than {min}"
        );
    }
}

// ===== the mailbox =====

/// A stand-in for a plan: an identity and contents that loom tracks.
struct Payload {
    id: u32,
    cell: UnsafeCell<u32>,
}

impl Payload {
    fn new(id: u32) -> Box<Payload> {
        let p = Box::new(Payload {
            id,
            cell: UnsafeCell::new(0),
        });
        p.cell.with_mut(|c| {
            // UnsafeCell access: the payload was just created on this thread
            // and is not shared yet.
            // SAFETY: `c` is valid, and nothing else can reach the cell.
            unsafe { *c = id * 10 };
        });
        p
    }

    /// Reads the contents, as the owner of the payload.
    fn read(&self) -> u32 {
        self.cell.with(|c| {
            // UnsafeCell access: a read by the payload's current owner. The
            // writer handed it over through the mailbox, and loom reports any
            // write not ordered before this read.
            // SAFETY: `c` is valid.
            unsafe { *c }
        })
    }

    /// Writes the contents, as freeing would.
    fn reclaim(&self) {
        self.cell.with_mut(|c| {
            // UnsafeCell access: the payload came back from the mailbox, so
            // this thread is its only owner. Loom reports it if another
            // thread also thinks it owns it.
            // SAFETY: `c` is valid.
            unsafe { *c = 0 };
        });
    }
}

/// Publishing replaces an untaken plan. Every plan has exactly one owner, and
/// a taken plan's contents are visible to the taker.
#[test]
fn mailbox() {
    explore("mailbox", 10, None, |yield_after| {
        let mailbox = Arc::new(Mailbox::<Payload>::new());
        let taker = {
            let mailbox = mailbox.clone();
            thread::spawn(move || {
                let mut got = Vec::new();
                for _ in 0..3 {
                    if let Some(p) = mailbox.take() {
                        assert_eq!(p.read(), p.id * 10, "a taken plan is fully visible");
                        got.push(p.id);
                    }
                }
                got
            })
        };
        if yield_after {
            thread::yield_now();
        }
        let mut displaced = Vec::new();
        for id in 1..=3 {
            if let Some(p) = mailbox.publish(Payload::new(id)) {
                assert_eq!(p.read(), p.id * 10);
                p.reclaim();
                displaced.push(p.id);
            }
        }
        let got = taker.join().expect("the taker panicked");
        assert!(
            got.windows(2).all(|w| w[0] < w[1]),
            "plans arrive in publish order: {got:?}"
        );
        let mut all = got;
        all.extend(displaced);
        all.extend(mailbox.take().map(|p| p.id));
        all.sort_unstable();
        assert_eq!(all, vec![1, 2, 3], "each plan has exactly one owner");
    });
}

// ===== the ring =====

/// The SPSC ring hands each slot over with a release/acquire pair, in both
/// directions. A capacity of 1 forces slot reuse.
#[test]
fn ring_hand_over() {
    explore("ring", 10, None, |yield_after| {
        let (mut tx, mut rx) = ring::channel::<u32>(1);
        let consumer = thread::spawn(move || {
            let mut got = Vec::new();
            for _ in 0..4 {
                match rx.pop() {
                    Some(v) => got.push(v),
                    None => thread::yield_now(),
                }
            }
            (got, rx)
        });
        if yield_after {
            thread::yield_now();
        }
        let mut sent = Vec::new();
        for v in 1..=3 {
            if tx.push(v).is_ok() {
                sent.push(v);
            }
        }
        let (mut got, mut rx) = consumer.join().expect("the consumer panicked");
        while let Some(v) = rx.pop() {
            got.push(v);
        }
        assert_eq!(got, sent, "every accepted item arrives once, in order");
    });
}

// ===== the ownership word =====

/// Data owned by whoever holds the word.
struct Guarded {
    owner: Owner,
    data: UnsafeCell<u32>,
}

// SAFETY: `data` is accessed only by whoever holds `owner`. That is exactly
// the protocol under test, and loom reports any access that breaks it.
unsafe impl Sync for Guarded {}

impl Guarded {
    fn add(&self, n: u32) {
        self.data.with_mut(|p| {
            // UnsafeCell access: the caller holds the ownership word (the
            // property under test).
            // SAFETY: `p` is valid. Exclusivity is what loom checks.
            unsafe { *p += n };
        });
    }

    fn get(&self) -> u32 {
        self.data.with(|p| {
            // UnsafeCell access: after `join`, so every other access happens
            // before this one.
            // SAFETY: `p` is valid.
            unsafe { *p }
        })
    }
}

/// A callback runs only while control does not hold the word.
/// - A successful `try_take` sees everything the callback wrote.
/// - Control's writes happen before the next callback.
#[test]
fn ownership_word() {
    explore("ownership word", 5, None, |yield_after| {
        let g = Arc::new(Guarded {
            owner: Owner::new(),
            data: UnsafeCell::new(0),
        });
        let callback = {
            let g = g.clone();
            thread::spawn(move || {
                let mut ran = 0_u32;
                for _ in 0..2 {
                    if g.owner.run_callback(|| g.add(1)).is_some() {
                        ran += 1;
                    }
                }
                ran
            })
        };
        if yield_after {
            thread::yield_now();
        }
        let mut took = false;
        for _ in 0..2 {
            if g.owner.try_take().is_ok() {
                took = true;
                break;
            }
            thread::yield_now();
        }
        if took {
            g.add(100);
            thread::yield_now();
            g.add(100);
            assert!(g.owner.try_take().is_ok(), "taking twice is harmless");
            g.owner.release_control();
        }
        let ran = callback.join().expect("the callback panicked");
        let control = if took { 200 } else { 0 };
        assert_eq!(g.get(), ran + control);
    });
}

// ===== a tiny engine =====

/// Counts states made and dropped for one node identity.
#[derive(Default)]
struct Probe {
    made: StdAtomicUsize,
    dropped: StdAtomicUsize,
}

impl Probe {
    fn new() -> StdArc<Probe> {
        StdArc::new(Probe::default())
    }

    fn made(&self) -> usize {
        self.made.load(StdOrdering::SeqCst)
    }

    fn dropped(&self) -> usize {
        self.dropped.load(StdOrdering::SeqCst)
    }
}

/// A mono source that outputs parameter 0 (default `level`).
struct Dc {
    level: f64,
    probe: StdArc<Probe>,
}

struct DcState {
    probe: StdArc<Probe>,
}

impl Drop for DcState {
    fn drop(&mut self) {
        self.probe.dropped.fetch_add(1, StdOrdering::SeqCst);
    }
}

impl Node for Dc {
    type State = DcState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        Ports::new(&[], &[1])
    }

    fn param_count(&self) -> u16 {
        1
    }

    fn param_default(&self, _index: ParamIndex) -> f64 {
        self.level
    }

    fn compatible_with(&self, _older: &Self) -> bool {
        true
    }

    fn make_state(&self, _env: &Env) -> DcState {
        self.probe.made.fetch_add(1, StdOrdering::SeqCst);
        DcState {
            probe: self.probe.clone(),
        }
    }

    fn process(&self, _state: &mut DcState, cx: &mut Process<'_>) {
        let last = cx.param_events().last().map(|e| e.change.target());
        let v = last.unwrap_or_else(|| cx.param(0)) as f32;
        cx.outputs().port(0).fill(v);
    }
}

fn dc(level: f64, probe: &StdArc<Probe>) -> Dc {
    Dc {
        level,
        probe: probe.clone(),
    }
}

/// The smallest useful engine. Blocks are 4 frames long, there is one output
/// channel, and there are no delay lines and no event connections.
fn tiny(fade: u32) -> Config {
    let mut c = Config::new(48_000, 4);
    c.fade_frames = fade;
    c.max_nodes = 2;
    c.max_connections = 2;
    c.max_fading_nodes = 2;
    c.max_fading_connections = 2;
    c.max_delay_lines = 0;
    c.max_params_per_node = 1;
    c.max_ports_per_node = 1;
    c.max_channels_per_port = 1;
    c.input_channels = 0;
    c.output_channels = 1;
    c.send_queue_len = 2;
    c.timed_send_capacity = 4;
    c.max_event_connections = 0;
    c.plan_depth = 3;
    c
}

/// One node `id`, connected to output channel 0.
fn single(id: u128, level: f64, probe: &StdArc<Probe>) -> Description<Dc> {
    let mut d = Description::new();
    d.add(NodeId(id), dc(level, probe))
        .connect_output(NodeId(id).port(0), 0);
    d
}

/// Renders one 4-frame call.
fn block(audio: &mut Audio<Dc>) -> (Processed, [f32; 4]) {
    let mut out = [9.0_f32; 4];
    let inputs: [&[f32]; 0] = [];
    let done = {
        let mut outputs: [&mut [f32]; 1] = [&mut out];
        audio.process(Io::new(4, &inputs, &mut outputs))
    };
    (done, out)
}

/// Renders one 4-frame call through a `Stopped` guard.
fn stopped_block(stopped: &mut Stopped<'_, Dc>) -> (Processed, [f32; 4]) {
    let mut out = [9.0_f32; 4];
    let inputs: [&[f32]; 0] = [];
    let done = {
        let mut outputs: [&mut [f32]; 1] = [&mut out];
        stopped.process(Io::new(4, &inputs, &mut outputs))
    };
    (done, out)
}

// ===== freeing =====

/// Retired plans are freed on control only after the runner is done with
/// them, and a slot's state is dropped only when no plan in flight refers to
/// it.
///
/// **Plan 1** holds X, which is unconnected and so inaudible once removed,
/// and B, which is connected to the output. **Plan 2** keeps only B. X's
/// slot is then referred to by plan 1 alone, and is freed when plan 1 comes
/// back.
///
/// The player yields between blocks, and control yields after publishing
/// and between its collects, so loom explores the block that adopts plan 2
/// between control's publish and its collects.
///
/// **Against the mutants**
/// - `retire_push_early`: X's state is touched after the push, unordered
///   with control's drop of X.
/// - `free_before_pop`: X's state is dropped at publish, while a block of
///   plan 1 is still unordered with it.
/// - `drop_state_on_retire`: B's state is dropped while the next block runs
///   B.
#[test]
fn freeing_returned_plans() {
    explore("freeing", 10, Some(2), |yield_after| {
        let x = Probe::new();
        let b = Probe::new();
        let (mut control, mut audio) = crate::new::<Dc>(tiny(0)).expect("valid config");
        let mut d1 = Description::new();
        d1.add(NodeId(1), dc(0.25, &x))
            .add(NodeId(2), dc(0.5, &b))
            .connect_output(NodeId(2).port(0), 0);
        control.publish(d1, When::Asap).expect("plan 1 compiles");
        assert_eq!(block(&mut audio), (Processed::Rendered, [0.5; 4]));
        control.collect();

        let player = thread::spawn(move || {
            let mut outs = Vec::new();
            for i in 0..3 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                outs.push(block(&mut audio).1);
            }
            (audio, outs)
        });
        if yield_after {
            thread::yield_now();
        }
        let mut d2 = Description::new();
        d2.add(NodeId(2), dc(0.5, &b))
            .connect_output(NodeId(2).port(0), 0);
        let p2 = control.publish(d2, When::Asap).expect("plan 2 compiles");
        assert_eq!((p2.kept_states, p2.fading_nodes), (1, 0));
        thread::yield_now();
        control.collect();
        thread::yield_now();
        control.collect();
        let (audio, outs) = player.join().expect("the audio thread panicked");

        assert!(
            outs.iter().all(|o| *o == [0.5; 4]),
            "B sounds throughout, with the same state: {outs:?}"
        );
        control.collect();
        assert!(x.dropped() <= 1);
        assert_eq!(b.dropped(), 0, "B is still in use");
        drop(control);
        assert_eq!(
            (x.made(), x.dropped()),
            (1, 1),
            "X: made once, dropped once"
        );
        assert_eq!(
            (b.made(), b.dropped()),
            (1, 1),
            "B: made once, dropped once"
        );
        drop(audio);
    });
}

/// A plan returns while a ghost it created is still fading.
///
/// Plan 1 has A, connected to the output. Plan 2 removes A, so A fades out
/// over 8 frames (two blocks) as a ghost. Plan 3, published at once, still
/// carries the ghost if control has not seen the fade end. A's state must
/// survive while plan 3 runs the ghost, and is dropped exactly once, on
/// control.
///
/// **Against the mutants**
/// - `ghost_done_early`: the state is touched after the report.
/// - `drop_state_on_retire`: the state is dropped while plan 3 still uses it.
#[test]
fn ghost_outlives_its_plan() {
    explore("ghost", 10, Some(2), |yield_after| {
        let a = Probe::new();
        let (mut control, mut audio) = crate::new::<Dc>(tiny(8)).expect("valid config");
        control
            .publish(single(1, 1.0, &a), When::Asap)
            .expect("plan 1 compiles");
        block(&mut audio);
        block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            for _ in 0..4 {
                block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let p2 = control
            .publish(Description::new(), When::Asap)
            .expect("plan 2 compiles");
        assert_eq!((p2.fading_nodes, p2.fading_connections), (1, 1));
        control
            .publish(Description::new(), When::Asap)
            .expect("plan 3 compiles");
        control.collect();
        let audio = player.join().expect("the audio thread panicked");
        control.collect();
        assert!(a.dropped() <= 1, "never dropped twice");
        drop(control);
        assert_eq!((a.made(), a.dropped()), (1, 1), "made once, dropped once");
        drop(audio);
    });
}

// ===== device stop =====

/// After control takes ownership, a callback that arrives anyway writes
/// silence and touches nothing. Control renders with the same plans and
/// states, and the frame counter stays consistent.
#[test]
fn device_stop() {
    explore("device stop", 5, Some(2), |yield_after| {
        let a = Probe::new();
        let (mut control, mut audio) = crate::new::<Dc>(tiny(0)).expect("valid config");
        control
            .publish(single(1, 0.5, &a), When::Asap)
            .expect("plan 1 compiles");
        block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            let results: Vec<(Processed, [f32; 4])> = (0..2).map(|_| block(&mut audio)).collect();
            (audio, results)
        });
        if yield_after {
            thread::yield_now();
        }
        let mut took = false;
        let mut stopped_renders = 0_u64;
        for _ in 0..2 {
            match control.try_take() {
                Ok(mut stopped) => {
                    let (done, out) = stopped_block(&mut stopped);
                    assert_eq!(done, Processed::Rendered);
                    assert_eq!(out, [0.5; 4], "the same plan and state");
                    stopped_renders += 1;
                    took = true;
                    // Dropping the guard keeps control in charge.
                    drop(stopped);
                    break;
                }
                Err(TakeError::CallbackRunning) => thread::yield_now(),
            }
        }
        let (audio, results) = player.join().expect("the audio thread panicked");

        let rendered = results
            .iter()
            .filter(|(p, _)| *p == Processed::Rendered)
            .count() as u64;
        let silent = results
            .iter()
            .filter(|(p, _)| *p == Processed::SilentControlOwns)
            .count() as u64;
        assert_eq!(rendered + silent, 2);
        for (p, out) in &results {
            let expect = if *p == Processed::Rendered { 0.5 } else { 0.0 };
            assert_eq!(*out, [expect; 4]);
        }
        if !took {
            assert_eq!(silent, 0);
        }
        let status = control.status();
        assert_eq!(status.silent_callbacks, silent);
        assert_eq!(status.frame, 4 * (1 + rendered + stopped_renders));
        drop(control);
        assert_eq!((a.made(), a.dropped()), (1, 1));
        drop(audio);
    });
}

// ===== parameters and the message ring =====

/// One delivered change, as seen by a node.
#[derive(Copy, Clone, Debug, PartialEq)]
struct Delivery {
    block: u32,
    slot: u32,
    /// The frame within the block, not within the run.
    frame: u32,
    value: f64,
}

/// A plan, as the timed-send store sees it: an id and its live instances,
/// all of lead 0, all fed by control.
struct FakePlan {
    id: u64,
    live: &'static [(u32, u32)],
}

impl Lookup for FakePlan {
    fn id(&self) -> u64 {
        self.id
    }
    fn find(&self, slot: u32, inc: u32) -> Option<(u64, bool)> {
        self.live
            .iter()
            .any(|&(s, i)| s == slot && i == inc)
            .then_some((0, false))
    }
    fn find_slot(&self, slot: u32) -> Option<(u64, bool)> {
        self.live
            .iter()
            .any(|&(s, _)| s == slot)
            .then_some((0, false))
    }
    fn fed(&self, slot: u32, inc: u32, _port: u16) -> bool {
        self.find(slot, inc).is_some()
    }
}

/// A step of parameter 0 of `(slot, inc)` to `value`, `offset` frames into
/// the block that collects it, resolved against plan `plan`.
fn msg(slot: u32, inc: u32, plan: u64, offset: u32, value: f64) -> Msg<()> {
    Msg::Send(Timed {
        slot,
        inc,
        plan,
        at: Time::NowPlus(offset),
        body: Body::Param {
            index: 0,
            change: Change::Step(value),
        },
    })
}

/// A step of parameter 0 of `(slot, 1)` to `value` at processing frame
/// `frame`, resolved against plan 1.
fn timed_msg(slot: u32, frame: u64, value: f64) -> Msg<()> {
    Msg::Send(Timed {
        slot,
        inc: 1,
        plan: 1,
        at: Time::Processing(frame),
        body: Body::Param {
            index: 0,
            change: Change::Step(value),
        },
    })
}

/// The plans of one block.
struct Step<'a> {
    first: Option<&'a FakePlan>,
    /// A plan taking over at this frame of the block.
    second: Option<(&'a FakePlan, u32)>,
    /// A plan waiting beyond this block.
    later: Option<&'a FakePlan>,
    start: u64,
    frames: u32,
}

/// Takes the changes every instance of `plan` sees in `start..end`.
fn deliver(
    rx: &mut Pipeline<()>,
    plan: &FakePlan,
    (start, end): (u64, u64),
    step: &Step<'_>,
    block: u32,
    out: &mut Vec<Delivery>,
    d: &mut DeliveryStats,
) {
    let mut buf = Vec::with_capacity(8);
    for &(slot, inc) in plan.live {
        let w = Window {
            slot,
            inc,
            lead: 0,
            start,
            end,
        };
        rx.take_params(&w, 8, &mut buf, d);
        for e in &buf {
            out.push(Delivery {
                block,
                slot,
                frame: (start - step.start) as u32 + e.frame,
                value: e.change.target(),
            });
        }
    }
}

/// One block, exactly as the runner sequences it: collect, route, run
/// (splitting at the adoption point if there is one), end.
///
/// Returns the number of changes dropped.
fn run_block(
    rx: &mut Pipeline<()>,
    credits: &Credits,
    block: u32,
    step: &Step<'_>,
    out: &mut Vec<Delivery>,
) -> u64 {
    // No seek marker is sent in these models.
    let seeks = Credits::new(1);
    let mut d = DeliveryStats::default();
    rx.collect();
    let end = step.start + u64::from(step.frames);
    let next = step.second.map(|(p, _)| p).or(step.later);
    let c = Chunk {
        cur: step.first.map(|p| p as &dyn Lookup),
        next: next.map(|p| p as &dyn Lookup),
        split: step.second.map(|(_, k)| k),
        start: step.start,
    };
    rx.route(&c, &mut d);
    match step.second {
        Some((second, k)) => {
            let at = step.start + u64::from(k);
            if let Some(first) = step.first {
                deliver(rx, first, (step.start, at), step, block, out, &mut d);
            }
            rx.adopt(second, at, step.start, &mut d);
            deliver(rx, second, (at, end), step, block, out, &mut d);
        }
        None => {
            if let Some(first) = step.first {
                deliver(rx, first, (step.start, end), step, block, out, &mut d);
            }
        }
    }
    rx.end_chunk(end, credits, &seeks);
    d.params_dropped_gone
}

static R1: FakePlan = FakePlan {
    id: 1,
    live: &[(1, 1)],
};
static R2: FakePlan = FakePlan {
    id: 2,
    live: &[(1, 1), (2, 1), (3, 2)],
};

/// The message ring with its credits, carrying parameter changes at
/// `Time::NowPlus`, into the timed-send store.
///
/// **The plans**
/// - Plan R1 runs: `{(1,1)}`.
/// - Plan R2 waits, then takes over at frame 2 of block 1:
///   `{(1,1), (2,1), (3,2)}`. Slot 3 was reused, so incarnation 1 is gone.
///
/// **The messages**, each with a credit:
/// - for (1,1): live, delivered at its offset;
/// - for (2,1): kept until R2 takes over, never earlier;
/// - for (3,1): for a replaced instance. It is dropped and counted, and its
///   credit comes back.
///
/// The audio thread yields between blocks and control between sends, so
/// each send can land before, between or after the blocks.
///
/// **Against the mutants**
/// - `ring_publish_before_write`, `ring_consume_relaxed`: a block pops a
///   message whose slot write is not ordered before the pop.
/// - `hold_skip_incarnation`: the stale message for (3,1) is delivered to
///   slot 3 of R2, and the `count(3) == 0` assertion fails.
#[test]
fn parameter_queue_and_hold_list() {
    explore("parameter queue", 10, Some(2), |yield_after| {
        let mut cfg = Config::new(48_000, 8);
        cfg.max_nodes = 2;
        cfg.max_fading_nodes = 0;
        cfg.send_queue_len = 2;
        cfg.timed_send_capacity = 3;
        let room = cfg.timed_send_capacity;
        let stats = Arc::new(Stats::new());
        let credits = Arc::new(Credits::new(room));
        let (mut tx, rx) = message_channel::<()>(&cfg);

        let audio = {
            let credits = credits.clone();
            thread::spawn(move || {
                let mut rx = rx;
                let mut out = Vec::new();
                let mut dropped = 0;
                let steps = [
                    Step {
                        first: Some(&R1),
                        second: None,
                        later: Some(&R2),
                        start: 0,
                        frames: 8,
                    },
                    Step {
                        first: Some(&R1),
                        second: Some((&R2, 2)),
                        later: None,
                        start: 8,
                        frames: 8,
                    },
                    Step {
                        first: Some(&R2),
                        second: None,
                        later: None,
                        start: 16,
                        frames: 8,
                    },
                ];
                for (b, step) in steps.iter().enumerate() {
                    if b > 0 {
                        // The time between two callbacks.
                        thread::yield_now();
                    }
                    dropped += run_block(&mut rx, &credits, b as u32, step, &mut out);
                }
                (rx, out, dropped)
            })
        };
        if yield_after {
            thread::yield_now();
        }
        let sent_live = tx
            .send(msg(1, 1, 1, 1, 1.0), Some(&*credits), &stats)
            .is_ok();
        thread::yield_now();
        let sent_wait = tx
            .send(msg(2, 1, 2, 0, 2.0), Some(&*credits), &stats)
            .is_ok();
        thread::yield_now();
        let sent_stale = tx
            .send(msg(3, 1, 1, 0, 3.0), Some(&*credits), &stats)
            .is_ok();
        let (mut rx, mut out, mut dropped) = audio.join().expect("the audio thread panicked");

        // Drain what arrived after the audio thread's last block.
        let last = Step {
            first: Some(&R2),
            second: None,
            later: None,
            start: 24,
            frames: 8,
        };
        dropped += run_block(&mut rx, &credits, 3, &last, &mut out);

        let count = |slot: u32| out.iter().filter(|d| d.slot == slot).count();
        assert_eq!(count(1), usize::from(sent_live), "{out:?}");
        assert_eq!(count(2), usize::from(sent_wait), "{out:?}");
        assert_eq!(count(3), 0, "a replaced instance never receives a change");
        assert_eq!(
            dropped,
            u64::from(sent_stale),
            "only the stale change is dropped"
        );
        for d in &out {
            match d.slot {
                1 => assert_eq!((d.frame, d.value), (1, 1.0), "at its offset"),
                2 => {
                    assert!(d.block >= 1, "never before its plan takes over");
                    if d.block == 1 {
                        assert_eq!(d.frame, 2, "clamped to the adoption point");
                    }
                    assert_eq!(d.value, 2.0);
                }
                _ => unreachable!("only slots 1 and 2 receive changes"),
            }
        }
        assert_eq!(credits.available(), room, "every credit came back");
        let s = stats.snapshot();
        let refused = 3 - u64::from(sent_live) - u64::from(sent_wait) - u64::from(sent_stale);
        assert_eq!((s.queue_full, s.room_full), (refused, 0));
    });
}

/// The message ring and its credits: a credit is taken by control before a
/// send, and given back by the runner only when the entry leaves the store.
///
/// The store and the ring each hold two messages. Control sends three
/// changes due at processing frame 40, yielding between sends, while the
/// audio thread runs two blocks (frames 0 to 16) and yields between them,
/// so nothing is delivered before the final block (16 to 48).
///
/// **What must hold**
/// - Control never sees more credits than the store's room.
/// - At most two sends are accepted; the third is refused and counted.
/// - The store never overflows, so nothing is dropped.
/// - Every accepted change is delivered exactly once, and every credit
///   comes back.
///
/// **Against the mutants**
/// - `send_credit_early`: a routed entry gives its credit back while it is
///   still in the store. A third send is then accepted and overflows the
///   store, or the final delivery gives the credits back twice, so the
///   credit count ends above the room.
#[test]
fn message_ring_with_credits() {
    explore("message ring with credits", 10, Some(2), |yield_after| {
        let mut cfg = Config::new(48_000, 8);
        cfg.max_nodes = 2;
        cfg.max_fading_nodes = 0;
        cfg.send_queue_len = 2;
        cfg.timed_send_capacity = 2;
        let room = cfg.timed_send_capacity;
        let stats = Arc::new(Stats::new());
        let credits = Arc::new(Credits::new(room));
        let (mut tx, rx) = message_channel::<()>(&cfg);

        let audio = {
            let credits = credits.clone();
            thread::spawn(move || {
                let mut rx = rx;
                let mut out = Vec::new();
                let mut dropped = 0;
                for b in 0..2_u32 {
                    if b > 0 {
                        // The time between two callbacks.
                        thread::yield_now();
                    }
                    let step = Step {
                        first: Some(&R1),
                        second: None,
                        later: None,
                        start: u64::from(b) * 8,
                        frames: 8,
                    };
                    dropped += run_block(&mut rx, &credits, b, &step, &mut out);
                }
                (rx, out, dropped)
            })
        };
        if yield_after {
            thread::yield_now();
        }
        let mut accepted = 0_usize;
        for i in 0..3_u32 {
            if i > 0 {
                thread::yield_now();
            }
            let m = timed_msg(1, 40, f64::from(i));
            if tx.send(m, Some(&*credits), &stats).is_ok() {
                accepted += 1;
            }
            assert!(
                credits.available() <= room,
                "never more credits than the store has room"
            );
        }
        let (mut rx, mut out, mut dropped) = audio.join().expect("the audio thread panicked");
        let last = Step {
            first: Some(&R1),
            second: None,
            later: None,
            start: 16,
            frames: 32,
        };
        dropped += run_block(&mut rx, &credits, 2, &last, &mut out);

        assert!(accepted <= room as usize, "{accepted} sends were accepted");
        assert_eq!(dropped, 0, "the store never overflows");
        assert_eq!(out.len(), accepted, "each accepted change arrives once");
        assert!(
            out.iter().all(|d| (d.block, d.frame) == (2, 24)),
            "at frame 40, in the last block: {out:?}"
        );
        assert_eq!(credits.available(), room, "every credit came back");
        let s = stats.snapshot();
        assert_eq!(s.queue_full + s.room_full, 3 - accepted as u64);
    });
}

/// End to end: control publishes a plan with a fresh node B, then at once
/// sends a change for B.
///
/// The runner pops messages before it takes from the mailbox. Any block
/// that sees the message therefore also sees the plan, so the change is
/// never judged against an older plan and dropped. It applies from the
/// plan's adoption.
#[test]
fn parameter_changes_follow_their_plan() {
    explore("parameters follow their plan", 5, Some(2), |yield_after| {
        let a = Probe::new();
        let b = Probe::new();
        let (mut control, mut audio) = crate::new::<Dc>(tiny(0)).expect("valid config");
        control
            .publish(single(1, 0.5, &a), When::Asap)
            .expect("plan 1 compiles");
        block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            for _ in 0..2 {
                block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        control
            .publish(single(2, 0.25, &b), When::Asap)
            .expect("plan 2 compiles");
        let step = Change::Step(0.75);
        assert_eq!(control.set_param(NodeId(2), 0, step, Time::Now), Ok(()));
        let mut audio = player.join().expect("the audio thread panicked");

        let (done, out) = block(&mut audio);
        assert_eq!(done, Processed::Rendered);
        assert_eq!(out, [0.75; 4], "B holds the new value");
        control.collect();
        assert_eq!(control.status().delivery.params_dropped_gone, 0);
        drop(control);
        assert_eq!((b.made(), b.dropped()), (1, 1));
        assert_eq!((a.made(), a.dropped()), (1, 1));
        drop(audio);
    });
}

// ===== a tiny engine with events =====

/// What a sink heard.
#[derive(Default)]
struct Heard {
    events: StdAtomicUsize,
}

impl Heard {
    fn new() -> StdArc<Heard> {
        StdArc::new(Heard::default())
    }

    fn events(&self) -> usize {
        self.events.load(StdOrdering::SeqCst)
    }
}

/// The nodes of the event models.
enum Ev {
    /// A mono source of this latency, without event ports.
    Src(u32),
    /// One event input forwarded to one event output, without audio.
    Relay,
    /// A mono audio input and output, and one event input it counts.
    Sink(StdArc<Heard>),
}

impl Node for Ev {
    type State = ();
    type Event = u8;

    fn ports(&self) -> Ports<'_> {
        match self {
            Ev::Src(_) => Ports::new(&[], &[1]),
            Ev::Relay => Ports::NONE,
            Ev::Sink(_) => Ports::new(&[1], &[1]),
        }
    }

    fn event_ports(&self) -> EventPorts {
        match self {
            Ev::Src(_) => EventPorts::NONE,
            Ev::Relay => EventPorts::new(1, 1),
            Ev::Sink(_) => EventPorts::new(1, 0),
        }
    }

    fn latency(&self) -> u32 {
        match self {
            Ev::Src(latency) => *latency,
            _ => 0,
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        core::mem::discriminant(self) == core::mem::discriminant(older)
    }

    fn make_state(&self, _env: &Env) {}

    fn process(&self, _state: &mut (), cx: &mut Process<'_, u8>) {
        match self {
            Ev::Src(_) => cx.outputs().port(0).fill(0.0),
            Ev::Relay => {
                let mut p = cx.parts();
                let items = p.events_in.port(0);
                let mut out = p.events_out.port(0);
                for e in items {
                    if let Incoming::Event(v) = e.kind {
                        let _ = out.push(e.frame, v);
                    }
                }
            }
            Ev::Sink(heard) => {
                for e in cx.events_in().port(0) {
                    if let Incoming::Event(_) = e.kind {
                        heard.events.fetch_add(1, StdOrdering::SeqCst);
                    }
                }
                cx.outputs().port(0).fill(0.0);
            }
        }
    }
}

/// [`tiny`] with room for a few nodes and two event connections. Event
/// rings hold two events.
fn tiny_events() -> Config {
    let mut c = tiny(0);
    c.max_nodes = 4;
    c.max_connections = 3;
    c.max_event_connections = 2;
    c.max_event_ports_per_node = 1;
    c.max_events_per_output = 2;
    c.max_events_per_input = 2;
    c.delayed_events_per_connection = 2;
    c.seek_queue_len = 1;
    c
}

/// Source 1 (latency `lat`) feeds the audio of sink 3, which goes to the
/// output, and relay 2 feeds the sink's events through a connection delayed
/// by `lat`. Node 4 is added if given; a relay 4 also feeds the sink.
fn graph(heard: &StdArc<Heard>, lat: u32, extra: Option<Ev>) -> Description<Ev> {
    let (src, relay, sink) = (NodeId(1), NodeId(2), NodeId(3));
    let mut d = Description::new();
    d.add(src, Ev::Src(lat))
        .add(relay, Ev::Relay)
        .add(sink, Ev::Sink(heard.clone()))
        .connect(src.port(0), sink.port(0))
        .connect_output(sink.port(0), 0)
        .connect_events(relay.port(0), sink.port(0));
    if let Some(x) = extra {
        let is_relay = matches!(x, Ev::Relay);
        d.add(NodeId(4), x);
        if is_relay {
            d.connect_events(NodeId(4).port(0), sink.port(0));
        }
    }
    d
}

/// Renders one 4-frame call of an event engine.
fn ev_block(audio: &mut Audio<Ev>) {
    let mut out = [9.0_f32; 4];
    let inputs: [&[f32]; 0] = [];
    let mut outputs: [&mut [f32]; 1] = [&mut out];
    let _ = audio.process(Io::new(4, &inputs, &mut outputs));
}

/// End to end: control publishes a plan with a fresh sink fed by sends, then
/// at once sends it an event at `Time::Now`.
///
/// As with parameter changes, any block that collects the send also sees
/// the plan, so the send is never judged against an older plan. It is
/// delivered once, not late, and never dropped.
#[test]
fn sends_follow_their_plan() {
    explore("sends follow their plan", 5, Some(2), |yield_after| {
        let heard = Heard::new();
        let (mut control, mut audio) = crate::new::<Ev>(tiny_events()).expect("valid config");
        let (src, sink) = (NodeId(1), NodeId(2));
        let mut d1 = Description::new();
        d1.add(src, Ev::Src(0)).connect_output(src.port(0), 0);
        control.publish(d1, When::Asap).expect("plan 1 compiles");
        ev_block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            for _ in 0..2 {
                ev_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let mut d2 = Description::new();
        d2.add(src, Ev::Src(0))
            .add(sink, Ev::Sink(heard.clone()))
            .connect_output(src.port(0), 0)
            .connect_sends(sink.port(0));
        control.publish(d2, When::Asap).expect("plan 2 compiles");
        assert_eq!(control.send(sink, 0, 7, Time::Now), Ok(()));
        let mut audio = player.join().expect("the audio thread panicked");

        ev_block(&mut audio);
        control.collect();
        assert_eq!(heard.events(), 1, "delivered exactly once");
        let d = control.status().delivery;
        assert_eq!((d.events_dropped_gone, d.events_late), (0, 0));
        drop(control);
        drop(audio);
    });
}

/// An event-edge slot is reused only once no plan in flight refers to it.
///
/// Plans 1 and 2 both carry the delayed connection relay 2 -> sink 3, on one
/// slot, with a ring. The runner adopts plan 2 and retires plan 1 before the
/// spawn. Then, while the audio thread runs plan 2 (whose every run reads
/// and writes that slot's ring), control collects plan 1's retirement and
/// publishes plan 3, which adds a fresh delayed connection relay 4 -> sink.
///
/// Unmutated, plan 1's release leaves the slot to plan 2, the fresh
/// connection gets another slot, and both rings exist at the end.
///
/// **Against the mutants**
/// - `event_slot_init_while_referenced`: plan 1's release frees the slot.
///   Control takes its ring and then initialises it for plan 3's fresh
///   connection, while plan 2 still uses it on the audio thread.
#[test]
fn event_slot_reuse() {
    explore("event slot reuse", 5, Some(2), |yield_after| {
        let heard = Heard::new();
        let (mut control, mut audio) = crate::new::<Ev>(tiny_events()).expect("valid config");
        let ring = control
            .config()
            .event_ring_bytes(core::mem::size_of::<u8>());
        control
            .publish(graph(&heard, 4, None), When::Asap)
            .expect("plan 1 compiles");
        ev_block(&mut audio);
        control.collect();
        control
            .publish(graph(&heard, 4, None), When::Asap)
            .expect("plan 2 compiles");
        // Adopts plan 2 and retires plan 1; control has not collected yet.
        ev_block(&mut audio);

        let player = thread::spawn(move || {
            for i in 0..2 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                ev_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        control.collect();
        thread::yield_now();
        let info = control
            .publish(graph(&heard, 4, Some(Ev::Relay)), When::Asap)
            .expect("plan 3 compiles");
        assert_eq!(info.ring_event_connections, 2);
        let audio = player.join().expect("the audio thread panicked");
        control.collect();
        assert_eq!(
            control.status().event_delay_bytes,
            2 * ring,
            "the continuing ring and the fresh one"
        );
        drop(control);
        drop(audio);
    });
}

/// A ring attached to a continuing connection by request, then drained and
/// detached once empty, and freed on control.
///
/// Plan 1 has the connection relay 2 -> sink 3 undelayed. While the audio
/// thread runs two blocks, control publishes plan 2, where source 1 has a
/// latency of 4, so the continuing connection gets an attach request
/// carrying its ring. Plan 2 also adds a fresh node 4, whose state control
/// stores before publishing. Afterwards, single-threaded, the delay goes
/// back to 0: the ring drains, a later plan detaches it, and it comes back
/// to control.
///
/// **Against the mutants**
/// - `event_ring_attach_relaxed`: the plan with the attach request is
///   published with a Relaxed swap. Nothing control wrote for it before
///   publishing (the ring, and node 4's state cell, which loom tracks)
///   is ordered before the audio thread's use.
#[test]
fn ring_attach_and_detach() {
    explore("ring attach and detach", 5, Some(2), |yield_after| {
        let heard = Heard::new();
        let (mut control, mut audio) = crate::new::<Ev>(tiny_events()).expect("valid config");
        let ring = control
            .config()
            .event_ring_bytes(core::mem::size_of::<u8>());
        control
            .publish(graph(&heard, 0, None), When::Asap)
            .expect("plan 1 compiles");
        ev_block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            for i in 0..2 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                ev_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let info = control
            .publish(graph(&heard, 4, Some(Ev::Src(0))), When::Asap)
            .expect("plan 2 compiles");
        assert_eq!(
            (info.ring_event_connections, info.event_delay_bytes),
            (1, ring),
            "the attach request carries its ring"
        );
        let mut audio = player.join().expect("the audio thread panicked");
        // Plan 2 is adopted at the latest here.
        ev_block(&mut audio);
        control.collect();
        assert_eq!(control.status().event_delay_bytes, ring);

        // The delay goes back to 0: the ring drains until the adoption frame
        // plus 4 plus one block of 4.
        let drain = || graph(&heard, 0, Some(Ev::Src(0)));
        let info = control.publish(drain(), When::Asap).expect("compiles");
        assert_eq!(info.ring_event_connections, 1, "it drains");
        ev_block(&mut audio);
        control.collect();
        for _ in 0..3 {
            ev_block(&mut audio);
        }
        control.collect();
        let info = control.publish(drain(), When::Asap).expect("compiles");
        assert_eq!(info.ring_event_connections, 1, "until the detach applies");
        ev_block(&mut audio);
        let got = control.collect();
        assert_eq!(got.event_rings_freed, 1, "the empty ring came back");
        assert_eq!(control.status().event_delay_bytes, 0);
        let info = control.publish(drain(), When::Asap).expect("compiles");
        assert_eq!(info.ring_event_connections, 0);
        assert_eq!(heard.events(), 0, "nothing was sent");
        drop(control);
        drop(audio);
    });
}

// ===== groups, growth and prefill (version 0.3) =====

/// The nodes of the version 0.3 models.
enum Gx {
    /// A gate without ports that runs its group while the decision frame is
    /// below this one.
    Gate(u64),
    /// A mono source of this latency that outputs 1.0.
    Src(u32, Option<StdArc<Probe>>),
    /// A mono pass-through.
    Pass(Option<StdArc<Probe>>),
}

struct GxState {
    probe: Option<StdArc<Probe>>,
}

impl Drop for GxState {
    fn drop(&mut self) {
        if let Some(p) = &self.probe {
            p.dropped.fetch_add(1, StdOrdering::SeqCst);
        }
    }
}

impl Node for Gx {
    type State = GxState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        match self {
            Gx::Gate(_) => Ports::NONE,
            Gx::Src(..) => Ports::new(&[], &[1]),
            Gx::Pass(_) => Ports::new(&[1], &[1]),
        }
    }

    fn latency(&self) -> u32 {
        match self {
            Gx::Src(latency, _) => *latency,
            _ => 0,
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        core::mem::discriminant(self) == core::mem::discriminant(older)
    }

    fn make_state(&self, _env: &Env) -> GxState {
        let probe = match self {
            Gx::Src(_, p) | Gx::Pass(p) => p.clone(),
            Gx::Gate(_) => None,
        };
        if let Some(p) = &probe {
            p.made.fetch_add(1, StdOrdering::SeqCst);
        }
        GxState { probe }
    }

    fn process(&self, _state: &mut GxState, cx: &mut Process<'_>) {
        match self {
            Gx::Gate(_) => {}
            Gx::Src(..) => cx.outputs().port(0).fill(1.0),
            Gx::Pass(_) => {
                let (inputs, mut outputs) = cx.split();
                let src = inputs.port(0).channel(0);
                outputs.port(0).channel(0).copy_from_slice(src);
            }
        }
    }

    fn gate(&self, _state: &GxState, cx: &GateContext<'_>) -> bool {
        match self {
            Gx::Gate(until) => cx.frame() < *until,
            _ => true,
        }
    }
}

/// [`tiny`] with room for four nodes and one group.
fn tiny_gx(fade: u32) -> Config {
    let mut c = tiny(fade);
    c.max_nodes = 4;
    c.max_connections = 4;
    c.max_fading_nodes = 4;
    c.max_fading_connections = 4;
    c.max_groups = 1;
    c.max_group_members = 4;
    c
}

/// [`tiny_gx`] with delay lines and no groups.
fn tiny_lines() -> Config {
    let mut c = tiny_gx(0);
    c.max_delay_lines = 4;
    c.max_groups = 0;
    c.max_group_members = 0;
    c
}

/// Source 1 (latency 0) and source 2 (latency `lat`) into pass 3. Nothing
/// reaches an application output, so removed nodes leave no ghosts. With
/// `lat > 0`, the edge from source 1 is delayed by `lat` on a line.
fn chain(lat: u32) -> Description<Gx> {
    let (s0, s1, m) = (NodeId(1), NodeId(2), NodeId(3));
    let mut d = Description::new();
    d.add(s0, Gx::Src(0, None))
        .add(s1, Gx::Src(lat, None))
        .add(m, Gx::Pass(None))
        .connect(s0.port(0), m.port(0))
        .connect(s1.port(0), m.port(0));
    d
}

/// Renders one 4-frame call of a version 0.3 engine.
fn gx_block(audio: &mut Audio<Gx>) -> Processed {
    let mut out = [9.0_f32; 4];
    let inputs: [&[f32]; 0] = [];
    let mut outputs: [&mut [f32]; 1] = [&mut out];
    audio.process(Io::new(4, &inputs, &mut outputs))
}

/// A group slot is initialised under R2, published, adopted, retired and
/// released, then initialised again for another group, with its counters
/// zeroed.
///
/// Single-threaded first: plan 1 suspends group 1 on slot A, and plan 2
/// suspends group 2 on slot B (plan 1 still holds A). Both slots count
/// suspended runs. Plan 3 has no group, and both slots come back. Then,
/// while the audio thread runs plan 3, control publishes plan 4 with a
/// group 3 that never suspends: it reuses slot A or B.
///
/// **Against the mutants**
/// - `group_counters_not_zeroed`: group 3 reports the suspended runs of
///   the group that used its slot before.
#[test]
fn group_slot_reuse() {
    explore("group slot reuse", 5, Some(2), |yield_after| {
        let (gate, member) = (NodeId(1), NodeId(2));
        let (mut control, mut audio) = crate::new::<Gx>(tiny_gx(0)).expect("valid config");
        let grouped = |until: u64, id: u128| {
            let mut d = Description::new();
            d.add(gate, Gx::Gate(until))
                .add(member, Gx::Src(0, None))
                .connect_output(member.port(0), 0)
                .group(GroupId(id), gate, [member]);
            d
        };
        control
            .publish(grouped(0, 1), When::Asap)
            .expect("plan 1 compiles");
        for _ in 0..3 {
            gx_block(&mut audio);
        }
        control
            .publish(grouped(0, 2), When::Asap)
            .expect("plan 2 compiles");
        for _ in 0..3 {
            gx_block(&mut audio);
        }
        control.collect();
        let mut d3 = Description::new();
        d3.add(gate, Gx::Gate(0))
            .add(member, Gx::Src(0, None))
            .connect_output(member.port(0), 0);
        control.publish(d3, When::Asap).expect("plan 3 compiles");
        for _ in 0..2 {
            gx_block(&mut audio);
        }
        control.collect();
        let dirty = control.status().suspended_runs;
        assert!(dirty >= 2, "both slots counted suspended runs: {dirty}");

        let player = thread::spawn(move || {
            for i in 0..2 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                gx_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        control
            .publish(grouped(u64::MAX, 3), When::Asap)
            .expect("plan 4 compiles");
        thread::yield_now();
        control.collect();
        let audio = player.join().expect("the audio thread panicked");
        control.collect();
        assert_eq!(
            control.group_stats(GroupId(3)),
            Some(GroupStats::default()),
            "a reused slot starts at zero"
        );
        assert_eq!(
            control.status().suspended_runs,
            dirty,
            "the new group never suspends"
        );
        drop(control);
        drop(audio);
    });
}

/// R1 → R3 for ghosts released at once by a group: an asleep ghost, and a
/// ghost absorbed into a segment that suspends.
///
/// Plan 1 has group 1 = {A, B, C} with A -> B -> C -> output, gated to run
/// before frame 16 and suspend from it. While the audio thread renders
/// frames 4 to 24, control publishes plan 2, which removes B (A -> C
/// directly), and collects. B becomes a ghost:
/// - adopted before the suspension, it is absorbed into the group's
///   segment and released when the group suspends (fade 16 frames, so it is
///   still fading then);
/// - adopted after it, it was asleep, and is released when the woken group
///   first runs it.
///
/// Either way control drops B's state on `GhostDone`, concurrently with the
/// next blocks.
///
/// **Against the mutants**
/// - `asleep_ghost_done_early`: the runner touches B's state after the
///   report that hands it to control.
#[test]
fn asleep_ghost_release() {
    explore("asleep ghost release", 5, Some(2), |yield_after| {
        let b = Probe::new();
        let (gate, a, bn, c) = (NodeId(1), NodeId(2), NodeId(3), NodeId(4));
        let (mut control, mut audio) = crate::new::<Gx>(tiny_gx(16)).expect("valid config");
        let mut d1 = Description::new();
        d1.add(gate, Gx::Gate(16))
            .add(a, Gx::Src(0, None))
            .add(bn, Gx::Pass(Some(b.clone())))
            .add(c, Gx::Pass(None))
            .connect(a.port(0), bn.port(0))
            .connect(bn.port(0), c.port(0))
            .connect_output(c.port(0), 0)
            .group(GroupId(1), gate, [a, bn, c]);
        control.publish(d1, When::Asap).expect("plan 1 compiles");
        gx_block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            for i in 0..5 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                gx_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let mut d2 = Description::new();
        d2.add(gate, Gx::Gate(16))
            .add(a, Gx::Src(0, None))
            .add(c, Gx::Pass(None))
            .connect(a.port(0), c.port(0))
            .connect_output(c.port(0), 0)
            .group(GroupId(1), gate, [a, c]);
        control.publish(d2, When::Asap).expect("plan 2 compiles");
        thread::yield_now();
        control.collect();
        thread::yield_now();
        control.collect();
        let mut audio = player.join().expect("the audio thread panicked");
        for _ in 0..8 {
            gx_block(&mut audio);
            control.collect();
        }
        assert!(b.dropped() <= 1, "never dropped twice");
        drop(control);
        assert_eq!((b.made(), b.dropped()), (1, 1), "made once, dropped once");
        drop(audio);
    });
}

/// §6.2: growth started from a scheduled plan that is then displaced.
///
/// Under `TapCrossing::AtAdoption`, plan 1 delays source 1 by 2 on line L.
/// Plan 2, scheduled far ahead, grows L to delay by 8; the runner starts
/// the growth when it takes plan 2. Plan 3 (empty, `Asap`) displaces plan 2,
/// so plans 1 and 2 both come back, and no held plan refers to L; control
/// collects them and frees L under R2 with `take_line`, a write of L's
/// cell, which loom tracks.
///
/// **The race.** Plan 2 is published before the spawn but not taken. The
/// audio thread renders three blocks and yields between them. Control
/// publishes plan 3, yields, collects, yields and collects again. A thread
/// parked in a yield is never inserted into the other's run, so control's
/// yields are what let a block fall between its publish and its collects.
/// Loom explores, among others, this order:
/// 1. block 1 takes plan 2, starts L's growth, steps it and runs plan 1;
/// 2. control publishes plan 3;
/// 3. block 2 takes plan 3, which retires plan 2, then adopts plan 3 at its
///    first frame, which retires plan 1;
/// 4. control's collect pops both retirements and frees L;
/// 5. block 3 runs plan 3, which refers to no line.
///
/// It also explores plan 3 displacing plan 2 in the mailbox, and each
/// collect landing before, between or after the returns. After the join,
/// one more block and a collect make the end state certain: plan 3 is
/// current, and every line is freed.
///
/// **Against the mutants**
/// - `growth_steps_retired_plan`: block 2 records L as a line of the plan
///   it retired. Block 3's `step_held` then steps L after control's
///   `take_line` freed it, with nothing ordering the two.
#[test]
fn growth_from_scheduled_retired() {
    explore("growth from scheduled retired", 5, Some(2), |yield_after| {
        let mut cfg = tiny_lines();
        cfg.tap_crossing = TapCrossing::AtAdoption;
        let (mut control, mut audio) = crate::new::<Gx>(cfg).expect("valid config");
        control
            .publish(chain(2), When::Asap)
            .expect("plan 1 compiles");
        gx_block(&mut audio);
        control.collect();
        assert!(control.status().delay_bytes > 0, "plan 1 has its line");
        // Published, not taken: the player's first block may take it.
        control
            .publish(chain(8), When::AtFrame(1 << 40))
            .expect("plan 2 compiles");

        let player = thread::spawn(move || {
            for i in 0..3 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                // Block 1 takes plan 2 and starts its growth, or takes plan
                // 3 if it displaced plan 2. The block that takes plan 3
                // retires plan 2, adopts plan 3 and retires plan 1. A later
                // block runs plan 3 alone.
                gx_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let p3 = control
            .publish(Description::new(), When::Asap)
            .expect("plan 3 compiles");
        // A block may take plan 3 before control collects.
        thread::yield_now();
        control.collect();
        // A block may run after a collect that freed L.
        thread::yield_now();
        control.collect();
        let mut audio = player.join().expect("the audio thread panicked");
        // Plan 3 is adopted by now at the latest.
        gx_block(&mut audio);
        control.collect();
        assert_eq!(control.status().current, Some(p3.id));
        assert_eq!(control.status().delay_bytes, 0, "every line was freed");
        drop(control);
        drop(audio);
    });
}

/// Prefill writes to a scheduled plan's fresh line, the plan is displaced,
/// and control frees the line under R2.
///
/// Under `FreshLine::Prefill`, plan 2, scheduled far ahead, delays source 1
/// by 8 on a fresh line L, prefilled from source 1 in the running plan 1.
/// L is referred to by plan 2 alone, so control frees it with `take_line`,
/// a write of L's cell, which loom tracks, as soon as it pops plan 2's
/// retirement.
///
/// **The race.** Plan 2 is published before the spawn but not taken. The
/// audio thread renders three blocks and yields between them. Control
/// publishes plan 3 (empty, also far ahead, so never adopted), yields,
/// collects, yields and collects again. Control's yields let a block fall
/// between its publish and its collects. Loom explores, among others, this
/// order:
/// 1. block 1 takes plan 2, maps its prefill onto plan 1, and writes L
///    after source 1 runs;
/// 2. control publishes plan 3;
/// 3. block 2 takes plan 3, which drops the prefill map and then retires
///    plan 2, and runs plan 1 without touching L;
/// 4. control's collect pops plan 2 and frees L.
///
/// It also explores plan 3 displacing plan 2 in the mailbox (L is freed at
/// publish, never written), and each collect landing before or after the
/// return. After the join, one more block and a collect make the end state
/// certain: the fresh line is freed.
///
/// **Against the mutants**
/// - `prefill_writes_retired_plan`: block 2 keeps the prefill map and writes
///   L after it pushed plan 2's retirement. Control's `take_line` after the
///   pop is unordered with that write, whichever comes first.
#[test]
fn prefill_scheduled_retired() {
    explore("prefill scheduled retired", 5, Some(2), |yield_after| {
        let mut cfg = tiny_lines();
        cfg.fresh_line = FreshLine::Prefill;
        let (mut control, mut audio) = crate::new::<Gx>(cfg).expect("valid config");
        control
            .publish(chain(0), When::Asap)
            .expect("plan 1 compiles");
        gx_block(&mut audio);
        control.collect();
        // Published, not taken: the player's first block may take it.
        let p2 = control
            .publish(chain(8), When::AtFrame(1 << 40))
            .expect("plan 2 compiles");
        assert_eq!(p2.prefilled_lines, 1, "the fresh line is prefilled");

        let player = thread::spawn(move || {
            for i in 0..3 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                // Block 1 takes plan 2 and writes its line from source 1,
                // or takes plan 3 if it displaced plan 2. The block that
                // takes plan 3 retires plan 2.
                gx_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        control
            .publish(Description::new(), When::AtFrame(1 << 40))
            .expect("plan 3 compiles");
        // A block may take plan 3 before control collects.
        thread::yield_now();
        control.collect();
        // A block may run after a collect that freed L.
        thread::yield_now();
        control.collect();
        let mut audio = player.join().expect("the audio thread panicked");
        // Plan 3 is taken by now at the latest, and plan 2 retired.
        gx_block(&mut audio);
        control.collect();
        assert_eq!(control.status().delay_bytes, 0, "the fresh line was freed");
        drop(control);
        drop(audio);
    });
}

// ===== inheritance (version 0.4) =====

/// A mono source. Two values are compatible only under the same
/// generation; a value of another generation inherits the run count.
struct Ih {
    generation: u32,
    probe: StdArc<Probe>,
}

struct IhState {
    runs: u64,
    probe: StdArc<Probe>,
}

impl Drop for IhState {
    fn drop(&mut self) {
        self.probe.dropped.fetch_add(1, StdOrdering::SeqCst);
    }
}

impl Node for Ih {
    type State = IhState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        Ports::new(&[], &[1])
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.generation == older.generation
    }

    fn adopts_from(&self, _older: &Self) -> bool {
        true
    }

    fn adopt_from(&self, state: &mut IhState, _older: &Self, older_state: &mut IhState) {
        state.runs = older_state.runs;
    }

    fn make_state(&self, _env: &Env) -> IhState {
        self.probe.made.fetch_add(1, StdOrdering::SeqCst);
        IhState {
            runs: 0,
            probe: self.probe.clone(),
        }
    }

    fn process(&self, state: &mut IhState, cx: &mut Process<'_>) {
        state.runs += 1;
        cx.outputs().port(0).fill(0.5);
    }
}

/// Node 1 of generation `generation`, connected to output channel 0.
fn ih_single(generation: u32, probe: &StdArc<Probe>) -> Description<Ih> {
    let mut d = Description::new();
    let node = Ih {
        generation,
        probe: probe.clone(),
    };
    d.add(NodeId(1), node).connect_output(NodeId(1).port(0), 0);
    d
}

/// Renders one 4-frame call of an inheriting engine.
fn ih_block(audio: &mut Audio<Ih>) -> Processed {
    let mut out = [9.0_f32; 4];
    let inputs: [&[f32]; 0] = [];
    let mut outputs: [&mut [f32]; 1] = [&mut out];
    audio.process(Io::new(4, &inputs, &mut outputs))
}

/// R1 → R3 for the older instance of an inheriting replacement.
///
/// Plan 1 has node 1 of generation 0. While the audio thread renders two
/// blocks, control publishes plan 2, where node 1 is of generation 1 and
/// inherits. The block that adopts plan 2 calls `adopt_from` on both
/// states, then releases the older instance with `GhostDone`, and control
/// drops the older state when it pops the report, concurrently with the
/// next block.
///
/// **Against the mutants**
/// - `inherit_done_early`: the runner reads the older state in the hook
///   after the report that hands it to control.
#[test]
fn inherited_state_release() {
    explore("inherited state release", 5, Some(2), |yield_after| {
        let (old, new) = (Probe::new(), Probe::new());
        let (mut control, mut audio) = crate::new::<Ih>(tiny(0)).expect("valid config");
        control
            .publish(ih_single(0, &old), When::Asap)
            .expect("plan 1 compiles");
        ih_block(&mut audio);
        control.collect();

        let player = thread::spawn(move || {
            for i in 0..2 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                ih_block(&mut audio);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let info = control
            .publish(ih_single(1, &new), When::Asap)
            .expect("plan 2 compiles");
        assert_eq!((info.inherited_states, info.fading_nodes), (1, 0));
        // A block may adopt plan 2 before control collects.
        thread::yield_now();
        control.collect();
        // A block may run after a collect that dropped the older state.
        thread::yield_now();
        control.collect();
        let mut audio = player.join().expect("the audio thread panicked");
        // Plan 2 is adopted by now at the latest.
        ih_block(&mut audio);
        control.collect();
        assert!(old.dropped() <= 1, "never dropped twice");
        assert_eq!(new.dropped(), 0, "the new instance runs on");
        drop(control);
        assert_eq!((old.made(), old.dropped()), (1, 1), "the older state");
        assert_eq!((new.made(), new.dropped()), (1, 1), "the new state");
        drop(audio);
    });
}

// ===== values queued on the audio thread (version 0.5) =====

/// The counters of the audio thread's parameter queue, read by control while
/// calls run.
///
/// The audio thread makes two calls before any plan is adopted. Before each
/// it queues two values, which the call discards, and a third, which the
/// full queue refuses. It bumps both counters before it publishes the
/// call's frame. Control takes two snapshots meanwhile.
///
/// **What must hold**
/// - A status that shows a call's frame shows that call's discards and
///   refusals.
/// - Both counters are monotonic, and exact once the thread has joined.
///
/// **Against the mutants**
/// - `audio_param_count_after_frame`: a snapshot falls between the frame and
///   the count, and shows the call without its discards.
#[test]
fn audio_param_counters() {
    explore("audio parameter counters", 5, Some(2), |yield_after| {
        let mut cfg = tiny(0);
        cfg.audio_param_capacity = 2;
        let (control, mut audio) = crate::new::<Dc>(cfg).expect("valid config");
        let player = thread::spawn(move || {
            for i in 0..2 {
                if i > 0 {
                    // The time between two callbacks.
                    thread::yield_now();
                }
                for n in 1..=3_u128 {
                    let queued = audio.queue_param(PlanId::new(1), NodeId(n), 0, 0.5);
                    assert_eq!(queued.is_err(), n == 3, "room for two values");
                }
                assert_eq!(block(&mut audio).0, Processed::SilentNoPlan);
            }
            audio
        });
        if yield_after {
            thread::yield_now();
        }
        let mut last = (0, 0);
        for i in 0..2 {
            if i > 0 {
                thread::yield_now();
            }
            let s = control.status();
            let calls = s.frame / 4;
            let seen = (s.params_discarded, s.params_queue_full);
            assert!(seen.0 >= 2 * calls, "{calls} calls, {seen:?}");
            assert!(seen.1 >= calls, "{calls} calls, {seen:?}");
            assert!(seen.0 >= last.0 && seen.1 >= last.1, "{last:?}, {seen:?}");
            last = seen;
        }
        let audio = player.join().expect("the audio thread panicked");
        let s = control.status();
        let counts = (s.frame, s.params_discarded, s.params_queue_full);
        assert_eq!(counts, (8, 4, 2));
        drop(control);
        drop(audio);
    });
}
