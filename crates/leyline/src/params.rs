//! The message ring from control to audio, its credits, and the runner's end
//! of it: the timed-send store and the seek ring.
//!
//! # One ring for every message
//!
//! Control's event sends, parameter changes, retractions and seek markers
//! travel on one SPSC ring of `send_queue_len` [`Msg`]s, so they keep their
//! order by construction.
//!
//! # Credits
//!
//! - Every event send and every parameter change takes a **credit** before it
//!   is pushed. There are `timed_send_capacity` of them, one per entry of
//!   the store, so the store never overflows. With none left, the message is
//!   refused with `SendError::RoomFull`.
//! - Every reset marker takes a **seek credit**, one per place in the seek
//!   ring. It comes back when every op is past the marker.
//! - Retractions take none.
//! - A full ring refuses with `SendError::QueueFull`, and the credit taken
//!   for the message is given back at once.
//! - Only control takes credits. The runner gives them back, with Release, at
//!   the end of each chunk, for every entry that left the store: delivered,
//!   dropped, retracted, retired, applied at resume or collapsed.
//!
//! # The store
//!
//! A slab of `timed_send_capacity` entries, allocated at creation.
//! - Each state slot has two doubly linked lists: heard-time entries sorted
//!   by heard frame, and processing-time entries sorted by processing frame.
//!   A lead change shifts every heard key of a node by the same amount, so
//!   each list stays sorted under any plan. Equal keys keep arrival order.
//! - `Now` and `NowPlus` get a processing frame when their instance first
//!   runs after collection: the start of that chunk plus the offset. An
//!   instance that takes over inside the chunk takes the later of its
//!   adoption point and the offset. One that waits for a plan beyond the
//!   chunk waits in a list of its own, and gets its frame at adoption.
//! - **Delivery** merges an op's two list heads by (processing frame,
//!   arrival), up to the end of the run. Heard frames are converted with the
//!   op's lead in the plan that runs. Only the exact instance takes an entry.
//! - **Late and deferred.** An entry already past when it can first be
//!   delivered is late. One that does not fit its run's room stays and is
//!   deferred. Both sit at frame 0 of the run that takes them, and each is
//!   counted.
//! - **Retraction** removes a suffix of each list, walking from the tail.
//! - **Gone.** At each adoption, an entry whose plan is not newer than the
//!   adopted one is dropped and counted when that plan does not run its
//!   instance as a live node, when control no longer feeds its port, or when
//!   its parameter index no longer exists.
//! - **The in-use list.** Every entry in the store is also linked into one
//!   intrusive list, so an adoption visits the live entries only, and does
//!   no work with none in use. The order of that walk does not matter: an
//!   entry whose frame is fixed at adoption is re-inserted by (key, arrival),
//!   like every insertion.
//!
//! # Suspended instances (version 0.3)
//!
//! An instance asleep in a suspended group takes nothing from the store
//! while it sleeps. What reaches it is handled by rule 5 of the design:
//! - **At route time**, an event already past due for an asleep instance is
//!   dropped and counted in `events_dropped_suspended`. A parameter change
//!   for an asleep instance collapses the past-due changes of the same
//!   `(instance, index)` to the latest one, by (frame, arrival); the others
//!   leave the store and count in `params_applied_suspended`. A suspended
//!   instance therefore holds at most one past-due change per index.
//! - **At resume** at frame `r` ([`Pipeline::resume`]), every change due
//!   before `r` is applied to the instance's records in (frame, arrival)
//!   order, with `since` its own frame, and counted in
//!   `params_applied_suspended`. They are not delivered as `param_events`.
//!   Every event due before `r` is dropped and counted. Entries due at or
//!   after `r` stay and are delivered normally. The seek markers before `r`
//!   are skipped ([`Pipeline::skip_seeks`]): the `Suspended` reset subsumes
//!   them.
//!
//! # Parameter visibility (version 0.3)
//!
//! Under `ParamVisibility::FromRunStart`, a gate's decision sees the changes
//! `take_params` will deliver at frame 0 of the run, neither late nor
//! deferred. [`Pipeline::peek_params`] finds exactly those, with the same
//! walk and room, and removes nothing. [`apply_run_start`] applies the same
//! selection from an op's delivered `param_events`.
//!
//! # Values queued on the audio thread (version 0.5)
//!
//! `Audio` keeps the values queued for the next call, and hands them to the
//! runner with the call:
//! - [`KeyTable::supersede`] first removes each value that a later one for
//!   the same (plan, node, index) supersedes. It costs O(values).
//! - [`RunQueue::load`] resolves the values of one plan to its instances: the
//!   running plan's at the call's first frame, the adopted plan's at its
//!   adoption. They are sorted by frame, run-start values first, then queue
//!   order, and linked per state slot.
//! - [`Pipeline::take_params`] merges an op's values into its parameter
//!   events, after control's at the same frame. They have room of their own,
//!   so they are never deferred. [`Pipeline::peek_params`] shows those at the
//!   run's first frame, after control's.
//! - An asleep instance takes its values into its records, after control's
//!   changes due by then ([`Pipeline::apply_asleep`]), so that the resume
//!   does not replay an older change over a newer value.
//! - [`RunQueue::finish`] empties the queue at the end of the call. Every
//!   value that was not applied was discarded: it named another plan, an
//!   unknown node or index, a frame past the call, or a frame its plan no
//!   longer ran at.
//!
//! # The seek ring
//!
//! Markers wait in a ring of `seek_queue_len`. Each op takes each marker
//! once (a per-slot sequence number), at the marker's frame converted with
//! its lead. A marker retires, and its seek credit comes back, at the end of
//! the first chunk that ends after its frame: no lead is negative, so every
//! op that ran took it by then, and every asleep op skips it at resume.
//!
//! # Why messages address an instance
//!
//! A message for `(slot, inc)` matches a plan only if that plan contains that
//! exact incarnation. A message sent to a node that has since been replaced
//! cannot reach the new node that reuses its slot.

use crate::audio::QueuedParam;
use crate::config::Config;
use crate::control::DeliveryStats;
use crate::error::SendError;
use crate::event::{EventIn, Incoming};
use crate::ids::{ParamIndex, PlanId};
use crate::plan::{CarriedParam, NodeTable, hash_id};
use crate::process::ParamEvent;
use crate::ring::{self, Consumer, Producer};
use crate::shared::Stats;
use crate::sync::{AtomicU32, Ordering};
use crate::time::{Change, Time};

/// Mutant: match a message to a plan by slot alone, ignoring the incarnation.
const MUTANT_SKIP_INCARNATION: bool = cfg!(any(
    leyline_mutant = "hold_skip_incarnation",
    leyline_mutant = "send_skip_incarnation"
));
/// Mutant: a stored send gives its credit back as soon as it is placed.
const MUTANT_CREDIT_EARLY: bool = cfg!(leyline_mutant = "send_credit_early");
/// Mutant: a heard send is converted at collection, with the lead of the
/// plan running then.
const MUTANT_HEARD_AT_SEND: bool = cfg!(leyline_mutant = "heard_uses_running_lead_at_send");
/// Mutant: a heard frame is used as a processing frame.
const MUTANT_HEARD_IGNORES_LEAD: bool = cfg!(leyline_mutant = "heard_ignores_lead");
/// Mutant: `NowPlus` drops its offset.
const MUTANT_NOW_PLUS_NO_OFFSET: bool = cfg!(leyline_mutant = "now_plus_ignores_offset");
/// Mutant: a late item is taken out of the store and never delivered.
const MUTANT_LATE_DROPPED: bool = cfg!(leyline_mutant = "late_dropped");
/// Mutant: a late item is delivered without its flag.
const MUTANT_LATE_UNFLAGGED: bool = cfg!(leyline_mutant = "late_unflagged");
/// Mutant: a late item is not counted.
const MUTANT_LATE_UNCOUNTED: bool = cfg!(leyline_mutant = "late_uncounted");
/// Mutant: a deferred item is also flagged, and counted, late.
const MUTANT_DEFERRED_FLAGGED_LATE: bool = cfg!(leyline_mutant = "deferred_flagged_late");
/// Mutant: a deferred item is not counted.
const MUTANT_DEFERRED_UNCOUNTED: bool = cfg!(leyline_mutant = "deferred_uncounted");
/// Mutant: a retraction takes back every entry of its scope, whatever its
/// frame.
const MUTANT_RETRACT_IGNORES_FROM: bool = cfg!(leyline_mutant = "retract_ignores_from");
/// Mutant: a retracted entry is counted as a loss.
const MUTANT_RETRACT_AS_LOSS: bool = cfg!(leyline_mutant = "retract_counts_as_loss");
/// Mutant: the retractions collected in a block are applied before the sends
/// that came before them.
const MUTANT_RETRACT_FIRST: bool = cfg!(leyline_mutant = "retract_before_earlier_send");
/// Mutant: a send for an instance that became a ghost is kept as if live.
const MUTANT_SEND_TO_GHOST: bool = cfg!(leyline_mutant = "send_to_ghost");
/// Mutant: a heard seek marker reaches every node at its heard frame.
const MUTANT_SEEK_UNCONVERTED: bool = cfg!(leyline_mutant = "seek_unconverted");
/// Mutant: a ramp is delivered as a step to its target.
const MUTANT_RAMP_DROPPED: bool = cfg!(leyline_mutant = "ramp_frames_dropped");
/// Mutant: the changes due during a suspension leave the store at resume
/// without being applied to the records.
const MUTANT_SUSPENDED_PARAM_DROPPED: bool = cfg!(leyline_mutant = "suspended_param_dropped");
/// Mutant: events due during a suspension are kept, and delivered late at
/// resume, instead of dropped.
const MUTANT_SUSPENDED_EVENTS_DELIVERED: bool = cfg!(leyline_mutant = "suspended_events_delivered");
/// Mutant: events dropped for a suspended instance are not counted.
const MUTANT_SUSPENDED_DROP_UNCOUNTED: bool = cfg!(leyline_mutant = "suspended_drop_uncounted");
/// Mutant: at resume, events due at or after the resume frame are dropped
/// too.
const MUTANT_SUSPENDED_WAKE_EVENT_DROPPED: bool =
    cfg!(leyline_mutant = "suspended_wake_event_dropped");
/// Mutant: under `FromRunStart`, the frame-0 changes are not applied before
/// the node runs.
const MUTANT_PARAM_VISIBILITY_IGNORED: bool = cfg!(leyline_mutant = "param_visibility_ignored");
/// Mutant: an adoption's walk of the live entries stops before the last one.
const MUTANT_WALK_SKIPS_LAST: bool = cfg!(leyline_mutant = "adopt_walk_skips_last");

/// "No entry" in the list links.
const NIL: u32 = u32::MAX;

// ===== messages =====

/// A node instance: a state slot and the incarnation that lives in it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Instance {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
}

/// What a timed send carries.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum Body<E> {
    /// An event for event input `port`.
    Event { port: u16, event: E },
    /// A change of parameter `index`.
    Param { index: ParamIndex, change: Change },
}

/// An event send or a parameter change, addressed to one instance.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Timed<E> {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
    /// The plan the identity was resolved against: the latest published one
    /// at the time of the call.
    pub(crate) plan: u64,
    pub(crate) at: Time,
    pub(crate) body: Body<E>,
}

/// A retraction: from `from` on, for one instance or for all.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Retraction {
    /// The instance, or `None` for every node.
    pub(crate) target: Option<Instance>,
    pub(crate) from: Time,
    pub(crate) events: bool,
    pub(crate) params: bool,
}

/// One message on the ring from control to audio.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum Msg<E> {
    /// An event send or a parameter change. It owns a credit.
    Send(Timed<E>),
    /// A retraction. It owns no credit.
    Retract(Retraction),
    /// A seek marker for every event input. It owns a seek credit.
    Reset { at: Time },
}

// ===== credits =====

