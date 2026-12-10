//! Suspendable groups (design §1.2): refusals, decision points, suspended
//! runs, resume, messages to suspended members, plan changes and counters.
//!
//! Unless stated otherwise:
//! - blocks are 32 frames and calls are one block each;
//! - connections carry no fades (`quiet`), so every level is exact;
//! - a group that is new in a plan runs from the adoption frame to the next
//!   decision point (Part 3, question 2), so the first decision after
//!   frame 0 is the first one recorded.
//!
//! Every expectation is computed sample by sample, and states its
//! arithmetic.

mod common;

use std::sync::Arc;

use common::{
    EvNode, Log, NOT_SUSPENDED, Probe, Rec, Script, TestNode, assert_bits, config, ev, ev_config,
    id, lookup, quiet, render_calls, reset, steps,
};
use leyline::{
    Align, Audio, Change, CompileError, Config, Control, Description, EventConnectOptions, GroupId,
    Node, ResetCause, RunOrder, Time, When,
};

const G: GroupId = GroupId(7);
const GATE: u128 = 10;

/// Runs until 64, suspended from 64, runs again from 160.
const SCRIPT_64_160: Script = &[(0, true), (64, false), (160, true)];
/// Runs until 40, suspended from 40, runs again from 100.
const SCRIPT_40_100: Script = &[(0, true), (40, false), (100, true)];
/// Runs until 64, suspended from 64, runs again from 256.
const SCRIPT_64_256: Script = &[(0, true), (64, false), (256, true)];

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

fn ev_engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

/// Renders `calls` calls of 32 frames and returns output 0.
fn out0<R: common::Renderer>(r: &mut R, calls: usize) -> Vec<f32> {
    render_calls(r, &vec![32; calls], 2).swap_remove(0)
}

/// Renders `calls` calls of 32 frames and appends both outputs to `into`.
fn both<R: common::Renderer>(r: &mut R, calls: usize, into: &mut [Vec<f32>; 2]) {
    let outs = render_calls(r, &vec![32; calls], 2);
    for (a, b) in into.iter_mut().zip(outs) {
        a.extend(b);
    }
}

/// The gate `GATE` and member `1`, which goes to output 0; group `G`.
fn one_member(gate: TestNode, member: TestNode) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(GATE), gate)
        .add(id(1), member)
        .connect_output_with(id(1).port(0), 0, quiet())
        .group(G, id(GATE), [id(1)]);
    d
}

/// A constant 1.0 that starts at full level and records its resumes.
fn member(res: &Arc<Rec>) -> TestNode {
    TestNode::dc(1.0, 1).without_insert_fade().with_resumes(res)
}

/// Checks recorded decisions against their frames and `open`, with
/// `suspended_for` simulated from the decisions themselves.
fn check_decisions(got: &[[u64; 4]], frames: &[u64], open: impl Fn(u64) -> bool, adopted: u64) {
    let seen: Vec<u64> = got.iter().map(|w| w[0]).collect();
    assert_eq!(seen, frames, "the decision frames");
    let mut since: Option<u64> = None;
    for w in got {
        let d = w[0];
        let o = open(d);
        assert_eq!(w[1], u64::from(o), "the decision at {d}");
        assert_eq!(
            w[2],
            since.map_or(NOT_SUSPENDED, |s| d - s),
            "suspended_for at {d}"
        );
        assert_eq!(w[3], adopted, "adopted_at at {d}");
        match (o, since) {
            (true, Some(_)) => since = None,
            (false, None) => since = Some(d),
            _ => {}
        }
    }
}

// ===== B1: refusals =====

/// Publishes `d`, expects a refusal, checks that nothing changed and that
/// `check` agrees, and returns the error.
fn refused<N: Node>(control: &mut Control<N>, d: Description<N>) -> CompileError {
    control.collect();
    let before = control.latest().map(|i| i.id);
    let checked = control.check(&d).err();
    let e = control.publish(d, When::Asap).expect_err("refused");
    assert_eq!(control.latest().map(|i| i.id), before, "nothing changed");
    assert_eq!(
        checked.as_ref(),
        Some(&e.error),
        "check agrees with publish"
    );
    e.error
}

