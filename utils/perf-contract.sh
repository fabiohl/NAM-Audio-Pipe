#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# perf-contract.sh — Contrato versionado de performance do NAM-Audio-Pipe (rt_gate). Classe A.
# Uso: utils/perf-contract.sh [--check [<contrato>] | --save [<contrato>]] [-h|--help]
# Orçamento: 65
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -euo pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh

mode=""; contract_arg=""
while [ $# -gt 0 ]; do
  case "$1" in
    -h|--help) help_exit "Uso: utils/perf-contract.sh [--check [<contrato>] | --save [<contrato>]] [-h|--help]" ;;
    --check|--save)
      [ -z "$mode" ] || usage_fail "perf-contract.sh: use apenas --check ou --save"
      mode="$1"; shift
      if [ $# -gt 0 ] && [[ "$1" != -* ]]; then contract_arg="$1"; shift; fi
      ;;
    *) usage_fail "perf-contract.sh: argumento inválido '$1'" ;;
  esac
done
[ -n "$mode" ] || usage_fail "perf-contract.sh: informe --check ou --save"
lib_init
trap 'trap_fail $?' ERR

run_step build cargo build --locked --release --features testing --bin pipe_perf_gate
bin_args=("contract" "$mode")
[ -n "$contract_arg" ] && bin_args+=("$contract_arg")
PHASE_NAME=contract; phase "$PHASE_NAME"
log="$LOG_DIR/${SCRIPT_NAME}-${PHASE_NAME}.log"; CUR_LOG="$log"
trap - ERR
set +e
"${CARGO_TARGET_DIR:-target}/release/pipe_perf_gate" "${bin_args[@]}" 2>&1 | tee "$log"
pst=("${PIPESTATUS[@]}"); set -e; rc=${pst[0]}; trc=${pst[1]}
trap 'trap_fail $?' ERR

if [ "$trc" -ne 0 ]; then
  FAILS+=("log-${PHASE_NAME}"); emit "PHASE: ${PHASE_NAME} FAIL rc=$trc log=$log (tee)"; finish || true; exit 1
fi
case "$rc" in
  0) emit "PHASE: ${PHASE_NAME} PASS log=$log" ;;
  3) if [ "$mode" = "--check" ]; then gap "hardware_class_mismatch"
     else FAILS+=("${PHASE_NAME}"); emit "PHASE: ${PHASE_NAME} FAIL rc=$rc log=$log"; finish || true; exit 1; fi ;;
  2) FAILS+=("${PHASE_NAME}"); emit "PHASE: ${PHASE_NAME} FAIL rc=$rc log=$log"; finish || true; exit 2 ;;
  *) FAILS+=("${PHASE_NAME}"); emit "PHASE: ${PHASE_NAME} FAIL rc=$rc log=$log"; finish || true; exit 1 ;;
esac
res_rc=0; finish || res_rc=$?; exit "$res_rc"