/// The room of an audio-side table, as seen by control.
///
/// Control takes a credit before it sends a message that will occupy the
/// table. The runner gives it back when the message leaves the table. Only
/// control takes credits, so a credit it saw cannot vanish before it takes
/// it.
pub(crate) struct Credits {
    avail: AtomicU32,
}

impl Credits {
    /// `cap` credits: the table's capacity.
    pub(crate) fn new(cap: u32) -> Self {
        Credits {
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

    /// The credits left, for tests.
    #[cfg(test)]
    pub(crate) fn available(&self) -> u32 {
        self.avail.load(Ordering::Acquire)
    }
}

// ===== control's end =====

/// Control's end of the message ring.
pub(crate) struct Sender<E> {
    tx: Producer<Msg<E>>,
}

impl<E> Sender<E> {
    /// Sends `msg`, taking one of `credits` first, if given.
    ///
    /// # Errors
    ///
    /// - [`SendError::RoomFull`] if no credit is left, counted as
    ///   `room_full`.
    /// - [`SendError::QueueFull`] if the ring is full, counted as
    ///   `queue_full`.
    ///
    /// In both cases nothing was sent, and no credit is kept.
    pub(crate) fn send(
        &mut self,
        msg: Msg<E>,
        credits: Option<&Credits>,
        stats: &Stats,
    ) -> Result<(), SendError> {
        if !credits.is_none_or(Credits::try_reserve) {
            stats.add_room_full();
            return Err(SendError::RoomFull);
        }
        match self.tx.push(msg) {
            Ok(()) => Ok(()),
            Err(_) => {
                if let Some(c) = credits {
                    c.give_back(1);
                }
                stats.add_queue_full();
                Err(SendError::QueueFull)
            }
        }
    }

    /// Sends a retraction and a reset marker back to back, or neither.
    ///
    /// The marker takes one of `seeks` first. The ring's room is checked
    /// before anything is pushed, and only the consumer frees places, so both
    /// pushes then succeed.
    ///
    /// # Errors
    ///
    /// As [`send`](Self::send). A refusal is counted once.
    pub(crate) fn seek(
        &mut self,
        retract: Msg<E>,
        reset: Msg<E>,
        seeks: &Credits,
        stats: &Stats,
    ) -> Result<(), SendError> {
        if !seeks.try_reserve() {
            stats.add_room_full();
            return Err(SendError::RoomFull);
        }
        if self.tx.room() < 2 {
            seeks.give_back(1);
            stats.add_queue_full();
            return Err(SendError::QueueFull);
        }
        let pushed = self.tx.push(retract).is_ok() && self.tx.push(reset).is_ok();
        debug_assert!(pushed, "the room checked above cannot shrink");
        Ok(())
    }
}

// ===== what the store needs to know about plans =====

/// What the store needs to know about a plan the runner holds.
pub(crate) trait Lookup {
    /// The plan's identity.
    fn id(&self) -> u64;
    /// The lead of instance `(slot, inc)`, and whether it is a ghost, if the
    /// plan runs it.
    fn find(&self, slot: u32, inc: u32) -> Option<(u64, bool)>;
    /// As [`find`](Self::find), for whichever instance the plan runs in
    /// `slot`.
    fn find_slot(&self, slot: u32) -> Option<(u64, bool)>;
    /// Whether control feeds event input `port` of instance `(slot, inc)`.
    fn fed(&self, slot: u32, inc: u32, port: u16) -> bool;
    /// The parameter count of instance `(slot, inc)` in this plan. The
    /// default knows no limit.
    fn param_count(&self, slot: u32, inc: u32) -> u16 {
        let _ = (slot, inc);
        u16::MAX
    }
}

fn find(l: &dyn Lookup, slot: u32, inc: u32) -> Option<(u64, bool)> {
    if MUTANT_SKIP_INCARNATION {
        l.find_slot(slot)
    } else {
        l.find(slot, inc)
    }
}

/// Whether plan `l` runs instance `(slot, inc)` live, and can deliver `body`
/// to it: its port fed by control, or its parameter index in range.
fn live<E>(l: &dyn Lookup, slot: u32, inc: u32, body: &Body<E>) -> bool {
    match find(l, slot, inc) {
        Some((_, true)) => MUTANT_SEND_TO_GHOST,
        Some((_, false)) => match *body {
            Body::Event { port, .. } => MUTANT_SKIP_INCARNATION || l.fed(slot, inc, port),
            Body::Param { index, .. } => index < l.param_count(slot, inc),
        },
        None => false,
    }
}

/// The plans of one chunk, as message routing sees them.
pub(crate) struct Chunk<'a> {
    /// The plan running from the chunk's start, if any.
    pub(crate) cur: Option<&'a dyn Lookup>,
    /// The scheduled plan, if any.
    pub(crate) next: Option<&'a dyn Lookup>,
    /// Where `next` takes over inside this chunk, or `None` if it waits
    /// beyond it.
    pub(crate) split: Option<u32>,
    /// The engine frame of the chunk's start.
    pub(crate) start: u64,
}

/// One op's view of a run, for delivery.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Window {
    pub(crate) slot: u32,
    pub(crate) inc: u32,
    /// The op's lead in the plan that runs.
    pub(crate) lead: u64,
    /// The engine frame of the run's first sample.
    pub(crate) start: u64,
    /// The engine frame after the run's last sample.
    pub(crate) end: u64,
}

/// One instance's parameter records, borrowed for an update.
pub(crate) struct ParamRecords<'a> {
    /// Each parameter's target.
    pub(crate) params: &'a mut [f64],
    /// Each parameter's last ramp length.
    pub(crate) ramps: &'a mut [u32],
    /// The engine frame of each parameter's last change.
    pub(crate) since: &'a mut [u64],
}

impl ParamRecords<'_> {
    /// Records change `change` of parameter `index`, started at engine frame
    /// `at`. An index past the records is ignored.
    #[inline]
    pub(crate) fn record(&mut self, index: ParamIndex, change: Change, at: u64) {
        let i = usize::from(index);
        if let Some(p) = self.params.get_mut(i) {
            *p = change.target();
        }
        if let Some(r) = self.ramps.get_mut(i) {
            *r = change.frames();
        }
        if let Some(s) = self.since.get_mut(i) {
            *s = at;
        }
    }

    /// Records a step of parameter `index` to `value` at engine frame `at`.
    #[inline]
    pub(crate) fn step(&mut self, index: ParamIndex, value: f64, at: u64) {
        self.record(index, Change::Step(value), at);
    }
}

// ===== the store =====

/// When an entry is due.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Due {
    Heard(u64),
    Proc(u64),
    /// `Now` or `NowPlus` for an instance that waits for its plan.
    Unfixed(u32),
}

/// The processing frame of `due` at a node whose lead is `lead`.
fn proc_frame(due: Due, lead: u64) -> u64 {
    match due {
        Due::Heard(h) if MUTANT_HEARD_IGNORES_LEAD => h,
        Due::Heard(h) => h.saturating_sub(lead),
        Due::Proc(p) => p,
        Due::Unfixed(_) => u64::MAX,
    }
}

/// One send in the store.
#[derive(Copy, Clone, Debug)]
struct Entry<E> {
    slot: u32,
    inc: u32,
    plan: u64,
    seq: u64,
    due: Due,
    /// `None` for a free entry.
    body: Option<Body<E>>,
    late: bool,
    deferred: bool,
    prev: u32,
    next: u32,
    /// The previous and next entries in the in-use list.
    used_prev: u32,
    used_next: u32,
}

impl<E> Entry<E> {
    const EMPTY: Self = Entry {
        slot: 0,
        inc: 0,
        plan: 0,
        seq: 0,
        due: Due::Unfixed(0),
        body: None,
        late: false,
        deferred: false,
        prev: NIL,
        next: NIL,
        used_prev: NIL,
        used_next: NIL,
    };
}

/// What delivery does with one entry.
enum Act {
    Skip,
    Take,
    /// No room: it stays, deferred, late or not.
    Defer(bool),
}

/// A list of the store.
#[derive(Copy, Clone)]
enum Lst {
    /// A slot's heard (0) or processing (1) list.
    Slot(u32, usize),
    /// Entries waiting for their plan to fix their frame.
    Pend,
}

/// The first time a retraction takes back.
#[derive(Copy, Clone)]
enum Since {
    Heard(u64),
    Proc(u64),
}

/// Whether an entry due at `due`, for a node whose lead is `lead`, is at or
/// after `since`.
fn retracted(due: Due, lead: u64, since: Since, start: u64) -> bool {
    if MUTANT_RETRACT_IGNORES_FROM {
        return true;
    }
    let (heard, proc) = match due {
        Due::Heard(h) => (h, h.saturating_sub(lead)),
        Due::Proc(p) => (p.saturating_add(lead), p),
        Due::Unfixed(_) => (start.saturating_add(lead), start),
    };
    match since {
        Since::Heard(h) => heard >= h,
        Since::Proc(p) => proc >= p,
    }
}

/// The lead of an instance in the latest plan of the chunk that runs it.
fn lead_of(c: &Chunk<'_>, slot: u32, inc: u32) -> u64 {
    c.next
        .and_then(|l| l.find(slot, inc))
        .or_else(|| c.cur.and_then(|l| l.find(slot, inc)))
        .map_or(0, |(lead, _)| lead)
}

/// The lead of an instance in the plan running at the chunk's start, or in
/// the scheduled plan if the running one does not hold it.
fn running_lead(c: &Chunk<'_>, slot: u32, inc: u32) -> u64 {
    c.cur
        .and_then(|l| l.find(slot, inc))
        .or_else(|| c.next.and_then(|l| l.find(slot, inc)))
        .map_or(0, |(lead, _)| lead)
}

/// A queued seek marker.
#[derive(Copy, Clone, Debug, Default)]
struct Marker {
    seq: u64,
    heard: bool,
    frame: u64,
}

/// What a retirement drops.
#[derive(Default)]
struct Lost {
    params: u32,
    events: u32,
    seeks: u32,
}

impl Lost {
    fn body<E>(&mut self, b: &Body<E>) {
        match b {
            Body::Param { .. } => self.params += 1,
            Body::Event { .. } => self.events += 1,
        }
    }

    fn count<E>(&mut self, msg: &Msg<E>) {
        match msg {
            Msg::Send(t) => self.body(&t.body),
            Msg::Retract(_) => {}
            Msg::Reset { .. } => self.seeks += 1,
        }
    }
}

// ===== values queued on the audio thread =====

/// Mutant: a later value does not supersede the ones queued before it.
const MUTANT_AUDIO_PARAM_NO_SUPERSEDE: bool = cfg!(leyline_mutant = "audio_param_no_supersede");
/// Mutant: an in-run value applies from the start of the call.
const MUTANT_AUDIO_PARAM_OFFSET_AT_START: bool =
    cfg!(leyline_mutant = "audio_param_offset_at_start");
/// Mutant: a value for an index past the node's parameters is applied.
const MUTANT_AUDIO_PARAM_UNKNOWN_APPLIED: bool =
    cfg!(leyline_mutant = "audio_param_unknown_applied");
/// Mutant: a value reaches the plan that runs, whatever plan it names.
const MUTANT_AUDIO_PARAM_PLAN_UNCHECKED: bool = cfg!(leyline_mutant = "audio_param_plan_unchecked");

/// One call, as the values queued on the audio thread see it.
#[derive(Copy, Clone)]
pub(crate) struct Call<'a> {
    /// The values queued for it, in queue order, none superseded.
    pub(crate) queued: &'a [QueuedParam],
    /// The engine frame of its first sample.
    pub(crate) start: u64,
    /// The engine frame after its last sample.
    pub(crate) end: u64,
}

/// One place of a [`KeyTable`].
#[derive(Copy, Clone, Default)]
struct KeyPlace {
    /// The pass that wrote it. Older ones are free.
    stamp: u64,
    /// A queued value with the key.
    item: u32,
    /// The earliest offset seen for the key.
    min: u32,
}

