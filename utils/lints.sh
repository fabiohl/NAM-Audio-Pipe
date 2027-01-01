#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# lints.sh — formatação, análise estática e conformidade textual. Classe A.
# Uso: utils/lints.sh [-h|--help]
# Orçamento: 150  # +15: fase cross_target_check (x86_64↔aarch64) e rt_alloc_scan; margem para matriz de lints, políticas #[allow]/#[expect] e packaging
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -euo pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh
case "${1:-}" in "") ;; -h|--help) help_exit "Uso: utils/lints.sh" ;; *) usage_fail "lints.sh aceita apenas -h/--help" ;; esac
lib_init
trap 'trap_fail $?' ERR

# Formatting is applied locally; CI only verifies it.
phase_fmt() {
  if [ "${CI:-}" = "true" ]; then cargo fmt --all -- --check; else cargo fmt --all && git diff --stat; fi
}
run_step fmt phase_fmt

phase_check() {
  cargo check --locked --all-targets --all-features
  cargo check --locked --all-targets --no-default-features
}
run_step check phase_check

phase_clippy() {
  cargo clippy --locked --all-targets --all-features -- -D warnings
  cargo clippy --locked --all-targets -- -D warnings
  cargo clippy --locked --all-targets --no-default-features -- -D warnings
}
run_step clippy phase_clippy

# Cross-checks the target-specific cfg branches of the Linux pair (x86_64 reference,
# aarch64 runner). pipewire-sys/libspa-sys bindgen needs the target's C sysroot
# (`bits/wordsize.h` under the multiarch include dir): when it is absent the check is a
# declared GAP, never a silent pass. PKG_CONFIG_ALLOW_CROSS lets pkg-config resolve host
# metadata for the `--lib` check (no link step).
PHASE_NAME=cross_target_check
HOST_ARCH="$(rustc -vV | sed -n 's/^host: //p')"
case "$HOST_ARCH" in
  x86_64-unknown-linux-gnu) CROSS_ARCH=aarch64-unknown-linux-gnu; CROSS_MULTIARCH=aarch64-linux-gnu ;;
  aarch64-unknown-linux-gnu) CROSS_ARCH=x86_64-unknown-linux-gnu; CROSS_MULTIARCH=x86_64-linux-gnu ;;
  *) CROSS_ARCH=""; CROSS_MULTIARCH="" ;;
esac
if [ -z "$CROSS_ARCH" ]; then
  gap "cross_target_check:unsupported-host-$HOST_ARCH"
elif ! rustup target list --installed | grep -qx "$CROSS_ARCH"; then
  gap "cross_target_check:target-$CROSS_ARCH-not-installed"
elif [ ! -f "/usr/include/$CROSS_MULTIARCH/bits/wordsize.h" ] && [ ! -f "/usr/$CROSS_MULTIARCH/include/bits/wordsize.h" ]; then
  gap "cross_target_check:sysroot-$CROSS_MULTIARCH-absent"
else
  run_step cross_target_check env -u CFLAGS -u CXXFLAGS -u LDFLAGS PKG_CONFIG_ALLOW_CROSS=1 cargo clippy --locked --lib --target "$CROSS_ARCH" -- -D warnings
fi
phase_doc() { RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --all-features; }
run_step doc phase_doc