/// The gate, a source `1` and gains `2` and `3`, with `1 -> 2 -> 3`.
fn base() -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate(1.0))
        .add(id(1), TestNode::ramp())
        .add(id(2), TestNode::gain(1))
        .add(id(3), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect(id(2).port(0), id(3).port(0))
        .connect_output(id(3).port(0), 0);
    d
}

#[test]
fn group_refusals() {
    let g2 = GroupId(8);
    let (mut control, _audio) = engine(config(32));

    let mut d = base();
    d.group(G, id(GATE), [id(9)]);
    assert_eq!(refused(&mut control, d), CompileError::UnknownNode(id(9)));

    let mut d = base();
    d.group(G, id(GATE), [id(1)]).group(G, id(GATE), [id(2)]);
    assert_eq!(refused(&mut control, d), CompileError::DuplicateGroup(G));

    let mut d = base();
    d.group(G, id(GATE), [id(1)]).group(g2, id(GATE), [id(1)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::NodeInTwoGroups {
            node: id(1),
            first: G,
            second: g2
        }
    );

    let mut d = base();
    d.group(G, id(GATE), [id(1), id(1)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::NodeInTwoGroups {
            node: id(1),
            first: G,
            second: G
        },
        "listed twice in one group"
    );

    let mut d = base();
    d.group(G, id(GATE), [id(GATE), id(1)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::GateInGroup {
            group: G,
            gate: id(GATE)
        }
    );

    // 1 -> 2 -> 3 leaves {1, 3} through 2 and comes back.
    let mut d = base();
    d.group(G, id(GATE), [id(1), id(3)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::GroupNotConvex {
            group: G,
            via: id(2)
        }
    );

    let mut cfg = config(32);
    cfg.max_groups = 1;
    let (mut control, _audio) = engine(cfg);
    let mut d = base();
    d.group(G, id(GATE), [id(1)]).group(g2, id(GATE), [id(2)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::TooManyGroups { count: 2, cap: 1 }
    );

    let mut cfg = config(32);
    cfg.max_group_members = 1;
    let (mut control, _audio) = engine(cfg);
    let mut d = base();
    d.group(G, id(GATE), [id(1), id(2)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::TooManyGroupMembers { count: 2, cap: 1 }
    );

    // Under description order, {1, 3} with 2 between them is not
    // contiguous. Without connections it is convex.
    let mut cfg = config(32);
    cfg.run_order = RunOrder::Description;
    let (mut control, _audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate(1.0))
        .add(id(1), TestNode::ramp())
        .add(id(2), TestNode::ramp())
        .add(id(3), TestNode::ramp())
        .group(G, id(GATE), [id(1), id(3)]);
    assert_eq!(
        refused(&mut control, d),
        CompileError::GroupNotContiguous(G)
    );

    // An empty group is accepted: its gate is called, and nothing sleeps.
    let (mut control, _audio) = engine(config(32));
    let mut d = base();
    d.group(G, id(GATE), []);
    let info = control.publish(d, When::Asap).expect("an empty group");
    assert_eq!(info.groups, 1);
}

// ===== B2: decision points =====

#[test]
fn decisions_at_every_run_start() {
    // Blocks of 16 and calls of 64: each call runs as four runs, and every
    // run start is a decision point. Decisions at 16, 32, ..., 176; the
    // first one at or after 40 is 48, the first at or after 100 is 112.
    let (dec, res) = (Rec::new(64), Rec::new(8));
    let d = one_member(
        TestNode::gate_script(SCRIPT_40_100).with_decisions(&dec),
        member(&res),
    );
    let (mut control, mut audio) = engine(config(16));
    control.publish(d, When::Asap).expect("compiles");
    let out = render_calls(&mut audio, &[64, 64, 64], 2).swap_remove(0);
    assert_bits(
        &out,
        &steps(192, &[(0, 1.0), (48, 0.0), (112, 1.0)]),
        "suspended from the run at 48 to the run at 112",
    );
    let frames: Vec<u64> = (1..12).map(|k| 16 * k).collect();
    check_decisions(&dec.take(), &frames, |d| lookup(SCRIPT_40_100, d), 0);
    assert_eq!(res.take(), vec![[112 - 48, 48, 0, 0]]);
}

#[test]
fn decisions_on_the_grid() {
    // gate_period 24: decisions at 24, 48, ..., 216, and runs are cut at
    // multiples of 24, so the result does not depend on the calls.
    // Suspended at 48 (the first grid point at or after 40), resumed at
    // 120 (the first at or after 100).
    for cuts in [&[50, 50, 50, 50, 40][..], &[7, 64, 33, 1, 64, 40, 31]] {
        let (dec, res, runs) = (Rec::new(64), Rec::new(8), Rec::new(256));
        let d = one_member(
            TestNode::gate_script(SCRIPT_40_100).with_decisions(&dec),
            member(&res).with_runs(&runs),
        );
        let mut cfg = config(64);
        cfg.gate_period = Some(24);
        let (mut control, mut audio) = engine(cfg);
        control.publish(d, When::Asap).expect("compiles");
        let out = render_calls(&mut audio, cuts, 2).swap_remove(0);
        assert_bits(
            &out,
            &steps(240, &[(0, 1.0), (48, 0.0), (120, 1.0)]),
            "on the grid, whatever the calls",
        );
        let frames: Vec<u64> = (1..10).map(|k| 24 * k).collect();
        check_decisions(&dec.take(), &frames, |d| lookup(SCRIPT_40_100, d), 0);
        assert_eq!(res.take(), vec![[120 - 48, 48, 0, 0]]);
        for w in runs.take() {
            let (f, n) = (w[0], w[1]);
            assert_eq!(f / 24, (f + n - 1) / 24, "the run at {f} crosses the grid");
        }
    }
}

#[test]
fn plan_adopted_inside_a_block() {
    // The first plan's gate is closed: the new group runs [0, 32) and is
    // suspended at 32. A plan that only changes the gate is adopted at 140,
    // inside the block [128, 160). Adoption cuts the run, so 140 is a
    // decision point, and the new, open gate resumes the group there.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(one_member(TestNode::gate(0.0), member(&res)), When::Asap)
        .expect("compiles");
    let mut out = out0(&mut audio, 4);
    let mut d = Description::new();
    d.add(id(11), TestNode::gate(1.0))
        .add(id(1), member(&res))
        .connect_output_with(id(1).port(0), 0, quiet())
        .group(G, id(11), [id(1)]);
    control.publish(d, When::AtFrame(140)).expect("compiles");
    out.extend(out0(&mut audio, 2));
    assert_bits(
        &out,
        &steps(192, &[(0, 1.0), (32, 0.0), (140, 1.0)]),
        "resumed at the adoption frame",
    );
    assert_eq!(res.take(), vec![[140 - 32, 32, 0, 0]]);
    control.collect();
    let stats = control.group_stats(G).expect("the group exists");
    assert_eq!(stats.wakes, 0, "a gate change alone is not a wake");
    assert_eq!(control.status().group_wakes, 0);
}

/// Ramp `1` into gain `2`, which records its runs, to output 0.
fn chain(runs: &Arc<Rec>) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp())
        .add(id(2), TestNode::gain(1).with_runs(runs))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0);
    d
}

#[test]
fn groupless_default_is_unchanged() {
    // With gate_period set but no group, runs are not cut on the grid and
    // the output is bit-exact against the default configuration.
    let mut with_period = config(64);
    with_period.gate_period = Some(24);
    let mut outs = Vec::new();
    for cfg in [with_period, config(64)] {
        let runs = Rec::new(64);
        let (mut control, mut audio) = engine(cfg);
        control.publish(chain(&runs), When::Asap).expect("compiles");
        outs.push(render_calls(&mut audio, &[64; 4], 2).swap_remove(0));
        let got: Vec<(u64, u64)> = runs.take().iter().map(|w| (w[0], w[1])).collect();
        assert_eq!(got, vec![(0, 64), (64, 64), (128, 64), (192, 64)]);
    }
    assert_bits(&outs[0], &outs[1], "a groupless plan is unchanged");
}

// ===== B3, B7: suspended runs =====

#[test]
fn zero_member_visits_when_suspended() {
    // The new group runs [0, 32), then the closed gate suspends it at 32.
    let p = Probe::new();
    let (mut control, mut audio) = engine(config(32));
    let m = TestNode::dc(1.0, 1).without_insert_fade().with_probe(&p);
    control
        .publish(one_member(TestNode::gate(0.0), m), When::Asap)
        .expect("compiles");
    out0(&mut audio, 2);
    let before = (p.runs(), p.silent_calls(), p.resumes());
    assert_eq!(before, (1, 0, 0));
    let out = out0(&mut audio, 10);
    assert_eq!(
        (p.runs(), p.silent_calls(), p.resumes()),
        before,
        "no process, is_silent or resume while suspended"
    );
    assert_bits(&out, &[0.0; 320], "silent while suspended");
    control.collect();
    // Suspended runs at 32, 64, ..., 352: 11 runs, 352 frames.
    let s = control.group_stats(G).expect("the group exists");
    assert_eq!((s.suspended_runs, s.frames_skipped), (11, 352));
    // A change at Now (384) is seen by the decision at 416.
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Now)
        .expect("sent");
    let out = out0(&mut audio, 3);
    assert_bits(&out, &steps(96, &[(0, 0.0), (32, 1.0)]), "resumed at 416");
    assert_eq!((p.runs(), p.resumes()), (3, 1));
}

/// Members ramp `A`, delay `C` (10) and gain `B`: `A -> C -> B` and
/// `A -> B`, which reads a line on `A` at tap 10 that only `B` reads. The
/// outside gain `O` reads `B` and goes to output 0.
fn inner_line(script: Script, pc: &Arc<Probe>) -> Description<TestNode> {
    let (a, c, b, o) = (id(1), id(2), id(3), id(4));
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate_script(script))
        .add(a, TestNode::ramp())
        .add(c, TestNode::delay(10).with_probe(pc))
        .add(b, TestNode::gain(1))
        .add(o, TestNode::gain(1))
        .connect_with(a.port(0), c.port(0), quiet())
        .connect_with(c.port(0), b.port(0), quiet())
        .connect_with(a.port(0), b.port(0), quiet())
        .connect_with(b.port(0), o.port(0), quiet())
        .connect_output_with(o.port(0), 0, quiet())
        .group(G, id(GATE), [a, c, b]);
    d
}

/// Output 0 of `inner_line(SCRIPT_64_160)`.
///
/// - Running, `B(t) = C(t) + line(t - 10) = 2 (t - 10)` from frame 10.
/// - Suspended at 64: `O` reads the zeroed boundary buffer.
/// - Resumed at 160: `C`'s ring and `A`'s inner line were frozen holding
///   frames 54 ..= 63, so for 10 frames `B = 2 (54 + j)`, that is
///   `2 (t - 106)`; then `2 (t - 10)` again.
fn inner_expect(t: u64) -> f32 {
    match t {
        0..10 => 0.0,
        10..64 => (2 * (t - 10)) as f32,
        64..160 => 0.0,
        160..170 => (2 * (t - 106)) as f32,
        _ => (2 * (t - 10)) as f32,
    }
}

#[test]
fn boundary_silence_and_frozen_line() {
    let pc = Probe::new();
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(inner_line(SCRIPT_64_160, &pc), When::Asap)
        .expect("compiles");
    let out = out0(&mut audio, 8);
    let want: Vec<f32> = (0..256).map(inner_expect).collect();
    assert_bits(&out, &want, "boundary silence, then the frozen line");
}

#[test]
fn state_frozen_across_suspension() {
    let pc = Probe::new();
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(inner_line(SCRIPT_64_160, &pc), When::Asap)
        .expect("compiles");
    let mut out = out0(&mut audio, 2);
    let addr = pc.state_addr();
    assert_eq!(pc.made(), 1);
    out.extend(out0(&mut audio, 6));
    assert_eq!(pc.made(), 1, "no state is made at resume");
    assert_eq!(pc.dropped(), 0);
    assert_eq!(pc.state_addr(), addr, "the same state, at the same address");
    let want: Vec<f32> = (160..170).map(inner_expect).collect();
    assert_bits(
        &out[160..170],
        &want,
        "the delay's ring resumes where it was",
    );
}

#[test]
fn silence_into_a_shared_line() {
    // Member ramp A; outside delay X (10) reads A, and the outside gain O
    // reads X and, at tap 10, a line on A. That line is read outside, so
    // it is written with silence while A sleeps.
    //
    // O(t) = X(t) + line(t - 10):
    // - 2 (t - 10) from 10 until 74, the last frame whose inputs were
    //   written before the suspension at 64;
    // - 0 from 74: X reads zeros from the boundary buffer, the line holds
    //   silence;
    // - after the resume at 160, both carry real signal again from
    //   160 + 10 = 170.
    let (a, x, o) = (id(1), id(2), id(4));
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate_script(SCRIPT_64_160))
        .add(a, TestNode::ramp())
        .add(x, TestNode::delay(10))
        .add(o, TestNode::gain(1))
        .connect_with(a.port(0), x.port(0), quiet())
        .connect_with(x.port(0), o.port(0), quiet())
        .connect_with(a.port(0), o.port(0), quiet())
        .connect_output_with(o.port(0), 0, quiet())
        .group(G, id(GATE), [a]);
    let (mut control, mut audio) = engine(config(32));
    control.publish(d, When::Asap).expect("compiles");
    let out = out0(&mut audio, 8);
    let want: Vec<f32> = (0..256_u64)
        .map(|t| match t {
            10..74 | 170.. => (2 * (t - 10)) as f32,
            _ => 0.0,
        })
        .collect();
    assert_bits(&out, &want, "silence written into the shared line");
}

