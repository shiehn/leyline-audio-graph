//! Retraction by node, by frame and by scope, and its order with sends.

mod common;

use std::sync::Arc;

use common::{EvNode, Log, ev, ev_blocks, ev_config, id, param};
use leyline::{Audio, Change, Config, Control, Description, Retract, Time, When};

fn engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

const A: u128 = 1;
const B: u128 = 2;

/// Two fed sinks, `A` and `B`, each to the output; leads 0.
fn two(la: &Arc<Log>, lb: &Arc<Log>) -> Description<EvNode> {
    let mut d = Description::new();
    d.add(id(A), EvNode::sink(la).with_params(1))
        .add(id(B), EvNode::sink(lb))
        .connect_sends(id(A).port(0))
        .connect_sends(id(B).port(0))
        .connect_output(id(A).port(0), 0)
        .connect_output(id(B).port(0), 1);
    d
}

fn p(frame: u64) -> Time {
    Time::Processing(frame)
}

#[test]
fn a_retraction_takes_back_one_node_from_a_frame_on() {
    let (la, lb) = (Log::new(16), Log::new(16));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(two(&la, &lb), When::Asap)
        .expect("compiles");
    for (code, frame) in [(1, 10), (2, 20), (3, 30)] {
        control.send(id(A), 0, code, p(frame)).expect("queued");
    }
    control.send(id(B), 0, 4, p(20)).expect("queued");
    control
        .retract(Retract::node(id(A), p(20)))
        .expect("queued");
    ev_blocks(&mut audio, 64, 1);
    // A's 20 and 30 are at or after 20: taken back. 10 stays, and B is
    // another node.
    assert_eq!(la.take(), vec![ev(10, 1)]);
    assert_eq!(lb.take(), vec![ev(20, 4)]);
    let d = control.status().delivery;
    assert_eq!((d.events_retracted, d.events_dropped_gone), (2, 0));
}

#[test]
fn a_retraction_of_all_reaches_every_node() {
    let (la, lb) = (Log::new(16), Log::new(16));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(two(&la, &lb), When::Asap)
        .expect("compiles");
    control.send(id(A), 0, 1, p(10)).expect("queued");
    control.send(id(B), 0, 2, p(20)).expect("queued");
    control.retract(Retract::all(p(15))).expect("queued");
    ev_blocks(&mut audio, 64, 1);
    // 10 < 15 stays; 20 >= 15 goes.
    assert_eq!(la.take(), vec![ev(10, 1)]);
    assert!(lb.take().is_empty());
    assert_eq!(control.status().delivery.events_retracted, 1);
}

#[test]
fn a_retraction_keeps_its_scope() {
    for events in [true, false] {
        let (la, lb) = (Log::new(16), Log::new(16));
        let (mut control, mut audio) = engine(ev_config(64));
        control
            .publish(two(&la, &lb), When::Asap)
            .expect("compiles");
        control
            .set_param(id(A), 0, Change::Step(0.5), p(30))
            .expect("queued");
        control.send(id(A), 0, 5, p(30)).expect("queued");
        let r = Retract::node(id(A), p(0));
        let r = if events {
            r.events_only()
        } else {
            r.params_only()
        };
        control.retract(r).expect("queued");
        ev_blocks(&mut audio, 64, 1);
        let d = control.status().delivery;
        if events {
            assert_eq!(la.take(), vec![param(30, 0, 0.5, 0)]);
            assert_eq!((d.events_retracted, d.params_retracted), (1, 0));
        } else {
            assert_eq!(la.take(), vec![ev(30, 5)]);
            assert_eq!((d.events_retracted, d.params_retracted), (0, 1));
        }
    }
}

#[test]
fn a_retraction_keeps_its_order_with_sends() {
    let (la, lb) = (Log::new(16), Log::new(16));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(two(&la, &lb), When::Asap)
        .expect("compiles");
    control.send(id(A), 0, 1, p(20)).expect("queued");
    control.retract(Retract::node(id(A), p(0))).expect("queued");
    control.send(id(A), 0, 2, p(30)).expect("queued");
    ev_blocks(&mut audio, 64, 1);
    // Only the send made before the retraction is taken back.
    assert_eq!(la.take(), vec![ev(30, 2)]);
    assert_eq!(control.status().delivery.events_retracted, 1);
}

#[test]
fn mixed_kinds_of_time_compare_through_the_lead() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    let (a, fx) = (id(A), id(9));
    let mut d = Description::new();
    d.add(a, EvNode::sink(&log))
        .add(fx, EvNode::fx(64))
        .connect_sends(a.port(0))
        .connect(a.port(0), fx.port(0))
        .connect_output(fx.port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    assert_eq!(control.lead(a), Some(64));
    control.send(a, 0, 1, p(100)).expect("queued");
    control.send(a, 0, 2, p(200)).expect("queued");
    control.send(a, 0, 3, Time::Heard(300)).expect("queued");
    control.send(a, 0, 4, Time::Heard(320)).expect("queued");
    // From heard 280: 1 is heard at 100 + 64 = 164, 2 at 264, both stay;
    // 3 (300) and 4 (320) go.
    control
        .retract(Retract::node(a, Time::Heard(280)))
        .expect("queued");
    // From processing 150: 2 at 200 goes; 1 at 100 stays.
    control.retract(Retract::node(a, p(150))).expect("queued");
    ev_blocks(&mut audio, 64, 6);
    assert_eq!(log.take(), vec![ev(100, 1)]);
    assert_eq!(control.status().delivery.events_retracted, 3);
}
