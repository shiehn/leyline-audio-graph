//! The control half: compiling and publishing plans, parameter changes,
//! collecting what the audio thread returns, and taking ownership after the
//! device stops.
//!
//! # Threads
//!
//! [`Control`] is `Send` but not `Sync`. It may move between threads, but
//! only one thread uses it at a time. Node states are created and dropped
//! only here.
//!
//! # Freeing, and the access rules
//!
//! Everything the audio thread no longer uses comes back through the return
//! ring and is freed here. Each access to a shared cell cites a rule of
//! `shared.rs`:
//! - **R2**: control may touch slots that no plan in flight refers to. This
//!   covers fresh slots before publishing, and released slots.
//! - **R3**: control may touch the state cell of a ghost whose `GhostDone`
//!   it has popped.
//!
//! The runner itself is touched only through `Engine::with_runner`, while
//! control holds the ownership word.

use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;

use crate::audio::{Audio, Io, Processed};
use crate::compile::{Book, Init, Record, Released};
use crate::config::Config;
use crate::desc::Description;
use crate::error::{CompileError, ConfigError, ParamError, PublishError, TakeError};
use crate::ids::{NodeId, ParamIndex, PlanId};
use crate::node::Node;

/// Mutant: drop the states of removed nodes at publish, before the plan that
/// still runs them has come back.
const MUTANT_FREE_BEFORE_POP: bool = cfg!(leyline_mutant = "free_before_pop");
/// Mutant: drop every state a returned plan refers to, ignoring the counts.
const MUTANT_DROP_STATE_ON_RETIRE: bool = cfg!(leyline_mutant = "drop_state_on_retire");
use crate::params::{Msg, Sender, param_channel};
use crate::plan::{Plan, PlanInfo, When};
use crate::ring::Consumer;
use crate::runner::{Engine, Runner};
use crate::shared::{Core, Report, return_channel};
use crate::sync::Arc;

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
    /// Plans adopted after their requested frame had passed.
    pub late_adoptions: u64,
    /// The total lateness of those adoptions, in frames.
    pub late_frames: u64,
    /// Parameter changes whose node had left the graph before they could
    /// apply.
    pub params_dropped: u64,
    /// Callbacks that found control in charge and wrote silence.
    pub silent_callbacks: u64,
    /// [`Control::set_param`] calls refused because the queue was full.
    pub queue_full: u64,
    /// [`Control::set_param`] calls refused because the hold list, for
    /// changes that wait for a plan, was full.
    pub hold_full: u64,
    /// Plans published and not yet freed.
    pub plans_in_flight: u32,
    /// Bytes of delay-line memory that currently exist.
    pub delay_bytes: u64,
    /// Reports the audio thread could not return because the return ring was
    /// full. Their memory was leaked rather than freed on the audio thread.
    /// This is always 0 unless there is a bug.
    pub return_overflow: u64,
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
    /// Delay rings freed.
    pub rings_freed: u32,
    /// The last adoption reported: the plan, and the engine frame at which it
    /// took over.
    pub last_adopted: Option<(PlanId, u64)>,
}