// ===== B4: resume =====

#[test]
fn resume_frames_and_since() {
    // By a decision: suspended at 64, resumed at 160, the plan adopted
    // at 0.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(
            one_member(TestNode::gate_script(SCRIPT_64_160), member(&res)),
            When::Asap,
        )
        .expect("compiles");
    out0(&mut audio, 8);
    assert_eq!(res.take(), vec![[160 - 64, 64, 0, 0]]);

    // By an edit: suspended at 32 by the closed gate; a plan adopted at 128
    // adds a member, which wakes the group, and member 1 resumes at 128.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(one_member(TestNode::gate(0.0), member(&res)), When::Asap)
        .expect("compiles");
    out0(&mut audio, 4);
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate(0.0))
        .add(id(1), member(&res))
        .add(id(2), TestNode::dc(0.5, 1).without_insert_fade())
        .connect_output_with(id(1).port(0), 0, quiet())
        .connect_output_with(id(2).port(0), 1, quiet())
        .group(G, id(GATE), [id(1), id(2)]);
    control.publish(d, When::Asap).expect("compiles");
    out0(&mut audio, 2);
    assert_eq!(res.take(), vec![[128 - 32, 32, 0, 0]]);
    control.collect();
    assert_eq!(control.group_stats(G).map(|s| s.wakes), Some(1));
}

