# Changelog

Both crates of this workspace, `leyline` and `leyline-notes`, share one version.

## 0.6.0

A host can run code of its own at the frame a plan takes over, inside the call. Nothing changes for a host that does
not use it: an application that compiled against 0.5.0 compiles unchanged and renders the same samples.

### Added

- **The adoption callback.** `Audio::process_with` and `Offline::render_with`: `process` and `render` with a closure
  that is called on the same thread when the call adopts a plan. At an adoption at frame `k` of the call, `k = 0`
  included, it runs once:
  - after the replaced plan has rendered every frame before `k`, and after the adoption's own work: growth starts,
    inheriting replacements, `adopted_at`, woken groups and carried parameter values;
  - before any gate or node of the new plan runs, so what it writes is seen by every node of the new plan from `k`,
    and by no run of the replaced plan.
- **`Adoption`**, what the callback receives: the plan, the frame within the call, and the same frame on the engine's
  timeline.
- **At most one per call.** A call adopts one plan at most, so the callback runs once or not at all. Debug builds
  assert it. A call that adopts nothing never calls it.
- **Mutants**, listed in `check-cfg`: `on_adopt_early`, `on_adopt_skipped_at_start` and `on_adopt_twice`.

### Changed

- `Audio::process` is `process_with` with an empty closure, and `Offline::render` is `render_with` with one. Their
  output is unchanged.

### Kept

- When and how plans are adopted is unchanged.
- The audio thread never allocates, frees, locks, waits or makes a system call around the callback. The callback
  itself runs on the audio thread and must keep to the same rule.
- `leyline` gains no dependency.

### Tests

- `tests/adoption_hook.rs`: a host transport against a reference that cuts its own calls, exactly one callback per
  adoption, its order against both plans, `process` against an empty callback, offline against live, and a panic in the
  callback. Each new mutant turns at least one of them red.
- The allocation and system call guards also run with a callback that switches host state.

### Benchmark

- `adoption_callback` in `tests/bench.rs`: steady and adopting calls at 1,000 nodes, through `process`, and through
  `process_with` with an empty closure and with one that counts. The budget is no measurable difference with the empty
  closure, and under 0.1 µs for the call.

### Migrating from 0.5

Nothing is required.

## 0.5.0

Parameters a host sets from its audio thread, and parameter values a plan carries. Nothing changes for a host that
uses neither: an application that compiled against 0.4.0 compiles unchanged and renders the same samples.

### Added

- **Plan-carried values.** `Description::set_param`. When the plan is adopted, each node with a carried value takes
  it at the adoption frame, whether its state is kept, inheriting or fresh; a fresh state also starts with it, as
  with `set_initial_param`. A node or index not in the description is refused at publish. A node without a carried
  value behaves as before.
- **The audio-side parameter queue.** `Audio::queue_param` and `Audio::queue_param_in_run`, called on the audio
  thread between `process` calls, for hosts that drain their own command ring there. At the next call:
  - a value names the plan whose table it changes. For the plan running at the call's first frame it applies from
    frame 0, or at its offset. For the plan the call adopts at frame `k` it applies to that plan's nodes from `k`,
    after the plan's carried values: at its offset if that is `k` or later, at `k` otherwise;
  - a value for any other plan, for a node not in the plan or for an index past the node's parameters is discarded
    and counted, and never held for a later call. Ghosts and silent instances receive nothing;
  - at one frame, values apply in this order: the adopted plan's carried values, control's timed changes,
    run-start values, then in-run values at that offset, each in queue order;
  - a later value for one (plan, node, index) removes those queued earlier in the same call at its offset or later;
  - a run-start value is visible through `Process::param` and `GateContext::param` from the call's first frame,
    whatever `ParamVisibility` says. An applied value holds in later calls;
  - the queue empties at every call;
  - the offline renderer applies the same rules, so offline and live agree bit for bit.
- **Capacity.** `Config::audio_param_capacity`: 256 values a call by default, `0` to disable the queue. The queue
  is allocated at creation.
- **Errors.** `QueueFull`, returned when the queue is full. Nothing is queued and the refusal is counted: a value is
  never dropped silently.
