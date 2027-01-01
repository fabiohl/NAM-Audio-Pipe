#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# dynamic-audit.sh — Out-of-band Miri, ASan, TSan and Fuzz dynamic audit. Classe D.
# Uso: utils/dynamic-audit.sh [--only <fase[,…]>] [--fuzz-seconds <n>]
# Orçamento: 270  # +25: sequential Miri seeds (no torn output), continue-on-failure across phases, ignored-count notes, tsan timeout
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -eEuo pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh

FUZZ_SECONDS=30
ONLY_CSV=""
ALL_PHASES=(miri asan tsan fuzz)
SELECTED=()

is_valid_phase() { case "$1" in miri|asan|tsan|fuzz) return 0 ;; *) return 1 ;; esac; }
has_phase() { local p; for p in "${SELECTED[@]}"; do [ "$p" = "$1" ] && return 0; done; return 1; }
usage() {
  printf '%s\n' "Usage: utils/dynamic-audit.sh [--only <phase[,...]>] [--fuzz-seconds <n>]" \
    "  --only <csv>        Run only selected phases (miri,asan,tsan,fuzz); sets scope=partial" \
    "  --fuzz-seconds <n>  LibFuzzer budget per target in seconds (integer >= 1; default: 30)" \
    "  -h, --help          Show this help message and exit"
}

while [ $# -gt 0 ]; do
  case "$1" in
    -h|--help) usage; help_exit ;;
    --only)
      [ $# -ge 2 ] && [ -n "$2" ] || usage_fail "dynamic-audit.sh: --only requires a phase list"
      ONLY_CSV="$2"; SCOPE=partial; shift 2 ;;
    --fuzz-seconds)
      [ $# -ge 2 ] && [[ "$2" =~ ^[1-9][0-9]*$ ]] || usage_fail "dynamic-audit.sh: --fuzz-seconds requires an integer >= 1"
      FUZZ_SECONDS="$2"; shift 2 ;;
    *) usage_fail "dynamic-audit.sh: unrecognized argument '$1'" ;;
  esac
done

if [ -n "$ONLY_CSV" ]; then
  [[ "$ONLY_CSV" != *, ]] && [[ "$ONLY_CSV" != ,* ]] && [[ "$ONLY_CSV" != *,,* ]] \
    || usage_fail "dynamic-audit.sh: empty phase name in --only '$ONLY_CSV'"
  IFS=',' read -r -a _req <<< "$ONLY_CSV"
  for _p in "${_req[@]}"; do
    is_valid_phase "$_p" || usage_fail "dynamic-audit.sh: invalid phase '$_p' (expected: miri,asan,tsan,fuzz)"
    has_phase "$_p" || SELECTED+=("$_p")
  done
else
  SELECTED=("${ALL_PHASES[@]}")
fi

lib_init
trap 'trap_fail $?' ERR

OS_NAME="$(uname -s)"
HOST_ARCH="$(uname -m)"
ARCH_FLAGS=""
[ "$HOST_ARCH" = "x86_64" ] && ARCH_FLAGS="-Ctarget-cpu=x86-64-v3"
SYM_BIN="$(command -v llvm-symbolizer || command -v llvm-symbolizer-22 || command -v llvm-symbolizer-21 || command -v llvm-symbolizer-20 || command -v llvm-symbolizer-19 || command -v llvm-symbolizer-18 || true)"

fail_closed() {
  local rc="$1" label="$2" msg="${3:-}"
  FAILS+=("$label")
  emit "PHASE: $label FAIL rc=$rc${msg:+ ($msg)}"
  finish || true
  exit "$rc"
}

record_fail() {
  local rc="$1" label="$2" msg="${3:-}"
  FAILS+=("$label")
  emit "PHASE: $label FAIL rc=$rc${msg:+ ($msg)}"
}

note_ignored_tests() {
  local clean ign
  clean="$(sed -E 's/\x1b\[[0-9;]*[A-Za-z]//g' "$1" 2>/dev/null || true)"
  ign="$(grep -oE '[1-9][0-9]* ignored' <<<"$clean" | awk '{s += $1} END {print s + 0}' || true)"
  if [ "${ign:-0}" -gt 0 ]; then
    gap "${2}:ignored_${ign}"
    emit "PHASE: $2 GAP ignored_tests=$ign log=$1"
    return 1
  fi
  return 0
}

