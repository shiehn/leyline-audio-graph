# leyline 0.3.0 — stage 2 contract (runtime)

Stage 1 wrote: `Cargo.toml`, `lib.rs`, `config.rs`, `desc.rs`, `node.rs`,
`error.rs`, `event.rs`, `plan.rs`, `compile/{mod,latency,topo,buffers,groups}.rs`.
Unchanged: `ids.rs`, `time.rs`, `clippy.toml`.

Stage 2 writes the runtime: `runner.rs`, `shared.rs`, `params.rs`, `fade.rs`,
`delay.rs`, `control.rs`, `audio.rs`, `offline.rs`, `process.rs` and
`loom_models.rs` (new models only). The hand-over files `mailbox.rs`,
`ring.rs`, `owner.rs` and `sync.rs` do not change. The one protocol change is
§1.10 of the design: the runner acts on a *scheduled* plan, for growth under
`AtAdoption` and for prefill.

Section numbers `§x.y` refer to the approved design (v4). Where this contract
is more precise than the design, this contract wins, because the compiler
already implements it.

Every name in `check-cfg` is already listed in `Cargo.toml`. Stage 2 does not
change `Cargo.toml`.

---

## 0. What stage 2 must keep compiling against

### 0.1 Items the compiler uses from runtime files

Keep these with exactly these signatures:

- `crate::fade::Fade::fresh(fade_in: bool, frames: u32) -> Fade`, `Fade::STEADY`,
  `Fade: Copy + PartialEq + Debug`.
- `crate::shared::EventRing<E>::new(entries: usize)` and `.capacity()`.
- `crate::process::{Process, ParamEvent, ParamValue}`. `node.rs` imports
  `ParamValue`, and `config.rs` uses `size_of::<ParamEvent>()`.
- `crate::mailbox::ATTACH_PENDING`, under the existing mutant cfg only.

### 0.2 Items `lib.rs` re-exports that stage 2 must define

- In `control.rs`: `Collected`, `Control`, `DeliveryStats`, `GroupStats` (new),
  `PushStats`, `Retract`, `Status`, `Stopped`, and the function `create`.
- In `audio.rs`: `Audio`, `Io`, `Processed`.
- In `process.rs`: `Input`, `Inputs`, `Output`, `Outputs`, `ParamEvent`,
  `ParamValue`, `Parts`, `Process`.
- In `offline.rs`: `Offline`.

### 0.3 Renames and moves

- The fresh-slot records moved to `plan.rs`: `Init`, `FreshState`,
  `FreshEdge`, `FreshEventSlot` and `FreshGroup` (new). The old
  `compile::FreshLine` is renamed **`FreshRing`**, because `FreshLine` is now
  the config enum. `compile` re-exports all of them under the same names, so
  `crate::compile::{Init, FreshRing, …}` works.
  `Init` gains `groups: Vec<FreshGroup>`.
- `Watch::Edge(u32)` became `Watch::Edge { slot, dest_slot }`.
- `Plan::levels` may be **empty** (see §3). The runner must not rely on it
  except in debug checks.

### 0.4 The publish flow in `Control::publish`

```text
let p = book.prepare(&desc, now)?;
book.check_when(&p, when, now)?;          // NEW: GrowthTooSlow, RetapWhileFading
let build = book.build(p, desc, when);    // runs Plan::validate and Plan::validate_init
let states = build.make_states(&env);
let (plan, init, record) = book.commit(build);
// R2: initialise init.states, init.edges, init.lines (FreshRing),
//     init.event_slots, and init.groups (NEW), then publish.
```

- `Control::check(&desc)` may call `prepare` only. Its behaviour is unchanged.
- `now` is the frame estimate control already uses for `prepare`.
- On error, the description is handed back as today.
- Control stores `record` as today. `Book::on_adopted` is unchanged.
- `Book::release(&plan.refs, &plan.event_refs)` now also frees group slots
  (through `refs.groups`). Group slots carry nothing for control to drop.

New `Book` methods:

```rust
pub(crate) fn check_when(&self, p: &Prepared, when: When, now: u64) -> Result<(), CompileError>;
pub(crate) fn group_slot(&self, id: GroupId) -> Option<u32>; // latest published plan
```

### 0.5 Gate types in `node.rs`

```rust
pub(crate) trait GateParams {
    fn targets(&self) -> &[f64];
    fn target(&self, index: ParamIndex) -> f64;
    fn value(&self, index: ParamIndex) -> ParamValue;
}
impl<'a> GateContext<'a> {
    pub(crate) fn new(group: GroupId, frame: u64, adopted_at: u64,
                      suspended_for: Option<u64>, params: &'a (dyn GateParams + 'a)) -> Self;
}
impl Resume { pub(crate) const fn new(frames: u64, since: u64) -> Self; }
```

The runner implements `GateParams` over the gate's parameter records, as
recorded at the decision frame, under `param_visibility` (§1.7.3).
Out-of-range indices behave as in `Process::param`.

