//! Parameter changes: messages, hold credits, the hold and carry lists, and
//! the per-block event table.
//!
//! # The path of a change
//!
//! 1. **Control** resolves the identity to an instance `(slot, incarnation)`
//!    and pushes a [`Msg`] on an SPSC ring.
//!    - A message whose instance may exist only in a plan the runner has not
//!      adopted yet must carry a **hold credit**. Control takes the credit
//!      first.
//!    - With no credit left, `set_param` returns `QueueFull`. So does a full
//!      ring. Each case is counted.
//! 2. **At a block start, before the runner takes from the mailbox,**
//!    [`Pipeline::collect`] pops what is available into an audio-private
//!    inbox.
//!    - The Acquire of each pop happens-after control published any plan it
//!      published before sending.
//!    - So the take that follows sees that plan, and a message is never
//!      judged against an older view than the one control had.
//! 3. **After the adoption decision,** [`Pipeline::route`] places every
//!    message. It looks at the held messages first, then the carried ones,
//!    then the inbox. Each message is:
//!    - delivered into the [`EventTable`] at its frame;
//!    - delivered at the adoption point, if its instance starts there;
//!    - kept: *held* while its instance exists only in a plan waiting beyond
//!      this block, or *carried* while its offset lies past this block (its
//!      offset is then reduced by the block length);
//!    - dropped and counted, if its instance is in no plan the runner holds.
//!
//! Messages keep their arrival order: events are sorted by frame, then by
//! arrival.
//!
//! # Bounds
//!
//! Let `Q` be the queue length and `H` the hold capacity (equal to `Q`).
//! - **Credits.** Every message in the hold list owns a credit, and there are
//!   `H` credits. So the hold list never overflows.
//! - **Carry and inbox.** The carry list holds only messages without a
//!   credit. `collect` stops popping when the inbox plus the carry list reach
//!   `Q`, so neither overflows. The excess waits in the ring, and control sees
//!   `QueueFull`.
//! - **Events.** One block carries at most `Q + H` events. That is within
//!   `Config::event_capacity`, which is `3 Q`.
//!
//! # Why messages address an instance
//!
//! A message for `(slot, inc)` matches a plan only if that plan contains that
//! exact incarnation. A message sent to a node that has since been replaced
//! cannot reach the new node that reuses its slot.

use crate::config::Config;
use crate::error::ParamError;
use crate::ids::ParamIndex;
use crate::plan::Refs;
use crate::process::ParamEvent;
use crate::ring::{self, Consumer, Producer};
use crate::shared::Stats;
use crate::sync::{AtomicU32, Ordering};

/// Mutant: match a message to a plan by slot alone, ignoring the incarnation.
const MUTANT_SKIP_INCARNATION: bool = cfg!(leyline_mutant = "hold_skip_incarnation");

/// One parameter change, as sent by control.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Msg {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
    pub(crate) index: ParamIndex,
    /// Frames from the start of the block in which the runner drains it.
    pub(crate) offset: u32,
    pub(crate) value: f64,
    /// Whether the message owns a hold credit.
    pub(crate) credit: bool,
}

// ===== hold credits =====

/// The hold list's room, as seen by control.
///
/// Control takes a credit before sending a message that may wait. The runner
/// gives it back when the message leaves the pipeline. Only control takes
/// credits, so a credit it saw cannot vanish before it takes it.
pub(crate) struct HoldCredits {
    avail: AtomicU32,
}

impl HoldCredits {
    /// `cap` credits: the hold list's capacity.
    pub(crate) fn new(cap: u32) -> Self {
        HoldCredits {
            avail: AtomicU32::new(cap),
        }
    }

    /// Takes one credit, if any is left. Only control calls it.
    pub(crate) fn try_reserve(&self) -> bool {
        // Acquire: pairs with the runner's Release in `give_back`. No data
        // travels with a credit, but this keeps "room freed" before "room
        // reused" in the model checker's view.
        if self.avail.load(Ordering::Acquire) == 0 {
            return false;
        }
        // Only control decrements, so the value is still at least 1.
        self.avail.fetch_sub(1, Ordering::Relaxed);
        true
    }

