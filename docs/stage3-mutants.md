# leyline 0.3.0 — runtime mutants (stage 2), for stage 3

Every mutant is a `const MUTANT_…: bool = cfg!(leyline_mutant = "…")` in
the runtime file named. All of them are listed in `check-cfg` in
`crates/leyline/Cargo.toml`. `scripts/mutants.sh` builds the crate with each
`--cfg leyline_mutant="…"` and expects at least one listed test to fail.

The integration tests are in `crates/leyline/tests/`. A test name given as
`file::name` is `tests/file.rs`, function `name`. Unless a row says
otherwise, the test compares output sample by sample against
`tests/reference.rs`.

The compile-side mutants (stage 1) are listed in §15 of
`docs/stage2-contract.md` and are not repeated here.

## 1. What stage 3 must know about the runtime

The implementation differs from, or makes more precise, the contract on
these points. The tests must follow the implementation.

1. **Visit counting.** No integration test can see a `cfg(test)` counter.
   - Under `suspended_walks_members`, every suspended run calls
     `Node::is_silent` on each member.
   - `groups::zero_member_visits_when_suspended` must therefore count, per
     member, calls to `process`, `is_silent` **and** `resume` during the
     suspended runs, and assert 0.
   - The `cfg(test)` counter `MEMBER_VISITS` is checked by the unit test
     `runner::tests::a_gate_suspends_and_resumes_its_group`.
2. **`param_event_splits_run` is coarse.** It cuts every chunk of at least
   2 frames at its midpoint. `summation::events_and_params_do_not_split_runs`
   should record `Process::frames()` per call, and assert one run per
   block, with a parameter change and an event inside the block.
3. **`suspended_wake_event_dropped`** drops every event of the instance at
   resume, whatever its frame: store entries and ring entries alike. Any
   waking event at or after `r` is then lost.
4. **Compaction collapses.** A parameter change for an asleep instance
   collapses that `(instance, index)` to its latest past-due entry, by
   (frame, arrival). The collapsed entries count in
   `params_applied_suspended`. A test that checks that counter must expect
   every past-due change, not only those applied at resume.
5. **`adoptions_waited_for_growth`** counts `Asap` waits as well as
   `AtFrame` waits. Only `AtFrame` waits count in `late_adoptions`.
6. **Segments.** The fixed table has 8 entries, not 4: a fade shorter than
   `max_block` can end and another start inside one run. With
   `fade_frames >= max_block` a run uses at most 4.
7. **Silent turns.** A `Turn::Silent` edge is either:
   - *waiting*: under `FreshRead::Silence`, for its line to grow;
   - an `AtSource` countdown that has not reached any of its reads yet.

   Both take a `+0.0` turn under `WriteZero`, and none under `Skip`. Only
   `Mix` ports are affected. `Direct` inputs, `Silent` inputs and
   application outputs are not.
8. **`Process::adopted_at`** is the same for every op of a plan, ghosts
   included, and equals `GateContext::adopted_at`.
9. **`Control::check`** does not run `check_when`, so it never returns
   `GrowthTooSlow` or `RetapWhileFading`.

## 2. Runtime mutants and the tests that must fail

