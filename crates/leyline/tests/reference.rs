//! Random graphs, sends and retractions under random block cuts, checked
//! against small reference models.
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
//! **Version 0.3 adds three models:**
//! - *alignment*: per-connection and per-node alignment, unaligned outputs,
//!   and the three-case lead rule (design §1.1);
//! - *groups, audio*: constant sources in groups with scripted gates, whose
//!   parameter changes collapse while they sleep; compared sample by sample;
//! - *groups, events*: logged sinks in groups, with events dropped while
//!   suspended, `Suspended` resets at each resume, and parameter changes
//!   delivered only while running.
//!
//! The group models run with `gate_period: None`, where the model is given
//! the same call lengths, and with `Some(p)`, where the result must not
//! depend on the cuts at all.
//!
//! Seeded and deterministic: a fixed number of cases.

mod common;

use std::sync::Arc;

use common::{
    EvNode, Item, Log, Script, TestNode, What, assert_bits, config, ev_config, id, lookup, quiet,
    render, render_calls,
};
use leyline::{
    Align, Change, Config, ConnectOptions, Description, EventConnectOptions, GroupId, GroupStats,
    NodeId, NodeOptions, PushStats, ResetCause, Retract, Status, Time, When,
};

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

// ===== alignment: unaligned connections and the three-case lead =====

const ALIGNS: [Align; 3] = [Align::Inherit, Align::Aligned, Align::Unaligned];

/// A feed of the alignment model: control, or node `u` with an alignment.
#[derive(Copy, Clone, Debug)]
enum AFeed {
    Sends,
    From(usize, Align),
}

struct AlignedCase {
    lat: Vec<u32>,
    /// `NodeOptions::align_inputs` of each node.
    align_inputs: Vec<bool>,
    /// Each node's connection to output 0, with its alignment, if any.
    out: Vec<Option<Align>>,
    feeds: Vec<Vec<AFeed>>,
    msgs: Vec<Msg>,
}

/// Whether `a` is aligned, with `inherit` standing for `Align::Inherit`.
fn resolve(a: Align, inherit: bool) -> bool {
    match a {
        Align::Aligned => true,
        Align::Unaligned => false,
        _ => inherit,
    }
}

impl AlignedCase {
    fn aligned_feed(&self, v: usize, a: Align) -> bool {
        resolve(a, self.align_inputs[v])
    }

    /// Whether node `v` has an aligned connection to the output (`Inherit`
    /// means aligned there).
    fn out_aligned(&self, v: usize) -> bool {
        self.out[v].is_some_and(|a| resolve(a, true))
    }

    /// The tap of the connection `u -> v` with alignment `a`.
    fn tap(&self, t: &[u64], u: usize, v: usize, a: Align) -> u64 {
        if self.aligned_feed(v, a) {
            t[v] - t[u] - u64::from(self.lat[u])
        } else {
            0
        }
    }

    /// `t(v)` and the lead of every node (design §1.1):
    /// - `t(v)`: the latest arrival over aligned feeds only;
    /// - `L`: the latest arrival over aligned output connections only;
    /// - rule 1: a node reaching the output through aligned connections
    ///   only has lead `L - t(v)`;
    /// - rule 2: otherwise the largest over its out-connections of
    ///   `latency + tap + lead(w)` (lead 0 for the output);
    /// - every generated node reaches the output, so rule 3 never applies.
    fn timing(&self) -> (Vec<u64>, Vec<u64>) {
        let n = self.lat.len();
        let lat = |v: usize| u64::from(self.lat[v]);
        let mut t = vec![0_u64; n];
        for v in 0..n {
            for f in &self.feeds[v] {
                if let AFeed::From(u, a) = *f
                    && self.aligned_feed(v, a)
                {
                    t[v] = t[v].max(t[u] + lat(u));
                }
            }
        }
        let total = (0..n)
            .filter(|&v| self.out_aligned(v))
            .map(|v| t[v] + lat(v))
            .max()
            .unwrap_or(0);
        let mut reach_aligned = vec![false; n];
        let mut reach = vec![false; n];
        let mut lead = vec![0_u64; n];
        for v in (0..n).rev() {
            reach_aligned[v] = self.out_aligned(v);
            reach[v] = self.out[v].is_some();
            let mut best = self.out[v].map(|a| {
                if resolve(a, true) {
                    total - t[v]
                } else {
                    lat(v)
                }
            });
            for w in v + 1..n {
                for f in &self.feeds[w] {
                    let AFeed::From(u, a) = *f else { continue };
                    if u != v {
                        continue;
                    }
                    if self.aligned_feed(w, a) && reach_aligned[w] {
                        reach_aligned[v] = true;
                    }
                    if reach[w] {
                        reach[v] = true;
                        let via = lat(v) + self.tap(&t, v, w, a) + lead[w];
                        best = Some(best.map_or(via, |b| b.max(via)));
                    }
                }
            }
            lead[v] = if reach_aligned[v] {
                total - t[v]
            } else {
                best.unwrap_or(0)
            };
        }
        (t, lead)
    }
}

