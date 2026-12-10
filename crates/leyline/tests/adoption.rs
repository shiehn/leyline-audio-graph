//! `Process::adopted_at` and `GateContext::adopted_at` (change 1): the frame
//! the running plan actually took over, which is the frame its first run
//! started. It is checked at a scheduled adoption inside a block, a late
//! one, an `Asap` one, and one that waited for growth under
//! `TapCrossing::AtAdoption`. Every op of a plan, ghosts included, sees the
//! same value, and so does the gate.

mod common;

use std::sync::Arc;

use common::{Rec, TestNode, config, id, quiet, render_blocks};
use leyline::{Audio, Config, Control, Description, GroupId, TapCrossing, When};

const G: GroupId = GroupId(3);
const GATE: u128 = 10;

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// The open gate (recording decisions) and member 1 (recording runs) to
/// output 0, in group `G`. With `runs3`, node 3 (recording runs) goes to
/// output 1 with the default fade.
fn plan(dec: &Arc<Rec>, runs1: &Arc<Rec>, runs3: Option<&Arc<Rec>>) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate(1.0).with_decisions(dec))
        .add(id(1), TestNode::dc(1.0, 1).with_runs(runs1))
        .connect_output_with(id(1).port(0), 0, quiet())
        .group(G, id(GATE), [id(1)]);
    if let Some(r) = runs3 {
        d.add(id(3), TestNode::dc(0.5, 1).with_runs(r))
            .connect_output(id(3).port(0), 1);
    }
    d
}

/// `(frame, frames, adopted_at)` of each recorded run.
fn runs_of(rec: &Rec) -> Vec<(u64, u64, u64)> {
    rec.take().iter().map(|w| (w[0], w[1], w[2])).collect()
}

/// `(frame, adopted_at)` of each recorded decision.
fn decisions_of(rec: &Rec) -> Vec<(u64, u64)> {
    rec.take().iter().map(|w| (w[0], w[3])).collect()
}

#[test]
fn adopted_at_is_the_first_run_frame() {
    let (dec, runs1, runs3) = (Rec::new(64), Rec::new(64), Rec::new(64));
    let (mut control, mut audio) = engine(config(64));
    control
        .publish(plan(&dec, &runs1, Some(&runs3)), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 64, 2, 2);

    // Scheduled at 165, inside the block [128, 192). Node 3 leaves and
    // fades out as a ghost of the new plan.
    let info = control
        .publish(plan(&dec, &runs1, None), When::AtFrame(165))
        .expect("compiles");
    render_blocks(&mut audio, 64, 2, 2);
    assert_eq!(
        runs_of(&runs1),
        vec![
            (0, 64, 0),
            (64, 64, 0),
            (128, 37, 0),
            (165, 27, 165),
            (192, 64, 165)
        ]
    );
    let ghost = runs_of(&runs3);
    assert!(ghost.iter().any(|r| r.0 >= 165), "the ghost ran: {ghost:?}");
    for r in &ghost {
        let want = if r.0 >= 165 { 165 } else { 0 };
        assert_eq!(r.2, want, "the ghost's run at {}", r.0);
    }
    // The group's members are unchanged, so it is decided at 165 too.
    assert_eq!(
        decisions_of(&dec),
        vec![(64, 0), (128, 0), (165, 165), (192, 165)]
    );
    assert_eq!(control.collect().last_adopted, Some((info.id, 165)));

    // Late: frame 10 has passed, so it takes over at the block start 256.
    let info = control
        .publish(plan(&dec, &runs1, None), When::AtFrame(10))
        .expect("compiles");
    render_blocks(&mut audio, 64, 1, 2);
    assert_eq!(runs_of(&runs1), vec![(256, 64, 256)]);
    assert_eq!(decisions_of(&dec), vec![(256, 256)]);
    assert_eq!(control.collect().last_adopted, Some((info.id, 256)));
    let s = control.status();
    assert_eq!((s.late_adoptions, s.late_frames), (1, 256 - 10));

    // Asap: the next block start, 320.
    let info = control
        .publish(plan(&dec, &runs1, None), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 64, 1, 2);
    assert_eq!(runs_of(&runs1), vec![(320, 64, 320)]);
    assert_eq!(decisions_of(&dec), vec![(320, 320)]);
    assert_eq!(control.collect().last_adopted, Some((info.id, 320)));
}

/// A ramp (recording runs) to output 0, and through a delay of `delay`
/// frames to output 1.
fn growing(delay: u32, runs: &Arc<Rec>) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp().with_runs(runs))
        .add(id(2), TestNode::delay(delay))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(1).port(0), 0)
        .connect_output(id(2).port(0), 1);
    d
}

#[test]
fn adopted_at_after_a_growth_wait() {
    // Under AtAdoption, an Asap plan taken at 512 whose growth takes two
    // blocks is adopted at 576: its first run starts there, and every op
    // sees 576.
    let mut cfg = config(64);
    cfg.max_delay_frames = 1_024;
    cfg.tap_crossing = TapCrossing::AtAdoption;
    let runs = Rec::new(64);
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(growing(10, &runs), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 64, 8, 2);
    control.collect();
    let _ = runs.take();
    let info = control
        .publish(growing(300, &runs), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 64, 3, 2);
    assert_eq!(
        runs_of(&runs),
        vec![(512, 64, 0), (576, 64, 576), (640, 64, 576)]
    );
    assert_eq!(control.collect().last_adopted, Some((info.id, 576)));
    assert_eq!(control.status().adoptions_waited_for_growth, 1);
}
