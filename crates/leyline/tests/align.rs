//! Option A (design §1.1): connections outside delay compensation.
//!
//! - A1: an unaligned input is not delayed.
//! - A2: a node whose inputs are all unaligned arrives at 0, and its outputs
//!   at its latency.
//! - A3: connections are aligned by default.
//! - Unaligned output connections: tap 0, outside the total latency, lead
//!   equal to the source's latency.
//! - A lead reached only through unaligned connections is the largest path.
//! - Switching back to unaligned is a retap crossfade without a jump.
//! - Ghost connections keep their taps.

mod common;

use common::{
    TestNode, align_switch, assert_bits, config, fade_in, fade_out, id, quiet, read, render_calls,
};
use leyline::{
    Align, Audio, Config, ConnectOptions, Control, Description, FreshLine, NodeOptions, When,
};

/// The fade length of `common::config`.
const F: u64 = 16;

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

fn opts(align: Align) -> ConnectOptions {
    quiet().with_align(align)
}

/// `len` frames of silence with `value` at each frame of `at`.
fn impulses(len: usize, at: &[(usize, f32)]) -> Vec<f32> {
    let mut v = vec![0.0; len];
    for &(t, x) in at {
        v[t] = x;
    }
    v
}

/// Impulse `1` (at 100) into delay `2` (37) into gain `3`, and impulse `1`
/// into gain `3` with `align`; `3` to output 0.
fn meeting(align: Align) -> Description<TestNode> {
    let (imp, dl, g) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(imp, TestNode::impulse(100))
        .add(dl, TestNode::delay(37))
        .add(g, TestNode::gain(1))
        .connect_with(imp.port(0), dl.port(0), quiet())
        .connect_with(dl.port(0), g.port(0), quiet())
        .connect_with(imp.port(0), g.port(0), opts(align))
        .connect_output_with(g.port(0), 0, quiet());
    d
}

#[test]
fn an_unaligned_input_is_not_delayed() {
    // The unaligned connection is read at tap 0: the impulse reaches the
    // gain at 100 directly, and at 137 through the delay.
    let (mut control, mut audio) = engine(config(64));
    let info = control
        .publish(meeting(Align::Unaligned), When::Asap)
        .expect("compiles");
    assert_eq!(info.latency, 37);
    assert_eq!(info.delay_lines, 0, "nothing is delayed");
    assert_eq!(info.unaligned_connections, 1);
    let out = render_calls(&mut audio, &[64; 4], 2).swap_remove(0);
    assert_bits(&out, &impulses(256, &[(100, 1.0), (137, 1.0)]), "A1");
}

#[test]
fn default_connections_are_aligned() {
    // Inherit and Aligned both delay the direct path by 37: the two paths
    // meet at 137 and sum to 2.
    for align in [Align::Inherit, Align::Aligned] {
        let (mut control, mut audio) = engine(config(64));
        let info = control
            .publish(meeting(align), When::Asap)
            .expect("compiles");
        assert_eq!((info.delay_lines, info.unaligned_connections), (1, 0));
        let out = render_calls(&mut audio, &[64; 4], 2).swap_remove(0);
        assert_bits(&out, &impulses(256, &[(137, 2.0)]), &format!("{align:?}"));
    }
}

#[test]
fn all_unaligned_inputs_arrive_at_zero() {
    // Impulse I (100) -> delay Y (30) -> delay X (20) -> output 0, with X
    // not aligning its inputs; I -> output 1.
    // - t(X) = 0, so X's output arrives at 20, and L = max(20, 0) = 20.
    // - Output 1 is delayed by 20: the impulse at 120.
    // - Output 0 carries the impulse through 30 + 20 frames: at 150.
    // - lead(X) = 20 - 0 = 20; lead(I) = 20 - 0 = 20 (aligned to output 1);
    //   Y reaches an output only through the unaligned Y -> X:
    //   lead(Y) = 30 + 0 + 20 = 50.
    let (imp, y, x) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(imp, TestNode::impulse(100))
        .add(y, TestNode::delay(30))
        .add_with(
            x,
            TestNode::delay(20),
            NodeOptions::new().with_align_inputs(false),
        )
        .connect_with(imp.port(0), y.port(0), quiet())
        .connect_with(y.port(0), x.port(0), quiet())
        .connect_output_with(x.port(0), 0, quiet())
        .connect_output_with(imp.port(0), 1, quiet());
    let (mut control, mut audio) = engine(config(64));
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 20);
    assert_eq!(info.unaligned_connections, 1);
    assert_eq!(info.max_lead, 50);
    assert_eq!(control.lead(x), Some(20));
    assert_eq!(control.lead(imp), Some(20));
    assert_eq!(control.lead(y), Some(50));
    let outs = render_calls(&mut audio, &[64; 4], 2);
    assert_bits(&outs[0], &impulses(256, &[(150, 1.0)]), "A2, output 0");
    assert_bits(&outs[1], &impulses(256, &[(120, 1.0)]), "A2, output 1");
}

