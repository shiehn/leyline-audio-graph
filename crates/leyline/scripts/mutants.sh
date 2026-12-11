#!/usr/bin/env bash
# Mutation checks for leyline, in two sections, each with its own unmutated
# baseline.
#
# 1. LOOM. The unmutated loom suite must pass. Each mutant is compiled in
#    with --cfg loom --cfg leyline_mutant="NAME". At least one of the models
#    listed beside it must then fail. A loom report, a failed assertion and a
#    crash all count.
# 2. BEHAVIOUR. Every listed test must pass unmutated. Each mutant is
#    compiled in with --cfg leyline_mutant="NAME" into its own target
#    directory, then each listed test runs on its own:
#    - FILE::TEST is an integration test, run with
#      `cargo test --release --test FILE -- --exact TEST`;
#    - lib::PATH is a unit test of the library, run with
#      `cargo test --release --lib -- --exact PATH`.
#    At least one of them must fail.
#
# A mutant that fails none of its listed models or tests "survives", and the
# script fails. So does a mutant that does not compile.
#
# Usage:   scripts/mutants.sh [NAME ...]      (default: every mutant)
# Env:     LEYLINE_MUTANTS        "loom", "behaviour" or "all" (default)
#          LEYLINE_LOOM_TIMEOUT   seconds per cargo invocation (default 3600)
#          LOOM_MAX_PREEMPTIONS   overrides the models' preemption bounds
#
# Each configuration builds into its own target directory, so runs can be
# parallelised across CI jobs by passing different names. It runs under
# bash on Linux and macOS and under Git Bash on Windows. Without a POSIX
# `timeout`, runs are not time-limited.
set -euo pipefail
cd "$(dirname "$0")/.."

TIMEOUT="${LEYLINE_LOOM_TIMEOUT:-3600}"
SECTION="${LEYLINE_MUTANTS:-all}"
M=loom_models

if timeout --version >/dev/null 2>&1; then
  limit() { timeout "$TIMEOUT" "$@"; }
else
  limit() { "$@"; }
fi

# ===== loom =====

# NAME:model,model,...
MUTANTS=(
  "mailbox_publish_relaxed:$M::mailbox"
  "mailbox_take_relaxed:$M::mailbox"
  "mailbox_take_not_atomic:$M::mailbox"
  "ring_publish_before_write:$M::ring_hand_over,$M::parameter_queue_and_hold_list"
  "ring_consume_relaxed:$M::ring_hand_over,$M::parameter_queue_and_hold_list"
  "owner_take_relaxed:$M::ownership_word,$M::device_stop"
  "owner_release_early:$M::ownership_word,$M::device_stop"
  "owner_skip_check:$M::ownership_word,$M::device_stop"
  "retire_push_early:$M::freeing_returned_plans"
  "free_before_pop:$M::freeing_returned_plans"
  "drop_state_on_retire:$M::freeing_returned_plans,$M::ghost_outlives_its_plan"
  "ghost_done_early:$M::ghost_outlives_its_plan,$M::asleep_ghost_release"
  "hold_skip_incarnation:$M::parameter_queue_and_hold_list"
  "send_credit_early:$M::message_ring_with_credits"
  "event_slot_init_while_referenced:$M::event_slot_reuse"
  "event_ring_attach_relaxed:$M::ring_attach_and_detach"
  # ----- new in 0.3 -----
  "group_counters_not_zeroed:$M::group_slot_reuse"
  "asleep_ghost_done_early:$M::asleep_ghost_release"
  "growth_steps_retired_plan:$M::growth_from_scheduled_retired"
  "prefill_writes_retired_plan:$M::prefill_scheduled_retired"
  # ----- new in 0.4 -----
  "inherit_done_early:$M::inherited_state_release"
  # ----- new in 0.5 -----
  "audio_param_count_after_frame:$M::audio_param_counters"
)

LOOM_MODELS=(
  "$M::mailbox" "$M::ring_hand_over" "$M::ownership_word" "$M::device_stop"
  "$M::freeing_returned_plans" "$M::ghost_outlives_its_plan"
  "$M::parameter_queue_and_hold_list" "$M::parameter_changes_follow_their_plan"
  "$M::message_ring_with_credits" "$M::sends_follow_their_plan"
  "$M::event_slot_reuse" "$M::ring_attach_and_detach"
  "$M::group_slot_reuse" "$M::asleep_ghost_release"
  "$M::growth_from_scheduled_retired" "$M::prefill_scheduled_retired"
  "$M::inherited_state_release" "$M::audio_param_counters"
)

