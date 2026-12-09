//! Steps and ramps, through every kind of time. Each expectation states its
//! arithmetic.

mod common;

use std::sync::Arc;

use common::{EvNode, Log, ev_blocks, ev_config, id, param};
use leyline::{Audio, Change, Config, Control, Description, ParamValue, Time, When};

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
