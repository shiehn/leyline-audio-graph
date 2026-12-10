//! Parameter values queued on the audio thread, and values a plan carries.
//! Each expectation states what the rules give, or comes from a reference
//! that applies the same commands to its own table.

mod common;

use std::collections::VecDeque;
use std::sync::Arc;

use common::{
    EvNode, Log, Rec, Renderer, TestNode, assert_bits, config, ev_config, id, param, quiet, render,
    steps,
};
use leyline::{
    Audio, Change, CompileError, Config, Control, Description, GroupId, Io, Node, Offline,
    ParamIndex, ParamVisibility, PlanId, Processed, QueueFull, Time, When,
};

const N: u128 = 1;
const GATE: u128 = 10;
const MODES: [ParamVisibility; 2] = [ParamVisibility::AfterRun, ParamVisibility::FromRunStart];

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

fn ev_engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

/// [`config`] with blocks of `block` frames, under `mode`.
fn visible(block: u32, mode: ParamVisibility) -> Config {
    let mut c = config(block);
    c.param_visibility = mode;
    c
}

/// Publishes `d` and returns its plan.
fn publish<T: Node>(control: &mut Control<T>, d: Description<T>, when: When) -> PlanId {
    control.publish(d, when).expect("compiles").id
}

/// `node` as node `N`, straight to output 0, without fades.
fn alone(node: TestNode) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(N), node)
        .connect_output_with(id(N).port(0), 0, quiet());
    d
}

/// Node `N` with `params` logged parameters, to output 0.
fn logged(log: &Arc<Log>, params: u16) -> Description<EvNode> {
    let mut d = Description::new();
    d.add(id(N), EvNode::sink(log).with_params(params))
        .connect_output(id(N).port(0), 0);
    d
}

/// Constant `N` at 1.0 in a group whose gate is closed by default: the
/// group runs in its first block, then sleeps.
fn gated() -> Description<TestNode> {
    let mut d = alone(TestNode::dc(1.0, 1));
    d.add(id(GATE), TestNode::gate(0.0))
        .group(GroupId(5), id(GATE), [id(N)]);
    d
}

/// Queues `value` for parameter `index` of node `n`: at an offset into the
/// next call, or from its start.
fn queue<T: Node>(
    audio: &mut Audio<T>,
    plan: PlanId,
    (n, index): (u128, ParamIndex),
    (at, value): (Option<u32>, f64),
) -> Result<(), QueueFull> {
    match at {
        Some(o) => audio.queue_param_in_run(plan, id(n), index, value, o),
        None => audio.queue_param(plan, id(n), index, value),
    }
}

/// Renders one call of `n` frames and returns output 0.
fn call(r: &mut impl Renderer, n: usize) -> Vec<f32> {
    render(r, n, &[], 2).1.swap_remove(0)
}

/// The values discarded and the values refused so far.
fn counts<T: Node>(control: &Control<T>) -> (u64, u64) {
    let s = control.status();
    (s.params_discarded, s.params_queue_full)
}

/// The first frame of each recorded run, with `param(0)` in it.
fn seen(runs: &Rec) -> Vec<(u64, f64)> {
    let read = |w: &[u64; 4]| (w[0], f64::from_bits(w[3]));
    runs.take().iter().map(read).collect()
}

// ===== landing in the call =====

#[test]
fn a_run_start_value_lands_in_its_call() {
    for mode in MODES {
        let runs = Rec::new(16);
        let (mut control, mut audio) = engine(visible(32, mode));
        let node = TestNode::dc(0.25, 1).with_runs(&runs);
        let plan = publish(&mut control, alone(node), When::Asap);
        assert_bits(&call(&mut audio, 32), &[0.25; 32], "before");
        assert_eq!(audio.queue_param(plan, id(N), 0, 0.75), Ok(()));
        assert_bits(&call(&mut audio, 32), &[0.75; 32], &format!("{mode:?}"));
        assert_eq!(seen(&runs), [(0, 0.25), (32, 0.75)], "{mode:?}");
        assert_eq!(counts(&control), (0, 0));
    }
}

