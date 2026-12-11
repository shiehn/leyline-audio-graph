//! The control half: compiling and publishing plans, timed sends, parameter
//! changes, retractions and seeks, collecting what the audio thread returns,
//! and taking ownership after the device stops.
//!
//! # Threads
//!
//! [`Control`] is `Send` but not `Sync`. It may move between threads, but
//! only one thread uses it at a time. Node states and event delay rings are
//! created and dropped only here.
//!
//! # Sends
//!
//! Every send, parameter change, retraction and seek goes onto one message
//! ring to the audio thread (`params.rs`), so they keep their order by
//! construction:
//! - an event send or a parameter change takes a credit first, one per entry
//!   of the audio-side store; with none left it is refused with
//!   [`SendError::RoomFull`];
//! - a reset marker takes a seek credit; with none left it is refused with
//!   [`SendError::RoomFull`];
//! - a retraction takes no credit;
//! - a full ring refuses with [`SendError::QueueFull`], and the credit is
//!   given back.
//!
//! Each refusal at the ring or the room is counted in [`Status`]. A send
//! names an identity, resolved at the call to an instance of the latest
//! published plan, and carries that plan's id.
//!
//! # Freeing, and the access rules
//!
//! Everything the audio thread no longer uses comes back through the return
//! ring and is freed here. Each access to a shared cell cites a rule of
//! `shared.rs`:
//! - **R2**: control may touch slots that no plan in flight refers to. This
//!   covers fresh slots before publishing (states, edges, lines, event-edge
//!   slots and group slots), and released slots, including event-edge slots
//!   and their rings.
//! - **R3**: control may touch the state cell of a ghost whose `GhostDone`
//!   it has popped. An asleep ghost, or one absorbed into a group that
//!   suspended, reaches control the same way.
//!   So does the older instance of an inheriting replacement, which the
//!   runner releases at the adoption frame, after `Node::adopt_from`.
//!
//! **Group slots** carry nothing to free. Control initialises a fresh one
//! under R2 (running, not forced) and zeroes its counters; the book frees it
//! when the last plan that refers to it comes back.
//!
//! **Event rings** are freed here in three cases: a released event-edge slot
//! still holds one, a ring comes back through the return ring, or a plan
//! carrying an attach request that never applied is freed. Each frees its
//! bytes from `Status::event_delay_bytes` and counts in
//! `Collected::event_rings_freed`.
//!
//! The runner itself is touched only through `Engine::with_runner`, while
//! control holds the ownership word.

use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;

use crate::audio::{Audio, Io, Processed};
use crate::compile::{Book, Init, Record, Released, Target};
use crate::config::Config;
use crate::desc::{Description, GroupId, InitParam};
use crate::error::{CompileError, ConfigError, PublishError, SendError, TakeError};
use crate::ids::{NodeId, ParamIndex, PlanId};
use crate::node::Node;
use crate::params::{Body, Instance, Msg, Retraction, Sender, Timed, message_channel};
use crate::plan::{CarriedParam, Handed, NodeTable, NodeTarget, Plan, PlanInfo, When};
use crate::ring::Consumer;
use crate::runner::{Engine, Runner};
use crate::shared::{Core, EventRing, Report, return_channel};
use crate::sync::Arc;
use crate::time::{Change, Time};

/// Mutant: drop the states of removed nodes at publish, before the plan that
/// still runs them has come back.
const MUTANT_FREE_BEFORE_POP: bool = cfg!(leyline_mutant = "free_before_pop");
/// Mutant: drop every state a returned plan refers to, ignoring the counts.
const MUTANT_DROP_STATE_ON_RETIRE: bool = cfg!(leyline_mutant = "drop_state_on_retire");
/// Mutant: a carried value is not checked against the description, and one
/// that names nothing is ignored.
const MUTANT_CARRIED_PARAM_UNCHECKED: bool = cfg!(leyline_mutant = "carried_param_unchecked");

/// What to take back with [`Control::retract`].
///
/// ```
/// # use leyline::{NodeId, Retract, Time};
/// let seek = Retract::all(Time::Heard(96_000));
/// let automation = Retract::node(NodeId(7), Time::Heard(48_000)).params_only();
/// ```
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Retract {
    /// The node whose instance is targeted, or `None` for every node.
    node: Option<NodeId>,
    /// The first time taken back.
    from: Time,
    /// Whether events are taken back.
    events: bool,
    /// Whether parameter changes are taken back.
    params: bool,
}

impl Retract {
    /// Everything sent to every node, from `from` on.
    #[must_use]
    pub const fn all(from: Time) -> Self {
        Retract {
            node: None,
            from,
            events: true,
            params: true,
        }
    }

    /// Everything sent to the instance `node` names now, from `from` on.
    #[must_use]
    pub const fn node(node: NodeId, from: Time) -> Self {
        Retract {
            node: Some(node),
            from,
            events: true,
            params: true,
        }
    }

    /// Only events.
    #[must_use]
    pub const fn events_only(self) -> Self {
        Retract {
            events: true,
            params: false,
            ..self
        }
    }

    /// Only parameter changes.
    #[must_use]
    pub const fn params_only(self) -> Self {
        Retract {
            events: false,
            params: true,
            ..self
        }
    }
}

/// Delivery counters, all since creation.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeliveryStats {
    /// Events delivered after their frame, flagged `late`.
    pub events_late: u64,
    /// Parameter changes delivered after their frame, flagged `late`.
    pub params_late: u64,
    /// Events moved to a later run because an input's room was full, flagged
    /// `deferred`. These are not counted as late.
    pub events_deferred: u64,
    /// Parameter changes moved to a later run for the same reason.
    pub params_deferred: u64,
    /// Events taken back by [`Control::retract`]. These are not losses.
    pub events_retracted: u64,
    /// Parameter changes taken back. These are not losses.
    pub params_retracted: u64,
    /// Sent events whose instance left or became a ghost, or whose port lost
    /// its control feed, before delivery.
    pub events_dropped_gone: u64,
    /// Parameter changes whose instance left, or whose index vanished, before
    /// delivery.
    pub params_dropped_gone: u64,
    /// Events still on their way through an event connection when an edit
    /// removed it.
    pub events_cut_by_edit: u64,
    /// Events held behind earlier events of their connection after its delay
    /// shrank.
    pub events_held_for_order: u64,
    /// Resets delivered, for edits, seeks and resumes.
    pub resets: u64,
    /// Events that reached a member of a suspended group, from control or
    /// through an event connection, and were dropped. The member reads one
    /// [`ResetCause::Suspended`](crate::ResetCause::Suspended) per fed input
    /// instead when it resumes.
    pub events_dropped_suspended: u64,
    /// Parameter changes due while their instance was suspended. They were
    /// applied to its records (collapsed to the latest per parameter), and
    /// not delivered as `param_events`. They are not counted as late.
    pub params_applied_suspended: u64,
}

/// Counters of refused pushes, all since creation.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PushStats {
    /// [`PushError::Full`](crate::PushError::Full).
    pub full: u64,
    /// [`PushError::DelayFull`](crate::PushError::DelayFull).
    pub delay_full: u64,
    /// [`PushError::OutOfOrder`](crate::PushError::OutOfOrder).
    pub out_of_order: u64,
    /// [`PushError::OutOfRun`](crate::PushError::OutOfRun).
    pub out_of_run: u64,
}

/// Counters of one group, since its slot was created. See
/// [`Control::group_stats`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GroupStats {
    /// Runs the group spent suspended.
    pub suspended_runs: u64,
    /// Frames skipped while suspended.
    pub frames_skipped: u64,
    /// Times a plan changed the member set while the group was suspended.
    pub wakes: u64,
}

