//! Random graphs, sends and retractions under random block cuts, checked
//! against a small reference model.
//!
//! **The guarantee checked** (crate docs; design note 1.8): delivered events
//! are the same whatever the block cuts, provided that
//! 1. every send arrives before it is due;
//! 2. no buffer refuses a push or defers an item;
//! 3. adoptions use `When::AtFrame`.
//!
//! Here every message is queued before the first block, every send is due at
//! frame 200 or later, the caps are far above what a case can use (and the
//! test asserts no refusal, deferral, lateness or hold), and the single plan
//! is adopted with `When::AtFrame(0)`.
//!
//! **The model.** Every node is a relay that logs and forwards each event of
//! its input at the same frame. For each node, `t(v)` is the latest of
//! `t(u) + latency(u)` over its event feeds, `L` the latest
//! `t(v) + latency(v)` over nodes sent to the output, and the lead
//! `L - t(v)` for a node that reaches an output, 0 otherwise. A connection
//! `u -> v` delays by `t(v) - t(u) - latency(u)`. A retraction takes back
//! the earlier sends of its scope whose frame, of its kind of time, is at
//! or after its own. A node's items are ordered by frame, then feed
//! position, then order within the feed.
//!
//! Seeded and deterministic: a fixed number of cases.

mod common;

use std::sync::Arc;

use common::{EvNode, Log, What, ev_config, id, render};
use leyline::{PushStats, Retract, Time, When};

const CASES: usize = 40;
const LATENCIES: [u32; 5] = [0, 0, 3, 17, 40];
const END: usize = 3_500;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Copy, Clone, Debug)]
enum Feed {
    Sends,
    From(usize),
}

#[derive(Copy, Clone, Debug)]
enum Msg {
    Send { node: usize, code: u32, at: Time },
    Retract { node: Option<usize>, from: Time },
}

struct Case {
    lat: Vec<u32>,
    out: Vec<bool>,
    feeds: Vec<Vec<Feed>>,
    msgs: Vec<Msg>,
}

/// (frame, feed, code) for each item a node saw.
type Seen = Vec<(u64, u16, u32)>;

/// `t(v)` and the lead of every node.
fn timing(lat: &[u32], out: &[bool], feeds: &[Vec<Feed>]) -> (Vec<u64>, Vec<u64>) {
    let n = lat.len();
    let mut t = vec![0_u64; n];
    for (v, fs) in feeds.iter().enumerate() {
        for f in fs {
            if let Feed::From(u) = *f {
                t[v] = t[v].max(t[u] + u64::from(lat[u]));
            }
        }
    }
    let total = (0..n)
        .filter(|&v| out[v])
        .map(|v| t[v] + u64::from(lat[v]))
        .max()
        .unwrap_or(0);
    let mut reach = out.to_vec();
    for v in (0..n).rev() {
        for w in v + 1..n {
            let feeds_w = feeds[w]
                .iter()
                .any(|f| matches!(f, Feed::From(u) if *u == v));
            if reach[w] && feeds_w {
                reach[v] = true;
            }
        }
    }
    let lead = (0..n)
        .map(|v| if reach[v] { total - t[v] } else { 0 })
        .collect();
    (t, lead)
}

fn generate(rng: &mut Rng, next_code: &mut u32) -> Case {
    let n = 2 + rng.below(6) as usize;
    let lat: Vec<u32> = (0..n)
        .map(|_| LATENCIES[rng.below(LATENCIES.len() as u64) as usize])
        .collect();
    let out: Vec<bool> = (0..n).map(|_| rng.chance(50)).collect();
    let mut feeds: Vec<Vec<Feed>> = Vec::with_capacity(n);
    for v in 0..n {
        let mut fs = Vec::new();
        for u in 0..v {
            if rng.chance(35) {
                fs.push(Feed::From(u));
            }
        }
        if v == 0 || rng.chance(60) {
            fs.push(Feed::Sends);
        }
        for i in (1..fs.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            fs.swap(i, j);
        }
        feeds.push(fs);
    }
    let (_, lead) = timing(&lat, &out, &feeds);
    let fed: Vec<usize> = (0..n)
        .filter(|&v| feeds[v].iter().any(|f| matches!(f, Feed::Sends)))
        .collect();
    let mut msgs = Vec::new();
    for _ in 0..40 {
        if rng.chance(85) {
            let node = fed[rng.below(fed.len() as u64) as usize];
            let p = 200 + rng.below(2_300);
            let at = if rng.chance(50) {
                Time::Heard(p + lead[node])
            } else {
                Time::Processing(p)
            };
            *next_code += 1;
            msgs.push(Msg::Send {
                node,
                code: *next_code,
                at,
            });
        } else {
            let node = rng
                .chance(50)
                .then(|| fed[rng.below(fed.len() as u64) as usize]);
            let f = 200 + rng.below(2_600);
            let from = if rng.chance(50) {
                Time::Heard(f)
            } else {
                Time::Processing(f)
            };
            msgs.push(Msg::Retract { node, from });
        }
    }
    Case {
        lat,
        out,
        feeds,
        msgs,
    }
}

struct Live {
    node: usize,
    code: u32,
    heard: u64,
    proc: u64,
    idx: usize,
    alive: bool,
}