---

## 1. Config values the runtime reads

| Field | Default | Runtime meaning |
|---|---|---|
| `max_groups`, `max_group_members` | 64; 1,024 | Sizes: `Config::group_capacity()` = `2 * max_groups` group slots and per-group counter arrays. Resume scratch is sized from `max_group_members` and `max_nodes`. |
| `gate_period: Option<u32>` | `None` | §1.2 rule 2. `None`: every run start of the running plan is a decision point. `Some(p)`: frames `k·p` and every adoption frame. When the running plan has groups, runs are also cut at multiples of `p`. A plan without groups is never cut for this. `validate` refuses `Some(0)`. |
| `tap_crossing` | `Settle` | §1.3. |
| `busy_retap` | `Defer` | Read only under `AtAdoption`. `Refuse` is enforced by `check_when`. The runtime implements `Defer` (§1.3.3). |
| `fade_placement` | `AtRead` | §1.6. The compiler supplies `level_delay`, and the runner reads with per-read level offsets. |
| `fresh_line` | `Silence` | The runner **does not need it**. Each edge's choice arrives as `FreshRead` (§6), and prefill as `Plan::prefill`. |
| `param_visibility` | `AfterRun` | §1.7.3. |
| `silent_turn` | `Skip` | §11 below. |
| `run_order` | `Levels` | Compile-only. The runtime keeps its "ops run level by level" `debug_assert` only when `plan.levels` is non-empty. |
| `fade_first_plan` | `true` | Compile-only. |

**Defaults are bit-identical.** With every field at its default and no groups:
- `Plan::groups` and `Plan::prefill` are empty;
- every `FreshEdge` and `EdgeStart` has `level_delay == 0` and
  `fresh == FreshRead::Silence`;
- `levels` is filled as in 0.2, and the op order and buffers are 0.2's.

The runner's default path must then make exactly 0.2's kernel calls: one read
segment, no product with unity gains, no per-run group work beyond an empty
loop.

---

## 2. Plan tables (`plan.rs`)

`Plan::validate` runs on every plan, and `Plan::validate_init(&init)` on its
fresh slots, both before publish.

### 2.1 `Op::group: u32`

The index in `Plan::groups` of the group this op is a **member** of, or `NONE`.

Guaranteed:
- Ghosts never have a group. Absorbed ghosts are listed in their group's
  `absorbed` instead.
- Exactly the members of a group carry its index.

### 2.2 `Plan::groups: Box<[PlanGroup]>` and `Plan::group_lists: GroupLists`

Groups are sorted by `slot`. The fields of `PlanGroup` are `id`, `slot`,
`gate_op`, `segment` (a range of `ops`), `members`, `absorbed`,
`boundary_bufs`, `boundary_lines`, `boundary_app`, `boundary_events`,
`in_edges` and `in_event_edges`. Every field except `segment` is a span into
the matching list of `GroupLists`.

What `validate_groups` guarantees:

- **Slots and segments.** `refs.groups` is sorted and equals the set of
  group slots. Segments lie in `ops`, are pairwise disjoint, and are empty for
  an empty group.
- **Gates.** `gate_op` is a live op in no group and outside every segment. A
  gate always runs, and there is no nesting.
- **Members.** `members` is sorted by `(slot, inc)`. Every member's op lies in
  the segment, is live, carries `Op::group == g`, and `refs` contains its
  `(slot, inc)`. **Two plans have the same member set exactly when these lists
  are equal**, which is how membership changes are detected (rule 8).
- **Segment ops.** Every op in the segment is a member or an absorbed ghost,
  exactly once. Absorbed ops are ghosts with `group == NONE`.
- **Boundaries.**
  - `boundary_bufs` are output buffers of members read by a node outside the
    group.
  - `boundary_lines` are line slots fed by members (`OutPort::lines`) and are
    in `refs.lines`. They are listed for each member output port that feeds
    any node outside the group.
  - `boundary_app` lists indices into `Plan::edges` that are members'
    `app_out` edges. All of them are listed.
  - `boundary_events` lists indices into `Plan::event_outs` of member event
    outputs that feed a node outside the group.
- **Inputs.**
  - `in_edges` lists the edge slots of every audio edge into a member, in
    summation order. They are in `refs.edges`.
  - `in_event_edges` lists indices into `Plan::event_edges` whose destination
    op is a member.

**Compiler guarantees beyond `validate`:**

- **Run order.** Under `RunOrder::Levels` with groups, each group is one
  contiguous segment, and the gate and every outside producer of a member's
  input run before the segment. Every outside consumer of a member's output
  runs after it.
- **Liveness.** Buffers are assigned over run positions (`levels` is then
  empty). Every buffer alive at the segment's end is either a boundary buffer
  or defined outside the segment, so filling the boundary buffers at the
  segment's end clobbers nothing.