/// Whether two queued values name the same parameter of the same plan.
#[inline]
fn same_key(a: &QueuedParam, b: &QueuedParam) -> bool {
    a.id == b.id && a.index == b.index && a.plan == b.plan
}

/// A hash of the (plan, node, index) of `q`.
#[inline]
fn key_hash(q: &QueuedParam) -> u64 {
    let plan = q.plan.get().wrapping_mul(0xD6E8_FEB8_6659_FD93);
    let index = u64::from(q.index).wrapping_mul(0xA076_1D64_78BD_642F);
    let h = (hash_id(q.id) ^ plan ^ index).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 32)
}

/// Finds the queued values that a later one supersedes. Allocated at
/// creation, and at most half full.
pub(crate) struct KeyTable {
    /// A power of two of places.
    places: Box<[KeyPlace]>,
    stamp: u64,
}

impl KeyTable {
    /// A table for queues of at most `capacity` values.
    pub(crate) fn new(capacity: usize) -> Self {
        let len = (2 * capacity).next_power_of_two();
        KeyTable {
            places: vec![KeyPlace::default(); len].into_boxed_slice(),
            stamp: 0,
        }
    }

    /// Removes from `queue` every value that a later one for the same (plan,
    /// node, index) supersedes: one at the later one's offset or after it.
    /// The others keep their order.
    ///
    /// It walks from the newest value back. A value stays exactly when its
    /// offset is below every later one's for its key. It costs O(values),
    /// and never allocates.
    pub(crate) fn supersede(&mut self, queue: &mut Vec<QueuedParam>) {
        let n = queue.len();
        if n < 2 || MUTANT_AUDIO_PARAM_NO_SUPERSEDE {
            return;
        }
        self.stamp += 1;
        let stamp = self.stamp;
        let mask = self.places.len() - 1;
        // The values kept so far are `queue[kept..]`, in their final order.
        let mut kept = n;
        for i in (0..n).rev() {
            let q = queue[i];
            let mut at = key_hash(&q) as usize & mask;
            let keep = loop {
                let p = self.places[at];
                if p.stamp != stamp {
                    // The newest value of its key: always kept, just below.
                    self.places[at] = KeyPlace {
                        stamp,
                        item: (kept - 1) as u32,
                        min: q.offset,
                    };
                    break true;
                }
                if same_key(&queue[p.item as usize], &q) {
                    if q.offset >= p.min {
                        break false;
                    }
                    self.places[at].min = q.offset;
                    break true;
                }
                at = (at + 1) & mask;
            };
            if keep {
                kept -= 1;
                queue[kept] = q;
            }
        }
        queue.copy_within(kept.., 0);
        queue.truncate(n - kept);
    }
}

/// In [`QueuedAt::order`]: an in-run value, after every run-start value.
const IN_RUN: u32 = 1 << 31;

/// One queued value, resolved to an instance of the plan that runs.
#[derive(Copy, Clone, Debug)]
pub(crate) struct QueuedAt {
    pub(crate) slot: u32,
    inc: u32,
    lead: u64,
    pub(crate) index: ParamIndex,
    pub(crate) value: f64,
    /// The engine frame it applies at.
    frame: u64,
    /// Its place among the values at its frame.
    order: u32,
    /// The previous and next values of its slot.
    prev: u32,
    next: u32,
}

impl QueuedAt {
    /// The window from its frame to `end`, for its instance.
    fn window(&self, end: u64) -> Window {
        Window {
            slot: self.slot,
            inc: self.inc,
            lead: self.lead,
            start: self.frame,
            end,
        }
    }

    /// A window from its frame that ends before it: what is due before it.
    pub(crate) fn before(&self) -> Window {
        self.window(self.frame)
    }

    /// A window from its frame that ends after it: what is due by then.
    pub(crate) fn through(&self) -> Window {
        self.window(self.frame + 1)
    }
}

/// The queued values of the plan that runs, for the current call.
///
/// Its lists are allocated at creation. Loading and emptying cost
/// O(values), apart from the sort, whatever the capacity.
pub(crate) struct RunQueue {
    /// Sorted by frame, then order.
    items: Vec<QueuedAt>,
    /// Per state slot: its first value not yet applied.
    heads: Box<[u32]>,
    /// The first item no run has reached yet.
    next: usize,
    /// The values applied in this call, over both its plans.
    applied: usize,
}

impl RunQueue {
    fn new(capacity: usize, slots: usize) -> Self {
        RunQueue {
            items: Vec::with_capacity(capacity),
            heads: vec![NIL; slots].into_boxed_slice(),
            next: 0,
            applied: 0,
        }
    }

    /// Whether no value is loaded.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn clear(&mut self) {
        for q in &self.items {
            self.heads[q.slot as usize] = NIL;
        }
        self.items.clear();
        self.next = 0;
    }

    /// Loads the values of `call` for plan `plan`, whose live nodes are
    /// `nodes` and which runs from engine frame `from`. A value before `from`
    /// applies at `from`.
    ///
    /// What was loaded for the plan before it and not applied is dropped.
    pub(crate) fn load(&mut self, plan: PlanId, nodes: &NodeTable, call: &Call<'_>, from: u64) {
        self.clear();
        for (i, q) in call.queued.iter().enumerate() {
            let offset = if MUTANT_AUDIO_PARAM_OFFSET_AT_START {
                0
            } else {
                q.offset
            };
            let at = call.start + u64::from(offset);
            let other = q.plan != plan && !MUTANT_AUDIO_PARAM_PLAN_UNCHECKED;
            if other || at >= call.end {
                continue;
            }
            let Some(n) = nodes.find(q.id) else {
                continue;
            };
            let unknown = q.index >= n.params && !MUTANT_AUDIO_PARAM_UNKNOWN_APPLIED;
            if unknown || n.slot as usize >= self.heads.len() {
                continue;
            }
            let class = if q.start { 0 } else { IN_RUN };
            self.items.push(QueuedAt {
                slot: n.slot,
                inc: n.inc,
                lead: n.lead,
                index: q.index,
                value: q.value,
                frame: at.max(from),
                order: class | i as u32,
                prev: NIL,
                next: NIL,
            });
        }
        self.items.sort_unstable_by_key(|q| (q.frame, q.order));
        for i in (0..self.items.len()).rev() {
            let slot = self.items[i].slot as usize;
            let head = core::mem::replace(&mut self.heads[slot], i as u32);
            self.items[i].next = head;
            if head != NIL {
                self.items[head as usize].prev = i as u32;
            }
        }
    }

    /// Mutant: what `carried` leaves at engine frame `frame` if it applies
    /// after the values queued there.
    pub(crate) fn carried_last(&mut self, carried: &[CarriedParam], frame: u64) {
        for q in self.items.iter_mut().filter(|q| q.frame == frame) {
            let same = |c: &&CarriedParam| c.slot == q.slot && c.index == q.index;
            if let Some(c) = carried.iter().rev().find(same) {
                q.value = c.value;
            }
        }
    }

    /// Empties the queue at the end of a call. Returns how many values the
    /// call applied.
    pub(crate) fn finish(&mut self) -> usize {
        self.clear();
        core::mem::take(&mut self.applied)
    }

    /// The value `k` places after the first one no run has reached, if it is
    /// due before engine frame `end`.
    pub(crate) fn due(&self, k: usize, end: u64) -> Option<QueuedAt> {
        let q = self.items.get(self.next + k)?;
        (q.frame < end).then_some(*q)
    }

    /// Passes the first value no run had reached.
    pub(crate) fn advance(&mut self) {
        self.next += 1;
    }

    /// Makes `head` the first value of `slot` not yet applied, after `n` more
    /// were.
    fn set_head(&mut self, slot: u32, head: u32, n: usize) {
        self.heads[slot as usize] = head;
        if head != NIL {
            self.items[head as usize].prev = NIL;
        }
        self.applied += n;
    }

    /// Counts the first value of `slot` as applied, and unlinks it.
    pub(crate) fn pop(&mut self, slot: u32) {
        let head = self.heads[slot as usize];
        debug_assert_ne!(head, NIL, "a value was popped twice");
        if head != NIL {
            let next = self.items[head as usize].next;
            self.set_head(slot, next, 1);
        }
    }

    /// Moves the values of `w`'s slot due before `w.end` into `out`, which
    /// is sorted by frame. Each goes after what `out` holds at its frame.
    ///
    /// `out` has room for them beyond control's changes, so this never
    /// allocates.
    #[inline]
    fn take(&mut self, w: &Window, out: &mut Vec<ParamEvent>) {
        if self.items.is_empty() {
            return;
        }
        let first = self.heads.get(w.slot as usize).copied().unwrap_or(NIL);
        let (mut i, mut last, mut n) = (first, NIL, 0_usize);
        while i != NIL && self.items[i as usize].frame < w.end {
            last = i;
            n += 1;
            i = self.items[i as usize].next;
        }
        if n == 0 {
            return;
        }
        self.set_head(w.slot, i, n);
        // Merge from the back: `out[..a]` is control's part still to place,
        // and everything from `at` on is in place.
        let mut a = out.len();
        let mut at = a + n;
        debug_assert!(at <= out.capacity(), "the room was reserved");
        let blank = ParamEvent {
            frame: 0,
            index: 0,
            change: Change::Step(0.0),
            late: false,
            deferred: false,
        };
        out.resize(at, blank);
        while last != NIL {
            let q = self.items[last as usize];
            let frame = q.frame.saturating_sub(w.start) as u32;
            at -= 1;
            if a > 0 && out[a - 1].frame > frame {
                a -= 1;
                out[at] = out[a];
            } else {
                out[at] = ParamEvent {
                    frame,
                    index: q.index,
                    change: Change::Step(q.value),
                    ..blank
                };
                last = q.prev;
            }
        }
    }

    /// Hands `apply` the values of `w`'s slot at the run's first frame, in
    /// order, with their engine frame. It removes nothing.
    fn peek(&self, w: &Window, mut apply: impl FnMut(ParamIndex, Change, u64)) {
        if self.items.is_empty() {
            return;
        }
        let mut i = self.heads.get(w.slot as usize).copied().unwrap_or(NIL);
        while i != NIL {
            let q = self.items[i as usize];
            if q.frame > w.start {
                break;
            }
            apply(q.index, Change::Step(q.value), q.frame);
            i = q.next;
        }
    }
}

/// The runner's end of the message ring, with the store and the seek ring.
pub(crate) struct Pipeline<E> {
    rx: Consumer<Msg<E>>,
    inbox: Vec<(Msg<E>, u64)>,
    queue_cap: usize,
    seq: u64,
    entries: Box<[Entry<E>]>,
    free: Vec<u32>,
    /// Per slot: `[heard, processing]`, each `[head, tail]`.
    lists: Box<[[[u32; 2]; 2]]>,
    pend: [u32; 2],
    markers: Box<[Marker]>,
    m_head: usize,
    m_len: usize,
    m_seq: u64,
    /// Per slot: the last marker taken.
    seen: Box<[u64]>,
    /// Credits to give back at the end of the chunk.
    owed: u32,
    seeks_owed: u32,
    /// The first entry of the in-use list.
    used: u32,
    /// Entries in the store: the length of the in-use list.
    live: u32,
    /// The values queued on the audio thread for the current call.
    pub(crate) queue: RunQueue,
    /// Entries the adoptions visited, for the tests.
    #[cfg(all(test, not(loom)))]
    visits: u64,
}

impl<E: Copy> Pipeline<E> {
    /// Pops the available messages into the inbox. Call it at the block
    /// start, **before** taking from the mailbox.
    ///
    /// It never allocates: it stops once the inbox is full.
    pub(crate) fn collect(&mut self) {
        while self.inbox.len() < self.queue_cap {
            let Some(msg) = self.rx.pop() else {
                break;
            };
            self.inbox.push((msg, self.seq));
            self.seq += 1;
        }
    }

