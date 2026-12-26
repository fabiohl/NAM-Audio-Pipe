# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# utils/_lib.sh — execução, logs e carrier tipado de NAM-Audio-Pipe (fases, gates, RESULT). Classe D (biblioteca). Sem cor, sem cópia pinada.
# Uso: chamar lib_init após o parsing de help; concluir com trap_fail + finish.
# Orçamento: 200          # wc -l + 10: lib_init RUN:, fecho sem carrier (D4), BOLT (T17) e require_nightly (dynamic-audit)
LOG_DIR=target/logs
NAM_RUN_ID="${NAM_RUN_ID:-}"
PROJECT_DIR="$PWD"
SCRIPT_NAME="$(basename "${0%.sh}")"
STATUS_NAME="$SCRIPT_NAME"
T0=$SECONDS; FAILS=(); GAPS=(); STRICT=0; EMIT_RC=0; SCOPE="${SCOPE:-full}"

warn()  { echo "WARN: $*" >&2; }
die()   { echo "ERROR: $*" >&2; exit 1; }
ok()    { echo "OK: $*"; }
emit()  {
    local line=$1
    printf '%s\n' "$line"
    if [ "${lib_quiet:-}" != "1" ]; then
        printf '%s\n' "$line" >> "$LOG_DIR/summary.txt" 2>/dev/null || { echo "ERROR: cannot append summary.txt" >&2; EMIT_RC=1; }
    fi
}
phase() { PHASE_NAME="$1"; CUR_LOG="${2:-$LOG_DIR/${SCRIPT_NAME}-${1}.log}"; : > "$CUR_LOG" 2>/dev/null || true; emit "PHASE: $1"; }
gap() {
    local p="${PHASE_NAME:-$1}" g="$1"
    if [ $# -ge 2 ]; then p="$1"; g="$2"; fi
    local known
    for known in ${GAPS[@]+"${GAPS[@]}"}; do
        if [ "$known" = "$g" ]; then return 0; fi
    done
    GAPS+=("$g")
    emit "PHASE: $p GAP $g"
}

# lib_init — ÚNICO ponto que cria target/logs e trunca summary.txt. Depois do help.
# NAM_RUN_ID pré-exportado (CI/topo) trunca summary.txt quando .summary-run difere;
# id gerado localmente não trunca: acumula e emite a linha RUN: <id>.
# lib_quiet (filho dentro de fase do pai) só inibe summary/marker: o carrier obsoleto do
# próprio filho continua sendo removido, então crash antes de finish nunca deixa veredito velho.
lib_init() {
    [ "${NO_CARRIER:-0}" = 1 ] && return 0
    mkdir -p "$LOG_DIR" || die "cannot create $LOG_DIR"
    local fresh=0
    if [ -z "$NAM_RUN_ID" ]; then NAM_RUN_ID="$(date -u +%Y%m%dT%H%M%SZ)-$$"; fresh=1; fi
    export NAM_RUN_ID
    rm -f "$LOG_DIR/${STATUS_NAME}-status.tsv"
    if [ "${lib_quiet:-}" = "1" ]; then return 0; fi
    if [ "$(cat "$LOG_DIR/.summary-run" 2>/dev/null)" != "$NAM_RUN_ID" ]; then
        if [ "$fresh" = 0 ]; then : > "$LOG_DIR/summary.txt" || die "cannot reset $LOG_DIR/summary.txt"; fi
        printf '%s\n' "$NAM_RUN_ID" > "$LOG_DIR/.summary-run" || die "cannot write $LOG_DIR/.summary-run"
    fi
    if [ "$fresh" = 1 ]; then emit "RUN: $NAM_RUN_ID"; fi
}

# Fecho sem persistência (D4): help e uso inválido emitem exatamente um RESULT
# via finish, sem gravar carrier nem summary.txt; a evidência anterior fica intacta.
NO_CARRIER=0
usage_close() {
    NO_CARRIER=1
    case "$1" in
        PASS) finish || true ;;
        *)    FAILS+=("$2"); finish || true ;;
    esac
    return 0
}
usage_fail() { echo "ERROR: $1" >&2; usage_close FAIL uso; exit 2; }
help_exit() { if [ $# -gt 0 ]; then printf '%s\n' "$*"; fi; usage_close PASS; exit 0; }

# run_step <fase> <comando…> — Classe A: captura PIPESTATUS[0] e status do tee.
run_step() {
    local name=$1; shift; PHASE_NAME=$name; phase "$name"
    local log="$LOG_DIR/${SCRIPT_NAME}-$name.log" rc trc pst; CUR_LOG="$log"
    set +e; ( set -e; "$@" ) 2>&1 | tee "$log"; pst=("${PIPESTATUS[@]}"); set -e; rc=${pst[0]}; trc=${pst[1]}
    if [ "$rc" -ne 0 ]; then
        FAILS+=("$name"); emit "PHASE: $name FAIL rc=$rc log=$log"; finish || true; exit 1
    elif [ "$trc" -ne 0 ]; then
        FAILS+=("log-$name"); emit "PHASE: $name FAIL rc=$trc log=$log (tee)"; finish || true; exit 1
    fi
    emit "PHASE: $name PASS log=$log"
}

# ran_tests <log>: every cargo test binary ran and none reported failures.
# Exceção formal documentada (D3/GOV-1): valida resumo de teste via grep sobre log
# higienizado contra ANSI como gate fail-closed (§9.38), até contagem estruturada estável.
ran_tests() {
    local log="$1" clean n_run n_start n_res n_fail n_pass
    clean=$(sed -E 's/\x1b\[[0-9;]*[a-zA-Z]//g' "$log" 2>/dev/null || true)
    n_run=$(grep -c -E '^\s*(Running|Doc-tests)\b' <<<"$clean" || true)
    n_start=$(grep -c -E '^\s*running [0-9]+ tests?' <<<"$clean" || true)
    n_res=$(grep -c -E '^test result: (ok|FAILED)\.' <<<"$clean" || true)
    n_fail=$(grep -c 'test result: FAILED' <<<"$clean" || true)
    n_pass=$(grep -c -E 'test result: ok\. [1-9][0-9]* passed' <<<"$clean" || true)
    [ "$n_run" -gt 0 ] && [ "$n_res" -ge "$n_run" ] && [ "$n_start" -eq "$n_res" ] \
        && [ "$n_fail" -eq 0 ] && [ "$n_pass" -gt 0 ]
}

# assert_ran_tests <log> [min]: fail-closed gate against empty selections.
assert_ran_tests() {
    local log="$1" min="${2:-1}" clean total
    clean=$(sed -E 's/\x1b\[[0-9;]*[a-zA-Z]//g' "$log" 2>/dev/null || true)
    total=$(grep -oE '[0-9]+ (passed|measured)' <<<"$clean" | awk '{s += $1} END {print s + 0}' || true)
    if [ "${total:-0}" -lt "$min" ] || ! ran_tests "$log"; then
        echo "GATE FAIL: $log executed ${total:-0} test(s) < $min." >&2
        return 1
    fi
    echo "  Gate: ${total} test(s) >= $min"
}

# trap_fail — último comando do ERR trap: o carrier pertence ao pai, nunca a um filho.
trap_fail() {
    local rc=$1; [ "${FINISHED:-0}" = 1 ] && return 0
    FAILS+=("${PHASE_NAME:-step}")
    emit "PHASE: ${PHASE_NAME:-step} FAIL rc=$rc log=${CUR_LOG:-$LOG_DIR/${SCRIPT_NAME}-${PHASE_NAME:-step}.log}" || true
    finish || true
}

# carrier_write <veredito> — uma linha, cinco colunas TAB. Falha de escrita é FAIL.
carrier_write() {
    local sf="$LOG_DIR/${STATUS_NAME}-status.tsv"
    printf '%s\t%s\t%s\t%s\t%s\n' "$STATUS_NAME" "$1" \
        "$(IFS=,; printf '%s' "${GAPS[*]:-none}")" "$(IFS=,; printf '%s' "${FAILS[*]:-none}")" "scope=${SCOPE:-full}" > "$sf" 2>/dev/null && return 0
    echo "ERROR: cannot write status carrier $sf" >&2
    FAILS+=("carrier"); return 1
}

finish() {
    local s=PASS e=0 line f_csv g_csv; FINISHED=1
    [ ${#GAPS[@]} -gt 0 ] && s=PASS_WITH_GAPS
    { [ ${#FAILS[@]} -gt 0 ] || { [ "$STRICT" = 1 ] && [ ${#GAPS[@]} -gt 0 ]; }; } && s=FAIL
    [ "$EMIT_RC" -ne 0 ] && { FAILS+=("emit"); s=FAIL; }
    if [ "${NO_CARRIER:-0}" != 1 ]; then
        carrier_write "$s" || s=FAIL
    fi
    f_csv=$(IFS=,; printf '%s' "${FAILS[*]:-none}"); g_csv=$(IFS=,; printf '%s' "${GAPS[*]:-none}")
    line="RESULT: $s ($((SECONDS - T0))s) fails=$f_csv gaps=$g_csv scope=${SCOPE:-full}"
    if [ "${NO_CARRIER:-0}" != 1 ] && [ "${lib_quiet:-}" != "1" ] && ! printf '%s\n' "$line" >> "$LOG_DIR/summary.txt" 2>/dev/null; then
        e=1; echo "ERROR: cannot append summary.txt" >&2
        if [ "$s" != FAIL ]; then
            FAILS+=("emit"); s=FAIL; carrier_write "$s" || true
            f_csv=$(IFS=,; printf '%s' "${FAILS[*]:-none}")
            line="RESULT: $s ($((SECONDS - T0))s) fails=$f_csv gaps=$g_csv scope=${SCOPE:-full}"
        fi
    fi
    printf '%s\n' "$line"
    [ "$s" != FAIL ] && [ "$e" -eq 0 ]
}

bolt_toolchain_candidates() {
  local d n
  shopt -s nullglob
  for d in /usr/lib/llvm-*/bin; do
    n=${d#/usr/lib/llvm-}; n=${n%/bin}
    [[ $n =~ ^[0-9]+$ ]] && printf '%s\t%s\t%s\n' "$n" "$d" ""
  done
  for d in /usr/bin/llvm-bolt-*; do
    n=${d##*/llvm-bolt-}
    [[ $n =~ ^[0-9]+$ ]] && printf '%s\t%s\t%s\n' "$n" /usr/bin "-$n"
  done
  shopt -u nullglob
  printf '0\t/usr/bin\t\n'
  if command -v llvm-bolt >/dev/null 2>&1; then printf '0\t%s\t\n' "$(dirname "$(command -v llvm-bolt)")"; fi
}

select_bolt_toolchain() {
  local ver dir suffix
  LLVM_BOLT=""; PERF2BOLT=""; MERGE_FDATA=""
  while IFS=$'\t' read -r ver dir suffix; do
    [ -x "$dir/llvm-bolt$suffix" ] || continue
    LLVM_BOLT="$dir/llvm-bolt$suffix"
    [ -x "$dir/perf2bolt$suffix" ] && PERF2BOLT="$dir/perf2bolt$suffix"
    [ -x "$dir/merge-fdata$suffix" ] && MERGE_FDATA="$dir/merge-fdata$suffix"
    return 0
  done < <(bolt_toolchain_candidates | sort -t$'\t' -k1,1nr -k2,2)
  return 1
}

# require_nightly [rust-src|<cargo-subcmd>...]: fail-closed nightly check (exit 2 on missing).
require_nightly() {
  local comp
  command -v rustup >/dev/null 2>&1 || { echo "ERROR: rustup not found" >&2; return 2; }
  rustup toolchain list 2>/dev/null | grep '^nightly' >/dev/null || { echo "ERROR: no nightly toolchain installed" >&2; return 2; }
  for comp in "$@"; do
    case "$comp" in
      rust-src) rustup component list --installed --toolchain nightly 2>/dev/null | grep -x 'rust-src' >/dev/null || { echo "ERROR: rust-src component missing on nightly" >&2; return 2; } ;;
      *) cargo +nightly "$comp" --version >/dev/null 2>&1 || { echo "ERROR: $comp missing on nightly" >&2; return 2; } ;;
    esac
  done
}