- **Absorbed ghosts feed no node outside their group.** Such ghost edges were
  cut and reported in `cut_edges`. This was decided in stage 1: a released
  absorbed ghost would leave an outside reader on an unwritten buffer. Their
  application-output edges are **not** boundary edges (see §4.6).

### 2.3 `Watch::Edge { slot, dest_slot }`

`dest_slot` is the state slot of the edge's destination node, or `NONE` for an
application output. `validate` guarantees that `slot` is in `refs.edges` and
that `dest_slot` is `NONE` or `refs.has_slot(dest_slot)`.

Runtime: if `dest_slot` is asleep (in a suspended group of the running plan)
and the edge is fading out, the watch counts as **done**. A frozen fade never
pins a ghost.

### 2.4 `EdgeStart` new fields

| Field | Meaning |
|---|---|
| `dest_slot` | Destination state slot, or `NONE`. If it is asleep at adoption, call `catch_up(a)` on this edge slot **before** applying the request (rule 8). |
| `level_delay` | For `In` and `Out` under `AtSource`, the edge's steady tap. Otherwise 0, and always 0 for `Retap`. |
| `fresh: FreshRead` | For `Retap` with `tap > 0`: `Fill` or `Silence`. Always `Silence` for `In` and `Out`. `validate`: `Fill` implies `Retap`, `tap > 0`, and that some edge of the plan with this slot has `src_bufs != NONE`. |

### 2.5 `FreshEdge` new fields

- `level_delay`: the tap, under `AtSource`, for an edge that fades in.
  Otherwise 0. Guaranteed `level_delay <= tap`.
- `fresh: FreshRead`: `Fill` only for `tap > 0`, and only on an edge that can
  read its source's buffers.
- `wait_line` has this meaning:
  - with `Silence`, the edge is **waiting**: silent, fade not advancing, until
    the line has grown (0.2 behaviour);
  - with `Fill`, the edge reads its source undelayed meanwhile, and its fill
    crossfade starts at the later of the fill frame and the first run start
    with the line grown. This is Part 3 question 3.

### 2.6 `EventEdge::dest_group`

The destination op's group, as an index into `Plan::groups`, or `NONE`.
Verified by `validate`.

### 2.7 `Plan::prefill: Box<[Prefill]>`

Each entry is `{ source, line, max_tap }`. `source` is either:
- `PrefillSource::Node { slot, inc, port, channel }`, or
- `PrefillSource::App { channel }`.

Lines are distinct and in `refs.lines`. Each is a **fresh** line, initialised
under R2 from `init.lines`.

The compiler lists only lines whose source is a kept instance (it is not
fresh) or an application input. The table is non-empty only under
`FreshLine::Prefill`.

### 2.8 `Refs::groups` and `Refs::has_slot(slot)`

`refs.groups` is sorted. `has_slot` searches by slot only.

### 2.9 `PlanInfo` new fields

`groups`, `unaligned_connections` and `prefilled_lines`, set by the compiler.
The runtime does not read them.

### 2.10 `Init::groups: Vec<FreshGroup { slot, id }>`

Under R2, control initialises each fresh group slot to:
- `suspended = false`, `forced = false`, `since = 0`;
- its three counters zeroed.

---

## 3. Run order and levels

- `plan.levels` is empty whenever the plan has groups, or under
  `RunOrder::Description`. Ops are then in an order that respects every
  dependency. The runner already runs ops in array order. Keep that.
- The runner may skip a whole segment by jumping from `segment.start` to
  `segment.start + segment.len`.

---

## 4. Groups at run time (§1.2), required behaviour

### 4.1 Shared state (`shared.rs`)

- `GroupSlots`: `UnsafeCell<GroupSlot { suspended: bool, since: u64, forced: bool }>`,
  sized `group_capacity()`. The runner accesses it under R1. Control
  initialises it under R2 and hands it over under R4. Every `UnsafeCell`
  access has a written reason beside it.
- `SlotAudio` gains `asleep: bool` and `asleep_since: u64`, with the same
  rules as `released`. `init_state` clears them.
- `EdgeSlot` gains `caught_up: u64`. **Unset is `u64::MAX`.** `init_edge` sets
  it to unset. It also gains the level countdown and the fill state (§6).
- `Line` gains `written: u64`: frames written since the line started,
  saturating, carried across growth. `init_line` and `take_rings` reset it.
- `Stats` gains three `[AtomicU64; group_capacity]` arrays, Relaxed:
  `suspended_runs`, `frames_skipped` and `wakes`. They are zeroed at group-slot
  init under R2.

### 4.2 Decisions

At each decision point `D`, before any op of the run starting at `D`, take each
group of the running plan in table order:

1. If `forced` is set, skip the decision and clear `forced`.
2. Otherwise call `node.gate(&state, &GateContext::new(id, D, adopted_at, suspended_for, &params))`
   on the gate's slot.
   - `suspended_for` is `Some(D - since)` if the group is suspended, `None`
     otherwise.
   - The parameter records are the gate's records at `D`. Under
     `FromRunStart`, they include the frame-`D` entries (the peek of §1.7.3).
     Under `AfterRun`, they do not.
