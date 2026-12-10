//! `Config::fresh_line` (design §1.8 and addition 1): what a connection
//! reads when its tap grows on a line without enough history.
//!
//! The read model (§1.6): each read contributes
//! `(level(t - o) × cross(t)) × x(t - k)`, in f32, in that order, with no
//! unity gain multiplied in; `o` is 0 under `AtRead` and the read's tap
//! under `AtSource`. The expectations below use `common::read_gain` and
//! `common::read` for exactly that.

mod common;

use common::{
    TestNode, align_switch, assert_bits, config, fade_in, fade_out, id, quiet, read, read_gain,
    render_calls,
};
use leyline::{Audio, Config, Control, Description, FadePlacement, FreshLine, When};

/// The fade length of `common::config`.
const F: u64 = 16;
/// The tap of the fresh connections.
const D: u64 = 10;

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// The level gain of a fade-in from frame 0 at source frame `u`, or unity.
fn level(fade: bool, u: u64) -> Option<f32> {
    (fade && u < F).then(|| fade_in(u, F))
}

/// Ramp `1` into delay `2` (10 frames) to output 1, quiet; the ramp also
/// goes to output 0 at tap 10, fading in or not.
fn fill_plan(fade: bool) -> Description<TestNode> {
    let (a, dl) = (id(1), id(2));
    let mut d = Description::new();
    d.add(a, TestNode::ramp())
        .add(dl, TestNode::delay(10))
        .connect_with(a.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 1, quiet());
    if fade {
        d.connect_output(a.port(0), 0);
    } else {
        d.connect_output_with(a.port(0), 0, quiet());
    }
    d
}

/// Output 0 of `fill_plan` under `DirectUntilFilled`, adopted at 0.
///
/// - Before the fill frame 0 + 10: the undelayed ramp.
/// - From 10: the fill crossfade from tap 0 to tap 10 over 16 frames.
/// - From 26: tap 10.
///
/// A fade-in multiplies each read; under `AtSource` the tap-10 read sees
/// the level ramp 10 frames late.
fn fill_expect(t: u64, fade: bool, source: bool) -> f32 {
    let x = |s: u64| s as f32;
    let off = if source { D } else { 0 };
    if t < D {
        return read(level(fade, t), x(t));
    }
    let k = t - D;
    if k < F {
        let direct = read(read_gain(level(fade, t), Some(fade_out(k, F))), x(t));
        let line = read(
            read_gain(level(fade, t - off), Some(fade_in(k, F))),
            x(t - D),
        );
        return direct + line;
    }
    read(level(fade, t - off), x(t - D))
}

#[test]
fn direct_until_filled_sample_by_sample() {
    let cases = [
        (false, FadePlacement::AtRead),
        (true, FadePlacement::AtRead),
        (true, FadePlacement::AtSource),
    ];
    // The fill frame 10 falls inside a run under both cuts.
    let cuts: [&[usize]; 2] = [&[8; 8], &[3, 9, 5, 13, 2, 8, 24]];
    for (fade, placement) in cases {
        for cut in cuts {
            let mut cfg = config(8);
            cfg.fresh_line = FreshLine::DirectUntilFilled;
            cfg.fade_placement = placement;
            let (mut control, mut audio) = engine(cfg);
            control
                .publish(fill_plan(fade), When::Asap)
                .expect("compiles");
            let out = render_calls(&mut audio, cut, 2).swap_remove(0);
            let source = placement == FadePlacement::AtSource;
            let want: Vec<f32> = (0..64).map(|t| fill_expect(t, fade, source)).collect();
            let what = format!("fade {fade}, {placement:?}, cuts {cut:?}");
            assert_bits(&out, &want, &what);
            assert_eq!(control.status().fill_crossfades, 1, "{what}");
        }
    }
}

#[test]
fn direct_unless_fading_in_per_edge() {
    // Into gain B (4), in summation order:
    // 1. delay D (2, 10 frames) of ramp A (1), quiet, tap 0;
    // 2. ramp A, fading in, tap 10: it reads its zeroed line under the
    //    fade, with no undelayed section;
    // 3. constant 2.0 E (3), quiet, tap 10: undelayed until 10, then the
    //    fill crossfade until 26.
    // B multiplies by 1.0 and goes to output 0.
    let (a, dl, e, b) = (id(1), id(2), id(3), id(4));
    let mut d = Description::new();
    d.add(a, TestNode::ramp())
        .add(dl, TestNode::delay(10))
        .add(e, TestNode::dc(2.0, 1))
        .add(b, TestNode::gain(1))
        .connect_with(a.port(0), dl.port(0), quiet())
        .connect_with(dl.port(0), b.port(0), quiet())
        .connect(a.port(0), b.port(0))
        .connect_with(e.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 0, quiet());
    let mut cfg = config(8);
    cfg.fresh_line = FreshLine::DirectUnlessFadingIn;
    let (mut control, mut audio) = engine(cfg);
    control.publish(d, When::Asap).expect("compiles");
    let out = render_calls(&mut audio, &[8; 8], 2).swap_remove(0);
    let want: Vec<f32> = (0..64_u64)
        .map(|t| {
            let delayed = if t >= D { (t - D) as f32 } else { 0.0 };
            let mut s = delayed;
            s += read(level(true, t), delayed);
            if t < D || t - D >= F {
                s += 2.0;
            } else {
                let k = t - D;
                s += fade_out(k, F) * 2.0;
                s += fade_in(k, F) * 2.0;
            }
            s
        })
        .collect();
    assert_bits(&out, &want, "per connection");
    assert_eq!(
        control.status().fill_crossfades,
        1,
        "only E's connection fills"
    );
}