### `runner.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `gate_decides_per_block` | With `gate_period: None`, decide only at the start of a call | `groups::decisions_at_every_run_start` (calls longer than `max_block`) |
| `gate_grid_unsplit` | Runs not cut at multiples of `p` | `groups::decisions_on_the_grid` |
| `split_run_not_redecided` | No decision at an adoption frame inside a block | `groups::plan_adopted_inside_a_block` |
| `groupless_suspendable` | A groupless plan is cut on the grid | `groups::groupless_default_is_unchanged` (with `gate_period: Some(p)` and a node that records run lengths) |
| `suspended_member_processed` | Members run while suspended | `groups::zero_member_visits_when_suspended`, `groups::boundary_silence_and_frozen_line` |
| `suspended_walks_members` | Per-run walk over members (calls `is_silent`) | `groups::zero_member_visits_when_suspended` (see §1.1) |
| `asleep_ghost_fades` | An asleep removed member runs its fade | `groups::replaced_while_asleep_released_at_once` |
| `asleep_ghost_done_early` | `GhostDone` before the last state access | loom `asleep_ghost_release` |
| `growth_starts_at_adoption` | `AtAdoption` growth starts at the adoption point | `tap_crossing::growth_runs_ahead_of_adoption` |
| `adopt_before_growth` | Adopts with growth incomplete | `tap_crossing::growth_runs_ahead_of_adoption`, `tap_crossing::late_adoption_counted` |
| `growth_wait_uncounted` | `adoptions_waited_for_growth` not counted | `tap_crossing::late_adoption_counted` |
| `growth_steps_retired_plan` | A displaced plan's lines keep being stepped | loom `growth_from_scheduled_retired` |
| `adopted_at_scheduled_frame` | Reports the scheduled frame of a late adoption | `adoption::adopted_at_is_the_first_run_frame` (the late case) |
| `param_event_splits_run` | Runs split mid-chunk (see §1.2) | `summation::events_and_params_do_not_split_runs` |
| `param_visible_same_run` | `param()` shows same-run changes under `AfterRun` | `params::param_lag_after_run` |
| `param_start_not_delivered` | Frame-0 changes missing from `param_events` under `FromRunStart` | `params::param_events_identical_in_both_modes` |
| `prefill_short_uncounted` | `prefill_short` not counted | `fresh_line::prefill_short_take_counted` |
| `prefill_writes_retired_plan` | A displaced plan's prefill lines keep being written | loom `prefill_scheduled_retired` |

### `runner/groups.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `gate_reads_param_early` | Gate sees frame-`D` changes under `AfterRun` | `groups::wake_param_after_run_resumes_one_run_later` |
| `param_applied_after_gate` | `FromRunStart` peek applied after the decision | `params::from_run_start_wakes_in_the_same_block` |
| `suspended_boundary_stale` | Boundary buffers not zeroed | `groups::boundary_silence_and_frozen_line` (a direct reader outside the group) |
| `suspended_boundary_line_unwritten` | Shared lines not written with silence | `groups::silence_into_a_shared_line` |
| `suspended_state_reset` | Member state remade at resume | `groups::state_frozen_across_suspension` |
| `resume_not_told` | `Node::resume` not called | `groups::resume_frames_and_since` |
| `resume_frames_from_adoption` | `Resume.frames` counted from adoption | `groups::resume_frames_and_since` (the plan must be adopted at a frame other than `since`) |
| `asleep_edge_not_caught_up` | No catch-up at resume | `groups::catch_up_of_a_fading_in_edge` |
| `suspended_reset_missing` | No `Reset(Suspended)` | `groups::suspended_reset_on_fed_inputs` |
| `suspended_runs_uncounted` | | `groups::counters` |
| `skipped_frames_uncounted` | | `groups::counters` |
| `left_member_stays_asleep` | A leaving member is not resumed | `groups::member_leaves_while_suspended` |
| `membership_change_keeps_suspended` | No wake on a membership change | `groups::joining_node_plays_on_without_gap` |
| `edit_wake_skips_resume` | Wake without the resume steps | `groups::joining_node_plays_on_without_gap`, `groups::resume_frames_and_since` (wake by an edit) |
| `edit_wake_uncounted` | Wake not counted | `groups::joining_node_plays_on_without_gap` (asserts `GroupStats::wakes` and `Status::group_wakes`) |
| `suspended_events_delivered` | Dropped ring events delivered late (also in `params.rs`, `events.rs`) | `groups::events_dropped_and_counted` |
| `suspended_drop_uncounted` | Ring drops not counted (also in `params.rs`, `events.rs`) | `groups::events_dropped_and_counted` |
| `suspended_wake_event_dropped` | Events at or after `r` dropped (also in `params.rs`) | `groups::waking_event_survives` |

### `runner/events.rs`

`suspended_events_delivered` and `suspended_drop_uncounted` (the
source-side drops on delayed and undelayed connections). The test is
`groups::events_dropped_and_counted`. It must have one delayed event
connection and one undelayed event connection into a suspended member, and
one control send.

### `runner/mix.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `silent_turn_ignored` | `WriteZero` acts as `Skip` | `silent_turn::waiting_edge_takes_a_zero_turn` |
| `silent_turn_negative_zero` | The silent turn writes `-0.0` | `silent_turn::waiting_edge_takes_a_zero_turn` |
| `silent_turn_gone_takes_turn` | A `Gone` edge takes a `+0.0` turn | `silent_turn::gone_edge_takes_no_turn` |
| `prefill_unwritten` | Prefill lines not written | `fresh_line::prefill_adequate_take` |