3. Store the result: `false` means suspended.

With `gate_period: None`, a plan adopted inside a block is decided at the next
run start, which is the adoption frame, because adoption cuts the run. With
`Some(p)`, decisions happen at adoption frames and at multiples of `p` only.

### 4.3 Transition to suspended at `D`

Once:
- mark every member slot `asleep = true`, `asleep_since = D`;
- set `caught_up = D` on every `in_edges` slot;
- release every absorbed ghost at once (§4.6).

Count nothing else.

### 4.4 A suspended run

Skip the segment, with zero member-op visits. At the segment's end:
- fill `boundary_bufs` with `0.0` for the run length;
- write silence into `boundary_lines`, advancing `pos` and `written`;
- advance the fades of `boundary_app` edges without mixing;
- set `pushed = 0` on `boundary_events`.

Per run, add 1 to `suspended_runs[slot]` and `n` to `frames_skipped[slot]`.

Lines read only inside the group are not written. Member states, parameter
records and inner edge fades stay untouched.

### 4.5 Resume at run start `r`

A member resumes in three cases: its group goes from suspended to running; a
plan wakes its group; or an asleep slot is no longer in a suspended group of
the running plan. For each such member, before any op of the run, using the
edge lists of the plan that runs it at `r`:

1. **Catch up.** Call `catch_up(r)` on every in-edge: at most four steps of
   prepare and advance, stopping early once steady. Then `caught_up = r`.
2. **Parameters.** Apply every store entry of the instance due before `r` to
   its records, in (frame, arrival) order. `since` is the change's own frame.
   These entries are not delivered as `param_events`. Count them in
   `params_applied_suspended`.
3. **Events.** Drop the ring and store events due before `r`, and count them
   in `events_dropped_suspended`.
4. **Tell the node.** Call `node.resume(&mut state, Resume::new(r - asleep_since, asleep_since))`.
5. **Reset.** Queue one `Reset(ResetCause::Suspended)` at frame 0 on every fed
   event input.
6. **Seek sequence.** Advance `seen` past seek markers with frames before `r`.
   A missed edit reset is subsumed the same way.
7. **Clear the flag.** Set `asleep = false`.

Its first `process` runs after all of this.

### 4.6 Ghosts and groups

`ghost_released` checks `asleep` first. An asleep ghost, or an absorbed ghost
when its group suspends, is **released at once** under R1→R3:
1. `set_released`, then push `GhostDone`;
2. set every edge slot the ghost feeds to `Gone`: its watched edges and its
   `app_out` edges.

Fading out from silence is silence. This way no reader ever reads the released
ghost's buffer: a `Gone` edge contributes nothing and takes no turn.

### 4.7 Messages to asleep members (rule 5)

- **Route-time compaction.** When a new store entry arrives for an asleep
  instance, release any earlier entry with the same `(instance, index)` that
  was due before the chunk start.
- **Delayed connections into asleep members.** When the source opens its
  outputs, pop the entries due before the run's end and count them as dropped.
  Entries due at or after `r` survive.
- **Undelayed connections.** At the source's `close_outputs`, if
  `dest_group != NONE` and that group is suspended, count the source's pushed
  items as dropped. They are not delivered.
- **Control sends already past due** at route time: drop and count. Send the
  rest to resume.

### 4.8 Plan changes (rule 8)

Group slots continue under their `GroupId`. At adoption frame `a`, for each
group `g` of the new plan:

- **Its member list differs from the old plan's list for the same slot, or
  the slot is new.** Set `suspended = false` and `forced = true`. If it was
  suspended, add 1 to `wakes[slot]` and to `Status::group_wakes`. Every asleep
  member resumes at `r = a`, before the first run of the new plan (§4.5).
- **Only the gate changed.** No wake. The decision at `a` uses the new gate.

Then:

- Every old suspended group's asleep slot that the new plan runs live, outside
  any suspended group, resumes at `a`. A group that vanished while suspended
  also counts its wake in `Status::group_wakes` once.
- Set `caught_up = a` on every in-edge of a suspended group that is still
  unset (`u64::MAX`).
- For each `EdgeStart` whose `dest_slot` is asleep, call `catch_up(a)`, then
  apply the requests.

---

## 5. `TapCrossing::AtAdoption` (§1.3)

1. **At the take.** When the runner takes a plan from the mailbox, it starts
   that plan's `grows`.
   - At each chunk start, step the growths of both held plans. A line in both
     is stepped twice.
   - Under `AtAdoption`, the order is: step growths, then find the adoption
     point. Under `Settle`, the order is today's.
