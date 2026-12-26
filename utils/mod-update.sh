#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# mod-update.sh — atualiza toolchain, dependências e lockfile (fail-fast). Classe D.
# Uso: utils/mod-update.sh [-h|--help]
# Orçamento: 40
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -euo pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh
case "${1:-}" in "") ;; -h|--help) help_exit "Uso: utils/mod-update.sh" ;; *) usage_fail "mod-update.sh aceita apenas -h/--help" ;; esac
lib_init
trap 'trap_fail $?' ERR

# Stop before subsequent mutating steps if a present tool fails; missing optional tools record GAPs.
# Fail-fast does not roll back prior edits: inspect git diff manually after a partial failure.
if command -v rustup >/dev/null 2>&1; then
    run_step rustup rustup update
else
    phase rustup
    warn "rustup not found. Skipping toolchain update."; gap "rustup-missing"
fi

if command -v cargo-upgrade >/dev/null 2>&1; then
    run_step cargo-upgrade cargo upgrade --verbose
else
    phase cargo-upgrade
    warn "cargo-edit (cargo upgrade) not found. Install with: cargo install cargo-edit"; gap "cargo-upgrade-missing"
fi

run_step cargo-update cargo update --verbose

finish || exit 1
