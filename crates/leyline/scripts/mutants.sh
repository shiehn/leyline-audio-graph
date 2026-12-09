#!/usr/bin/env bash
# Mutation checks for leyline, in two sections, each with its own unmutated
# baseline.
#
# 1. LOOM. The unmutated loom suite must pass. Each mutant is compiled in
#    with --cfg loom --cfg leyline_mutant="NAME". At least one of the models
#    listed beside it must then fail. A loom report, a failed assertion and a
#    crash all count.
# 2. BEHAVIOUR. Every listed integration test must pass unmutated. Each
#    mutant is compiled in with --cfg leyline_mutant="NAME" into its own
#    target directory, then each listed test runs with
#    `cargo test --release --test FILE -- --exact TEST`. At least one of
#    them must fail.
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
  "ghost_done_early:$M::ghost_outlives_its_plan"
  "hold_skip_incarnation:$M::parameter_queue_and_hold_list"
  "send_credit_early:$M::message_ring_with_credits"
  "event_slot_init_while_referenced:$M::event_slot_reuse"
  "event_ring_attach_relaxed:$M::ring_attach_and_detach"
)

LOOM_MODELS=(
  "$M::mailbox" "$M::ring_hand_over" "$M::ownership_word" "$M::device_stop"
  "$M::freeing_returned_plans" "$M::ghost_outlives_its_plan"
  "$M::parameter_queue_and_hold_list" "$M::parameter_changes_follow_their_plan"
  "$M::message_ring_with_credits" "$M::sends_follow_their_plan"
  "$M::event_slot_reuse" "$M::ring_attach_and_detach"
)

# ===== behaviour =====

R="reference::delivery_matches_the_reference_model_whatever_the_block_cuts"
LATE="events::late_and_deferred_items_are_flagged_and_counted_apart,params::a_late_change_is_delivered_flagged_and_counted,params::changes_beyond_the_room_are_deferred_not_late"

# NAME:test_file::test_name,...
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

# bbuild FLAGS DIR FILE...: builds the named integration tests.
bbuild() {
  local flags="$1" dir="$2"
  shift 2
  local args=() f
  for f in "$@"; do args+=(--test "$f"); done
  env RUSTFLAGS="$flags" CARGO_TARGET_DIR="target/mutant-$dir" \
    cargo test --release --no-run --quiet "${args[@]}"
}

# brun FLAGS DIR FILE TEST: runs one integration test exactly.
brun() {
  limit env RUSTFLAGS="$1" CARGO_TARGET_DIR="target/mutant-$2" \
    cargo test --release --quiet --test "$3" -- --exact "$4"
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