fn generate_aligned(rng: &mut Rng, next_code: &mut u32) -> AlignedCase {
    let n = 2 + rng.below(6) as usize;
    let mut lat = Vec::with_capacity(n);
    let mut align_inputs = Vec::with_capacity(n);
    for _ in 0..n {
        lat.push(LATENCIES[rng.below(LATENCIES.len() as u64) as usize]);
        align_inputs.push(rng.chance(70));
    }
    let mut feeds: Vec<Vec<AFeed>> = Vec::with_capacity(n);
    for v in 0..n {
        let mut fs = Vec::new();
        for u in 0..v {
            if rng.chance(35) {
                fs.push(AFeed::From(u, ALIGNS[rng.below(3) as usize]));
            }
        }
        if v == 0 || rng.chance(60) {
            fs.push(AFeed::Sends);
        }
        for i in (1..fs.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            fs.swap(i, j);
        }
        feeds.push(fs);
    }
    // A node that feeds no later node always goes to the output, so every
    // node reaches the output.
    let mut out = Vec::with_capacity(n);
    for v in 0..n {
        let feeds_later = feeds[v + 1..]
            .iter()
            .any(|fs| fs.iter().any(|f| matches!(f, AFeed::From(u, _) if *u == v)));
        let o = if !feeds_later || rng.chance(50) {
            Some(ALIGNS[rng.below(3) as usize])
        } else {
            None
        };
        out.push(o);
    }
    let mut case = AlignedCase {
        lat,
        align_inputs,
        out,
        feeds,
        msgs: Vec::new(),
    };
    let (_, lead) = case.timing();
    let fed: Vec<usize> = (0..n)
        .filter(|&v| case.feeds[v].iter().any(|f| matches!(f, AFeed::Sends)))
        .collect();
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
            case.msgs.push(Msg::Send {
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
            case.msgs.push(Msg::Retract { node, from });
        }
    }
    case
}