    fn ent(&self, i: u32) -> Entry<E> {
        self.entries[i as usize]
    }

    fn ent_mut(&mut self, i: u32) -> &mut Entry<E> {
        &mut self.entries[i as usize]
    }

    fn list_of(e: &Entry<E>) -> Lst {
        match e.due {
            Due::Heard(_) => Lst::Slot(e.slot, 0),
            Due::Proc(_) => Lst::Slot(e.slot, 1),
            Due::Unfixed(_) => Lst::Pend,
        }
    }

    fn ends(&mut self, l: Lst) -> &mut [u32; 2] {
        match l {
            Lst::Slot(s, k) => &mut self.lists[s as usize][k],
            Lst::Pend => &mut self.pend,
        }
    }

    fn key(&self, i: u32) -> u64 {
        match self.ent(i).due {
            Due::Heard(f) | Due::Proc(f) => f,
            Due::Unfixed(_) => 0,
        }
    }

    /// Links entry `i` into its list: after every entry whose (key, arrival)
    /// is below its own, walking back from the tail. Arrival breaks ties, so
    /// the result does not depend on the order in which entries are linked.
    fn insert(&mut self, i: u32) {
        let e = self.ent(i);
        let l = Self::list_of(&e);
        let mut after = self.ends(l)[1];
        if matches!(l, Lst::Slot(..)) {
            let key = (self.key(i), e.seq);
            while after != NIL && (self.key(after), self.ent(after).seq) > key {
                after = self.ent(after).prev;
            }
        }
        let next = if after == NIL {
            self.ends(l)[0]
        } else {
            self.ent(after).next
        };
        let m = self.ent_mut(i);
        m.prev = after;
        m.next = next;
        if after == NIL {
            self.ends(l)[0] = i;
        } else {
            self.ent_mut(after).next = i;
        }
        if next == NIL {
            self.ends(l)[1] = i;
        } else {
            self.ent_mut(next).prev = i;
        }
    }

    fn unlink(&mut self, i: u32) {
        let e = self.ent(i);
        let l = Self::list_of(&e);
        if e.prev == NIL {
            self.ends(l)[0] = e.next;
        } else {
            self.ent_mut(e.prev).next = e.next;
        }
        if e.next == NIL {
            self.ends(l)[1] = e.prev;
        } else {
            self.ent_mut(e.next).prev = e.prev;
        }
    }

    /// Links entry `i` at the head of the in-use list.
    fn link_used(&mut self, i: u32) {
        let head = self.used;
        let m = self.ent_mut(i);
        m.used_prev = NIL;
        m.used_next = head;
        if head != NIL {
            self.ent_mut(head).used_prev = i;
        }
        self.used = i;
        self.live += 1;
    }

    /// Unlinks entry `i` from the in-use list. Its neighbours stay linked,
    /// so a walk that already holds the next entry goes on.
    fn unlink_used(&mut self, i: u32) {
        let e = self.ent(i);
        if e.used_prev == NIL {
            self.used = e.used_next;
        } else {
            self.ent_mut(e.used_prev).used_next = e.used_next;
        }
        if e.used_next != NIL {
            self.ent_mut(e.used_next).used_prev = e.used_prev;
        }
        self.live -= 1;
    }

    /// Removes entry `i` from the store, owing its credit back.
    fn release(&mut self, i: u32) {
        self.unlink(i);
        self.unlink_used(i);
        *self.ent_mut(i) = Entry::EMPTY;
        self.free.push(i);
        self.owed += 1;
    }

    fn gone(d: &mut DeliveryStats, body: &Body<E>) {
        match body {
            Body::Event { .. } => d.events_dropped_gone += 1,
            Body::Param { .. } => d.params_dropped_gone += 1,
        }
    }

    /// Places every newly collected message for the chunk `c`, as if no
    /// instance were asleep. The runner always routes with
    /// [`route_with`](Self::route_with); this is for the tests.
    #[cfg(test)]
    pub(crate) fn route(&mut self, c: &Chunk<'_>, d: &mut DeliveryStats) {
        self.route_with(c, &|_| false, d);
    }

    /// Places every newly collected message for the chunk `c`. `asleep`
    /// tells whether the instance in a state slot is asleep in a suspended
    /// group: its past-due events are dropped and counted, and its past-due
    /// parameter changes collapse per index.
    pub(crate) fn route_with(
        &mut self,
        c: &Chunk<'_>,
        asleep: &dyn Fn(u32) -> bool,
        d: &mut DeliveryStats,
    ) {
        let mut inbox = core::mem::take(&mut self.inbox);
        if MUTANT_RETRACT_FIRST {
            for (msg, _) in &inbox {
                if let Msg::Retract(r) = msg {
                    self.retract(c, r, d);
                }
            }
        }
        for (msg, seq) in inbox.drain(..) {
            match msg {
                Msg::Send(t) => self.place(c, t, seq, asleep, d),
                Msg::Retract(r) => {
                    if !MUTANT_RETRACT_FIRST {
                        self.retract(c, &r, d);
                    }
                }
                Msg::Reset { at } => self.mark(c, at),
            }
        }
        self.inbox = inbox;
    }

    fn place(
        &mut self,
        c: &Chunk<'_>,
        t: Timed<E>,
        seq: u64,
        asleep: &dyn Fn(u32) -> bool,
        d: &mut DeliveryStats,
    ) {
        let in_cur = c.cur.is_some_and(|l| live(l, t.slot, t.inc, &t.body));
        let in_next = c.next.is_some_and(|l| live(l, t.slot, t.inc, &t.body));
        let newest = c.next.or(c.cur).map(|l| l.id());
        let lost = !in_cur && !in_next && newest.is_some_and(|id| id >= t.plan);
        if lost || t.slot as usize >= self.lists.len() {
            Self::gone(d, &t.body);
            self.owed += 1;
            return;
        }
        let due = match t.at {
            Time::Heard(h) if MUTANT_HEARD_AT_SEND => {
                Due::Proc(h.saturating_sub(running_lead(c, t.slot, t.inc)))
            }
            Time::Heard(h) => Due::Heard(h),
            Time::Processing(p) => Due::Proc(p),
            Time::Now | Time::NowPlus(_) => {
                let o = if MUTANT_NOW_PLUS_NO_OFFSET {
                    0
                } else {
                    t.at.now_offset().unwrap_or(0)
                };
                match (in_cur, in_next, c.split) {
                    (true, _, _) => Due::Proc(c.start + u64::from(o)),
                    (false, true, Some(k)) => Due::Proc(c.start + u64::from(o.max(k))),
                    _ => Due::Unfixed(o),
                }
            }
        };
        let sleeping = (in_cur || in_next) && asleep(t.slot);
        if sleeping
            && matches!(t.body, Body::Event { .. })
            && !MUTANT_SUSPENDED_EVENTS_DELIVERED
            && !matches!(due, Due::Unfixed(_))
            && proc_frame(due, lead_of(c, t.slot, t.inc)) < c.start
        {
            // Already past due for an asleep instance: certainly dropped.
            if !MUTANT_SUSPENDED_DROP_UNCOUNTED {
                d.events_dropped_suspended += 1;
            }
            self.owed += 1;
            return;
        }
        let Some(i) = self.free.pop() else {
            // By the credits, never: a slot is free for every message.
            Self::gone(d, &t.body);
            self.owed += 1;
            return;
        };
        *self.ent_mut(i) = Entry {
            slot: t.slot,
            inc: t.inc,
            plan: t.plan,
            seq,
            due,
            body: Some(t.body),
            late: false,
            deferred: false,
            prev: NIL,
            next: NIL,
            used_prev: NIL,
            used_next: NIL,
        };
        self.insert(i);
        self.link_used(i);
        if MUTANT_CREDIT_EARLY {
            self.owed += 1;
        }
        if sleeping && let Body::Param { index, .. } = t.body {
            self.compact(c, t.slot, t.inc, index, d);
        }
    }

    /// Collapses the past-due changes of parameter `index` of the asleep
    /// instance `(slot, inc)` to the latest one by (frame, arrival). The
    /// others leave the store, counted as applied while suspended: applying
    /// them in order at resume would leave the latest in the records.
    fn compact(
        &mut self,
        c: &Chunk<'_>,
        slot: u32,
        inc: u32,
        index: ParamIndex,
        d: &mut DeliveryStats,
    ) {
        let Some(l) = self.lists.get(slot as usize).copied() else {
            return;
        };
        let lead = lead_of(c, slot, inc);
        let start = c.start;
        let hit = |e: &Entry<E>| {
            e.inc == inc
                && matches!(e.body, Some(Body::Param { index: i, .. }) if i == index)
                && proc_frame(e.due, lead) < start
        };
        let mut best: Option<(u64, u64, u32)> = None;
        for ends in l {
            let mut i = ends[0];
            while i != NIL {
                let e = self.ent(i);
                if hit(&e) {
                    let key = (proc_frame(e.due, lead), e.seq);
                    if best.is_none_or(|b| key > (b.0, b.1)) {
                        best = Some((key.0, key.1, i));
                    }
                }
                i = e.next;
            }
        }
        let Some((_, _, keep)) = best else {
            return;
        };
        for k in 0..2 {
            let mut i = self.lists[slot as usize][k][0];
            while i != NIL {
                let e = self.ent(i);
                let next = e.next;
                if i != keep && hit(&e) {
                    self.release(i);
                    d.params_applied_suspended += 1;
                }
                i = next;
            }
        }
    }

    fn hit(e: &Entry<E>, target: Option<(u32, u32)>, r: &Retraction) -> bool {
        let who = target.is_none_or(|(s, inc)| s == e.slot && inc == e.inc);
        let what = match e.body {
            Some(Body::Event { .. }) => r.events,
            Some(Body::Param { .. }) => r.params,
            None => false,
        };
        who && what
    }

    fn take_back(&mut self, i: u32, d: &mut DeliveryStats) {
        match self.ent(i).body {
            Some(Body::Event { .. }) if MUTANT_RETRACT_AS_LOSS => d.events_dropped_gone += 1,
            Some(Body::Param { .. }) if MUTANT_RETRACT_AS_LOSS => d.params_dropped_gone += 1,
            Some(Body::Event { .. }) => d.events_retracted += 1,
            Some(Body::Param { .. }) => d.params_retracted += 1,
            None => return,
        }
        self.release(i);
    }

    fn retract(&mut self, c: &Chunk<'_>, r: &Retraction, d: &mut DeliveryStats) {
        let since = match r.from {
            Time::Heard(h) => Since::Heard(h),
            Time::Processing(p) => Since::Proc(p),
            t => Since::Proc(c.start + u64::from(t.now_offset().unwrap_or(0))),
        };
        let target = r.target.map(|t| (t.slot, t.inc));
        match target {
            Some((slot, _)) => {
                if (slot as usize) < self.lists.len() {
                    self.retract_slot(c, slot, target, since, r, d);
                }
            }
            None => {
                for slot in 0..self.lists.len() as u32 {
                    self.retract_slot(c, slot, None, since, r, d);
                }
            }
        }
        let mut i = self.pend[0];
        while i != NIL {
            let e = self.ent(i);
            let next = e.next;
            let lead = lead_of(c, e.slot, e.inc);
            if Self::hit(&e, target, r) && retracted(e.due, lead, since, c.start) {
                self.take_back(i, d);
            }
            i = next;
        }
    }

    /// Takes back the suffix of `slot`'s two lists that `r` covers.
    fn retract_slot(
        &mut self,
        c: &Chunk<'_>,
        slot: u32,
        target: Option<(u32, u32)>,
        since: Since,
        r: &Retraction,
        d: &mut DeliveryStats,
    ) {
        for k in 0..2 {
            let mut i = self.lists[slot as usize][k][1];
            while i != NIL {
                let e = self.ent(i);
                let prev = e.prev;
                if !retracted(e.due, lead_of(c, e.slot, e.inc), since, c.start) {
                    break;
                }
                if Self::hit(&e, target, r) {
                    self.take_back(i, d);
                }
                i = prev;
            }
        }
    }

