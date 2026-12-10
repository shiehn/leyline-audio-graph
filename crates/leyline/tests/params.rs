//! Steps and ramps, through every kind of time, and when changes become
//! visible through `param()` under both `ParamVisibility` values. Each
//! expectation states its arithmetic.

mod common;

use std::sync::Arc;

use common::{
    EvNode, Log, Rec, TestNode, assert_bits, config, ev_blocks, ev_config, id, param, quiet,
    render_calls, steps,
};
use leyline::{
    Audio, Change, Config, Control, Description, GroupId, ParamValue, ParamVisibility, Time, When,
};

fn engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

const N: u128 = 1;

/// Node `N` with `params` parameters, logged, to the output, lead 0.
fn alone(log: &Arc<Log>, params: u16) -> Description<EvNode> {
    let mut d = Description::new();
    d.add(id(N), EvNode::sink(log).with_params(params))
        .connect_output(id(N).port(0), 0);
    d
}

#[test]
fn steps_and_ramps_keep_their_target_and_length() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(alone(&log, 2), When::Asap)
        .expect("compiles");
    let ramp = Change::Ramp {
        to: 1.0,
        frames: 48,
    };
    control
        .set_param(id(N), 0, ramp, Time::Processing(20))
        .expect("queued");
    control
        .set_param(id(N), 1, Change::Step(0.5), Time::Processing(40))
        .expect("queued");
    ev_blocks(&mut audio, 64, 2);
    assert_eq!(
        log.take(),
        vec![param(20, 0, 1.0, 48), param(40, 1, 0.5, 0)]
    );
    // The second run reads parameter 0's last change: to 1.0 over 48
    // frames, from engine frame 0 + 20.
    assert_eq!(
        log.value(),
        ParamValue {
            target: 1.0,
            ramp_frames: 48,
            since: 20
        }
    );
}

#[test]
fn changes_use_every_kind_of_time() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    let (n, fx) = (id(N), id(9));
    let mut d = Description::new();
    d.add(n, EvNode::sink(&log).with_params(1))
        .add(fx, EvNode::fx(64))
        .connect(n.port(0), fx.port(0))
        .connect_output(fx.port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    // lead = 64 - 0 = 64.
    assert_eq!(control.lead(n), Some(64));
    let ramp = |to, frames| Change::Ramp { to, frames };
    control
        .set_param(n, 0, ramp(1.0, 16), Time::Heard(1_000))
        .expect("queued");
    control
        .set_param(n, 0, ramp(0.5, 8), Time::Processing(500))
        .expect("queued");
    ev_blocks(&mut audio, 64, 2);
    control
        .set_param(n, 0, ramp(0.25, 4), Time::Now)
        .expect("queued");
    control
        .set_param(n, 0, Change::Step(0.75), Time::NowPlus(5))
        .expect("queued");
    ev_blocks(&mut audio, 64, 14);
    // Now: the next block at 2 x 64 = 128; NowPlus(5): 133; processing 500;
    // heard 1000 - 64 = 936.
    assert_eq!(
        log.take(),
        vec![
            param(128, 0, 0.25, 4),
            param(133, 0, 0.75, 0),
            param(500, 0, 0.5, 8),
            param(936, 0, 1.0, 16),
        ]
    );
}

#[test]
fn a_late_change_is_delivered_flagged_and_counted() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(alone(&log, 1), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    control
        .set_param(id(N), 0, Change::Step(0.5), Time::Processing(3))
        .expect("queued");
    ev_blocks(&mut audio, 16, 1);
    // Due at 3, collected at 16: late at 16.
    assert_eq!(log.take(), vec![param(16, 0, 0.5, 0).late()]);
    let d = control.status().delivery;
    assert_eq!((d.params_late, d.params_deferred), (1, 0));
}

#[test]
fn changes_beyond_the_room_are_deferred_not_late() {
    let log = Log::new(16);
    let mut cfg = ev_config(16);
    cfg.max_events_per_input = 2;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(alone(&log, 1), When::Asap)
        .expect("compiles");
    for v in [1.0, 2.0, 3.0] {
        control
            .set_param(id(N), 0, Change::Step(v), Time::Processing(5))
            .expect("queued");
    }
    ev_blocks(&mut audio, 16, 2);
    // Two fit the run 0..16; the third goes to 16, deferred.
    assert_eq!(
        log.take(),
        vec![
            param(5, 0, 1.0, 0),
            param(5, 0, 2.0, 0),
            param(16, 0, 3.0, 0).deferred(),
        ]
    );
    let d = control.status().delivery;
    assert_eq!((d.params_late, d.params_deferred), (0, 1));
}