    /// Returns `n` credits.
    pub(crate) fn give_back(&self, n: u32) {
        if n > 0 {
            self.avail.fetch_add(n, Ordering::Release);
        }
    }

    /// The credits left, for tests and statistics.
    #[cfg(test)]
    pub(crate) fn available(&self) -> u32 {
        self.avail.load(Ordering::Acquire)
    }
}

// ===== control's end =====

/// Control's end of the parameter queue.
pub(crate) struct Sender {
    tx: Producer<Msg>,
}

impl Sender {
    /// Sends `msg`, taking a hold credit first if `msg.credit` is set.
    ///
    /// # Errors
    ///
    /// Returns [`ParamError::QueueFull`] if no credit is left (counted as
    /// `hold_full`) or the ring is full (counted as `queue_full`). In both
    /// cases nothing was sent, and no credit is kept.
    pub(crate) fn send(
        &mut self,
        msg: Msg,
        credits: &HoldCredits,
        stats: &Stats,
    ) -> Result<(), ParamError> {
        if msg.credit && !credits.try_reserve() {
            stats.add_hold_full();
            return Err(ParamError::QueueFull);
        }
        match self.tx.push(msg) {
            Ok(()) => Ok(()),
            Err(_) => {
                if msg.credit {
                    credits.give_back(1);
                }
                stats.add_queue_full();
                Err(ParamError::QueueFull)
            }
        }
    }
}

// ===== the runner's end =====

/// A message in the runner's hands, with its arrival number.
#[derive(Copy, Clone, Debug)]
struct Entry {
    msg: Msg,
    seq: u64,
}

/// The plans a block runs, as far as parameter routing is concerned.
#[derive(Copy, Clone)]
pub(crate) struct View<'a> {
    /// The plan running from frame 0, if any.
    pub(crate) first: Option<&'a Refs>,
    /// A plan taking over inside this block at frame `k`, with
    /// `0 < k < frames`.
    pub(crate) second: Option<(&'a Refs, u32)>,
    /// A plan waiting beyond this block.
    pub(crate) later: Option<&'a Refs>,
    /// Frames in this block.
    pub(crate) frames: u32,
}

/// Where a message goes this block.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Dest {
    /// Into the event table, at this frame.
    Event(u32),
    /// Kept for later blocks, with this offset.
    Keep(u32),
    /// Its instance is in no plan the runner holds.
    Drop,
}

#[inline]
fn has(refs: &Refs, slot: u32, inc: u32) -> bool {
    if MUTANT_SKIP_INCARNATION {
        refs.slots.iter().any(|r| r.slot == slot)
    } else {
        refs.contains(slot, inc)
    }
}

/// Decides where a message for `(slot, inc)` at `offset` goes in a block
/// described by `v`.
fn classify(v: &View<'_>, slot: u32, inc: u32, offset: u32) -> Dest {
    let in_first = v.first.is_some_and(|r| has(r, slot, inc));
    let in_second = v.second.is_some_and(|(r, _)| has(r, slot, inc));
    let in_later = v.later.is_some_and(|r| has(r, slot, inc));
    let k = v.second.map_or(v.frames, |(_, k)| k.min(v.frames));
    if offset < v.frames {
        let at = if offset < k {
            if in_first {
                Some(offset)
            } else if in_second {
                // The instance starts at the adoption point: clamp to it.
                Some(k)
            } else {
                None
            }
        } else if in_second {
            Some(offset)
        } else {
            // It was meant for the old plan, after that plan stopped.
            None
        };
        match at {
            Some(f) => Dest::Event(f),
            None if in_later => Dest::Keep(0),
            None => Dest::Drop,
        }
    } else {
        let at_end = if v.second.is_some() {
            in_second
        } else {
            in_first
        };
        if at_end || in_later {
            Dest::Keep(offset - v.frames)
        } else {
            Dest::Drop
        }
    }
}

#[derive(Default)]
struct Tally {
    dropped: u32,
    credits: u32,
}

impl Tally {
    fn lose(&mut self, credit: bool) {
        self.dropped += 1;
        if credit {
            self.credits += 1;
        }
    }
}

