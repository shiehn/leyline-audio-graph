//! Node state across plans.
//!
//! - **Survival:** a node that keeps its identity and is compatible keeps the
//!   same state value, checked by pointer identity. Its parameter values
//!   survive too, and its output does not change by a single bit.
//! - **Fades:** fade-in and fade-out follow the raised-cosine curve, sample
//!   by sample.
//! - **Incompatible changes:** they crossfade through a ghost.
//! - **Release:** a silent ghost is released at once. An inaudible node is
//!   released without fading.
//! - **Thread rule:** states are dropped only by `collect` on the control
//!   thread.

mod common;

use common::{Probe, TestNode, config, id, render_blocks};
use leyline::{Audio, Change, ConnectOptions, Control, Description, Time, When};

/// The fade length of `common::config`.
const F: usize = 16;

/// The fade-in gain at frame `i`, computed exactly as the engine computes its
/// table.
fn gin(i: usize) -> f32 {
    let x = core::f64::consts::PI * (i as f64 + 0.5) / F as f64;
    (0.5 - 0.5 * x.cos()) as f32
}

/// The fade-out gain at frame `i`: the fade-in curve, mirrored.
fn gout(i: usize) -> f32 {
    gin(F - 1 - i)
}

fn engine(block: u32) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(config(block)).expect("a valid config")
}

/// Node 1 alone, sent to output channel 0 with `opts`.
fn one(node: TestNode, opts: ConnectOptions) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), node)
        .connect_output_with(id(1).port(0), 0, opts);
    d
}

/// Asserts that `out` follows `gain` for `F` frames, then holds `after`, bit
/// for bit.
fn assert_curve(out: &[f32], gain: impl Fn(usize) -> f32, after: f32, what: &str) {
    for (i, &s) in out.iter().enumerate() {
        let want = if i < F { gain(i) } else { after };
        assert_eq!(
            s.to_bits(),
            want.to_bits(),
            "{what}, frame {i}: got {s}, want {want}"
        );
    }
}

#[test]
fn fades_in_and_out_sample_by_sample() {
    let p = Probe::new();
    let (mut control, mut audio) = engine(8);
    control
        .publish(
            one(TestNode::dc(1.0, 1).with_probe(&p), ConnectOptions::new()),
            When::Asap,
        )
        .expect("compiles");
    let out = render_blocks(&mut audio, 8, 4, 2);
    assert_curve(&out[0], gin, 1.0, "fade-in");
    assert_eq!(out[1], vec![0.0; 32], "an unfed channel is silent");

    let info = control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    assert_eq!((info.fading_nodes, info.fading_connections), (1, 1));
    let out = render_blocks(&mut audio, 8, 4, 2);
    assert_curve(&out[0], gout, 0.0, "fade-out");

    assert_eq!(p.dropped(), 0, "a state is dropped only by collect");
    assert_eq!(control.collect().states_dropped, 1);
    assert_eq!((p.made(), p.dropped()), (1, 1));
}

#[test]
fn a_node_may_opt_out_of_the_insert_fade_but_still_fades_out() {
    let (mut control, mut audio) = engine(8);
    let node = TestNode::dc(1.0, 1).without_insert_fade();
    control
        .publish(one(node, ConnectOptions::new()), When::Asap)
        .expect("compiles");
    let out = render_blocks(&mut audio, 8, 4, 1);
    assert_eq!(out[0], vec![1.0; 32], "no fade-in: the attack stays sharp");

    control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    let out = render_blocks(&mut audio, 8, 4, 1);
    assert_curve(&out[0], gout, 0.0, "removal still fades out");
}

#[test]
fn a_connection_may_opt_out_of_both_fades() {
    let p = Probe::new();
    let (mut control, mut audio) = engine(8);
    let opts = ConnectOptions::new().with_fade(false);
    control
        .publish(one(TestNode::dc(1.0, 1).with_probe(&p), opts), When::Asap)
        .expect("compiles");
    let out = render_blocks(&mut audio, 8, 4, 1);
    assert_eq!(out[0], vec![1.0; 32], "no fade-in");

    let info = control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    assert_eq!(
        (info.fading_nodes, info.fading_connections),
        (0, 0),
        "a connection without fades stops at once, so its node is not heard"
    );
    let out = render_blocks(&mut audio, 8, 2, 1);
    assert_eq!(out[0], vec![0.0; 16], "no fade-out");
    assert_eq!(control.collect().states_dropped, 1);
    assert_eq!(p.dropped(), 1);
}

/// Source 1 into gain 2 (carrying `p`) into output 0. With `extra`, a
/// second source 3 goes to output 1.
fn chain(p: &std::sync::Arc<Probe>, extra: bool) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 1))
        .add(id(2), TestNode::gain(1).with_probe(p))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0);
    if extra {
        d.add(id(3), TestNode::dc(0.25, 1))
            .connect_output(id(3).port(0), 1);
    }
    d
}