/// The closed gate, source `2`, and member gain `1` to output 0. With
/// `edge`, `2 -> 1` with the default fade.
fn catch(edge: bool) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate(0.0))
        .add(id(2), TestNode::dc(1.0, 1))
        .add(id(1), TestNode::gain(1))
        .connect_output_with(id(1).port(0), 0, quiet())
        .group(G, id(GATE), [id(1)]);
    if edge {
        d.connect(id(2).port(0), id(1).port(0));
    }
    d
}

#[test]
fn catch_up_of_a_fading_in_edge() {
    // The group sleeps from 32. A plan adopted at 64 adds 2 -> 1, a fresh
    // edge that fades in over 16 frames, into the asleep member. Its fade is
    // frozen while the member sleeps; at the resume at 160 it is caught up
    // over 160 - 64 = 96 frames, so the member hears 1.0 at once.
    let (mut control, mut audio) = engine(config(32));
    control.publish(catch(false), When::Asap).expect("compiles");
    let mut out = out0(&mut audio, 2);
    control.publish(catch(true), When::Asap).expect("compiles");
    out.extend(out0(&mut audio, 2));
    // Seen by the decision at 160.
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Processing(128))
        .expect("sent");
    out.extend(out0(&mut audio, 3));
    assert_bits(
        &out,
        &steps(224, &[(0, 0.0), (160, 1.0)]),
        "the fade ended while the reader slept",
    );
}

