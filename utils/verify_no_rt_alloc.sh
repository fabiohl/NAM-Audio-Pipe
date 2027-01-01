#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# verify_no_rt_alloc.sh — varredura estática de alocações proibidas no hot-path RT (PipeWire). Classe D.
# Uso: utils/verify_no_rt_alloc.sh
# Orçamento: 65
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -euo pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh

case "${1:-}" in
    "") ;;
    -h|--help) help_exit "Uso: utils/verify_no_rt_alloc.sh" ;;
    *) usage_fail "verify_no_rt_alloc.sh aceita apenas -h/--help" ;;
esac
lib_init
trap 'trap_fail $?' ERR

AWK_PROG="utils/rt_alloc_scan.awk"
PHASE_NAME="rt_alloc_scan"
LOG="$LOG_DIR/${SCRIPT_NAME}-${PHASE_NAME}.log"
CUR_LOG="$LOG"
RT_DIRS=(src/standalone/pw_host/rt_callback src/standalone/pw_host/output_pw src/recording/pool src/standalone/pw_host/stream_status)
RT_FILES=(src/recording/pool.rs src/standalone/pw_host/stream_status.rs src/standalone/pw_host/rt_log_ring/record.rs)
phase "$PHASE_NAME"

[ -f "$AWK_PROG" ] || { FAILS+=("$PHASE_NAME"); emit "PHASE: $PHASE_NAME FAIL rc=1 log=$LOG (missing scanner: $AWK_PROG)"; finish || true; exit 1; }
for d in "${RT_DIRS[@]}"; do
    [ -d "$d" ] || { FAILS+=("$PHASE_NAME"); emit "PHASE: $PHASE_NAME FAIL rc=1 log=$LOG (RT scan scope missing: $d)"; finish || true; exit 1; }
done
for f in "${RT_FILES[@]}"; do
    [ -f "$f" ] || { FAILS+=("$PHASE_NAME"); emit "PHASE: $PHASE_NAME FAIL rc=1 log=$LOG (RT scan scope missing: $f)"; finish || true; exit 1; }
done

# Test-only and testing-feature harness sources are excluded: `rt_callback/harness.rs`
# (and its `harness/` submodules) is compiled only under `feature = "testing"` and
# never linked into the product.
SCAN_FILES=$(find "${RT_DIRS[@]}" -type f -name '*.rs' \
    | grep -vE '(^|/)[A-Za-z0-9_]*_test\.rs$|/harness(/|\.rs$)' | sort)
for f in "${RT_FILES[@]}"; do SCAN_FILES+=$'\n'"$f"; done
[ -n "$SCAN_FILES" ] || { FAILS+=("$PHASE_NAME"); emit "PHASE: $PHASE_NAME FAIL rc=1 log=$LOG (empty scan scope)"; finish || true; exit 1; }

trap - ERR
set +e
# shellcheck disable=SC2086
matches=$(awk -f "$AWK_PROG" $SCAN_FILES 2>&1)
rc=$?
set -e
trap 'trap_fail $?' ERR
if [ "$rc" -ne 0 ]; then
    printf '%s\n' "$matches" > "$LOG"
    echo "RT-hostile allocation pattern found in RT-reachable sources (log=$LOG):" >&2
    printf '%s\n' "$matches" | sed 's/^/    /' >&2
    FAILS+=("$PHASE_NAME")
    emit "PHASE: $PHASE_NAME FAIL rc=1 log=$LOG"
    finish || true
    exit 1
fi
SUMMARY="RT allocation scan clean: no forbidden allocations in rt_callback/, output_pw/, recording/pool/, stream_status/ and rt_log_ring/record.rs ($(printf '%s\n' "$SCAN_FILES" | wc -l) files)."
printf '%s\n' "$SUMMARY" | tee "$LOG"
emit "PHASE: $PHASE_NAME PASS log=$LOG"
res_rc=0; finish || res_rc=$?; exit "$res_rc"
