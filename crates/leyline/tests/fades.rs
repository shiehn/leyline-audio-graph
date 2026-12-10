//! Fades on the first plan and on replacement (§6.4), and fades at the
//! source (§6.5): the faded section arrives `tap` frames later, and a ghost
//! lives that much longer.

mod common;

use common::{TestNode, assert_bits, config, fade_in, fade_out, id, quiet, render_blocks};
use leyline::{Audio, Config, Control, Description, FadePlacement, When};

/// The fade length of `common::config`.
const F: u64 = 16;

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// Output 0 of `blocks` calls of 8 frames.
fn out0(audio: &mut Audio<TestNode>, blocks: usize) -> Vec<f32> {
    render_blocks(audio, 8, blocks, 2).swap_remove(0)
}

// ===== §6.5 =====

/// Ramp `1` into delay `2` (10 frames) to output 1, quiet. With `out0`,
/// the ramp also goes to output 0 at tap 10 with the default fade.
fn src_desc(out0: bool) -> Description<TestNode> {
    let (a, dl) = (id(1), id(2));
    let mut d = Description::new();
    d.add(a, TestNode::ramp())
        .add(dl, TestNode::delay(10))
        .connect_with(a.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 1, quiet());
    if out0 {
        d.connect_output(a.port(0), 0);
    }
    d
}

#[test]
fn source_fade_arrives_tap_later() {
    // AtSource: the fade-in starts at the source at 0 and reaches the
    // tap-10 read at 10, so the read is silent before 10 and follows
    // fade_in(t - 10) × (t - 10) until 26. Removed at 64, the fade-out
    // reaches the read at 74 and ends at 90.
    let mut cfg = config(8);
    cfg.fade_placement = FadePlacement::AtSource;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(src_desc(true), When::Asap)
        .expect("compiles");
    let out = out0(&mut audio, 8);
    let want: Vec<f32> = (0..64_u64)
        .map(|t| match t {
            0..10 => 0.0,
            10..26 => fade_in(t - 10, F) * (t - 10) as f32,
            _ => (t - 10) as f32,
        })
        .collect();
    assert_bits(&out, &want, "the fade-in arrives 10 frames later");

    let info = control
        .publish(src_desc(false), When::Asap)
        .expect("compiles");
    assert_eq!(info.fading_connections, 1);
    let out = out0(&mut audio, 8);
    let want: Vec<f32> = (64..128_u64)
        .map(|t| match t {
            64..74 => (t - 10) as f32,
            74..90 => fade_out(t - 74, F) * (t - 10) as f32,
            _ => 0.0,
        })
        .collect();
    assert_bits(&out, &want, "the fade-out arrives 10 frames later");
}

/// As `src_desc(true)`, or, without `a`, the delay alone with no input.
fn ghost_desc(with_a: bool) -> Description<TestNode> {
    if with_a {
        return src_desc(true);
    }
    let dl = id(2);
    let mut d = Description::new();
    d.add(dl, TestNode::delay(10))
        .connect_output_with(dl.port(0), 1, quiet());
    d
}

#[test]
fn source_fade_lengthens_ghost_life() {
    // The ramp leaves at 64. Its connection to output 0 (tap 10) fades out
    // until 80 at the read, but until 90 at the source. After the run that
    // ends at 88, the ghost is gone at the read and still sounding at the
    // source.
    for (placement, after_88) in [(FadePlacement::AtRead, 1), (FadePlacement::AtSource, 0)] {
        let mut cfg = config(8);
        cfg.fade_placement = placement;
        let (mut control, mut audio) = engine(cfg);
        control
            .publish(ghost_desc(true), When::Asap)
            .expect("compiles");
        out0(&mut audio, 8);
        control.collect();
        let info = control
            .publish(ghost_desc(false), When::Asap)
            .expect("compiles");
        assert_eq!(info.fading_nodes, 1, "{placement:?}");
        out0(&mut audio, 3);
        assert_eq!(control.collect().states_dropped, after_88, "{placement:?}");
        out0(&mut audio, 3);
        assert_eq!(
            control.collect().states_dropped,
            1 - after_88,
            "{placement:?}"
        );
    }
}

// ===== §6.4 =====

/// Constant sources: `1` at 1.0 to output 0, and with `second`, `2` at 0.5
/// to output 1, both with the default fade.
fn sources(second: bool) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(1.0, 1))
        .connect_output(id(1).port(0), 0);
    if second {
        d.add(id(2), TestNode::dc(0.5, 1))
            .connect_output(id(2).port(0), 1);
    }
    d
}

#[test]
fn the_first_plan_may_start_at_full_level() {
    let mut cfg = config(8);
    cfg.fade_first_plan = false;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(sources(false), When::Asap)
        .expect("compiles");
    assert_bits(&out0(&mut audio, 4), &[1.0; 32], "the first plan");

    // The base has a connection: the new one fades in.
    control
        .publish(sources(true), When::Asap)
        .expect("compiles");
    let outs = render_blocks(&mut audio, 8, 4, 2);
    assert_bits(&outs[0], &[1.0; 32], "the kept source");
    let want: Vec<f32> = (0..32_u64)
        .map(|i| if i < F { fade_in(i, F) * 0.5 } else { 0.5 })
        .collect();
    assert_bits(&outs[1], &want, "a later plan fades");

    // An empty description, once its ghosts are gone, makes "first" again.
    control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    out0(&mut audio, 4);
    control.collect();
    control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    out0(&mut audio, 1);
    control.collect();
    let mut d = Description::new();
    d.add(id(3), TestNode::dc(1.0, 1))
        .connect_output(id(3).port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    assert_bits(&out0(&mut audio, 4), &[1.0; 32], "first again");
}

#[test]
fn a_replacement_fades_by_fade_on_replace() {
    // The node opts out of the insert fade but into the replace fade.
    let (mut control, mut audio) = engine(config(8));
    let node = |level: f64, compat: u32| {
        TestNode::dc(level, 1)
            .with_compat(compat)
            .without_insert_fade()
            .with_replace_fade(true)
    };
    let one = |n: TestNode| {
        let mut d = Description::new();
        d.add(id(1), n).connect_output(id(1).port(0), 0);
        d
    };
    control
        .publish(one(node(1.0, 0)), When::Asap)
        .expect("compiles");
    assert_bits(&out0(&mut audio, 4), &[1.0; 32], "no insert fade");

    // Replaced: the new instance (run first) fades in, the ghost fades out.
    let info = control
        .publish(one(node(0.5, 1)), When::Asap)
        .expect("compiles");
    assert_eq!((info.fresh_states, info.fading_nodes), (1, 1));
    let out = out0(&mut audio, 4);
    let want: Vec<f32> = (0..32_u64)
        .map(|i| {
            if i < F {
                fade_in(i, F) * 0.5 + fade_out(i, F) * 1.0
            } else {
                0.5
            }
        })
        .collect();
    assert_bits(&out, &want, "the replacement crossfades");
}