#[test]
fn an_in_run_value_lands_at_every_offset() {
    for mode in MODES {
        let runs = Rec::new(16);
        let (mut control, mut audio) = engine(visible(32, mode));
        let node = TestNode::dc(0.5, 1).with_runs(&runs);
        let plan = publish(&mut control, alone(node), When::Asap);
        let mut old = 0.5;
        for o in 0..32_u32 {
            let new = f64::from(o + 1);
            queue(&mut audio, plan, (N, 0), (Some(o), new)).expect("room");
            let mut want = [old as f32; 32];
            want[o as usize..].fill(new as f32);
            let what = format!("{mode:?}, offset {o}");
            assert_bits(&call(&mut audio, 32), &want, &what);
            // `param()` shows it in this run only from the run's first frame.
            let shown = if o == 0 { new } else { old };
            assert_eq!(seen(&runs), [(32 * u64::from(o), shown)], "{what}");
            old = new;
        }
        assert_eq!(counts(&control), (0, 0));
    }
}

#[test]
fn a_call_longer_than_a_block_takes_values_in_every_run() {
    for mode in MODES {
        let runs = Rec::new(16);
        let (mut control, mut audio) = engine(visible(32, mode));
        let node = TestNode::dc(0.5, 1).with_runs(&runs);
        let plan = publish(&mut control, alone(node), When::Asap);
        queue(&mut audio, plan, (N, 0), (Some(64), 1.0)).expect("room");
        queue(&mut audio, plan, (N, 0), (Some(70), 2.0)).expect("room");
        let want = steps(100, &[(0, 0.5), (64, 1.0), (70, 2.0)]);
        assert_bits(&call(&mut audio, 100), &want, &format!("{mode:?}"));
        // 64 starts a run, so that run shows its value; 70 does not.
        let shown = [(0, 0.5), (32, 0.5), (64, 1.0), (96, 2.0)];
        assert_eq!(seen(&runs), shown, "{mode:?}");
    }
}

#[test]
fn a_queued_gate_value_decides_in_its_call() {
    for mode in MODES {
        let (mut control, mut audio) = engine(visible(32, mode));
        let plan = publish(&mut control, gated(), When::Asap);
        let mut out = Vec::new();
        for _ in 0..4 {
            out.extend(call(&mut audio, 32));
        }
        // Control closes the gate at 128 too: the queued value follows it.
        control
            .set_param(id(GATE), 0, Change::Step(0.0), Time::Processing(128))
            .expect("sent");
        queue(&mut audio, plan, (GATE, 0), (None, 1.0)).expect("room");
        for _ in 0..3 {
            out.extend(call(&mut audio, 32));
        }
        let want = steps(224, &[(0, 1.0), (32, 0.0), (128, 1.0)]);
        assert_bits(&out, &want, &format!("{mode:?}"));
    }
}

// ===== a host that drains its own ring =====

/// One command of the host's ring: a value for entry `node` of the table of
/// `plan`, at an offset into the call that drains it, or from its start.
#[derive(Copy, Clone)]
struct Command {
    plan: PlanId,
    node: usize,
    at: Option<u32>,
    value: f64,
}

impl Command {
    fn offset(&self) -> usize {
        self.at.unwrap_or(0) as usize
    }
}

/// Both halves of one engine, live or offline.
trait Session: Renderer {
    fn control_half(&mut self) -> &mut Control<TestNode>;
    fn queue_command(&mut self, c: Command) -> Result<(), QueueFull>;
}

struct Live {
    control: Control<TestNode>,
    audio: Audio<TestNode>,
}

impl Renderer for Live {
    fn call(&mut self, io: Io<'_, '_>) -> Processed {
        self.audio.process(io)
    }
}

impl Session for Live {
    fn control_half(&mut self) -> &mut Control<TestNode> {
        &mut self.control
    }

    fn queue_command(&mut self, c: Command) -> Result<(), QueueFull> {
        let key = (c.node as u128 + 1, 0);
        queue(&mut self.audio, c.plan, key, (c.at, c.value))
    }
}

impl Session for Offline<TestNode> {
    fn control_half(&mut self) -> &mut Control<TestNode> {
        &mut self.control
    }

    fn queue_command(&mut self, c: Command) -> Result<(), QueueFull> {
        let n = id(c.node as u128 + 1);
        match c.at {
            Some(o) => self.queue_param_in_run(c.plan, n, 0, c.value, o),
            None => self.queue_param(c.plan, n, 0, c.value),
        }
    }
}

/// A xorshift generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn value(&mut self) -> f64 {
        self.below(1_000) as f64 / 128.0 + 0.25
    }

    fn table(&mut self) -> [f64; 3] {
        core::array::from_fn(|_| self.value())
    }
}