#[test]
fn a_compatible_node_keeps_the_same_state_value() {
    let p = Probe::new();
    let (mut control, mut audio) = engine(8);
    control
        .publish(chain(&p, false), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 8, 4, 2);
    control
        .set_param(id(2), 0, Change::Step(0.5), Time::Now)
        .expect("a live change");
    let out = render_blocks(&mut audio, 8, 2, 2);
    assert_eq!(out[0], vec![0.25; 16]);
    let addr = p.state_addr();
    assert_ne!(addr, 0);

    let info = control
        .publish(chain(&p, true), When::Asap)
        .expect("compiles");
    assert_eq!((info.kept_states, info.fresh_states), (2, 1));
    let out = render_blocks(&mut audio, 8, 4, 2);
    assert_eq!(
        out[0],
        vec![0.25; 32],
        "the kept gain keeps its parameter, and nothing clicks"
    );
    assert_eq!(p.state_addr(), addr, "the same state, at the same address");

    let info = control
        .publish(chain(&p, false), When::Asap)
        .expect("compiles");
    assert_eq!(info.kept_states, 2);
    let out = render_blocks(&mut audio, 8, 4, 2);
    assert_eq!(out[0], vec![0.25; 32]);
    assert_eq!(p.state_addr(), addr);
    control.collect();
    assert_eq!((p.made(), p.dropped()), (1, 0), "made once, never copied");
    drop(control);
    assert_eq!(p.dropped(), 1);
}

#[test]
fn an_incompatible_change_crossfades_through_a_ghost() {
    let p = Probe::new();
    let (mut control, mut audio) = engine(8);
    control
        .publish(
            one(TestNode::dc(1.0, 1).with_probe(&p), ConnectOptions::new()),
            When::Asap,
        )
        .expect("compiles");
    render_blocks(&mut audio, 8, 6, 1);
    let old_addr = p.state_addr();

    let newer = TestNode::dc(0.5, 1).with_compat(1).with_probe(&p);
    let info = control
        .publish(one(newer, ConnectOptions::new()), When::Asap)
        .expect("compiles");
    assert_eq!((info.kept_states, info.fresh_states), (0, 1));
    assert_eq!((info.fading_nodes, info.fading_connections), (1, 1));
    assert_eq!(p.made(), 2);

    let out = render_blocks(&mut audio, 8, 4, 1);
    for (i, &s) in out[0].iter().enumerate() {
        // The new instance's op runs first, then the ghost's. Each adds into
        // the zeroed application output.
        let want = if i < F {
            gin(i) * 0.5 + gout(i) * 1.0
        } else {
            0.5
        };
        assert_eq!(
            s.to_bits(),
            want.to_bits(),
            "crossfade, frame {i}: got {s}, want {want}"
        );
    }
    assert_ne!(
        p.state_addr(),
        old_addr,
        "the new instance has its own state"
    );
    assert_eq!(p.dropped(), 0, "the ghost's state waits for collect");
    assert_eq!(control.collect().states_dropped, 1);
    assert_eq!(p.dropped(), 1);
}

#[test]
fn a_silent_ghost_is_released_before_its_fade_ends() {
    let p = Probe::new();
    let (mut control, mut audio) = engine(8);
    control
        .publish(
            one(TestNode::silent().with_probe(&p), ConnectOptions::new()),
            When::Asap,
        )
        .expect("compiles");
    render_blocks(&mut audio, 8, 4, 1);
    control.collect();

    let info = control
        .publish(Description::new(), When::Asap)
        .expect("compiles");
    assert_eq!(info.fading_nodes, 1);
    // One block of 8 frames: half of the 16-frame fade.
    render_blocks(&mut audio, 8, 1, 1);
    assert_eq!(
        control.collect().states_dropped,
        1,
        "is_silent released the ghost at once"
    );
    assert_eq!(p.dropped(), 1);
}

#[test]
fn an_inaudible_node_is_released_without_fading() {
    let p = Probe::new();
    let (mut control, mut audio) = engine(8);
    let mut d = one(TestNode::dc(1.0, 1), ConnectOptions::new());
    d.add(id(9), TestNode::dc(0.5, 1).with_probe(&p));
    control.publish(d, When::Asap).expect("compiles");
    render_blocks(&mut audio, 8, 2, 1);
    control.collect();

    let info = control
        .publish(one(TestNode::dc(1.0, 1), ConnectOptions::new()), When::Asap)
        .expect("compiles");
    assert_eq!(info.fading_nodes, 0, "nothing could hear node 9");
    render_blocks(&mut audio, 8, 1, 1);
    assert_eq!(control.collect().states_dropped, 1);
    assert_eq!(p.dropped(), 1);
}