2. **Adoption.** Adopt at the scheduled point if every growth of the plan is
   complete at the chunk start.
   - Otherwise adopt at the first chunk start where it is complete, and count
     it in `late_adoptions`, `late_frames` and `adoptions_waited_for_growth`.
   - `Asap` waits too, and is not counted late.
3. **Busy retaps under `Defer`.** A retap reaching an edge that is still
   fading keeps the old tap until the running fade ends. It then crossfades
   from that exact frame, as a segment boundary inside a run, never at the
   next run start.
   - "Fading" means a level `In` or `Out`, a pending `AtSource` countdown, a
     retap, or a fill.
   - After an `Out`, the edge takes the new tap at once.
   - Count each deferral once in `retaps_deferred`.
4. **`adopted_at`.** Record the frame passed to `adopt`, which is the start
   frame of the plan's first run. Expose it through `Process::adopted_at()`
   for every op, ghosts included, and through `GateContext::adopted_at()`.
5. **Retired scheduled plans.** If a scheduled plan with started growths is
   displaced and no held plan refers to those lines, stop touching them.

---

## 6. The read model (§1.6) and fresh lines (§1.8)

- **Segments.** `EdgeSlot::plan_run(n, line_written) -> Segments` returns at
  most 4 segments, with a `debug_assert` on the bound. Interior boundaries
  come only from:
  - an `AtSource` countdown ending;
  - a running fade ending followed by a deferred retap;
  - a fill crossfade starting.

  With defaults there is exactly one segment, identical to 0.2's `reads()`.
- **Gains.** For each read `r`: `y += (level(t − o_r) × cross_r(t)) × x(t − k_r)`.
  - The products are taken in f32 in that order.
  - A unity gain is never multiplied in.
  - `o_r` is `k_r` under `AtSource` and 0 under `AtRead`.
- **`FreshRead::Fill`.** At `prepare` for a run of `n` frames starting at `F`,
  after the source has written this run:
  - fill offset `k = (d + n).saturating_sub(written)`; for `k ≥ n` the fill is
    not in this run;
  - before the fill frame: a fresh edge reads `src_bufs` at tap 0, and a retap
    keeps its old tap (`d_old`, which may be 0);
  - from the fill frame: a raised-cosine crossfade, old → `d`, over
    `fade_frames`;
  - a level fade multiplies the crossfade, and the two may overlap;
  - a level `Out` fades what is sounding; on `Gone`, clear the fill and set
    the tap to `d`;
  - count each fill crossfade that starts after its plan's adoption frame in
    `fill_crossfades`.
- **Bounds.** The compiler's bounds, which the runtime must respect:
  - fresh: `max(f_in, wait + d + fade)`, where `f_in` includes the tap under
    `AtSource`;
  - fill retap: `3·fade + wait + d (+ old tap under AtSource)`;
  - level `In`/`Out`: `fade (+ tap under AtSource)`.
- **`FreshRead::Silence`.** 0.2 behaviour.

---

## 7. Prefill (§1.8)

- **At the take.** Map each `Prefill` entry to the current plan:
  - `Node`: find `(slot, inc)` in the current plan's `op_index`. If found, and
    the op is not asleep in a suspended segment, write the line from that op's
    output port `port`, channel `channel`, right after the op writes its own
    lines. Otherwise write silence.
  - `App`: write from the application input channel. Use the current plan's
    feed buffer if it has one, otherwise the input itself.

  The mapping table is preallocated from `max_delay_lines`.
- **At adoption.** Count `prefill_short += 1` for each entry with
  `max_tap > adoption − take`. After adoption the plan writes its lines itself.
- With `Asap` under `Settle`, the take and the adoption coincide, so nothing
  is prefilled.

---

## 8. Parameter visibility (§1.7.3)

- **`AfterRun`** is 0.2.
- **`FromRunStart`.**
  - **Gate peek.** Before the gate's decision, the runner peeks the gate's
    store with the same walk and room as `take_params` and applies exactly the
    entries `take_params` will deliver at frame 0 in this run: neither late
    nor deferred. It removes nothing.
  - **Ops.** For every op, the frame-0 entries of its run's `param_events` are
    applied to the records just before `process`.
  - **Delivery.** `param_events` stays identical to `AfterRun`. The records
    are updated again by `apply_events`, idempotently.

---

## 9. Public items that live in runtime files