/// A snapshot of the engine's state and counters, from
/// [`Control::status`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// The plan the audio thread adopted last.
    pub current: Option<PlanId>,
    /// The latest published plan, if the audio thread has not adopted it yet.
    pub pending: Option<PlanId>,
    /// The engine frame at the end of the last rendered call.
    pub frame: u64,
    /// Plans adopted after their requested frame had passed, including those
    /// that waited for their delay lines to grow under
    /// [`TapCrossing::AtAdoption`](crate::TapCrossing::AtAdoption).
    pub late_adoptions: u64,
    /// The total lateness of those adoptions, in frames.
    pub late_frames: u64,
    /// Callbacks that found control in charge and wrote silence.
    pub silent_callbacks: u64,
    /// Messages of every kind refused because the queue was full.
    pub queue_full: u64,
    /// Sends and parameter changes refused because the room for timed sends
    /// was full, and seeks refused because the seek queue was full.
    pub room_full: u64,
    /// Plans published and not yet freed.
    pub plans_in_flight: u32,
    /// Bytes of audio delay-line memory that currently exist.
    pub delay_bytes: u64,
    /// Bytes of event delay rings that exist.
    pub event_delay_bytes: u64,
    /// Reports the audio thread could not return because the return ring was
    /// full. Their memory was leaked rather than freed on the audio thread.
    /// This is always 0 unless there is a bug.
    pub return_overflow: u64,
    /// Delivery counters.
    pub delivery: DeliveryStats,
    /// Refused pushes.
    pub pushes: PushStats,
    /// Runs groups spent suspended, over every group.
    pub suspended_runs: u64,
    /// Frames groups skipped while suspended, over every group.
    pub frames_skipped: u64,
    /// Suspended groups woken by a plan: their member set changed, or they
    /// vanished while members played on.
    pub group_wakes: u64,
    /// Adoptions that waited for their delay lines to finish growing, under
    /// [`TapCrossing::AtAdoption`](crate::TapCrossing::AtAdoption). Those
    /// scheduled with [`When::AtFrame`] are also counted late.
    pub adoptions_waited_for_growth: u64,
    /// Tap changes that reached a connection still fading, under
    /// `TapCrossing::AtAdoption` and
    /// [`BusyRetap::Defer`](crate::BusyRetap::Defer), and so crossed after
    /// the adoption frame.
    pub retaps_deferred: u64,
    /// Fill crossfades that started after their plan's adoption frame, under
    /// [`FreshLine::DirectUntilFilled`](crate::FreshLine::DirectUntilFilled)
    /// or [`FreshLine::DirectUnlessFadingIn`](crate::FreshLine::DirectUnlessFadingIn).
    pub fill_crossfades: u64,
    /// Prefilled lines whose largest reading tap exceeded the time between
    /// the take and the adoption, under
    /// [`FreshLine::Prefill`](crate::FreshLine::Prefill).
    pub prefill_short: u64,
    /// Values queued with [`Audio::queue_param`] or
    /// [`Audio::queue_param_in_run`] that their call discarded: for a plan it
    /// neither ran nor adopted, or no longer ran at their frame, for an
    /// unknown node or index, or at an offset past its end. Every value
    /// queued for a call that found control in charge is counted too. A value
    /// superseded by a later one is not.
    pub params_discarded: u64,
    /// Values refused with [`QueueFull`](crate::QueueFull), because
    /// [`Config::audio_param_capacity`] values were already queued for the
    /// call.
    pub params_queue_full: u64,
}

/// What [`Control::collect`] freed since the previous call.
///
/// It also counts what [`Control::publish`] collected on the way.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Collected {
    /// Plans freed: returned by the audio thread, or replaced before it took
    /// them.
    pub plans_freed: u32,
    /// Node states dropped.
    pub states_dropped: u32,
    /// Audio delay rings freed.
    pub rings_freed: u32,
    /// Event delay rings freed.
    pub event_rings_freed: u32,
    /// The last adoption reported: the plan, and the engine frame at which it
    /// took over.
    pub last_adopted: Option<(PlanId, u64)>,
}

/// The control half of an engine.
///
/// - Build a [`Description`] and [`publish`](Control::publish) it.
/// - Change parameters with [`set_param`](Control::set_param), and send
///   events with [`send`](Control::send).
/// - Call [`collect`](Control::collect) regularly, for example once per UI
///   frame, to free what the audio thread has returned.
///
/// **Threads.** It is `Send` but not `Sync`: use it from one thread at a
/// time.
///
/// **Dropping it, or calling [`shutdown`](Control::shutdown),** takes
/// ownership from the audio side and frees every plan and state on this
/// thread. If a callback is running at that instant, `drop` leaves the
/// remains to be freed when [`Audio`] is dropped. That is not
/// realtime-safe, so stop the device first.
pub struct Control<N: Node> {
    engine: Arc<Engine<N>>,
    book: Book<N>,
    reports: Consumer<Report<N>>,
    sender: Sender<N::Event>,
    /// Plans published and not yet adopted, displaced or returned.
    records: Vec<Record>,
    /// Plans published and not yet freed.
    in_flight: usize,
    latest: Option<PlanInfo>,
    /// What was freed since the last `collect`.
    unreported: Collected,
    /// Not `Sync`: one thread at a time.
    _not_sync: PhantomData<Cell<()>>,
}

/// Creates both halves. This is the body of [`crate::new`].
pub(crate) fn create<N: Node>(config: Config) -> Result<(Control<N>, Audio<N>), ConfigError> {
    config.validate()?;
    let core = Core::<N>::new(&config);
    let (reporter, reports) = return_channel::<N>(&config);
    let (sender, pipeline) = message_channel::<N::Event>(&config);
    let runner = Runner::new(&config, reporter, pipeline);
    let engine = Arc::new(Engine::new(core, runner));
    let audio = Audio::new(engine.clone());
    let control = Control {
        engine,
        book: Book::new(&config),
        reports,
        sender,
        records: Vec::new(),
        in_flight: 0,
        latest: None,
        unreported: Collected::default(),
        _not_sync: PhantomData,
    };
    Ok((control, audio))
}

/// Frees a ring on the control thread, and accounts for it.
fn free_ring<N: Node>(book: &mut Book<N>, tally: &mut Collected, ring: Box<[f32]>) {
    if !ring.is_empty() {
        book.ring_freed(ring.len());
        tally.rings_freed += 1;
    }
    drop(ring);
}

/// Frees an event ring of `bytes` bytes on the control thread, and accounts
/// for it.
fn free_event_ring<N: Node>(
    book: &mut Book<N>,
    tally: &mut Collected,
    ring: EventRing<N::Event>,
    bytes: u64,
) {
    book.event_ring_freed(bytes);
    tally.event_rings_freed += 1;
    drop(ring);
}

/// Checks the values `desc` carries: each names a node of the description,
/// and one of its parameters.
fn check_carried<N: Node>(desc: &Description<N>) -> Result<(), CompileError> {
    if desc.carried.is_empty() || MUTANT_CARRIED_PARAM_UNCHECKED {
        return Ok(());
    }
    let mut counts: Vec<(u128, u16)> = desc
        .nodes
        .iter()
        .map(|e| (e.id.0, e.node.param_count()))
        .collect();
    counts.sort_unstable_by_key(|c| c.0);
    for p in &desc.carried {
        let Ok(i) = counts.binary_search_by_key(&p.id.0, |c| c.0) else {
            return Err(CompileError::UnknownNode(p.id));
        };
        if p.index >= counts[i].1 {
            return Err(CompileError::NoSuchParam {
                node: p.id,
                index: p.index,
            });
        }
    }
    Ok(())
}