    fn mark(&mut self, c: &Chunk<'_>, at: Time) {
        let (heard, frame) = match at {
            Time::Heard(h) => (true, h),
            Time::Processing(p) => (false, p),
            t => (false, c.start + u64::from(t.now_offset().unwrap_or(0))),
        };
        let cap = self.markers.len();
        if self.m_len >= cap {
            // By the seek credits, never.
            self.seeks_owed += 1;
            return;
        }
        self.m_seq += 1;
        let at = (self.m_head + self.m_len) % cap;
        self.markers[at] = Marker {
            seq: self.m_seq,
            heard,
            frame,
        };
        self.m_len += 1;
    }

    /// Hands `emit` the frame within the run, and lateness, of each marker
    /// slot `slot` has not taken yet and that falls before `end` at lead
    /// `lead`, in order. It stops at the first marker not yet due.
    pub(crate) fn take_seeks(
        &mut self,
        slot: u32,
        lead: u64,
        start: u64,
        end: u64,
        mut emit: impl FnMut(u32, bool),
    ) {
        let Some(seen) = self.seen.get_mut(slot as usize) else {
            return;
        };
        let cap = self.markers.len();
        for k in 0..self.m_len {
            let m = self.markers[(self.m_head + k) % cap];
            if m.seq <= *seen {
                continue;
            }
            let f = if m.heard && !MUTANT_SEEK_UNCONVERTED {
                m.frame.saturating_sub(lead)
            } else {
                m.frame
            };
            if f >= end {
                break;
            }
            emit(f.saturating_sub(start) as u32, f < start);
            *seen = m.seq;
        }
    }

    /// Marks every marker that slot `slot` would take before engine frame
    /// `before`, at lead `lead`, as taken, without delivering it. A resuming
    /// instance calls it: its `Suspended` reset subsumes those seeks.
    pub(crate) fn skip_seeks(&mut self, slot: u32, lead: u64, before: u64) {
        self.take_seeks(slot, lead, before, before, |_, _| {});
    }

    /// Ends a chunk that ended at engine frame `end`: retires the markers
    /// every op is past, and gives back what is owed.
    pub(crate) fn end_chunk(&mut self, end: u64, credits: &Credits, seeks: &Credits) {
        let cap = self.markers.len();
        while self.m_len > 0 && self.markers[self.m_head].frame < end {
            self.m_head = (self.m_head + 1) % cap;
            self.m_len -= 1;
            self.seeks_owed += 1;
        }
        credits.give_back(core::mem::take(&mut self.owed));
        seeks.give_back(core::mem::take(&mut self.seeks_owed));
    }

    /// Plan `new` takes over at engine frame `frame`, in the chunk that
    /// starts at `start`: waiting `Now` entries of its instances get their
    /// frame, and entries it shows gone are dropped and counted.
    ///
    /// It walks the in-use list, so it costs O(live entries), and nothing
    /// with none in use. A release during the walk unlinks only the entry
    /// released, after the walk has read the next one.
    pub(crate) fn adopt(
        &mut self,
        new: &dyn Lookup,
        frame: u64,
        start: u64,
        d: &mut DeliveryStats,
    ) {
        if self.live == 0 {
            return;
        }
        let id = new.id();
        let mut i = self.used;
        while i != NIL {
            let next = self.ent(i).used_next;
            if MUTANT_WALK_SKIPS_LAST && next == NIL {
                break;
            }
            #[cfg(all(test, not(loom)))]
            {
                self.visits += 1;
            }
            self.settle(new, id, i, frame, start, d);
            i = next;
        }
    }

    /// Settles entry `i` at the adoption of `new`, whose id is `id`, at
    /// engine frame `frame` in the chunk that starts at `start`: a waiting
    /// `Now` entry of an instance `new` runs gets its frame, and an entry
    /// `new` shows gone is dropped and counted. A free entry is left alone.
    fn settle(
        &mut self,
        new: &dyn Lookup,
        id: u64,
        i: u32,
        frame: u64,
        start: u64,
        d: &mut DeliveryStats,
    ) {
        let e = self.ent(i);
        let Some(body) = e.body else {
            return;
        };
        if live(new, e.slot, e.inc, &body) {
            if let Due::Unfixed(o) = e.due {
                self.unlink(i);
                self.ent_mut(i).due = Due::Proc(frame.max(start + u64::from(o)));
                self.insert(i);
            }
        } else if e.plan <= id {
            Self::gone(d, &body);
            self.release(i);
        }
    }

    /// The adoption walk of version 0.3.0, over the whole capacity. The
    /// tests compare [`adopt`](Self::adopt) with it.
    #[cfg(all(test, not(loom)))]
    fn adopt_by_capacity(
        &mut self,
        new: &dyn Lookup,
        frame: u64,
        start: u64,
        d: &mut DeliveryStats,
    ) {
        let id = new.id();
        for i in 0..self.entries.len() as u32 {
            self.settle(new, id, i, frame, start, d);
        }
    }

    /// Walks the entries of `w`'s slot due before `w.end`, in (processing
    /// frame, arrival) order, handing each of its instance to `f`.
    fn walk(&mut self, w: &Window, mut f: impl FnMut(&Entry<E>, u64) -> Act) {
        let Some(l) = self.lists.get(w.slot as usize).copied() else {
            return;
        };
        let (mut h, mut p) = (l[0][0], l[1][0]);
        loop {
            let hk = (h != NIL).then(|| {
                let e = self.ent(h);
                (proc_frame(e.due, w.lead), e.seq)
            });
            let pk = (p != NIL).then(|| {
                let e = self.ent(p);
                (proc_frame(e.due, w.lead), e.seq)
            });
            let (i, frame) = match (hk, pk) {
                (Some(a), Some(b)) if a <= b => {
                    let i = h;
                    h = self.ent(h).next;
                    (i, a.0)
                }
                (Some(a), None) => {
                    let i = h;
                    h = self.ent(h).next;
                    (i, a.0)
                }
                (_, Some(b)) => {
                    let i = p;
                    p = self.ent(p).next;
                    (i, b.0)
                }
                (None, None) => break,
            };
            if frame >= w.end {
                break;
            }
            let e = self.ent(i);
            if e.inc != w.inc && !MUTANT_SKIP_INCARNATION {
                continue;
            }
            match f(&e, frame) {
                Act::Skip => {}
                Act::Defer(late) => {
                    let m = self.ent_mut(i);
                    m.deferred = true;
                    m.late = late || MUTANT_DEFERRED_FLAGGED_LATE;
                }
                Act::Take => self.release(i),
            }
        }
    }

    /// The parameter changes of `w`, at most `cap`, into `out`, sorted by
    /// frame, then arrival. The rest stay, deferred.
    ///
    /// The values queued on the audio thread for the instance are added after
    /// control's at each frame. They do not count against `cap`: `out` has
    /// room for them beyond it.
    pub(crate) fn take_params(
        &mut self,
        w: &Window,
        cap: usize,
        out: &mut Vec<ParamEvent>,
        d: &mut DeliveryStats,
    ) {
        out.clear();
        let cap = cap.min(out.capacity());
        let start = w.start;
        self.walk(w, |e, frame| {
            let Some(Body::Param { index, change }) = e.body else {
                return Act::Skip;
            };
            let late = e.late || (!e.deferred && frame < start);
            if out.len() >= cap {
                return Act::Defer(late);
            }
            if late && MUTANT_LATE_DROPPED {
                return Act::Take;
            }
            let change = if MUTANT_RAMP_DROPPED {
                Change::Step(change.target())
            } else {
                change
            };
            out.push(ParamEvent {
                frame: frame.saturating_sub(start) as u32,
                index,
                change,
                late: late && !MUTANT_LATE_UNFLAGGED,
                deferred: e.deferred,
            });
            if !MUTANT_LATE_UNCOUNTED {
                d.params_late += u64::from(late);
            }
            if !MUTANT_DEFERRED_UNCOUNTED {
                d.params_deferred += u64::from(e.deferred);
            }
            Act::Take
        });
        self.queue.take(w, out);
    }

    /// Hands `apply` each parameter change that
    /// [`take_params`](Self::take_params) with the same window and the same
    /// effective room `cap` would deliver at frame 0 neither late nor
    /// deferred, in delivery order, with its engine frame. It removes and
    /// flags nothing.
    ///
    /// `cap` must be the room `take_params` will use: the smaller of its
    /// `cap` and its output's capacity. Nothing touches the slot's lists
    /// between the two calls, so the selection is identical.
    pub(crate) fn peek_params(
        &mut self,
        w: &Window,
        cap: usize,
        mut apply: impl FnMut(ParamIndex, Change, u64),
    ) {
        let start = w.start;
        let mut n = 0_usize;
        self.walk(w, |e, frame| {
            let Some(Body::Param { index, change }) = e.body else {
                return Act::Skip;
            };
            let late = e.late || (!e.deferred && frame < start);
            if n >= cap {
                return Act::Skip;
            }
            if late && MUTANT_LATE_DROPPED {
                return Act::Skip;
            }
            n += 1;
            if !late && !e.deferred && frame == start {
                let change = if MUTANT_RAMP_DROPPED {
                    Change::Step(change.target())
                } else {
                    change
                };
                apply(index, change, frame);
            }
            Act::Skip
        });
        self.queue.peek(w, apply);
    }

    /// Resumes the instance of `w` at engine frame `w.start` after a
    /// suspension.
    ///
    /// - Every parameter change due before `w.start` is applied to `rec` in
    ///   (frame, arrival) order, with `since` its own frame, and leaves the
    ///   store, counted in `params_applied_suspended`.
    /// - Every event due before `w.start` is dropped, counted in
    ///   `events_dropped_suspended`.
    /// - Entries due at or after `w.start` stay.
    ///
    /// `w.end` is ignored. Returns the changes applied and the events
    /// dropped.
    pub(crate) fn resume(
        &mut self,
        w: &Window,
        rec: ParamRecords<'_>,
        d: &mut DeliveryStats,
    ) -> (u32, u32) {
        let mut rec = rec;
        let r = w.start;
        let walk_w = Window {
            end: if MUTANT_SUSPENDED_WAKE_EVENT_DROPPED {
                u64::MAX
            } else {
                r
            },
            ..*w
        };
        let (mut applied, mut dropped) = (0_u32, 0_u32);
        self.walk(&walk_w, |e, frame| match e.body {
            Some(Body::Param { index, change }) => {
                if frame >= r {
                    return Act::Skip;
                }
                if !MUTANT_SUSPENDED_PARAM_DROPPED {
                    rec.record(index, change, frame);
                }
                applied += 1;
                d.params_applied_suspended += 1;
                Act::Take
            }
            Some(Body::Event { .. }) => {
                if MUTANT_SUSPENDED_EVENTS_DELIVERED {
                    return Act::Skip;
                }
                if frame >= r && !MUTANT_SUSPENDED_WAKE_EVENT_DROPPED {
                    return Act::Skip;
                }
                dropped += 1;
                if !MUTANT_SUSPENDED_DROP_UNCOUNTED {
                    d.events_dropped_suspended += 1;
                }
                Act::Take
            }
            None => Act::Skip,
        });
        (applied, dropped)
    }

    /// Applies every parameter change of `w`'s instance due before `w.end` to
    /// `rec`, in (frame, arrival) order, as a resume would, and counts it in
    /// `params_applied_suspended`. Events stay.
    ///
    /// For an asleep instance, before a newer value goes into its records.
    pub(crate) fn apply_asleep(
        &mut self,
        w: &Window,
        rec: &mut ParamRecords<'_>,
        d: &mut DeliveryStats,
    ) {
        self.walk(w, |e, frame| {
            let Some(Body::Param { index, change }) = e.body else {
                return Act::Skip;
            };
            rec.record(index, change, frame);
            d.params_applied_suspended += 1;
            Act::Take
        });
    }