- **Counters.** `Status::params_discarded` and `Status::params_queue_full`, monotonic.
- **Mutants**, listed in `check-cfg`: `audio_param_one_run_late`, `carried_param_skipped`,
  `audio_param_offset_at_start`, `audio_param_held_for_plan`, `audio_param_full_silent`,
  `audio_param_before_carried`, `audio_param_no_supersede`, `audio_param_unknown_applied`,
  `audio_param_to_ghost`, `audio_param_plan_unchecked`, `audio_param_replayed_at_resume`,
  `carried_param_unchecked` and `audio_param_count_after_frame`, each caught by a test or a loom model listed in
  `scripts/mutants.sh`.
- **Tests.** `tests/audio_params.rs`: a value lands in the call it is queued for, under every `ParamVisibility`
  and at every offset; a host draining its own ring matches a reference bit for bit over random block sizes and
  command timings; the plan rules, with adoption at frame 0 and inside a call; carried values on kept,
  inheriting and fresh nodes; ordering at one frame; supersession; values holding; unknown nodes and indices;
  ghosts; capacity; offline equals live. The allocation tests cover queueing and applying.
- **Loom.** `audio_param_counters`: a status that shows a call's frame shows that call's discards and refusals, and
  both counters are monotonic.
- **Benchmark.** `tests/bench.rs`, `audio_param_queue`: at 1,000 nodes, the excess over the steady call of a call
  with 0, 16 and 256 queued values, and of an adopting call with a full carried table, against the same calls
  without a queue.

### Kept

- `Control::set_param`, its timeline, and `ParamVisibility`'s meaning for it are unchanged.
- `set_initial_param` still sets a fresh state's value only.
- The audio thread never allocates, frees, locks, waits or makes a system call. Queueing a value is O(1), and
  applying the queue costs O(values queued).
- `leyline` gains no dependency.

### Migrating from 0.4

Nothing is required. `Config` is `#[non_exhaustive]`, and its new field takes its default from `Config::new`.

## 0.4.0

A replacement can start from the state of the instance it replaces. Every existing behaviour is unchanged for a node
that does not opt in: an application that compiled against 0.3.1 compiles unchanged and renders the same samples.

### Added

- **Inheriting replacements.**
  - The provided methods `Node::adopts_from` and `Node::adopt_from`. When a node keeps its identity and
    `compatible_with` is false, `adopts_from` true makes an *inheriting replacement*: the new state is made on
    control as usual, and at the adoption frame, in-block adoption included, the runner calls `adopt_from` once,
    after the older instance's last frame and before the new instance's first. The older instance does not run from
    that frame on.
  - Nothing fades because of an inheriting replacement, whatever `fade_on_replace` says: no ghost for the older
    instance and no fade-in of the new one. Its connections, the delay lines of its outputs and its event
    connections continue from the older instance's. Connections it gains or loses fade as today.
  - The older state goes back to control by the path ghost states take, and is dropped there.
  - A plan replaced before it is adopted never calls the hook. A later plan repeats an inheritance that no adoption
    has confirmed, and the runner starts the new state from whichever older instance runs at the adoption frame.
  - The offline renderer applies the same rule at the same frame.
- **Plan information.** `PlanInfo::inherited_states`. Inheriting replacements are also counted in `fresh_states`.
- **Errors.** `CompileError::InheritCapacity { inheriting, ghosts, cap }`. A plan whose ghosts and inheriting
  replacements together exceed `Config::max_fading_nodes` is refused at publish, never cut on the audio thread.
- **Mutants**, listed in `check-cfg`: `inherit_capacity_unchecked`, `inherit_hook_skipped`, `inherit_hook_twice`,
  `inherit_hook_early`, `inherit_state_dropped_on_audio`, `inherit_done_early` and `inherit_fades_not_suppressed`,
  each caught by a test or a loom model listed in `scripts/mutants.sh`.
- **Tests.** `tests/inherit.rs`: a delay line whose buffer grows fourfold continues bit for bit, at a block start
  and inside a block, also when the new delay is longer; the hook runs once, at the adoption frame; it is not
  called for a kept state, a plain replacement, a new identity or a superseded plan; nothing fades; the older
  state is dropped on control; the capacity refusal; offline equals live. The allocation test and the loom model
  `inherited_state_release` cover the new audio path.
- **Benchmark.** `tests/bench.rs`, `adoption_with_inheriting_replacements`: the adopting block's excess over the
  steady block, for 1,000 nodes with 0, 1 and 64 inheriting replacements, against kept states.

### Changed