impl<N: Node> Control<N> {
    /// The engine's configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.engine.core.config
    }

    /// Checks `desc` as [`publish`](Self::publish) would, without creating
    /// states or publishing.
    ///
    /// It checks against the plans in flight and the latest published plan
    /// as of the last collection. `publish` collects first, so it may
    /// succeed where `check` reported [`CompileError::PlanPoolExhausted`].
    /// Call [`collect`](Self::collect) just before `check` for the two to
    /// agree.
    ///
    /// It does not know the adoption time, so it does not make the checks
    /// that depend on it ([`CompileError::GrowthTooSlow`],
    /// [`CompileError::RetapWhileFading`]).
    ///
    /// # Errors
    ///
    /// Returns the [`CompileError`] that `publish` would return.
    pub fn check(&self, desc: &Description<N>) -> Result<(), CompileError> {
        // The same order as `publish`: the plan pool first.
        if self.in_flight >= usize::from(self.engine.core.config.plan_depth) {
            return Err(CompileError::PlanPoolExhausted);
        }
        let now = self.engine.core.stats.frame();
        self.book.prepare(desc, now)?;
        check_carried(desc)
    }

    /// Compiles `desc` against the latest published plan, creates fresh
    /// states, and hands the plan to the audio thread.
    ///
    /// **Steps**
    /// 1. It collects first, so that finished fades and returned slots are
    ///    known.
    /// 2. It compiles, and checks the plan against `when`. A refused
    ///    description changes nothing, and is handed back inside the error.
    /// 3. It calls [`Node::make_state`] for every fresh node, on this thread,
    ///    before it changes anything. If `make_state` panics, the panic
    ///    propagates and the engine is as it was before the call, apart from
    ///    the collection of step 1. The states already made, and the
    ///    compiled plan, are dropped on this thread while unwinding.
    /// 4. It publishes. If a previously published plan was still waiting, the
    ///    new one replaces it, and the replaced plan is freed here.
    ///
    /// **When the plan takes over** is set by `when` (see [`When`]).
    ///
    /// # Errors
    ///
    /// Returns a [`PublishError`] holding the [`CompileError`] and the
    /// description. Cases to know about:
    /// - [`CompileError::PlanPoolExhausted`] means every plan place is in
    ///   flight even after collecting. This happens only if the audio thread
    ///   has not run for a long time.
    /// - [`CompileError::GrowthTooSlow`] and
    ///   [`CompileError::RetapWhileFading`] depend on `when` and on the
    ///   current frame.
    #[allow(clippy::result_large_err)] // the error hands the description back, by design
    pub fn publish(
        &mut self,
        mut desc: Description<N>,
        when: When,
    ) -> Result<PlanInfo, PublishError<N>> {
        self.drain();
        if self.in_flight >= usize::from(self.engine.core.config.plan_depth) {
            return Err(PublishError {
                error: CompileError::PlanPoolExhausted,
                description: desc,
            });
        }
        let now = self.engine.core.stats.frame();
        let prepared = match self.book.prepare(&desc, now) {
            Ok(p) => p,
            Err(error) => {
                return Err(PublishError {
                    error,
                    description: desc,
                });
            }
        };
        if let Err(error) = check_carried(&desc) {
            return Err(PublishError {
                error,
                description: desc,
            });
        }
        if let Err(error) = self.book.check_when(&prepared, when, now) {
            return Err(PublishError {
                error,
                description: desc,
            });
        }
        let ids: Vec<NodeId> = desc.nodes.iter().map(|e| e.id).collect();
        let carried = core::mem::take(&mut desc.carried);
        let before = if MUTANT_FREE_BEFORE_POP {
            self.book.base_slots()
        } else {
            Vec::new()
        };
        let build = self.book.build(prepared, desc, when);
        // The app's code runs here, before anything changes. A panic drops
        // `build` and the states made so far, on this thread, and leaves the
        // book, the slots and the mailbox as they were.
        let env = self.engine.core.env;
        let states = build.make_states(&env);
        let info = build.info().clone();
        let (plan, mut init, record) = self.book.commit(build);
        let gone: Vec<u32> = before
            .into_iter()
            .filter(|s| plan.refs.slots.iter().all(|r| r.slot != *s))
            .collect();
        let handed = self.hand_over(*plan, &ids, &carried, &mut init);
        self.init_slots(init, states);
        self.records.push(record);
        self.in_flight += 1;
        self.latest = Some(info.clone());
        // The Release in `publish` makes every write of `init_slots` visible
        // to the runner's Acquire take (R4).
        let displaced = self.engine.core.mailbox.publish(handed);
        if let Some(old) = displaced {
            self.free_plan(old);
        }
        for slot in gone {
            // SAFETY: none. This mutant breaks R2 on purpose: the plan that still
            // runs `slot` has not come back. Loom must report the race.
            drop(unsafe { self.engine.core.tables.take_state(slot) });
        }
        Ok(info)
    }

    /// The bytes of one event delay ring, as the book counts them.
    fn event_ring_bytes(&self) -> u64 {
        let size = core::mem::size_of::<N::Event>();
        self.engine.core.config.event_ring_bytes(size)
    }

    /// Joins a committed, not yet published plan with its parameter tables:
    /// its live nodes by identity, from `ids`, and the values it carries,
    /// from `carried`, which `check_carried` accepted.
    ///
    /// The fresh states of `init` start with the values carried for them.
    fn hand_over(
        &self,
        plan: Plan<N>,
        ids: &[NodeId],
        carried: &[InitParam],
        init: &mut Init,
    ) -> Box<Handed<N>> {
        let targets: Vec<NodeTarget> = ids
            .iter()
            .filter_map(|&id| {
                let t = self.book.resolve(id)?;
                Some(NodeTarget {
                    id,
                    slot: t.slot,
                    inc: t.inc,
                    params: t.params,
                    lead: t.lead,
                })
            })
            .collect();
        let nodes = NodeTable::new(&targets);
        let mut fresh: Vec<(u32, usize)> = Vec::new();
        if !carried.is_empty() {
            fresh.extend(init.states.iter().enumerate().map(|(i, s)| (s.slot, i)));
            fresh.sort_unstable();
        }
        let mut values = Vec::with_capacity(carried.len());
        for p in carried {
            let Some(t) = nodes.find(p.id).filter(|t| p.index < t.params) else {
                continue;
            };
            if let Ok(i) = fresh.binary_search_by_key(&t.slot, |f| f.0) {
                let params = &mut init.states[fresh[i].1].params;
                if let Some(v) = params.get_mut(usize::from(p.index)) {
                    *v = p.value;
                }
            }
            values.push(CarriedParam {
                slot: t.slot,
                inc: t.inc,
                lead: t.lead,
                index: p.index,
                value: p.value,
            });
        }
        let handed = Box::new(Handed {
            plan,
            nodes,
            carried: values.into_boxed_slice(),
        });
        debug_assert_eq!(handed.validate(), Ok(()));
        handed
    }

    /// Initialises the fresh slots of a committed, not yet published plan.
    ///
    /// `states` holds the states already made for `init.states`, in the same
    /// order.
    fn init_slots(&mut self, init: Init, states: Vec<N::State>) {
        debug_assert_eq!(init.states.len(), states.len());
        let ring_bytes = self.event_ring_bytes();
        let core = &self.engine.core;
        for (fs, state) in init.states.iter().zip(states) {
            // SAFETY: R2. `commit` took `fs.slot` off the free list, which
            // holds only slots no plan in flight refers to. The only plan
            // that refers to it is the one about to be published.
            let old = unsafe { core.tables.init_state(fs.slot, state, &fs.params) };
            if old.is_some() {
                self.unreported.states_dropped += 1;
            }
            drop(old);
        }
        for fe in &init.edges {
            // SAFETY: R2, as above: a fresh edge slot from the free list,
            // referred to only by the unpublished plan.
            unsafe { core.tables.init_edge(fe) };
        }
        for fl in init.lines {
            // SAFETY: R2, as above: a fresh line slot from the free list.
            let (old, grow) = unsafe { core.tables.init_line(fl.slot, fl.ring) };
            free_ring(&mut self.book, &mut self.unreported, old);
            if let Some(g) = grow {
                free_ring(&mut self.book, &mut self.unreported, g);
            }
        }
        for ev in &init.event_slots {
            let ring = (ev.ring_entries > 0).then(|| EventRing::new(ev.ring_entries as usize));
            // SAFETY: R2, as above: a fresh event-edge slot from the free
            // list, referred to only by the unpublished plan. The mailbox's
            // Release hands the slot and its ring to the runner (R4).
            let old = unsafe { core.event_slots.init(ev.slot, ev.tap, ring) };
            if let Some(old) = old {
                free_event_ring(&mut self.book, &mut self.unreported, old, ring_bytes);
            }
        }
        for fg in &init.groups {
            // SAFETY: R2, as above: a fresh group slot from the book's free
            // list, referred to only by the unpublished plan. The mailbox's
            // Release hands it to the runner (R4).
            unsafe { core.groups.init(fg.slot) };
            // The counters are Relaxed atomics. No plan in flight refers to
            // the slot, so the runner is not adding to them, and R4 publishes
            // the zeroing with the slot.
            core.stats.zero_group(fg.slot);
        }
    }

    /// Refuses a [`Time::NowPlus`] offset at or above `max_block`.
    fn check_offset(&self, at: Time) -> Result<(), SendError> {
        let max = self.engine.core.config.max_block;
        match at.now_offset() {
            Some(o) if o >= max => Err(SendError::OffsetOutOfRange(o)),
            _ => Ok(()),
        }
    }

    /// The instance `node` names in the latest published plan.
    fn target(&self, node: NodeId) -> Result<Target, SendError> {
        if self.book.latest().is_none() {
            return Err(SendError::NoPlan);
        }
        self.book.resolve(node).ok_or(SendError::UnknownNode(node))
    }

    /// A timed send to `target`, resolved against the latest published plan.
    fn timed(&self, target: Target, at: Time, body: Body<N::Event>) -> Msg<N::Event> {
        Msg::Send(Timed {
            slot: target.slot,
            inc: target.inc,
            plan: self.book.latest().map_or(0, PlanId::get),
            at,
            body,
        })
    }

    /// Sends `event` to event input `port` of node `node`, at `at`.
    ///
    /// **Which instance.** The identity is resolved now, against the latest
    /// published plan, to one instance.
    /// - It never reaches another instance that reuses the place.
    /// - If the instance exists only in a plan not yet adopted, the send
    ///   waits for that plan.
    /// - If the instance leaves or becomes a ghost first, the send is dropped
    ///   and counted.
    /// - If it reaches the instance while its group is suspended, it is
    ///   dropped and counted in `events_dropped_suspended` (see
    ///   [`Description::group`]).
    ///
    /// **When.** Sends are kept in order and delivered at their absolute
    /// frames, whatever the block lengths (under the conditions in the crate
    /// docs). Sends with the same frame on one port arrive in the order sent.
    /// A send whose frame has passed is delivered at the first frame of the
    /// run, flagged late and counted. It is never dropped for being late.
    ///
    /// # Errors
    ///
    /// - [`SendError::NoPlan`] before the first publish.
    /// - [`SendError::UnknownNode`].
    /// - [`SendError::NoSuchEventPort`].
    /// - [`SendError::NotFed`].
    /// - [`SendError::OffsetOutOfRange`] for `NowPlus(o)` with
    ///   `o ≥ max_block`.
    /// - [`SendError::QueueFull`] or [`SendError::RoomFull`]. Nothing was
    ///   sent, and the refusal was counted.
    pub fn send(
        &mut self,
        node: NodeId,
        port: u16,
        event: N::Event,
        at: Time,
    ) -> Result<(), SendError> {
        self.check_offset(at)?;
        let target = self.target(node)?;
        if port >= target.event_inputs {
            return Err(SendError::NoSuchEventPort { node, port });
        }
        if !self.book.fed_by_sends(node, port) {
            return Err(SendError::NotFed { node, port });
        }
        let msg = self.timed(target, at, Body::Event { port, event });
        let core = &self.engine.core;
        self.sender.send(msg, Some(&core.credits), &core.stats)
    }

    /// Sends a parameter change, with the same timing, ordering, lateness,
    /// deferral, instance rules and retraction as [`send`](Self::send).
    ///
    /// **Changed.** Version 1's `set_param(n, i, v, off)` becomes
    /// `set_param(n, i, Change::Step(v), Time::NowPlus(off))`.
    ///
    /// **Which instance.** As [`send`](Self::send). A change for an instance
    /// that exists only in a plan not yet adopted waits for that plan, and
    /// holds from the adoption point, or from its offset if that is later.
    /// A change for an instance whose group is suspended is applied to its
    /// records when it resumes, collapsed to the latest per parameter.
    ///
    /// # Errors
    ///
    /// As `send`, with [`SendError::NoSuchParam`] in place of the port
    /// errors.
    pub fn set_param(
        &mut self,
        node: NodeId,
        index: ParamIndex,
        change: Change,
        at: Time,
    ) -> Result<(), SendError> {
        self.check_offset(at)?;
        let target = self.target(node)?;
        if index >= target.params {
            return Err(SendError::NoSuchParam(index));
        }
        let msg = self.timed(target, at, Body::Param { index, change });
        let core = &self.engine.core;
        self.sender.send(msg, Some(&core.credits), &core.stats)
    }

    /// Takes back sends not yet delivered.
    ///
    /// - **What is taken back.** Sends made before this call whose frame is
    ///   at or after the retraction's frame. Later sends are untouched.
    /// - **Mixed kinds of time** are compared through the lead of the latest
    ///   plan the audio thread holds that contains the instance.
    /// - **Delivered events cannot be taken back,** including those a node
    ///   forwarded.
    /// - **Counting.** What was taken back is counted in [`DeliveryStats`],
    ///   apart from losses.
    ///
    /// # Errors
    ///
    /// [`SendError::NoPlan`], [`SendError::UnknownNode`] (for
    /// [`Retract::node`]), [`SendError::OffsetOutOfRange`], or
    /// [`SendError::QueueFull`].
    pub fn retract(&mut self, what: Retract) -> Result<(), SendError> {
        self.check_offset(what.from)?;
        if self.book.latest().is_none() {
            return Err(SendError::NoPlan);
        }
        let target = match what.node {
            Some(node) => {
                let t = self.target(node)?;
                Some(Instance {
                    slot: t.slot,
                    inc: t.inc,
                })
            }
            None => None,
        };
        let msg = Msg::Retract(Retraction {
            target,
            from: what.from,
            events: what.events,
            params: what.params,
        });
        let core = &self.engine.core;
        self.sender.send(msg, None, &core.stats)
    }

    /// Tells every event input of every running node to reset at `at`,
    /// converted per node, so a heard-time reset lines up with each node's
    /// audio. Nodes read [`ResetCause::Seek`](crate::ResetCause::Seek).
    ///
    /// A member of a suspended group does not read the seeks that fall while
    /// it sleeps: the [`ResetCause::Suspended`](crate::ResetCause::Suspended)
    /// it reads at resume subsumes them.
    ///
    /// # Errors
    ///
    /// [`SendError::NoPlan`], [`SendError::OffsetOutOfRange`],
    /// [`SendError::QueueFull`], or [`SendError::RoomFull`] when the seek
    /// queue is full.
    pub fn reset_all(&mut self, at: Time) -> Result<(), SendError> {
        self.check_offset(at)?;
        if self.book.latest().is_none() {
            return Err(SendError::NoPlan);
        }
        let core = &self.engine.core;
        let marker = Msg::Reset { at };
        self.sender
            .send(marker, Some(&core.seek_credits), &core.stats)
    }

    /// A seek: `retract(Retract::all(at))` then `reset_all(at)`, both queued
    /// or neither. Then send what should already sound at the new position.
    ///
    /// # Errors
    ///
    /// As [`reset_all`](Self::reset_all).
    pub fn seek(&mut self, at: Time) -> Result<(), SendError> {
        self.check_offset(at)?;
        if self.book.latest().is_none() {
            return Err(SendError::NoPlan);
        }
        let retract = Msg::Retract(Retraction {
            target: None,
            from: at,
            events: true,
            params: true,
        });
        let core = &self.engine.core;
        let reset = Msg::Reset { at };
        self.sender
            .seek(retract, reset, &core.seek_credits, &core.stats)
    }

    /// Node `node`'s lead in the latest published plan: heard frame `h`
    /// reaches it at processing frame `h - lead`.
    ///
    /// It is 0 for a node that reaches no output. A sequencer should send at
    /// least [`PlanInfo::max_lead`](crate::PlanInfo::max_lead) frames, plus a
    /// few blocks, ahead.
    ///
    /// It is `None` before the first publish, and for an identity the latest
    /// plan does not hold as a live node.
    #[must_use]
    pub fn lead(&self, node: NodeId) -> Option<u64> {
        self.book.resolve(node).map(|t| t.lead)
    }

    /// The counters of group `id` in the latest published plan, or `None` if
    /// that plan has no such group.
    ///
    /// They count since the group's slot was created: they survive plan
    /// changes while the group keeps its identity, and start at zero for a
    /// group that is new in a plan.
    #[must_use]
    pub fn group_stats(&self, id: GroupId) -> Option<GroupStats> {
        let slot = self.book.group_slot(id)?;
        let c = self.engine.core.stats.group(slot);
        Some(GroupStats {
            suspended_runs: c.suspended_runs,
            frames_skipped: c.frames_skipped,
            wakes: c.wakes,
        })
    }

    /// Frees everything the audio thread has returned, and drops the states
    /// of ghosts that have finished fading.
    ///
    /// It never waits. Call it regularly.
    pub fn collect(&mut self) -> Collected {
        self.drain();
        core::mem::take(&mut self.unreported)
    }

    /// A snapshot of the engine's state and counters.
    #[must_use]
    pub fn status(&self) -> Status {
        let c = self.engine.core.stats.snapshot();
        let pending = match (self.book.latest(), c.current) {
            (Some(l), Some(cur)) if l > cur => Some(l),
            (Some(l), None) => Some(l),
            _ => None,
        };
        Status {
            current: c.current,
            pending,
            frame: c.frame,
            late_adoptions: c.late_adoptions,
            late_frames: c.late_frames,
            silent_callbacks: c.silent_callbacks,
            queue_full: c.queue_full,
            room_full: c.room_full,
            plans_in_flight: u32::try_from(self.in_flight).unwrap_or(u32::MAX),
            delay_bytes: self.book.delay_bytes(),
            event_delay_bytes: self.book.event_delay_bytes(),
            return_overflow: c.return_overflow,
            delivery: c.delivery,
            pushes: PushStats {
                full: c.push_full,
                delay_full: c.push_delay_full,
                out_of_order: c.push_out_of_order,
                out_of_run: c.push_out_of_run,
            },
            suspended_runs: c.suspended_runs,
            frames_skipped: c.frames_skipped,
            group_wakes: c.group_wakes,
            adoptions_waited_for_growth: c.adoptions_waited_for_growth,
            retaps_deferred: c.retaps_deferred,
            fill_crossfades: c.fill_crossfades,
            prefill_short: c.prefill_short,
            params_discarded: c.params_discarded,
            params_queue_full: c.params_queue_full,
        }
    }

    /// The facts of the latest published plan.
    #[must_use]
    pub fn latest(&self) -> Option<&PlanInfo> {
        self.latest.as_ref()
    }

    /// Takes ownership of everything the audio thread owns, without waiting.
    ///
    /// **While the guard is held**
    /// - Every callback writes silence and returns
    ///   [`Processed::SilentControlOwns`].
    /// - The guard can keep rendering on this thread with the same plans and
    ///   states ([`Stopped::process`]).
    ///
    /// Call [`Stopped::resume`] to hand ownership back. Dropping the guard
    /// keeps control in charge. A later `try_take` then succeeds at once.
    ///
    /// # Errors
    ///
    /// Returns [`TakeError::CallbackRunning`] if a callback is running at this
    /// instant. After the device has stopped, that can only be a stray last
    /// callback. Retry.
    pub fn try_take(&mut self) -> Result<Stopped<'_, N>, TakeError> {
        self.engine.core.owner.try_take()?;
        self.drain();
        Ok(Stopped { control: self })
    }

    /// Takes ownership and frees every plan and state on this thread.
    ///
    /// Control stays in charge afterwards, so any later callback writes
    /// silence.
    ///
    /// # Errors
    ///
    /// If a callback is running at this instant, returns `self` with
    /// [`TakeError::CallbackRunning`]. Retry.
    #[allow(clippy::result_large_err)] // the error hands the control half back, by design
    pub fn shutdown(mut self) -> Result<(), (Self, TakeError)> {
        match self.teardown() {
            Ok(()) => Ok(()),
            Err(e) => Err((self, e)),
        }
    }

    /// Takes ownership, retires every plan the runner holds, and frees
    /// everything. It is idempotent.
    fn teardown(&mut self) -> Result<(), TakeError> {
        self.engine.core.owner.try_take()?;
        self.drain();
        let waiting = self.engine.core.mailbox.take();
        if let Some(plan) = waiting {
            self.free_plan(plan);
        }
        let retire = |runner: &mut Runner<N>, core: &Core<N>| runner.retire_all(core);
        // SAFETY: control holds the runner role: `try_take` succeeded above,
        // and nothing here releases it.
        unsafe { self.engine.with_runner(retire) };
        self.drain();
        Ok(())
    }

    /// Processes every report in the return ring, in order.
    fn drain(&mut self) {
        let ring_bytes = self.event_ring_bytes();
        while let Some(report) = self.reports.pop() {
            match report {
                Report::Adopted { id, frame, late: _ } => {
                    if let Some(r) = self.records.iter().find(|r| r.id == id) {
                        self.book.on_adopted(r, frame);
                    }
                    // Adoption is monotonic: older records belong to plans
                    // that can never be adopted now.
                    self.records.retain(|r| r.id > id);
                    self.unreported.last_adopted = Some((id, frame));
                }
                Report::Retired(plan) => self.free_plan(plan),
                Report::GhostDone { slot } => {
                    if self.book.on_ghost_done(slot) {
                        // SAFETY: R3. The runner set the slot's released flag
                        // before pushing this report, and never touches the
                        // state cell again. The pop's Acquire makes its last
                        // access happen-before this one.
                        let state = unsafe { self.engine.core.tables.take_state(slot) };
                        if state.is_some() {
                            self.unreported.states_dropped += 1;
                        }
                        drop(state);
                    }
                }
                Report::LineGrown {
                    line,
                    generation,
                    len,
                    old,
                } => {
                    self.book.on_line_grown(line, generation, len);
                    free_ring(&mut self.book, &mut self.unreported, old);
                }
                Report::RingBack(ring) => free_ring(&mut self.book, &mut self.unreported, ring),
                Report::EventRingBack {
                    slot,
                    generation,
                    ring,
                } => {
                    self.book.on_event_ring_back(slot, generation);
                    free_event_ring(&mut self.book, &mut self.unreported, ring, ring_bytes);
                }
            }
        }
    }

    /// Frees a plan the runner will never touch again: returned through the
    /// ring, displaced in the mailbox, or taken from it at shutdown.
    ///
    /// The book releases its state, edge, line, event-edge and group slot
    /// counts. Group slots carry nothing to drop.
    fn free_plan(&mut self, mut plan: Box<Handed<N>>) {
        if MUTANT_DROP_STATE_ON_RETIRE {
            for r in plan.refs.slots.iter() {
                // SAFETY: none. This mutant breaks R2 on purpose: newer plans
                // may still refer to the slot. Loom must report the race.
                drop(unsafe { self.engine.core.tables.take_state(r.slot) });
            }
        }
        let released = self.book.release(&plan.refs, &plan.event_refs);
        self.drop_released(released);
        for g in plan.grows.iter() {
            if let Some(ring) = &g.ring {
                // The request never applied, so its ring is freed with the
                // plan below.
                self.book.ring_freed(ring.len());
                self.unreported.rings_freed += 1;
            }
        }
        let ring_bytes = self.event_ring_bytes();
        for req in plan.event_rings.iter_mut() {
            // An attach that never applied still holds its ring. It is freed
            // here, on control.
            if let Some(ring) = req.ring.take() {
                free_event_ring(&mut self.book, &mut self.unreported, ring, ring_bytes);
            }
        }
        let id = plan.id;
        self.records.retain(|r| r.id != id);
        self.in_flight = self.in_flight.saturating_sub(1);
        self.unreported.plans_freed += 1;
        drop(plan);
    }

    /// Drops the states and rings of slots no plan refers to any more.
    fn drop_released(&mut self, released: Released) {
        let ring_bytes = self.event_ring_bytes();
        let core = &self.engine.core;
        for slot in released.states {
            // SAFETY: R2. The book counts no plan in flight that refers to
            // `slot`. The last one came back through the return ring or the
            // mailbox swap, so every runner access happens-before this one.
            let state = unsafe { core.tables.take_state(slot) };
            if state.is_some() {
                self.unreported.states_dropped += 1;
            }
            drop(state);
        }
        for line in released.lines {
            // SAFETY: R2, as above, for the line slot.
            let (ring, grow) = unsafe { core.tables.take_line(line) };
            free_ring(&mut self.book, &mut self.unreported, ring);
            if let Some(g) = grow {
                free_ring(&mut self.book, &mut self.unreported, g);
            }
        }
        for slot in released.event_rings {
            // SAFETY: R2, as above, for the event-edge slot.
            let ring = unsafe { core.event_slots.take_ring(slot) };
            if let Some(ring) = ring {
                free_event_ring(&mut self.book, &mut self.unreported, ring, ring_bytes);
            }
        }
    }
}

