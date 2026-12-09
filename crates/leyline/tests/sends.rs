//! Hand-computed delivery frames of timed sends.
//!
//! Notation: `L` is the graph's total latency, `t(v)` a node's input arrival
//! time, and `lead(v) = L - t(v)` for a node that reaches an output (0
//! otherwise). Heard frame `h` reaches `v` at processing frame `h - lead(v)`.
//! Each expectation states its arithmetic.

mod common;

use std::sync::Arc;

use common::{EvNode, Item, Log, ev, ev_blocks, ev_config, id, reset};
use leyline::{Audio, Config, Control, Description, ResetCause, Time, When};

fn engine(cfg: Config) -> (Control<EvNode>, Audio<EvNode>) {
    leyline::new::<EvNode>(cfg).expect("a valid config")
}

const SEQ: u128 = 1;
const SYNTH: u128 = 2;
const FX: u128 = 3;
const VERB: u128 = 4;

/// The design's worked example: `seq -> synth -> fx (64) -> out`, and with
/// `verb`, `verb (32)` inserted after `fx`. Control feeds the sequencer.
fn song(seq: &Arc<Log>, synth: &Arc<Log>, verb: bool) -> Description<EvNode> {
    let mut d = Description::new();
    d.add(id(SEQ), EvNode::relay().logged(seq))
        .add(id(SYNTH), EvNode::sink(synth))
        .add(id(FX), EvNode::fx(64))
        .connect_sends(id(SEQ).port(0))
        .connect_events(id(SEQ).port(0), id(SYNTH).port(0))
        .connect(id(SYNTH).port(0), id(FX).port(0));
    if verb {
        d.add(id(VERB), EvNode::fx(32))
            .connect(id(FX).port(0), id(VERB).port(0))
            .connect_output(id(VERB).port(0), 0);
    } else {
        d.connect_output(id(FX).port(0), 0);
    }
    d
}

#[test]
fn heard_sends_reach_a_node_at_the_heard_frame_minus_its_lead() {
    let (seq, synth) = (Log::new(64), Log::new(64));
    let (mut control, mut audio) = engine(ev_config(64));
    let info = control
        .publish(song(&seq, &synth, false), When::Asap)
        .expect("compiles");
    // L = 64 (fx). t(seq) = t(synth) = 0, so both leads are 64 - 0 = 64.
    assert_eq!(info.latency, 64);
    assert_eq!(control.lead(id(SEQ)), Some(64));
    assert_eq!(control.lead(id(SYNTH)), Some(64));
    control
        .send(id(SEQ), 0, 1, Time::Heard(1_000))
        .expect("queued");
    ev_blocks(&mut audio, 64, 20);
    // 1000 - 64 = 936 at the sequencer, and through an undelayed connection
    // at the same frame at the synth.
    assert_eq!(seq.take(), vec![ev(936, 1)]);
    assert_eq!(synth.take(), vec![ev(936, 1)]);
    assert_eq!(control.status().delivery.events_late, 0);
}

#[test]
fn processing_sends_ignore_the_lead() {
    let (seq, synth) = (Log::new(64), Log::new(64));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(song(&seq, &synth, false), When::Asap)
        .expect("compiles");
    control
        .send(id(SEQ), 0, 2, Time::Processing(500))
        .expect("queued");
    ev_blocks(&mut audio, 64, 10);
    // A processing frame is used as it is: 500, whatever the lead of 64.
    assert_eq!(seq.take(), vec![ev(500, 2)]);
    assert_eq!(synth.take(), vec![ev(500, 2)]);
}

/// The worked example, with `verb` inserted by a plan adopted at `adopt`,
/// after a note was sent at heard frame 1000. Returns what the sequencer and
/// the synth saw, and the late count.
fn edit_at(adopt: u64) -> (Vec<Item>, Vec<Item>, u64) {
    let (seq, synth) = (Log::new(64), Log::new(64));
    let (mut control, mut audio) = engine(ev_config(64));
    control
        .publish(song(&seq, &synth, false), When::Asap)
        .expect("compiles");
    control
        .send(id(SEQ), 0, 1, Time::Heard(1_000))
        .expect("queued");
    // Frames 0 .. 896. With lead 64 the note is due at 936, so nothing yet.
    ev_blocks(&mut audio, 64, 14);
    control.collect();
    assert!(seq.take().is_empty());
    let info = control
        .publish(song(&seq, &synth, true), When::AtFrame(adopt))
        .expect("compiles");
    // L = 64 + 32 = 96, so the sequencer's lead becomes 96 - 0 = 96.
    assert_eq!(info.latency, 96);
    assert_eq!(control.lead(id(SEQ)), Some(96));
    ev_blocks(&mut audio, 64, 3);
    let late = control.status().delivery.events_late;
    (seq.take(), synth.take(), late)
}

#[test]
fn heard_sends_convert_with_the_lead_of_the_plan_running_at_delivery() {
    // Adopted at 900: the old plan's frame, 1000 - 64 = 936, has not come
    // by 900, and the new one, 1000 - 96 = 904, is still ahead: delivered
    // at 904, on time.
    let (seq, synth, late) = edit_at(900);
    assert_eq!(seq, vec![ev(904, 1)]);
    assert_eq!(synth, vec![ev(904, 1)]);
    assert_eq!(late, 0);

    // Adopted at 920: the old frame 936 is not before 920, so the old plan
    // never delivers it; the new frame 904 is before 920, so it is late at
    // 920, the first frame of the new plan's first run, flagged and
    // counted. Pushed items carry no flag, so the synth sees it unflagged.
    let (seq, synth, late) = edit_at(920);
    assert_eq!(seq, vec![ev(920, 1).late()]);
    assert_eq!(synth, vec![ev(920, 1)]);
    assert_eq!(late, 1);
}