run_logged_phase() {
  local label="$1" min_tests="$2" log="$LOG_DIR/dynamic-audit-${1}.log" pst rc trc
  shift 2
  PHASE_NAME="$label"; CUR_LOG="$log"; emit "PHASE: $label"
  set +e; trap - ERR
  "$@" 2>&1 | tee "$log"; pst=("${PIPESTATUS[@]}"); rc=${pst[0]}; trc=${pst[1]}
  set -e; trap 'trap_fail $?' ERR
  [ "$trc" -eq 0 ] || fail_closed "$trc" "log-$label" "tee failed log=$log"
  if [ "$rc" -ne 0 ]; then
    record_fail "$rc" "$label" "log=$log"
    return 1
  fi
  if [ "$min_tests" -gt 0 ] && ! assert_ran_tests "$log" "$min_tests"; then
    record_fail 1 "$label" "log=$log (expected >= $min_tests passed tests)"
    return 1
  fi
  if [ "$min_tests" -gt 0 ]; then note_ignored_tests "$log" "$label" || return 0; fi
  emit "PHASE: $label PASS log=$log"
}

run_miri_seeds() {
  local label="$1" min="$2" base="$3" count="$4"; shift 4
  local log="$LOG_DIR/dynamic-audit-${label}.log" seed seed_log pst rc trc failed=0
  PHASE_NAME="$label"; CUR_LOG="$log"; : > "$log" || fail_closed 1 "log-$label" "cannot create $log"
  emit "PHASE: $label"
  for ((seed = 0; seed < count; seed++)); do
    seed_log="$(mktemp "${TMPDIR:-/tmp}/nam-miri-seed.XXXXXX")" || fail_closed 1 "log-$label" "mktemp failed"
    printf '=== miri seed %d ===\n' "$seed" >> "$log" || { rm -f "$seed_log"; fail_closed 1 "log-$label" "log write failed"; }
    set +e; trap - ERR
    env MIRIFLAGS="$base -Zmiri-seed=$seed" CARGO_BUILD_WARNINGS=allow \
      cargo +nightly miri test "$@" -- --quiet 2>&1 | tee "$seed_log"
    pst=("${PIPESTATUS[@]}"); rc=${pst[0]}; trc=${pst[1]}
    set -e; trap 'trap_fail $?' ERR
    cat "$seed_log" >> "$log" || { rm -f "$seed_log"; fail_closed 1 "log-$label" "log append failed"; }
    if [ "$trc" -ne 0 ]; then rm -f "$seed_log"; fail_closed "$trc" "log-$label" "tee failed log=$log"; fi
    if [ "$rc" -ne 0 ] || ! assert_ran_tests "$seed_log" "$min"; then
      echo "  Seed $seed FAILED (rc=$rc)" >&2
      failed=1
    fi
    rm -f "$seed_log"
    [ "$failed" -eq 0 ] || break
  done
  if [ "$failed" -ne 0 ]; then
    record_fail 1 "$label" "log=$log (seed=$seed failed or < $min passed tests)"
    return 1
  fi
  note_ignored_tests "$log" "$label" || return 0
  emit "PHASE: $label PASS log=$log"
}

run_miri_target() {
  local label="$1" min="$2" extra="$3"
  shift 3
  local base="-Zmiri-disable-isolation -Zmiri-strict-provenance"
  if [[ "$extra" == seeds:* ]]; then
    run_miri_seeds "$label" "$min" "$base" "${extra#seeds:}" "$@"
    return $?
  fi
  run_logged_phase "$label" "$min" env \
    MIRIFLAGS="${base}${extra:+ $extra}" \
    CARGO_BUILD_WARNINGS=allow \
    cargo +nightly miri test "$@" -- --quiet
}