/// Places one entry. Returns `true` if it is kept for a later block.
fn place(e: &mut Entry, view: &View<'_>, events: &mut EventTable, tally: &mut Tally) -> bool {
    let m = e.msg;
    match classify(view, m.slot, m.inc, m.offset) {
        Dest::Event(frame) => {
            let ev = ParamEvent {
                frame,
                index: m.index,
                value: m.value,
            };
            if !events.push(m.slot, e.seq, ev) {
                tally.dropped += 1;
            }
            if m.credit {
                tally.credits += 1;
            }
            false
        }
        Dest::Keep(rest) => {
            e.msg.offset = rest;
            true
        }
        Dest::Drop => {
            tally.lose(m.credit);
            false
        }
    }
}

/// The runner's end of the parameter queue, with its private lists.
pub(crate) struct Pipeline {
    rx: Consumer<Msg>,
    inbox: Vec<Entry>,
    /// Messages that own a credit and wait: for a plan, or for their offset.
    held: Vec<Entry>,
    /// Messages without a credit whose offset lies in a later block.
    carry: Vec<Entry>,
    queue_cap: usize,
    hold_cap: usize,
    seq: u64,
}

impl Pipeline {
    /// Pops the available messages into the inbox. Call it at the block
    /// start, **before** taking from the mailbox.
    ///
    /// It never allocates: it stops once the inbox plus the carry list reach
    /// the queue length.
    pub(crate) fn collect(&mut self) {
        while self.inbox.len() + self.carry.len() < self.queue_cap {
            let Some(msg) = self.rx.pop() else {
                break;
            };
            self.inbox.push(Entry { msg, seq: self.seq });
            self.seq += 1;
        }
    }

    /// Places every held, carried and newly collected message for the block
    /// described by `view`, then finishes `events` for the block.
    ///
    /// Credits of messages that left the pipeline are given back. Returns the
    /// number of messages dropped because their instance is gone.
    ///
    /// Call [`EventTable::end`] for the previous block first.
    pub(crate) fn route(
        &mut self,
        view: &View<'_>,
        events: &mut EventTable,
        credits: &HoldCredits,
    ) -> u32 {
        let mut tally = Tally::default();
        self.held.retain_mut(|e| place(e, view, events, &mut tally));
        self.carry
            .retain_mut(|e| place(e, view, events, &mut tally));
        let Pipeline {
            inbox,
            held,
            carry,
            queue_cap,
            hold_cap,
            ..
        } = self;
        for mut e in inbox.drain(..) {
            if place(&mut e, view, events, &mut tally) {
                let (list, cap) = if e.msg.credit {
                    (&mut *held, *hold_cap)
                } else {
                    (&mut *carry, *queue_cap)
                };
                // By the bounds in the module documentation, there is always
                // room. The check guards against a bug without allocating.
                if list.len() < cap {
                    list.push(e);
                } else {
                    tally.lose(e.msg.credit);
                }
            }
        }
        events.finish();
        credits.give_back(tally.credits);
        tally.dropped
    }

    /// Messages in the hold list.
    #[cfg(test)]
    #[cfg(test)]
    pub(crate) fn held_len(&self) -> usize {
        self.held.len()
    }

    /// Messages in the carry list.
    #[cfg(test)]
    #[cfg(test)]
    pub(crate) fn carry_len(&self) -> usize {
        self.carry.len()
    }
}

/// Creates the parameter queue with every list allocated from `cfg`.
pub(crate) fn param_channel(cfg: &Config) -> (Sender, Pipeline) {
    let q = cfg.param_queue_len as usize;
    let h = cfg.hold_capacity();
    let (tx, rx) = ring::channel(q);
    (
        Sender { tx },
        Pipeline {
            rx,
            inbox: Vec::with_capacity(q),
            held: Vec::with_capacity(h),
            carry: Vec::with_capacity(q),
            queue_cap: q,
            hold_cap: h,
            seq: 0,
        },
    )
}

// ===== the event table =====

#[derive(Copy, Clone, Debug)]
struct Staged {
    slot: u32,
    seq: u64,
    ev: ParamEvent,
}

