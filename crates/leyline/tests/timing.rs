//! When plans take over, and when parameter changes apply.
//!
//! **Plans**
//! - A split inside a block: the old plan runs before the frame and the new
//!   one after, on the same states.
//! - Late adoption, counted.
//! - Adoption at a frame several blocks ahead.
//! - Adoption inside a device block longer than `max_block`.
//!
//! **Parameters**
//! - An offset past a short call carries into the next call.
//! - A change for a node in a waiting plan waits for that plan, and is
//!   clamped to its adoption point.
//! - A change follows its instance into a newer plan that displaced the one
//!   it was sent for.
//! - A full room for timed sends returns `RoomFull` and a full queue returns
//!   `QueueFull`, and each is counted.
//!
//! Fades are off in this file, so every switch is a clean step at its exact
//! frame.

mod common;

use common::{Probe, TestNode, config, id, render};
use leyline::{Audio, Change, Control, Description, SendError, Time, When};

fn engine(block: u32, queue: u32) -> (Control<TestNode>, Audio<TestNode>) {
    let mut c = config(block);
    c.fade_frames = 0;
    c.send_queue_len = queue;
    leyline::new::<TestNode>(c).expect("a valid config")
}

/// Steps parameter 0 of node `node` to `value` at `offset` into the next
/// block, as version 1's `set_param` did.
fn set(
    control: &mut Control<TestNode>,
    node: u128,
    value: f64,
    offset: u32,
) -> Result<(), SendError> {
    control.set_param(id(node), 0, Change::Step(value), Time::NowPlus(offset))
}

/// A constant source `n` at `level`, sent to output 0.
fn one(n: u128, level: f64) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(n), TestNode::dc(level, 1))
        .connect_output(id(n).port(0), 0);
    d
}

/// Renders one call of `frames` frames and returns both output channels.
fn call(audio: &mut Audio<TestNode>, frames: usize) -> Vec<Vec<f32>> {
    render(audio, frames, &[], 2).1
}

/// `a` for the first `k` of `n` frames, then `b`.
fn step(n: usize, k: usize, a: f32, b: f32) -> Vec<f32> {
    (0..n).map(|i| if i < k { a } else { b }).collect()
}

#[test]
fn a_split_inside_a_block_runs_both_plans_on_the_same_states() {
    let p = Probe::new();
    let gain = TestNode::gain(1).with_probe(&p);
    let through = |src: u128, level: f64| {
        let mut d = Description::new();
        d.add(id(src), TestNode::dc(level, 1))
            .add(id(2), gain.clone())
            .connect(id(src).port(0), id(2).port(0))
            .connect_output(id(2).port(0), 0);
        d
    };
    let (mut control, mut audio) = engine(16, 64);
    control
        .publish(through(1, 1.0), When::Asap)
        .expect("compiles");
    for _ in 0..4 {
        call(&mut audio, 16);
    }
    control.collect();
    let s = control.status().frame;
    let addr = p.state_addr();
    let runs = p.runs();

    let info = control
        .publish(through(3, 0.5), When::AtFrame(s + 5))
        .expect("compiles");
    assert_eq!(info.kept_states, 1, "the gain survives");
    let out = call(&mut audio, 16);
    assert_eq!(out[0], step(16, 5, 1.0, 0.5), "the switch is at frame 5");
    assert_eq!(p.runs(), runs + 2, "the gain ran twice in the split block");
    assert_eq!(p.last_frame(), s + 5, "its second run starts at the split");
    assert_eq!(p.state_addr(), addr, "on the same state");

    let got = control.collect();
    assert_eq!(got.last_adopted, Some((info.id, s + 5)));
    assert_eq!(control.status().late_adoptions, 0);
}