impl<N: Node> Drop for Control<N> {
    fn drop(&mut self) {
        // If a callback is running right now, the remains are freed when the
        // last half (`Audio`) is dropped.
        let _ = self.teardown();
    }
}

impl<N: Node> fmt::Debug for Control<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Control")
            .field("latest", &self.book.latest())
            .field("in_flight", &self.in_flight)
            .finish_non_exhaustive()
    }
}

/// Proof that control owns everything the audio thread owns, from
/// [`Control::try_take`].
///
/// While it exists, every callback writes silence. It can render on this
/// thread with the same plans and states, for example to finish a render
/// offline after the device has stopped.
#[must_use = "dropping the guard keeps control in charge; call resume()"]
pub struct Stopped<'c, N: Node> {
    control: &'c mut Control<N>,
}

impl<N: Node> Stopped<'_, N> {
    /// The engine frame at the end of the last rendered call.
    #[must_use]
    pub fn frame(&self) -> u64 {
        let read = |runner: &mut Runner<N>, _core: &Core<N>| runner.frame();
        // SAFETY: the guard exists only while control holds the runner role,
        // and nothing releases it during this call.
        unsafe { self.control.engine.with_runner(read) }
    }

    /// Renders one call on this thread with the same plans and states, then
    /// collects.
    ///
    /// It is exactly what a callback would render with nothing queued on the
    /// audio thread.
    ///
    /// It takes no adoption callback: [`Collected::last_adopted`] and
    /// [`Process::adopted_at`](crate::Process::adopted_at) tell an adoption.
    pub fn process(&mut self, io: Io<'_, '_>) -> Processed {
        let mut io = io;
        let render = |runner: &mut Runner<N>, core: &Core<N>| {
            // SAFETY: control holds the runner role for `core` (the guard
            // exists), and an engine holds the only runner for its core.
            unsafe { runner.process(core, &mut io, &[], &mut |_| {}) }
        };
        // SAFETY: the guard exists only while control holds the runner role,
        // and nothing releases it during this call.
        let done = unsafe { self.control.engine.with_runner(render) };
        self.control.drain();
        done
    }

    /// Publishes a plan, exactly as [`Control::publish`]. It takes over in
    /// [`process`](Self::process), or after [`resume`](Self::resume).
    ///
    /// # Errors
    ///
    /// As [`Control::publish`].
    #[allow(clippy::result_large_err)] // the error hands the description back, by design
    pub fn publish(
        &mut self,
        desc: Description<N>,
        when: When,
    ) -> Result<PlanInfo, PublishError<N>> {
        self.control.publish(desc, when)
    }

    /// Sends an event, exactly as [`Control::send`].
    ///
    /// # Errors
    ///
    /// As [`Control::send`].
    pub fn send(
        &mut self,
        node: NodeId,
        port: u16,
        event: N::Event,
        at: Time,
    ) -> Result<(), SendError> {
        self.control.send(node, port, event, at)
    }

    /// Sends a parameter change, exactly as [`Control::set_param`].
    ///
    /// # Errors
    ///
    /// As [`Control::set_param`].
    pub fn set_param(
        &mut self,
        node: NodeId,
        index: ParamIndex,
        change: Change,
        at: Time,
    ) -> Result<(), SendError> {
        self.control.set_param(node, index, change, at)
    }

    /// Takes back sends, exactly as [`Control::retract`].
    ///
    /// # Errors
    ///
    /// As [`Control::retract`].
    pub fn retract(&mut self, what: Retract) -> Result<(), SendError> {
        self.control.retract(what)
    }

    /// Resets every event input, exactly as [`Control::reset_all`].
    ///
    /// # Errors
    ///
    /// As [`Control::reset_all`].
    pub fn reset_all(&mut self, at: Time) -> Result<(), SendError> {
        self.control.reset_all(at)
    }

    /// Seeks, exactly as [`Control::seek`].
    ///
    /// # Errors
    ///
    /// As [`Control::seek`].
    pub fn seek(&mut self, at: Time) -> Result<(), SendError> {
        self.control.seek(at)
    }

    /// Frees what was returned, exactly as [`Control::collect`].
    pub fn collect(&mut self) -> Collected {
        self.control.collect()
    }

    /// Hands ownership back to the audio callback.
    pub fn resume(self) {
        self.control.engine.core.owner.release_control();
    }
}

