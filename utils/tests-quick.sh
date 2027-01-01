#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# tests-quick.sh — quick test discipline: cargo test in dev, skipping #[ignore]. Classe A.
# Uso: utils/tests-quick.sh [-h|--help]
# Orçamento: 60   # +10: capture structured TEST_RESULT[...]=GAP: lines emitted by pw_integration under --nocapture
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -euo pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh

case "$#:${1:-}" in
  0:) ;;
  1:-h|1:--help) help_exit "Uso: utils/tests-quick.sh" ;;
  *) usage_fail "tests-quick.sh aceita apenas -h/--help" ;;
esac
lib_init
SCOPE=full
PHASE_NAME=init; CUR_LOG="$LOG_DIR/quick-init.log"
trap 'trap_fail $?' ERR

capture_fail() {
  local log=$1 excerpt="${1%.log}-fail.log"
  grep -C 3 -E '(panicked at|FAILED)' "$log" | head -n 240 > "$excerpt" 2>/dev/null || true
  if [ -s "$excerpt" ]; then sed -n '1,50p' "$excerpt"
  else rm -f "$excerpt"; echo "--- Cargo/build failure (tail of $log) ---" >&2; tail -n 25 "$log" >&2; fi
}

phase tests "$LOG_DIR/quick-tests.log"
rc_tests=0
cargo test --locked --features testing --no-fail-fast -- --nocapture > "$CUR_LOG" 2>&1 || rc_tests=$?
[ "$rc_tests" -eq 0 ] || capture_fail "$CUR_LOG"
summary=$(awk '/test result: / { p+=$4; f+=$6; i+=$8 } END { printf "passed=%d failed=%d ignored=%d", p, f, i }' "$CUR_LOG"); echo "Tests summary: $summary"; emit "PHASE: tests-summary $summary"
[ "$rc_tests" -eq 0 ] && ran_tests "$CUR_LOG" || { FAILS+=(tests); emit "PHASE: tests FAIL rc=$rc_tests log=$CUR_LOG"; finish || exit 1; exit 1; }
emit "PHASE: tests PASS log=$CUR_LOG"

while IFS= read -r _tg; do
  if [ -n "$_tg" ]; then gap tests "$_tg"; fi
done < <(sed -nE 's/^.*TEST_RESULT\[([^]]+)\]=GAP:([^[:space:]]*).*$/\1:\2/p' "$CUR_LOG" | sort -u || true)

if ! pipewire --version >/dev/null 2>&1; then gap pw-integration pipewire_binary_missing; fi
if ! wireplumber --version >/dev/null 2>&1; then gap pw-integration wireplumber_missing; fi
if ! pw-play --version >/dev/null 2>&1; then gap pw-integration pw_play_unavailable; fi
if ! pw-record --version >/dev/null 2>&1; then gap pw-integration pw_record_unavailable; fi
if ! pw-cli --version >/dev/null 2>&1 || ! pw-link --version >/dev/null 2>&1 || ! pw-dump --version >/dev/null 2>&1; then gap pw-integration pw_tools_unavailable; fi

phase heap-audit "$LOG_DIR/quick-heap-audit.log"
rc_heap=0
cargo test --locked --features testing,heap-audit --test oversampling_fallbacks > "$CUR_LOG" 2>&1 || rc_heap=$?
[ "$rc_heap" -eq 0 ] || capture_fail "$CUR_LOG"
[ "$rc_heap" -eq 0 ] && ran_tests "$CUR_LOG" || { FAILS+=(heap-audit); emit "PHASE: heap-audit FAIL rc=$rc_heap log=$CUR_LOG"; finish || exit 1; exit 1; }
emit "PHASE: heap-audit PASS log=$CUR_LOG"

finish || exit 1