#[test]
fn a_late_plan_takes_over_at_the_next_block_and_is_counted() {
    let (mut control, mut audio) = engine(16, 64);
    control.publish(one(1, 1.0), When::Asap).expect("compiles");
    for _ in 0..4 {
        call(&mut audio, 16);
    }
    let s = control.status().frame;
    assert_eq!(s, 64);
    let info = control
        .publish(one(2, 0.5), When::AtFrame(10))
        .expect("compiles");
    let out = call(&mut audio, 16);
    assert_eq!(out[0], vec![0.5; 16], "adopted at the block start");
    let got = control.collect();
    assert_eq!(got.last_adopted, Some((info.id, s)));
    let st = control.status();
    assert_eq!((st.late_adoptions, st.late_frames), (1, s - 10));
}

#[test]
fn a_future_frame_waits_for_its_block() {
    let (mut control, mut audio) = engine(16, 64);
    control.publish(one(1, 1.0), When::Asap).expect("compiles");
    for _ in 0..2 {
        call(&mut audio, 16);
    }
    let s = control.status().frame;
    let info = control
        .publish(one(2, 0.5), When::AtFrame(s + 3 * 16 + 7))
        .expect("compiles");
    for _ in 0..3 {
        assert_eq!(call(&mut audio, 16)[0], vec![1.0; 16]);
        assert_eq!(control.status().pending, Some(info.id), "still waiting");
    }
    assert_eq!(call(&mut audio, 16)[0], step(16, 7, 1.0, 0.5));
    control.collect();
    assert_eq!(control.status().pending, None);
    assert_eq!(control.status().current, Some(info.id));
}

#[test]
fn a_long_device_block_is_split_at_the_adoption_frame() {
    let (mut control, mut audio) = engine(16, 64);
    control.publish(one(1, 1.0), When::Asap).expect("compiles");
    for _ in 0..2 {
        call(&mut audio, 16);
    }
    let s = control.status().frame;
    let info = control
        .publish(one(2, 0.5), When::AtFrame(s + 37))
        .expect("compiles");
    // 50 frames are run as chunks of 16, 16, 16 and 2. The adoption point
    // falls at frame 5 of the third chunk.
    let out = call(&mut audio, 50);
    assert_eq!(out[0], step(50, 37, 1.0, 0.5));
    assert_eq!(control.collect().last_adopted, Some((info.id, s + 37)));
}

#[test]
fn an_offset_past_a_short_call_carries_into_the_next() {
    let (mut control, mut audio) = engine(16, 64);
    control.publish(one(1, 0.5), When::Asap).expect("compiles");
    call(&mut audio, 16);
    set(&mut control, 1, 1.0, 10).expect("sent");
    assert_eq!(call(&mut audio, 4)[0], vec![0.5; 4]);
    assert_eq!(call(&mut audio, 4)[0], vec![0.5; 4]);
    assert_eq!(
        call(&mut audio, 4)[0],
        vec![0.5, 0.5, 1.0, 1.0],
        "frame 10 from the call that received it"
    );
    assert_eq!(call(&mut audio, 4)[0], vec![1.0; 4]);
}

/// Source 1 to output 0, and source 2 at 0.25 to output 1.
fn two() -> Description<TestNode> {
    let mut d = one(1, 0.5);
    d.add(id(2), TestNode::dc(0.25, 1))
        .connect_output(id(2).port(0), 1);
    d
}

#[test]
fn a_change_for_a_waiting_plan_waits_and_is_clamped_to_its_adoption() {
    let (mut control, mut audio) = engine(16, 64);
    control.publish(one(1, 0.5), When::Asap).expect("compiles");
    call(&mut audio, 16);
    let s = control.status().frame;
    control
        .publish(two(), When::AtFrame(s + 16 + 5))
        .expect("compiles");
    set(&mut control, 2, 0.75, 1).expect("held for its plan");
    assert_eq!(call(&mut audio, 16)[1], vec![0.0; 16], "not yet adopted");
    assert_eq!(
        call(&mut audio, 16)[1],
        step(16, 5, 0.0, 0.75),
        "the change holds from the adoption point"
    );
    control.collect();
    assert_eq!(control.status().delivery.params_dropped_gone, 0);
}

