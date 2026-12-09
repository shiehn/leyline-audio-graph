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
//! - the real mailbox, ring, ownership word and parameter pipeline;
//! - for the engine models, the real `Control` and `Audio`, on a tiny graph.
//!
//! **Two rules apply to every model**
//! - It runs twice, without and with `loom::thread::yield_now()` right after
//!   the last spawn.
//! - It asserts that loom explored more than a minimum number of executions,
//!   so a model that accidentally serialises its threads fails instead of
//!   passing vacuously.
//!
//! **Yields inside the threads.** Loom adds a backtracking point for a thread
//! only from the operation that thread is about to perform.
//! - A thread parked in `yield_now()` has no pending operation, so loom never
//!   inserts it into another thread's run. It waits until the other thread
//!   yields, blocks or ends.
//! - A thread that never yields therefore runs to the end in one piece.
//!
//! So where a model needs the other side to act *between* two steps, the
//! steps are separated by a yield. A yield stands for the time between two
//! device callbacks, or between two control events. When both threads are
//! parked in a yield, loom must choose which one goes on, and it explores
//! both choices.
//!
//! **How mutants are caught.** `scripts/mutants.sh` builds the crate with
//! each `--cfg leyline_mutant="…"` and expects at least one of the models
//! listed for it to fail.
//!
//! The engine models and the parameter model use a preemption bound of 2, so
//! they finish in minutes. `LOOM_MAX_PREEMPTIONS` overrides it.

use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

use loom::model::Builder;
use loom::thread;

use crate::audio::{Audio, Io, Processed};
use crate::config::{Config, Env};
use crate::control::Stopped;
use crate::desc::Description;
use crate::error::TakeError;
use crate::ids::{NodeId, ParamIndex};
use crate::mailbox::Mailbox;
use crate::node::{Node, Ports};
use crate::owner::Owner;
use crate::params::{EventTable, HoldCredits, Msg, Pipeline, View, param_channel};
use crate::plan::{Refs, SlotRef, When};
use crate::process::Process;
use crate::ring;
use crate::shared::Stats;
use crate::sync::{Arc, UnsafeCell};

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
        let v = cx.param_events().last().map_or(cx.param(0), |e| e.value) as f32;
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
/// channel, and there are no delay lines.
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
    c.param_queue_len = 2;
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
/// **Plan 1** holds:
/// - X, which is unconnected and so inaudible once removed;
/// - B, which is connected to the output.
///
/// **Plan 2** keeps only B. X's slot is then referred to by plan 1 alone, and
/// is freed when plan 1 comes back.
///
/// **The yields.** The player yields between blocks (time between
/// callbacks). Control yields after publishing and between its collects.
/// Without them, loom never puts the block that adopts plan 2 between
/// control's publish and its collects. Control's first touch of the shared
/// state that block writes is a pop, and a pop is not a pending operation
/// that conflicts with the callback's first step, the ownership exchange. So
/// plan 1 came back only after `join`, which orders everything. With the
/// yields, one explored schedule is:
///
/// 1. control publishes plan 2 and yields;
/// 2. the player renders a block that adopts plan 2 and retires plan 1, then
///    yields;
/// 3. control collects, pops `Retired(plan 1)` and drops X's state.
///
/// **Against the mutants**
/// - `retire_push_early`: in step 2, X's state is touched after the push.
///   Control's pop in step 3 synchronises only with the push, so that touch
///   is unordered with control's drop of X, and loom reports the pair. That
///   holds whichever value control reads from the frame counter: loom also
///   explores the older value, which carries no ordering.
/// - `free_before_pop`: X's state is dropped at publish, while a block of
///   plan 1 is still unordered with it.
/// - `drop_state_on_retire`: B's state is dropped in step 3, and the next
///   block runs B.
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
/// **The setup**
/// - Plan 1 has A, connected to the output.
/// - Plan 2 removes A, so A fades out over 8 frames (two blocks) as a ghost.
/// - Plan 3, published at once, still carries the ghost if control has not
///   seen the fade end.
///
/// **What must hold**
/// - When plan 2 comes back, A's state must survive while plan 3 runs the
///   ghost.
/// - It is dropped exactly once, on control: after `GhostDone`, or when the
///   last plan holding it returns.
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

