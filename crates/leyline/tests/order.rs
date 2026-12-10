//! `RunOrder::Description` (design §1.4): refusal of a description out of
//! topological order, runs in description order, and ghost connections
//! against that order cut and reported.

mod common;

use common::{EvNode, Rec, TestNode, assert_bits, config, fade_out, id, quiet, render_calls};
use leyline::{
    Audio, CompileError, Config, ConnectOptions, Control, Description, Endpoint, Node, RunOrder,
    When,
};

/// The fade length of `common::config`.
const F: u64 = 16;

fn ordered(order: RunOrder) -> Config {
    let mut c = config(32);
    c.run_order = order;
    c
}

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// Publishes `d`, expects a refusal, checks that `check` agrees, and
/// returns the error.
fn refused<N: Node>(control: &mut Control<N>, d: Description<N>) -> CompileError {
    let checked = control.check(&d).err();
    let e = control.publish(d, When::Asap).expect_err("refused");
    assert_eq!(
        checked.as_ref(),
        Some(&e.error),
        "check agrees with publish"
    );
    assert!(control.latest().is_none(), "nothing changed");
    e.error
}

#[test]
fn out_of_order_is_refused() {
    // B is described before A, and A -> B runs against that order.
    let (a, b) = (id(1), id(2));
    let audio_desc = || {
        let mut d = Description::new();
        d.add(b, TestNode::gain(1))
            .add(a, TestNode::ramp())
            .connect(a.port(0), b.port(0))
            .connect_output(b.port(0), 0);
        d
    };
    let (mut control, _audio) = engine(ordered(RunOrder::Description));
    assert_eq!(
        refused(&mut control, audio_desc()),
        CompileError::OutOfOrder {
            from: Endpoint::NodeOutput(a.port(0)),
            to: Endpoint::NodeInput(b.port(0)),
        }
    );
    let (mut control, _audio) = engine(ordered(RunOrder::Levels));
    control
        .publish(audio_desc(), When::Asap)
        .expect("levels sort it");

    let mut d = Description::new();
    d.add(b, EvNode::relay())
        .add(a, EvNode::relay())
        .connect_events(a.port(0), b.port(0));
    let (mut control, _audio) =
        leyline::new::<EvNode>(ordered(RunOrder::Description)).expect("a valid config");
    assert_eq!(
        refused(&mut control, d),
        CompileError::OutOfOrder {
            from: Endpoint::EventOutput(a.port(0)),
            to: Endpoint::EventInput(b.port(0)),
        }
    );
}

#[test]
fn runs_follow_description_order() {
    // Described A (0.25), C (gain, 1.0), B (0.5), with A -> C. By levels A
    // and B run first (level 0), then C; in description order A, C, B. Each
    // node records param(0) at its run into the same recorder.
    let (a, c, b) = (id(1), id(2), id(3));
    let mut outs = Vec::new();
    for (order, want) in [
        (RunOrder::Levels, [0.25, 0.5, 1.0]),
        (RunOrder::Description, [0.25, 1.0, 0.5]),
    ] {
        let runs = Rec::new(64);
        let mut d = Description::new();
        d.add(a, TestNode::dc(0.25, 1).with_runs(&runs))
            .add(c, TestNode::gain(1).with_runs(&runs))
            .add(b, TestNode::dc(0.5, 1).with_runs(&runs))
            .connect_with(a.port(0), c.port(0), quiet())
            .connect_output_with(c.port(0), 0, quiet())
            .connect_output_with(b.port(0), 1, quiet());
        let (mut control, mut audio) = engine(ordered(order));
        let info = control.publish(d, When::Asap).expect("compiles");
        assert_eq!(info.levels, 2, "{order:?}: still the longest path");
        outs.push(render_calls(&mut audio, &[32], 2));
        let seen: Vec<f64> = runs.take().iter().map(|w| f64::from_bits(w[3])).collect();
        assert_eq!(seen, want, "{order:?}");
    }
    for (a, b) in outs[0].iter().zip(&outs[1]).take(2) {
        assert_bits(a, b, "the same audio either way");
    }
}

/// Constant 1.0 `A` and gain `B`, `A` to output 0 and `B` to output 1. With
/// `first`, `A` is described first and feeds `B` with the default fade;
/// otherwise `B` is described first and nothing feeds it.
fn swap(first: bool) -> Description<TestNode> {
    let (a, b) = (id(1), id(2));
    let mut d = Description::new();
    if first {
        d.add(a, TestNode::dc(1.0, 1))
            .add(b, TestNode::gain(1))
            .connect_with(a.port(0), b.port(0), ConnectOptions::new());
    } else {
        d.add(b, TestNode::gain(1)).add(a, TestNode::dc(1.0, 1));
    }
    d.connect_output_with(a.port(0), 0, quiet())
        .connect_output_with(b.port(0), 1, quiet());
    d
}

#[test]
fn a_ghost_edge_against_description_order_is_cut_and_reported() {
    // Plan 2, adopted at 64, removes A -> B and describes B before A. The
    // ghost connection A -> B would fade out over [64, 80).
    // - By levels it is kept: B hears 1.0 fading out.
    // - In description order it runs from A (later) to B (earlier), so it
    //   is cut and reported, and B hears nothing from 64.
    let (a, b) = (id(1), id(2));
    for order in [RunOrder::Levels, RunOrder::Description] {
        let (mut control, mut audio) = engine(ordered(order));
        control.publish(swap(true), When::Asap).expect("compiles");
        render_calls(&mut audio, &[32; 2], 2);
        control.collect();
        let info = control.publish(swap(false), When::Asap).expect("compiles");
        let out = render_calls(&mut audio, &[32], 2).swap_remove(1);
        let want: Vec<f32> = match order {
            RunOrder::Description => {
                assert_eq!(info.cut_connections, 1);
                assert_eq!(info.cut_edges, vec![(a.port(0), b.port(0))]);
                vec![0.0; 32]
            }
            _ => {
                assert_eq!((info.cut_connections, info.fading_connections), (0, 1));
                (0..32_u64)
                    .map(|k| if k < F { fade_out(k, F) } else { 0.0 })
                    .collect()
            }
        };
        assert_bits(&out, &want, &format!("{order:?}"));
    }
}