#[test]
fn a_change_follows_its_instance_into_a_newer_plan() {
    let (mut control, mut audio) = engine(16, 64);
    control.publish(one(1, 0.5), When::Asap).expect("compiles");
    call(&mut audio, 16);
    let s = control.status().frame;
    control
        .publish(two(), When::AtFrame(s + 16 + 5))
        .expect("compiles");
    set(&mut control, 2, 0.75, 1).expect("sent");
    // A newer plan replaces the one the change was sent for, before the
    // audio side has seen it. Node 2 keeps its instance.
    let info = control
        .publish(two(), When::AtFrame(s + 5))
        .expect("compiles");
    assert_eq!(info.kept_states, 2);
    assert_eq!(
        call(&mut audio, 16)[1],
        step(16, 5, 0.0, 0.75),
        "the change reached the same instance in the newer plan"
    );
    let got = control.collect();
    assert!(
        got.plans_freed >= 1,
        "the replaced plan was freed on control"
    );
    assert_eq!(control.status().delivery.params_dropped_gone, 0);
}

#[test]
fn a_full_room_returns_room_full_and_is_counted() {
    // Room for 2 timed sends; the queue has room for 64.
    let mut c = config(16);
    c.fade_frames = 0;
    c.timed_send_capacity = 2;
    let (mut control, mut audio) = leyline::new::<TestNode>(c).expect("a valid config");
    control.publish(one(1, 0.5), When::Asap).expect("compiles");
    call(&mut audio, 16);
    control.collect();
    let s = control.status().frame;
    control
        .publish(two(), When::AtFrame(s + 64))
        .expect("compiles");

    let full: Result<(), SendError> = Err(SendError::RoomFull);
    assert_eq!(set(&mut control, 2, 0.2, 0), Ok(()));
    assert_eq!(set(&mut control, 2, 0.3, 0), Ok(()));
    assert_eq!(set(&mut control, 2, 0.4, 0), full, "no credit is left");
    assert_eq!(set(&mut control, 1, 0.75, 0), full, "a live node too");
    let st = control.status();
    assert_eq!((st.room_full, st.queue_full), (2, 0));

    // The audio side keeps both changes for their plan, with their credits.
    call(&mut audio, 16);
    assert_eq!(set(&mut control, 2, 0.4, 0), full);
    assert_eq!(control.status().room_full, 3);
    for _ in 0..3 {
        assert_eq!(call(&mut audio, 16)[1], vec![0.0; 16], "still waiting");
    }
    // Adopted at the start of this block. The kept changes apply in send
    // order, so the last one wins.
    let out = call(&mut audio, 16);
    assert_eq!(out[1], vec![0.3; 16]);
    assert_eq!(out[0], vec![0.5; 16]);
    assert_eq!(set(&mut control, 1, 0.75, 0), Ok(()), "credits came back");
    assert_eq!(call(&mut audio, 16)[0], vec![0.75; 16]);
    control.collect();
    let st = control.status();
    assert_eq!(
        st.delivery.params_dropped_gone, 0,
        "nothing was dropped silently"
    );
    assert_eq!(st.queue_full, 0);
}

#[test]
fn a_full_queue_returns_queue_full_and_is_counted() {
    let (mut control, mut audio) = engine(16, 2);
    control.publish(one(1, 0.5), When::Asap).expect("compiles");
    call(&mut audio, 16);
    assert_eq!(set(&mut control, 1, 0.1, 0), Ok(()));
    assert_eq!(set(&mut control, 1, 0.2, 0), Ok(()));
    assert_eq!(set(&mut control, 1, 0.3, 0), Err(SendError::QueueFull));
    let st = control.status();
    assert_eq!((st.queue_full, st.room_full), (1, 0));
    assert_eq!(call(&mut audio, 16)[0], vec![0.2; 16]);
    assert_eq!(set(&mut control, 1, 0.3, 0), Ok(()));
}