// ===== retaps from 0 =====

/// How the retapped connection reads its new line.
#[derive(Copy, Clone, Debug)]
enum Mode {
    /// Silence before the adoption frame `a`.
    Silence,
    /// Real history from the take on.
    Prefill { take: u64 },
    /// The old tap until the fill frame `a + 10`.
    Fill,
}

/// Output 0 of the alignment switch: unaligned from 0, aligned (tap 10)
/// from `a`. Gain 3 sums the delay's output (copied first) and the
/// connection from the ramp.
fn switch_expect(t: u64, a: u64, mode: Mode) -> f32 {
    let x = t as f32;
    let dl = if t >= D { (t - D) as f32 } else { 0.0 };
    if t < a {
        return dl + read(level(true, t), x);
    }
    let real = (t - D) as f32;
    match mode {
        Mode::Silence | Mode::Prefill { .. } => {
            let from = match mode {
                Mode::Prefill { take } => take,
                _ => a,
            };
            let line = if t - D >= from { real } else { 0.0 };
            let k = t - a;
            if k < F {
                dl + fade_out(k, F) * x + fade_in(k, F) * line
            } else {
                dl + line
            }
        }
        Mode::Fill => {
            if t < a + D {
                dl + x
            } else if t - a - D < F {
                let k = t - a - D;
                dl + fade_out(k, F) * x + fade_in(k, F) * real
            } else {
                dl + real
            }
        }
    }
}

/// Plays the unaligned switch from 0, publishes the aligned one with `when`
/// after `before` calls of 64, and renders to frame 320.
fn switch(fresh: FreshLine, before: usize, when: When) -> (Vec<f32>, Control<TestNode>) {
    let mut cfg = config(64);
    cfg.fresh_line = fresh;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(align_switch(false), When::Asap)
        .expect("compiles");
    let mut out = render_calls(&mut audio, &vec![64; before], 2).swap_remove(0);
    control.publish(align_switch(true), when).expect("compiles");
    out.extend(render_calls(&mut audio, &vec![64; 5 - before], 2).swap_remove(0));
    (out, control)
}

#[test]
fn retap_from_zero_under_each_fresh_line() {
    let (out, control) = switch(FreshLine::Silence, 2, When::Asap);
    let want: Vec<f32> = (0..320)
        .map(|t| switch_expect(t, 128, Mode::Silence))
        .collect();
    assert_bits(&out, &want, "Silence: a crossfade into silence");
    assert_eq!(control.status().fill_crossfades, 0);

    let (out, control) = switch(FreshLine::Prefill, 1, When::AtFrame(128));
    let mode = Mode::Prefill { take: 64 };
    let want: Vec<f32> = (0..320).map(|t| switch_expect(t, 128, mode)).collect();
    assert_bits(&out, &want, "Prefill: real history from the take");
    assert_eq!(control.status().prefill_short, 0);

    let (out, control) = switch(FreshLine::DirectUntilFilled, 2, When::Asap);
    let want: Vec<f32> = (0..320)
        .map(|t| switch_expect(t, 128, Mode::Fill))
        .collect();
    assert_bits(&out, &want, "DirectUntilFilled: tap 0 until 138");
    assert_eq!(control.status().fill_crossfades, 1);
}

#[test]
fn prefill_adequate_take() {
    // Taken at 64, adopted at 128: the line holds 64 >= 10 frames, so every
    // frame the new tap reads is real.
    let (out, control) = switch(FreshLine::Prefill, 1, When::AtFrame(128));
    assert_eq!(control.latest().map(|i| i.prefilled_lines), Some(1));
    let mode = Mode::Prefill { take: 64 };
    let want: Vec<f32> = (0..320).map(|t| switch_expect(t, 128, mode)).collect();
    assert_bits(&out, &want, "prefilled from the take");
    let s = control.status();
    assert_eq!((s.prefill_short, s.late_adoptions), (0, 0));
}

#[test]
fn prefill_short_take_counted() {
    // Taken at 64, adopted at 69: only 5 < 10 frames of history, so the
    // reads of 59 ..= 63 are silent, and the shortfall is counted.
    let (out, control) = switch(FreshLine::Prefill, 1, When::AtFrame(69));
    let mode = Mode::Prefill { take: 64 };
    let want: Vec<f32> = (0..320).map(|t| switch_expect(t, 69, mode)).collect();
    assert_bits(&out, &want, "a short prefill");
    assert_eq!(control.status().prefill_short, 1);
}