// ===== parameters =====

/// One delivered event, as seen by a node.
#[derive(Copy, Clone, Debug, PartialEq)]
struct Delivery {
    block: u32,
    slot: u32,
    /// The frame within the block, not within the run.
    frame: u32,
    value: f64,
}

/// Builds the slot references of a plan.
fn refs(slots: &[(u32, u32)]) -> Refs {
    let mut v: Vec<SlotRef> = slots
        .iter()
        .map(|&(slot, inc)| SlotRef { slot, inc })
        .collect();
    v.sort_unstable();
    Refs {
        slots: v.into_boxed_slice(),
        edges: Box::new([]),
        lines: Box::new([]),
    }
}

fn msg(slot: u32, inc: u32, offset: u32, value: f64, credit: bool) -> Msg {
    Msg {
        slot,
        inc,
        index: 0,
        offset,
        value,
        credit,
    }
}

/// Copies the events each node of `plan` sees in a run ending at `end`.
fn take_events(
    events: &mut EventTable,
    plan: &Refs,
    end: u32,
    shift: u32,
    block: u32,
    out: &mut Vec<Delivery>,
) {
    for r in plan.slots.iter() {
        for e in events.get(r.slot, end) {
            out.push(Delivery {
                block,
                slot: r.slot,
                frame: e.frame + shift,
                value: e.value,
            });
        }
    }
}

/// One block, exactly as the runner sequences it.
/// 1. Collect.
/// 2. Route.
/// 3. Run, splitting at the adoption point if there is one.
/// 4. End.
///
/// Returns the number of messages dropped.
fn run_block(
    rx: &mut Pipeline,
    events: &mut EventTable,
    credits: &HoldCredits,
    block: u32,
    view: View<'_>,
    out: &mut Vec<Delivery>,
) -> u32 {
    rx.collect();
    let mut dropped = rx.route(&view, events, credits);
    match view.second {
        Some((second, k)) => {
            if let Some(first) = view.first {
                take_events(events, first, k, 0, block, out);
            }
            dropped += events.advance(k);
            take_events(events, second, view.frames - k, k, block, out);
        }
        None => {
            if let Some(first) = view.first {
                take_events(events, first, view.frames, 0, block, out);
            }
        }
    }
    dropped + events.end()
}