# ===== behaviour =====

R="reference::delivery_matches_the_reference_model_whatever_the_block_cuts"
RA="reference::delivery_with_alignment_matches_the_reference_model"
RG="reference::groups_match_the_reference_model_whatever_the_cuts"
RE="reference::group_events_match_the_reference_model_whatever_the_cuts"
LATE="events::late_and_deferred_items_are_flagged_and_counted_apart,params::a_late_change_is_delivered_flagged_and_counted,params::changes_beyond_the_room_are_deferred_not_late"

# Unit tests of the library, as lib::PATH.
LAT="lib::compile::latency::tests"
GRP="lib::compile::groups::tests"
CMP="lib::compile::tests"
PRM="lib::params::tests"

# NAME:test,test,...   (FILE::TEST or lib::PATH)
BEHAVIOUR=(
  "heard_uses_running_lead_at_send:sends::heard_sends_convert_with_the_lead_of_the_plan_running_at_delivery"
  "heard_ignores_lead:sends::heard_sends_reach_a_node_at_the_heard_frame_minus_its_lead"
  "lead_ignores_fixed_latency:sends::a_fixed_latency_sets_the_lead"
  "unreachable_lead_nonzero:sends::a_node_that_reaches_no_output_has_no_lead,$R"
  "now_plus_ignores_offset:sends::now_and_now_plus_count_from_the_next_block,params::changes_use_every_kind_of_time"
  "merge_feed_order_reversed:events::inputs_merge_by_frame_then_resets_then_feed_order,$R"
  "merge_reset_after_events:events::inputs_merge_by_frame_then_resets_then_feed_order"
  "event_edge_uncompensated:events::an_event_connection_is_delayed_like_audio,$R"
  "delay_skip_order_clamp:events::one_connection_keeps_its_order_when_its_delay_shrinks"
  "drain_bypasses_ring:events::a_draining_connection_keeps_its_order"
  "late_dropped:$LATE"
  "late_unflagged:$LATE"
  "late_uncounted:$LATE"
  "deferred_flagged_late:$LATE"
  "deferred_uncounted:$LATE"
  "retract_ignores_from:retract::a_retraction_takes_back_one_node_from_a_frame_on"
  "retract_counts_as_loss:retract::a_retraction_takes_back_one_node_from_a_frame_on"
  "retract_before_earlier_send:retract::a_retraction_keeps_its_order_with_sends"
  "send_skip_incarnation:sends::a_send_never_reaches_a_later_instance_in_the_same_place"
  "send_to_ghost:sends::a_send_to_a_node_that_became_a_ghost_is_dropped_and_counted"
  "reset_skip_connection_removed:resets::a_removed_connection_cuts_its_items_and_resets_its_destination,resets::a_removed_control_feed_resets_its_input_and_no_change_resets_nothing"
  "reset_skip_source_replaced:resets::a_replaced_source_resets_its_destination"
  "reset_skip_reorder:resets::reordered_feeds_reset_their_input"
  "reset_skip_leaving:resets::a_removed_node_is_told_it_is_leaving,resets::an_incompatible_replacement_tells_only_the_old_instance"
  "seek_unconverted:resets::a_heard_seek_reaches_each_node_at_its_lead"
  "ramp_frames_dropped:params::steps_and_ramps_keep_their_target_and_length"
  "push_order_unchecked:events::refused_pushes_are_counted_and_never_delivered"
  "push_refusal_uncounted:events::refused_pushes_are_counted_and_never_delivered"
  "delay_full_unchecked:events::a_full_delay_ring_refuses_the_push_and_counts_it"
  "event_cycle_unchecked:caps::event_descriptions_over_their_caps_are_refused_and_change_nothing"
  "event_cap_unchecked:caps::event_descriptions_over_their_caps_are_refused_and_change_nothing"
  "event_ring_cap_unchecked:caps::event_delays_over_their_caps_are_refused"
  "event_ring_detach_nonempty:events::a_ring_is_detached_only_once_empty"
  "event_ring_dropped_on_audio:alloc::event_delivery_never_allocates_or_frees_on_the_audio_thread"

  # ----- 0.3, compile side (stage 1) -----
  "connect_default_unaligned:lib::desc::tests::options_default_to_aligned_and_fading,$CMP::delays_align_paths,align::default_connections_are_aligned"
  "unaligned_input_delayed:$LAT::an_unaligned_connection_is_not_delayed,align::an_unaligned_input_is_not_delayed"
  "unaligned_raises_arrival:$LAT::an_inherited_unaligned_input_does_not_raise_arrival,$LAT::all_unaligned_inputs_arrive_at_zero,align::all_unaligned_inputs_arrive_at_zero"
  "unaligned_conn_raises_arrival:$LAT::an_unaligned_connection_is_not_delayed,$RA"
  "unaligned_event_input_delayed:$LAT::an_unaligned_event_connection_is_not_delayed,groups::events_dropped_and_counted,$RA"
  "unaligned_output_counts_total:$LAT::an_unaligned_output_is_outside_the_total,align::an_unaligned_output_is_outside_the_total"
  "unaligned_lead_from_arrival:$LAT::all_unaligned_inputs_arrive_at_zero,$LAT::an_ambiguous_lead_takes_the_largest_path,align::an_ambiguous_lead_takes_the_largest_path,$RA"
  "ambiguous_lead_min:$LAT::an_ambiguous_lead_takes_the_largest_path,align::an_ambiguous_lead_takes_the_largest_path,$RA"
  "align_switch_keeps_tap:$CMP::an_alignment_switch_retaps,align::switching_back_to_unaligned_crossfades"
  "group_gate_member_allowed:$GRP::a_gate_in_any_group_is_refused,$CMP::group_descriptions_are_checked,groups::group_refusals"
  "group_member_twice_allowed:$GRP::a_node_in_two_groups_is_refused,groups::group_refusals"
  "group_convexity_unchecked:$GRP::a_path_that_leaves_and_reenters_is_refused,$GRP::a_path_through_the_gate_is_not_convex,groups::group_refusals"
  "description_order_unchecked:$CMP::description_order_is_checked,$GRP::description_order_and_contiguity,order::out_of_order_is_refused"
  "description_order_ignored:$CMP::description_order_runs_in_description_order,order::runs_follow_description_order"
  "description_ghost_cut_unreported:$CMP::a_ghost_edge_against_description_order_is_cut_and_reported,order::a_ghost_edge_against_description_order_is_cut_and_reported"
  "first_plan_fades:$CMP::the_first_plan_may_start_at_full_level,fades::the_first_plan_may_start_at_full_level"
  "replace_uses_insert_fade:$CMP::a_replacement_fades_by_fade_on_replace,fades::a_replacement_fades_by_fade_on_replace"
  "source_fade_bound_short:$CMP::source_fades_carry_the_tap_and_live_longer,fades::source_fade_lengthens_ghost_life"
  "fresh_line_ignored:$CMP::fresh_reads_are_chosen_per_edge,$CMP::fresh_lines_of_kept_sources_are_prefilled,fresh_line::direct_until_filled_sample_by_sample"
  "fresh_fading_in_direct:$CMP::fresh_reads_are_chosen_per_edge,fresh_line::direct_unless_fading_in_per_edge"
  "fresh_unfaded_silent:$CMP::fresh_reads_are_chosen_per_edge,fresh_line::direct_unless_fading_in_per_edge"
  "growth_shortfall_not_refused:$CMP::a_certain_growth_shortfall_is_refused_under_at_adoption,tap_crossing::growth_too_slow_is_refused"
  "busy_refuse_unchecked:$CMP::a_busy_retap_is_refused_only_when_asked,tap_crossing::busy_refuse_refuses"
  "busy_retap_splits:tap_crossing::deferred_retap_at_exact_frame,tap_crossing::busy_refuse_refuses,alloc::delay_line_paths_never_allocate_or_free"

  # ----- 0.3, runtime (stage 2) -----
  "gate_decides_per_block:groups::decisions_at_every_run_start,groups::decisions_on_the_grid"
  "gate_reads_param_early:groups::wake_param_after_run_resumes_one_run_later,params::from_run_start_wakes_in_the_same_block"
  "gate_grid_unsplit:groups::decisions_on_the_grid,$RG"
  "split_run_not_redecided:groups::plan_adopted_inside_a_block"
  "groupless_suspendable:groups::groupless_default_is_unchanged"
  "suspended_member_processed:groups::zero_member_visits_when_suspended,groups::boundary_silence_and_frozen_line"
  "suspended_walks_members:groups::zero_member_visits_when_suspended"
  "suspended_boundary_stale:groups::boundary_silence_and_frozen_line"
  "suspended_boundary_line_unwritten:groups::silence_into_a_shared_line"
  "suspended_state_reset:groups::state_frozen_across_suspension"
  "resume_not_told:groups::resume_frames_and_since"
  "resume_frames_from_adoption:groups::resume_frames_and_since"
  "asleep_edge_not_caught_up:groups::catch_up_of_a_fading_in_edge"
  "suspended_param_dropped:groups::param_collapse_resumes_ramp,$PRM::resume_applies_changes_in_order_and_drops_earlier_events,$RG"
  "suspended_events_delivered:groups::events_dropped_and_counted,$PRM::resume_applies_changes_in_order_and_drops_earlier_events,$PRM::a_past_due_event_for_an_asleep_instance_is_dropped_at_route_time,$RE"
  "suspended_reset_missing:groups::suspended_reset_on_fed_inputs,groups::param_collapse_resumes_ramp,$RE"
  "suspended_drop_uncounted:groups::events_dropped_and_counted,$PRM::resume_applies_changes_in_order_and_drops_earlier_events,$RE"
  "suspended_wake_event_dropped:groups::waking_event_survives,$PRM::resume_applies_changes_in_order_and_drops_earlier_events"
  "suspended_runs_uncounted:groups::counters,groups::zero_member_visits_when_suspended"
  "skipped_frames_uncounted:groups::counters,groups::zero_member_visits_when_suspended"
  "asleep_ghost_fades:groups::replaced_while_asleep_released_at_once"
  "left_member_stays_asleep:groups::member_leaves_while_suspended"
  "membership_change_keeps_suspended:groups::joining_node_plays_on_without_gap"
  "edit_wake_skips_resume:groups::joining_node_plays_on_without_gap,groups::resume_frames_and_since"
  "edit_wake_uncounted:groups::joining_node_plays_on_without_gap"
  "growth_starts_at_adoption:tap_crossing::growth_runs_ahead_of_adoption"
  "adopt_before_growth:tap_crossing::growth_runs_ahead_of_adoption,tap_crossing::late_adoption_counted,adoption::adopted_at_after_a_growth_wait"
  "growth_wait_uncounted:tap_crossing::late_adoption_counted,adoption::adopted_at_after_a_growth_wait"
  "busy_retap_cuts_fade:tap_crossing::deferred_retap_at_exact_frame"
  "deferred_retap_at_run_start:tap_crossing::deferred_retap_at_exact_frame"
  "retap_deferral_uncounted:tap_crossing::deferred_retap_at_exact_frame"
  "adopted_at_scheduled_frame:adoption::adopted_at_is_the_first_run_frame"
  "param_visibility_ignored:params::from_run_start_wakes_in_the_same_block,params::param_lag_after_run,$PRM::run_start_application_takes_frame_zero_changes_that_are_on_time"
  "param_applied_after_gate:params::from_run_start_wakes_in_the_same_block"
  "param_start_not_delivered:params::param_events_identical_in_both_modes"
  "fill_crossfade_off_by_one:fresh_line::direct_until_filled_sample_by_sample"
  "fill_direct_reads_line:fresh_line::direct_until_filled_sample_by_sample"
  "prefill_unwritten:fresh_line::prefill_adequate_take,fresh_line::retap_from_zero_under_each_fresh_line"
  "prefill_short_uncounted:fresh_line::prefill_short_take_counted"
  "source_fade_at_read:fades::source_fade_arrives_tap_later"
  "mix_first_adds:summation::lone_negative_zero_kept"
  "param_event_splits_run:summation::events_and_params_do_not_split_runs"
  "param_visible_same_run:params::param_lag_after_run"
  "silent_turn_ignored:silent_turn::waiting_edge_takes_a_zero_turn"
  "silent_turn_negative_zero:silent_turn::waiting_edge_takes_a_zero_turn"
  "silent_turn_gone_takes_turn:silent_turn::gone_edge_takes_no_turn"
  "edit_events_return_before_clear:lib::runner::tests::a_plan_without_event_inputs_still_cuts_the_dropped_rings,lib::runner::tests::the_early_return_of_edit_events_changes_nothing"
  "adopt_walk_skips_last:$PRM::the_live_walk_matches_the_walk_over_the_capacity,$PRM::an_adoption_drops_every_gone_entry_of_a_full_table,$PRM::a_release_during_the_walk_keeps_it_going"

  # ----- 0.4, inheriting replacements -----
  "inherit_capacity_unchecked:inherit::capacity_is_refused_above_the_reserve"
  "inherit_hook_skipped:inherit::a_growing_delay_line_is_continuous,inherit::the_hook_runs_once_at_the_adoption_frame"
  "inherit_hook_twice:inherit::the_hook_runs_once_at_the_adoption_frame"
  "inherit_hook_early:inherit::the_hook_runs_once_at_the_adoption_frame,inherit::a_longer_delay_reads_inherited_history"
  "inherit_state_dropped_on_audio:inherit::the_older_state_is_dropped_on_control,alloc::inheriting_replacements_never_allocate_or_free"
  "inherit_fades_not_suppressed:inherit::an_inheriting_replacement_does_not_fade,inherit::a_growing_delay_line_is_continuous"

  # ----- 0.5, parameters from the audio thread -----
  "audio_param_one_run_late:audio_params::a_run_start_value_lands_in_its_call,audio_params::a_draining_host_matches_its_reference"
  "carried_param_skipped:audio_params::carried_values_reach_kept_inheriting_and_fresh_nodes"
  "audio_param_offset_at_start:audio_params::an_in_run_value_lands_at_every_offset"
  "audio_param_held_for_plan:audio_params::a_value_for_a_waiting_plan_is_discarded_not_held"
  "audio_param_full_silent:audio_params::the_queue_holds_its_capacity"
  "audio_param_before_carried:audio_params::values_at_one_frame_apply_in_order,audio_params::carried_values_reach_kept_inheriting_and_fresh_nodes"
  "audio_param_no_supersede:audio_params::a_later_value_supersedes,lib::audio::tests::supersession_matches_the_rule_applied_at_each_push"
  "audio_param_unknown_applied:audio_params::unknown_names_are_discarded_and_counted"
  "audio_param_to_ghost:audio_params::a_fading_out_instance_receives_nothing"
  "audio_param_plan_unchecked:audio_params::each_plan_takes_only_its_own_values"
  "audio_param_replayed_at_resume:audio_params::a_suspended_member_keeps_the_newest_value"
  "carried_param_unchecked:audio_params::a_carried_value_that_names_nothing_is_refused"

  # ----- 0.6, the adoption callback -----
  "on_adopt_early:adoption_hook::it_runs_between_the_old_plan_and_the_new,adoption_hook::a_host_transport_matches_a_reference_that_cuts_its_calls"
  "on_adopt_skipped_at_start:adoption_hook::it_runs_once_per_adoption_and_never_otherwise,adoption_hook::a_host_transport_matches_a_reference_that_cuts_its_calls"
  "on_adopt_twice:adoption_hook::it_runs_once_per_adoption_and_never_otherwise"
)