```rust
// process.rs
impl<'a, E: Copy + 'static> Process<'a, E> {
    /// The engine frame at which the plan this node runs under was adopted:
    /// the frame its first run started. A late adoption reports the frame it
    /// actually happened. Tap changes of that plan cross at this frame,
    /// except deferred retaps and fill crossfades, which are counted
    /// (`Status::retaps_deferred`, `Status::fill_crossfades`).
    pub fn adopted_at(&self) -> u64;
}
// `Process::param` docs: state both visibility modes, and that param() is a
// function of the run's start frame, so a node reading only param() depends
// on the cuts in both modes; param() plus param_events reconstructs the exact
// trajectory.

// control.rs
/// Counters of one group, since its slot was created.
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
impl<N: Node> Control<N> {
    /// The counters of group `id` in the latest published plan, or `None` if
    /// it has no such group. (Uses `Book::group_slot` and the stats arrays.)
    pub fn group_stats(&self, id: GroupId) -> Option<GroupStats>;
}
// DeliveryStats new fields (documented):
//   events_dropped_suspended: u64, params_applied_suspended: u64
// Status new fields (documented, all u64):
//   suspended_runs, frames_skipped, group_wakes,
//   adoptions_waited_for_growth, retaps_deferred, fill_crossfades, prefill_short

// audio.rs: `Io` docs — outputs are zeroed, then every contribution is added,
// so a lone -0.0 reaching an application output becomes +0.0.
```

---

## 10. Realtime

Every new audio path walks preallocated tables:
- decisions;
- transitions;
- suspended runs;
- resume: catch-up, store walk and ring drops;
- the prefill map;
- segmented mixing, with a fixed four-entry segment table;
- the `FromRunStart` peek;
- silent turns.

None of them allocates, frees, locks or makes a system call. The
counting-allocator test must cover each of them. `return_capacity` does not
change, and no new `Report` kind is added.

---

## 11. Silent turns (`Config::silent_turn`)

**Today's rule, kept under `Skip` and stated in the docs of `ConnectOptions`
and `SilentTurn`:**
- An edge **sounds** in a run if any of its segments reads anything. A fresh
  delayed edge under `FreshRead::Silence` reading its zeroed ring **sounds**,
  so it is copied as `+0.0` in its turn.
- An edge is **waiting** while its `wait_line` growth is incomplete with
  `fresh == Silence` (it is silent, and its fade does not advance). It is
  skipped, and the next sounding edge is copied.
- A `Gone` edge takes no turn.

**`WriteZero`.** Every non-`Gone` edge of a `Mix` port takes its turn in
summation order. A waiting edge contributes `+0.0` (bit pattern `0x0000_0000`):
copied if it is first, added otherwise.

`Direct` and `Silent` inputs and application outputs are unaffected. Edges
whose reader is asleep are not mixed at all.

---

## 12. Loom models (new, in `loom_models.rs`)

Each model runs with and without `loom::thread::yield_now()` after the last
spawn.

| Model | What it checks |
|---|---|
| `group_slot_reuse` | Init under R2 → publish → adopt → retire → release → init again; the counters are zero. |
| `asleep_ghost_release` | R1→R3 through the asleep trigger and the absorbed-ghost trigger. |
| `growth_from_scheduled_retired` | Mutant `growth_steps_retired_plan` must fail it. |
| `prefill_scheduled_retired` | |

## 13. Miri

Resume (`with_state`, catch-up, store walk, ring drops), the gate call and
peek, the boundary fill, segmented `mix_channel`, prefill writes, and
`Line::written` across growth.

---

## 14. Equality statements

Exactly §1.9 of the design. The crate docs in `lib.rs` already list the
conditions:
- with `gate_period: None`, the same call lengths;
- under `AtAdoption`, `late_adoptions` unchanged;
- under `Prefill`, `prefill_short` unchanged.

---

## 15. Compile-side mutants (stage 1), each with the test that must fail

All are in-file unit tests already written.

