#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
# tests-long.sh — long audit suite: soak, RT, live PipeWire, io_uring, offline parity and artifact certification. Classe B.
# Uso: utils/tests-long.sh [--strict] [--artifact] [--only <nome>[,<nome>]] [-h|--help]
# Orçamento: 485  # extração de evidências env + staging run-scoped, identidade LONG_RUN_ID/JSONL_SHA256, promoção reversível dos dois recibos, execução real do artefato em rt-deadline e PrivatePipewire em pw-live/recording
# AI AGENTS MUST NEVER EXECUTE THIS SCRIPT DIRECTLY: execution is reserved for the human operator.
# Structural validation is limited to --help.
set -x; PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '
set -o pipefail
cd "$(dirname "$0")/.."
. utils/_lib.sh
LONG_TARGET_DIR="${CARGO_TARGET_DIR:-target/long}"
CARGO_TARGET_DIR="$LONG_TARGET_DIR"
export CARGO_TARGET_DIR
RECEIPT_BIN=""
PERF_GATE_BIN=""
ARTIFACT_PATH="target/dist/nam-audio-pipe"
ARTIFACT_SHA256=""
USE_ARTIFACT=0
TEXT_RECEIPT_FINAL="$LOG_DIR/long-receipt.txt"
RECEIPT_FINAL="$LOG_DIR/long-audit-receipt.jsonl"
LONG_RECEIPT_FAILED=0
CUR_LOG=""
PRE_GAPS=()
TGTS=()
REQS=()
NOT_RUN=0
ONLY_PHASES=()
ONLY_RAW=""
HAS_ONLY=0
# Fonte única da tabela de fases: nome canônico + descrição curta (usada por --help).
PHASES=(
    "catch-all|Catch-all em release (suíte não-ignorada: e2e, distribution, stereo, --lib)"
    "soak|Soak acelerado e concorrência de swap"
    "heap-audit|RT-Safety heap-audit (zero alocação)"
    "rt-deadline|RT deadline (orçamento em nanossegundos)"
    "rt-jitter|RT jitter (dispersão entre callbacks)"
    "concurrency|Stress de concorrência e throughput SPSC"
    "endurance|Endurance real e throughput da máquina de estados"
    "pw-resilience|Resiliência PipeWire (daemon privado)"
    "pw-live|PipeWire ao vivo, SIGTERM e double-signal"
    "recording|Recording io_uring e fault injection"
    "offline-parity|Paridade offline f64 e smoke do artifact"
)
usage() {
    cat <<'EOF'
Uso: utils/tests-long.sh [OPÇÕES]
  --strict       GAP converte-se em falha; modo de certificação de release
  --artifact     Audita target/dist/nam-audio-pipe e amarra todo o receipt ao SHA-256 exato
  --only <nome>[,<nome>]  Roda apenas as fases nomeadas; preserva target/long; recibo parcial (sem overall)
  -h, --help     Exibe esta ajuda
Fases (log em target/logs/long-<nome>.log):
EOF
    for p in "${PHASES[@]}"; do printf '  %-15s %s\n' "${p%%|*}" "${p#*|}"; done
}
while [ $# -gt 0 ]; do
    case "$1" in
        --strict) STRICT=1; shift ;;
        --artifact) USE_ARTIFACT=1; shift ;;
        --only) [ $# -ge 2 ] || usage_fail "tests-long.sh: --only requer ao menos uma fase"; ONLY_RAW="$2"; HAS_ONLY=1; shift 2 ;;
        --only=*) ONLY_RAW="${1#*=}"; HAS_ONLY=1; shift ;;
        -h|--help) usage; help_exit ;;
        *) usage_fail "tests-long.sh: flag não reconhecida '$1'" ;;
    esac
done
if [ "$HAS_ONLY" -eq 1 ]; then
    [ -n "$ONLY_RAW" ] && [[ "$ONLY_RAW" != *, ]] || usage_fail "tests-long.sh: --only requer ao menos uma fase"
    IFS=',' read -r -a ONLY_PHASES <<< "$ONLY_RAW"
    [ "${#ONLY_PHASES[@]}" -ge 1 ] || usage_fail "tests-long.sh: --only requer ao menos uma fase"
    for o in "${ONLY_PHASES[@]}"; do [ -n "$o" ] || usage_fail "tests-long.sh: --only requer ao menos uma fase"; done
