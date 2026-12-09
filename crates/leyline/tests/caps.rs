//! Caps and typed errors.
//!
//! **Refusals.** A refused description returns a typed error, comes back
//! unchanged, and changes nothing: neither the latest plan nor what is
//! heard. `Control::check` gives the same error.
//!
//! **Specific caps tested here**
//! - `FadeCapacity` is refused, and a running fade is never cut short.
//! - The delay caps: length, fixed latency, number of lines and bytes.
//! - The plan pool.
//!
//! **Ghost-edge cuts** are visible in `PlanInfo`.

mod common;

use common::{Kind, TestNode, config, id, render_blocks};
use leyline::{
    Audio, CompileError, Config, ConfigError, Control, Description, Endpoint, Offline, When,
};

/// The fade length of `common::config`.
const F: usize = 16;

fn gout(i: usize) -> f32 {
    let x = core::f64::consts::PI * ((F - 1 - i) as f64 + 0.5) / F as f64;
    (0.5 - 0.5 * x.cos()) as f32
}

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// Publishes `d`, expects a refusal, checks that nothing changed and that
/// `check` agrees, and returns the error.
fn refused(control: &mut Control<TestNode>, d: Description<TestNode>) -> CompileError {
    control.collect();
    let before = control.latest().map(|i| i.id);
    let checked = control.check(&d).err();
    let nodes = d.node_count();
    let e = control.publish(d, When::Asap).expect_err("refused");
    assert_eq!(e.description.node_count(), nodes, "handed back unchanged");
    assert_eq!(control.latest().map(|i| i.id), before, "nothing changed");
    assert_eq!(
        checked.as_ref(),
        Some(&e.error),
        "check agrees with publish"
    );
    e.error
}

#[test]
fn config_errors_are_typed() {
    let r = |c: Config| leyline::new::<TestNode>(c).err();
    assert_eq!(
        r(Config::new(7_000, 64)),
        Some(ConfigError::SampleRate(7_000))
    );
    assert_eq!(r(Config::new(48_000, 0)), Some(ConfigError::MaxBlock(0)));
    let mut c = Config::new(48_000, 64);
    c.plan_depth = 2;
    assert_eq!(r(c), Some(ConfigError::PlanDepth(2)));
    assert!(Offline::<TestNode>::new(Config::new(200_000, 64)).is_err());
}

#[test]
fn description_errors_are_typed_and_change_nothing() {
    let mut cfg = config(16);
    cfg.max_nodes = 3;
    cfg.max_connections = 3;
    cfg.max_channels_per_port = 2;
    let (mut control, mut audio) = engine(cfg);
    let mut good = Description::new();
    good.add(id(1), TestNode::dc(0.5, 1))
        .connect_output(id(1).port(0), 0);
    control.publish(good, When::Asap).expect("compiles");
    // Let the new node's fade-in (F = 16 frames) finish, so that `before`
    // and `after` both hear the steady graph.
    render_blocks(&mut audio, 16, 1, 1);
    let before = render_blocks(&mut audio, 16, 4, 1);

    let mut d = Description::new();
    d.add(id(1), TestNode::gain(1))
        .add(id(2), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect(id(2).port(0), id(1).port(0));
    assert_eq!(
        refused(&mut control, d),
        CompileError::Cycle(vec![id(1), id(2)])
    );

    let mut d = Description::new();
    for n in 1..=4 {
        d.add(id(n), TestNode::dc(0.0, 1));
    }
    assert_eq!(
        refused(&mut control, d),
        CompileError::TooManyNodes { count: 4, cap: 3 }
    );

    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 1));
    for c in 0..2 {
        d.connect_output(id(1).port(0), c);
    }
    d.connect_output(id(1).port(0), 0)
        .connect_output(id(1).port(0), 1);
    assert_eq!(
        refused(&mut control, d),
        CompileError::TooManyConnections { count: 4, cap: 3 }
    );

    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 2))
        .add(id(2), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0));
    assert_eq!(
        refused(&mut control, d),
        CompileError::ChannelMismatch {
            from: Endpoint::NodeOutput(id(1).port(0)),
            to: Endpoint::NodeInput(id(2).port(0)),
            from_channels: 2,
            to_channels: 1,
        }
    );

    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 1))
        .add(id(2), TestNode::gain(1))
        .connect(id(1).port(1), id(2).port(0));
    assert_eq!(
        refused(&mut control, d),
        CompileError::NoSuchPort(Endpoint::NodeOutput(id(1).port(1)))
    );

    // The first problem in description order wins: the unknown node comes
    // before the channel mismatch.
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 2))
        .add(id(2), TestNode::gain(1))
        .connect(id(9).port(0), id(2).port(0))
        .connect(id(1).port(0), id(2).port(0));
    assert_eq!(refused(&mut control, d), CompileError::UnknownNode(id(9)));

    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 2))
        .connect_output(id(1).port(0), 1);
    assert_eq!(
        refused(&mut control, d),
        CompileError::AppChannelOutOfRange(Endpoint::GraphOutput { channel: 1 })
    );

    let mut d = Description::new();
    d.add(id(1), TestNode::gain(1))
        .connect_input(2, id(1).port(0));
    assert_eq!(
        refused(&mut control, d),
        CompileError::AppChannelOutOfRange(Endpoint::GraphInput { channel: 2 })
    );

    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 4));
    assert_eq!(
        refused(&mut control, d),
        CompileError::TooManyChannels(Endpoint::NodeOutput(id(1).port(0)))
    );

    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 1))
        .set_initial_param(id(1), 5, 1.0);
    assert_eq!(
        refused(&mut control, d),
        CompileError::NoSuchParam {
            node: id(1),
            index: 5
        }
    );

    let after = render_blocks(&mut audio, 16, 4, 1);
    assert_eq!(before, after, "what is heard did not change");
}