| Mutant | File | Test that fails |
|---|---|---|
| `connect_default_unaligned` | desc.rs | `desc::tests::options_default_to_aligned_and_fading`; `compile::tests::delays_align_paths` |
| `unaligned_input_delayed` | latency.rs | `latency::tests::an_unaligned_connection_is_not_delayed` |
| `unaligned_raises_arrival` | latency.rs | `latency::tests::an_inherited_unaligned_input_does_not_raise_arrival`, `all_unaligned_inputs_arrive_at_zero` |
| `unaligned_conn_raises_arrival` | latency.rs | `latency::tests::an_unaligned_connection_is_not_delayed` |
| `unaligned_event_input_delayed` | latency.rs | `latency::tests::an_unaligned_event_connection_is_not_delayed` |
| `unaligned_output_counts_total` | latency.rs | `latency::tests::an_unaligned_output_is_outside_the_total` |
| `unaligned_lead_from_arrival` | latency.rs | `latency::tests::all_unaligned_inputs_arrive_at_zero`, `an_ambiguous_lead_takes_the_largest_path` |
| `ambiguous_lead_min` | latency.rs | `latency::tests::an_ambiguous_lead_takes_the_largest_path` |
| `align_switch_keeps_tap` | compile/mod.rs | `compile::tests::an_alignment_switch_retaps` |
| `group_gate_member_allowed` | groups.rs | `groups::tests::a_gate_in_any_group_is_refused`; `compile::tests::group_descriptions_are_checked` |
| `group_member_twice_allowed` | groups.rs | `groups::tests::a_node_in_two_groups_is_refused` |
| `group_convexity_unchecked` | groups.rs | `groups::tests::a_path_that_leaves_and_reenters_is_refused`, `a_path_through_the_gate_is_not_convex` |
| `description_order_unchecked` | groups.rs | `compile::tests::description_order_is_checked`; `groups::tests::description_order_and_contiguity` |
| `description_order_ignored` | compile/mod.rs | `compile::tests::description_order_runs_in_description_order` |
| `description_ghost_cut_unreported` | compile/mod.rs | `compile::tests::a_ghost_edge_against_description_order_is_cut_and_reported` |
| `first_plan_fades` | compile/mod.rs | `compile::tests::the_first_plan_may_start_at_full_level` |
| `replace_uses_insert_fade` | compile/mod.rs | `compile::tests::a_replacement_fades_by_fade_on_replace` |
| `source_fade_bound_short` | compile/mod.rs | `compile::tests::source_fades_carry_the_tap_and_live_longer` |
| `fresh_line_ignored` | compile/mod.rs | `compile::tests::fresh_reads_are_chosen_per_edge`, `fresh_lines_of_kept_sources_are_prefilled` |
| `fresh_fading_in_direct` | compile/mod.rs | `compile::tests::fresh_reads_are_chosen_per_edge`; stage 3 `fresh_line::direct_unless_fading_in_per_edge` |
| `fresh_unfaded_silent` | compile/mod.rs | `compile::tests::fresh_reads_are_chosen_per_edge`; stage 3 `fresh_line::direct_unless_fading_in_per_edge` |
| `growth_shortfall_not_refused` | compile/mod.rs | `compile::tests::a_certain_growth_shortfall_is_refused_under_at_adoption` |
| `busy_refuse_unchecked` | compile/mod.rs | `compile::tests::a_busy_retap_is_refused_only_when_asked` |
| `lead_ignores_fixed_latency` (0.2) | latency.rs | unchanged (`a_fixed_latency_sets_every_lead`) |

---

## 16. Runtime mutants (stage 2 writes the code; stage 3 writes the tests)

Each mutant is a `const MUTANT_…: bool = cfg!(leyline_mutant = "…")` in the
runtime file that owns the rule. The tests are integration tests in
`crates/leyline/tests/`. **Stage 3 must use these names.** Every test compares
sample by sample against `tests/reference.rs` unless the row says otherwise.