/// The control half of an engine.
///
/// - Build a [`Description`] and [`publish`](Control::publish) it.
/// - Change parameters with [`set_param`](Control::set_param).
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
    params: Sender,
    /// Plans published and not yet adopted, displaced or returned.
    records: Vec<Record>,
    /// For each state slot, the plan in which its current incarnation was
    /// born.
    born: Box<[u64]>,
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
    let (sender, pipeline) = param_channel(&config);
    let runner = Runner::new(&config, reporter, pipeline);
    let engine = Arc::new(Engine::new(core, runner));
    let audio = Audio::new(engine.clone());
    let control = Control {
        engine,
        book: Book::new(&config),
        reports,
        params: sender,
        records: Vec::new(),
        born: vec![0_u64; config.slot_capacity()].into_boxed_slice(),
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
    /// # Errors
    ///
    /// Returns the [`CompileError`] that `publish` would return.
    pub fn check(&self, desc: &Description<N>) -> Result<(), CompileError> {
        // The same order as `publish`: the plan pool first.
        if self.in_flight >= usize::from(self.engine.core.config.plan_depth) {
            return Err(CompileError::PlanPoolExhausted);
        }
        let now = self.engine.core.stats.frame();
        self.book.prepare(desc, now).map(|_| ())
    }

    /// Compiles `desc` against the latest published plan, creates fresh
    /// states, and hands the plan to the audio thread.
    ///
    /// **Steps**
    /// 1. It collects first, so that finished fades and returned slots are
    ///    known.
    /// 2. It compiles. A refused description changes nothing, and is handed
    ///    back inside the error.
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
    /// description. One case to know about:
    /// [`CompileError::PlanPoolExhausted`] means every plan place is in
    /// flight even after collecting. This happens only if the audio thread
    /// has not run for a long time.
    #[allow(clippy::result_large_err)] // the error hands the description back, by design
    pub fn publish(
        &mut self,
        desc: Description<N>,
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
        let (plan, init, record) = self.book.commit(build);
        let gone: Vec<u32> = before
            .into_iter()
            .filter(|s| plan.refs.slots.iter().all(|r| r.slot != *s))
            .collect();
        self.init_slots(&plan, init, states);
        self.records.push(record);
        self.in_flight += 1;
        self.latest = Some(info.clone());
        // The Release in `publish` makes every write of `init_slots` visible
        // to the runner's Acquire take (R4).
        let displaced = self.engine.core.mailbox.publish(plan);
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

    /// Initialises the fresh slots of a committed, not yet published plan.
    ///
    /// `states` holds the states already made for `init.states`, in the same
    /// order.
    fn init_slots(&mut self, plan: &Plan<N>, init: Init, states: Vec<N::State>) {
        debug_assert_eq!(init.states.len(), states.len());
        let core = &self.engine.core;
        for (fs, state) in init.states.iter().zip(states) {
            // SAFETY: R2. `commit` took `fs.slot` off the free list, which
            // holds only slots no plan in flight refers to. The only plan
            // that refers to it is `plan`, which is not published yet.
            let old = unsafe { core.tables.init_state(fs.slot, state, &fs.params) };
            if old.is_some() {
                self.unreported.states_dropped += 1;
            }
            drop(old);
            self.born[fs.slot as usize] = plan.id.get();
        }
        for fe in &init.edges {
            // SAFETY: R2, as above: a fresh edge slot from the free list,
            // referred to only by the unpublished `plan`.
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
    }

    /// Sends a change of parameter `index` of node `node` to `value`, holding
    /// from frame `offset` of the next block the audio thread renders.
    ///
    /// **Which node it reaches.** The identity is resolved now, against the
    /// latest published plan, to one node *instance*.
    /// - If that instance is running, the change applies in the next block.
    /// - If it exists only in a plan that has not taken over yet, the change
    ///   waits for that plan. It then holds from the adoption point, or from
    ///   `offset` if that is later.
    /// - If the instance has left the graph by the time the change would
    ///   apply, the change is dropped and counted in
    ///   [`Status::params_dropped`].
    ///
    /// **Offsets** count from the start of the [`Audio::process`] call that
    /// receives the change.
    ///
    /// # Errors
    ///
    /// - [`ParamError::OffsetOutOfRange`] if `offset` is not below
    ///   `max_block`.
    /// - [`ParamError::NoPlan`] before the first publish.
    /// - [`ParamError::UnknownNode`] if the latest plan has no such node.
    /// - [`ParamError::NoSuchParam`] if the node has no such parameter.
    /// - [`ParamError::QueueFull`] if the queue, or the hold list for waiting
    ///   changes, is full. Nothing was sent. Retry after the audio thread has
    ///   run.
    pub fn set_param(
        &mut self,
        node: NodeId,
        index: ParamIndex,
        value: f64,
        offset: u32,
    ) -> Result<(), ParamError> {
        let core = &self.engine.core;
        if offset >= core.config.max_block {
            return Err(ParamError::OffsetOutOfRange(offset));
        }
        if self.book.latest().is_none() {
            return Err(ParamError::NoPlan);
        }
        let target = self
            .book
            .resolve(node)
            .ok_or(ParamError::UnknownNode(node))?;
        if index >= target.params {
            return Err(ParamError::NoSuchParam(index));
        }
        // An instance born in a plan the runner has not adopted may have to
        // wait, so its message carries a hold credit. A stale `current` only
        // makes this more cautious.
        let adopted = core.stats.current().map_or(0, PlanId::get);
        let credit = self.born[target.slot as usize] > adopted;
        let msg = Msg {
            slot: target.slot,
            inc: target.inc,
            index,
            offset,
            value,
            credit,
        };
        self.params.send(msg, &core.credits, &core.stats)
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
            params_dropped: c.params_dropped,
            silent_callbacks: c.silent_callbacks,
            queue_full: c.queue_full,
            hold_full: c.hold_full,
            plans_in_flight: u32::try_from(self.in_flight).unwrap_or(u32::MAX),
            delay_bytes: self.book.delay_bytes(),
            return_overflow: c.return_overflow,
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
            }
        }
    }

    /// Frees a plan the runner will never touch again: returned through the
    /// ring, displaced in the mailbox, or taken from it at shutdown.
    fn free_plan(&mut self, plan: Box<Plan<N>>) {
        if MUTANT_DROP_STATE_ON_RETIRE {
            for r in plan.refs.slots.iter() {
                // SAFETY: none. This mutant breaks R2 on purpose: newer plans
                // may still refer to the slot. Loom must report the race.
                drop(unsafe { self.engine.core.tables.take_state(r.slot) });
            }
        }
        let released = self.book.release(&plan.refs);
        self.drop_released(released);
        for g in plan.grows.iter() {
            if let Some(ring) = &g.ring {
                // The request never applied, so its ring is freed with the
                // plan below.
                self.book.ring_freed(ring.len());
                self.unreported.rings_freed += 1;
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
    /// It is exactly what a callback would render.
    pub fn process(&mut self, io: Io<'_, '_>) -> Processed {
        let mut io = io;
        let render = |runner: &mut Runner<N>, core: &Core<N>| {
            // SAFETY: control holds the runner role for `core` (the guard
            // exists), and an engine holds the only runner for its core.
            unsafe { runner.process(core, &mut io) }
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

    /// Sends a parameter change, exactly as [`Control::set_param`].
    ///
    /// # Errors
    ///
    /// As [`Control::set_param`].
    pub fn set_param(
        &mut self,
        node: NodeId,
        index: ParamIndex,
        value: f64,
        offset: u32,
    ) -> Result<(), ParamError> {
        self.control.set_param(node, index, value, offset)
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
    use crate::node::Ports;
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
                value: 0.0,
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
                        v = evs[e].value as f32;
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
        c.param_queue_len = 16;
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

        control.set_param(NodeId(1), 0, 1.0, 4).expect("sent");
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
            control.set_param(NodeId(1), 0, 0.0, 0),
            Err(ParamError::NoPlan)
        );
        control
            .publish(one(1, &drops), When::Asap)
            .expect("compiles");
        assert_eq!(
            control.set_param(NodeId(1), 0, 0.0, 8),
            Err(ParamError::OffsetOutOfRange(8))
        );
        assert_eq!(
            control.set_param(NodeId(2), 0, 0.0, 0),
            Err(ParamError::UnknownNode(NodeId(2)))
        );
        assert_eq!(
            control.set_param(NodeId(1), 3, 0.0, 0),
            Err(ParamError::NoSuchParam(3))
        );
        assert_eq!(control.set_param(NodeId(1), 0, 0.25, 0), Ok(()));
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
}