// ===== B5: messages to suspended members =====

/// The gate `GATE` and member `4`, fed by control, to output 0.
fn ev_group(gate: EvNode, member: EvNode) -> Description<EvNode> {
    let m = id(4);
    let mut d = Description::new();
    d.add(id(GATE), gate)
        .add(m, member)
        .connect_sends(m.port(0))
        .connect_output(m.port(0), 0)
        .group(G, id(GATE), [m]);
    d
}

#[test]
fn param_collapse_resumes_ramp() {
    // Suspended from 32; the gate's change at 128 is seen by the decision
    // at 160. The member's changes at 50 and 70 are due while it sleeps:
    // they are applied at the resume, collapsed to the latest, and never
    // delivered as parameter events.
    let log = Log::new(32);
    let (mut control, mut audio) = ev_engine(ev_config(32));
    let m = EvNode::sink(&log).with_params(1);
    control
        .publish(ev_group(EvNode::gate(None), m), When::Asap)
        .expect("compiles");
    let ramp = Change::Ramp {
        to: 0.8,
        frames: 1_000,
    };
    control
        .set_param(id(4), 0, Change::Step(0.3), Time::Processing(50))
        .expect("sent");
    control
        .set_param(id(4), 0, ramp, Time::Processing(70))
        .expect("sent");
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Processing(128))
        .expect("sent");
    render_calls(&mut audio, &[32; 7], 2);
    assert_eq!(log.take(), vec![reset(160, ResetCause::Suspended)]);
    let v = log.value();
    assert_eq!(
        (v.target, v.ramp_frames, v.since),
        (0.8, 1_000, 70),
        "the ramp resumes from its own frame"
    );
    let d = control.status().delivery;
    assert_eq!((d.params_applied_suspended, d.params_late), (2, 0));
}