- `Config::max_fading_nodes` also bounds a plan's inheriting replacements, counted with its ghosts. A plan without
  any is checked as before.

### Kept

- `compatible_with`, kept states, fades of replacements that do not inherit, and plan timing are unchanged.
- The audio thread never allocates, frees, locks, waits or makes a system call, and never drops a state.
- `leyline` gains no dependency.

### Migrating from 0.3

Nothing is required. A `match` on `CompileError` already needs a wildcard arm, because it is `#[non_exhaustive]`.

## 0.3.1

Cheaper adoption of a plan on the audio thread. The rendered samples and the interface are unchanged: an application
that compiled against 0.3.0 compiles unchanged.

### Added

- **Tests.**
  - Unit tests of the adoption walk in `params.rs`: equivalence with the walk over the whole capacity on randomised
    pipelines, a full table, an empty table, a release during the walk, and arrival order at equal frames.
  - Unit tests of `edit_events` in `runner.rs`: the early return against the full walk, and the rings dropped by a
    plan without event inputs still cleared and counted.
- **Mutants**, listed in `check-cfg`: `edit_events_return_before_clear` and `adopt_walk_skips_last`.

### Changed

- Adopting a plan with no event inputs no longer walks its ops for edit resets, which it cannot have. The rings of
  the event connections it drops are still cleared and counted in `events_cut_by_edit`.
- The adoption walk of the timed-send store visits only the entries in use, through an intrusive in-use list. It
  costs O(live entries), and nothing with none in use, whatever `timed_send_capacity` is.
- The store keeps each list in (frame, arrival) order, as its documentation stated. Before, a `Now` or `NowPlus`
  entry whose frame was fixed at an adoption went after every entry already due at the same frame, even one that
  arrived later. Delivery frames are unchanged.

### Kept

- The audio thread never allocates, frees, locks, waits or makes a system call.
- Plan semantics, timing, fades and tap crossings are unchanged. The loom models are unchanged.
- `leyline` gains no dependency.

### Migrating from 0.3.0

Nothing is required.

## 0.3.0

Unaligned connections, suspendable groups, and a set of smaller options. Every option defaults to version 0.2's
behaviour, and the default path is bit-identical: an application that compiled against 0.2.0 compiles unchanged and
renders the same samples.

### Added

- **Connections outside delay compensation.**
  - `Align` (`Inherit`, `Aligned`, `Unaligned`), set per connection with `ConnectOptions::with_align` and
    `EventConnectOptions::with_align`.
  - `Description::connect_events_with` and `Description::add_with`, with `NodeOptions::align_inputs`.
  - An unaligned connection is never delayed and does not raise its destination's arrival time. Unaligned
    connections to application outputs are allowed: tap 0, not counted in the total latency.
  - A node that reaches an output only through unaligned connections takes the largest lead among its paths.
- **Suspendable groups.**
  - `Description::group` and `group_count`, with `GroupId`.
  - The provided methods `Node::gate` and `Node::resume`, and the types `GateContext` and `Resume`.
  - `ResetCause::Suspended`.
  - `Control::group_stats` and `GroupStats`.
  - `Config::max_groups`, `max_group_members` and `gate_period`.
  - While a group is suspended, its members are not processed, their outputs read as silence outside, parameter
    changes are collapsed and applied at resume, and events are dropped, counted and replaced by one reset per fed
    input. A plan that changes a group's member set runs the group from its adoption frame.
- **Taps that cross at the adoption frame.** `Config::tap_crossing` (`TapCrossing::{Settle, AtAdoption}`) and
  `Config::busy_retap` (`BusyRetap::{Defer, Refuse}`). Under `AtAdoption`, growth runs ahead from the take, and a
  retap that reaches a fading connection is deferred to the exact frame its fade ends.
- **The adoption frame.** `Process::adopted_at` and `GateContext::adopted_at` give the frame the running plan actually
  took over.
- **Description order.** `Config::run_order` (`RunOrder::{Levels, Description}`).
- **Fades.**
  - `Config::fade_first_plan`, and the provided method `Node::fade_on_replace`.
  - `Config::fade_placement` (`FadePlacement::{AtRead, AtSource}`): under `AtSource` a fade travels with the signal
    through the delay.
- **Fresh delay lines.** `Config::fresh_line` (`FreshLine::{Silence, Prefill, DirectUntilFilled,
  DirectUnlessFadingIn}`) chooses what a connection reads when its tap grows on a line without enough history.