#[test]
fn a_node_that_reaches_no_output_has_no_lead() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    let mut d = Description::new();
    d.add(id(10), EvNode::src(64))
        .connect_output(id(10).port(0), 0)
        .add(id(SEQ), EvNode::relay().logged(&log))
        .connect_sends(id(SEQ).port(0));
    let info = control.publish(d, When::Asap).expect("compiles");
    // L = 64 from the source, whose lead is 64 - 0 = 64. The relay reaches
    // no output, so its lead is 0, not 64.
    assert_eq!(info.max_lead, 64);
    assert_eq!(control.lead(id(SEQ)), Some(0));
    control
        .send(id(SEQ), 0, 3, Time::Heard(300))
        .expect("queued");
    ev_blocks(&mut audio, 64, 8);
    // 300 - 0 = 300.
    assert_eq!(log.take(), vec![ev(300, 3)]);
}

#[test]
fn a_fixed_latency_sets_the_lead() {
    let log = Log::new(16);
    let mut cfg = ev_config(64);
    cfg.fixed_latency = Some(100);
    let (mut control, mut audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(SYNTH), EvNode::sink(&log))
        .connect_sends(id(SYNTH).port(0))
        .connect_output(id(SYNTH).port(0), 0);
    let info = control.publish(d, When::Asap).expect("compiles");
    // L is padded to 100, and t(synth) = 0: lead 100 - 0 = 100.
    assert_eq!(info.latency, 100);
    assert_eq!(control.lead(id(SYNTH)), Some(100));
    control
        .send(id(SYNTH), 0, 4, Time::Heard(500))
        .expect("queued");
    ev_blocks(&mut audio, 64, 10);
    // 500 - 100 = 400.
    assert_eq!(log.take(), vec![ev(400, 4)]);
}

#[test]
fn now_and_now_plus_count_from_the_next_block() {
    let log = Log::new(16);
    let (mut control, mut audio) = engine(ev_config(64));
    let mut d = Description::new();
    d.add(id(SYNTH), EvNode::sink(&log))
        .connect_sends(id(SYNTH).port(0))
        .connect_output(id(SYNTH).port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    ev_blocks(&mut audio, 64, 2);
    control.send(id(SYNTH), 0, 1, Time::Now).expect("queued");
    control
        .send(id(SYNTH), 0, 2, Time::NowPlus(10))
        .expect("queued");
    ev_blocks(&mut audio, 64, 2);
    // The next block starts at 2 x 64 = 128: Now is 128, NowPlus(10) is 138.
    assert_eq!(log.take(), vec![ev(128, 1), ev(138, 2)]);
    assert_eq!(control.status().delivery.events_late, 0);
}

#[test]
fn a_send_never_reaches_a_later_instance_in_the_same_place() {
    let log = Log::new(64);
    let (mut control, mut audio) = engine(ev_config(64));
    let (a, x) = (id(10), id(11));
    let base = || {
        let mut d = Description::new();
        d.add(a, EvNode::src(0)).connect_output(a.port(0), 0);
        d
    };
    let with_x = || {
        let mut d = base();
        d.add(x, EvNode::sink(&log)).connect_sends(x.port(0));
        d
    };
    control.publish(base(), When::Asap).expect("compiles");
    ev_blocks(&mut audio, 64, 1);
    control.collect();
    // Plan P adds X, but waits.
    control
        .publish(with_x(), When::AtFrame(1 << 40))
        .expect("compiles");
    control
        .send(x, 0, 1, Time::Processing(1_000))
        .expect("queued for P's instance of X");
    // The runner takes P as its scheduled plan, and keeps the send for it.
    ev_blocks(&mut audio, 64, 1);
    // Plan Q, without X, replaces P before P ever runs.
    control
        .publish(base(), When::AtFrame(1 << 40))
        .expect("compiles");
    ev_blocks(&mut audio, 64, 1);
    // P comes back and its slot for X is free again.
    control.collect();
    // Plan R adds a fresh X, which takes the slot just freed.
    let at = control.status().frame + 8;
    control
        .publish(with_x(), When::AtFrame(at))
        .expect("compiles");
    ev_blocks(&mut audio, 64, 16);
    // The send was for P's instance: R's X never sees it, and it was
    // dropped and counted at R's adoption.
    assert!(log.take().is_empty());
    assert_eq!(control.status().delivery.events_dropped_gone, 1);
}

#[test]
fn a_send_to_a_node_that_became_a_ghost_is_dropped_and_counted() {
    let log = Log::new(64);
    let mut cfg = ev_config(64);
    cfg.fade_frames = 1_024;
    let (mut control, mut audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(SYNTH), EvNode::sink(&log))
        .connect_sends(id(SYNTH).port(0))
        .connect_output(id(SYNTH).port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    control
        .send(id(SYNTH), 0, 1, Time::Processing(500))
        .expect("queued");
    ev_blocks(&mut audio, 64, 1);
    let info = control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    assert_eq!(info.fading_nodes, 1);
    // The ghost fades out over 1024 frames from 64, so it still runs at 500,
    // but it never receives the send: only its Leaving reset, at the
    // adoption frame 64.
    ev_blocks(&mut audio, 64, 12);
    assert_eq!(log.take(), vec![reset(64, ResetCause::Leaving)]);
    assert_eq!(control.status().delivery.events_dropped_gone, 1);
}