#[test]
fn events_dropped_and_counted() {
    // Member M (4) has audio from a source of latency 10, so t(M) = 10.
    // Its one event input has three feeds:
    // - feed 0: relay R1 (2), unaligned, tap 0, undelayed;
    // - feed 1: relay R2 (3), aligned, tap 10 - 0 = 10, through a ring;
    // - feed 2: control.
    // L = 10, lead(M) = 0, lead(R2) = 10 - 0 = 10, lead(R1) = 0 + 0 + 0 = 0.
    //
    // M sleeps over [64, 256). Dropped and counted:
    // - R1 pushes at 100 undelayed into M: dropped at R1's close;
    // - R2 pushes at 120, due at 130 through the ring: dropped at R2's open;
    // - control's send to M at 140: dropped at the resume.
    // Control's send at 20 arrives while M runs.
    let log = Log::new(32);
    let (src, r1, r2, m) = (id(1), id(2), id(3), id(4));
    let mut d = Description::new();
    d.add(id(GATE), EvNode::gate(Some(SCRIPT_64_256)))
        .add(src, EvNode::src(10))
        .add(r1, EvNode::relay())
        .add(r2, EvNode::relay())
        .add(m, EvNode::sink(&log).with_audio_in())
        .connect(src.port(0), m.port(0))
        .connect_sends(r1.port(0))
        .connect_sends(r2.port(0))
        .connect_events_with(
            r1.port(0),
            m.port(0),
            EventConnectOptions::new().with_align(Align::Unaligned),
        )
        .connect_events(r2.port(0), m.port(0))
        .connect_sends(m.port(0))
        .connect_output(m.port(0), 0)
        .group(G, id(GATE), [m]);
    let (mut control, mut audio) = ev_engine(ev_config(32));
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(
        info.ring_event_connections, 1,
        "only R2 delivers through a ring"
    );
    assert_eq!(control.lead(r1), Some(0));
    assert_eq!(control.lead(r2), Some(10));
    control
        .send(r1, 0, 1, Time::Processing(100))
        .expect("queued");
    control
        .send(r2, 0, 2, Time::Processing(120))
        .expect("queued");
    control
        .send(m, 0, 3, Time::Processing(140))
        .expect("queued");
    control.send(m, 0, 9, Time::Processing(20)).expect("queued");
    render_calls(&mut audio, &[32; 10], 2);
    assert_eq!(
        log.take(),
        vec![ev(20, 9).feed(2), reset(256, ResetCause::Suspended)]
    );
    let dl = control.status().delivery;
    assert_eq!(dl.events_dropped_suspended, 3);
    assert_eq!((dl.events_late, dl.events_deferred), (0, 0));
}

#[test]
fn suspended_reset_on_fed_inputs() {
    // M has two event inputs; only input 0 is fed. The resume at 160
    // queues exactly one reset, on input 0.
    let log = Log::new(16);
    let m = id(4);
    let mut d = Description::new();
    d.add(id(GATE), EvNode::gate(Some(SCRIPT_64_160)))
        .add(m, EvNode::sink(&log).with_event_ports(2, 0))
        .connect_sends(m.port(0))
        .connect_output(m.port(0), 0)
        .group(G, id(GATE), [m]);
    let (mut control, mut audio) = ev_engine(ev_config(32));
    control.publish(d, When::Asap).expect("compiles");
    render_calls(&mut audio, &[32; 7], 2);
    assert_eq!(log.take(), vec![reset(160, ResetCause::Suspended)]);
    assert_eq!(control.status().delivery.resets, 1);
}