#[test]
fn too_many_parameters_are_refused() {
    let mut cfg = config(16);
    cfg.max_params_per_node = 0;
    let (mut control, _audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.0, 1));
    assert_eq!(refused(&mut control, d), CompileError::TooManyParams(id(1)));
}

/// A ramp to output 0 and through a delay of `delay` frames to output 1.
fn ramp_through(delay: u32) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp())
        .add(id(2), TestNode::delay(delay))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 1)
        .connect_output(id(1).port(0), 0);
    d
}

#[test]
fn delay_caps_are_refused_by_default() {
    let mut cfg = config(64);
    cfg.max_delay_frames = 100;
    let (mut control, _audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(1), TestNode::ramp())
        .add(id(2), TestNode::delay(200))
        .add(id(3), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect(id(2).port(0), id(3).port(0))
        .connect(id(1).port(0), id(3).port(0))
        .connect_output(id(3).port(0), 0);
    assert_eq!(
        refused(&mut control, d),
        CompileError::DelayTooLong {
            to: Endpoint::NodeInput(id(3).port(0)),
            needed: 200,
            max: 100,
        }
    );

    let mut cfg = config(64);
    cfg.fixed_latency = Some(10);
    let (mut control, _audio) = engine(cfg);
    assert_eq!(
        refused(&mut control, ramp_through(20)),
        CompileError::FixedLatencyExceeded {
            needed: 20,
            fixed: 10
        }
    );

    let mut cfg = config(64);
    cfg.max_delay_lines = 1;
    let (mut control, _audio) = engine(cfg);
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 2))
        .add(id(2), TestNode::new(Kind::Delay { frames: 5 }, 2))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0)
        .connect_output(id(1).port(0), 0);
    assert_eq!(
        refused(&mut control, d),
        CompileError::TooManyDelayLines { count: 2, cap: 1 }
    );

    // Tap 100 needs a ring of next_power_of_two(100 + 64) = 256 frames,
    // which is 1,024 bytes.
    let mut cfg = config(64);
    cfg.max_delay_bytes = 1_000;
    let (mut control, _audio) = engine(cfg);
    assert_eq!(
        refused(&mut control, ramp_through(100)),
        CompileError::DelayMemory {
            needed: 1_024,
            max: 1_000
        }
    );
}

