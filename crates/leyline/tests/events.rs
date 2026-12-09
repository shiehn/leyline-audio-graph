//! Events between nodes: merging, compensation, order on one connection
//! across delay changes, rings, pushes, lateness and deferral. Each
//! expectation states its arithmetic.

mod common;

use common::{EvNode, Log, SEQ, SINK, delayed, ev, ev_blocks, ev_config, id, reset};
use leyline::{Audio, Config, Control, Description, ResetCause, Time, When};

fn engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

#[test]
fn inputs_merge_by_frame_then_resets_then_feed_order() {
    let log = Log::new(64);
    let (s1, s2, sink) = (id(4), id(5), id(SINK));
    let (mut control, mut audio) = engine(ev_config(64));
    let mut d = Description::new();
    // The sink's feeds, in description order: s1 (0), control (1), s2 (2).
    d.add(s1, EvNode::relay())
        .add(s2, EvNode::relay())
        .add(sink, EvNode::sink(&log))
        .connect_sends(s1.port(0))
        .connect_sends(s2.port(0))
        .connect_events(s1.port(0), sink.port(0))
        .connect_sends(sink.port(0))
        .connect_events(s2.port(0), sink.port(0))
        .connect_output(sink.port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    let at = Time::Processing(40);
    control.send(s2, 0, 1, at).expect("queued");
    control.send(sink, 0, 2, at).expect("queued");
    control.send(s1, 0, 3, at).expect("queued");
    control
        .send(s1, 0, 4, Time::Processing(10))
        .expect("queued");
    control
        .send(s1, 0, 5, Time::Processing(50))
        .expect("queued");
    control
        .send(s1, 0, 6, Time::Processing(50))
        .expect("queued");
    control.reset_all(at).expect("queued");
    ev_blocks(&mut audio, 64, 2);
    // Frame first (10 before 40 before 50); at 40 the reset first, then
    // feeds 0, 1, 2; at 50 one feed, in push order.
    assert_eq!(
        log.take(),
        vec![
            ev(10, 4),
            reset(40, ResetCause::Seek),
            ev(40, 3),
            ev(40, 2).feed(1),
            ev(40, 1).feed(2),
            ev(50, 5),
            ev(50, 6),
        ]
    );
    // One seek reset per event input: s1, s2 and the sink.
    assert_eq!(control.status().delivery.resets, 3);
}

#[test]
fn an_event_connection_is_delayed_like_audio() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    let info = control
        .publish(delayed(10, EvNode::relay(), &log, true), When::Asap)
        .expect("compiles");
    // t(sink) = max(src 0 + 10, seq 0 + 0) = 10, so seq -> sink gets tap
    // 10 - 0 = 10, through a ring.
    assert_eq!(info.ring_event_connections, 1);
    assert_eq!(control.lead(id(SEQ)), Some(10));
    control
        .send(id(SEQ), 0, 1, Time::Processing(50))
        .expect("queued");
    ev_blocks(&mut audio, 64, 2);
    // Pushed at 50, delivered at 50 + 10 = 60.
    assert_eq!(log.take(), vec![ev(60, 1)]);
}

/// Pushes 1 at 100 under tap 40, then adopts a plan whose tap is `after` at
/// 105, then pushes 2 at 110.
fn shrink(after: u32) -> (Vec<common::Item>, u64, u32) {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(delayed(40, EvNode::relay(), &log, true), When::Asap)
        .expect("compiles");
    control
        .send(id(SEQ), 0, 1, Time::Processing(100))
        .expect("queued");
    control
        .send(id(SEQ), 0, 2, Time::Processing(110))
        .expect("queued");
    ev_blocks(&mut audio, 64, 1);
    let info = control
        .publish(
            delayed(after, EvNode::relay(), &log, true),
            When::AtFrame(105),
        )
        .expect("compiles");
    ev_blocks(&mut audio, 64, 3);
    let held = control.status().delivery.events_held_for_order;
    (log.take(), held, info.ring_event_connections)
}

#[test]
fn one_connection_keeps_its_order_when_its_delay_shrinks() {
    // 1 is pushed at 100 and due at 100 + 40 = 140. The tap becomes 10 at
    // 105. 2 is pushed at 110 and due at 110 + 10 = 120, before 1, so it is
    // held to 140 behind it, and counted once.
    let (got, held, rings) = shrink(10);
    assert_eq!(rings, 1);
    assert_eq!(got, vec![ev(140, 1), ev(140, 2)]);
    assert_eq!(held, 1);
}

#[test]
fn a_draining_connection_keeps_its_order() {
    // As above with the tap going to 0: the ring drains, and 2, due at 110,
    // goes through it behind 1 and is held to 140.
    let (got, held, rings) = shrink(0);
    assert_eq!(rings, 1, "the ring stays while it drains");
    assert_eq!(got, vec![ev(140, 1), ev(140, 2)]);
    assert_eq!(held, 1);
}

