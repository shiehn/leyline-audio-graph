//! Combining several connections into one input port (§1.7.1), and what
//! splits runs (§1.7.2).
//!
//! The `Bits` node shows the bit pattern of its input as a value, so a
//! `-0.0` it reads comes out as `2147483648.0` and a `+0.0` as `0.0`. The
//! sign of a sum then survives the application output, which by itself
//! turns a lone `-0.0` into `+0.0`.

mod common;

use common::{
    EvNode, Log, Rec, TestNode, assert_bits, bits, config, ev, ev_config, id, param, quiet,
    render_calls,
};
use leyline::{Audio, Change, Config, Control, Description, Time, When};

/// `-0.0` as the `Bits` node shows it.
const NEG: f32 = 2_147_483_648.0;

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

#[test]
fn lone_negative_zero_kept() {
    let (z, z2, b) = (id(1), id(2), id(3));

    // Direct: one settled connection, read in place.
    let mut direct = Description::new();
    direct
        .add(z, TestNode::dc(-0.0, 1))
        .add(b, TestNode::bits())
        .connect_with(z.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 0, quiet());

    // Mix: one connection that fades in. During the fade, `g × -0.0` is
    // `-0.0` and is copied; after it, the unity read is a plain copy.
    let mut fading = Description::new();
    fading
        .add(z, TestNode::dc(-0.0, 1))
        .add(b, TestNode::bits())
        .connect(z.port(0), b.port(0))
        .connect_output_with(b.port(0), 0, quiet());

    // Mix: two connections of -0.0: -0.0 copied, then -0.0 + -0.0 = -0.0.
    let mut two = Description::new();
    two.add(z, TestNode::dc(-0.0, 1))
        .add(z2, TestNode::dc(-0.0, 1))
        .add(b, TestNode::bits())
        .connect_with(z.port(0), b.port(0), quiet())
        .connect_with(z2.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 0, quiet());

    for (name, d) in [("direct", direct), ("one fading", fading), ("two", two)] {
        let (mut control, mut audio) = engine(config(16));
        control.publish(d, When::Asap).expect("compiles");
        let out = render_calls(&mut audio, &[16; 4], 2).swap_remove(0);
        assert_bits(&out, &[NEG; 64], name);
    }
}

#[test]
fn negative_zero_becomes_positive_at_an_app_output() {
    // The same -0.0 straight to output 0, and through `Bits` to output 1.
    let (z, b) = (id(1), id(2));
    let mut d = Description::new();
    d.add(z, TestNode::dc(-0.0, 1))
        .add(b, TestNode::bits())
        .connect_output_with(z.port(0), 0, quiet())
        .connect_with(z.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 1, quiet());
    let (mut control, mut audio) = engine(config(16));
    control.publish(d, When::Asap).expect("compiles");
    let outs = render_calls(&mut audio, &[16; 4], 2);
    assert_eq!(bits(&outs[0]), vec![0_u32; 64], "+0.0 at the application");
    assert_bits(&outs[1], &[NEG; 64], "-0.0 on the node input");
}

#[test]
fn summation_follows_description_order() {
    // 1e8 is exact in f32, and its spacing there is 8, so 1e8 + 1 = 1e8.
    // - Order 1e8, 1, -1e8: (1e8 + 1) - 1e8 = 0.
    // - Order 1e8, -1e8, 1: (1e8 - 1e8) + 1 = 1.
    let (a, c, e, g) = (id(1), id(2), id(3), id(4));
    for (order, want) in [([a, c, e], 0.0_f32), ([a, e, c], 1.0)] {
        let mut d = Description::new();
        d.add(a, TestNode::dc(1e8, 1))
            .add(c, TestNode::dc(1.0, 1))
            .add(e, TestNode::dc(-1e8, 1))
            .add(g, TestNode::gain(1));
        for src in order {
            d.connect_with(src.port(0), g.port(0), quiet());
        }
        d.connect_output_with(g.port(0), 0, quiet());
        let (mut control, mut audio) = engine(config(16));
        control.publish(d, When::Asap).expect("compiles");
        let out = render_calls(&mut audio, &[16; 2], 2).swap_remove(0);
        assert_bits(&out, &[want; 32], &format!("summed in order {want}"));
    }
}

#[test]
fn events_and_params_do_not_split_runs() {
    // A parameter change at 40 and an event at 50 lie inside the run
    // [0, 64); an event at 90 and a change at 100 inside [64, 128). Each
    // block is still one run of 64 frames. Within a run, the node logs its
    // parameter events first, then its event inputs.
    let (log, runs) = (Log::new(16), Rec::new(16));
    let n = id(1);
    let (mut control, mut audio) =
        leyline::new::<EvNode>(ev_config(64)).expect("a valid config");
    let mut d = Description::new();
    d.add(n, EvNode::sink(&log).with_params(1).with_runs(&runs))
        .connect_sends(n.port(0))
        .connect_output(n.port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    control
        .set_param(n, 0, Change::Step(0.5), Time::Processing(40))
        .expect("queued");
    control.send(n, 0, 1, Time::Processing(50)).expect("queued");
    control.send(n, 0, 2, Time::Processing(90)).expect("queued");
    control
        .set_param(n, 0, Change::Step(0.25), Time::Processing(100))
        .expect("queued");
    render_calls(&mut audio, &[64; 3], 2);
    let got: Vec<(u64, u64)> = runs.take().iter().map(|w| (w[0], w[1])).collect();
    assert_eq!(got, vec![(0, 64), (64, 64), (128, 64)], "one run per block");
    assert_eq!(
        log.take(),
        vec![
            param(40, 0, 0.5, 0),
            ev(50, 1),
            param(100, 0, 0.25, 0),
            ev(90, 2),
        ]
    );
}