phase_miri() {
  PHASE_NAME="miri-preflight"
  require_nightly miri rust-src || { record_fail $? "miri-preflight" "missing nightly/miri/rust-src"; return 0; }
  export CARGO_TARGET_DIR="$PWD/target/dynamic-audit/miri"
  run_logged_phase "miri-setup" 0 env CARGO_BUILD_WARNINGS=allow cargo +nightly miri setup || return 0

  # Strict leak checking (no -Zmiri-ignore-leaks anywhere in NAM-Audio-Pipe).
  # Excluded due to Miri limitations (covered by ASan/TSan):
  #   bridge::tests (madvise MADV_DONTFORK), rt_log_ring (Command::output),
  #   stream_status (>5m interpreter time), output_pw_test (pipewire::init FFI).
  # Sequential -Zmiri-seed runs avoid interleaved parallel output in logs.
  run_miri_target "miri-pool"        13 "seeds:8"             --locked --lib recording::pool::pool_test || true
  run_miri_target "miri-bridge"      1  "seeds:8"             --locked --lib standalone::pw_host::pw_host_test || true
  run_miri_target "miri-aliasing"    4  "seeds:8"             --locked --test aliasing_harness || true
  run_miri_target "miri-aliasing-tb" 4  "-Zmiri-tree-borrows" --locked --test aliasing_harness || true
  run_miri_target "miri-trigger"     7  ""                    --locked --lib standalone::pw_host::trigger::tests || true
  run_miri_target "miri-rt-panic"    7  ""                    --locked --lib standalone::pw_host::rt_panic::tests || true
}

phase_asan() {
  if [ "$OS_NAME" != "Linux" ]; then PHASE_NAME="asan"; gap "asan:unsupported-os"; return 0; fi
  PHASE_NAME="asan-preflight"
  require_nightly rust-src || { record_fail $? "asan-preflight" "missing nightly/rust-src"; return 0; }
  local host_triple asan_flags asan_opts
  host_triple="$(rustc +nightly -vV | sed -n 's/^host: //p')"
  asan_flags="${ARCH_FLAGS:+$ARCH_FLAGS }-Zsanitizer=address -Copt-level=1 -Cdebug-assertions=on -Cdebuginfo=1 -Cforce-frame-pointers=yes"
  asan_opts="detect_leaks=0:detect_stack_use_after_return=1:strict_string_checks=1:halt_on_error=1:abort_on_error=1"
  export CARGO_TARGET_DIR="$PWD/target/dynamic-audit/asan"
  run_asan_target() {
    local label="$1" min="$2"; shift 2
    run_logged_phase "$label" "$min" env \
      CARGO_BUILD_WARNINGS=allow RUSTFLAGS="$asan_flags" ASAN_OPTIONS="$asan_opts" \
      ${SYM_BIN:+ASAN_SYMBOLIZER_PATH="$SYM_BIN"} \
      cargo +nightly test --locked -Zbuild-std --target "$host_triple" \
        --features testing --no-fail-fast "$@" || true
  }
  # tests/recording.rs is all #[ignore] (requires io_uring + PrivatePipewire).
  run_asan_target "asan-rt-callback"        139 --lib standalone::pw_host::rt_callback
  run_asan_target "asan-output-pw"          48  --lib standalone::pw_host::output_pw
  run_asan_target "asan-swap-stress"        5   --test swap_stress
  run_asan_target "asan-service-resilience" 4   --test service_resilience
  run_asan_target "asan-resampler-rates"    3   --test resampler_rate_transitions
  run_asan_target "asan-aliasing"           4   --test aliasing_harness
  run_asan_target "asan-cabinet-slot"       5   --test cabinet_slot_and_bypass_test
}