#[test]
fn a_change_whose_index_vanished_is_dropped_at_adoption() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(alone(&log, 2), When::Asap)
        .expect("compiles");
    control
        .set_param(id(N), 1, Change::Step(9.0), Time::Processing(500))
        .expect("queued");
    ev_blocks(&mut audio, 64, 1);
    // The same instance, now with one parameter: index 1 no longer exists.
    control
        .publish(alone(&log, 1), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 64, 10);
    assert!(log.take().is_empty(), "never delivered");
    assert_eq!(control.status().delivery.params_dropped_gone, 1);
}

// ===== parameter visibility (change 2) =====

fn visibility(mode: ParamVisibility, block: u32) -> Config {
    let mut c = ev_config(block);
    c.param_visibility = mode;
    c
}

const MODES: [ParamVisibility; 2] = [ParamVisibility::AfterRun, ParamVisibility::FromRunStart];

#[test]
fn from_run_start_wakes_in_the_same_block() {
    // The closed gate suspends its group at 32 (the group is new, so it
    // runs [0, 32)). A change opening the gate at 128, a run start:
    // - under FromRunStart it is applied before the decision at 128, so the
    //   member resumes at 128;
    // - under AfterRun it is seen by the decision at 160.
    const G: GroupId = GroupId(5);
    for (mode, resume) in [
        (ParamVisibility::FromRunStart, 128_u64),
        (ParamVisibility::AfterRun, 160),
    ] {
        let res = Rec::new(8);
        let mut cfg = config(32);
        cfg.param_visibility = mode;
        let (mut control, mut audio) =
            leyline::new::<TestNode>(cfg).expect("a valid config");
        let mut d = Description::new();
        d.add(id(10), TestNode::gate(0.0))
            .add(
                id(1),
                TestNode::dc(1.0, 1).without_insert_fade().with_resumes(&res),
            )
            .connect_output_with(id(1).port(0), 0, quiet())
            .group(G, id(10), [id(1)]);
        control.publish(d, When::Asap).expect("compiles");
        control
            .set_param(id(10), 0, Change::Step(1.0), Time::Processing(128))
            .expect("sent");
        let out = render_calls(&mut audio, &[32; 7], 2).swap_remove(0);
        assert_bits(
            &out,
            &steps(224, &[(0, 1.0), (32, 0.0), (resume, 1.0)]),
            &format!("{mode:?}"),
        );
        assert_eq!(res.take(), vec![[resume - 32, 32, 0, 0]], "{mode:?}");
    }
}

#[test]
fn param_events_identical_in_both_modes() {
    // A step at 64, a run start, and a ramp at 70, inside the run: both
    // modes deliver exactly the same events.
    for mode in MODES {
        let log = Log::new(16);
        let (mut control, mut audio) = engine(visibility(mode, 32));
        control
            .publish(alone(&log, 1), When::Asap)
            .expect("compiles");
        control
            .set_param(id(N), 0, Change::Step(0.5), Time::Processing(64))
            .expect("queued");
        let ramp = Change::Ramp {
            to: 1.0,
            frames: 8,
        };
        control
            .set_param(id(N), 0, ramp, Time::Processing(70))
            .expect("queued");
        ev_blocks(&mut audio, 32, 4);
        assert_eq!(
            log.take(),
            vec![param(64, 0, 0.5, 0), param(70, 0, 1.0, 8)],
            "{mode:?}"
        );
    }
}

#[test]
fn param_lag_after_run() {
    // param(0) at each run start, with a step to 0.5 at 64 (a run start)
    // and a step to 0.25 at 80 (inside the run [64, 96)):
    // - AfterRun: the run at 64 still reads 0; the run at 96 reads 0.25,
    //   the last change before 96;
    // - FromRunStart: the run at 64 already reads 0.5; the run at 96
    //   reads 0.25.
    for (mode, at64) in [
        (ParamVisibility::AfterRun, 0.0_f64),
        (ParamVisibility::FromRunStart, 0.5),
    ] {
        let (log, runs) = (Log::new(16), Rec::new(16));
        let (mut control, mut audio) = engine(visibility(mode, 32));
        let mut d = Description::new();
        d.add(id(N), EvNode::sink(&log).with_params(1).with_runs(&runs))
            .connect_output(id(N).port(0), 0);
        control.publish(d, When::Asap).expect("compiles");
        control
            .set_param(id(N), 0, Change::Step(0.5), Time::Processing(64))
            .expect("queued");
        control
            .set_param(id(N), 0, Change::Step(0.25), Time::Processing(80))
            .expect("queued");
        ev_blocks(&mut audio, 32, 5);
        let seen: Vec<(u64, f64)> = runs
            .take()
            .iter()
            .map(|w| (w[0], f64::from_bits(w[3])))
            .collect();
        assert_eq!(
            seen,
            vec![(0, 0.0), (32, 0.0), (64, at64), (96, 0.25), (128, 0.25)],
            "{mode:?}"
        );
    }
}
