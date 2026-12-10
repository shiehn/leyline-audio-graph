# Changelog

Both crates of this workspace, `leyline` and `leyline-notes`, share one version.

## 0.3.1

Cheaper adoption of a plan on the audio thread. The rendered samples are unchanged, and the interface gains one
provided method and two configuration fields, all with defaults: an application that compiled against 0.3.0
compiles unchanged.

### Added

- **Warming a scheduled plan.**
  - `Config::warm_scheduled` (default `true`) and `Config::warm_ops_per_chunk` (default 256). In every chunk
    between the take of a plan scheduled ahead and its adoption, the runner reads a share of the plan's ops (their
    records, their port records and their output buffer indices) and calls `Node::warm` on their nodes, so the
    adopting chunk finds them in cache. A chunk warms at most `ceil(remaining / chunks left)` ops, and never more
    than `warm_ops_per_chunk`. A plan adopted in the chunk that took it is not warmed. With `false`, nothing is
    warmed.
  - The provided method `Node::warm`, empty by default. It runs on the audio thread, sees only the node value, and
    should only read.
- **Tests.**
  - `tests/warm.rs`: the same output, bit for bit, with warming on and off; no warming of a plan adopted in the
    chunk that took it; each chunk's share and cap, counted through `Node::warm`; nothing warmed with
    `warm_scheduled` false.
  - Unit tests of the adoption walk in `params.rs`: equivalence with the walk over the whole capacity on randomised
    pipelines, a full table, an empty table, a release during the walk, and arrival order at equal frames.
  - Unit tests of `edit_events` in `runner.rs`: the early return against the full walk, and the rings dropped by a
    plan without event inputs still cleared and counted.
- **Mutants**, listed in `check-cfg`: `edit_events_return_before_clear`, `adopt_walk_skips_last`,
  `warm_in_adoption_chunk`, `warm_cap_ignored` and `warm_flag_ignored`.

### Changed

- Adopting a plan with no event inputs no longer walks its ops for edit resets, which it cannot have. The rings of
  the event connections it drops are still cleared and counted in `events_cut_by_edit`.
- The adoption walk of the timed-send store visits only the entries in use, through an intrusive in-use list. It
  costs O(live entries), and nothing with none in use, whatever `timed_send_capacity` is.
- The store keeps each list in (frame, arrival) order, as its documentation stated. Before, a `Now` or `NowPlus`
  entry whose frame was fixed at an adoption went after every entry already due at the same frame, even one that
  arrived later. Delivery frames are unchanged.

### Kept

- The audio thread never allocates, frees, locks, waits or makes a system call. Warming reads only the scheduled
  plan, which the runner holds, and the node values in it.
- Plan semantics, timing, fades and tap crossings are unchanged. The loom models are unchanged.
- `leyline` gains no dependency.

### Migrating from 0.3.0

Nothing is required. The new `Config` fields take their defaults from `Config::new`.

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