/// What the alignment model says each node sees.
fn expect_aligned(case: &AlignedCase) -> Vec<Seen> {
    let n = case.lat.len();
    let (t, lead) = case.timing();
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
                AFeed::Sends => {
                    let mut mine: Vec<&Live> =
                        sends.iter().filter(|s| s.alive && s.node == v).collect();
                    mine.sort_by_key(|s| (s.proc, s.idx));
                    for (r, s) in mine.iter().enumerate() {
                        items.push((s.proc, feed, r, s.code));
                    }
                }
                AFeed::From(u, a) => {
                    let tap = case.tap(&t, u, v, a);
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

/// Runs an alignment case with block cuts drawn from `cuts`.
fn run_aligned(case: &AlignedCase, lead: &[u64], cuts: &mut Rng) -> Vec<Seen> {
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
    let mut d = Description::new();
    for (v, log) in logs.iter().enumerate() {
        let mut x = EvNode::relay().logged(log).with_latency(case.lat[v]);
        if case.out[v].is_some() {
            x = x.with_audio_out();
        }
        let options = NodeOptions::new().with_align_inputs(case.align_inputs[v]);
        d.add_with(nid(v), x, options);
    }
    for (v, fs) in case.feeds.iter().enumerate() {
        for f in fs {
            match *f {
                AFeed::Sends => {
                    d.connect_sends(nid(v).port(0));
                }
                AFeed::From(u, a) => {
                    let options = EventConnectOptions::new().with_align(a);
                    d.connect_events_with(nid(u).port(0), nid(v).port(0), options);
                }
            }
        }
        if let Some(a) = case.out[v] {
            d.connect_output_with(nid(v).port(0), 0, ConnectOptions::new().with_align(a));
        }
    }
    let info = control.publish(d, When::AtFrame(0)).expect("compiles");
    for (v, &l) in lead.iter().enumerate() {
        assert_eq!(control.lead(nid(v)), Some(l), "the lead of node {v}");
    }
    assert_eq!(info.max_lead, lead.iter().copied().max().unwrap_or(0));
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
    let dl = s.delivery;
    assert_eq!(
        (dl.events_late, dl.events_deferred, dl.events_held_for_order),
        (0, 0, 0),
        "inside the guarantee's conditions"
    );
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
fn delivery_with_alignment_matches_the_reference_model() {
    let mut rng = Rng(0x5eed_a119_0000_0003);
    let mut code = 0;
    for case_no in 0..CASES {
        let case = generate_aligned(&mut rng, &mut code);
        let (_, lead) = case.timing();
        let want = expect_aligned(&case);
        let a = run_aligned(&case, &lead, &mut Rng(rng.next() | 1));
        let b = run_aligned(&case, &lead, &mut Rng(rng.next() | 1));
        assert_eq!(a, want, "case {case_no}: first cuts against the model");
        assert_eq!(b, want, "case {case_no}: second cuts against the model");
    }
}

// ===== groups: scripted gates, suspension, collapse, drops and resets =====

const GROUP_CASES: usize = 12;
/// Frames rendered at least.
const GROUP_END: u64 = 3_000;
/// The engine's `max_block` in the group models.
const GROUP_BLOCK: u64 = 64;
const PERIODS: [u32; 3] = [24, 64, 100];
/// Levels whose sums are exact in f32, whatever the order.
const LEVELS: [f64; 5] = [0.125, 0.25, 0.5, 1.0, 2.0];

struct GroupCase {
    /// The decision table of each group's gate. Each ends with "run" before
    /// frame 2,500, so every suspension ends with a resume.
    scripts: Vec<Script>,
    /// The group of each source, if any. Every group has a member.
    group: Vec<Option<usize>>,
    level: Vec<f64>,
    channel: Vec<u16>,
    /// `(source, frame, value)`, in send order.
    params: Vec<(usize, u64, f64)>,
    /// `(source, frame, code)`, in send order.
    events: Vec<(usize, u64, u32)>,
}

fn generate_groups(rng: &mut Rng, next_code: &mut u32) -> GroupCase {
    let groups = 1 + rng.below(3) as usize;
    let mut scripts: Vec<Script> = Vec::with_capacity(groups);
    for _ in 0..groups {
        let mut s: Vec<(u64, bool)> = Vec::new();
        let mut f = 0;
        let entries = 1 + rng.below(5);
        for _ in 0..entries {
            f += 50 + rng.below(400);
            s.push((f, rng.chance(50)));
        }
        f += 50 + rng.below(200);
        s.push((f, true));
        let leaked: Script = Box::leak(s.into_boxed_slice());
        scripts.push(leaked);
    }
    let m = groups + 1 + rng.below(5) as usize;
    let mut group = Vec::with_capacity(m);
    let mut level = Vec::with_capacity(m);
    let mut channel = Vec::with_capacity(m);
    for v in 0..m {
        let g = if v < groups {
            Some(v)
        } else if rng.chance(50) {
            Some(rng.below(groups as u64) as usize)
        } else {
            None
        };
        group.push(g);
        level.push(LEVELS[rng.below(LEVELS.len() as u64) as usize]);
        channel.push(rng.below(2) as u16);
    }
    let mut params = Vec::new();
    for _ in 0..16 {
        let v = rng.below(m as u64) as usize;
        let f = 50 + rng.below(2_550);
        params.push((v, f, LEVELS[rng.below(LEVELS.len() as u64) as usize]));
    }
    let mut events = Vec::new();
    for _ in 0..24 {
        let v = rng.below(m as u64) as usize;
        let f = 50 + rng.below(2_550);
        *next_code += 1;
        events.push((v, f, *next_code));
    }
    GroupCase {
        scripts,
        group,
        level,
        channel,
        params,
        events,
    }
}

/// Call lengths from 1 to 200 until at least `GROUP_END` frames.
fn random_cuts(rng: &mut Rng) -> Vec<usize> {
    let mut cuts = Vec::new();
    let mut f = 0;
    while f < GROUP_END {
        let k = 1 + rng.below(200);
        cuts.push(k as usize);
        f += k;
    }
    cuts
}

/// The runs of `cuts` without grid cuts: each call cut every
/// `GROUP_BLOCK` frames from its start. `(start, length)`.
fn call_runs(cuts: &[usize]) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut f = 0;
    for &n in cuts {
        let n = n as u64;
        let mut k = 0;
        while k < n {
            let len = (n - k).min(GROUP_BLOCK);
            runs.push((f + k, len));
            k += len;
        }
        f += n;
    }
    runs
}

/// The decision points after the adoption frame 0, where the new group is
/// forced to run: every run start (`None`) or every multiple of `p`.
fn decision_points(cuts: &[usize], period: Option<u32>) -> Vec<u64> {
    let total: u64 = cuts.iter().map(|&n| n as u64).sum();
    match period {
        None => call_runs(cuts)
            .into_iter()
            .map(|r| r.0)
            .filter(|&f| f > 0)
            .collect(),
        Some(p) => (1..)
            .map(|k| k * u64::from(p))
            .take_while(|&f| f < total)
            .collect(),
    }
}

/// A group's state changes: `(frame, running)`, from `(0, true)`.
fn transitions(script: Script, points: &[u64]) -> Vec<(u64, bool)> {
    let mut tr = vec![(0, true)];
    for &d in points {
        let s = lookup(script, d);
        if s != tr[tr.len() - 1].1 {
            tr.push((d, s));
        }
    }
    tr
}

/// Whether a group with state changes `tr` runs at frame `t`.
fn running(tr: &[(u64, bool)], t: u64) -> bool {
    tr.iter().rev().find(|e| e.0 <= t).is_none_or(|e| e.1)
}

/// The frames at which a group with state changes `tr` resumes.
fn resumes(tr: &[(u64, bool)]) -> impl Iterator<Item = u64> + '_ {
    tr[1..].iter().filter(|e| e.1).map(|e| e.0)
}

fn gate_id(g: usize) -> NodeId {
    id(300 + g as u128)
}

fn src_id(v: usize) -> NodeId {
    id(100 + v as u128)
}

impl GroupCase {
    fn on(&self, trs: &[Vec<(u64, bool)>], v: usize, t: u64) -> bool {
        self.group[v].is_none_or(|g| running(&trs[g], t))
    }

    fn members(&self, g: usize) -> impl Iterator<Item = NodeId> + '_ {
        (0..self.group.len())
            .filter(move |&v| self.group[v] == Some(g))
            .map(src_id)
    }

    /// Member parameter changes that fall while their group sleeps.
    fn params_suspended(&self, trs: &[Vec<(u64, bool)>]) -> u64 {
        self.params
            .iter()
            .filter(|p| !self.on(trs, p.0, p.1))
            .count() as u64
    }

    /// Frames each group spends suspended within `[0, total)`.
    fn skipped(&self, trs: &[Vec<(u64, bool)>], total: u64) -> Vec<u64> {
        trs.iter()
            .map(|tr| (0..total).filter(|&t| !running(tr, t)).count() as u64)
            .collect()
    }
}