#[test]
fn waking_event_survives() {
    // The gate opens by a change at 128, seen by the decision at 160. The
    // event at 100 is dropped; the one at 165 comes after the reset.
    let log = Log::new(16);
    let (mut control, mut audio) = ev_engine(ev_config(32));
    control
        .publish(ev_group(EvNode::gate(None), EvNode::sink(&log)), When::Asap)
        .expect("compiles");
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Processing(128))
        .expect("sent");
    control
        .send(id(4), 0, 7, Time::Processing(100))
        .expect("queued");
    control
        .send(id(4), 0, 8, Time::Processing(165))
        .expect("queued");
    render_calls(&mut audio, &[32; 8], 2);
    assert_eq!(
        log.take(),
        vec![reset(160, ResetCause::Suspended), ev(165, 8)]
    );
    assert_eq!(control.status().delivery.events_dropped_suspended, 1);
}

// ===== B8: plan changes =====

#[test]
fn replaced_while_asleep_released_at_once() {
    // With fades of 1,024 frames, an awake ghost would fade for 1,024
    // frames. The member is replaced at 128 while asleep: the ghost is
    // released at once, and its connection reads nothing. The replacement
    // plays 0.5 at full level from 128, in the run the membership change
    // forces.
    let p = Probe::new();
    let mut cfg = config(32);
    cfg.fade_frames = 1_024;
    let (mut control, mut audio) = engine(cfg);
    let plan = |m: TestNode| {
        let mut d = Description::new();
        d.add(id(GATE), TestNode::gate(0.0))
            .add(id(1), m)
            .connect_output(id(1).port(0), 0)
            .group(G, id(GATE), [id(1)]);
        d
    };
    let old = TestNode::dc(1.0, 1).without_insert_fade().with_probe(&p);
    control.publish(plan(old), When::Asap).expect("compiles");
    out0(&mut audio, 4);
    control.collect();
    let new = TestNode::dc(0.5, 1)
        .with_compat(1)
        .without_insert_fade()
        .with_replace_fade(false);
    let info = control.publish(plan(new), When::Asap).expect("compiles");
    assert_eq!(info.fading_nodes, 1, "the compiler still counts the ghost");
    let out = out0(&mut audio, 1);
    assert_bits(&out, &[0.5; 32], "the ghost is not heard");
    assert_eq!(control.collect().states_dropped, 1);
    assert_eq!(p.dropped(), 1);
    assert_eq!(control.group_stats(G).map(|s| s.wakes), Some(1));
    assert_eq!(control.status().group_wakes, 1);
}

#[test]
fn member_leaves_while_suspended() {
    // Members 1 (to output 0) and 2 (to output 1) sleep from 32. At 128,
    // 1 leaves the group: it resumes at 128 and plays on. The changed group
    // runs [128, 160), and the closed gate suspends it again at 160.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    let plan = |members: &[u128]| {
        let mut d = Description::new();
        d.add(id(GATE), TestNode::gate(0.0))
            .add(id(1), member(&res))
            .add(id(2), TestNode::dc(0.5, 1).without_insert_fade())
            .connect_output_with(id(1).port(0), 0, quiet())
            .connect_output_with(id(2).port(0), 1, quiet())
            .group(G, id(GATE), members.iter().map(|&n| id(n)));
        d
    };
    control
        .publish(plan(&[1, 2]), When::Asap)
        .expect("compiles");
    let mut out = [Vec::new(), Vec::new()];
    both(&mut audio, 4, &mut out);
    control.publish(plan(&[2]), When::Asap).expect("compiles");
    both(&mut audio, 2, &mut out);
    assert_bits(
        &out[0],
        &steps(192, &[(0, 1.0), (32, 0.0), (128, 1.0)]),
        "the leaving member plays on",
    );
    assert_bits(
        &out[1],
        &steps(192, &[(0, 0.5), (32, 0.0), (128, 0.5), (160, 0.0)]),
        "the remaining member runs one forced run",
    );
    assert_eq!(res.take(), vec![[128 - 32, 32, 0, 0]]);
    control.collect();
    assert_eq!(control.group_stats(G).map(|s| s.wakes), Some(1));
}