- **Parameter visibility.** `Config::param_visibility` (`ParamVisibility::{AfterRun, FromRunStart}`).
- **Silent turns.** `Config::silent_turn` (`SilentTurn::{Skip, WriteZero}`). The rule for the first contribution to
  a summed input is now stated in the docs of `ConnectOptions` and `SilentTurn`. In particular, a fresh delayed
  connection under `FreshLine::Silence` that reads its zeroed line is sounding, and is copied as `+0.0`.
- **Counters.**
  - `Status` gains `suspended_runs`, `frames_skipped`, `group_wakes`, `adoptions_waited_for_growth`,
    `retaps_deferred`, `fill_crossfades` and `prefill_short`.
  - `DeliveryStats` gains `events_dropped_suspended` and `params_applied_suspended`.
  - `PlanInfo` gains `groups`, `unaligned_connections` and `prefilled_lines`.
- **Errors.** `CompileError` gains `DuplicateGroup`, `NodeInTwoGroups`, `GateInGroup`, `GroupNotConvex`,
  `GroupNotContiguous`, `TooManyGroups`, `TooManyGroupMembers`, `GroupSlotsBusy`, `OutOfOrder`, `GrowthTooSlow` and
  `RetapWhileFading`.
- **Tests.**
  - New integration tests: `tests/groups.rs`, `tap_crossing.rs`, `adoption.rs`, `fresh_line.rs`, `fades.rs`,
    `summation.rs`, `silent_turn.rs`, `align.rs` and `order.rs`.
  - Visibility tests in `tests/params.rs`.
  - `tests/reference.rs` gains three models: alignment, groups (audio) and groups (events). The two group models
    run with `gate_period` both unset and set.
  - `tests/alloc.rs` gains two sessions over every new audio path.
  - New loom models: `group_slot_reuse`, `asleep_ghost_release`, `growth_from_scheduled_retired` and
    `prefill_scheduled_retired`.
- **Mutants.**
  - Every new mutant is listed in `check-cfg` and in `scripts/mutants.sh`.
  - The behaviour section can now also name unit tests of the library as catchers, written `lib::PATH`.

### Changed

- The crate docs state the new conditions for offline-equals-live:
  - with groups and `gate_period: None`, the same sequence of call lengths;
  - under `TapCrossing::AtAdoption`, no adoption counted late;
  - under `FreshLine::Prefill`, no prefill counted short.
- `Process::param` documents both visibility modes, and states that a node reading only `param()` depends on how
  runs are cut in both modes.
- The docs of `Io` and `Description::connect_output` state that a lone `-0.0` reaching an application output
  becomes `+0.0`.
- `Config::return_capacity` is unchanged. Groups push no report of their own.
- The test helper `common::Log` decodes `ResetCause::Suspended`, where it used to panic on any cause it did not
  know. No existing test was changed in what it checks.

### Kept

- The audio thread never allocates, frees, locks, waits or makes a system call. Every new path walks tables sized at
  creation.
- The hand-over files (`mailbox`, `ring`, `owner`, `sync`) are unchanged. The one protocol change is that the runner
  acts on a scheduled plan, for growth under `AtAdoption` and for prefill. It is covered by the existing access
  rules and by the new loom models.
- `leyline` gains no dependency.

### Migrating from 0.2

Nothing is required.
- A `match` on `ResetCause` or `CompileError` already needs a wildcard arm, because both are `#[non_exhaustive]`.
- New `Config` fields take their defaults from `Config::new`.

## 0.2.0

Version 2: event ports and timed delivery. It breaks the version 1 interface. "Migrating from version 1" below lists
every change a version 1 user must make.

### Added

- **The event type.** `Node::Event` (`Copy + Send + 'static`, never boxed; `()` for an app without events),
  `Node::event_ports` and `EventPorts`.
- **Event connections.** `Description::connect_events`, `connect_sends` and `event_connection_count`. Event connections
  order nodes, so a cycle through them is refused, and are delayed by the same compensation as audio connections.