/// What the audio model says each output holds: the sum of every source's
/// parameter trajectory while it runs, and nothing from a suspended member.
fn expect_audio(case: &GroupCase, trs: &[Vec<(u64, bool)>], total: u64) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; total as usize], vec![0.0_f32; total as usize]];
    for v in 0..case.level.len() {
        let mut changes: Vec<(u64, usize, f64)> = case
            .params
            .iter()
            .enumerate()
            .filter(|(_, p)| p.0 == v)
            .map(|(i, p)| (p.1, i, p.2))
            .collect();
        changes.sort_by_key(|c| (c.0, c.1));
        let ch = usize::from(case.channel[v]);
        for t in 0..total {
            if !case.on(trs, v, t) {
                continue;
            }
            let value = changes
                .iter()
                .rev()
                .find(|c| c.0 <= t)
                .map_or(case.level[v], |c| c.2);
            out[ch][t as usize] += value as f32;
        }
    }
    out
}

fn group_config(cfg: Config, period: Option<u32>) -> Config {
    let mut c = cfg;
    c.gate_period = period;
    c.send_queue_len = 512;
    c.timed_send_capacity = 512;
    c
}

fn run_group_audio(
    case: &GroupCase,
    cuts: &[usize],
    period: Option<u32>,
) -> (Vec<Vec<f32>>, Status, Vec<GroupStats>) {
    let cfg = group_config(config(GROUP_BLOCK as u32), period);
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut d = Description::new();
    for (g, &s) in case.scripts.iter().enumerate() {
        d.add(gate_id(g), TestNode::gate_script(s));
    }
    for v in 0..case.level.len() {
        d.add(
            src_id(v),
            TestNode::dc(case.level[v], 1).without_insert_fade(),
        )
        .connect_output_with(src_id(v).port(0), case.channel[v], quiet());
    }
    for g in 0..case.scripts.len() {
        d.group(GroupId(g as u128), gate_id(g), case.members(g));
    }
    control.publish(d, When::AtFrame(0)).expect("compiles");
    for &(v, f, x) in &case.params {
        control
            .set_param(src_id(v), 0, Change::Step(x), Time::Processing(f))
            .expect("queued");
    }
    let out = render_calls(&mut audio, cuts, 2);
    control.collect();
    let stats = (0..case.scripts.len())
        .map(|g| {
            control
                .group_stats(GroupId(g as u128))
                .expect("the group exists")
        })
        .collect();
    (out, control.status(), stats)
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn groups_match_the_reference_model_whatever_the_cuts() {
    let mut rng = Rng(0x5eed_6a7e_0000_0005);
    let mut code = 0;
    for case_no in 0..GROUP_CASES {
        let case = generate_groups(&mut rng, &mut code);
        let p = PERIODS[rng.below(PERIODS.len() as u64) as usize];
        for period in [None, Some(p)] {
            for pass in 0..2 {
                let what = format!("case {case_no}, {period:?}, cuts {pass}");
                let cuts = random_cuts(&mut rng);
                let total: u64 = cuts.iter().map(|&n| n as u64).sum();
                let points = decision_points(&cuts, period);
                let trs: Vec<Vec<(u64, bool)>> = case
                    .scripts
                    .iter()
                    .map(|&s| transitions(s, &points))
                    .collect();
                let want = expect_audio(&case, &trs, total);
                let (got, status, stats) = run_group_audio(&case, &cuts, period);
                for ch in 0..2 {
                    assert_bits(&got[ch], &want[ch], &format!("{what}, output {ch}"));
                }
                let skipped = case.skipped(&trs, total);
                for (g, s) in stats.iter().enumerate() {
                    assert_eq!(s.frames_skipped, skipped[g], "{what}, group {g}");
                    assert_eq!(s.wakes, 0, "{what}, group {g}");
                }
                assert_eq!(status.frames_skipped, skipped.iter().sum::<u64>(), "{what}");
                assert_eq!(status.group_wakes, 0, "{what}");
                if period.is_none() {
                    let runs = call_runs(&cuts);
                    let mut total_runs = 0;
                    for (g, tr) in trs.iter().enumerate() {
                        let n = runs.iter().filter(|r| !running(tr, r.0)).count() as u64;
                        assert_eq!(stats[g].suspended_runs, n, "{what}, group {g}");
                        total_runs += n;
                    }
                    assert_eq!(status.suspended_runs, total_runs, "{what}");
                }
                let dl = status.delivery;
                assert_eq!(
                    dl.params_applied_suspended,
                    case.params_suspended(&trs),
                    "{what}"
                );
                assert_eq!((dl.params_late, dl.params_deferred), (0, 0), "{what}");
            }
        }
    }
}

/// One sink's log, split: its parameter changes `(frame, target)`, and its
/// events and resets `(frame, what)`. Each list is in frame order.
type Split = (Vec<(u64, f64)>, Vec<(u64, What)>);

/// What the event model says source `v` logs:
/// - parameter changes and events whose frame falls while it runs, in
///   frame order, then send order;
/// - for a member, one `Suspended` reset at each resume of its group,
///   before the events at that frame.
fn expect_group_log(case: &GroupCase, trs: &[Vec<(u64, bool)>], v: usize) -> Split {
    let mut params: Vec<(u64, usize, f64)> = case
        .params
        .iter()
        .enumerate()
        .filter(|(_, p)| p.0 == v && case.on(trs, v, p.1))
        .map(|(i, p)| (p.1, i, p.2))
        .collect();
    params.sort_by_key(|p| (p.0, p.1));
    let mut items: Vec<(u64, u8, usize, What)> = case
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.0 == v && case.on(trs, v, e.1))
        .map(|(i, e)| (e.1, 1, i, What::Event(e.2)))
        .collect();
    if let Some(g) = case.group[v] {
        for r in resumes(&trs[g]) {
            items.push((r, 0, 0, What::Reset(ResetCause::Suspended)));
        }
    }
    items.sort_by_key(|e| (e.0, e.1, e.2));
    (
        params.into_iter().map(|p| (p.0, p.2)).collect(),
        items.into_iter().map(|e| (e.0, e.3)).collect(),
    )
}

