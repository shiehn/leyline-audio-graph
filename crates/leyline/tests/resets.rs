//! Edit notifications on event inputs, for every cause, and seeks.

mod common;

use std::sync::Arc;

use common::{EvNode, Log, SEQ, SINK, delayed, ev, ev_blocks, ev_config, id, reset};
use leyline::{Audio, Config, Control, Description, ResetCause, Time, When};

fn engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

#[test]
fn a_removed_connection_cuts_its_items_and_resets_its_destination() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(delayed(10, EvNode::relay(), &log, true), When::Asap)
        .expect("compiles");
    control
        .send(id(SEQ), 0, 9, Time::Processing(10))
        .expect("queued");
    // Pushed at 10, due at 10 + 10 = 20: still in the ring at 16.
    ev_blocks(&mut audio, 16, 1);
    control
        .publish(delayed(10, EvNode::relay(), &log, false), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 2);
    // Adopted at 16: the item is cut and the sink told at 16.
    assert_eq!(log.take(), vec![reset(16, ResetCause::FeedChanged)]);
    let d = control.status().delivery;
    assert_eq!((d.events_cut_by_edit, d.resets), (1, 1));
}

fn fed_sink(log: &Arc<Log>, sends: bool) -> Description<EvNode> {
    let mut d = Description::new();
    d.add(id(SINK), EvNode::sink(log))
        .connect_output(id(SINK).port(0), 0);
    if sends {
        d.connect_sends(id(SINK).port(0));
    }
    d
}

#[test]
fn a_removed_control_feed_resets_its_input_and_no_change_resets_nothing() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(fed_sink(&log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    control
        .publish(fed_sink(&log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    assert!(log.take().is_empty(), "the same feeds: no reset");
    control
        .publish(fed_sink(&log, false), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    // Adopted at the third block's start, 2 x 16 = 32.
    assert_eq!(log.take(), vec![reset(32, ResetCause::FeedChanged)]);
}

fn chain(log: &Arc<Log>, compat: u32) -> Description<EvNode> {
    let (seq, sink) = (id(SEQ), id(SINK));
    let mut d = Description::new();
    d.add(seq, EvNode::relay().with_compat(compat))
        .add(sink, EvNode::sink(log))
        .connect_sends(seq.port(0))
        .connect_events(seq.port(0), sink.port(0))
        .connect_output(sink.port(0), 0);
    d
}

#[test]
fn a_replaced_source_resets_its_destination() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(chain(&log, 0), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    control
        .publish(chain(&log, 1), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    // The incompatible relay is a new source: the sink is told at 16.
    assert_eq!(log.take(), vec![reset(16, ResetCause::FeedChanged)]);
}

fn pair(log: &Arc<Log>, reversed: bool) -> Description<EvNode> {
    let (s1, s2, sink) = (id(4), id(5), id(SINK));
    let mut d = Description::new();
    d.add(s1, EvNode::relay())
        .add(s2, EvNode::relay())
        .add(sink, EvNode::sink(log))
        .connect_output(sink.port(0), 0);
    if reversed {
        d.connect_events(s2.port(0), sink.port(0))
            .connect_events(s1.port(0), sink.port(0));
    } else {
        d.connect_events(s1.port(0), sink.port(0))
            .connect_events(s2.port(0), sink.port(0));
    }
    d
}

#[test]
fn reordered_feeds_reset_their_input() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(pair(&log, false), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    control
        .publish(pair(&log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    // The same connections, in the other order: feed numbers changed at 16.
    assert_eq!(log.take(), vec![reset(16, ResetCause::FeedChanged)]);
    control
        .publish(pair(&log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    assert!(log.take().is_empty(), "republished unchanged");
}

#[test]
fn a_removed_node_is_told_it_is_leaving() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(fed_sink(&log, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    let info = control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    assert_eq!(info.fading_nodes, 1);
    ev_blocks(&mut audio, 16, 2);
    // The ghost's input hears Leaving at the adoption frame 16.
    assert_eq!(log.take(), vec![reset(16, ResetCause::Leaving)]);
}

#[test]
fn an_incompatible_replacement_tells_only_the_old_instance() {
    let (old, new) = (Log::new(16), Log::new(16));
    let (mut control, mut audio) = engine(ev_config(16));
    control
        .publish(fed_sink(&old, true), When::Asap)
        .expect("compiles");
    ev_blocks(&mut audio, 16, 1);
    let mut d = Description::new();
    d.add(id(SINK), EvNode::sink(&new).with_compat(1))
        .connect_sends(id(SINK).port(0))
        .connect_output(id(SINK).port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    ev_blocks(&mut audio, 16, 2);
    assert_eq!(old.take(), vec![reset(16, ResetCause::Leaving)]);
    assert!(
        new.take().is_empty(),
        "nothing came through the new one yet"
    );
}

/// `a -> fx (32) -> b -> out`, both sinks fed by control. Leads: L = 32,
/// a: 32 - 0 = 32, b: 32 - 32 = 0.
fn aligned(la: &Arc<Log>, lb: &Arc<Log>) -> Description<EvNode> {
    let (a, fx, b) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(a, EvNode::sink(la))
        .add(fx, EvNode::fx(32))
        .add(b, EvNode::sink(lb).with_audio_in())
        .connect(a.port(0), fx.port(0))
        .connect(fx.port(0), b.port(0))
        .connect_output(b.port(0), 0)
        .connect_sends(a.port(0))
        .connect_sends(b.port(0));
    d
}

#[test]
fn a_heard_seek_reaches_each_node_at_its_lead() {
    let (la, lb) = (Log::new(16), Log::new(16));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(aligned(&la, &lb), When::Asap)
        .expect("compiles");
    assert_eq!(control.lead(id(1)), Some(32));
    assert_eq!(control.lead(id(3)), Some(0));
    control.reset_all(Time::Heard(100)).expect("queued");
    ev_blocks(&mut audio, 64, 3);
    // a: 100 - 32 = 68; b: 100 - 0 = 100.
    assert_eq!(la.take(), vec![reset(68, ResetCause::Seek)]);
    assert_eq!(lb.take(), vec![reset(100, ResetCause::Seek)]);
    assert_eq!(control.status().delivery.resets, 2);
}

#[test]
fn a_seek_takes_back_then_resets() {
    let (la, lb) = (Log::new(16), Log::new(16));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(aligned(&la, &lb), When::Asap)
        .expect("compiles");
    control.send(id(1), 0, 7, Time::Heard(150)).expect("queued");
    control.seek(Time::Heard(100)).expect("queued");
    control.send(id(1), 0, 8, Time::Heard(120)).expect("queued");
    ev_blocks(&mut audio, 64, 4);
    // 7 (heard 150 >= 100) is taken back; the reset comes at
    // 100 - 32 = 68; 8, sent after the seek, arrives at 120 - 32 = 88.
    assert_eq!(la.take(), vec![reset(68, ResetCause::Seek), ev(88, 8)]);
    assert_eq!(control.status().delivery.events_retracted, 1);
}
