#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# verify_no_rt_alloc.sh — varredura estática de alocações proibidas no hot-path RT (PipeWire). Classe D.
# Uso: utils/verify_no_rt_alloc.sh
# Orçamento: 52
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
    "") ;;
    -h|--help) echo "Uso: utils/verify_no_rt_alloc.sh"; exit 0 ;;
    *) echo "ERROR: verify_no_rt_alloc.sh aceita apenas -h/--help" >&2; exit 2 ;;
esac

AWK_PROG="utils/rt_alloc_scan.awk"
LOG="target/logs/verify_no_rt_alloc.log"
RT_DIRS=(src/standalone/pw_host/rt_callback src/standalone/pw_host/output_pw src/recording/pool src/standalone/pw_host/stream_status)
RT_FILES=(src/recording/pool.rs src/standalone/pw_host/stream_status.rs src/standalone/pw_host/rt_log_ring/record.rs)

[ -f "$AWK_PROG" ] || { echo "ERROR: missing scanner: $AWK_PROG (fail-closed)" >&2; exit 1; }
for d in "${RT_DIRS[@]}"; do
    [ -d "$d" ] || { echo "ERROR: RT scan scope missing: $d (fail-closed)" >&2; exit 1; }
done
for f in "${RT_FILES[@]}"; do
    [ -f "$f" ] || { echo "ERROR: RT scan scope missing: $f (fail-closed)" >&2; exit 1; }
done

# Test-only and testing-feature harness sources are excluded: `rt_callback/harness.rs`
# (and its `harness/` submodules) is compiled only under `feature = "testing"` and
# never linked into the product.
SCAN_FILES=$(find "${RT_DIRS[@]}" -type f -name '*.rs' \
    | grep -vE '(^|/)[A-Za-z0-9_]*_test\.rs$|/harness(/|\.rs$)' | sort)
for f in "${RT_FILES[@]}"; do SCAN_FILES+=$'\n'"$f"; done
[ -n "$SCAN_FILES" ] || { echo "ERROR: scan scope is empty after exclusions (fail-closed)" >&2; exit 1; }

mkdir -p "$(dirname "$LOG")"
set +e
# shellcheck disable=SC2086
matches=$(awk -f "$AWK_PROG" $SCAN_FILES 2>&1)
rc=$?
set -e
if [ "$rc" -ne 0 ]; then
    printf '%s\n' "$matches" > "$LOG"
    echo "RT-hostile allocation pattern found in RT-reachable sources (log=$LOG):" >&2
    printf '%s\n' "$matches" | sed 's/^/    /' >&2
    exit 1
fi
SUMMARY="RT allocation scan clean: no forbidden allocations in rt_callback/, output_pw/, recording/pool/, stream_status/ and rt_log_ring/record.rs ($(printf '%s\n' "$SCAN_FILES" | wc -l) files)."
printf '%s\n' "$SUMMARY" | tee "$LOG"