    /// Hands `emit` the events of `w` for event input `port`, at most
    /// `room`, as items of feed `feed`. The rest stay, deferred. Returns how
    /// many it handed.
    pub(crate) fn take_events(
        &mut self,
        w: &Window,
        port: u16,
        feed: u16,
        room: usize,
        d: &mut DeliveryStats,
        mut emit: impl FnMut(EventIn<E>),
    ) -> usize {
        let mut n = 0;
        let start = w.start;
        self.walk(w, |e, frame| {
            let Some(Body::Event { port: p, event }) = e.body else {
                return Act::Skip;
            };
            if p != port {
                return Act::Skip;
            }
            let late = e.late || (!e.deferred && frame < start);
            if n >= room {
                return Act::Defer(late);
            }
            if late && MUTANT_LATE_DROPPED {
                return Act::Take;
            }
            emit(EventIn {
                frame: frame.saturating_sub(start) as u32,
                late: late && !MUTANT_LATE_UNFLAGGED,
                deferred: e.deferred,
                feed,
                kind: Incoming::Event(event),
            });
            n += 1;
            if !MUTANT_LATE_UNCOUNTED {
                d.events_late += u64::from(late);
            }
            if !MUTANT_DEFERRED_UNCOUNTED {
                d.events_deferred += u64::from(e.deferred);
            }
            Act::Take
        });
        n
    }

    /// Drops every message the pipeline holds or the ring still carries, and
    /// gives every credit back. Control calls it at shutdown, while it holds
    /// the runner role.
    ///
    /// Returns the parameter changes and the events dropped.
    pub(crate) fn drop_all(&mut self, credits: &Credits, seeks: &Credits) -> (u32, u32) {
        let mut lost = Lost::default();
        for i in 0..self.entries.len() as u32 {
            if let Some(body) = self.ent(i).body {
                lost.body(&body);
                *self.ent_mut(i) = Entry::EMPTY;
                self.free.push(i);
            }
        }
        for l in self.lists.iter_mut() {
            *l = [[NIL; 2]; 2];
        }
        self.pend = [NIL; 2];
        self.used = NIL;
        self.live = 0;
        for (msg, _) in self.inbox.drain(..) {
            lost.count(&msg);
        }
        while let Some(msg) = self.rx.pop() {
            lost.count(&msg);
        }
        lost.seeks += self.m_len as u32;
        self.m_len = 0;
        self.m_head = 0;
        credits.give_back(lost.params + lost.events + core::mem::take(&mut self.owed));
        seeks.give_back(lost.seeks + core::mem::take(&mut self.seeks_owed));
        (lost.params, lost.events)
    }

    /// Entries in the store.
    #[cfg(test)]
    pub(crate) fn stored(&self) -> usize {
        self.entries.iter().filter(|e| e.body.is_some()).count()
    }

    /// The length of the in-use list, walked.
    #[cfg(all(test, not(loom)))]
    fn used_len(&self) -> usize {
        let mut n = 0;
        let mut i = self.used;
        while i != NIL {
            n += 1;
            i = self.ent(i).used_next;
        }
        n
    }
}

/// Creates the message ring with every list allocated from `cfg`.
pub(crate) fn message_channel<E>(cfg: &Config) -> (Sender<E>, Pipeline<E>) {
    let q = cfg.send_queue_len as usize;
    let c = cfg.timed_send_capacity as usize;
    let slots = cfg.slot_capacity();
    let (tx, rx) = ring::channel(q);
    (
        Sender { tx },
        Pipeline {
            rx,
            inbox: Vec::with_capacity(q),
            queue_cap: q,
            seq: 0,
            entries: (0..c).map(|_| Entry::EMPTY).collect(),
            free: (0..c as u32).rev().collect(),
            lists: vec![[[NIL; 2]; 2]; slots].into_boxed_slice(),
            pend: [NIL; 2],
            markers: vec![Marker::default(); usize::from(cfg.seek_queue_len).max(1)]
                .into_boxed_slice(),
            m_head: 0,
            m_len: 0,
            m_seq: 0,
            seen: vec![0; slots].into_boxed_slice(),
            owed: 0,
            seeks_owed: 0,
            used: NIL,
            live: 0,
            queue: RunQueue::new(cfg.audio_param_capacity as usize, slots),
            #[cfg(all(test, not(loom)))]
            visits: 0,
        },
    )
}

/// Records each parameter's last change in a run that started at engine
/// frame `run_frame`: its target, its ramp length and its start frame.
#[inline]
pub(crate) fn apply_events(
    params: &mut [f64],
    ramps: &mut [u32],
    since: &mut [u64],
    run_frame: u64,
    events: &[ParamEvent],
) {
    for e in events {
        let i = usize::from(e.index);
        if let Some(p) = params.get_mut(i) {
            *p = e.change.target();
        }
        if let Some(r) = ramps.get_mut(i) {
            *r = e.change.frames();
        }
        if let Some(s) = since.get_mut(i) {
            *s = run_frame + u64::from(e.frame);
        }
    }
}