/// Sources 1 and 2 at 1.0, to outputs 0 and 1. Either can be left out.
fn pair(with1: bool, with2: bool) -> Description<TestNode> {
    let mut d = Description::new();
    if with1 {
        d.add(id(1), TestNode::dc(1.0, 1))
            .connect_output(id(1).port(0), 0);
    }
    if with2 {
        d.add(id(2), TestNode::dc(1.0, 1))
            .connect_output(id(2).port(0), 1);
    }
    d
}

#[test]
fn full_fading_capacity_refuses_and_never_cuts_a_fade_short() {
    let mut cfg = config(8);
    cfg.max_fading_nodes = 1;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(pair(true, true), When::Asap)
        .expect("compiles");
    render_blocks(&mut audio, 8, 6, 2);

    assert_eq!(
        refused(&mut control, pair(false, false)),
        CompileError::FadeCapacity {
            nodes: 2,
            connections: 2
        },
        "two ghosts would fade, and there is room for one"
    );

    let info = control
        .publish(pair(false, true), When::Asap)
        .expect("one ghost fits");
    assert_eq!(info.fading_nodes, 1);
    assert_eq!(
        refused(&mut control, pair(false, false)),
        CompileError::FadeCapacity {
            nodes: 2,
            connections: 2
        },
        "the first ghost is still fading"
    );

    let out = render_blocks(&mut audio, 8, 4, 2);
    for (i, &s) in out[0].iter().enumerate() {
        let want = if i < F { gout(i) } else { 0.0 };
        assert_eq!(s.to_bits(), want.to_bits(), "the fade completes, frame {i}");
    }
    assert_eq!(out[1], vec![1.0; 32], "source 2 is untouched");
    assert_eq!(control.collect().states_dropped, 1);

    let info = control
        .publish(pair(false, false), When::Asap)
        .expect("room again");
    assert_eq!((info.fading_nodes, info.fading_connections), (1, 1));
}

#[test]
fn the_plan_pool_is_a_cap() {
    let mut cfg = config(16);
    cfg.plan_depth = 3;
    let (mut control, mut audio) = engine(cfg);
    control
        .publish(pair(true, false), When::Asap)
        .expect("plan 1");
    render_blocks(&mut audio, 16, 1, 2);
    control
        .publish(pair(true, false), When::AtFrame(1 << 40))
        .expect("plan 2");
    render_blocks(&mut audio, 16, 1, 2);
    control
        .publish(pair(true, false), When::AtFrame(1 << 40))
        .expect("plan 3");
    // The runner holds plans 1 and 2, and plan 3 waits in the mailbox.
    assert_eq!(control.status().plans_in_flight, 3);
    assert_eq!(
        refused(&mut control, pair(true, false)),
        CompileError::PlanPoolExhausted
    );
    // The runner takes plan 3 and returns plan 2.
    render_blocks(&mut audio, 16, 1, 2);
    control
        .publish(pair(true, false), When::Asap)
        .expect("a place is free again");
}

#[test]
fn ghost_edges_that_would_close_a_cycle_are_cut_and_reported() {
    let (mut control, mut audio) = engine(config(16));
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 1))
        .add(id(2), TestNode::gain(1))
        .add(id(3), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect(id(2).port(0), id(3).port(0))
        .connect_output(id(3).port(0), 0);
    control.publish(d, When::Asap).expect("compiles");
    render_blocks(&mut audio, 16, 4, 1);

    // The two gains swap places, so the old 2 -> 3 connection would close a
    // cycle with the new 3 -> 2.
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 1))
        .add(id(2), TestNode::gain(1))
        .add(id(3), TestNode::gain(1))
        .connect(id(1).port(0), id(3).port(0))
        .connect(id(3).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0);
    let info = control.publish(d, When::Asap).expect("compiles");
    assert_eq!(info.cut_connections, 1);
    assert_eq!(info.cut_edges, vec![(id(2).port(0), id(3).port(0))]);
    assert_eq!(
        info.fading_connections, 2,
        "the old 1 -> 2 and 3 -> output still fade out"
    );
    let out = render_blocks(&mut audio, 16, 4, 1);
    assert!(out[0].iter().all(|s| s.is_finite()));
    assert_eq!(&out[0][F..], &[0.5; 64 - F][..], "the new route settles");
}