- **Time.** `Time` (`Heard`, `Processing`, `Now`, `NowPlus`) and `Change` (`Step`, `Ramp`).
- **Control.** `Control::send`, `retract`, `reset_all`, `seek` and `lead`, with `Retract`; the same on `Stopped`.
- **What a node sees.** `EventIn` (with `late`, `deferred` and `feed`), `Incoming`, `ResetCause`, `PushError`,
  `EventInputs`, `EventOutputs`, `EventOutput`, `Parts` and `ParamValue`; `Process::parts`, `events_in`, `events_out`,
  `param_value` and `lead`.
- **Caps.** `Config::max_event_ports_per_node`, `max_event_connections`, `max_events_per_output`,
  `max_events_per_input`, `delayed_events_per_connection`, `max_event_delay_bytes`, `timed_send_capacity` and
  `seek_queue_len`; `Config::event_bytes` and `event_ring_bytes`.
- **Counters.** `DeliveryStats` and `PushStats`; `Status::room_full`, `event_delay_bytes`, `delivery` and `pushes`;
  `Collected::event_rings_freed`; `PlanInfo::event_connections`, `ring_event_connections`, `send_feeds`, `max_lead`,
  `event_bytes` and `event_delay_bytes`.
- **Errors.** `CompileError::TooManyEventPorts`, `TooManyEventConnections`, `EventSlotsBusy`, `DuplicateSendFeed` and
  `EventDelayMemory`; `Endpoint::EventInput`, `EventOutput` and `SendFeed`; `SendError`.
- **The `leyline-notes` crate**: `NoteEvent`, `NoteId`, `Expression`, `Held` and `HeldNotes`, with MIDI 1.0
  conversion behind the `midi1` feature (on by default). It has no dependency and needs no `std`.
- **The sequencer example**: `cargo run -p leyline-notes --example sequencer`.
- **Tests**: `tests/sends.rs`, `events.rs`, `resets.rs`, `retract.rs`, `params.rs` and `reference.rs`; event cases in
  `tests/alloc.rs` and `tests/caps.rs`; loom models of the message ring with its credits, sends following their plan,
  event-slot reuse, and ring attach and detach.
- **Mutants**: `scripts/mutants.sh` gains a behaviour section, with its own baseline, in which each mutant must make one
  of its listed integration tests fail. The loom section is unchanged apart from its new mutants.

### Changed

- `Process` gains an event type parameter, which defaults to `()`, and `Node::process` takes
  `&mut Process<'_, Self::Event>`.
- `Control::set_param` takes `(node, index, Change, Time)`.
- `ParamEvent` has `change`, `late` and `deferred` in place of `value`.
- `ParamError` is replaced by `SendError`. `OffsetOutOfRange` is kept, for `Time::NowPlus`.
- `Config::param_queue_len` is replaced by `send_queue_len`, whose queue carries every kind of message.
- `Status::queue_full` counts every kind of message.
- `Endpoint` is `#[non_exhaustive]`.
- `DelayOverflow`, `max_delay_frames`, `CompileError::Cycle`, `DelayTooLong` and `PlanInfo::clamped_delays` also cover
  event connections.
- A node's latency also applies to its events and parameters (see `Node::latency`).

### Removed

- The parameter hold list and the carry list. The timed-send store replaces both.
- `Status::hold_full` and `Status::params_dropped`.

### Kept

- The audio thread never allocates, frees, locks, waits or makes a system call. Event delay rings are allocated and
  freed on the control thread only.
- Every cap is set at creation, and a refused description changes nothing.
- Ghosts and audio fades are unchanged.
- Hand-over stays lock-free.
- Offline rendering stays bit-exact when the same messages are collected in the same blocks.
- `leyline` gains no dependency.

### Migrating from version 1

1. Add `type Event = ();` to your `Node` impl. `fn process(&self, state, cx: &mut Process<'_>)` then compiles
   unchanged.
2. Rewrite `set_param(n, i, v, off)` as `set_param(n, i, Change::Step(v), Time::NowPlus(off))`, or with `Time::Now`
   when `off` is 0. The timing is the same as before.
3. Read `ParamEvent::change.target()` where you read `ParamEvent::value`.
4. Rename `config.param_queue_len` to `config.send_queue_len`.
5. Replace `ParamError` with `SendError` in error handling. The variants map one to one, with new ones added.
6. Read `status.delivery.params_dropped_gone` in place of `status.params_dropped`, and `status.room_full` in place of
   `status.hold_full`.
7. Add a wildcard arm to any exhaustive `match` on `Endpoint`.

The measured figures in the README are version 1's until version 2 is re-measured.