### `shared/edge.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `busy_retap_cuts_fade` | A retap cuts the running fade-in under `AtAdoption` | `tap_crossing::deferred_retap_at_exact_frame` |
| `deferred_retap_at_run_start` | The deferred crossfade starts at the next run start | `tap_crossing::deferred_retap_at_exact_frame` (two cuts, one with the fade ending mid-run) |
| `retap_deferral_uncounted` | | `tap_crossing::deferred_retap_at_exact_frame` (asserts `retaps_deferred == 1`) |
| `fill_crossfade_off_by_one` | Fill frame `k + 1` | `fresh_line::direct_until_filled_sample_by_sample` |
| `fill_direct_reads_line` | The undelayed section reads the line | `fresh_line::direct_until_filled_sample_by_sample` |
| `source_fade_at_read` | `AtSource` ignored: level ramps reach every read at once | `fades::source_fade_arrives_tap_later` |

### `shared.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `group_counters_not_zeroed` | A reused group slot keeps its counters | loom `group_slot_reuse`; also `groups::counters` if it reuses a slot |

### `delay.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `mix_first_adds` | The first contribution is added to stale scratch | `summation::lone_negative_zero_kept` (`Direct` and `Mix`). In debug builds the scratch holds NaN, so every mixed port fails. |

### `params.rs`

| Mutant | Rule | Test that must fail |
|---|---|---|
| `suspended_param_dropped` | Collapsed parameters not applied at resume | `groups::param_collapse_resumes_ramp`; unit test `params::tests::resume_applies_changes_in_order_and_drops_earlier_events` |
| `param_visibility_ignored` | `FromRunStart` acts as `AfterRun` | `params::from_run_start_wakes_in_the_same_block`; unit test `params::tests::run_start_application_takes_frame_zero_changes_that_are_on_time` |
| `suspended_events_delivered` | Store events kept and delivered late | `groups::events_dropped_and_counted`; unit tests `params::tests::resume_applies_changes_in_order_and_drops_earlier_events`, `a_past_due_event_for_an_asleep_instance_is_dropped_at_route_time` |
| `suspended_drop_uncounted` | Store drops not counted | as above |
| `suspended_wake_event_dropped` | Store events at or after `r` dropped | `groups::waking_event_survives`; unit test `resume_applies_changes_in_order_and_drops_earlier_events` |

### Mutants from version 0.2, moved but unchanged

These keep their tests and loom models:
- `merge_feed_order_reversed`, `merge_reset_after_events`,
  `event_edge_uncompensated`, `delay_skip_order_clamp`,
  `drain_bypasses_ring`, and the four `reset_skip_*` mutants, now in
  `runner/events.rs`;
- `retire_push_early`, `ghost_done_early`, `event_ring_detach_nonempty` and
  `event_ring_dropped_on_audio`, still in `runner.rs`.

## 3. Loom models (new)

Each runs with and without `yield_now()` after the last spawn. Run them
with `RUSTFLAGS="--cfg loom" cargo test --lib --release loom_models`.

| Model | Mutant that must fail it |
|---|---|
| `group_slot_reuse` | `group_counters_not_zeroed` |
| `asleep_ghost_release` | `asleep_ghost_done_early` (and `ghost_done_early`, if the release goes through the fade path) |
| `growth_from_scheduled_retired` | `growth_steps_retired_plan` |
| `prefill_scheduled_retired` | `prefill_writes_retired_plan` |

**Assumptions about the compiler.** Two kinds of models depend on how
stage 1 compiles certain graphs.
- **No ghosts.** `growth_from_scheduled_retired` and
  `prefill_scheduled_retired` use graphs that reach no application output.
  They assume that removing such nodes leaves no ghost (as for node X in
  `freeing_returned_plans`), so that the line is referred to only by the
  returned plans.
- **Absorbed ghost.** `asleep_ghost_release` assumes that a member removed
  from between two members becomes a ghost absorbed into the group's
  segment.

If stage 1 differs, the model's own assertions fail first:
`delay_bytes == 0` and `prefilled_lines == 1`.

## 4. Miri

Run under Miri: `cargo +nightly miri test --lib`. The new `unsafe` paths
are covered by these unit tests.

