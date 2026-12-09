# Changelog

Both crates of this workspace, `leyline` and `leyline-notes`, share one version.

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
