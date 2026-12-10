//! `Config::silent_turn` (addition 2): which connections take a turn when an
//! input port is summed.
//!
//! **The rule stated** (docs of `ConnectOptions` and `SilentTurn`):
//! - a fresh delayed connection under `FreshLine::Silence` that reads its
//!   zeroed line is **sounding**: it is copied as `+0.0` in its turn, under
//!   both values;
//! - a connection *waiting* for its line to grow is skipped under `Skip`,
//!   and takes a `+0.0` turn under `WriteZero`;
//! - a connection whose fade-out has ended (`Gone`) takes no turn under
//!   either value.
//!
//! The port is read through a `Bits` node, so `+0.0` shows as `0.0` and
//! `-0.0` as `2147483648.0`.

mod common;

use common::{TestNode, assert_bits, config, id, quiet, render_calls};
use leyline::{Audio, Config, Control, Description, SilentTurn, When};

/// `-0.0` as the `Bits` node shows it.
const NEG: f32 = 2_147_483_648.0;
/// `+0.0` as the `Bits` node shows it.
const POS: f32 = 0.0;

const TURNS: [SilentTurn; 2] = [SilentTurn::Skip, SilentTurn::WriteZero];

fn engine(cfg: Config) -> (Control<TestNode>, Audio<TestNode>) {
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// Constant `-0.0` source `Z` into delay `X` (10 frames), which feeds port 0
/// of `Bits` node `B`; `B` goes to output 0. With `fresh`, `Z` also feeds
/// `B` directly, described first, so it is first in summation order: its
/// tap is 10 to line up with `X`, on a line that is fresh in that plan.
fn t1(fresh: bool) -> Description<TestNode> {
    let (z, x, b) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(z, TestNode::dc(-0.0, 1))
        .add(x, TestNode::delay(10))
        .add(b, TestNode::bits())
        .connect_with(z.port(0), x.port(0), quiet());
    if fresh {
        d.connect_with(z.port(0), b.port(0), quiet());
    }
    d.connect_with(x.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 0, quiet());
    d
}

#[test]
fn fresh_silence_line_is_sounding_t1() {
    // Plan 1 from 0: B reads X directly. X's own ring is zeroed for its
    // first 10 frames (+0.0), then carries Z's -0.0.
    //
    // Plan 2 adopted at 64 adds the fresh connection Z -> B at tap 10.
    // For [64, 74) it reads its zeroed line: +0.0 is copied first, then
    // X's -0.0 is added, and +0.0 + -0.0 = +0.0. From 74 the line carries
    // -0.0: -0.0 + -0.0 = -0.0. The same under both values, because the
    // fresh connection sounds.
    for turn in TURNS {
        let mut cfg = config(32);
        cfg.silent_turn = turn;
        let (mut control, mut audio) = engine(cfg);
        control.publish(t1(false), When::Asap).expect("compiles");
        let mut out = render_calls(&mut audio, &[32; 2], 2).swap_remove(0);
        let info = control.publish(t1(true), When::Asap).expect("compiles");
        assert_eq!(info.delay_lines, 1, "the fresh line on Z");
        assert_eq!(info.grown_lines, 0, "nothing waits");
        out.extend(render_calls(&mut audio, &[32; 2], 2).swap_remove(0));
        let want: Vec<f32> = (0..128_u64)
            .map(|t| match t {
                0..10 | 64..74 => POS,
                _ => NEG,
            })
            .collect();
        assert_bits(&out, &want, &format!("{turn:?}"));
        assert_eq!(out[64].to_bits(), 0x0000_0000, "{turn:?}");
        assert_eq!(control.status().fill_crossfades, 0);
    }
}

/// Constant `-0.0` source `Z`.
/// - `Z -> X` (delay 1,000) `-> B` (`Bits`) `->` output 0;
/// - `Z -> Y` (delay 10) `-> W` (gain) and `Z -> W` at tap 10, so `Z` has a
///   line at tap 10; `W ->` output 1.
///
/// With `fresh`, `Z -> B` is added first in `B`'s summation order. It needs
/// tap 1,000 on `Z`'s line, which must grow: the connection waits.
fn waiting(fresh: bool) -> Description<TestNode> {
    let (z, x, b, y, w) = (id(1), id(2), id(3), id(4), id(5));
    let mut d = Description::new();
    d.add(z, TestNode::dc(-0.0, 1))
        .add(x, TestNode::delay(1_000))
        .add(b, TestNode::bits())
        .add(y, TestNode::delay(10))
        .add(w, TestNode::gain(1))
        .connect_with(z.port(0), x.port(0), quiet());
    if fresh {
        d.connect_with(z.port(0), b.port(0), quiet());
    }
    d.connect_with(x.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 0, quiet())
        .connect_with(z.port(0), y.port(0), quiet())
        .connect_with(y.port(0), w.port(0), quiet())
        .connect_with(z.port(0), w.port(0), quiet())
        .connect_output_with(w.port(0), 1, quiet());
    d
}

#[test]
fn waiting_edge_takes_a_zero_turn() {
    // X carries -0.0 from frame 1,000. Plan 2 is adopted at 1,024. Z's
    // line grows from a ring of 128 frames (tap 10 + one block) to one for
    // tap 1,000: a copy of 128 frames, 2 blocks, so the new connection
    // waits through [1024, 1088).
    // - Skip: it is skipped, and X's -0.0 is copied: -0.0.
    // - WriteZero: +0.0 is copied in its turn, then -0.0 added: +0.0.
    // From 1,088 it reads its grown line at tap 1,000: frames from 88,
    // before the copied history (from 896), so zeros, and +0.0 under both.
    for turn in TURNS {
        let mut cfg = config(64);
        cfg.silent_turn = turn;
        let (mut control, mut audio) = engine(cfg);
        control.publish(waiting(false), When::Asap).expect("compiles");
        render_calls(&mut audio, &[64; 16], 2);
        control.collect();
        let info = control
            .publish(waiting(true), When::Asap)
            .expect("compiles");
        assert_eq!(info.growth_blocks, 2, "{turn:?}");
        let out = render_calls(&mut audio, &[64; 2], 2).swap_remove(0);
        let wait = if turn == SilentTurn::Skip { NEG } else { POS };
        let mut want = vec![wait; 64];
        want.extend([POS; 64]);
        assert_bits(&out, &want, &format!("{turn:?}"));
        if turn == SilentTurn::WriteZero {
            assert_eq!(out[0].to_bits(), 0x0000_0000);
        }
    }
}

/// Constant `-0.0` source `Z` into `Bits` node `B` (quiet), and, with
/// `with_g`, constant 1.0 `G` into `B` with the default fade. `B` goes to
/// output 0.
fn gone(with_g: bool) -> Description<TestNode> {
    let (z, g, b) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(z, TestNode::dc(-0.0, 1))
        .add(b, TestNode::bits())
        .connect_with(z.port(0), b.port(0), quiet());
    if with_g {
        d.add(g, TestNode::dc(1.0, 1))
            .connect(g.port(0), b.port(0));
    }
    d.connect_output_with(b.port(0), 0, quiet());
    d
}

#[test]
fn gone_edge_takes_no_turn() {
    // G is removed by a plan adopted at 64: its connection fades out over
    // [64, 80). The same plan is published again at 72, before control
    // knows the fade has ended, so the ghost connection is still in the
    // plan when it reaches Gone at 80. From then on B's port has Z's
    // connection (copied first: -0.0) and a Gone connection, which takes
    // no turn: -0.0 under both values.
    for turn in TURNS {
        let mut cfg = config(8);
        cfg.silent_turn = turn;
        let (mut control, mut audio) = engine(cfg);
        control.publish(gone(true), When::Asap).expect("compiles");
        render_calls(&mut audio, &[8; 8], 2);
        control.collect();
        control.publish(gone(false), When::Asap).expect("compiles");
        render_calls(&mut audio, &[8], 2);
        let info = control
            .publish(gone(false), When::Asap)
            .expect("compiles");
        assert_eq!(
            (info.fading_nodes, info.fading_connections),
            (1, 1),
            "{turn:?}: the ghost is still in the plan"
        );
        let out = render_calls(&mut audio, &[8; 6], 2).swap_remove(0);
        assert_bits(&out[8..], &[NEG; 40], &format!("{turn:?}"));
    }
}