| Path | Unit tests |
|---|---|
| Resume: `with_state`, catch-up, store walk, ring drops | `runner::tests::a_gate_suspends_and_resumes_its_group`, `runner::groups::tests::events_into_a_suspended_member_are_dropped_and_replaced_by_a_reset`, `params::tests::resume_applies_changes_in_order_and_drops_earlier_events`, `shared::edge::tests::catch_up_ends_fades_and_starts_queued_retaps` |
| The gate call and the `FromRunStart` peek | `runner::tests::a_gate_suspends_and_resumes_its_group`, `params::tests::the_peek_finds_exactly_the_on_time_frame_zero_changes` |
| The boundary fill | `runner::tests::a_gate_suspends_and_resumes_its_group` (asserts silence while suspended) |
| Segmented `mix_channel` with the product kernel | `fade::tests::a_product_multiplies_level_then_cross`, `delay::tests::a_product_continues_across_the_wrap`, `shared::edge::tests::*`; stage 3 integration tests under Miri with a reduced length |
| Prefill writes | stage 3 `fresh_line::prefill_adequate_take` (short render under Miri) |
| `Line::written` across growth | `delay::tests::written_counts_frames_and_survives_growth`, `writing_zeros_is_writing_silence` |
| Asleep flags and group slots | `shared::tests::asleep_flags_are_set_cleared_and_reset_by_a_fresh_state`, `group_slots_start_running` |

## 5. Realtime

The counting-allocator test (stage 3) must render, with allocation
counting on, through every new audio path:
- a decision and a suspension;
- suspended runs with boundary lines and application edges;
- a resume with parameter changes, store events and ring events;
- a membership wake;
- an `AtAdoption` growth wait;
- a deferred retap;
- a fill crossfade with a fade-in;
- a prefill;
- a `FromRunStart` peek;
- a `WriteZero` turn.

The only allocation on an audio path is under the mutant
`suspended_state_reset` (`make_state` on the audio thread), which the
allocation test is not run against.

## 6. Version 0.4: inheriting replacements

The runner calls `Node::adopt_from` in `adopt_inherits` (`runner.rs`),
after the edge requests of the adoption and before the plan it replaces
is retired. The older instance is released with `GhostDone`, like a ghost:
the return ring's room of one entry per state slot already covers it.
Every mutant is in `check-cfg` and in `scripts/mutants.sh`.

| Mutant | File | Rule | Test or model that must fail |
|---|---|---|---|
| `inherit_capacity_unchecked` | `compile/mod.rs` | The retire capacity is not checked | `inherit::capacity_is_refused_above_the_reserve` |
| `inherit_fades_not_suppressed` | `compile/mod.rs` | An inheriting node's connections do not continue, and fade | `inherit::an_inheriting_replacement_does_not_fade`, `inherit::a_growing_delay_line_is_continuous` |
| `inherit_hook_skipped` | `runner.rs` | `adopt_from` is not called | `inherit::a_growing_delay_line_is_continuous`, `inherit::the_hook_runs_once_at_the_adoption_frame` |
| `inherit_hook_twice` | `runner.rs` | `adopt_from` is called twice | `inherit::the_hook_runs_once_at_the_adoption_frame` |
| `inherit_hook_early` | `runner.rs` | For an in-block adoption, the hook runs at the chunk start, before the older instance's last frames | `inherit::the_hook_runs_once_at_the_adoption_frame`, `inherit::a_longer_delay_reads_inherited_history` |
| `inherit_state_dropped_on_audio` | `runner.rs` | The older state is dropped on the audio thread | `inherit::the_older_state_is_dropped_on_control`, `alloc::inheriting_replacements_never_allocate_or_free` |
| `inherit_done_early` | `runner.rs` | `GhostDone` before the hook's access to the older state | loom `inherited_state_release` |

**Assumptions about the compiler.** The tests assume, as stage 1 built it,
that an inheriting replacement keeps its connections' slots (so nothing
fades and `fading_connections` is 0), and that `Book::on_ghost_done`
accepts the `GhostDone` of an inheritance source and returns `true`.
`inherit::the_older_state_is_dropped_on_control` also passes if the state
is instead dropped when the last plan holding it returns: either way on
control.

Like `suspended_state_reset`, `inherit_state_dropped_on_audio` frees on an
audio path, on purpose: the allocation test catches it.