/// Splits a sink's log as `expect_group_log` does, checking the flags.
fn split(items: Vec<Item>, what: &str) -> Split {
    let mut params = Vec::new();
    let mut others = Vec::new();
    for it in items {
        assert!(!it.late && !it.deferred, "{what}: {it:?}");
        match it.what {
            What::Param {
                index,
                target,
                ramp,
            } => {
                assert_eq!((index, ramp), (0, 0), "{what}: {it:?}");
                params.push((it.frame, target));
            }
            w => {
                assert_eq!(it.feed, 0, "{what}: {it:?}");
                others.push((it.frame, w));
            }
        }
    }
    (params, others)
}

fn run_group_events(case: &GroupCase, cuts: &[usize], period: Option<u32>) -> (Vec<Split>, Status) {
    let mut cfg = group_config(ev_config(GROUP_BLOCK as u32), period);
    cfg.max_events_per_output = 4_096;
    cfg.max_events_per_input = 4_096;
    let (mut control, mut audio) = leyline::new::<EvNode>(cfg).expect("a valid config");
    let m = case.level.len();
    let logs: Vec<Arc<Log>> = (0..m).map(|_| Log::new(1_024)).collect();
    let mut d = Description::new();
    for (g, &s) in case.scripts.iter().enumerate() {
        d.add(gate_id(g), EvNode::gate(Some(s)));
    }
    for (v, log) in logs.iter().enumerate() {
        d.add(src_id(v), EvNode::sink(log).with_params(1))
            .connect_sends(src_id(v).port(0))
            .connect_output(src_id(v).port(0), 0);
    }
    for g in 0..case.scripts.len() {
        d.group(GroupId(g as u128), gate_id(g), case.members(g));
    }
    control.publish(d, When::AtFrame(0)).expect("compiles");
    for &(v, f, x) in &case.params {
        control
            .set_param(src_id(v), 0, Change::Step(x), Time::Processing(f))
            .expect("queued");
    }
    for &(v, f, code) in &case.events {
        control
            .send(src_id(v), 0, code, Time::Processing(f))
            .expect("queued");
    }
    render_calls(&mut audio, cuts, 2);
    control.collect();
    let got = logs
        .iter()
        .enumerate()
        .map(|(v, log)| split(log.take(), &format!("source {v}")))
        .collect();
    (got, control.status())
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn group_events_match_the_reference_model_whatever_the_cuts() {
    let mut rng = Rng(0x5eed_e7e7_0000_0007);
    let mut code = 0;
    for case_no in 0..GROUP_CASES {
        let case = generate_groups(&mut rng, &mut code);
        let p = PERIODS[rng.below(PERIODS.len() as u64) as usize];
        for period in [None, Some(p)] {
            for pass in 0..2 {
                let what = format!("case {case_no}, {period:?}, cuts {pass}");
                let cuts = random_cuts(&mut rng);
                let points = decision_points(&cuts, period);
                let trs: Vec<Vec<(u64, bool)>> = case
                    .scripts
                    .iter()
                    .map(|&s| transitions(s, &points))
                    .collect();
                let (got, status) = run_group_events(&case, &cuts, period);
                for (v, log) in got.iter().enumerate() {
                    let want = expect_group_log(&case, &trs, v);
                    assert_eq!(log, &want, "{what}, source {v}");
                }
                let dropped = case
                    .events
                    .iter()
                    .filter(|e| !case.on(&trs, e.0, e.1))
                    .count() as u64;
                let resets: u64 = case
                    .group
                    .iter()
                    .flatten()
                    .map(|&g| resumes(&trs[g]).count() as u64)
                    .sum();
                let dl = status.delivery;
                assert_eq!(dl.events_dropped_suspended, dropped, "{what}");
                assert_eq!(dl.resets, resets, "{what}");
                assert_eq!(
                    dl.params_applied_suspended,
                    case.params_suspended(&trs),
                    "{what}"
                );
                assert_eq!(
                    (dl.events_late, dl.events_deferred, dl.params_late),
                    (0, 0, 0),
                    "{what}"
                );
                assert_eq!(status.pushes, PushStats::default(), "{what}");
            }
        }
    }
}