/// One block's parameter events, grouped by state slot and sorted by frame,
/// then by arrival.
///
/// **The steps of one block**
/// 1. [`Pipeline::route`] fills it and calls `finish`.
/// 2. Each run takes its node's events with [`get`](Self::get).
/// 3. A block split at `k` calls [`advance`](Self::advance)`(k)` between its
///    two runs. That removes the events the first run used and rebases the
///    rest to the second run.
/// 4. [`end`](Self::end) closes the block.
///
/// **What is counted as dropped:** events of a node that did not run, for
///   example because it left the graph at the split.
///
/// **Cost.** Reset and lookup take time proportional to the events, not the
/// slots. Nothing allocates after creation, and the sort is in place.
pub(crate) struct EventTable {
    staged: Vec<Staged>,
    events: Vec<ParamEvent>,
    start: Box<[u32]>,
    len: Box<[u32]>,
    claimed: Box<[bool]>,
    touched: Vec<u32>,
    cap: usize,
}

impl EventTable {
    /// A table for `slots` state slots and at most `cap` events per block.
    pub(crate) fn new(slots: usize, cap: usize) -> Self {
        EventTable {
            staged: Vec::with_capacity(cap),
            events: Vec::with_capacity(cap),
            start: vec![0; slots].into_boxed_slice(),
            len: vec![0; slots].into_boxed_slice(),
            claimed: vec![false; slots].into_boxed_slice(),
            touched: Vec::with_capacity(cap),
            cap,
        }
    }

    /// Adds an event for `slot`. Returns `false` if there is no room.
    fn push(&mut self, slot: u32, seq: u64, ev: ParamEvent) -> bool {
        if self.staged.len() >= self.cap || slot as usize >= self.len.len() {
            return false;
        }
        self.staged.push(Staged { slot, seq, ev });
        true
    }

    /// Groups and sorts the staged events.
    fn finish(&mut self) {
        debug_assert!(self.touched.is_empty(), "EventTable::end was not called");
        let EventTable {
            staged,
            events,
            start,
            len,
            touched,
            ..
        } = self;
        staged.sort_unstable_by_key(|s| (s.slot, s.ev.frame, s.seq));
        for s in staged.iter() {
            let slot = s.slot as usize;
            if len[slot] == 0 {
                start[slot] = events.len() as u32;
                touched.push(s.slot);
            }
            len[slot] += 1;
            events.push(s.ev);
        }
        staged.clear();
    }

    /// The events of `slot` before frame `end` of the current run, and marks
    /// the slot as having run.
    #[inline]
    pub(crate) fn get(&mut self, slot: u32, end: u32) -> &[ParamEvent] {
        let s = slot as usize;
        if s >= self.len.len() || self.len[s] == 0 {
            return &[];
        }
        self.claimed[s] = true;
        let begin = self.start[s] as usize;
        let all = &self.events[begin..begin + self.len[s] as usize];
        let n = all.partition_point(|e| e.frame < end);
        &all[..n]
    }

    /// Moves to the second run of a block split at `k`.
    ///
    /// It removes the events before `k` and rebases the rest. Returns how
    /// many removed events belonged to slots that did not run.
    pub(crate) fn advance(&mut self, k: u32) -> u32 {
        let mut dropped = 0_u32;
        for i in 0..self.touched.len() {
            let s = self.touched[i] as usize;
            let begin = self.start[s] as usize;
            let all = &mut self.events[begin..begin + self.len[s] as usize];
            let used = all.partition_point(|e| e.frame < k);
            if !self.claimed[s] {
                dropped += used as u32;
            }
            for e in &mut all[used..] {
                e.frame -= k;
            }
            self.start[s] += used as u32;
            self.len[s] -= used as u32;
            self.claimed[s] = false;
        }
        dropped
    }

    /// Closes the block. Returns how many events belonged to slots that did
    /// not run in the last run.
    pub(crate) fn end(&mut self) -> u32 {
        let mut dropped = 0_u32;
        for &slot in &self.touched {
            let s = slot as usize;
            if !self.claimed[s] {
                dropped += self.len[s];
            }
            self.len[s] = 0;
            self.claimed[s] = false;
        }
        self.touched.clear();
        self.events.clear();
        self.staged.clear();
        dropped
    }
}

