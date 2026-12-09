//! Delay compensation, checked by impulses and ramps.
//!
//! - **Alignment:** outputs line up with the latest of them, and paths
//!   inside the graph line up at their meeting node.
//! - **Fixed latency:** it pads the total, which never shifts across edits.
//! - **Persistence:** a delay line keeps its contents across unrelated edits.
//! - **`Clamp`:** it misaligns by the clamped amount, and counts it.
//! - **Growth:** a grown delay takes effect after exactly the block count in
//!   `PlanInfo::growth_blocks`. One case reaches
//!   `Config::worst_case_growth_blocks`. Until then, the old tap plays
//!   unchanged.

mod common;

use common::{TestNode, config, id, render_blocks};
use leyline::{Config, DelayOverflow, Description, PlanInfo, When};

/// The fade length of `common::config`.
const F: usize = 16;

fn gin(i: usize) -> f32 {
    let x = core::f64::consts::PI * (i as f64 + 0.5) / F as f64;
    (0.5 - 0.5 * x.cos()) as f32
}

fn gout(i: usize) -> f32 {
    gin(F - 1 - i)
}

/// Asserts that `ch` is 0 everywhere except `value` at `frame`.
fn assert_impulse(ch: &[f32], frame: usize, value: f32, what: &str) {
    for (t, &s) in ch.iter().enumerate() {
        let want = if t == frame { value } else { 0.0 };
        assert_eq!(s, want, "{what}, frame {t}");
    }
}

#[test]
fn outputs_line_up_with_the_latest_one() {
    let (mut control, mut audio) = leyline::new::<TestNode>(config(64)).expect("a valid config");
    let mut d = Description::new();
    d.add(id(1), TestNode::impulse(100))
        .add(id(2), TestNode::delay(37))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0)
        .connect_output(id(1).port(0), 1);
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 37);
    assert_eq!(info.delay_lines, 1, "one line, on the impulse's port");
    let out = render_blocks(&mut audio, 64, 4, 2);
    assert_impulse(&out[0], 137, 1.0, "through the delaying node");
    assert_impulse(&out[1], 137, 1.0, "through the compensating line");
}

#[test]
fn paths_inside_the_graph_line_up_at_their_meeting_node() {
    let (mut control, mut audio) = leyline::new::<TestNode>(config(64)).expect("a valid config");
    let mut d = Description::new();
    d.add(id(1), TestNode::impulse(50))
        .add(id(2), TestNode::delay(10))
        .add(id(3), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect(id(2).port(0), id(3).port(0))
        .connect(id(1).port(0), id(3).port(0))
        .connect_output(id(3).port(0), 0);
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 10);
    let out = render_blocks(&mut audio, 64, 4, 1);
    assert_impulse(&out[0], 60, 2.0, "both paths arrive together and sum");
}

#[test]
fn a_fixed_latency_pads_and_never_shifts() {
    let mut cfg = config(64);
    cfg.fixed_latency = Some(50);
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut d = Description::new();
    d.add(id(1), TestNode::impulse(100))
        .add(id(2), TestNode::delay(20))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0);
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 50);
    let out = render_blocks(&mut audio, 64, 4, 1);
    assert_impulse(&out[0], 150, 1.0, "padded to 50 frames");

    // Without the delaying node, the total is still 50.
    let mut d = Description::new();
    d.add(id(3), TestNode::impulse(300))
        .connect_output(id(3).port(0), 0);
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.latency, 50, "the total never changes");
    let out = render_blocks(&mut audio, 64, 4, 1);
    // This block of output starts at frame 256.
    assert_impulse(&out[0], 350 - 256, 1.0, "the output did not shift");
}

/// A ramp straight to output 0, and through a delay of `delay` frames to
/// output 1. Output 0 is compensated by a line on the ramp's port.
fn ramp_through(delay: u32) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp())
        .add(id(2), TestNode::delay(delay))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(1).port(0), 0)
        .connect_output(id(2).port(0), 1);
    d
}

#[test]
fn a_delay_line_keeps_its_contents_across_unrelated_edits() {
    let (mut control, mut audio) = leyline::new::<TestNode>(config(64)).expect("a valid config");
    control
        .publish(ramp_through(10), When::Asap)
        .expect("compiles");
    let mut out0 = Vec::new();
    let mut out1 = Vec::new();
    for step in 0..4 {
        let mut d = ramp_through(10);
        if step % 2 == 1 {
            d.add(id(9), TestNode::dc(0.0, 1));
        }
        if step > 0 {
            control.publish(d, When::Asap).expect("compiles");
        }
        let out = render_blocks(&mut audio, 64, 3, 2);
        out0.extend_from_slice(&out[0]);
        out1.extend_from_slice(&out[1]);
    }
    for (t, &s) in out0.iter().enumerate().skip(F) {
        assert_eq!(s, (t - 10) as f32, "output 0, frame {t}");
    }
    // Two fades in a row (into the delay node, then out to the
    // application) settle after frame 10 + 16.
    for (t, &s) in out1.iter().enumerate().skip(10 + F) {
        assert_eq!(s, (t - 10) as f32, "output 1, frame {t}");
    }
}