phase_tsan() {
  if [ "$OS_NAME" != "Linux" ]; then PHASE_NAME="tsan"; gap "tsan:unsupported-os"; return 0; fi
  PHASE_NAME="tsan-preflight"
  require_nightly rust-src || { record_fail $? "tsan-preflight" "missing nightly/rust-src"; return 0; }
  local host_triple tsan_flags tsan_opts
  host_triple="$(rustc +nightly -vV | sed -n 's/^host: //p')"
  tsan_flags="${ARCH_FLAGS:+$ARCH_FLAGS }-Zsanitizer=thread -Copt-level=1 -Cdebug-assertions=on -Cdebuginfo=1 -Cforce-frame-pointers=yes"
  tsan_opts="halt_on_error=1:second_deadlock_stack=1:history_size=7"
  [ -f "$PWD/utils/tsan-suppressions.txt" ] && tsan_opts="${tsan_opts}:suppressions=$PWD/utils/tsan-suppressions.txt"
  export CARGO_TARGET_DIR="$PWD/target/dynamic-audit/tsan"
  run_tsan_target() {
    local label="$1" min="$2"; shift 2
    local prefix=()
    [ "$label" = "tsan-rt-concurrency" ] && prefix=(timeout --kill-after=15 300)
    run_logged_phase "$label" "$min" "${prefix[@]}" env \
      CARGO_BUILD_WARNINGS=allow RUSTFLAGS="$tsan_flags" TSAN_OPTIONS="$tsan_opts" \
      ${SYM_BIN:+TSAN_SYMBOLIZER_PATH="$SYM_BIN"} \
      setarch "$HOST_ARCH" -R cargo +nightly test --locked -Zbuild-std \
        --target "$host_triple" --features testing --no-fail-fast "$@" || true
  }
  run_tsan_target "tsan-pool"               14  --lib recording::pool
  run_tsan_target "tsan-pw-host"            424 --lib standalone::pw_host
  run_tsan_target "tsan-swap-stress"        5   --test swap_stress
  run_tsan_target "tsan-service-resilience" 4   --test service_resilience
  run_tsan_target "tsan-recording-faults"   3   --test recording_fault_injection
  run_tsan_target "tsan-aliasing"           4   --test aliasing_harness
  run_tsan_target "tsan-rt-concurrency"     2   --test rt_metrics concurrent_ -- --include-ignored --test-threads=1
}

assert_fuzz_ran() {
  local log="$1" clean
  clean="$(sed -E 's/\x1b\[[0-9;]*[A-Za-z]//g' "$log")"
  grep -qE 'stat::number_of_executed_units: [1-9][0-9]*' <<<"$clean"
}

phase_fuzz() {
  PHASE_NAME="fuzz-preflight"
  require_nightly fuzz rust-src || { record_fail $? "fuzz-preflight" "missing nightly/fuzz/rust-src"; return 0; }
  [ -f "fuzz/Cargo.toml" ] || { record_fail 2 "fuzz-preflight" "missing fuzz/Cargo.toml"; return 0; }
  unset CARGO_TARGET_DIR
  local spec t dict_file seed_dir log pst rc trc
  for spec in fuzz_cli_args:cli_args.dict fuzz_cab_asset:cab_asset.dict fuzz_pw_log_and_metadata:pw_log_meta.dict; do
    t="${spec%%:*}"; dict_file="${spec#*:}"
    mkdir -p "fuzz/corpus/$t"
    local args=("$t" "fuzz/corpus/$t")
    seed_dir="fuzz/seeds/$t"
    [ -d "$seed_dir" ] && args+=("$seed_dir")
    local fuzzer_args=("-max_total_time=$FUZZ_SECONDS" "-max_len=65536" "-rss_limit_mb=2048" "-timeout=10" "-print_final_stats=1")
    [ -n "$dict_file" ] && [ -f "fuzz/dict/$dict_file" ] && fuzzer_args+=("-dict=fuzz/dict/$dict_file")
    log="$LOG_DIR/dynamic-audit-fuzz-${t}.log"
    PHASE_NAME="fuzz-$t"; CUR_LOG="$log"; emit "PHASE: fuzz-$t"
    set +e; trap - ERR
    env ${ARCH_FLAGS:+RUSTFLAGS="$ARCH_FLAGS"} CARGO_BUILD_WARNINGS=allow \
      cargo +nightly fuzz run "${args[@]}" -- "${fuzzer_args[@]}" 2>&1 | tee "$log"
    pst=("${PIPESTATUS[@]}"); rc=${pst[0]}; trc=${pst[1]}
    set -e; trap 'trap_fail $?' ERR
    [ "$trc" -eq 0 ] || fail_closed "$trc" "log-fuzz-$t" "tee failed log=$log"
    if [ "$rc" -ne 0 ]; then
      record_fail "$rc" "fuzz-$t" "log=$log"
      continue
    fi
    if ! assert_fuzz_ran "$log"; then
      record_fail 1 "fuzz-$t" "log=$log (no libFuzzer execution proof)"
      continue
    fi
    emit "PHASE: fuzz-$t PASS log=$log"
  done
}

for _p in "${ALL_PHASES[@]}"; do has_phase "$_p" && "phase_${_p}"; done
finish