| Mutant | Rule | Test that must fail |
|---|---|---|
| `gate_decides_per_block` | B2: decide only at block starts, not at every run start / grid point | `groups::decisions_at_every_run_start`, `groups::decisions_on_the_grid` |
| `gate_reads_param_early` | Gate sees frame-`D` changes under `AfterRun` | `groups::wake_param_after_run_resumes_one_run_later` |
| `gate_grid_unsplit` | Runs not cut at multiples of `p` | `groups::decisions_on_the_grid` |
| `suspended_member_processed` | Members run while suspended | `groups::zero_member_visits_when_suspended`, `groups::boundary_silence_and_frozen_line` |
| `suspended_boundary_stale` | Boundary buffers not zeroed | `groups::boundary_silence_and_frozen_line` |
| `suspended_boundary_line_unwritten` | Shared lines not written with silence | `groups::silence_into_a_shared_line` |
| `suspended_state_reset` | Member state remade at resume | `groups::state_frozen_across_suspension` |
| `resume_not_told` | `Node::resume` not called | `groups::resume_frames_and_since` |
| `resume_frames_from_adoption` | `Resume.frames` counted from adoption | `groups::resume_frames_and_since` |
| `asleep_edge_not_caught_up` | No catch-up at resume | `groups::catch_up_of_a_fading_in_edge` |
| `suspended_param_dropped` | Collapsed params not applied | `groups::param_collapse_resumes_ramp` |
| `suspended_events_delivered` | Dropped events delivered late | `groups::events_dropped_and_counted` |
| `suspended_reset_missing` | No `Reset(Suspended)` | `groups::suspended_reset_on_fed_inputs` |
| `suspended_drop_uncounted` | Drops not counted | `groups::events_dropped_and_counted` |
| `suspended_wake_event_dropped` | Events due at or after `r` dropped | `groups::waking_event_survives` |
| `suspended_runs_uncounted` | | `groups::counters` |
| `skipped_frames_uncounted` | | `groups::counters` |
| `suspended_walks_members` | Per-run walk over members (cfg(test) visit counter) | `groups::zero_member_visits_when_suspended` |
| `asleep_ghost_fades` | Asleep removed member runs its fade | `groups::replaced_while_asleep_released_at_once` |
| `left_member_stays_asleep` | A leaving member is not resumed | `groups::member_leaves_while_suspended` |
| `split_run_not_redecided` | Plan adopted inside a block not decided at the next decision point | `groups::plan_adopted_inside_a_block` |
| `membership_change_keeps_suspended` | No wake on a membership change | `groups::joining_node_plays_on_without_gap` |
| `edit_wake_skips_resume` | Wake without §4.5 steps | `groups::joining_node_plays_on_without_gap`, `groups::resume_frames_and_since` |
| `edit_wake_uncounted` | | `groups::joining_node_plays_on_without_gap` (wake counted) |
| `groupless_suspendable` | A groupless plan cut on the grid or calls gates | `groups::groupless_default_is_unchanged` (bit-exact against 0.2 output) |
| `growth_starts_at_adoption` | `AtAdoption` growth starts at adoption | `tap_crossing::growth_runs_ahead_of_adoption` |
| `adopt_before_growth` | Adopts with growth incomplete | `tap_crossing::growth_runs_ahead_of_adoption`, `tap_crossing::late_adoption_counted` |
| `growth_wait_uncounted` | | `tap_crossing::late_adoption_counted` |
| `growth_steps_retired_plan` | Keeps stepping a retired plan's line | loom `growth_from_scheduled_retired` |
| `busy_retap_cuts_fade` | Retap cuts the running fade | `tap_crossing::deferred_retap_at_exact_frame` |
| `deferred_retap_at_run_start` | Deferred crossfade starts at the next run start | `tap_crossing::deferred_retap_at_exact_frame` (two cuts) |
| `retap_deferral_uncounted` | | `tap_crossing::deferred_retap_at_exact_frame` |
| `adopted_at_scheduled_frame` | Reports the scheduled frame, not the actual one | `adoption::adopted_at_is_the_first_run_frame` |
| `param_visibility_ignored` | `FromRunStart` acts as `AfterRun` | `params::from_run_start_wakes_in_the_same_block` |
| `param_applied_after_gate` | Peek after the decision | `params::from_run_start_wakes_in_the_same_block` |
| `param_start_not_delivered` | Frame-0 change missing from `param_events` | `params::param_events_identical_in_both_modes` |
| `fill_crossfade_off_by_one` | Fill frame `k ± 1` | `fresh_line::direct_until_filled_sample_by_sample` |
| `fill_direct_reads_line` | Direct section reads the line | `fresh_line::direct_until_filled_sample_by_sample` |
| `prefill_unwritten` | Prefill lines not written | `fresh_line::prefill_adequate_take` |
| `prefill_short_uncounted` | | `fresh_line::prefill_short_take_counted` |
| `source_fade_at_read` | `AtSource` reads with offset 0 | `fades::source_fade_arrives_tap_later` |
| `mix_first_adds` | First contribution added to stale scratch | `summation::lone_negative_zero_kept` (Direct and Mix) |
| `param_event_splits_run` | Param changes split runs | `summation::events_and_params_do_not_split_runs` |
| `param_visible_same_run` | `param()` shows same-run changes under `AfterRun` | `params::param_lag_after_run` |
| `silent_turn_ignored` | `WriteZero` acts as `Skip` | `silent_turn::waiting_edge_takes_a_zero_turn` |
| `silent_turn_negative_zero` | The silent turn writes `-0.0` | `silent_turn::waiting_edge_takes_a_zero_turn` |
| `silent_turn_gone_takes_turn` | A `Gone` edge takes a `+0.0` turn | `silent_turn::gone_edge_takes_no_turn` |

### 16.1 The silent-turn tests (stage 3)

- **`silent_turn::fresh_silence_line_is_sounding_t1`** (the requested T1 case).
  A two-input `Mix` port.
  - Connection 1: a fresh delayed edge (tap `d`) under `FreshLine::Silence`,
    not waiting.
  - Connection 2: steady, carrying exactly `-0.0` throughout.

  For frames `[a, a + d)`, the port reads `+0.0` (`0x0000_0000`) under
  **both** `Skip` and `WriteZero`. Under `Skip` this holds because the fresh
  edge sounds: `+0.0` is copied, then `-0.0` is added.
- **`silent_turn::waiting_edge_takes_a_zero_turn`.** The same port, but
  connection 1 is a fresh edge from a source whose existing line is growing
  (a source with a line at tap 10, grown to tap 1,000 in the same plan), so it
  is *waiting*.
  - Under `Skip`, the port reads `-0.0` (`0x8000_0000`) while it waits.
  - Under `WriteZero`, it reads `+0.0`.
- **`silent_turn::gone_edge_takes_no_turn`.** A port whose only description
  connection carries `-0.0`, plus a ghost connection that has faded to `Gone`
  but is still in the plan (republished before control's bound). Under
  `WriteZero`, the port reads `-0.0`.

### 16.2 The fresh-line addition test (stage 3)

**`fresh_line::direct_unless_fading_in_per_edge`.** One plan with two fresh
delayed edges into one node: one that fades in, and one that does not
(`ConnectOptions::with_fade(false)`). Compare each sample by sample with the
reference under `DirectUnlessFadingIn`:
- the fading-in edge reads the zeroed ring under its ramp;
- the other is undelayed until `a + d`, then crossfades.