/// Stores each parameter's last event value: the value that holds after the
/// run.
#[inline]
pub(crate) fn apply_events(params: &mut [f64], events: &[ParamEvent]) {
    for e in events {
        if let Some(p) = params.get_mut(usize::from(e.index)) {
            *p = e.value;
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::plan::SlotRef;

    fn refs(slots: &[(u32, u32)]) -> Refs {
        let mut v: Vec<SlotRef> = slots
            .iter()
            .map(|&(slot, inc)| SlotRef { slot, inc })
            .collect();
        v.sort_unstable();
        Refs {
            slots: v.into_boxed_slice(),
            edges: Box::new([]),
            lines: Box::new([]),
        }
    }

    fn view<'a>(
        first: Option<&'a Refs>,
        second: Option<(&'a Refs, u32)>,
        later: Option<&'a Refs>,
    ) -> View<'a> {
        View {
            first,
            second,
            later,
            frames: 8,
        }
    }

    #[test]
    fn classification() {
        let a = refs(&[(1, 1)]);
        let b = refs(&[(1, 1), (2, 1)]);
        let c = refs(&[(3, 1)]);
        let v = view(Some(&a), None, None);
        assert_eq!(classify(&v, 1, 1, 3), Dest::Event(3));
        assert_eq!(classify(&v, 1, 2, 3), Dest::Drop, "stale incarnation");
        assert_eq!(classify(&v, 1, 1, 10), Dest::Keep(2), "carried");
        let v = view(Some(&a), Some((&b, 4)), None);
        assert_eq!(classify(&v, 2, 1, 1), Dest::Event(4), "clamped to adoption");
        assert_eq!(classify(&v, 2, 1, 6), Dest::Event(6));
        assert_eq!(classify(&v, 1, 1, 6), Dest::Event(6));
        let v = view(Some(&b), Some((&a, 4)), None);
        assert_eq!(classify(&v, 2, 1, 6), Dest::Drop, "left at the split");
        let v = view(Some(&a), None, Some(&c));
        assert_eq!(classify(&v, 3, 1, 2), Dest::Keep(0), "held for its plan");
        assert_eq!(classify(&v, 3, 1, 10), Dest::Keep(2));
    }

    fn cfg(queue: u32) -> Config {
        let mut c = Config::new(48_000, 8);
        c.max_nodes = 4;
        c.max_fading_nodes = 0;
        c.param_queue_len = queue;
        c
    }

    fn msg(slot: u32, inc: u32, offset: u32, value: f64, credit: bool) -> Msg {
        Msg {
            slot,
            inc,
            index: 0,
            offset,
            value,
            credit,
        }
    }

    #[test]
    fn a_full_hold_list_refuses_and_counts() {
        let c = cfg(4);
        let stats = Stats::new();
        let credits = HoldCredits::new(c.hold_capacity() as u32);
        let (mut tx, mut rx) = param_channel(&c);
        let mut events = EventTable::new(c.slot_capacity(), c.event_capacity());
        for i in 0..4 {
            assert_eq!(
                tx.send(msg(2, 1, 0, f64::from(i), true), &credits, &stats),
                Ok(())
            );
        }
        assert_eq!(
            tx.send(msg(2, 1, 0, 9.0, true), &credits, &stats),
            Err(ParamError::QueueFull)
        );
        assert_eq!(stats.snapshot().hold_full, 1);
        assert_eq!(credits.available(), 0);

        // The plan holding slot 2 waits beyond this block: everything is held.
        let running = refs(&[(1, 1)]);
        let pending = refs(&[(2, 1)]);
        rx.collect();
        let v = view(Some(&running), None, Some(&pending));
        assert_eq!(rx.route(&v, &mut events, &credits), 0);
        assert_eq!(rx.held_len(), 4);
        assert_eq!(credits.available(), 0, "held messages keep their credits");
        assert_eq!(events.end(), 0);

        // It takes over at frame 5 of the next block.
        rx.collect();
        let v = view(Some(&running), Some((&pending, 5)), None);
        assert_eq!(rx.route(&v, &mut events, &credits), 0);
        assert_eq!(rx.held_len(), 0);
        assert_eq!(credits.available(), 4);
        assert!(events.get(2, 5).is_empty(), "nothing before the adoption");
        assert_eq!(events.advance(5), 0);
        let got: Vec<(u32, f64)> = events
            .get(2, 3)
            .iter()
            .map(|e| (e.frame, e.value))
            .collect();
        assert_eq!(
            got,
            vec![(0, 0.0), (0, 1.0), (0, 2.0), (0, 3.0)],
            "in arrival order"
        );
        assert_eq!(events.end(), 0);
    }

    #[test]
    fn a_full_ring_refuses_and_returns_the_credit() {
        let c = cfg(2);
        let stats = Stats::new();
        let credits = HoldCredits::new(8);
        let (mut tx, _rx) = param_channel(&c);
        assert!(tx.send(msg(1, 1, 0, 0.0, false), &credits, &stats).is_ok());
        assert!(tx.send(msg(1, 1, 0, 0.0, false), &credits, &stats).is_ok());
        assert_eq!(
            tx.send(msg(1, 1, 0, 0.0, true), &credits, &stats),
            Err(ParamError::QueueFull)
        );
        assert_eq!(credits.available(), 8);
        let s = stats.snapshot();
        assert_eq!((s.queue_full, s.hold_full), (1, 0));
    }

    #[test]
    fn offsets_past_the_block_carry_over() {
        let c = cfg(4);
        let stats = Stats::new();
        let credits = HoldCredits::new(4);
        let (mut tx, mut rx) = param_channel(&c);
        let mut events = EventTable::new(c.slot_capacity(), c.event_capacity());
        let live = refs(&[(1, 1)]);
        assert!(tx.send(msg(1, 1, 11, 0.5, false), &credits, &stats).is_ok());
        rx.collect();
        let v = view(Some(&live), None, None);
        rx.route(&v, &mut events, &credits);
        assert_eq!(rx.carry_len(), 1);
        assert!(events.get(1, 8).is_empty());
        events.end();
        rx.collect();
        rx.route(&v, &mut events, &credits);
        assert_eq!(rx.carry_len(), 0);
        assert_eq!(events.get(1, 8)[0].frame, 3);
        events.end();
    }

    #[test]
    fn a_message_for_a_replaced_instance_is_dropped() {
        let c = cfg(4);
        let stats = Stats::new();
        let credits = HoldCredits::new(4);
        let (mut tx, mut rx) = param_channel(&c);
        let mut events = EventTable::new(c.slot_capacity(), c.event_capacity());
        assert!(tx.send(msg(1, 1, 0, 0.5, true), &credits, &stats).is_ok());
        let reused = refs(&[(1, 2)]);
        rx.collect();
        let v = view(Some(&reused), None, None);
        assert_eq!(rx.route(&v, &mut events, &credits), 1);
        assert!(events.get(1, 8).is_empty());
        assert_eq!(credits.available(), 4);
        events.end();
    }

    #[test]
    fn event_table_sorts_splits_and_counts_unclaimed() {
        let mut t = EventTable::new(4, 16);
        let ev = |frame, value| ParamEvent {
            frame,
            index: 0,
            value,
        };
        assert!(t.push(2, 5, ev(6, 1.0)));
        assert!(t.push(2, 3, ev(1, 2.0)));
        assert!(t.push(2, 4, ev(1, 3.0)));
        assert!(t.push(3, 6, ev(2, 4.0)));
        assert!(!t.push(9, 7, ev(0, 0.0)), "no such slot");
        t.finish();
        let first: Vec<f64> = t.get(2, 4).iter().map(|e| e.value).collect();
        assert_eq!(first, vec![2.0, 3.0]);
        assert_eq!(t.advance(4), 1, "slot 3 did not run before the split");
        let second: Vec<(u32, f64)> = t.get(2, 4).iter().map(|e| (e.frame, e.value)).collect();
        assert_eq!(second, vec![(2, 1.0)]);
        assert_eq!(t.end(), 0);
        let mut params = [0.0, 0.0];
        apply_events(&mut params, &[ev(0, 1.0), ev(3, 2.0)]);
        assert_eq!(params, [2.0, 0.0]);
    }
}