#[test]
fn joining_node_plays_on_without_gap() {
    // Node 2 (to output 0) plays outside the group. Member 1 (to output 1)
    // sleeps from 32. At 128, 2 joins: the group is woken and runs from 128,
    // and the gate, opened by a change at 128, is seen at 160, so 2 never
    // stops.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    let plan = |members: &[u128]| {
        let mut d = Description::new();
        d.add(id(GATE), TestNode::gate(0.0))
            .add(
                id(1),
                TestNode::dc(0.5, 1)
                    .without_insert_fade()
                    .with_resumes(&res),
            )
            .add(id(2), TestNode::dc(1.0, 1).without_insert_fade())
            .connect_output_with(id(2).port(0), 0, quiet())
            .connect_output_with(id(1).port(0), 1, quiet())
            .group(G, id(GATE), members.iter().map(|&n| id(n)));
        d
    };
    control.publish(plan(&[1]), When::Asap).expect("compiles");
    let mut out = [Vec::new(), Vec::new()];
    both(&mut audio, 4, &mut out);
    control
        .publish(plan(&[1, 2]), When::Asap)
        .expect("compiles");
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Processing(128))
        .expect("sent");
    both(&mut audio, 2, &mut out);
    assert_bits(&out[0], &[1.0; 192], "the joining node never stops");
    assert_bits(
        &out[1],
        &steps(192, &[(0, 0.5), (32, 0.0), (128, 0.5)]),
        "the asleep member resumes at the adoption frame",
    );
    assert_eq!(res.take(), vec![[128 - 32, 32, 0, 0]]);
    control.collect();
    assert_eq!(control.group_stats(G).map(|s| s.wakes), Some(1));
    assert_eq!(control.status().group_wakes, 1);
}

#[test]
fn group_vanishes_while_suspended() {
    // The group sleeps from 32. At 128 a plan without the group (and
    // without its gate) runs member 1 live: it resumes at 128.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(one_member(TestNode::gate(0.0), member(&res)), When::Asap)
        .expect("compiles");
    let mut out = out0(&mut audio, 4);
    let mut d = Description::new();
    d.add(id(1), member(&res))
        .connect_output_with(id(1).port(0), 0, quiet());
    control.publish(d, When::Asap).expect("compiles");
    out.extend(out0(&mut audio, 2));
    assert_bits(
        &out,
        &steps(192, &[(0, 1.0), (32, 0.0), (128, 1.0)]),
        "the member resumes when its group vanishes",
    );
    assert_eq!(res.take(), vec![[128 - 32, 32, 0, 0]]);
    control.collect();
    assert_eq!(control.status().group_wakes, 1);
    assert_eq!(control.group_stats(G), None);
}

#[test]
fn wake_param_after_run_resumes_one_run_later() {
    // Under AfterRun, a change at 128 lies in the run [128, 160) and is
    // seen by the decision at 160.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(one_member(TestNode::gate(0.0), member(&res)), When::Asap)
        .expect("compiles");
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Processing(128))
        .expect("sent");
    let out = out0(&mut audio, 6);
    assert_bits(
        &out,
        &steps(192, &[(0, 1.0), (32, 0.0), (160, 1.0)]),
        "resumed one run after the change",
    );
    assert_eq!(res.take(), vec![[160 - 32, 32, 0, 0]]);
}

// ===== B6: counters =====

#[test]
fn counters() {
    // Suspended runs at 64, 96 and 128: 3 runs, 96 frames, no wake.
    let res = Rec::new(8);
    let (mut control, mut audio) = engine(config(32));
    control
        .publish(
            one_member(TestNode::gate_script(SCRIPT_64_160), member(&res)),
            When::Asap,
        )
        .expect("compiles");
    out0(&mut audio, 8);
    control.collect();
    let s = control.group_stats(G).expect("the group exists");
    assert_eq!((s.suspended_runs, s.frames_skipped, s.wakes), (3, 96, 0));
    let st = control.status();
    assert_eq!(
        (st.suspended_runs, st.frames_skipped, st.group_wakes),
        (3, 96, 0)
    );
}
