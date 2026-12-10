//! `TapCrossing::AtAdoption` (design §1.3): growth from the take, waits for
//! growth, refusal of a certain shortfall, and busy retaps.
//!
//! **Growth history.** A grown ring holds the `copy` frames before the
//! frame its growth started, plus everything written since. Under
//! `AtAdoption` that start is the take, the block in which the audio thread
//! takes the plan.

mod common;

use std::sync::Arc;

use common::{
    Rec, TestNode, assert_bits, config, fade_in, fade_out, id, quiet, render, render_blocks,
};
use leyline::{Audio, BusyRetap, CompileError, Config, Control, Description, TapCrossing, When};

/// The fade length of `common::config`.
const F: u64 = 16;

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

fn at_adoption() -> Config {
    let mut c = config(64);
    c.max_delay_frames = 1_024;
    c.tap_crossing = TapCrossing::AtAdoption;
    c
}

/// A ramp, which records its runs, straight to output 0 and through a
/// delay of `delay` frames to output 1. Output 0 is compensated by a line
/// on the ramp's port, at tap `delay`.
fn ramp_rec(delay: u32, runs: &Arc<Rec>) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp().with_runs(runs))
        .add(id(2), TestNode::delay(delay))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(1).port(0), 0)
        .connect_output(id(2).port(0), 1);
    d
}

/// Output 0 at frame `t` across a growth from tap 10 to tap 300 whose
/// retap starts at `effect`, with history from `first_copied` on.
fn growth_expect(t: u64, effect: u64, first_copied: u64) -> f32 {
    let old = (t - 10) as f32;
    let new = if t - 300 >= first_copied {
        (t - 300) as f32
    } else {
        0.0
    };
    if t < effect {
        old
    } else if t < effect + F {
        let k = t - effect;
        fade_out(k, F) * old + fade_in(k, F) * new
    } else {
        new
    }
}

/// Plays `ramp_rec(10)` for 8 blocks, so that frame 512 starts the test.
fn settled(cfg: Config, runs: &Arc<Rec>) -> (Control<TestNode>, Audio<TestNode>) {
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(ramp_rec(10, runs), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 64, 8, 2);
    control.collect();
    assert_eq!(control.status().frame, 512);
    let _ = runs.take();
    (control, audio)
}

#[test]
fn growth_runs_ahead_of_adoption() {
    // The old ring is 128 frames for tap 10; tap 300 needs 512, so the copy
    // is 128 frames, 2 blocks. Taken at 512, grown by 576 + 64, so the
    // plan scheduled at 512 + 192 = 704 is adopted exactly there, and its
    // retap crosses at 704. History starts at 512 - 128 = 384, and the
    // earliest new read, 704 - 300 = 404, is after it.
    let runs = Rec::new(64);
    let (mut control, mut audio) = settled(at_adoption(), &runs);
    let info = control
        .publish(ramp_rec(300, &runs), When::AtFrame(704))
        .expect("compiles");
    assert_eq!((info.grown_lines, info.growth_blocks), (1, 2));
    let out = render_blocks(&mut audio, 64, 6, 2).swap_remove(0);
    let want: Vec<f32> = (512..896).map(|t| growth_expect(t, 704, 384)).collect();
    assert_bits(&out, &want, "the retap crosses at the scheduled frame");
    let got = control.collect();
    assert_eq!(got.last_adopted, Some((info.id, 704)));
    let s = control.status();
    assert_eq!((s.late_adoptions, s.adoptions_waited_for_growth), (0, 0));
    let adopted: Vec<(u64, u64)> = runs.take().iter().map(|w| (w[0], w[2])).collect();
    assert!(
        adopted.contains(&(704, 704)),
        "a run starts at 704: {adopted:?}"
    );
}

#[test]
fn late_adoption_counted() {
    // Asap at 512: taken at 512 with one copy step done; the second step at
    // 576 completes the growth, so the plan is adopted at 576 and the wait
    // is counted. Asap is never late. The new tap reads 576 - 300 = 276
    // first, which is before the history's start at 384, so silence until
    // 684.
    let runs = Rec::new(64);
    let (mut control, mut audio) = settled(at_adoption(), &runs);
    let info = control
        .publish(ramp_rec(300, &runs), When::Asap)
        .expect("compiles");
    let out = render_blocks(&mut audio, 64, 6, 2).swap_remove(0);
    let want: Vec<f32> = (512..896).map(|t| growth_expect(t, 576, 384)).collect();
    assert_bits(&out, &want, "adopted when the growth completed");
    let got = control.collect();
    assert_eq!(got.last_adopted, Some((info.id, 576)));
    let s = control.status();
    assert_eq!(s.adoptions_waited_for_growth, 1);
    assert_eq!(s.late_adoptions, 0, "Asap waits are not late");
    let adopted: Vec<(u64, u64)> = runs.take().iter().map(|w| (w[0], w[2])).collect();
    assert_eq!(&adopted[..2], &[(512, 0), (576, 576)]);
}