/// What the model says each node sees.
fn expect(case: &Case) -> Vec<Seen> {
    let n = case.lat.len();
    let (t, lead) = timing(&case.lat, &case.out, &case.feeds);
    let mut sends: Vec<Live> = Vec::new();
    for (idx, m) in case.msgs.iter().enumerate() {
        match *m {
            Msg::Send { node, code, at } => {
                let (heard, proc) = match at {
                    Time::Heard(h) => (h, h - lead[node]),
                    Time::Processing(p) => (p + lead[node], p),
                    _ => unreachable!("only absolute times"),
                };
                sends.push(Live {
                    node,
                    code,
                    heard,
                    proc,
                    idx,
                    alive: true,
                });
            }
            Msg::Retract { node, from } => {
                for s in sends.iter_mut() {
                    if !s.alive || !node.is_none_or(|x| x == s.node) {
                        continue;
                    }
                    let hit = match from {
                        Time::Heard(h) => s.heard >= h,
                        Time::Processing(p) => s.proc >= p,
                        _ => unreachable!("only absolute times"),
                    };
                    if hit {
                        s.alive = false;
                    }
                }
            }
        }
    }
    let mut logs: Vec<Seen> = Vec::with_capacity(n);
    for v in 0..n {
        let mut items: Vec<(u64, u16, usize, u32)> = Vec::new();
        for (fi, f) in case.feeds[v].iter().enumerate() {
            let feed = fi as u16;
            match *f {
                Feed::Sends => {
                    let mut mine: Vec<&Live> =
                        sends.iter().filter(|s| s.alive && s.node == v).collect();
                    mine.sort_by_key(|s| (s.proc, s.idx));
                    for (r, s) in mine.iter().enumerate() {
                        items.push((s.proc, feed, r, s.code));
                    }
                }
                Feed::From(u) => {
                    let tap = t[v] - (t[u] + u64::from(case.lat[u]));
                    for (r, &(frame, _, code)) in logs[u].iter().enumerate() {
                        items.push((frame + tap, feed, r, code));
                    }
                }
            }
        }
        items.sort_unstable();
        logs.push(
            items
                .into_iter()
                .map(|(frame, feed, _, code)| (frame, feed, code))
                .collect(),
        );
    }
    logs
}

/// Runs `case` with block cuts drawn from `cuts`.
fn run(case: &Case, lead: &[u64], cuts: &mut Rng) -> Vec<Seen> {
    let mut cfg = ev_config(64);
    cfg.max_events_per_output = 4_096;
    cfg.max_events_per_input = 4_096;
    cfg.delayed_events_per_connection = 4_096;
    cfg.timed_send_capacity = 512;
    cfg.send_queue_len = 512;
    cfg.seek_queue_len = 1;
    let (mut control, mut audio) = leyline::new::<EvNode>(cfg).expect("a valid config");
    let n = case.lat.len();
    let logs: Vec<Arc<Log>> = (0..n).map(|_| Log::new(8_192)).collect();
    let nid = |v: usize| id(100 + v as u128);
    let mut d = leyline::Description::new();
    for (v, log) in logs.iter().enumerate() {
        let mut x = EvNode::relay().logged(log).with_latency(case.lat[v]);
        if case.out[v] {
            x = x.with_audio_out();
        }
        d.add(nid(v), x);
    }
    for (v, fs) in case.feeds.iter().enumerate() {
        for f in fs {
            match *f {
                Feed::Sends => {
                    d.connect_sends(nid(v).port(0));
                }
                Feed::From(u) => {
                    d.connect_events(nid(u).port(0), nid(v).port(0));
                }
            }
        }
        if case.out[v] {
            d.connect_output(nid(v).port(0), 0);
        }
    }
    control.publish(d, When::AtFrame(0)).expect("compiles");
    for (v, &l) in lead.iter().enumerate() {
        assert_eq!(control.lead(nid(v)), Some(l), "the lead of node {v}");
    }
    for m in &case.msgs {
        match *m {
            Msg::Send { node, code, at } => {
                control.send(nid(node), 0, code, at).expect("queued");
            }
            Msg::Retract { node, from } => {
                let r = match node {
                    Some(v) => Retract::node(nid(v), from),
                    None => Retract::all(from),
                };
                control.retract(r).expect("queued");
            }
        }
    }
    let mut frame = 0;
    while frame < END {
        let k = 1 + cuts.below(200) as usize;
        let _ = render(&mut audio, k, &[], 2);
        frame += k;
        control.collect();
    }
    let s = control.status();
    assert_eq!(s.pushes, PushStats::default(), "no push was refused");
    let d = s.delivery;
    assert_eq!(
        (d.events_late, d.events_deferred, d.events_held_for_order),
        (0, 0, 0),
        "inside the guarantee's conditions"
    );
    assert_eq!((s.queue_full, s.room_full), (0, 0));
    logs.iter()
        .map(|log| {
            log.take()
                .into_iter()
                .map(|it| {
                    assert!(!it.late && !it.deferred, "{it:?}");
                    let What::Event(code) = it.what else {
                        panic!("only events: {it:?}");
                    };
                    (it.frame, it.feed, code)
                })
                .collect()
        })
        .collect()
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn delivery_matches_the_reference_model_whatever_the_block_cuts() {
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut code = 0;
    for case_no in 0..CASES {
        let case = generate(&mut rng, &mut code);
        let (_, lead) = timing(&case.lat, &case.out, &case.feeds);
        let want = expect(&case);
        let a = run(&case, &lead, &mut Rng(rng.next() | 1));
        let b = run(&case, &lead, &mut Rng(rng.next() | 1));
        assert_eq!(a, want, "case {case_no}: first cuts against the model");
        assert_eq!(b, want, "case {case_no}: second cuts against the model");
    }
}