/// Under `ParamVisibility::FromRunStart`, records the changes of a run that
/// started at engine frame `run_frame` that fall at its first frame and are
/// neither late nor deferred, before the node runs.
///
/// They stay in `events`, so the node still sees them in `param_events` at
/// frame 0, and `apply_events` after the run records them again, to the
/// same values.
#[inline]
pub(crate) fn apply_run_start(
    params: &mut [f64],
    ramps: &mut [u32],
    since: &mut [u64],
    run_frame: u64,
    events: &[ParamEvent],
) {
    if MUTANT_PARAM_VISIBILITY_IGNORED {
        return;
    }
    let mut rec = ParamRecords {
        params,
        ramps,
        since,
    };
    for e in events.iter().take_while(|e| e.frame == 0) {
        if !e.late && !e.deferred {
            rec.record(e.index, e.change, run_frame);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    /// A plan: its id, its live instances `(slot, inc, lead)`, and whether
    /// control feeds every event input.
    struct Fake {
        id: u64,
        live: &'static [(u32, u32, u64)],
        fed: bool,
    }

    impl Lookup for Fake {
        fn id(&self) -> u64 {
            self.id
        }
        fn find(&self, slot: u32, inc: u32) -> Option<(u64, bool)> {
            self.live
                .iter()
                .find(|x| x.0 == slot && x.1 == inc)
                .map(|x| (x.2, false))
        }
        fn find_slot(&self, slot: u32) -> Option<(u64, bool)> {
            self.live.iter().find(|x| x.0 == slot).map(|x| (x.2, false))
        }
        fn fed(&self, slot: u32, inc: u32, _port: u16) -> bool {
            self.fed && self.find(slot, inc).is_some()
        }
    }

    fn cfg(queue: u32, room: u32) -> Config {
        let mut c = Config::new(48_000, 64);
        c.max_nodes = 4;
        c.max_fading_nodes = 0;
        c.send_queue_len = queue;
        c.timed_send_capacity = room;
        c.seek_queue_len = 2;
        c
    }

    fn param(slot: u32, at: Time, value: f64) -> Msg<u8> {
        Msg::Send(Timed {
            slot,
            inc: 1,
            plan: 1,
            at,
            body: Body::Param {
                index: 0,
                change: Change::Step(value),
            },
        })
    }

    fn event(slot: u32, at: Time, e: u8) -> Msg<u8> {
        Msg::Send(Timed {
            slot,
            inc: 1,
            plan: 1,
            at,
            body: Body::Event { port: 0, event: e },
        })
    }

    fn retract(from: Time) -> Msg<u8> {
        Msg::Retract(Retraction {
            target: None,
            from,
            events: true,
            params: true,
        })
    }

    fn win(slot: u32, lead: u64, start: u64, end: u64) -> Window {
        Window {
            slot,
            inc: 1,
            lead,
            start,
            end,
        }
    }

    struct Rig {
        stats: Stats,
        credits: Credits,
        seeks: Credits,
        tx: Sender<u8>,
        rx: Pipeline<u8>,
        d: DeliveryStats,
    }

    fn rig(queue: u32, room: u32) -> Rig {
        let (tx, rx) = message_channel(&cfg(queue, room));
        Rig {
            stats: Stats::new(),
            credits: Credits::new(room),
            seeks: Credits::new(2),
            tx,
            rx,
            d: DeliveryStats::default(),
        }
    }

    impl Rig {
        fn send(&mut self, msg: Msg<u8>) -> Result<(), SendError> {
            let credits = matches!(msg, Msg::Send(_)).then_some(&self.credits);
            self.tx.send(msg, credits, &self.stats)
        }

        fn route(
            &mut self,
            cur: Option<&Fake>,
            next: Option<&Fake>,
            split: Option<u32>,
            start: u64,
        ) {
            self.rx.collect();
            let c = Chunk {
                cur: cur.map(|p| p as &dyn Lookup),
                next: next.map(|p| p as &dyn Lookup),
                split,
                start,
            };
            self.rx.route(&c, &mut self.d);
        }

        fn route_asleep(&mut self, cur: &Fake, start: u64) {
            self.rx.collect();
            let c = Chunk {
                cur: Some(cur as &dyn Lookup),
                next: None,
                split: None,
                start,
            };
            self.rx.route_with(&c, &|_| true, &mut self.d);
        }

        fn params(&mut self, w: &Window, cap: usize) -> Vec<ParamEvent> {
            let mut out = Vec::with_capacity(cap);
            self.rx.take_params(w, cap, &mut out, &mut self.d);
            out
        }

        fn events(&mut self, w: &Window) -> Vec<EventIn<u8>> {
            let mut out = Vec::new();
            self.rx
                .take_events(w, 0, 0, 16, &mut self.d, |e| out.push(e));
            out
        }

        fn resume(&mut self, slot: u32, r: u64) -> ([f64; 2], [u32; 2], [u64; 2], (u32, u32)) {
            let mut params = [0.0; 2];
            let mut ramps = [0_u32; 2];
            let mut since = [0_u64; 2];
            let rec = ParamRecords {
                params: &mut params,
                ramps: &mut ramps,
                since: &mut since,
            };
            let got = self.rx.resume(&win(slot, 0, r, r), rec, &mut self.d);
            (params, ramps, since, got)
        }

        fn end(&mut self, end: u64) {
            self.rx.end_chunk(end, &self.credits, &self.seeks);
        }
    }

    fn frames(events: &[ParamEvent]) -> Vec<(u32, f64, bool, bool)> {
        events
            .iter()
            .map(|e| (e.frame, e.change.target(), e.late, e.deferred))
            .collect()
    }

    #[test]
    fn heard_sends_follow_the_lead_and_keep_arrival_order() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 64)],
            fed: true,
        };
        for m in [
            param(1, Time::Heard(1_000), 1.0),
            param(1, Time::Processing(936), 2.0),
            param(1, Time::Heard(1_000), 3.0),
        ] {
            assert_eq!(r.send(m), Ok(()));
        }
        r.route(Some(&p), None, None, 896);
        assert_eq!(r.rx.stored(), 3);
        let got = r.params(&win(1, 64, 896, 960), 8);
        let f = |v| (40, v, false, false);
        assert_eq!(frames(&got), vec![f(1.0), f(2.0), f(3.0)]);
        r.end(960);
        assert_eq!(
            r.credits.available(),
            8,
            "delivered sends give their credits back"
        );
    }

    #[test]
    fn deferral_and_lateness_are_flagged_apart() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        for v in [1.0, 2.0, 3.0] {
            assert_eq!(r.send(param(1, Time::Processing(10), v)), Ok(()));
        }
        r.route(Some(&p), None, None, 0);
        let got = r.params(&win(1, 0, 0, 64), 2);
        assert_eq!(
            frames(&got),
            vec![(10, 1.0, false, false), (10, 2.0, false, false)]
        );
        r.end(64);
        assert_eq!(r.send(param(1, Time::Processing(5), 4.0)), Ok(()));
        r.route(Some(&p), None, None, 64);
        let got = r.params(&win(1, 0, 64, 128), 8);
        assert_eq!(
            frames(&got),
            vec![(0, 4.0, true, false), (0, 3.0, false, true)],
            "a late send and a deferred one sit at frame 0, in frame order"
        );
        assert_eq!((r.d.params_late, r.d.params_deferred), (1, 1));
    }

    #[test]
    fn a_retraction_takes_back_a_suffix_by_scope_and_instance() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0), (2, 1, 0)],
            fed: true,
        };
        for f in [10, 20, 30] {
            assert_eq!(r.send(param(1, Time::Processing(f), f as f64)), Ok(()));
        }
        assert_eq!(r.send(event(1, Time::Processing(25), 7)), Ok(()));
        assert_eq!(r.send(param(2, Time::Processing(40), 9.0)), Ok(()));
        let only = Msg::Retract(Retraction {
            target: Some(Instance { slot: 1, inc: 1 }),
            from: Time::Processing(20),
            events: false,
            params: true,
        });
        assert_eq!(r.send(only), Ok(()));
        assert_eq!(
            r.send(param(1, Time::Processing(50), 5.0)),
            Ok(()),
            "sent after"
        );
        r.route(Some(&p), None, None, 0);
        let got = r.params(&win(1, 0, 0, 64), 8);
        assert_eq!(
            frames(&got),
            vec![(10, 10.0, false, false), (50, 5.0, false, false)]
        );
        assert_eq!(
            r.events(&win(1, 0, 0, 64)).len(),
            1,
            "events were out of scope"
        );
        assert_eq!(r.params(&win(2, 0, 0, 64), 8).len(), 1, "another node");
        assert_eq!(r.d.params_retracted, 2);
        assert_eq!(r.d.params_dropped_gone, 0, "taken back, not lost");
        assert_eq!(r.send(retract(Time::Heard(0))), Ok(()));
        r.route(Some(&p), None, None, 64);
        r.end(128);
        assert_eq!(r.credits.available(), 8);
    }

    #[test]
    fn now_waits_for_its_plan_and_gone_instances_are_dropped_at_adoption() {
        let mut r = rig(8, 8);
        let cur = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        let next = Fake {
            id: 2,
            live: &[(2, 1, 0)],
            fed: true,
        };
        assert_eq!(r.send(param(2, Time::NowPlus(3), 1.0)), Ok(()));
        assert_eq!(r.send(param(1, Time::Heard(500), 2.0)), Ok(()));
        r.route(Some(&cur), Some(&next), None, 0);
        assert_eq!(r.rx.stored(), 2);
        r.end(64);
        r.rx.adopt(&next, 100, 96, &mut r.d);
        assert_eq!(r.d.params_dropped_gone, 1, "node 1 is gone from plan 2");
        let got = r.params(&win(2, 0, 96, 160), 8);
        assert_eq!(
            frames(&got),
            vec![(4, 1.0, false, false)],
            "from the adoption point"
        );
        let stale = Msg::Send(Timed {
            slot: 1,
            inc: 2,
            plan: 2,
            at: Time::Now,
            body: Body::Param {
                index: 0,
                change: Change::Step(0.0),
            },
        });
        assert_eq!(r.send(stale), Ok(()));
        r.route(Some(&next), None, None, 160);
        assert_eq!(r.d.params_dropped_gone, 2, "an instance no plan runs");
        r.end(224);
        assert_eq!(r.credits.available(), 8);
    }

    #[test]
    fn seek_markers_reach_each_slot_once_and_retire_when_every_op_is_past() {
        let mut r = rig(8, 8);
        assert!(r.seeks.try_reserve());
        assert_eq!(
            r.tx.send(
                Msg::Reset {
                    at: Time::Heard(100)
                },
                None,
                &r.stats
            ),
            Ok(())
        );
        r.route(None, None, None, 0);
        let mut seen = Vec::new();
        r.rx.take_seeks(1, 40, 0, 64, |f, late| seen.push((1, f, late)));
        r.rx.take_seeks(1, 40, 0, 64, |f, late| seen.push((1, f, late)));
        r.end(64);
        assert_eq!(r.seeks.available(), 1, "not every op is past it");
        r.rx.take_seeks(2, 0, 64, 128, |f, late| seen.push((2, f, late)));
        r.end(128);
        assert_eq!(seen, vec![(1, 60, false), (2, 36, false)]);
        assert_eq!(r.seeks.available(), 2, "retired");
    }

    #[test]
    fn a_resuming_slot_skips_the_markers_before_its_resume() {
        let mut r = rig(8, 8);
        assert!(r.seeks.try_reserve());
        assert_eq!(
            r.tx.send(
                Msg::Reset {
                    at: Time::Heard(100)
                },
                None,
                &r.stats
            ),
            Ok(())
        );
        r.route(None, None, None, 0);
        r.rx.skip_seeks(1, 40, 70);
        let mut seen = Vec::new();
        r.rx.take_seeks(1, 40, 64, 128, |f, late| seen.push((1, f, late)));
        assert!(seen.is_empty(), "the marker at 60 was subsumed");
        r.rx.skip_seeks(2, 0, 70);
        r.rx.take_seeks(2, 0, 64, 128, |f, late| seen.push((2, f, late)));
        assert_eq!(
            seen,
            vec![(2, 36, false)],
            "a marker at or after resume stays"
        );
    }

    #[test]
    fn a_full_ring_refuses_and_returns_the_credit() {
        let mut r = rig(2, 8);
        assert_eq!(r.send(param(1, Time::Now, 0.0)), Ok(()));
        assert_eq!(r.send(param(1, Time::Now, 0.0)), Ok(()));
        assert_eq!(r.send(param(1, Time::Now, 0.0)), Err(SendError::QueueFull));
        assert_eq!(r.credits.available(), 6);
        assert_eq!(r.send(retract(Time::Now)), Err(SendError::QueueFull));
        let s = r.stats.snapshot();
        assert_eq!((s.queue_full, s.room_full), (2, 0));
    }

    #[test]
    fn retirement_drops_and_counts_everything() {
        let mut r = rig(8, 4);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        assert_eq!(r.send(param(1, Time::Heard(100), 0.5)), Ok(()));
        assert_eq!(r.send(event(1, Time::Processing(20), 7)), Ok(()));
        r.route(Some(&p), None, None, 0);
        assert_eq!(r.send(event(1, Time::Now, 8)), Ok(()));
        assert_eq!(r.send(param(1, Time::Processing(4), 1.0)), Ok(()));
        assert!(r.seeks.try_reserve());
        assert_eq!(
            r.tx.send(Msg::Reset { at: Time::Now }, None, &r.stats),
            Ok(())
        );
        assert_eq!(r.rx.drop_all(&r.credits, &r.seeks), (2, 2));
        assert_eq!(r.credits.available(), 4);
        assert_eq!(r.seeks.available(), 2);
        assert_eq!(r.rx.stored(), 0);
    }

    #[test]
    fn every_kind_keeps_its_order_on_the_ring() {
        let mut r = rig(4, 4);
        let at = Time::Heard(9);
        assert_eq!(r.send(event(1, Time::Heard(5), 1)), Ok(()));
        let reset = Msg::Reset { at };
        assert_eq!(r.tx.seek(retract(at), reset, &r.seeks, &r.stats), Ok(()));
        assert_eq!(r.seeks.available(), 1, "the marker took a seek credit");
        assert_eq!(r.rx.rx.pop(), Some(event(1, Time::Heard(5), 1)));
        assert_eq!(r.rx.rx.pop(), Some(retract(at)));
        assert_eq!(r.rx.rx.pop(), Some(Msg::Reset { at }));
        assert_eq!(r.rx.rx.pop(), None);
    }

    #[test]
    fn applied_events_record_target_ramp_and_start() {
        let ev = |frame, change| ParamEvent {
            frame,
            index: 0,
            change,
            late: false,
            deferred: false,
        };
        let mut params = [0.0, 0.0];
        let mut ramps = [0_u32; 2];
        let mut since = [0_u64; 2];
        let events = [ev(0, Change::Step(1.0)), ev(3, Change::Step(2.0))];
        apply_events(&mut params, &mut ramps, &mut since, 100, &events);
        assert_eq!((params, ramps, since), ([2.0, 0.0], [0, 0], [103, 0]));
        let ramp = [ev(5, Change::Ramp { to: 3.0, frames: 8 })];
        apply_events(&mut params, &mut ramps, &mut since, 200, &ramp);
        assert_eq!((params, ramps, since), ([3.0, 0.0], [8, 0], [205, 0]));
    }

    #[test]
    fn run_start_application_takes_frame_zero_changes_that_are_on_time() {
        let ev = |frame, index, value, late, deferred| ParamEvent {
            frame,
            index,
            change: Change::Ramp {
                to: value,
                frames: 4,
            },
            late,
            deferred,
        };
        let mut params = [0.0, 0.0, 0.0];
        let mut ramps = [0_u32; 3];
        let mut since = [0_u64; 3];
        let events = [
            ev(0, 0, 9.0, true, false),
            ev(0, 1, 8.0, false, true),
            ev(0, 2, 1.0, false, false),
            ev(3, 2, 2.0, false, false),
        ];
        apply_run_start(&mut params, &mut ramps, &mut since, 64, &events);
        assert_eq!(params, [0.0, 0.0, 1.0], "late and deferred are not early");
        assert_eq!((ramps[2], since[2]), (4, 64));
        apply_events(&mut params, &mut ramps, &mut since, 64, &events[2..3]);
        assert_eq!((params[2], ramps[2], since[2]), (1.0, 4, 64), "idempotent");
    }

    #[test]
    fn resume_applies_changes_in_order_and_drops_earlier_events() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        assert_eq!(r.send(param(1, Time::Processing(20), 2.0)), Ok(()));
        let ramp = Msg::Send(Timed {
            slot: 1,
            inc: 1,
            plan: 1,
            at: Time::Processing(10),
            body: Body::Param {
                index: 1,
                change: Change::Ramp {
                    to: 0.5,
                    frames: 100,
                },
            },
        });
        assert_eq!(r.send(ramp), Ok(()));
        assert_eq!(r.send(param(1, Time::Processing(10), 1.0)), Ok(()));
        assert_eq!(r.send(event(1, Time::Processing(15), 7)), Ok(()));
        assert_eq!(r.send(event(1, Time::Processing(30), 8)), Ok(()));
        assert_eq!(r.send(param(1, Time::Processing(40), 4.0)), Ok(()));
        r.route(Some(&p), None, None, 0);
        let (params, ramps, since, got) = r.resume(1, 30);
        assert_eq!(got, (3, 1));
        assert_eq!(params, [2.0, 0.5], "the latest change wins");
        assert_eq!(ramps, [0, 100]);
        assert_eq!(since, [20, 10], "each change keeps its own frame");
        assert_eq!(
            (r.d.params_applied_suspended, r.d.events_dropped_suspended),
            (3, 1)
        );
        assert_eq!(r.rx.stored(), 2, "entries at or after the resume stay");
        let ev = r.events(&win(1, 0, 30, 64));
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].frame, ev[0].late), (0, false), "the waking event");
        let got = r.params(&win(1, 0, 30, 64), 8);
        assert_eq!(frames(&got), vec![(10, 4.0, false, false)]);
        r.end(64);
        assert_eq!(r.credits.available(), 8);
    }

    #[test]
    fn changes_for_an_asleep_instance_collapse_per_index_at_route_time() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        assert_eq!(r.send(param(1, Time::Processing(10), 1.0)), Ok(()));
        assert_eq!(r.send(param(1, Time::Processing(20), 2.0)), Ok(()));
        assert_eq!(r.send(param(1, Time::Processing(20), 2.5)), Ok(()));
        assert_eq!(r.send(param(1, Time::Processing(150), 3.0)), Ok(()));
        r.route_asleep(&p, 100);
        assert_eq!(r.rx.stored(), 2, "one past-due change, and the future one");
        assert_eq!(r.d.params_applied_suspended, 2);
        r.end(164);
        assert_eq!(r.credits.available(), 6);
        let (params, _, since, got) = r.resume(1, 200);
        assert_eq!(got, (2, 0));
        assert_eq!((params[0], since[0]), (3.0, 150));
        assert_eq!(r.d.params_applied_suspended, 4);
    }

    #[test]
    fn a_past_due_event_for_an_asleep_instance_is_dropped_at_route_time() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        assert_eq!(r.send(event(1, Time::Processing(50), 1)), Ok(()));
        assert_eq!(r.send(event(1, Time::Processing(150), 2)), Ok(()));
        assert_eq!(r.send(event(1, Time::Now, 3)), Ok(()));
        r.route_asleep(&p, 100);
        assert_eq!(r.d.events_dropped_suspended, 1);
        assert_eq!(r.rx.stored(), 2, "due at or after the chunk start stays");
        r.end(164);
        // 8 credits, 3 taken by the sends, 1 back for the dropped event:
        // the 2 stored entries still hold theirs.
        assert_eq!(r.credits.available(), 6);
    }

    #[test]
    fn the_peek_finds_exactly_the_on_time_frame_zero_changes() {
        let mut r = rig(8, 8);
        let p = Fake {
            id: 1,
            live: &[(1, 1, 0)],
            fed: true,
        };
        for (f, v) in [(64, 1.0), (64, 2.0), (70, 3.0), (10, 0.5)] {
            assert_eq!(r.send(param(1, Time::Processing(f), v)), Ok(()));
        }
        r.route(Some(&p), None, None, 64);
        let w = win(1, 0, 64, 128);
        let mut seen = Vec::new();
        r.rx.peek_params(&w, 8, |i, c, f| seen.push((i, c.target(), f)));
        assert_eq!(seen, vec![(0, 1.0, 64), (0, 2.0, 64)]);
        assert_eq!(r.rx.stored(), 4, "the peek removes nothing");
        seen.clear();
        r.rx.peek_params(&w, 2, |i, c, f| seen.push((i, c.target(), f)));
        assert_eq!(seen, vec![(0, 1.0, 64)], "the late change takes room first");
        let got = r.params(&w, 2);
        assert_eq!(
            frames(&got),
            vec![(0, 0.5, true, false), (0, 1.0, false, false)],
            "and take_params delivers the same selection"
        );
        assert_eq!(r.d.params_deferred, 0, "the peek flagged nothing");
    }

    // ===== the adoption walk (version 0.3.1) =====

    /// A tiny deterministic generator for the randomised tests.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }
    }

    /// The plan running before the adoption.
    static RUNNING: Fake = Fake {
        id: 1,
        live: &[(1, 1, 0), (2, 1, 0), (3, 1, 8)],
        fed: true,
    };

    /// The plans an adoption may bring: the same instances; one of them with
    /// a new lead; a replaced slot 3 and a new instance; none.
    static ADOPTED: [Fake; 4] = [
        Fake {
            id: 2,
            live: &[(1, 1, 0), (2, 1, 0), (3, 1, 8)],
            fed: true,
        },
        Fake {
            id: 2,
            live: &[(1, 1, 4)],
            fed: true,
        },
        Fake {
            id: 2,
            live: &[(2, 1, 0), (3, 2, 0)],
            fed: true,
        },
        Fake {
            id: 2,
            live: &[],
            fed: true,
        },
    ];

    fn win_of(slot: u32, inc: u32, lead: u64, start: u64, end: u64) -> Window {
        Window {
            slot,
            inc,
            lead,
            start,
            end,
        }
    }

    /// A random send: one of three slots, two incarnations and three plans,
    /// at any kind of time, an event or a parameter change.
    fn random_send(g: &mut Lcg) -> Msg<u8> {
        let slot = 1 + g.below(3) as u32;
        let inc = 1 + g.below(2) as u32;
        let plan = 1 + g.below(3);
        let at = match g.below(4) {
            0 => Time::Heard(80 + g.below(80)),
            1 => Time::Processing(60 + g.below(80)),
            2 => Time::Now,
            _ => Time::NowPlus(g.below(6) as u32),
        };
        let body = if g.below(2) == 0 {
            Body::Param {
                index: 0,
                change: Change::Step(g.below(100) as f64),
            }
        } else {
            Body::Event {
                port: 0,
                event: g.below(200) as u8,
            }
        };
        Msg::Send(Timed {
            slot,
            inc,
            plan,
            at,
            body,
        })
    }

    /// What one randomised session showed: every item delivered after the
    /// adoption, the delivery counts, what was left, and the credits.
    #[derive(Debug, PartialEq)]
    struct Outcome {
        delivered: Vec<(u32, u32, u32, u64, bool, bool)>,
        counts: [u64; 6],
        left: (u32, u32),
        credits: u32,
    }

    /// One randomised session from `seed`:
    /// - two rounds of sends, the first partly delivered, which shuffles the
    ///   free list;
    /// - an adoption by the live walk, or, with `by_capacity`, by the walk
    ///   over the capacity;
    /// - everything the adopted plan runs, delivered.
    ///
    /// It also returns how many entries the adoption dropped.
    fn session(seed: u64, by_capacity: bool) -> (Outcome, u64) {
        let mut g = Lcg(seed);
        let mut r = rig(32, 24);
        let adopted = &ADOPTED[g.below(4) as usize];
        for start in [0, 64] {
            for _ in 0..4 + g.below(10) {
                let _ = r.send(random_send(&mut g));
            }
            r.route(Some(&RUNNING), Some(adopted), None, start);
            if start == 0 {
                for &(slot, inc, lead) in RUNNING.live {
                    let w = win_of(slot, inc, lead, 0, 64);
                    let _ = r.params(&w, 64);
                    r.rx.take_events(&w, 0, 0, 64, &mut r.d, |_| {});
                }
                r.end(64);
            }
        }
        let stored = r.rx.stored();
        assert_eq!((r.rx.used_len(), r.rx.live as usize), (stored, stored));
        let before = r.d.params_dropped_gone + r.d.events_dropped_gone;
        if by_capacity {
            r.rx.adopt_by_capacity(adopted, 100, 96, &mut r.d);
        } else {
            r.rx.adopt(adopted, 100, 96, &mut r.d);
        }
        let dropped = r.d.params_dropped_gone + r.d.events_dropped_gone - before;
        let stored = r.rx.stored();
        assert_eq!((r.rx.used_len(), r.rx.live as usize), (stored, stored));
        let mut delivered = Vec::new();
        for &(slot, inc, lead) in adopted.live {
            let w = win_of(slot, inc, lead, 96, 1 << 20);
            for p in r.params(&w, 64) {
                delivered.push((
                    slot,
                    inc,
                    p.frame,
                    p.change.target().to_bits(),
                    p.late,
                    p.deferred,
                ));
            }
            let mut events = Vec::new();
            r.rx.take_events(&w, 0, 0, 64, &mut r.d, |e| events.push(e));
            for e in events {
                let Incoming::Event(v) = e.kind else {
                    continue;
                };
                delivered.push((
                    slot,
                    inc,
                    e.frame,
                    (1_u64 << 63) | u64::from(v),
                    e.late,
                    e.deferred,
                ));
            }
        }
        r.end(1 << 20);
        let left = r.rx.drop_all(&r.credits, &r.seeks);
        let d = &r.d;
        let counts = [
            d.params_dropped_gone,
            d.events_dropped_gone,
            d.params_late,
            d.events_late,
            d.params_deferred,
            d.events_deferred,
        ];
        let outcome = Outcome {
            delivered,
            counts,
            left,
            credits: r.credits.available(),
        };
        (outcome, dropped)
    }

    #[test]
    fn the_live_walk_matches_the_walk_over_the_capacity() {
        let mut dropped = 0;
        for seed in 0..400 {
            let (live, n) = session(seed, false);
            let (capacity, _) = session(seed, true);
            assert_eq!(live, capacity, "seed {seed}");
            dropped += n;
        }
        assert!(dropped > 0, "some adoptions dropped gone entries");
    }

    #[test]
    fn an_adoption_with_nothing_in_use_does_no_work() {
        let mut r = rig(8, 8);
        r.rx.adopt(&ADOPTED[3], 100, 96, &mut r.d);
        assert_eq!(r.rx.visits, 0);
        assert_eq!((r.d.params_dropped_gone, r.d.events_dropped_gone), (0, 0));
    }

    #[test]
    fn an_adoption_drops_every_gone_entry_of_a_full_table() {
        let mut r = rig(8, 4);
        for f in [10, 20, 30, 40] {
            assert_eq!(r.send(param(2, Time::Processing(f), f as f64)), Ok(()));
        }
        let more = r.send(param(2, Time::Processing(50), 5.0));
        assert_eq!(more, Err(SendError::RoomFull), "the table is full");
        r.route(Some(&RUNNING), None, None, 0);
        assert_eq!(r.rx.stored(), 4);
        r.rx.adopt(&ADOPTED[1], 100, 96, &mut r.d);
        assert_eq!(r.rx.visits, 4, "each live entry, once");
        assert_eq!(r.d.params_dropped_gone, 4, "slot 2 is gone");
        assert_eq!((r.rx.stored(), r.rx.used_len(), r.rx.live), (0, 0, 0));
        r.end(128);
        assert_eq!(r.credits.available(), 4);
    }

    #[test]
    fn a_release_during_the_walk_keeps_it_going() {
        let mut r = rig(8, 8);
        for (slot, f) in [(1, 30), (2, 31), (1, 10), (2, 11), (1, 20), (2, 21)] {
            assert_eq!(r.send(param(slot, Time::Processing(f), f as f64)), Ok(()));
        }
        r.route(Some(&RUNNING), None, None, 0);
        r.rx.adopt(&ADOPTED[1], 100, 96, &mut r.d);
        assert_eq!(r.rx.visits, 6);
        assert_eq!(r.d.params_dropped_gone, 3, "slot 2, between live ones");
        assert_eq!((r.rx.stored(), r.rx.used_len(), r.rx.live), (3, 3, 3));
        let got = r.params(&win(1, 4, 96, 160), 8);
        let f = |v| (0, v, true, false);
        assert_eq!(frames(&got), vec![f(10.0), f(20.0), f(30.0)]);
        r.end(160);
        assert_eq!(r.credits.available(), 8);
    }

    #[test]
    fn entries_fixed_at_adoption_keep_arrival_order_at_equal_frames() {
        // Three changes for an instance only the adopted plan runs: Now,
        // processing frame 100, then NowPlus(2). Adopted at 100 in the chunk
        // from 96, all three fall at 100, in arrival order, whatever the walk.
        for by_capacity in [false, true] {
            let mut r = rig(8, 8);
            let to = |at, value| {
                Msg::Send(Timed {
                    slot: 3,
                    inc: 2,
                    plan: 2,
                    at,
                    body: Body::Param {
                        index: 0,
                        change: Change::Step(value),
                    },
                })
            };
            assert_eq!(r.send(to(Time::Now, 1.0)), Ok(()));
            assert_eq!(r.send(to(Time::Processing(100), 2.0)), Ok(()));
            assert_eq!(r.send(to(Time::NowPlus(2), 3.0)), Ok(()));
            r.route(Some(&RUNNING), Some(&ADOPTED[2]), None, 64);
            if by_capacity {
                r.rx.adopt_by_capacity(&ADOPTED[2], 100, 96, &mut r.d);
            } else {
                r.rx.adopt(&ADOPTED[2], 100, 96, &mut r.d);
            }
            let got = r.params(&win_of(3, 2, 0, 96, 160), 8);
            let f = |v| (4, v, false, false);
            assert_eq!(
                frames(&got),
                vec![f(1.0), f(2.0), f(3.0)],
                "by capacity: {by_capacity}"
            );
        }
    }
}