#[test]
fn growth_too_slow_is_refused() {
    // 2 growth blocks plus 1 for the take: 3 x 64 = 192 frames from now.
    let runs = Rec::new(64);
    let (mut control, _audio) = settled(at_adoption(), &runs);
    let e = control
        .publish(ramp_rec(300, &runs), When::AtFrame(612))
        .expect_err("refused");
    assert_eq!(
        e.error,
        CompileError::GrowthTooSlow {
            blocks: 2,
            frames_left: 100
        }
    );
    let e = control
        .publish(ramp_rec(300, &runs), When::AtFrame(703))
        .expect_err("refused");
    assert!(matches!(e.error, CompileError::GrowthTooSlow { .. }));
    control
        .publish(ramp_rec(300, &runs), When::AtFrame(704))
        .expect("192 frames are enough");
}

// ===== busy retaps =====

/// Ramp `1` into delay `2` (`d` frames), to output 1, both quiet. With
/// `out0`, the ramp also goes to output 0 with the default fade, at tap
/// `L = d`.
fn tri(d: u32, out0: bool) -> Description<TestNode> {
    let (a, dl) = (id(1), id(2));
    let mut desc = Description::new();
    desc.add(a, TestNode::ramp())
        .add(dl, TestNode::delay(d))
        .connect_with(a.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 1, quiet());
    if out0 {
        desc.connect_output(a.port(0), 0);
    }
    desc
}

/// Output 0 of the deferral session, with fades of 300 frames.
///
/// - Before 200: no connection.
/// - From 200: the fresh connection fades in at tap 10; its line was
///   started at 200, so it reads silence until 210.
/// - The retap to tap 5 is adopted at 400, while the fade-in runs until
///   500: it is deferred to 500 exactly, then crossfades until 800.
fn deferred_expect(t: u64) -> f32 {
    const FADE: u64 = 300;
    match t {
        0..200 => 0.0,
        200..500 => {
            let v = if t >= 210 { (t - 10) as f32 } else { 0.0 };
            fade_in(t - 200, FADE) * v
        }
        500..800 => {
            let k = t - 500;
            fade_out(k, FADE) * (t - 10) as f32 + fade_in(k, FADE) * (t - 5) as f32
        }
        _ => (t - 5) as f32,
    }
}

/// The rendered output 0 so far.
#[derive(Default)]
struct Tape {
    out: Vec<f32>,
    frame: u64,
}

impl Tape {
    fn call(&mut self, audio: &mut Audio<TestNode>, n: usize) {
        let (_, o) = render(audio, n, &[], 2);
        self.out.extend_from_slice(&o[0]);
        self.frame += n as u64;
    }

    fn until(&mut self, audio: &mut Audio<TestNode>, n: usize, end: u64) {
        while self.frame < end {
            self.call(audio, n);
        }
    }
}

fn busy_config(busy: BusyRetap) -> Config {
    let mut c = config(64);
    c.fade_frames = 300;
    c.tap_crossing = TapCrossing::AtAdoption;
    c.busy_retap = busy;
    c
}

#[test]
fn deferred_retap_at_exact_frame() {
    // Calls of 48 start runs at ..., 480, 528; calls of 37 at ..., 481,
    // 518. The deferred crossfade starts at 500, inside a run, either way.
    for cut in [48_usize, 37] {
        let (mut control, mut audio) = engine(busy_config(BusyRetap::Defer));
        control
            .publish(tri(10, false), When::Asap)
            .expect("compiles");
        let mut tape = Tape::default();
        tape.call(&mut audio, cut);
        control
            .publish(tri(10, true), When::AtFrame(200))
            .expect("compiles");
        tape.until(&mut audio, cut, 201);
        control
            .publish(tri(5, true), When::AtFrame(400))
            .expect("compiles");
        tape.until(&mut audio, cut, 900);
        let want: Vec<f32> = (0..900).map(deferred_expect).collect();
        assert_bits(&tape.out[..900], &want, &format!("calls of {cut}"));
        let s = control.status();
        assert_eq!(s.retaps_deferred, 1, "calls of {cut}");
        assert_eq!(s.late_adoptions, 0);
    }
}

#[test]
fn busy_refuse_refuses() {
    // The fade-in runs until 200 + 300 = 500: a retap at 400 is refused,
    // one at 600 is accepted.
    let (mut control, mut audio) = engine(busy_config(BusyRetap::Refuse));
    control
        .publish(tri(10, false), When::Asap)
        .expect("compiles");
    let mut tape = Tape::default();
    tape.call(&mut audio, 48);
    control
        .publish(tri(10, true), When::AtFrame(200))
        .expect("compiles");
    tape.until(&mut audio, 48, 201);
    let e = control
        .publish(tri(5, true), When::AtFrame(400))
        .expect_err("refused");
    assert!(
        matches!(e.error, CompileError::RetapWhileFading { .. }),
        "{:?}",
        e.error
    );
    control
        .publish(tri(5, true), When::AtFrame(600))
        .expect("settled by 600");
    tape.until(&mut audio, 48, 700);
    assert_eq!(control.status().retaps_deferred, 0);
}