selected=("$@")
wanted() {
  [[ ${#selected[@]} -eq 0 ]] && return 0
  local s
  for s in "${selected[@]}"; do
    if [[ "$s" == "$1" ]]; then return 0; fi
  done
  return 1
}

status=0

# ----- loom -----

# lbuild CFG DIR: compiles the library tests under loom.
lbuild() {
  env RUSTFLAGS="--cfg loom $1" CARGO_TARGET_DIR="target/loom-$2" \
    cargo test --lib --release --no-run --quiet
}

# lrun CFG DIR TEST...: runs the named tests exactly.
lrun() {
  local cfg="$1" dir="$2"
  shift 2
  limit env RUSTFLAGS="--cfg loom $cfg" CARGO_TARGET_DIR="target/loom-$dir" \
    cargo test --lib --release --quiet -- --exact --test-threads=1 "$@"
}

if [[ "$SECTION" != behaviour ]]; then
  mkdir -p target/loom-logs
  echo "== loom baseline: every loom model must pass"
  lbuild "" baseline
  if ! lrun "" baseline "${LOOM_MODELS[@]}" >target/loom-logs/baseline.log 2>&1; then
    echo "FAIL: the unmutated code fails its loom models (see target/loom-logs/baseline.log)"
    exit 1
  fi
  echo "   ok"

  for entry in "${MUTANTS[@]}"; do
    name="${entry%%:*}"
    wanted "$name" || continue
    IFS=',' read -r -a models <<<"${entry#*:}"
    cfg="--cfg leyline_mutant=\"$name\""
    log="target/loom-logs/$name.log"
    echo "== loom mutant $name (expected catchers: ${models[*]})"
    if ! lbuild "$cfg" "$name" >"$log" 2>&1; then
      echo "   ERROR: the mutant does not compile (see $log)"
      status=1
      continue
    fi
    caught=""
    for model in "${models[@]}"; do
      set +e
      lrun "$cfg" "$name" "$model" >>"$log" 2>&1
      code=$?
      set -e
      if [[ $code -eq 124 ]]; then
        echo "   timeout in $model (inconclusive)"
      elif [[ $code -ne 0 ]]; then
        caught="$model"
        break
      fi
    done
    if [[ -n "$caught" ]]; then
      echo "   caught by $caught"
    else
      echo "   SURVIVED (see $log)"
      status=1
    fi
  done
fi

# ----- behaviour -----

# bbuild FLAGS DIR FILE...: builds the named integration tests, and the
# library's unit tests when FILE is "lib".
bbuild() {
  local flags="$1" dir="$2"
  shift 2
  local args=() f lib=""
  for f in "$@"; do
    if [[ "$f" == lib ]]; then
      lib=1
    else
      args+=(--test "$f")
    fi
  done
  if [[ -n "$lib" ]]; then args+=(--lib); fi
  env RUSTFLAGS="$flags" CARGO_TARGET_DIR="target/mutant-$dir" \
    cargo test --release --no-run --quiet "${args[@]}"
}

# brun FLAGS DIR FILE TEST: runs one test exactly: an integration test of
# FILE, or a unit test of the library when FILE is "lib".
brun() {
  local target=(--test "$3")
  if [[ "$3" == lib ]]; then target=(--lib); fi
  limit env RUSTFLAGS="$1" CARGO_TARGET_DIR="target/mutant-$2" \
    cargo test --release --quiet "${target[@]}" -- --exact "$4"
}

# files_of TEST...: prints the distinct test files, one per line.
files_of() {
  local seen=() t f u dup
  for t in "$@"; do
    f="${t%%::*}"
    dup=""
    for u in "${seen[@]+"${seen[@]}"}"; do
      if [[ "$u" == "$f" ]]; then dup=1; fi
    done
    if [[ -z "$dup" ]]; then
      seen+=("$f")
      echo "$f"
    fi
  done
}

if [[ "$SECTION" != loom ]]; then
  mkdir -p target/mutant-logs
  all_tests=()
  for entry in "${BEHAVIOUR[@]}"; do
    IFS=',' read -r -a ts <<<"${entry#*:}"
    for t in "${ts[@]}"; do
      dup=""
      for u in "${all_tests[@]+"${all_tests[@]}"}"; do
        if [[ "$u" == "$t" ]]; then dup=1; fi
      done
      if [[ -z "$dup" ]]; then all_tests+=("$t"); fi
    done
  done

  echo "== behaviour baseline: every listed test must pass"
  blog=target/mutant-logs/baseline.log
  : >"$blog"
  base_files=()
  while IFS= read -r f; do base_files+=("$f"); done < <(files_of "${all_tests[@]}")
  if ! bbuild "" baseline "${base_files[@]}" >>"$blog" 2>&1; then
    echo "FAIL: the unmutated tests do not compile (see $blog)"
    exit 1
  fi
  for t in "${all_tests[@]}"; do
    out="$(brun "" baseline "${t%%::*}" "${t#*::}" 2>&1)" || {
      echo "$out" >>"$blog"
      echo "FAIL: the unmutated code fails $t (see $blog)"
      exit 1
    }
    echo "$out" >>"$blog"
    if ! grep -q "1 passed" <<<"$out"; then
      echo "FAIL: $t did not run exactly one test (see $blog)"
      exit 1
    fi
  done
  echo "   ok"

  for entry in "${BEHAVIOUR[@]}"; do
    name="${entry%%:*}"
    wanted "$name" || continue
    IFS=',' read -r -a ts <<<"${entry#*:}"
    flags="--cfg leyline_mutant=\"$name\""
    log="target/mutant-logs/$name.log"
    files=()
    while IFS= read -r f; do files+=("$f"); done < <(files_of "${ts[@]}")
    echo "== behaviour mutant $name (expected catchers: ${ts[*]})"
    if ! bbuild "$flags" "$name" "${files[@]}" >"$log" 2>&1; then
      echo "   ERROR: the mutant does not compile (see $log)"
      status=1
      continue
    fi
    caught=""
    for t in "${ts[@]}"; do
      set +e
      brun "$flags" "$name" "${t%%::*}" "${t#*::}" >>"$log" 2>&1
      code=$?
      set -e
      if [[ $code -eq 124 ]]; then
        echo "   timeout in $t (inconclusive)"
      elif [[ $code -ne 0 ]]; then
        caught="$t"
        break
      fi
    done
    if [[ -n "$caught" ]]; then
      echo "   caught by $caught"
    else
      echo "   SURVIVED (see $log)"
      status=1
    fi
  done
fi

exit $status