/// Constant 1 through gain 2 to output 0, and constant 3 to output 1. The
/// plan carries its whole parameter table.
fn host_plan(table: &[f64; 3]) -> Description<TestNode> {
    let (a, gain, b) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(a, TestNode::dc(0.0, 1))
        .add(gain, TestNode::gain(1))
        .add(b, TestNode::dc(0.0, 1))
        .connect_with(a.port(0), gain.port(0), quiet())
        .connect_output_with(gain.port(0), 0, quiet())
        .connect_output_with(b.port(0), 1, quiet());
    for (n, v) in [a, gain, b].into_iter().zip(table) {
        d.set_param(n, 0, *v);
    }
    d
}

/// What a session rendered, and what the reference says.
#[derive(Default)]
struct Driven {
    out: [Vec<f32>; 2],
    want: [Vec<f32>; 2],
    lost: u64,
}

/// Plays a random host: it publishes plans with full tables, pushes commands
/// for the running, the waiting and an older plan onto its ring, and drains
/// the ring at the start of some calls.
///
/// The reference keeps one curve per table entry and writes each command
/// from its offset to the end of the call, so a later command overwrites
/// what came before it there.
fn drive(s: &mut impl Session, seed: u64, calls: usize) -> Driven {
    let mut rng = Rng(seed);
    let mut driven = Driven::default();
    let mut ring: VecDeque<Command> = VecDeque::new();
    let mut table = rng.table();
    let mut running = publish(s.control_half(), host_plan(&table), When::Asap);
    let mut older = running;
    let mut waiting: Option<(u64, PlanId, [f64; 3])> = None;
    for _ in 0..calls {
        let start = driven.out[0].len() as u64;
        let len = 1 + rng.below(150) as usize;
        if start > 0 && waiting.is_none() && rng.below(4) == 0 {
            let next = rng.table();
            let at = start + rng.below(200);
            let plan = publish(s.control_half(), host_plan(&next), When::AtFrame(at));
            waiting = Some((at, plan, next));
        }
        for _ in 0..rng.below(12) {
            let plan = match rng.below(8) {
                0 => older,
                1..=3 => waiting.map_or(running, |w| w.1),
                _ => running,
            };
            ring.push_back(Command {
                plan,
                // Entry 3 names a node no plan has.
                node: rng.below(4) as usize,
                at: (rng.below(4) > 0).then(|| rng.below(160) as u32),
                value: rng.value(),
            });
        }
        // The drain, on the audio thread. `queue` is what rule 5 leaves.
        let mut queue: Vec<Command> = Vec::new();
        if rng.below(4) > 0 {
            for c in ring.drain(..) {
                s.queue_command(c).expect("room");
                let key = (c.plan, c.node);
                queue.retain(|q| (q.plan, q.node) != key || q.offset() < c.offset());
                queue.push(c);
            }
        }
        // The reference: the running plan up to `k`, the adopted one from it.
        let adopted = waiting.filter(|w| w.0 < start + len as u64);
        let k = adopted.map_or(len, |w| (w.0 - start) as usize);
        let mut curves = table.map(|v| vec![v as f32; len]);
        let mut applied = 0;
        let known = |c: &&Command| c.node < 3;
        for c in queue.iter().filter(known) {
            if c.plan == running && c.offset() < k {
                curves[c.node][c.offset()..].fill(c.value as f32);
                applied += 1;
            }
        }
        if let Some((_, plan, next)) = adopted {
            for (curve, v) in curves.iter_mut().zip(next) {
                curve[k..].fill(v as f32);
            }
            for c in queue.iter().filter(known) {
                if c.plan == plan && c.offset() < len {
                    curves[c.node][c.offset().max(k)..].fill(c.value as f32);
                    applied += 1;
                }
            }
            (older, running, waiting) = (running, plan, None);
        }
        driven.lost += queue.len() as u64 - applied;
        table = core::array::from_fn(|i| f64::from(curves[i][len - 1]));
        let [a, gain, b] = &curves;
        driven.want[0].extend(a.iter().zip(gain).map(|(a, g)| g * a));
        driven.want[1].extend(b);
        let (_, outs) = render(s, len, &[], 2);
        for (all, out) in driven.out.iter_mut().zip(outs) {
            all.extend(out);
        }
        s.control_half().collect();
    }
    driven
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn a_draining_host_matches_its_reference() {
    for seed in 1..=20 {
        let (control, audio) = engine(visible(64, MODES[seed as usize % 2]));
        let mut live = Live { control, audio };
        let got = drive(&mut live, seed, 200);
        assert_bits(&got.out[0], &got.want[0], &format!("seed {seed}, output 0"));
        assert_bits(&got.out[1], &got.want[1], &format!("seed {seed}, output 1"));
        assert_eq!(counts(&live.control), (got.lost, 0), "seed {seed}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn offline_equals_live() {
    for seed in 100..=105 {
        let (control, audio) = engine(config(64));
        let mut live = Live { control, audio };
        let mut offline = Offline::<TestNode>::new(config(64)).expect("a valid config");
        let a = drive(&mut live, seed, 200);
        let b = drive(&mut offline, seed, 200);
        for (x, y) in a.out.iter().zip(&b.out) {
            assert_bits(y, x, &format!("seed {seed}"));
        }
        let offline_counts = counts(offline.control_half());
        assert_eq!(offline_counts, counts(&live.control), "seed {seed}");
        assert!(a.lost > 0, "the script discards values too");
    }
}

// ===== which plan a value reaches =====

#[test]
fn each_plan_takes_only_its_own_values() {
    for k in [0_usize, 1, 10, 11, 15, 31, 32, 33, 60, 63] {
        let (mut control, mut audio) = engine(config(32));
        let constant = || alone(TestNode::dc(0.5, 1));
        let older = publish(&mut control, constant(), When::Asap);
        call(&mut audio, 32);
        let running = publish(&mut control, constant(), When::Asap);
        call(&mut audio, 32);
        let at = When::AtFrame(64 + k as u64);
        let adopted = publish(&mut control, constant(), at);
        queue(&mut audio, older, (N, 0), (None, 9.0)).expect("room");
        let mut lost = 1;
        let mut want = [0.5_f32; 64];
        for (o, v) in [(0_usize, 1.0_f32), (10, 2.0), (50, 3.0)] {
            let value = (Some(o as u32), f64::from(v));
            queue(&mut audio, running, (N, 0), value).expect("room");
            if o < k {
                want[o..].fill(v);
            } else {
                lost += 1;
            }
        }
        for (o, v) in [(15_usize, 4.0_f32), (55, 5.0)] {
            let value = (Some(o as u32), f64::from(v));
            queue(&mut audio, adopted, (N, 0), value).expect("room");
            want[o.max(k)..].fill(v);
        }
        assert_bits(&call(&mut audio, 64), &want, &format!("k = {k}"));
        assert_bits(&call(&mut audio, 32), &[5.0; 32], "the next call");
        assert_eq!(counts(&control), (lost, 0), "k = {k}");
    }
}

#[test]
fn a_value_for_a_waiting_plan_is_discarded_not_held() {
    let (mut control, mut audio) = engine(config(32));
    let constant = || alone(TestNode::dc(0.5, 1));
    publish(&mut control, constant(), When::Asap);
    call(&mut audio, 32);
    let waiting = publish(&mut control, constant(), When::AtFrame(74));
    queue(&mut audio, waiting, (N, 0), (None, 9.0)).expect("room");
    queue(&mut audio, waiting, (N, 0), (Some(20), 8.0)).expect("room");
    // 32 to 64 does not adopt the plan; 64 to 96 does, at 74.
    assert_bits(&call(&mut audio, 32), &[0.5; 32], "not adopted yet");
    assert_eq!(counts(&control), (2, 0));
    assert_bits(&call(&mut audio, 32), &[0.5; 32], "adopted, nothing held");
    assert_eq!(control.status().current, Some(waiting));
    assert_eq!(counts(&control), (2, 0));
}

// ===== carried values =====

/// Adds `node` as node `n`, straight to output 0, without fades.
fn add(d: &mut Description<TestNode>, n: u128, node: TestNode) {
    d.add(id(n), node)
        .connect_output_with(id(n).port(0), 0, quiet());
}

#[test]
fn carried_values_reach_kept_inheriting_and_fresh_nodes() {
    for mode in MODES {
        let runs: [Arc<Rec>; 6] = core::array::from_fn(|_| Rec::new(16));
        let node = |n: usize| TestNode::dc(0.1, 1).with_runs(&runs[n]);
        let (mut control, mut audio) = engine(visible(32, mode));
        let mut d = Description::new();
        add(&mut d, 1, node(1));
        add(&mut d, 2, node(2));
        add(&mut d, 3, node(0));
        add(&mut d, 5, node(5));
        let first = publish(&mut control, d, When::Asap);
        queue(&mut audio, first, (2, 0), (None, 0.9)).expect("room");
        call(&mut audio, 64);
        for r in &runs {
            r.take();
        }

        let mut d = Description::new();
        add(&mut d, 1, node(1));
        add(&mut d, 2, node(2));
        add(&mut d, 3, node(3).with_compat(1).with_inherit());
        add(&mut d, 4, node(4));
        add(&mut d, 5, node(5));
        d.set_param(id(1), 0, 0.5)
            .set_param(id(3), 0, 0.6)
            .set_initial_param(id(4), 0, 0.2)
            .set_param(id(4), 0, 0.7)
            .set_param(id(5), 0, 0.8);
        let info = control.publish(d, When::AtFrame(74)).expect("compiles");
        assert_eq!(info.inherited_states, 1, "node 3 inherits");
        queue(&mut audio, info.id, (5, 0), (None, 0.85)).expect("room");
        call(&mut audio, 32);
        let want: [(usize, &[(u64, f64)]); 5] = [
            (1, &[(64, 0.1), (74, 0.5)]),
            (2, &[(64, 0.9), (74, 0.9)]),
            (3, &[(74, 0.6)]),
            (4, &[(74, 0.7)]),
            (5, &[(64, 0.1), (74, 0.85)]),
        ];
        for (n, w) in want {
            assert_eq!(seen(&runs[n]), w, "{mode:?}, node {n}");
        }
        call(&mut audio, 32);
        for (n, w) in want {
            let held = w[w.len() - 1].1;
            assert_eq!(seen(&runs[n]), [(96, held)], "{mode:?}, node {n}");
        }
        assert_eq!(counts(&control), (0, 0));
    }
}

#[test]
fn a_carried_value_that_names_nothing_is_refused() {
    let (mut control, mut audio) = engine(config(32));
    let mut d = alone(TestNode::dc(0.5, 1));
    d.set_param(id(9), 0, 0.25);
    let unknown = CompileError::UnknownNode(id(9));
    assert_eq!(control.check(&d), Err(unknown.clone()));
    let refused = control.publish(d, When::Asap).expect_err("no node 9");
    assert_eq!(refused.error, unknown);
    assert!(control.latest().is_none(), "nothing changed");

    // The description comes back whole, with the value it carries.
    let mut d = refused.description;
    d.add(id(9), TestNode::dc(0.5, 1))
        .connect_output_with(id(9).port(0), 1, quiet());
    publish(&mut control, d, When::Asap);
    let (_, out) = render(&mut audio, 32, &[], 2);
    assert_bits(&out[0], &[0.5; 32], "node 1 carries nothing");
    assert_bits(&out[1], &[0.25; 32], "node 9 takes its value");

    let mut d = alone(TestNode::dc(0.5, 1));
    d.set_param(id(N), 1, 0.25);
    let past = CompileError::NoSuchParam {
        node: id(N),
        index: 1,
    };
    assert_eq!(control.check(&d), Err(past.clone()));
    let refused = control.publish(d, When::Asap).expect_err("no index 1");
    assert_eq!(refused.error, past);
}

// ===== ordering and supersession =====

/// Every subset of the four kinds of value at the adoption frame: the last
/// kind in the order wins, and holds.
#[test]
fn values_at_one_frame_apply_in_order() {
    for (mode, mask) in MODES.into_iter().flat_map(|m| (0..16).map(move |b| (m, b))) {
        let on = |bit: u32| mask & (1_u32 << bit) != 0;
        let what = format!("{mode:?}, kinds {mask:04b}");
        let (mut control, mut audio) = engine(visible(32, mode));
        publish(&mut control, alone(TestNode::dc(0.5, 1)), When::Asap);
        call(&mut audio, 32);
        let mut want = 0.5_f32;
        let mut d = alone(TestNode::dc(0.5, 1));
        if on(0) {
            // Of two carried values, the later stays.
            d.set_param(id(N), 0, 9.0).set_param(id(N), 0, 1.0);
            want = 1.0;
        }
        let plan = publish(&mut control, d, When::AtFrame(42));
        if on(1) {
            control
                .set_param(id(N), 0, Change::Step(2.0), Time::Processing(42))
                .expect("sent");
            want = 2.0;
        }
        if on(2) {
            queue(&mut audio, plan, (N, 0), (None, 3.0)).expect("room");
            want = 3.0;
        }
        if on(3) {
            // Before the adoption frame, so it applies there.
            queue(&mut audio, plan, (N, 0), (Some(4), 4.0)).expect("room");
            want = 4.0;
        }
        let curve = steps(32, &[(0, 0.5), (10, want)]);
        assert_bits(&call(&mut audio, 32), &curve, &what);
        assert_bits(&call(&mut audio, 32), &[want; 32], &what);
        assert_eq!(counts(&control), (0, 0), "{what}");
    }
}

#[test]
fn queued_values_follow_control_at_each_frame() {
    for mode in MODES {
        let log = Log::new(32);
        let mut cfg = ev_config(32);
        cfg.param_visibility = mode;
        let (mut control, mut audio) = ev_engine(cfg);
        let plan = publish(&mut control, logged(&log, 4), When::Asap);
        call(&mut audio, 32);
        for (at, v) in [(32, 1.0), (39, 2.0), (45, 3.0)] {
            control
                .set_param(id(N), 0, Change::Step(v), Time::Processing(at))
                .expect("sent");
        }
        let queued = [
            (1, (Some(7), 4.0)),
            (2, (Some(0), 5.0)),
            (3, (None, 6.0)),
            (3, (Some(7), 7.0)),
            (0, (None, 8.0)),
        ];
        for (index, value) in queued {
            queue(&mut audio, plan, (N, index), value).expect("room");
        }
        call(&mut audio, 32);
        // At one frame: control, run-start values in queue order, then
        // in-run values in queue order.
        let want = vec![
            param(32, 0, 1.0, 0),
            param(32, 3, 6.0, 0),
            param(32, 0, 8.0, 0),
            param(32, 2, 5.0, 0),
            param(39, 0, 2.0, 0),
            param(39, 1, 4.0, 0),
            param(39, 3, 7.0, 0),
            param(45, 0, 3.0, 0),
        ];
        assert_eq!(log.take(), want, "{mode:?}");
        // `param()` at the run's start already showed the queued value.
        let shown = log.value();
        assert_eq!((shown.target, shown.since), (8.0, 32), "{mode:?}");
    }
}

#[test]
fn a_later_value_supersedes() {
    // What is queued, in order, and what is left to deliver.
    type Case = (&'static [(Option<u32>, f64)], &'static [(u64, f64)]);
    let cases: [Case; 6] = [
        // The same offset.
        (&[(Some(8), 1.0), (Some(8), 2.0)], &[(8, 2.0)]),
        // An earlier offset.
        (&[(Some(20), 1.0), (Some(8), 2.0)], &[(8, 2.0)]),
        // A later offset: both stay.
        (
            &[(Some(8), 1.0), (Some(20), 2.0)],
            &[(8, 1.0), (20, 2.0)],
        ),
        // In between: only the one after it goes.
        (
            &[(Some(4), 1.0), (Some(20), 2.0), (Some(8), 3.0)],
            &[(4, 1.0), (8, 3.0)],
        ),
        // A run-start value after in-run values removes them all.
        (
            &[(Some(8), 1.0), (Some(20), 2.0), (None, 3.0)],
            &[(0, 3.0)],
        ),
        // Offset 0 after a run-start value.
        (&[(None, 1.0), (Some(0), 2.0)], &[(0, 2.0)]),
    ];
    let log = Log::new(32);
    let (mut control, mut audio) = ev_engine(ev_config(32));
    let plan = publish(&mut control, logged(&log, 2), When::Asap);
    for (i, (queued, left)) in cases.into_iter().enumerate() {
        let start = 32 * i as u64;
        // Another parameter keeps its value whatever happens to this one.
        queue(&mut audio, plan, (N, 1), (Some(30), 9.0)).expect("room");
        for &value in queued {
            queue(&mut audio, plan, (N, 0), value).expect("room");
        }
        call(&mut audio, 32);
        let mut want: Vec<_> = left
            .iter()
            .map(|&(o, v)| param(start + o, 0, v, 0))
            .collect();
        want.push(param(start + 30, 1, 9.0, 0));
        assert_eq!(log.take(), want, "case {i}");
    }
    assert_eq!(counts(&control), (0, 0), "superseded is not discarded");
}

#[test]
fn values_hold() {
    let (mut control, mut audio) = engine(config(32));
    let constant = || alone(TestNode::dc(0.5, 1));
    let plan = publish(&mut control, constant(), When::Asap);
    queue(&mut audio, plan, (N, 0), (None, 2.0)).expect("room");
    queue(&mut audio, plan, (N, 0), (Some(20), 3.0)).expect("room");
    let want = steps(32, &[(0, 2.0), (20, 3.0)]);
    assert_bits(&call(&mut audio, 32), &want, "the call itself");
    assert_bits(&call(&mut audio, 96), &[3.0; 96], "later calls");
    publish(&mut control, constant(), When::Asap);
    assert_bits(&call(&mut audio, 32), &[3.0; 32], "a kept state");
    control
        .set_param(id(N), 0, Change::Step(4.0), Time::Now)
        .expect("sent");
    assert_bits(&call(&mut audio, 32), &[4.0; 32], "control changes it");
}

// ===== discards =====

#[test]
fn unknown_names_are_discarded_and_counted() {
    let log = Log::new(16);
    let (mut control, mut audio) = ev_engine(ev_config(32));
    let plan = publish(&mut control, logged(&log, 1), When::Asap);
    // An unknown node, an unknown index, and two offsets past the call.
    let queued = [
        ((99, 0), (None, 1.0)),
        ((N, 1), (None, 2.0)),
        ((N, 0), (Some(32), 3.0)),
        ((N, 0), (Some(400), 4.0)),
    ];
    for (key, value) in queued {
        queue(&mut audio, plan, key, value).expect("room");
    }
    call(&mut audio, 32);
    assert_eq!(counts(&control), (4, 0));
    call(&mut audio, 512);
    assert!(log.take().is_empty(), "nothing was delivered");
    assert_eq!(log.value().target, 0.0);
    assert_eq!(counts(&control), (4, 0));
}

#[test]
fn a_fading_out_instance_receives_nothing() {
    let fading = || {
        let mut cfg = config(32);
        cfg.fade_frames = 64;
        engine(cfg)
    };
    let faded = |node: TestNode| {
        let mut d = Description::new();
        d.add(id(N), node).connect_output(id(N).port(0), 0);
        d
    };
    // Node N leaves at 104: with and without values for it, it sounds alike.
    let leave = |values: bool| {
        let (mut control, mut audio) = fading();
        let first = publish(&mut control, faded(TestNode::dc(0.5, 1)), When::Asap);
        call(&mut audio, 96);
        let mut d = Description::new();
        d.add(id(2), TestNode::dc(0.25, 1))
            .connect_output_with(id(2).port(0), 1, quiet());
        let next = publish(&mut control, d, When::AtFrame(104));
        if values {
            queue(&mut audio, first, (N, 0), (Some(20), 9.0)).expect("room");
            queue(&mut audio, next, (N, 0), (None, 9.0)).expect("room");
        }
        let mut out = call(&mut audio, 32);
        if values {
            queue(&mut audio, next, (N, 0), (Some(0), 9.0)).expect("room");
        }
        out.extend(call(&mut audio, 32));
        (out, counts(&control))
    };
    let (plain, none) = leave(false);
    let (out, lost) = leave(true);
    assert!(plain[20] > 0.0, "it is still fading out");
    assert_bits(&out, &plain, "a leaving node");
    assert_eq!((none, lost), ((0, 0), (3, 0)));

    // Node N is replaced at 104: only the new instance takes the value.
    let runs = Rec::new(16);
    let (mut control, mut audio) = fading();
    let old = TestNode::dc(0.5, 1).with_runs(&runs);
    publish(&mut control, faded(old), When::Asap);
    call(&mut audio, 96);
    runs.take();
    let new = TestNode::dc(0.25, 1).with_compat(1);
    let next = publish(&mut control, faded(new), When::AtFrame(104));
    queue(&mut audio, next, (N, 0), (None, 0.75)).expect("room");
    call(&mut audio, 32);
    assert_eq!(seen(&runs), [(96, 0.5), (104, 0.5)]);
    assert_eq!(counts(&control), (0, 0));
}

#[test]
fn a_suspended_member_keeps_the_newest_value() {
    for case in ["run start", "in run", "carried"] {
        let (mut control, mut audio) = engine(config(32));
        let mut plan = publish(&mut control, gated(), When::Asap);
        call(&mut audio, 96);
        // Due while the member sleeps, before the newer value.
        control
            .set_param(id(N), 0, Change::Step(2.0), Time::Processing(100))
            .expect("sent");
        call(&mut audio, 32);
        match case {
            "run start" => queue(&mut audio, plan, (N, 0), (None, 3.0)).expect("room"),
            "in run" => queue(&mut audio, plan, (N, 0), (Some(5), 3.0)).expect("room"),
            _ => {
                let mut d = gated();
                d.set_param(id(N), 0, 3.0);
                plan = publish(&mut control, d, When::Asap);
            }
        }
        assert_bits(&call(&mut audio, 32), &[0.0; 32], "asleep");
        queue(&mut audio, plan, (GATE, 0), (None, 1.0)).expect("room");
        assert_bits(&call(&mut audio, 32), &[3.0; 32], case);
        assert_eq!(counts(&control), (0, 0), "{case}");
    }
}

// ===== capacity =====

#[test]
fn a_full_control_room_never_defers_queued_values() {
    let log = Log::new(16);
    let mut cfg = ev_config(16);
    cfg.max_events_per_input = 2;
    let (mut control, mut audio) = ev_engine(cfg);
    let plan = publish(&mut control, logged(&log, 2), When::Asap);
    for v in [1.0, 2.0, 3.0] {
        control
            .set_param(id(N), 0, Change::Step(v), Time::Processing(5))
            .expect("sent");
    }
    queue(&mut audio, plan, (N, 1), (None, 8.0)).expect("room");
    queue(&mut audio, plan, (N, 1), (Some(5), 9.0)).expect("room");
    call(&mut audio, 32);
    // Two of control's changes fit the run 0..16; the third is deferred.
    assert_eq!(
        log.take(),
        vec![
            param(0, 1, 8.0, 0),
            param(5, 0, 1.0, 0),
            param(5, 0, 2.0, 0),
            param(5, 1, 9.0, 0),
            param(16, 0, 3.0, 0).deferred(),
        ]
    );
    assert_eq!(control.status().delivery.params_deferred, 1);
    assert_eq!(counts(&control), (0, 0));
}

#[test]
fn the_queue_holds_its_capacity() {
    let log = Log::new(512);
    let (mut control, mut audio) = ev_engine(ev_config(256));
    let plan = publish(&mut control, logged(&log, 1), When::Asap);
    for o in 0..256_u32 {
        let value = (Some(o), f64::from(o));
        assert_eq!(queue(&mut audio, plan, (N, 0), value), Ok(()), "{o}");
    }
    let last = queue(&mut audio, plan, (N, 0), (Some(0), 9.0));
    assert_eq!(last, Err(QueueFull), "the 257th");
    assert_eq!(counts(&control), (0, 1));
    call(&mut audio, 256);
    let want: Vec<_> = (0..256_u32)
        .map(|o| param(u64::from(o), 0, f64::from(o), 0))
        .collect();
    assert_eq!(log.take(), want, "every accepted value, at its offset");
    // The call emptied the queue.
    assert_eq!(queue(&mut audio, plan, (N, 0), (None, 1.0)), Ok(()));
    assert_eq!(counts(&control), (0, 1));

    let mut cfg = ev_config(256);
    cfg.audio_param_capacity = 0;
    let (mut control, mut audio) = ev_engine(cfg);
    let plan = publish(&mut control, logged(&log, 1), When::Asap);
    for at in [None, Some(0)] {
        let refused = queue(&mut audio, plan, (N, 0), (at, 1.0));
        assert_eq!(refused, Err(QueueFull));
    }
    call(&mut audio, 256);
    assert!(log.take().is_empty());
    assert_eq!(counts(&control), (0, 2));
}

#[test]
fn calls_that_apply_nothing_discard_and_count() {
    let (mut control, mut audio) = engine(config(32));
    let constant = alone(TestNode::dc(0.5, 1));
    let plan = publish(&mut control, constant, When::AtFrame(32));
    queue(&mut audio, plan, (N, 0), (None, 9.0)).expect("room");
    let (done, _) = render(&mut audio, 32, &[], 2);
    assert_eq!(done, Processed::SilentNoPlan);
    assert_eq!(counts(&control), (1, 0), "no plan runs yet");
    assert_bits(&call(&mut audio, 32), &[0.5; 32], "adopted");

    queue(&mut audio, plan, (N, 0), (None, 9.0)).expect("room");
    call(&mut audio, 0);
    assert_eq!(counts(&control), (2, 0), "a call of no frames");

    let stopped = control.try_take().expect("no callback is running");
    queue(&mut audio, plan, (N, 0), (None, 9.0)).expect("room");
    let (done, _) = render(&mut audio, 32, &[], 2);
    assert_eq!(done, Processed::SilentControlOwns);
    stopped.resume();
    assert_eq!(counts(&control), (3, 0), "control owns the engine");
    assert_bits(&call(&mut audio, 32), &[0.5; 32], "nothing was held");
}