## 7. Version 0.5: parameters from the audio thread

The integration tests are in `crates/leyline/tests/audio_params.rs`. Every
mutant is in `check-cfg` and in `scripts/mutants.sh`. Each is a `const` as
above, except `audio_param_one_run_late`, which adds a field to `Audio`
under its `cfg`.

| Mutant | File | Rule | Test or model that must fail |
|---|---|---|---|
| `audio_param_one_run_late` | `audio.rs` | Queued values apply one call late | `audio_params::a_run_start_value_lands_in_its_call`, `audio_params::a_draining_host_matches_its_reference` |
| `audio_param_held_for_plan` | `audio.rs` | A value for a plan not adopted yet is held | `audio_params::a_value_for_a_waiting_plan_is_discarded_not_held` |
| `audio_param_full_silent` | `audio.rs` | A full queue drops the value, with no error and no count | `audio_params::the_queue_holds_its_capacity` |
| `audio_param_no_supersede` | `params.rs` | A later value leaves the earlier ones queued | `audio_params::a_later_value_supersedes`, unit test `audio::tests::supersession_matches_the_rule_applied_at_each_push` |
| `audio_param_offset_at_start` | `params.rs` | An in-run value applies at the call's start | `audio_params::an_in_run_value_lands_at_every_offset` |
| `audio_param_unknown_applied` | `params.rs` | An index past the node's parameters is applied | `audio_params::unknown_names_are_discarded_and_counted` |
| `audio_param_plan_unchecked` | `params.rs` | A value reaches the running plan whatever plan it names | `audio_params::each_plan_takes_only_its_own_values` |
| `carried_param_skipped` | `runner.rs` | Carried values are not applied at adoption | `audio_params::carried_values_reach_kept_inheriting_and_fresh_nodes` |
| `audio_param_before_carried` | `runner.rs` | The adopted plan's queued values apply before its carried values | `audio_params::values_at_one_frame_apply_in_order`, `audio_params::carried_values_reach_kept_inheriting_and_fresh_nodes` |
| `audio_param_to_ghost` | `runner.rs` | A queued value reaches a fading-out instance | `audio_params::a_fading_out_instance_receives_nothing` |
| `audio_param_replayed_at_resume` | `runner.rs` | A resume replays an older change over a newer value | `audio_params::a_suspended_member_keeps_the_newest_value` |
| `audio_param_count_after_frame` | `runner.rs` | Discards are counted after the call's frame is published | loom `audio_param_counters` |
| `carried_param_unchecked` | `control.rs` | A carried value that names nothing is accepted | `audio_params::a_carried_value_that_names_nothing_is_refused` |

**Loom.** `audio_param_counters` reads `Control::status` while two calls
discard and refuse values: a status that shows a call's frame shows its
counts. It relies on the snapshot reading the frame, with Acquire, before
the counters.

**No mutant for the offset check.** A value past the end of its call is
skipped when the queue is loaded. Without that check it would be loaded,
never reached, and counted as discarded all the same.

## 8. Version 0.6: the adoption callback

The integration tests are in `crates/leyline/tests/adoption_hook.rs`. Every
mutant is a `const` in `runner.rs`, in `check-cfg` and in
`scripts/mutants.sh`.

| Mutant | Rule | Test that must fail |
|---|---|---|
| `on_adopt_early` | For an in-block adoption, `on_adopt` runs at the chunk start, before the old plan's last frames | `adoption_hook::it_runs_between_the_old_plan_and_the_new`, `adoption_hook::a_host_transport_matches_a_reference_that_cuts_its_calls` |
| `on_adopt_skipped_at_start` | `on_adopt` is not called for an adoption at the call's first frame | `adoption_hook::it_runs_once_per_adoption_and_never_otherwise`, `adoption_hook::a_host_transport_matches_a_reference_that_cuts_its_calls` |
| `on_adopt_twice` | `on_adopt` is called twice for one adoption | `adoption_hook::it_runs_once_per_adoption_and_never_otherwise` |

**What catches them.** `on_adopt_early` still reports the right plan and
frame, so only the order of the calls, or a host value that a node reads,
shows it. `on_adopt_twice` also fails the debug assertion that a call adopts
at most one plan. `scripts/mutants.sh` builds in release, where the test must
catch it alone.