impl<N: Node> fmt::Debug for Stopped<'_, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stopped")
            .field("frame", &self.frame())
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::config::Env;
    use crate::node::{EventPorts, Ports};
    use crate::process::{ParamEvent, Process};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

    /// A source that outputs its parameter 0, sample-accurately.
    struct Dc {
        drops: StdArc<StdAtomicUsize>,
        /// `make_state` panics, to test that a panic there changes nothing.
        panics: bool,
    }

    struct DcState(StdArc<StdAtomicUsize>);

    impl Drop for DcState {
        fn drop(&mut self) {
            self.0.fetch_add(1, StdOrdering::SeqCst);
        }
    }

    impl Node for Dc {
        type State = DcState;
        type Event = ();
        fn ports(&self) -> Ports<'_> {
            Ports::new(&[], &[1])
        }
        fn param_count(&self) -> u16 {
            1
        }
        fn param_default(&self, _index: ParamIndex) -> f64 {
            0.5
        }
        fn compatible_with(&self, _older: &Self) -> bool {
            true
        }
        fn make_state(&self, _env: &Env) -> DcState {
            assert!(!self.panics, "make_state panics on purpose");
            DcState(self.drops.clone())
        }
        fn process(&self, _state: &mut DcState, cx: &mut Process<'_>) {
            let mut evs = [ParamEvent {
                frame: 0,
                index: 0,
                change: Change::Step(0.0),
                late: false,
                deferred: false,
            }; 8];
            let n = cx.param_events().len().min(evs.len());
            evs[..n].copy_from_slice(&cx.param_events()[..n]);
            let mut v = cx.param(0) as f32;
            let mut outs = cx.outputs();
            let mut port = outs.port(0);
            let mut e = 0;
            for (i, s) in port.channel(0).iter_mut().enumerate() {
                while e < n && evs[e].frame as usize <= i {
                    if evs[e].index == 0 {
                        v = evs[e].change.target() as f32;
                    }
                    e += 1;
                }
                *s = v;
            }
        }
    }

    fn config() -> Config {
        let mut c = Config::new(48_000, 8);
        c.fade_frames = 0;
        c.max_nodes = 8;
        c.max_connections = 8;
        c.max_fading_nodes = 8;
        c.max_fading_connections = 8;
        c.max_delay_lines = 8;
        c.send_queue_len = 16;
        c
    }

    fn dc(drops: &StdArc<StdAtomicUsize>) -> Dc {
        Dc {
            drops: drops.clone(),
            panics: false,
        }
    }

    fn one(id: u128, drops: &StdArc<StdAtomicUsize>) -> Description<Dc> {
        let mut d = Description::new();
        d.add(NodeId(id), dc(drops))
            .connect_output(NodeId(id).port(0), 0);
        d
    }

    fn render(audio: &mut Audio<Dc>) -> (Processed, [f32; 8]) {
        let mut left = [9.0_f32; 8];
        let mut right = [9.0_f32; 8];
        let inputs: [&[f32]; 0] = [];
        let done = {
            let mut outs: [&mut [f32]; 2] = [&mut left, &mut right];
            audio.process(Io::new(8, &inputs, &mut outs))
        };
        assert_eq!(right, [0.0; 8], "an unfed channel is zeroed");
        (done, left)
    }

    #[test]
    fn halves_are_send() {
        fn send<T: Send>() {}
        send::<Control<Dc>>();
        send::<Audio<Dc>>();
        send::<Control<Ev>>();
    }

    #[test]
    fn publish_renders_and_params_apply_at_their_offset() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        assert_eq!(render(&mut audio), (Processed::SilentNoPlan, [0.0; 8]));
        let info = control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(control.status().pending, Some(info.id));
        assert_eq!(render(&mut audio), (Processed::Rendered, [0.5; 8]));
        let got = control.collect();
        assert_eq!(
            got.last_adopted,
            Some((info.id, 8)),
            "the silent block before the first plan counted its 8 frames"
        );
        assert_eq!(control.status().current, Some(info.id));
        assert_eq!(control.status().pending, None);

        control
            .set_param(NodeId(1), 0, Change::Step(1.0), Time::NowPlus(4))
            .expect("sent");
        let (_, out) = render(&mut audio);
        assert_eq!(out, [0.5, 0.5, 0.5, 0.5, 1.0, 1.0, 1.0, 1.0]);
        let (_, out) = render(&mut audio);
        assert_eq!(out, [1.0; 8], "the value persists");
        drop(control);
        assert_eq!(drops.load(StdOrdering::SeqCst), 1);
    }

    #[test]
    fn set_param_errors() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, _audio) = create::<Dc>(config()).expect("valid");
        assert_eq!(
            control.set_param(NodeId(1), 0, Change::Step(0.0), Time::Now),
            Err(SendError::NoPlan)
        );
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(
            control.set_param(NodeId(1), 0, Change::Step(0.0), Time::NowPlus(8)),
            Err(SendError::OffsetOutOfRange(8))
        );
        assert_eq!(
            control.set_param(NodeId(2), 0, Change::Step(0.0), Time::Now),
            Err(SendError::UnknownNode(NodeId(2)))
        );
        assert_eq!(
            control.set_param(NodeId(1), 3, Change::Step(0.0), Time::Now),
            Err(SendError::NoSuchParam(3))
        );
        assert_eq!(
            control.set_param(NodeId(1), 0, Change::Step(0.25), Time::Now),
            Ok(())
        );
    }

    #[test]
    fn send_errors_name_the_first_problem() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, _audio) = create::<Dc>(config()).expect("valid");
        assert_eq!(
            control.send(NodeId(1), 0, (), Time::Now),
            Err(SendError::NoPlan)
        );
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(
            control.send(NodeId(1), 0, (), Time::NowPlus(8)),
            Err(SendError::OffsetOutOfRange(8))
        );
        assert_eq!(
            control.send(NodeId(2), 0, (), Time::Now),
            Err(SendError::UnknownNode(NodeId(2)))
        );
        assert_eq!(
            control.send(NodeId(1), 0, (), Time::Now),
            Err(SendError::NoSuchEventPort {
                node: NodeId(1),
                port: 0
            })
        );
    }

    #[test]
    fn the_lead_comes_from_the_latest_plan() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, _audio) = create::<Dc>(config()).expect("valid");
        assert_eq!(control.lead(NodeId(1)), None, "nothing published yet");
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(control.lead(NodeId(1)), Some(0), "no latency anywhere");
        assert_eq!(control.lead(NodeId(2)), None);
        assert_eq!(control.latest().map(|i| i.max_lead), Some(0));
        assert_eq!(control.status().event_delay_bytes, 0);
    }

    #[test]
    fn retractions_name_what_they_take_back() {
        let all = Retract::all(Time::Heard(96));
        assert_eq!((all.node, all.from), (None, Time::Heard(96)));
        assert!(all.events && all.params);
        let p = Retract::node(NodeId(7), Time::Now).params_only();
        assert_eq!(p.node, Some(NodeId(7)));
        assert!(!p.events && p.params);
        let e = p.events_only();
        assert!(e.events && !e.params);
    }

    #[test]
    fn a_removed_node_is_dropped_on_control_after_its_fade() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        render(&mut audio);
        let info = control
            .publish(Description::new(), When::Asap)
            .expect("compiles");
        assert_eq!(info.fading_nodes, 1);
        let (_, out) = render(&mut audio);
        assert_eq!(out, [0.0; 8]);
        assert_eq!(drops.load(StdOrdering::SeqCst), 0, "never dropped on audio");
        let got = control.collect();
        assert_eq!(got.states_dropped, 1);
        assert_eq!(drops.load(StdOrdering::SeqCst), 1);
        control.shutdown().expect("no callback running");
        assert_eq!(drops.load(StdOrdering::SeqCst), 1, "dropped exactly once");
    }

    #[test]
    fn a_displaced_plan_is_freed_by_publish() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        let b = control
            .publish(one(2, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(control.status().plans_in_flight, 1);
        let (_, out) = render(&mut audio);
        assert_eq!(out, [0.5; 8], "only the second plan's node sounds");
        let got = control.collect();
        assert_eq!(got.last_adopted.map(|(id, _)| id), Some(b.id));
        assert_eq!(got.plans_freed, 1, "the displaced plan, freed by publish");
        assert_eq!(drops.load(StdOrdering::SeqCst), 1, "its ghost was released");
        assert_eq!(control.status().current, Some(b.id));
    }

    #[test]
    fn taking_ownership_silences_callbacks_and_renders_on_control() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        render(&mut audio);
        {
            let mut stopped = control.try_take().expect("no callback running");
            assert_eq!(render(&mut audio), (Processed::SilentControlOwns, [0.0; 8]));
            let mut left = [9.0_f32; 8];
            let inputs: [&[f32]; 0] = [];
            let done = {
                let mut outs: [&mut [f32]; 1] = [&mut left];
                stopped.process(Io::new(8, &inputs, &mut outs))
            };
            assert_eq!(done, Processed::Rendered);
            assert_eq!(left, [0.5; 8]);
            assert_eq!(stopped.frame(), 16);
            stopped.resume();
        }
        assert_eq!(control.status().silent_callbacks, 1);
        assert_eq!(render(&mut audio), (Processed::Rendered, [0.5; 8]));
        assert_eq!(control.status().frame, 24);
    }

    #[test]
    fn shutdown_frees_every_state_on_control() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        render(&mut audio);
        control.shutdown().expect("no callback running");
        assert_eq!(drops.load(StdOrdering::SeqCst), 1);
        assert_eq!(render(&mut audio).0, Processed::SilentControlOwns);
    }

    #[test]
    fn a_refused_description_is_handed_back() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, _audio) = create::<Dc>(config()).expect("valid");
        let mut d = one(1, &drops);
        d.add(NodeId(1), dc(&drops));
        let err = control.publish(d, When::Asap).expect_err("duplicate");
        assert_eq!(err.error, CompileError::DuplicateNode(NodeId(1)));
        assert_eq!(err.description.node_count(), 2);
        assert!(control.latest().is_none());
        assert_eq!(control.check(&one(1, &drops)), Ok(()));
    }

    #[test]
    fn a_panic_in_make_state_changes_nothing() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        let first = control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(render(&mut audio), (Processed::Rendered, [0.5; 8]));
        control.collect();
        let status = control.status();

        // Node 1 is kept, node 3 is fresh and made first, node 2 panics.
        let mut d = one(1, &drops);
        d.add(NodeId(3), dc(&drops))
            .connect_output(NodeId(3).port(0), 0)
            .add(
                NodeId(2),
                Dc {
                    drops: drops.clone(),
                    panics: true,
                },
            )
            .connect_output(NodeId(2).port(0), 0);
        #[allow(clippy::result_large_err)] // the error hands the description back, by design
        let result = catch_unwind(AssertUnwindSafe(|| control.publish(d, When::Asap)));
        assert!(result.is_err(), "the panic propagates");

        assert_eq!(control.status(), status, "nothing changed");
        assert_eq!(control.latest().map(|i| i.id), Some(first.id));
        assert_eq!(control.collect(), Collected::default(), "nothing was freed");
        assert_eq!(
            drops.load(StdOrdering::SeqCst),
            1,
            "only node 3's new state was dropped, on this thread"
        );
        assert_eq!(
            render(&mut audio),
            (Processed::Rendered, [0.5; 8]),
            "audio still runs the first plan"
        );

        // The book is intact: the next plan keeps node 1's state, and no plan
        // id was spent on the failed publish.
        let next = control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(next.id.get(), first.id.get() + 1);
        assert_eq!((next.kept_states, next.fresh_states), (1, 0));
        assert_eq!(render(&mut audio), (Processed::Rendered, [0.5; 8]));
        assert_eq!(
            control.collect().last_adopted.map(|(id, _)| id),
            Some(next.id)
        );
        drop(control);
        assert_eq!(drops.load(StdOrdering::SeqCst), 2, "node 1's state, once");
    }

    #[test]
    fn group_stats_follow_the_latest_plan() {
        let drops = StdArc::new(StdAtomicUsize::new(0));
        let (mut control, mut audio) = create::<Dc>(config()).expect("valid");
        assert_eq!(control.group_stats(GroupId(3)), None, "nothing published");
        let mut d = one(1, &drops);
        d.add(NodeId(2), dc(&drops))
            .connect_output(NodeId(2).port(0), 0)
            .group(GroupId(3), NodeId(1), [NodeId(2)]);
        control.publish(d, When::Asap).expect("compiles");
        assert_eq!(render(&mut audio), (Processed::Rendered, [1.0; 8]));
        assert_eq!(
            control.group_stats(GroupId(3)),
            Some(GroupStats::default()),
            "the default gate runs its group"
        );
        assert_eq!(control.group_stats(GroupId(4)), None);
        let s = control.status();
        assert_eq!(
            (s.suspended_runs, s.frames_skipped, s.group_wakes),
            (0, 0, 0)
        );
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(control.group_stats(GroupId(3)), None, "the group is gone");
    }

    #[test]
    fn the_new_counters_start_at_zero() {
        let (control, _audio) = create::<Dc>(config()).expect("valid");
        let s = control.status();
        assert_eq!(
            (
                s.adoptions_waited_for_growth,
                s.retaps_deferred,
                s.fill_crossfades,
                s.prefill_short
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(s.delivery.events_dropped_suspended, 0);
        assert_eq!(s.delivery.params_applied_suspended, 0);
    }

    // ===== sends, refusals and event rings =====

    /// A graph with events: a source of some latency, a sequencer, and a
    /// mixer that takes audio and events.
    #[derive(Copy, Clone, Debug, PartialEq)]
    enum Ev {
        Src(u32),
        Seq,
        Mix,
    }

    impl Node for Ev {
        type State = ();
        type Event = u8;
        fn ports(&self) -> Ports<'_> {
            match self {
                Ev::Src(_) => Ports::new(&[], &[1]),
                Ev::Seq => Ports::NONE,
                Ev::Mix => Ports::new(&[1], &[1]),
            }
        }
        fn event_ports(&self) -> EventPorts {
            match self {
                Ev::Src(_) => EventPorts::NONE,
                Ev::Seq => EventPorts::new(1, 1),
                Ev::Mix => EventPorts::new(1, 0),
            }
        }
        fn latency(&self) -> u32 {
            match self {
                Ev::Src(latency) => *latency,
                _ => 0,
            }
        }
        fn param_count(&self) -> u16 {
            1
        }
        fn compatible_with(&self, older: &Self) -> bool {
            core::mem::discriminant(self) == core::mem::discriminant(older)
        }
        fn make_state(&self, _env: &Env) {}
        fn process(&self, _state: &mut (), cx: &mut Process<'_, u8>) {
            let mut outs = cx.outputs();
            for mut o in outs.iter_mut() {
                o.fill(0.0);
            }
        }
    }

    fn ev_config() -> Config {
        let mut c = config();
        c.timed_send_capacity = 4;
        c
    }

    /// Source 1 (of latency `latency`) into mixer 3, which goes to output 0,
    /// and sequencer 2, fed by sends. With `events`, the sequencer feeds the
    /// mixer's events, delayed by `latency`.
    fn delayed(latency: u32, events: bool) -> Description<Ev> {
        let (src, seq, mix) = (NodeId(1), NodeId(2), NodeId(3));
        let mut d = Description::new();
        d.add(src, Ev::Src(latency))
            .add(seq, Ev::Seq)
            .add(mix, Ev::Mix)
            .connect(src.port(0), mix.port(0))
            .connect_sends(seq.port(0))
            .connect_output(mix.port(0), 0);
        if events {
            d.connect_events(seq.port(0), mix.port(0));
        }
        d
    }

    fn publish(control: &mut Control<Ev>, d: Description<Ev>) -> PlanInfo {
        control.publish(d, When::Asap).expect("compiles")
    }

    fn ev_render(audio: &mut Audio<Ev>) -> Processed {
        let mut left = [0.0_f32; 8];
        let inputs: [&[f32]; 0] = [];
        let mut outs: [&mut [f32]; 1] = [&mut left];
        audio.process(Io::new(8, &inputs, &mut outs))
    }

    #[test]
    fn every_send_and_change_takes_a_credit_and_a_full_room_refuses() {
        let (mut control, _audio) = create::<Ev>(ev_config()).expect("valid");
        publish(&mut control, delayed(0, true));
        let seq = NodeId(2);
        let full: Result<(), SendError> = Err(SendError::RoomFull);
        let ramp = Change::Ramp {
            to: 1.0,
            frames: 64,
        };
        let step = Change::Step(0.5);
        assert_eq!(control.send(seq, 0, 1, Time::Heard(100)), Ok(()));
        assert_eq!(control.send(seq, 0, 2, Time::Processing(50)), Ok(()));
        assert_eq!(control.set_param(seq, 0, ramp, Time::Heard(200)), Ok(()));
        assert_eq!(control.set_param(seq, 0, step, Time::NowPlus(3)), Ok(()));
        assert_eq!(control.engine.core.credits.available(), 0);
        assert_eq!(control.send(seq, 0, 3, Time::Now), full);
        assert_eq!(control.set_param(seq, 0, step, Time::Now), full);
        let s = control.status();
        assert_eq!((s.room_full, s.queue_full), (2, 0));
        let all = Retract::all(Time::Heard(0));
        assert_eq!(control.retract(all), Ok(()), "no credit");
        assert_eq!(control.reset_all(Time::Now), Ok(()));
    }

    #[test]
    fn a_full_queue_refuses_every_kind_and_keeps_no_credit() {
        let mut cfg = ev_config();
        cfg.send_queue_len = 2;
        let (mut control, _audio) = create::<Ev>(cfg).expect("valid");
        publish(&mut control, delayed(0, true));
        let seq = NodeId(2);
        let full: Result<(), SendError> = Err(SendError::QueueFull);
        let step = Change::Step(1.0);
        assert_eq!(control.send(seq, 0, 1, Time::Now), Ok(()));
        assert_eq!(control.set_param(seq, 0, step, Time::Heard(9)), Ok(()));
        assert_eq!(control.send(seq, 0, 2, Time::Now), full);
        assert_eq!(control.set_param(seq, 0, step, Time::Now), full);
        assert_eq!(control.retract(Retract::node(seq, Time::Now)), full);
        assert_eq!(control.reset_all(Time::Now), full);
        assert_eq!(control.seek(Time::Heard(5)), full);
        let s = control.status();
        assert_eq!((s.queue_full, s.room_full), (5, 0));
        let core = &control.engine.core;
        assert_eq!(core.credits.available(), 2, "held by the queued sends");
        let seeks = u32::from(core.config.seek_queue_len);
        assert_eq!(core.seek_credits.available(), seeks);
    }

    #[test]
    fn a_seek_queues_both_messages_or_neither() {
        let mut cfg = ev_config();
        cfg.send_queue_len = 3;
        let full: Result<(), SendError> = Err(SendError::QueueFull);
        let (mut control, _audio) = create::<Ev>(cfg.clone()).expect("valid");
        publish(&mut control, delayed(0, true));
        let at = Time::Heard(10);
        assert_eq!(control.send(NodeId(2), 0, 1, at), Ok(()));
        assert_eq!(control.send(NodeId(2), 0, 2, at), Ok(()));
        assert_eq!(control.seek(at), full, "one place is left");
        assert_eq!(control.engine.core.seek_credits.available(), 8);
        assert_eq!(control.retract(Retract::all(at)), Ok(()));
        assert_eq!(control.retract(Retract::all(at)), full);

        cfg.send_queue_len = 2;
        let (mut control, _audio) = create::<Ev>(cfg).expect("valid");
        publish(&mut control, delayed(0, true));
        assert_eq!(control.seek(at), Ok(()));
        assert_eq!(control.retract(Retract::all(at)), full);
        assert_eq!(control.engine.core.seek_credits.available(), 7);
        assert_eq!(control.status().queue_full, 1);
    }

    #[test]
    fn a_full_seek_queue_refuses_resets_and_seeks() {
        let mut cfg = ev_config();
        cfg.seek_queue_len = 1;
        let (mut control, _audio) = create::<Ev>(cfg).expect("valid");
        publish(&mut control, delayed(0, true));
        let full: Result<(), SendError> = Err(SendError::RoomFull);
        assert_eq!(control.reset_all(Time::Heard(0)), Ok(()));
        assert_eq!(control.reset_all(Time::Now), full);
        assert_eq!(control.seek(Time::Heard(9)), full);
        let s = control.status();
        assert_eq!((s.room_full, s.queue_full), (2, 0));
        assert_eq!(control.send(NodeId(2), 0, 1, Time::Now), Ok(()));
    }

    #[test]
    fn sends_retractions_and_seeks_are_checked_in_order() {
        let (mut control, _audio) = create::<Ev>(ev_config()).expect("valid");
        let at = Time::Heard(0);
        let no_plan: Result<(), SendError> = Err(SendError::NoPlan);
        assert_eq!(control.retract(Retract::all(at)), no_plan);
        assert_eq!(control.reset_all(at), no_plan);
        assert_eq!(control.seek(at), no_plan);
        publish(&mut control, delayed(0, true));
        let (src, seq, mix) = (NodeId(1), NodeId(2), NodeId(3));
        let not_fed = SendError::NotFed { node: mix, port: 0 };
        assert_eq!(control.send(mix, 0, 1, at), Err(not_fed));
        let no_port = SendError::NoSuchEventPort { node: seq, port: 1 };
        assert_eq!(control.send(seq, 1, 1, at), Err(no_port));
        let no_port = SendError::NoSuchEventPort { node: src, port: 0 };
        assert_eq!(control.send(src, 0, 1, at), Err(no_port));
        let step = Change::Step(0.0);
        let no_param: Result<(), SendError> = Err(SendError::NoSuchParam(1));
        assert_eq!(control.set_param(seq, 1, step, at), no_param);
        let late = Time::NowPlus(8);
        let off: Result<(), SendError> = Err(SendError::OffsetOutOfRange(8));
        assert_eq!(control.send(seq, 0, 1, late), off);
        assert_eq!(control.retract(Retract::all(late)), off);
        assert_eq!(control.reset_all(late), off);
        assert_eq!(control.seek(late), off);
        let unknown: Result<(), SendError> = Err(SendError::UnknownNode(NodeId(9)));
        assert_eq!(control.retract(Retract::node(NodeId(9), at)), unknown);
        assert_eq!(control.send(seq, 0, 1, Time::NowPlus(7)), Ok(()));
        let s = control.status();
        assert_eq!((s.queue_full, s.room_full), (0, 0), "not counted");
    }

    #[test]
    fn a_send_to_an_instance_waiting_for_its_plan_is_queued() {
        let (mut control, mut audio) = create::<Ev>(ev_config()).expect("valid");
        let mut d = Description::new();
        d.add(NodeId(1), Ev::Src(0))
            .connect_output(NodeId(1).port(0), 0);
        publish(&mut control, d);
        ev_render(&mut audio);
        control.collect();
        let unknown: Result<(), SendError> = Err(SendError::UnknownNode(NodeId(2)));
        assert_eq!(control.send(NodeId(2), 0, 1, Time::Now), unknown);
        let later = When::AtFrame(1 << 40);
        let info = control.publish(delayed(0, true), later).expect("compiles");
        assert_eq!(control.send(NodeId(2), 0, 1, Time::Now), Ok(()));
        let (mix, step) = (NodeId(3), Change::Step(0.5));
        assert_eq!(control.set_param(mix, 0, step, Time::Heard(64)), Ok(()));
        assert_eq!(ev_render(&mut audio), Processed::Rendered);
        assert_eq!(control.status().pending, Some(info.id), "still waiting");
        assert_eq!(control.status().room_full, 0);
    }

    #[test]
    fn a_removed_connection_frees_its_ring_on_control() {
        let ring = ev_config().event_ring_bytes(1);
        let (mut control, mut audio) = create::<Ev>(ev_config()).expect("valid");
        let info = publish(&mut control, delayed(10, true));
        assert_eq!(info.ring_event_connections, 1);
        assert_eq!(info.event_delay_bytes, ring);
        assert_eq!(control.status().event_delay_bytes, ring);
        ev_render(&mut audio);
        assert_eq!(control.collect().event_rings_freed, 0);
        publish(&mut control, delayed(10, false));
        assert_eq!(control.status().event_delay_bytes, ring, "still held");
        ev_render(&mut audio);
        assert_eq!(control.collect().event_rings_freed, 1);
        assert_eq!(control.status().event_delay_bytes, 0);
    }

    #[test]
    fn a_drained_ring_is_detached_returned_and_freed() {
        let ring = ev_config().event_ring_bytes(1);
        let (mut control, mut audio) = create::<Ev>(ev_config()).expect("valid");
        publish(&mut control, delayed(10, true));
        ev_render(&mut audio);
        control.collect();
        let info = publish(&mut control, delayed(0, true));
        assert_eq!(info.ring_event_connections, 1, "the ring drains");
        for _ in 0..4 {
            ev_render(&mut audio);
        }
        assert_eq!(control.collect().event_rings_freed, 0);
        let info = publish(&mut control, delayed(0, true));
        assert_eq!(info.ring_event_connections, 1, "until it comes back");
        assert_eq!(control.status().event_delay_bytes, ring);
        ev_render(&mut audio);
        assert_eq!(control.collect().event_rings_freed, 1);
        assert_eq!(control.status().event_delay_bytes, 0);
        let info = publish(&mut control, delayed(0, true));
        assert_eq!(info.ring_event_connections, 0);
        assert_eq!(info.event_delay_bytes, 0);
    }

    #[test]
    fn the_ring_of_an_attach_that_never_applied_is_freed_with_its_plan() {
        let ring = ev_config().event_ring_bytes(1);
        let (mut control, mut audio) = create::<Ev>(ev_config()).expect("valid");
        publish(&mut control, delayed(0, true));
        ev_render(&mut audio);
        control.collect();
        let first = publish(&mut control, delayed(10, true));
        assert_eq!(first.event_delay_bytes, ring, "an attach carries a ring");
        let second = publish(&mut control, delayed(10, true));
        assert_eq!(second.event_delay_bytes, 2 * ring, "so does its repeat");
        let got = control.collect();
        assert_eq!((got.plans_freed, got.event_rings_freed), (1, 1));
        assert_eq!(control.status().event_delay_bytes, ring);
        ev_render(&mut audio);
        assert_eq!(control.collect().event_rings_freed, 0, "the ring applied");
        let third = publish(&mut control, delayed(10, true));
        assert_eq!(third.event_delay_bytes, ring, "nothing new");
        assert_eq!(third.ring_event_connections, 1);
    }
}