#[test]
fn an_unaligned_output_is_outside_the_total() {
    // I (100) -> delay D (30) -> output 0, unaligned; I -> output 1.
    // L counts only I -> output 1: 0. Output 0 carries D's own latency
    // (130), output 1 none (100). lead(D) = 30; lead(I) = 0 - 0 = 0.
    let (imp, dl) = (id(1), id(2));
    let mut d = Description::new();
    d.add(imp, TestNode::impulse(100))
        .add(dl, TestNode::delay(30))
        .connect_with(imp.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 0, opts(Align::Unaligned))
        .connect_output_with(imp.port(0), 1, quiet());
    let (mut control, mut audio) = engine(config(64));
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 0);
    assert_eq!((info.unaligned_connections, info.delay_lines), (1, 0));
    assert_eq!(control.lead(dl), Some(30));
    assert_eq!(control.lead(imp), Some(0));
    assert_eq!(info.max_lead, 30);
    let outs = render_calls(&mut audio, &[64; 4], 2);
    assert_bits(&outs[0], &impulses(256, &[(130, 1.0)]), "output 0");
    assert_bits(&outs[1], &impulses(256, &[(100, 1.0)]), "output 1");
}

#[test]
fn an_ambiguous_lead_takes_the_largest_path() {
    // U -> output 0, unaligned: path value 0 + 0 = 0.
    // U -> delay D (40) -> output 1, unaligned: 0 + 0 + lead(D) = 40.
    // The lead of U is the largest: 40.
    let (u, dl) = (id(1), id(2));
    let mut d = Description::new();
    d.add(u, TestNode::impulse(100))
        .add(dl, TestNode::delay(40))
        .connect_output_with(u.port(0), 0, opts(Align::Unaligned))
        .connect_with(u.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 1, opts(Align::Unaligned));
    let (mut control, mut audio) = engine(config(64));
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 0);
    assert_eq!(info.unaligned_connections, 2);
    assert_eq!(control.lead(dl), Some(40));
    assert_eq!(control.lead(u), Some(40), "the slowest path");
    assert_eq!(info.max_lead, 40);
    let outs = render_calls(&mut audio, &[64; 4], 2);
    assert_bits(&outs[0], &impulses(256, &[(100, 1.0)]), "output 0");
    assert_bits(&outs[1], &impulses(256, &[(140, 1.0)]), "output 1");
}

/// Output 0 of the alignment switch played aligned from 0 and unaligned
/// from `a`. The gain sums the delay's output (copied first) and the
/// connection from the ramp.
///
/// - Before `a` (under `Silence`): the connection fades in at tap 10 on a
///   fresh line, silent until 10.
/// - From `a`: a retap crossfade from tap 10 to tap 0 over 16 frames, on a
///   line with full history, so no fresh-line rule applies.
fn back_expect(t: u64, a: u64) -> f32 {
    let dl = if t >= 10 { (t - 10) as f32 } else { 0.0 };
    if t < a {
        let level = (t < F).then(|| fade_in(t, F));
        return dl + read(level, dl);
    }
    let k = t - a;
    if k < F {
        dl + fade_out(k, F) * (t - 10) as f32 + fade_in(k, F) * t as f32
    } else {
        dl + t as f32
    }
}

#[test]
fn switching_back_to_unaligned_crossfades() {
    let modes = [
        FreshLine::Silence,
        FreshLine::Prefill,
        FreshLine::DirectUntilFilled,
        FreshLine::DirectUnlessFadingIn,
    ];
    for mode in modes {
        let mut cfg = config(64);
        cfg.fresh_line = mode;
        let (mut control, mut audio) = engine(cfg);
        control
            .publish(align_switch(true), When::Asap)
            .expect("compiles");
        let mut out = render_calls(&mut audio, &[64; 2], 2).swap_remove(0);
        let info = control
            .publish(align_switch(false), When::Asap)
            .expect("compiles");
        assert_eq!(info.unaligned_connections, 1, "{mode:?}");
        out.extend(render_calls(&mut audio, &[64; 3], 2).swap_remove(0));
        let want: Vec<f32> = (0..320).map(|t| back_expect(t, 128)).collect();
        let from = if mode == FreshLine::Silence { 0 } else { 128 };
        assert_bits(&out[from..], &want[from..], &format!("{mode:?}"));
    }
}

/// Ramp `R` into delay `D` (10) to output 1, quiet, and `R` to output 0
/// with the default fade and `align`.
fn ghost_plan(align: Align) -> Description<TestNode> {
    let (r, dl) = (id(1), id(2));
    let mut d = Description::new();
    d.add(r, TestNode::ramp())
        .add(dl, TestNode::delay(10))
        .connect_with(r.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 1, quiet())
        .connect_output_with(r.port(0), 0, ConnectOptions::new().with_align(align));
    d
}

#[test]
fn ghost_edges_keep_their_taps() {
    // Removed at 64 by an empty description, whose total latency is 0. R's
    // connection to output 0 fades out over [64, 80) at the tap it had:
    // 10 when aligned, 0 when unaligned.
    for (align, tap) in [(Align::Inherit, 10_u64), (Align::Unaligned, 0)] {
        let (mut control, mut audio) = engine(config(8));
        control
            .publish(ghost_plan(align), When::Asap)
            .expect("compiles");
        render_calls(&mut audio, &[8; 8], 2);
        control.collect();
        let info = control
            .publish(Description::new(), When::Asap)
            .expect("compiles");
        assert_eq!(info.fading_nodes, 1, "{align:?}: R fades out");
        let outs = render_calls(&mut audio, &[8; 4], 2);
        let want: Vec<f32> = (64..96_u64)
            .map(|t| {
                let k = t - 64;
                if k < F {
                    fade_out(k, F) * (t - tap) as f32
                } else {
                    0.0
                }
            })
            .collect();
        assert_bits(&outs[0], &want, &format!("{align:?}"));
        assert_bits(&outs[1], &[0.0; 32], "the delay stopped at once");
    }
}