fi
# Reuse the build run id so the independent build/long/certify processes
# reconcile instead of each generating a different id.
if [ -z "${NAM_RUN_ID:-}" ] && [ -s target/logs/build-run-id ]; then
    IFS= read -r NAM_RUN_ID < target/logs/build-run-id || true
    export NAM_RUN_ID
fi
lib_init; PHASE_NAME=phase-selection
# Post-init usage/precondition failures still close the discipline: exactly one
# RESULT and the typed carrier are written before exiting with the usage code.
fail_precondition() {
    FAILS+=("${PHASE_NAME:-precondition}")
    emit "PHASE: ${PHASE_NAME:-precondition} FAIL rc=2 log=none ($1)"
    if declare -F restore_paranoid >/dev/null; then restore_paranoid || true; fi
    finish || true
    exit 2
}
for o in ${ONLY_PHASES[@]+"${ONLY_PHASES[@]}"}; do
    o=$(printf '%s' "$o" | tr '[:upper:]_' '[:lower:]-'); valid=0
    for p in "${PHASES[@]}"; do [ "${p%%|*}" = "$o" ] && valid=1; done
    [ "$valid" = 1 ] || fail_precondition "fase desconhecida: $o"
done
PARANOID_ORIG=$(cat /proc/sys/kernel/perf_event_paranoid 2>/dev/null || echo 2)
restore_paranoid() {
    local cur
    cur=$(cat /proc/sys/kernel/perf_event_paranoid 2>/dev/null || echo 2)
    if [ -n "${PARANOID_ORIG:-}" ] && [ "$cur" != "$PARANOID_ORIG" ]; then
        if ! sudo -n sysctl -q -w kernel.perf_event_paranoid="$PARANOID_ORIG" 2>/dev/null; then
            if [ "${FINISHED:-0}" != 1 ]; then
                FAILS+=(paranoid-restore)
                emit "PHASE: paranoid-restore FAIL"
            else
                echo "WARN: perf_event_paranoid not restored after RESULT" >&2
            fi
            return 1
        fi
    fi
    return 0
}
on_exit_paranoid() {
    local rc=$?
    restore_paranoid || exit 1
    exit "$rc"
}
trap on_exit_paranoid EXIT
if [ "$PARANOID_ORIG" -gt 1 ]; then
    sudo -n sysctl -q -w kernel.perf_event_paranoid=1 2>/dev/null || true
