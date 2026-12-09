#!/usr/bin/env bash
# Mutation check for leyline's loom models.
#
# 1. The unmutated loom suite must pass.
# 2. Each mutant is compiled in with --cfg leyline_mutant="NAME". At least
#    one of the models listed beside it must then fail. A loom report, a
#    failed assertion and a crash all count. A mutant that passes every
#    listed model "survives", and the script fails.
#
# Usage:   scripts/mutants.sh [NAME ...]      (default: every mutant)
# Env:     LEYLINE_LOOM_TIMEOUT  seconds per cargo invocation (default 3600)
#          LOOM_MAX_PREEMPTIONS  overrides the models' preemption bounds
#
# Each configuration builds into its own target directory, so runs can be
# parallelised across CI jobs by passing different names.
set -euo pipefail
cd "$(dirname "$0")/.."

TIMEOUT="${LEYLINE_LOOM_TIMEOUT:-3600}"
M=loom_models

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
)

mkdir -p target/loom-logs

# build CFG DIR: compiles the library tests under loom.
build() {
  RUSTFLAGS="--cfg loom $1" CARGO_TARGET_DIR="target/loom-$2" \
    cargo test --lib --release --no-run --quiet
}

# run CFG DIR TEST...: runs the named tests exactly.
run() {
  local cfg="$1" dir="$2"
  shift 2
  RUSTFLAGS="--cfg loom $cfg" CARGO_TARGET_DIR="target/loom-$dir" \
    timeout "$TIMEOUT" cargo test --lib --release --quiet -- \
    --exact --test-threads=1 "$@"
}

selected=("$@")
wanted() {
  [[ ${#selected[@]} -eq 0 ]] && return 0
  local s
  for s in "${selected[@]}"; do [[ "$s" == "$1" ]] && return 0; done
  return 1
}

echo "== baseline: every loom model must pass"
build "" baseline
if ! run "" baseline \
  "$M::mailbox" "$M::ring_hand_over" "$M::ownership_word" "$M::device_stop" \
  "$M::freeing_returned_plans" "$M::ghost_outlives_its_plan" \
  "$M::parameter_queue_and_hold_list" "$M::parameter_changes_follow_their_plan" \
  >target/loom-logs/baseline.log 2>&1; then
  echo "FAIL: the unmutated code fails its loom models (see target/loom-logs/baseline.log)"
  exit 1
fi
echo "   ok"

status=0
for entry in "${MUTANTS[@]}"; do
  name="${entry%%:*}"
  wanted "$name" || continue
  IFS=',' read -r -a models <<<"${entry#*:}"
  cfg="--cfg leyline_mutant=\"$name\""
  log="target/loom-logs/$name.log"
  echo "== mutant $name (expected catchers: ${models[*]})"
  if ! build "$cfg" "$name" >"$log" 2>&1; then
    echo "   ERROR: the mutant does not compile (see $log)"
    status=1
    continue
  fi
  caught=""
  for model in "${models[@]}"; do
    set +e
    run "$cfg" "$name" "$model" >>"$log" 2>&1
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
exit $status
