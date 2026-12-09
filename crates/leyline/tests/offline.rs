//! Offline output equals live output, bit for bit, under the documented
//! conditions.
//!
//! **The two engines**
//! - The *live* engine runs its audio half on a separate thread. Each call is
//!   requested over a channel, so the plan and parameter hand-overs really
//!   cross threads.
//! - The *offline* engine renders through `Offline::render` on this thread.
//!
//! **The script.** Both run the same script:
//! - the same `When::AtFrame` adoption frames, several of them inside a
//!   block;
//! - the same parameter changes before the same calls;
//! - the same sequence of call lengths, some longer than `max_block`;
//! - the same inputs.
//!
//! **What it exercises:** fades, ghosts, incompatible crossfades, delay lines
//! on node ports and on application inputs, growth, retaps and
//! parameters.

mod common;

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use common::{TestNode, bits, config, id, render};
use leyline::{Audio, Change, Config, Control, Description, Offline, Time, When};

fn cfg() -> Config {
    let mut c = config(64);
    c.fade_frames = 24;
    c
}

/// The description at each stage of the script.
///
/// **Every stage**
/// - Source 1 (stereo) through gain 2 goes to outputs 0 and 1.
/// - Input 0 through gain 5 goes to output 1.
/// - Input 1 goes into gain 6, which goes to output 1.
///
/// **Stage 1:** ramp 3 through delay 4 (10 frames) into gain 6. Input 1 is
/// delayed by 10 on an application-input line.
///
/// **Stage 2:** delay 4 becomes 100 frames. That is an incompatible change,
/// so it crossfades through a ghost, and the input line grows.
///
/// **Stage 3:** 3 and 4 leave, and impulse 7 feeds gain 6. Input 1 retaps
/// to 0.
fn stage(n: u8) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 2))
        .add(id(2), TestNode::gain(2))
        .add(id(5), TestNode::gain(1))
        .add(id(6), TestNode::gain(1))
        .connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0)
        .connect_input(0, id(5).port(0))
        .connect_output(id(5).port(0), 1)
        .connect_input(1, id(6).port(0))
        .connect_output(id(6).port(0), 1);
    match n {
        1 | 2 => {
            let delay = if n == 1 { 10 } else { 100 };
            d.add(id(3), TestNode::ramp())
                .add(id(4), TestNode::delay(delay))
                .connect(id(3).port(0), id(4).port(0))
                .connect(id(4).port(0), id(6).port(0));
        }
        _ => {
            d.add(id(7), TestNode::impulse(1_500))
                .connect(id(7).port(0), id(6).port(0));
        }
    }
    d
}

/// Deterministic input channels for frames `start ..`.
fn inputs(start: u64, frames: usize) -> Vec<Vec<f32>> {
    let a = (0..frames)
        .map(|i| {
            let f = start + i as u64;
            ((f * 7 % 23) as f32 - 11.0) / 16.0
        })
        .collect();
    let b = (0..frames)
        .map(|i| ((start + i as u64) as f64 * 0.01).sin() as f32)
        .collect();
    vec![a, b]
}

/// One way of running the script.
trait Driver {
    fn control(&mut self) -> &mut Control<TestNode>;
    fn call(&mut self, frames: usize, inputs: Vec<Vec<f32>>) -> Vec<Vec<f32>>;
}

struct Off(Offline<TestNode>);

impl Driver for Off {
    fn control(&mut self) -> &mut Control<TestNode> {
        &mut self.0.control
    }

    fn call(&mut self, frames: usize, inputs: Vec<Vec<f32>>) -> Vec<Vec<f32>> {
        render(&mut self.0, frames, &inputs, 2).1
    }
}

type Request = (usize, Vec<Vec<f32>>);

/// A live engine with its audio half on another thread.
struct Live {
    control: Control<TestNode>,
    requests: Sender<Request>,
    replies: Receiver<Vec<Vec<f32>>>,
    player: JoinHandle<Audio<TestNode>>,
}