/// The parameter queue with the hold list and the credits.
///
/// **The plans**
/// - Plan R1 runs: `{(1,1)}`.
/// - Plan R2 waits, then takes over at frame 2 of block 1:
///   `{(1,1), (2,1), (3,2)}`. Slot 3 was reused, so incarnation 1 is gone.
///
/// **The messages**
/// - For (1,1): live, delivered at its offset.
/// - For (2,1): with a credit, held until R2 takes over, never earlier.
/// - For (3,1): with a credit, for a replaced instance. It is dropped and
///   counted, and its credit comes back.
///
/// Every credit comes back. The hold list never overflows.
///
/// **The yields**
/// - The audio thread yields between blocks: the time between callbacks.
/// - Control yields between sends: the time between two knob moves.
///
/// Without them, a thread parked in the yield after the spawn had no
/// pending operation for loom to backtrack on, so the audio thread ran all
/// three blocks in one piece, and control then ran alone. With them, every
/// point where both threads are parked is a choice loom explores, so each
/// send can land before, between or after the blocks.
///
/// **Against the mutants**
/// - `ring_publish_before_write`: a block pops a message whose slot write
///   is not ordered before the pop's Acquire.
/// - `ring_consume_relaxed`: a block pops a message with no
///   synchronisation at all.
/// - `hold_skip_incarnation`: once a block has made room, the stale message
///   for (3,1) is sent. It is then delivered to slot 3 of R2, and the
///   `count(3) == 0` assertion fails.
#[test]
fn parameter_queue_and_hold_list() {
    explore("parameter queue", 10, Some(2), |yield_after| {
        let mut cfg = Config::new(48_000, 8);
        cfg.max_nodes = 2;
        cfg.max_fading_nodes = 0;
        cfg.param_queue_len = 2;
        let slots = cfg.slot_capacity();
        let cap = cfg.event_capacity();
        let hold = cfg.hold_capacity() as u32;
        let stats = Arc::new(Stats::new());
        let credits = Arc::new(HoldCredits::new(hold));
        let (mut tx, rx) = param_channel(&cfg);

        let audio = {
            let credits = credits.clone();
            thread::spawn(move || {
                let mut rx = rx;
                let r1 = refs(&[(1, 1)]);
                let r2 = refs(&[(1, 1), (2, 1), (3, 2)]);
                let mut events = EventTable::new(slots, cap);
                let mut out = Vec::new();
                let mut dropped = 0;
                let views = [
                    View {
                        first: Some(&r1),
                        second: None,
                        later: Some(&r2),
                        frames: 8,
                    },
                    View {
                        first: Some(&r1),
                        second: Some((&r2, 2)),
                        later: None,
                        frames: 8,
                    },
                    View {
                        first: Some(&r2),
                        second: None,
                        later: None,
                        frames: 8,
                    },
                ];
                for (b, view) in views.into_iter().enumerate() {
                    if b > 0 {
                        // The time between two callbacks.
                        thread::yield_now();
                    }
                    dropped += run_block(&mut rx, &mut events, &credits, b as u32, view, &mut out);
                }
                (rx, events, out, dropped)
            })
        };
        if yield_after {
            thread::yield_now();
        }
        let sent_live = tx.send(msg(1, 1, 1, 1.0, false), &credits, &stats).is_ok();
        thread::yield_now();
        let sent_wait = tx.send(msg(2, 1, 0, 2.0, true), &credits, &stats).is_ok();
        thread::yield_now();
        let sent_stale = tx.send(msg(3, 1, 0, 3.0, true), &credits, &stats).is_ok();
        let (mut rx, mut events, mut out, mut dropped) =
            audio.join().expect("the audio thread panicked");

        // Drain what arrived after the audio thread's last block.
        let r2 = refs(&[(1, 1), (2, 1), (3, 2)]);
        let last = View {
            first: Some(&r2),
            second: None,
            later: None,
            frames: 8,
        };
        dropped += run_block(&mut rx, &mut events, &credits, 3, last, &mut out);

        let count = |slot: u32| out.iter().filter(|d| d.slot == slot).count();
        assert_eq!(count(1), usize::from(sent_live), "{out:?}");
        assert_eq!(count(2), usize::from(sent_wait), "{out:?}");
        assert_eq!(count(3), 0, "a replaced instance never receives a change");
        assert_eq!(
            dropped,
            u32::from(sent_stale),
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
        assert_eq!(credits.available(), hold, "every credit came back");
        let s = stats.snapshot();
        let refused = 3 - u64::from(sent_live) - u64::from(sent_wait) - u64::from(sent_stale);
        assert_eq!((s.queue_full, s.hold_full), (refused, 0));
    });
}

/// End to end: control publishes a plan with a fresh node B, then at once
/// sends a change for B.
///
/// **What must hold**
/// - The runner pops messages before it takes from the mailbox. Any block
///   that sees the message therefore also sees the plan, so the change is
///   never judged against an older plan and dropped.
/// - It applies from the plan's adoption.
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
        assert_eq!(control.set_param(NodeId(2), 0, 0.75, 0), Ok(()));
        let mut audio = player.join().expect("the audio thread panicked");

        let (done, out) = block(&mut audio);
        assert_eq!(done, Processed::Rendered);
        assert_eq!(out, [0.75; 4], "B holds the new value");
        control.collect();
        assert_eq!(control.status().params_dropped, 0);
        drop(control);
        assert_eq!((b.made(), b.dropped()), (1, 1));
        assert_eq!((a.made(), a.dropped()), (1, 1));
        drop(audio);
    });
}