phase_spdx() {
  local files=() missing=() f rc listing
  listing=$(git ls-files --cached --others --exclude-standard '*.rs' '*.sh' '*.py' 'build.rs' 'Cargo.toml') \
    || { echo "SPDX scan failed: git ls-files failed" >&2; return 1; }
  [ -n "$listing" ] || { echo "SPDX scan failed: git ls-files returned no files" >&2; return 1; }
  mapfile -t files <<< "$listing"
  for f in "${files[@]}"; do
    grep -qE "SPDX-License-Identifier: (GPL-3\.0-or-later|MIT)" "$f"; rc=$?
    [ "$rc" -eq 0 ] && continue
    [ "$rc" -eq 1 ] || { echo "SPDX scan failed: $f" >&2; return 1; }
    missing+=("$f")
  done
  [ ${#missing[@]} -eq 0 ] || { echo "Missing or invalid SPDX header:" >&2; printf '  %s\n' "${missing[@]}" >&2; return 1; }
}
run_step spdx phase_spdx

# Suppressions need a justification comment; the global log level is centralized
# in test_logger (a direct set_max_level races with parallel tests).
phase_policies() {
  local bad
  bad=$(git ls-files --cached --others --exclude-standard '*.rs' | xargs awk '
    FNR == 1 { in_attr = 0; attr_start = 0; attr_buf = ""; has_reason = 0 }
    in_attr {
      attr_buf = attr_buf " " $0
      if ($0 ~ /reason[[:space:]]*=/) has_reason = 1
      if ($0 ~ /\]/) {
        if (!has_reason) print FILENAME ":" attr_start ": " attr_buf
        in_attr = 0; attr_buf = ""; has_reason = 0
      }
      next
    }
    /^[[:space:]]*#!?\[(cfg_attr\([^)]*,[[:space:]]*)?(allow|expect)\(/ {
      attr_start = FNR; attr_buf = $0; has_reason = ($0 ~ /reason[[:space:]]*=/)
      if ($0 ~ /\]/) {
        if (!has_reason) print FILENAME ":" attr_start ": " attr_buf
        attr_buf = ""; has_reason = 0
      } else {
        in_attr = 1
      }
      next
    }')
  if [ -n "$bad" ]; then
    echo "Undocumented #[allow(...)] / #[expect(...)] (add reason = \"...\"):" >&2
    echo "$bad" >&2; return 1
  fi
  bad=$(grep -rnE '\bset_max_level\s*\(' src tests 2>/dev/null \
    | grep -vE ':[0-9]+:\s*(//|/\*|\*)' \
    | grep -v 'src/standalone/test_logger.rs:' \
    | grep -v 'src/main.rs:' || true)
  if [ -n "$bad" ]; then
    echo "Unauthorized log::set_max_level (use test_logger::with_logger_level):" >&2
    echo "$bad" >&2; return 1
  fi
  bad=$(git ls-files --cached --others --exclude-standard ':!:utils/lints.sh' | xargs grep -nE '(\.agents/|xerj)' 2>/dev/null || true)
  if [ -n "$bad" ]; then
    echo "Forbidden private governance reference (.agents/ or xerj) in public files:" >&2
    echo "$bad" >&2; return 1
  fi
  bad=$(git ls-files --cached --others --exclude-standard ':!:CHANGELOG.md' ':!:utils/lints.sh' | xargs grep -nE '\bSprint [0-9]+\b' 2>/dev/null || true)
  if [ -n "$bad" ]; then
    echo "Forbidden internal sprint reference (Sprint N) outside CHANGELOG.md:" >&2
    echo "$bad" >&2; return 1
  fi
}
run_step policies phase_policies

# Static RT-path allocation scan (source level). The binary-level half is the
# disassembly gate in build-release.sh (codegen-profile.json).
run_step rt_alloc_scan env lib_quiet=1 utils/verify_no_rt_alloc.sh

# Product metadata is validated by the official AppStream/desktop tools; the
# crate/product tests additionally enforce well-formedness and version sync.
phase_packaging() {
  local d=packaging/flatpak
  local m="$d/io.github.fabiohl.NAMAudioPipe.metainfo.xml"
  local x="$d/io.github.fabiohl.NAMAudioPipe.desktop"
  local p
  for p in "$m" "$x" "$d/icons/hicolor"; do
    [ -e "$p" ] || { echo "Missing mandatory packaging path: $p" >&2; return 1; }
  done
  command -v appstreamcli >/dev/null 2>&1 || { echo "appstreamcli is required (appstream package)" >&2; return 1; }
  command -v desktop-file-validate >/dev/null 2>&1 || { echo "desktop-file-validate is required (desktop-file-utils)" >&2; return 1; }
  appstreamcli validate --no-net --strict "$m"
  desktop-file-validate "$x"
}
run_step packaging phase_packaging
phase_script_budget() { local f b; for f in $(find utils -name '*.sh'); do b=$(sed -n 's/^# Orçamento: *\([0-9]*\).*/\1/p;T;q' "$f"); [ -n "$b" ] && [ "$(wc -l < "$f")" -le "$b" ] || { echo "ORÇAMENTO: $f teto=${b:-AUSENTE} linhas=$(wc -l < "$f")" >&2; return 1; }; done; }
run_step script-budget phase_script_budget

finish