fi
# Seleção somente por nome canônico de fase.
is_phase_selected() {
    local o
    [ ${#ONLY_PHASES[@]} -eq 0 ] && return 0
    for o in "${ONLY_PHASES[@]}"; do
        o=$(printf '%s' "$o" | tr '[:upper:]_' '[:lower:]-')
        [ "$o" = "$1" ] && return 0
    done
    return 1
}
if [ "$STRICT" = 1 ]; then export NAM_RT_STRICT=1; fi
# Staging is run-scoped: phase appends never touch the canonical receipts. Only
# a full run whose summary+validate succeed promotes the staging files.
# Each invocation gets a distinct LONG_RUN_ID while keeping NAM_RUN_ID bound to the build.
LONG_RUN_ID="${NAM_RUN_ID}-long-${SECONDS}-$$-$(basename "$(mktemp -u XXXXXXXX)")"
RECEIPT="$LOG_DIR/long-audit-receipt.${LONG_RUN_ID}.partial.jsonl"
TEXT_RECEIPT="$LOG_DIR/long-receipt.${LONG_RUN_ID}.partial.txt"
[ ${#ONLY_PHASES[@]} -gt 0 ] && SCOPE="partial"
if [ ${#ONLY_PHASES[@]} -eq 0 ] && [ "$LONG_TARGET_DIR" = "target/long" ]; then rm -rf target/long; fi
rm -f "$RECEIPT" "$TEXT_RECEIPT"
if [ "$USE_ARTIFACT" = 1 ]; then
    [ -f "$ARTIFACT_PATH" ] || fail_precondition "--artifact especificado mas $ARTIFACT_PATH não existe."
    _hash_line=$(sha256sum "$ARTIFACT_PATH") || fail_precondition "sha256sum falhou em $ARTIFACT_PATH"
    ARTIFACT_SHA256=${_hash_line%% *}
fi
HAS_CHRT_FIFO=0
if command -v chrt >/dev/null 2>&1 && chrt -f 80 true >/dev/null 2>&1; then HAS_CHRT_FIFO=1; fi
ensure_receipt_bin() {
    if [ -n "$RECEIPT_BIN" ] && [ -x "$RECEIPT_BIN" ]; then return 0; fi
    cargo build --locked --quiet --release --features testing --bin pipe_long_receipt >/dev/null 2>&1 || return 1
    RECEIPT_BIN="$CARGO_TARGET_DIR/release/pipe_long_receipt"
    [ -x "$RECEIPT_BIN" ]
}
ensure_perf_gate_bin() {
    if [ -n "$PERF_GATE_BIN" ] && [ -x "$PERF_GATE_BIN" ]; then return 0; fi
    cargo build --locked --quiet --release --features testing --bin pipe_perf_gate >/dev/null 2>&1 || return 1
    PERF_GATE_BIN="$CARGO_TARGET_DIR/release/pipe_perf_gate"
    [ -x "$PERF_GATE_BIN" ]
}
# Returns 0 available, 1 kernel/security unsupported, 2 probe failure/tool error.
probe_io_uring_capability() {
    local to="$1" bin="${CARGO_TARGET_DIR}/debug/io_uring_probe" rc=0
    cargo build --locked --quiet --bin io_uring_probe >/dev/null 2>&1 || return 2
    run_cmd "$to" "$bin" >/dev/null 2>&1; rc=$?
    return "$rc"
}
emit_text() { printf '%s\n' "$*" | tee -a "$TEXT_RECEIPT" || { FAILS+=(text_receipt); LONG_RECEIPT_FAILED=1; }; }
run_cmd() { local to="$1"; shift; timeout --kill-after=30 "$to" "$@"; }
run_rt_cmd() {
    local to="$1"; shift
    if ! ensure_perf_gate_bin; then
        pre_gap rt_perf_gate_unavailable
        run_cmd "$to" "$@"
        return
    fi
    if [ "$HAS_CHRT_FIFO" = 1 ]; then
        run_cmd "$to" "$PERF_GATE_BIN" pin -- chrt -f 80 "$@"
    else
        run_cmd "$to" "$PERF_GATE_BIN" pin -- "$@"
    fi
}
# Pre-run gaps are declared by the phase body before any test executes.
pre_gap() { PRE_GAPS+=("$1"); echo "GAP: $1"; }
# run_phase <n> <name> <timeout_s> <body>; log = target/logs/long-<name>.log.
run_phase() {
    local n="$1" name="$2" to="${NAM_PHASE_TIMEOUT_S:-$3}" body="$4"
    local id="phase$n" log="$LOG_DIR/long-$name.log" rc=0 start=$SECONDS dur pre tgt req app st gaps_out g
    local -a phase_gaps=()
    if ! is_phase_selected "$name"; then
        emit "PHASE: $name SKIPPED"
        local skip_rc=0
        "$RECEIPT_BIN" append --phase-id "$id" --name "$name" --status SKIPPED --duration-ms 0 \
            --out "$RECEIPT" ${ARTIFACT_SHA256:+--artifact-sha256 "$ARTIFACT_SHA256"} 2>/dev/null || skip_rc=$?
        [ "$skip_rc" -eq 0 ] || [ "$skip_rc" -eq 10 ] || { LONG_RECEIPT_FAILED=1; FAILS+=("$id"); }
        return 0
    fi
    CUR_LOG="$log"; PRE_GAPS=(); TGTS=(); REQS=(); NOT_RUN=0
    emit "PHASE: $name"
    "$body" "$to" >"$log" 2>&1 || rc=$?
    dur=$(( (SECONDS - start) * 1000 ))
    pre=$(IFS=,; printf '%s' "${PRE_GAPS[*]-}")
    if [ "$NOT_RUN" = 1 ]; then
        gaps_out=$("$RECEIPT_BIN" append --phase-id "$id" --name "$name" --status SKIPPED \
            --duration-ms "$dur" --gaps "$pre" --log "$log" --out "$RECEIPT" \
            ${ARTIFACT_SHA256:+--artifact-sha256 "$ARTIFACT_SHA256"} 2>/dev/null)
    else
        tgt=$(IFS=,; printf '%s' "${TGTS[*]-}")
        req=$(IFS=,; printf '%s' "${REQS[*]-}")
        gaps_out=$("$RECEIPT_BIN" append --phase-id "$id" --name "$name" --from-log "$log" \
            --rc "$rc" --duration-ms "$dur" --gaps "$pre" --require "$req" \
            --require-target "$tgt" --out "$RECEIPT" \
            ${ARTIFACT_SHA256:+--artifact-sha256 "$ARTIFACT_SHA256"} 2>/dev/null)
    fi
    app=$?
    case "$app" in
        0) st=PASS ;;
        10) st=GAP ;;
        11) st=FAIL ;;
        *) st=ERROR; LONG_RECEIPT_FAILED=1; FAILS+=("$id") ;;
    esac
    while IFS= read -r g; do
        if [ -n "$g" ]; then phase_gaps+=("${g#GAP }"); GAPS+=("${g#GAP }"); fi
    done <<<"$gaps_out"
    case "$st" in
        PASS) emit "PHASE: $name PASS log=$log" ;;
        GAP)
            emit "PHASE: $name GAP $(IFS=,; printf '%s' "${phase_gaps[*]}")"
            [ "$name" = "offline-parity" ] && echo 'export NAM_CORE_RENDER_BIN="$(cd <engine> && utils/ensure_namcore_render.sh | tail -n1)"'
            ;;
        FAIL) FAILS+=("$id"); emit "PHASE: $name FAIL rc=$rc log=$log"; tail -n 40 "$log" >&2 ;;
    esac
    if [ "$st" != ERROR ]; then
        local env_sfx=""
        [ -f "$log" ] && env_sfx=$(grep -oE '\benv=[^ ]+' "$log" | head -n1 || true)
        emit_text "PHASE${n}: $st log=$log duration_ms=$dur${env_sfx:+ $env_sfx}"
    fi
}
# ── Phase bodies (return 0 when the commands succeeded, 1 otherwise) ─────────
body_catch_all() {
    run_cmd "$1" cargo test --locked --features testing --release --no-fail-fast
}
body_soak() {
    local to="$1" rc=0
    if [ -f tests/soak_extended.rs ]; then
        run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
            --test soak_extended -- --ignored --nocapture --test-threads=1 || rc=1
        TGTS+=(tests/soak_extended.rs); REQS+=(soak_320k soak)
    else
        pre_gap soak_extended_harness_missing
    fi
    # `--ignored` also runs swap_soak_extended_concurrent_stress (10× soak), so it is
    # covered here and intentionally not repeated in the heap-audit phase.
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test swap_stress -- --ignored --nocapture --test-threads=1 || rc=1
    TGTS+=(tests/swap_stress.rs)
    return "$rc"
}
body_heap_audit() {
    local to="$1" rc=0 f name
    for f in tests/*.rs; do
        grep -qE '#!?\[cfg\((all\()?feature = "heap-audit"' "$f" || continue
        name=$(basename "$f" .rs)
        case "$name" in
            swap_stress|oversampling_latency|oversampling_fallbacks|musical_gate_parity_test|cabinet_slot_and_bypass_test) ;;
            *) echo "ERROR: tests/$name.rs has feature = \"heap-audit\" but is not listed in body_heap_audit" >&2; return 1 ;;
        esac
    done
    run_cmd "$to" cargo test --locked --features "testing heap-audit" --release --no-fail-fast \
        --lib -- --nocapture || rc=1
    run_cmd "$to" cargo test --locked --features "testing heap-audit" --release --no-fail-fast \
        --test swap_stress --test oversampling_latency --test oversampling_fallbacks --test musical_gate_parity_test --test cabinet_slot_and_bypass_test -- --nocapture || rc=1
    TGTS+=("unittests src/lib.rs" tests/swap_stress.rs tests/oversampling_latency.rs tests/oversampling_fallbacks.rs tests/musical_gate_parity_test.rs tests/cabinet_slot_and_bypass_test.rs)
    return "$rc"
}
body_rt_deadline() {
    local to="$1"
    if [ ! -f tests/rt_metrics.rs ]; then NOT_RUN=1; pre_gap rt_metrics_harness_missing; return 0; fi
    run_cmd "$to" cargo test --locked --features testing --release --no-run --test rt_metrics || return 1
    if [ "$USE_ARTIFACT" = 1 ]; then
        local pre_hash post_hash
        pre_hash=$(sha256sum "$ARTIFACT_PATH") || return 1
        [ "${pre_hash%% *}" = "$ARTIFACT_SHA256" ] || { echo "ARTIFACT SHA mismatch before rt-deadline" >&2; return 1; }
        NAM_ARTIFACT_BIN="$ARTIFACT_PATH" NAM_ARTIFACT_SHA256="$ARTIFACT_SHA256" NAM_RT_REQUIRE_ARTIFACT=1 \
            run_rt_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
                --test rt_metrics -- deadline --ignored --nocapture --test-threads=1 || return 1
        post_hash=$(sha256sum "$ARTIFACT_PATH") || return 1
        [ "${post_hash%% *}" = "$ARTIFACT_SHA256" ] || { echo "ARTIFACT SHA mismatch after rt-deadline" >&2; return 1; }
        REQS+=(rt_deadline rt_deadline_full rt_deadline_binary)
    else
        run_rt_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
            --test rt_metrics -- deadline --ignored --nocapture --test-threads=1 --skip rt_deadline_artifact_binary || return 1
        REQS+=(rt_deadline rt_deadline_full)
    fi
}
body_rt_jitter() {
    local to="$1"
    if [ ! -f tests/rt_metrics.rs ]; then NOT_RUN=1; pre_gap rt_metrics_harness_missing; return 0; fi
    run_rt_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test rt_metrics -- jitter --ignored --nocapture --test-threads=1 || return 1
    REQS+=(rt_jitter)
}
body_concurrency() {
    local to="$1"
    if [ ! -f tests/rt_metrics.rs ]; then NOT_RUN=1; pre_gap rt_metrics_harness_missing; return 0; fi
    # `rt_cell_` is the RT coverage-cell family (ignored, long): without this
    # filter `rt_cell_coupled_1x2_and_stereo_ir_finite` had no runner.
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test rt_metrics -- concurrent rt_cell_ --ignored --nocapture --test-threads=1 || return 1
    REQS+=("concurrency_stress|model_check|concurrent|spsc_throughput|rt_cell_coupled_1x2_and_stereo_ir_finite")
}
body_endurance() {
    local to="$1"
    if [ ! -f tests/endurance.rs ]; then NOT_RUN=1; pre_gap endurance_harness_missing; return 0; fi
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test endurance -- --ignored --nocapture --test-threads=1 || return 1
    TGTS+=(tests/endurance.rs); REQS+=(endurance_real)
}
body_pw_resilience() {
    local to="$1"
    # Exactly the four non-ignored pw_integration tests (excluded from catch-all).
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test pw_integration -- --nocapture --test-threads=1 \
        private_pw_starts_and_dies_cleanly test_pipewire_bounded_reconnect_recovers_audio_after_daemon_restart \
        test_pipewire_reconnect_exhaustion_terminates_with_error test_pipewire_fail_fast_stream_error_terminates_within_sla || return 1
    REQS+=("daemon_bounce_reconnect|daemon_bounce_exhaustion|daemon_bounce_failfast|pw_private_daemon")
}
body_pw_live() {
    local to="$1"
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test pw_integration --test service_resilience -- \
        --ignored --test-threads=1 --nocapture || return 1
    TGTS+=(tests/pw_integration.rs tests/service_resilience.rs)
    REQS+=(pipewire_contract_validator sigterm_acceptance double_signal)
}
body_recording() {
    local to="$1" probe_rc=0
    probe_io_uring_capability "$to"; probe_rc=$?
    case "$probe_rc" in
        0) ;;
        1) NOT_RUN=1; pre_gap recording_io_uring_kernel_unsupported; return 0 ;;
        *) return 1 ;;
    esac
    if ! command -v pipewire >/dev/null 2>&1 || ! command -v pw-play >/dev/null 2>&1 || ! command -v pw-link >/dev/null 2>&1; then
        NOT_RUN=1; pre_gap recording_pipewire_daemon_unavailable; return 0
    fi
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test recording --test recording_fault_injection --test cabinet_stereo_ir_mono_amp_test -- --ignored --test-threads=1 --nocapture || return 1
    TGTS+=(tests/recording.rs tests/recording_fault_injection.rs tests/cabinet_stereo_ir_mono_amp_test.rs)
    REQS+=(record_e2e)
}
body_offline_parity() {
    local to="$1"
    if [ -z "${NAM_CORE_RENDER_BIN:-}" ] || [ ! -x "${NAM_CORE_RENDER_BIN:-}" ]; then
        if [ "$STRICT" = 1 ]; then
            NOT_RUN=1; pre_gap offline_parity:missing_cpp_oracle; return 0
        fi
        pre_gap offline_parity:missing_cpp_oracle
    else
        [ "$STRICT" = 1 ] && export NAM_REQUIRE_CPP_ORACLE=1
    fi
    run_cmd "$to" cargo test --locked --features testing --release --no-fail-fast \
        --test pipe_offline_parity -- --ignored --nocapture --test-threads=1 || return 1
    TGTS+=(tests/pipe_offline_parity.rs)
    REQS+=("offline_parity_*")
    if [ "$USE_ARTIFACT" = 1 ]; then
        run_cmd "$to" "$ARTIFACT_PATH" --diagnose || return 1
        echo "# artifact smoke: $ARTIFACT_PATH sha256=$ARTIFACT_SHA256"
    fi
}
ensure_receipt_bin || { echo "ERRO: pipe_long_receipt indisponível" >&2; LONG_RECEIPT_FAILED=1; FAILS+=("receipt-bin"); }
emit_text "SUITE: tests-long"
emit_text "RUN_ID: $NAM_RUN_ID"
emit_text "LONG_RUN_ID: $LONG_RUN_ID"
emit_text "STRICT: $STRICT"
emit_text "NAM_RT_STRICT: ${NAM_RT_STRICT:-0}"
MODE="full"
[ ${#ONLY_PHASES[@]} -gt 0 ] && MODE="partial"
emit_text "MODE: $MODE"
emit_text "SOAK_PURPOSE: accelerated_timeline — compressed timeline (320k blocks), fail-closed validation windows"
emit_text "ENDURANCE_PURPOSE: real_wall_clock — wall-clock (NAM_ENDURANCE_SECONDS), fail-closed windows"
run_phase 0 catch-all 900 body_catch_all
run_phase 1 soak 1800 body_soak
run_phase 2 heap-audit 1800 body_heap_audit
run_phase 3 rt-deadline 900 body_rt_deadline
run_phase 4 rt-jitter 900 body_rt_jitter
run_phase 5 concurrency 900 body_concurrency
run_phase 6 endurance 1800 body_endurance
run_phase 7 pw-resilience 900 body_pw_resilience
run_phase 8 pw-live 900 body_pw_live
run_phase 9 recording 1200 body_recording
run_phase 10 offline-parity 900 body_offline_parity
if [ "$LONG_RECEIPT_FAILED" -eq 0 ] && [ "$USE_ARTIFACT" = 1 ]; then
    if ! "$RECEIPT_BIN" verify-artifact --out "$RECEIPT" --artifact "$ARTIFACT_PATH" \
        >"$LOG_DIR/tests-long-verify-artifact.log" 2>&1; then
        GAPS+=("artifact:sha_mismatch"); FAILS+=(artifact_binding)
    fi
fi
if [ ${#ONLY_PHASES[@]} -eq 0 ] && [ "$LONG_RECEIPT_FAILED" -eq 0 ]; then
    "$RECEIPT_BIN" summary --out "$RECEIPT" >/dev/null 2>&1 || FAILS+=(summary)
fi
val_args=(--out "$RECEIPT")
[ "$STRICT" = 1 ] && val_args+=(--strict)
if [ ${#ONLY_PHASES[@]} -eq 0 ] && [ "$LONG_RECEIPT_FAILED" -eq 0 ]; then
    "$RECEIPT_BIN" validate "${val_args[@]}" >"$LOG_DIR/tests-long-validate.log" 2>&1 \
        || FAILS+=(receipt_validation)
fi
if [ ${#ONLY_PHASES[@]} -gt 0 ]; then SCOPE=partial; subset_tag=$(IFS=+; printf '%s' "${ONLY_PHASES[*]}"); emit "PHASE: phase-selection PASS only-subset:$subset_tag"; fi
restore_paranoid || true
for g in ${GAPS[@]+"${GAPS[@]}"}; do emit_text "GAP: $g"; done
if [ ${#FAILS[@]} -gt 0 ]; then emit_text "OVERALL: FAILED"
elif [ ${#ONLY_PHASES[@]} -gt 0 ]; then emit_text "OVERALL: PARTIAL (--only: recibo sem overall, não certificável)"
elif [ ${#GAPS[@]} -gt 0 ]; then emit_text "OVERALL: COMPLETED_WITH_GAPS"
else emit_text "OVERALL: PASSED"; fi
if [ ${#ONLY_PHASES[@]} -eq 0 ] && [ "$LONG_RECEIPT_FAILED" -eq 0 ] && [ ${#FAILS[@]} -eq 0 ]; then
    # Bind the text view to the exact finalized JSONL payload before promotion
    # so mixed pairs across distinct runs of the same build are rejected.
    _jsonl_hash_line=$(sha256sum "$RECEIPT") || {
        FAILS+=(receipt_publish); emit "PHASE: receipt-publish FAIL (sha256sum failed)"
    }
    if [ ${#FAILS[@]} -eq 0 ]; then
        emit_text "LONG_JSONL_SHA256: ${_jsonl_hash_line%% *}"
    fi
    # Snapshot both prior canonical receipts before replacing either. Two
    # renames are not a single crash-atomic filesystem transaction.
    prev_text_bak=""
    prev_jsonl_bak=""
    if [ ${#FAILS[@]} -eq 0 ] && [ -e "$TEXT_RECEIPT_FINAL" ]; then
        prev_text_bak="$LOG_DIR/.long-receipt.prev.${LONG_RUN_ID}.txt"
        cp -fp "$TEXT_RECEIPT_FINAL" "$prev_text_bak" || {
            FAILS+=(text_receipt_publish); emit "PHASE: text-receipt-publish FAIL (backup failed)"
        }
    fi
    if [ ${#FAILS[@]} -eq 0 ] && [ -e "$RECEIPT_FINAL" ]; then
        prev_jsonl_bak="$LOG_DIR/.long-audit-receipt.prev.${LONG_RUN_ID}.jsonl"
        cp -fp "$RECEIPT_FINAL" "$prev_jsonl_bak" || {
            FAILS+=(receipt_publish); emit "PHASE: receipt-publish FAIL (backup failed)"
            [ -n "$prev_text_bak" ] && rm -f "$prev_text_bak"
        }
    fi
    if [ ${#FAILS[@]} -eq 0 ]; then
        if mv -f "$TEXT_RECEIPT" "$TEXT_RECEIPT_FINAL"; then
            emit "PHASE: text-receipt-publish PASS log=$TEXT_RECEIPT_FINAL"
            if mv -f "$RECEIPT" "$RECEIPT_FINAL"; then
                emit "PHASE: receipt-publish PASS log=$RECEIPT_FINAL"
                [ -n "$prev_text_bak" ] && rm -f "$prev_text_bak"
                [ -n "$prev_jsonl_bak" ] && rm -f "$prev_jsonl_bak"
            else
                FAILS+=(receipt_publish); emit "PHASE: receipt-publish FAIL"
                if [ -n "$prev_text_bak" ]; then
                    mv -f "$prev_text_bak" "$TEXT_RECEIPT_FINAL" || emit "PHASE: text-receipt-rollback FAIL"
                else
                    rm -f "$TEXT_RECEIPT_FINAL" || true
                fi
                if [ -n "$prev_jsonl_bak" ]; then
                    mv -f "$prev_jsonl_bak" "$RECEIPT_FINAL" || emit "PHASE: jsonl-receipt-rollback FAIL"
                fi
            fi
        else
            FAILS+=(text_receipt_publish); emit "PHASE: text-receipt-publish FAIL"
            [ -n "$prev_text_bak" ] && rm -f "$prev_text_bak"
            [ -n "$prev_jsonl_bak" ] && rm -f "$prev_jsonl_bak"
        fi
    fi
fi
finish