#[test]
fn a_ring_is_detached_only_once_empty() {
    let log = Log::new(64);
    let mut cfg = ev_config(16);
    cfg.max_events_per_input = 1;
    let (mut control, mut audio) = engine(cfg);
    let seq = || EvNode::relay().with_copies(4);
    control
        .publish(delayed(40, seq(), &log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 2);
    control.collect();
    // The tap goes 40 -> 0, adopted at 32: the ring drains until
    // 32 + 40 + 16 = 88.
    control
        .publish(delayed(0, seq(), &log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    control.collect();
    ev_blocks(&mut audio, 16, 3);
    control.collect();
    // At 96, one send makes the relay push 10, 11, 12, 13 at 96 into the
    // draining ring. The sink takes one item per run.
    control
        .send(id(SEQ), 0, 1, Time::Processing(96))
        .expect("queued");
    ev_blocks(&mut audio, 16, 1);
    control.collect();
    // Now 112 >= 88: this plan carries a detach, while three items remain.
    let info = control
        .publish(delayed(0, seq(), &log, true), When::Asap)
        .expect("compiles");
    assert_eq!(info.ring_event_connections, 1);
    ev_blocks(&mut audio, 16, 4);
    // 10 at 96; then one per run at 112, 128 and 144, each deferred because
    // its frame 96 was in an earlier run. None is lost.
    assert_eq!(
        log.take(),
        vec![
            ev(96, 10),
            ev(112, 11).deferred(),
            ev(128, 12).deferred(),
            ev(144, 13).deferred(),
        ]
    );
    let d = control.status().delivery;
    assert_eq!((d.events_deferred, d.events_cut_by_edit), (3, 0));
    // The repeated detach applies to the empty ring, which comes back.
    control.collect();
    control
        .publish(delayed(0, seq(), &log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    control.collect();
    assert_eq!(control.status().event_delay_bytes, 0);
}

#[test]
fn a_full_delay_ring_refuses_the_push_and_counts_it() {
    let log = Log::new(16);
    let mut cfg = ev_config(16);
    cfg.delayed_events_per_connection = 2;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(
            delayed(10, EvNode::relay().with_copies(3), &log, true),
            When::Asap,
        )
        .expect("compiles");
    control
        .send(id(SEQ), 0, 1, Time::Processing(1))
        .expect("queued");
    ev_blocks(&mut audio, 16, 2);
    // Three copies at 1 into a ring of 2: the third is refused. The two
    // others arrive at 1 + 10 = 11.
    assert_eq!(log.take(), vec![ev(11, 10), ev(11, 11)]);
    assert_eq!(control.status().pushes.delay_full, 1);
}

/// (frame, code) pushed in one run of 16 frames into a buffer of 4.
const SCRIPT: &[(u32, u32)] = &[(5, 1), (3, 2), (5, 3), (16, 4), (6, 5), (7, 6), (8, 7)];

#[test]
fn refused_pushes_are_counted_and_never_delivered() {
    let log = Log::new(16);
    let mut cfg = ev_config(16);
    cfg.max_events_per_output = 4;
    let (mut control, mut audio) = engine(cfg);
    let (pusher, sink) = (id(6), id(SINK));
    let mut d = Description::new();
    d.add(pusher, EvNode::pusher(SCRIPT))
        .add(sink, EvNode::sink(&log))
        .connect_events(pusher.port(0), sink.port(0))
        .connect_output(sink.port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    ev_blocks(&mut audio, 16, 2);
    // 1 at 5 is taken; 2 at 3 is out of order; 3 at 5 is taken (equal
    // frames are in order); 4 at 16 is out of the 16-frame run; 5 and 6 are
    // taken; 7 finds the 4 places full.
    assert_eq!(log.take(), vec![ev(5, 1), ev(5, 3), ev(6, 5), ev(7, 6)]);
    let p = control.status().pushes;
    assert_eq!(
        (p.out_of_order, p.out_of_run, p.full, p.delay_full),
        (1, 1, 1, 0)
    );
}

#[test]
fn late_and_deferred_items_are_flagged_and_counted_apart() {
    let log = Log::new(16);
    let mut cfg = ev_config(16);
    cfg.max_events_per_input = 2;
    let (mut control, mut audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(SINK), EvNode::sink(&log))
        .connect_sends(id(SINK).port(0))
        .connect_output(id(SINK).port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    for v in 1..=3 {
        control
            .send(id(SINK), 0, v, Time::Processing(5))
            .expect("queued");
    }
    ev_blocks(&mut audio, 16, 1);
    control
        .send(id(SINK), 0, 4, Time::Processing(3))
        .expect("queued");
    ev_blocks(&mut audio, 16, 1);
    // Run 0..16 has room for two of the three due at 5. Run 16..32 takes
    // the late 4 (due at 3, sent after 16) and the deferred 3, both at 16,
    // in frame order 3 before 5.
    assert_eq!(
        log.take(),
        vec![ev(5, 1), ev(5, 2), ev(16, 4).late(), ev(16, 3).deferred(),]
    );
    let d = control.status().delivery;
    assert_eq!((d.events_late, d.events_deferred), (1, 1));
}