#[test]
fn clamp_publishes_and_counts_the_misalignment() {
    let mut cfg = config(64);
    cfg.max_delay_frames = 100;
    cfg.delay_overflow = DelayOverflow::Clamp;
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let info = control
        .publish(ramp_through(200), When::Asap)
        .expect("clamped, not refused");
    assert_eq!(info.clamped_delays, 1);
    assert_eq!(info.latency, 200);
    let out = render_blocks(&mut audio, 64, 6, 2);
    for (t, &s) in out[0].iter().enumerate().skip(100 + F) {
        assert_eq!(s, (t - 100) as f32, "clamped to 100 frames, frame {t}");
    }
}

/// The result of one growth run.
struct Grown {
    /// The engine frame at which the grown plan was adopted.
    s0: u64,
    info: PlanInfo,
    /// Output 0 from `s0` on.
    out: Vec<f32>,
    worst: u32,
}

/// Plays `ramp_through(old)` for `settle` blocks, then publishes
/// `ramp_through(new)` and renders `after` more blocks.
fn grow(block: u32, max_delay: u32, old: u32, new: u32, settle: usize, after: usize) -> Grown {
    let mut cfg: Config = config(block);
    cfg.max_delay_frames = max_delay;
    let worst = cfg.worst_case_growth_blocks();
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    control
        .publish(ramp_through(old), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, block as usize, settle, 2);
    control.collect();
    let s0 = control.status().frame;
    let info = control
        .publish(ramp_through(new), When::Asap)
        .expect("compiles");
    let out = render_blocks(&mut audio, block as usize, after, 2).swap_remove(0);
    control.shutdown().expect("no callback is running");
    Grown {
        s0,
        info,
        out,
        worst,
    }
}

/// Checks output 0 of a growth run, sample by sample.
///
/// - **Before the takes-effect point**, the old tap plays unchanged. That
///   point is the start of block `blocks`, counting the adoption block as
///   block 1.
/// - **From that point**, the retap crossfades for `F` frames.
/// - **After that**, the new tap plays.
///
/// The grown ring holds the last `copy` frames before `s0`, plus everything
/// written since. Older frames read as silence.
fn check_growth(g: &Grown, block: usize, old: u32, new: u32, copy: u64, blocks: u32) {
    let effect = (blocks as usize - 1) * block;
    let first_copied = (g.s0 - copy) as i64;
    for (i, &s) in g.out.iter().enumerate() {
        let t = g.s0 + i as u64;
        let old_v = (t - u64::from(old)) as f32;
        let f = t as i64 - i64::from(new);
        let new_v = if f >= first_copied { f as f32 } else { 0.0 };
        let want = if i < effect {
            old_v
        } else if i < effect + F {
            let k = i - effect;
            gout(k) * old_v + gin(k) * new_v
        } else {
            new_v
        };
        assert_eq!(
            s.to_bits(),
            want.to_bits(),
            "frame {t} ({i} after adoption): got {s}, want {want}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn a_grown_delay_takes_effect_after_its_copy() {
    // The old ring is 128 frames for tap 10. Tap 300 needs 512 frames. The
    // copy is min(128, 300) = 128 frames, which is 2 blocks of 64.
    let g = grow(64, 1_024, 10, 300, 8, 6);
    assert_eq!(g.info.grown_lines, 1);
    assert_eq!(g.info.growth_blocks, 2);
    assert!(g.info.growth_blocks <= g.worst);
    check_growth(&g, 64, 10, 300, 128, 2);
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn the_worst_case_growth_block_count_is_reached_and_holds() {
    // The cap is 1,000 frames with blocks of 128, so the largest ring is
    // 2,048 frames.
    // - Tap 896 has a ring of 1,024 frames, the largest a line can grow
    //   from.
    // - Tap 1,000 needs 2,048 frames.
    // - The copy is min(1,024, 1,000) = 1,000 frames: 8 blocks, the worst
    //   case.
    let g = grow(128, 1_000, 896, 1_000, 10, 10);
    assert_eq!(g.worst, 8);
    assert_eq!(g.info.growth_blocks, 8);
    assert_eq!(g.info.growth_blocks, g.worst, "the worst case is reached");
    check_growth(&g, 128, 896, 1_000, 1_000, 8);
}