impl Live {
    fn new() -> Self {
        let (control, mut audio) = leyline::new::<TestNode>(cfg()).expect("a valid config");
        let (requests, rx) = mpsc::channel::<Request>();
        let (tx, replies) = mpsc::channel::<Vec<Vec<f32>>>();
        let player = thread::spawn(move || {
            for (frames, ins) in rx {
                let (_, outs) = render(&mut audio, frames, &ins, 2);
                if tx.send(outs).is_err() {
                    break;
                }
            }
            audio
        });
        Live {
            control,
            requests,
            replies,
            player,
        }
    }

    fn finish(self) {
        let Live {
            control,
            requests,
            replies,
            player,
        } = self;
        drop(requests);
        let audio = player.join().expect("the audio thread panicked");
        drop(replies);
        control.shutdown().expect("the audio thread has stopped");
        drop(audio);
    }
}

impl Driver for Live {
    fn control(&mut self) -> &mut Control<TestNode> {
        &mut self.control
    }

    fn call(&mut self, frames: usize, inputs: Vec<Vec<f32>>) -> Vec<Vec<f32>> {
        self.requests
            .send((frames, inputs))
            .expect("the audio thread is alive");
        self.replies.recv().expect("the audio thread replied")
    }
}

/// Call lengths, some longer than `max_block` (64).
const SIZES: [usize; 8] = [64, 100, 17, 128, 1, 200, 63, 65];

/// The rendered output so far.
struct Tape {
    frame: u64,
    k: usize,
    out: Vec<Vec<f32>>,
}

impl Tape {
    fn run<D: Driver>(&mut self, d: &mut D, calls: usize) {
        for _ in 0..calls {
            let n = SIZES[self.k % SIZES.len()];
            self.k += 1;
            let outs = d.call(n, inputs(self.frame, n));
            for (a, c) in self.out.iter_mut().zip(outs) {
                a.extend(c);
            }
            self.frame += n as u64;
        }
    }
}

fn session<D: Driver>(d: &mut D) -> Vec<Vec<f32>> {
    let mut t = Tape {
        frame: 0,
        k: 0,
        out: vec![Vec::new(), Vec::new()],
    };
    t.run(d, 1);
    let at = t.frame + 37;
    d.control()
        .publish(stage(1), When::AtFrame(at))
        .expect("stage 1");
    t.run(d, 6);
    d.control()
        .set_param(id(2), 0, Change::Step(0.25), Time::NowPlus(5))
        .expect("a change");
    d.control()
        .set_param(id(5), 0, Change::Step(2.0), Time::NowPlus(30))
        .expect("a change");
    t.run(d, 6);
    let at = t.frame + 50;
    d.control()
        .publish(stage(2), When::AtFrame(at))
        .expect("stage 2");
    d.control()
        .set_param(id(6), 0, Change::Step(0.5), Time::NowPlus(3))
        .expect("a change");
    t.run(d, 10);
    let at = t.frame + 3;
    d.control()
        .publish(stage(3), When::AtFrame(at))
        .expect("stage 3");
    t.run(d, 10);
    let at = t.frame + 150;
    d.control()
        .publish(stage(1), When::AtFrame(at))
        .expect("stage 1 again");
    d.control()
        .set_param(id(2), 0, Change::Step(0.75), Time::NowPlus(63))
        .expect("a change");
    t.run(d, 12);
    t.out
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn offline_equals_live_bit_for_bit() {
    let mut live = Live::new();
    let live_out = session(&mut live);
    live.finish();

    let mut off = Off(Offline::new(cfg()).expect("a valid config"));
    let off_out = session(&mut off);
    assert_eq!(off.0.control.status().late_adoptions, 0);

    for (c, (l, o)) in live_out.iter().zip(&off_out).enumerate() {
        assert_eq!(l.len(), o.len());
        assert!(o.iter().all(|s| s.is_finite()), "channel {c} is finite");
        assert!(o.iter().any(|&s| s != 0.0), "channel {c} carries signal");
        let (lb, ob) = (bits(l), bits(o));
        if let Some(i) = lb.iter().zip(&ob).position(|(a, b)| a != b) {
            panic!(
                "channel {c} differs first at frame {i}: live {} offline {}",
                l[i], o[i]
            );
        }
    }

    let mut again = Off(Offline::new(cfg()).expect("a valid config"));
    let again_out = session(&mut again);
    for (a, b) in again_out.iter().zip(&off_out) {
        assert_eq!(bits(a), bits(b), "offline is deterministic");
    }
}
