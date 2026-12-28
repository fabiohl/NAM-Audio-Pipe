<!--
SPDX-License-Identifier: GPL-3.0-or-later
Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
-->

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.3.0] - 2026-12-28

### Added [1.3.0]

- **Dynamic audit & fuzzing suite (`utils/dynamic-audit.sh`, `fuzz/`):** replaced `miri-audit.sh` with `utils/dynamic-audit.sh` covering strict-provenance Miri, ASan (`-Zbuild-std`), TSan (7 targets including `tsan-rt-concurrency`), and 3 `cargo-fuzz` targets (`fuzz_cli_args`, `fuzz_cab_asset`, `fuzz_pw_log_and_metadata` via `src/testing/fuzz_hooks.rs`, curated seeds and dictionaries), alongside the 4-leg `dynamic-audit` job in `.github/workflows/long.yml`.
- **Release engine provenance & trigger/fault hardening:** added `pipe_long_receipt engine-check [--strict]` to `utils/build-release.sh --strict`, explicit dirty-tree refusal reasons in `pipe_perf_gate contract --save`, `ArmedTrigger` RAII loop teardown guard (`PlaybackTriggerSlot`, #3), `PersistentFaultGuard` / `OffRtBoxSlot`, and `PlaybackLimiterControl` rate/effective-limit tracking.
- **Production-default chain oracle:** `tests/pipe_chain_absolute_latency.rs` adds a 48 kHz native zero-shift case with `GateConfig::default_on` + Musical gate (open window), 5 Hz DC blocker, 20 Hz input/output gain-smoothing ramp, mono WAV cabinet IR latency (128 samples), and distinct DualMono L/R channels against the f64 oracle (measured ESR `3.343e-12` L / `1.070e-10` R, gate `1e-6`). `RtSwapHarness::new_production_defaults` keeps the production stages opt-in for tests while legacy harness constructors stay unchanged.
- **Concurrent-instance isolation acceptance:** `test_two_concurrent_instances_isolated_teardown` now snapshots input/playback identity, owner PID, volume and mute before/during/after; covers a failing third instance and a frozen (`SIGSTOP`) target window; and `test_pw_owned_node_rejects_ambiguous_and_missing_identity` proves ambiguous node identity is rejected.
- **Long QA on Linux aarch64:** `long.yml` runs the hosted long suite on `ubuntu-26.04-arm` in parallel with x86-64-v3, using the identical phase list and an independent PipeWire graph per leg.
- **Per-sample gain smoothing:** `ParamSmoother` ramps for input trim, output trim and model input/output calibration, removing clicks on runtime changes and model swaps.
- **Engine signal conditioning integrated in the RT path:** 5 Hz post-IR `DcBlocker`, stereo-aware `IrLevelPolicy` (new `loudness-normalized` default and `rms`), and playback-only `OutputLimiter` (`soft-clip` default, `true-peak`, `clamp`, `off`). The recording tap remains upstream of the limiter, so `--record` stays raw float.
- **Stereo WAV cabinet IRs:** left/right channels are resampled and level-policy-calibrated independently.
- **`--strict-calibration`:** missing requested metadata fails with exit code 3; the default is now a warning plus unity fallback so missing metadata never blocks audio.

### Changed [1.3.0]

- **Core engine upgrade to `NeuralAmpModeler-rs` v5.0.0 (`crates.io`):** moved root `Cargo.toml` off the local `[patch.crates-io]` override to consume `NeuralAmpModeler-rs` `5.0.0` from `crates.io` (`variables.env` retains `ENGINE_TAG="v5.0.0"` and `ENGINE_COMMIT` for CI sibling checkouts), and removed the obsolete `dual-mono` Cargo feature in favor of runtime `ChannelMode` selection.
- **Complete Rustdoc & docs-as-code alignment:** added missing `///` documentation across all public library items (`0` `missing_docs` warnings and `0` unresolved doc links) and synchronized `README.md`, `docs/architecture.md`, `docs/testing.md`, and `.github/PULL_REQUEST_TEMPLATE.md`.
- **Module layout refactor (no API/behavior change):** extracted focused submodules from the recent monolithic modules: `pw_host/rt_log_ring.rs` (`RtLogRecord` in `rt_log_ring/record.rs`), `standalone/setup.rs` (`setup/{cabsim,model}.rs`, including `load_initial_cabsim`/`load_initial_cabinet` and model load/hint resolution), `standalone/cli_domain.rs` (`cli_domain/{gate,help,output,paths,policies,validators}.rs`), `recording/pool.rs` (`pool/{producer,consumer}.rs`), `recording/writer.rs` (`writer/{sink,wav}.rs`), `receipt/ab_opt.rs` (`ab_opt/{decision,metrics,provenance}.rs`), `receipt/release.rs` (`release/{audit,certify,model}.rs`), `pw_host/rt_callback/harness.rs` (`harness/{producer,rt_side}.rs`), `bin/pgo_workload.rs` (`pgo_workload/{cli,models,receipt,runner}.rs`), and `bin/pipe_long_receipt.rs` (`pipe_long_receipt/build_receipt.rs`). Public module-root re-exports and test entry points are unchanged.
- **Capture and playback hot path split:** `process_dsp_buffer` drops `#[inline(always)]` (`#[inline]`), which halves its emitted instructions (68 → 38 in the unstripped release A/B). `run_capture_dsp_pipeline` keeps `#[inline(always)]`: the relaxed variant grew the capture closure (7288 → 7796 instructions), so the inline attribute stays as measured. The capture contract-violation fallback is an out-of-line `#[cold]` function. Input-gain and calibration smoothing use the engine's block kernels, and the post-cabinet output/calibration gains take a block-constant path when both smoothers are settled (bit-identical to the per-sample product; the ramp stays per-sample). Measured capture path (`capture_dsp_pipeline` + `process_dsp_buffer`): 7288 → 6906 instructions; spills 778 → 804 (not reduced).
- **CI governance harmonized with NAM-Plug:** shared setup moved into composite actions (`.github/actions/{load-env,engine-checkout,record-provenance}`); the lint and quick matrices keep their historical check names. `lints.sh` gains the `cross_target_check` phase (x86_64 ↔ aarch64, declared GAP when the target sysroot is absent) and the `rt_alloc_scan` phase (`utils/verify_no_rt_alloc.sh` + `utils/rt_alloc_scan.awk`, scanning `rt_callback/`, `output_pw/`, `recording/pool/` + `recording/pool.rs`, `stream_status/` + `stream_status.rs`, and `rt_log_ring/record.rs`).
- **Build profiling signal:** `utils/build-release.sh` drives the BOLT profile with a 1 kHz sine at −18 dBFS instead of digital silence, so the DSP path is exercised rather than short-circuited.
- **Polyphase (SRI) oversampling bank adoption documented:** `docs/architecture.md` §6.2.1 describes the off-RT bank construction and SPSC delivery, the lock-free swap and the retired bank handing over to the three-tier GC cascade as `GcItem::SriBankPair` (no `drop()` on the RT thread), the Zero-Touch `Off` path, coupled `(1,2)` support and `(2,1)`/`(2,2)`/`Linear` fallback (D1), the fail-closed behavior on allocation failure (D4) with the measured `memory_bytes()` footprint logged on success, and the latency publication through `SPA_PARAM_ProcessLatency`.
- **`x4` phase-plane transposition is now a full 4x4 SIMD transpose:** the engine's `deinterleave_x4` / `reinterleave_x4` kernels consume 16 interleaved samples per iteration and write each phase plane with contiguous 128-bit stores instead of the previous broadcast-plus-scalar-store scheme. The transposition is a pure permutation, so the audio output is bit-identical to the scalar reference for every block length. Measured on an isolated core of the reference host: deinterleave −34.0%, reinterleave −20.6%. The `Off` path and the legacy rate-shifting path are untouched.
- **RT-thread log without a seat is discarded and counted:** a thread marked as real-time whose role has no installed log seat (for example, when the playback drainer fails to spawn) no longer reaches `vsnprintf` or `log::*`; the event is counted in `pw_log_dropped` instead. Explicit `NAM_PW_LOG_SYNC=1` rollback behavior is unchanged.
- **Loader error hint for E1309 (`SequentialSampleRateMismatch`):** `model_load_hint` in `src/standalone/setup/model.rs` now maps this code to a dedicated remediation hint (re-export with consistent sample rates across nested submodels) instead of falling through to the generic message. Unknown codes still fall back to the generic hint; no change to the audio path or to any other hint.
- **Scientific defaults:** `--gate-mode musical`, gate threshold `-70 dB`, `--ir-level-policy loudness-normalized`, `--output-limit soft-clip`.
- **Banner signal chain:** startup banner prints `In … dB → Gate … → Model → Cab (IR: …) → DC 5 Hz → Out … dB → Limit …`.
- **True-peak latency is published:** `OutputLimiter::latency_samples()` is added to SPA latency/PDC only for `--output-limit true-peak`.
- **Help text and README** document the new policies, defaults and exit-code behavior.

### Fixed [1.3.0]

- **Playback DSP read-block fix:** `playback_dsp_cycle` adjusts read-block sizing and silence delivery cleanly under bridge read variations.
- **Fail-closed resampler rebuild:** when a host-rate rebuild fails, the output stays muted until the host rate returns to the active resampler or a different rate is negotiated, instead of running the previous resampler at the wrong rate. A failed rate is not retried automatically, and the diagnostic now states the mute. Covered by `tests/resampler_rate_transitions.rs` at 44.1, 48 and 96 kHz (frame accounting and a DC oracle for the active model).
- **Playback mute releases stale audio:** a bridge block published before a mute is discarded on the first unmuted quantum, so it can no longer reappear after the output is reopened.
- **Oversampling rebuild rearm:** a rejected scratch-size request is retired with the lost-wakeup guard, and the guard reads the generation after an Acquire fence, so a newer request published during the clear is not lost.
- **No `free()` on the RT panic path:** a panic captured by `run_rt_callback_body` forgets its payload instead of dropping it, so `free@GLIBC`/`free@plt` no longer appear in the `playback_dsp_cycle` and `process_dsp_buffer` codegen; the matching exceptions are removed from `utils/codegen-profile.json`.
- **Output buffer is dequeued before the bridge is read:** a missing PipeWire output buffer no longer consumes a bridge block. The bridge front-buffer is copied straight into the dequeued SPA buffer, and a bridge miss writes silence into that same buffer without a second dequeue.
- **Tail-latency statistics are gated by sample count:** every playback callback is measured in testing and heap-audit builds. `pw_integration` requires at least 500 E2E samples for p99 and reports `p999_ns=insufficient_samples` / `p999_exact_ns=insufficient_samples` below 1000 samples.
- **Test-suite coverage gaps closed:** `rt_cell_coupled_1x2_and_stereo_ir_finite` (previously ignored with no runner) runs in the concurrency phase; the four non-ignored `pw_integration` daemon tests run once in `pw-resilience` instead of twice; the heap-audit allowlist detects only real `heap-audit` cfg gates.
- **Release build on aarch64:** `utils/build-release.sh` no longer applies `-Ctarget-cpu=x86-64-v3` on non-x86_64 hosts. The `.cargo/config.toml` scope (`cfg(target_arch = "x86_64")`) was lost by the rustflags extraction, and on aarch64 an explicit `target-cpu` discards the default target features, making the engine fail with `NeuralAmpModeler-rs requires NEON on aarch64`.
- **Host-qualified long QA parity gate on aarch64:** `tests/pipe_offline_parity.rs` keeps the engine contract envelope on x86_64 and applies a dedicated `1.0e-10` ESR gate to the native-rate (48 kHz) LSTM case on aarch64. The full production chain measured `2.719e-11` (SNR 105.66 dB) on `ubuntu-26.04-arm` versus `1.115e-11` on x86-64-v3; the engine f64 baselines are host-stable (the aarch64 contract matches x86), so the difference is the Pipe chain's host-specific f32 floor. A1/A2 and the 44.1/96 kHz gates are unchanged.
- **Playback callback has its own RT role:** a playback callback running off the capture RT thread is granted the playback role (at most one live thread), which routes its PipeWire log events through a dedicated ring and drainer instead of sharing the capture producer; deferred panic reports share the single first-panic-wins slot with capture (no allocation on RT). Divergence telemetry is unchanged.
- **Stereo WAV cabinet impulse responses are now preserved in the right channel when the amp output is mono.** Previously the left IR was convolved once and mirrored into the right output (including during gate-closed tail drain and the `--record` feed). Now distinct L/R IRs (detected bitwise after level-policy calibration at load time, stored as `ir_is_mono` on `CabSimPair`) convolve both adapters even for mono amp output (two convolutions, by design); bit-identical L/R IRs keep the previous single-convolution mirror path. Mono-IR output is unchanged bit for bit.
- **Cabinet post-stack `head` coverage corrected:** integration tests now use a well-formed `1→1` WaveNet head fixture (accepted) and separately assert fail-closed rejection of an unbuildable head weight stream, replacing a malformed fixture that made the old rejection assertion pass for the wrong reason.
- **Global model-state test isolation:** `test_load_initial_model_none` now takes `GLOBAL_MODEL_STATE_TEST_LOCK`, preventing parallel `--lib` tests from zeroing `ACTIVE_MODEL_MEMORY_BYTES` while `amp_geometry_setup_and_callback_containment` asserts preservation.
- **IR policy parity with the engine:** standalone and plugin now share the same continuous loudness/RMS/peak/preserved/legacy implementations.
- **Missing calibration metadata no longer terminates startup** in the default configuration.

## [1.2.0] - 2026-11-24

Version 1.2.0 integrates the `NeuralAmpModeler-rs` v4.0.0 core DSP engine, expands cabinet and gate capabilities (`.nam`/`.namb` cabinet slots, WaveNet head support, musical noise gate, input calibration, `--ir-level-policy`, and playback-only `--output-limit`), upgrades the Flatpak runtime to Freedesktop SDK 26.08, modularizes telemetry and host internals, and hardens the release certification and real-time QA pipeline.

### Added [1.2.0]

- **Cabinet Slot & Level Policy Controls:** Support for WAV, `.nam`, and `.namb` cabinet payloads (`--cab-bypass`) alongside explicit `--ir-level-policy` modes (`peak-normalized`, `preserved`, `legacy-nam-plugin`).
- **Musical Gate, Calibration & Output Safety:** Added `--gate-mode` (musical noise gate), `--calibrate-input` / `--input-calibration-level`, `--output-mode`, and playback-only `--output-limit` clamping for PipeWire monitoring.
- **Per-Generation Capture Timestamping & Miss Classification:** Synchronized capture-to-playback latency telemetry per delivered generation (`playback_last_capture_tsc`, `playback_early_callbacks`, `playback_muted_callbacks`) and added `build-status` plus partial-scope handling in `pipe_long_receipt`.
- **Actionable Model Load Hints:** Mapped `NamErrorCode` loader failures in `src/standalone/setup.rs` to targeted remediation hints for invalid versions, architectures, activations, sample rates, and weight counts.
- **Modular Telemetry, Cabinet, Handler & Writer Submodules:** Extracted `LatencyHistogramView`, `LatencySummary`, `GateTransitionThrottle`, `LatchedSignal`, `TelemetryLatches`, and `PollState` (`src/standalone/rt_setup/telemetry/state.rs`), alongside dedicated submodules under `src/standalone/cabinet/`, `src/standalone/pw_host/handlers/`, `src/recording/writer.rs`, and `src/testing/`.

### Changed [1.2.0]

- **Core Engine Upgrade to `NeuralAmpModeler-rs` v4.0.0:** Updated `Cargo.toml`, `Cargo.lock`, and `variables.env` to consume `NeuralAmpModeler-rs` `4.0.0` from `crates.io`, enabling WaveNet head support and updated prewarm calibration.
- **Flatpak Runtime Migration to Freedesktop SDK 26.08:** Upgraded `packaging/flatpak/io.github.fabiohl.NAMAudioPipe.yml` and `utils/build-release.sh` to target `org.freedesktop.Platform//26.08` and `org.freedesktop.Sdk//26.08`, leveraging glibc 2.44, PipeWire 1.6.x client IPC, and Wayland 1.26.
- **A/B Ceremony LBR Fallback & Codegen Gates:** Added `llvm-bolt -instrument` + `merge-fdata` fallback in `utils/ab-opt-ceremony.sh` when hardware LBR is unavailable, marked `conv_engine` optional in `utils/codegen-profile.json` (inlined under PGO), added `spills_lt` stack-spill and `unwind-cold` landing-pad exclusions in `utils/dsp-hotpath-filter.py`, and calibrated the post-warmup RSS drift bound (`512 KiB`) in `tests/soak_extended.rs` and `tests/endurance.rs`.
- **Documentation & Community Templates:** Documented deliberate DSP architectural boundaries (omission of built-in tone stack and post-cabinet DC filter), refreshed GitHub issue/PR templates, and synchronized `README.md`, `docs/`, and Flatpak AppStream metadata.

### Fixed [1.2.0]

- **Release Ceremony Strict Certification:** Enforced `--strict` flag propagation in the release ceremony runner when invoking `utils/build-release.sh --strict --certify --install`, ensuring that `release-receipt.json` accurately asserts `strict_mode: true`.
- **Hardware PMU Counters in Long Audit Suite:** Added automatic elevation (`kernel.perf_event_paranoid = 1`) and fail-safe restoration via EXIT trap in `utils/tests-long.sh`, preventing `EACCES (Permission denied)` when accessing PMU cycle and instruction counters for real-time IPC calculation.
- **Zero Page Faults & Compaction Tolerance in RT Harnesses:** Hardened real-time deadline, jitter, soak, and endurance harnesses (`tests/rt_metrics.rs`, `tests/endurance.rs`, `tests/soak_extended.rs`) with `configure_process_wide()`, 256 KiB stack prefaulting, post-warmup `rusage` alignment, clean final-gate shutdown ordering, and a calibrated `MAX_COMPACTION_MINOR_FAULTS` bound (64) when `mlockall` succeeds under Linux `compact_unevictable_allowed=1`.
- **Release Chain & Ceremony Diagnostics:** Aligned `README.md`, `docs/testing.md`, and `docs/architecture.md` on `--strict --certify --install`, labeled BOLT probe runs as `bolt-probe` in `utils/ab-opt-ceremony.sh`, and overwrote per-run validation logs in `utils/tests-long.sh`.

## [1.1.0] - 2026-11-07

Version 1.1.0 integrates the `NeuralAmpModeler-rs` v2.0.0 engine core, implements real-time PipeWire SPA latency reporting with live graph feedback, and introduces an automated A/B optimization ceremony (Plain vs. PGO vs. LLVM BOLT) with formal promotion proofs. This release also decouples the host control plane into deterministic event-driven modules, hardens the asynchronous recording pool by eliminating nullable raw pointers (#2), establishes Rust-based QA receipts with end-to-end execution provenance, and documents native Linux on ARM64 platform gates.

### Added [1.1.0]

- **PipeWire SPA Latency Architecture:** Integrated native PipeWire SPA latency reporting and stream properties synchronized with the live multimedia graph (`docs/latency-spa-adr.md`). Implements bidirectional `SPA_PARAM_Latency` parsing and publishing, sample-rate vs. nanosecond evaluation invariants, and constant partition UPOLS cab-sim latency alignment.
- **A/B Optimization Ceremony Tooling:** Added `utils/ab-opt-ceremony.sh` and the `pipe_ab_opt` comparison binary backed by `src/receipt/ab_opt.rs`, generating `ab-opt-ceremony-receipt.json` with median P99 cycle evaluation across neural topologies (`wavenet_a1`, `wavenet_a2`, `lstm`) and an explicit 1.0% promotion margin rule across optimization tiers.
- **Engine Dependency Pinning:** Added `variables.env` as the authoritative single source of truth for upstream/sibling `NeuralAmpModeler-rs` repository, release tag (`v2.0.0`), and pinned commit hash (`2cd14a6f8e01482440d96c32fa3911c8f6583685`) for reproducible builds.
- **Rust QA Receipts:** Long-phase receipt tooling in Rust (`pipe_long_receipt`) with `run_id` support (flags or `NAM_RUN_ID`), unified phase logging, typed validation failure reasons, and automated script-budget validation.
- **Linux on ARM (ARM64 / aarch64) Platform Documentation:** Documented native Linux on ARM platform status across `README.md` and `docs/architecture.md`. Clarified that the project maintains continuous integration on native ARM64 runners (`ubuntu-26.04-arm`) with blocking compilation and lint gates (`linux-arm64-lints`) and theoretical software compatibility, while formal bare-metal real-time audio testing and latency certification remain pending.
- **CI Provenance & Matrix:** Independent lint and quick workflow jobs, automated engine provenance logging, and adjusted long-workflow timeouts with always-uploaded gate diagnostics.

### Changed [1.1.0]

- **PipeWire Host & Control Plane Architecture:** Decoupled PipeWire host initialization, stream lifecycle, and format negotiation into dedicated modules (`spa_format.rs`, `stream_status.rs`, `os_swap.rs`, `slimmable_swap.rs`), replacing polling sleeps with deterministic event-driven control plane wakeups (`ControlPlaneWakeup`).
- **CLI Domain Extraction:** Refactored CLI argument parsing by separating domain models, path expansion, and argument validation into `src/standalone/cli_domain.rs`, streamlining `src/standalone/cli.rs`.
- **Release Pipeline Hardening:** Updated `utils/build-release.sh` to enforce ceremony proofs under `--strict`, handle automated fallback to PGO-only when BOLT does not satisfy the 1.0% promotion margin, and ensure non-recompiling `--certify` receipt reconciliation.
- **Recording & Storage Robustness:** Hardened `RecordingPool` slot pre-allocation, disk space monitoring, and chunk finalization in `src/recording/disk.rs` with safe error handling and clean teardown on termination signals (`SIGINT`, `SIGTERM`).
- **Host Memory Guard:** Enforced execution under cgroup memory containment across test and build scripts to protect the host against out-of-memory (OOM) conditions.
- **CPU Headroom Documentation:** Updated CPU headroom benchmarks and PipeWire host execution metrics in `README.md` reflecting optimized cycle consumption under modern workloads.

### Fixed [1.1.0]

- **Recording Pool Pointer Safety:** Removed nullable raw pointer (`*mut u8`) in `RecordingPool` blocks (`src/recording/pool.rs`), substituting safe references and hardened slot validation (#2).
- **Endurance Soak Test Baseline & SPSC Command Pre-Drain:** In `tests/common/swap.rs` and `tests/endurance.rs`, pre-drained pending in-flight SPSC commands before running validation callbacks to eliminate command contention/drops, and restored the canonical quiescent baseline topology (Linear A/B, CabSim None, Oversample Off) before taking final steady-state telemetry samples, ensuring first-to-last delta evaluates true memory drift rather than active model working set differences.
- **RT Environment Evidence in Long Receipts:** Updated `utils/tests-long.sh` to extract and propagate calibrated RT environment metadata (`env=...`) from phase logs into long audit text receipt lines (`PHASE<n>: ... env=...`) for end-to-end execution provenance.
- **Long Audit Evidence:** Partial `--only` runs write sibling receipts and preserve previous full audit evidence; full runs are validated via `pipe_long_receipt validate --strict`, and failed phases emit a typed `reason`.
- **PipeWire Capabilities:** Live and recording tests fail closed instead of silently passing when the PipeWire daemon, `pw-play`, or `io_uring` is unavailable; the long audit suite declares those absences as typed GAPs before running.
- **Release Provenance & Packaging:** Enforced that `--certify` never recompiles, the verifier is located without parsing help text, build and long `run_id` values are reconciled through `target/logs/build-run-id`, stale release receipts are purged before a failed certification, and `LICENSE.txt` plus the engine `NOTICE` are bundled into distribution tarballs and Flatpak.
- **CI Provenance & Matrix:** Hosted long workflow runs exclude isolated hardware phases (`rt-deadline`, `rt-jitter`) while declaring explicit GAPs, MSRV job records and uploads provenance logs, and workflow steps use pinned engine references.
- **RT Log-Ring Robustness:** Hardened atomic ring buffer boundaries and log redirection (`RtLogRing`) to prevent buffer overflows, torn log lines, or dropped logs under high-throughput logging.
- **Cab-sim Latency Tests:** Consumer tests now align with the engine's constant partition-sized priming latency (the ESR stream is compared after the full partition prefix).
- **Telemetry Startup:** Suppressed false-positive telemetry startup drops during stream initialization and updated Flatpak PipeWire permissions.

---

## [1.0.0] - 2026-10-20

### Added [1.0.0]

- **Native PipeWire Standalone Host:** Direct integration with `libpipewire-0.3` client API, processing audio over PipeWire multimedia graphs at quantum buffer sizes down to 64 samples (1.33 ms).
- **Core Neural Engine Integration:** Embedded [`NeuralAmpModeler-rs`](https://github.com/fabiohl/NeuralAmpModeler-rs) DSP core with full support for:
  - WaveNet models (A1 and A2 standard and lite profiles).
  - LSTM models (1-layer and 2-layer recurrent network topologies).
  - ConvNet and Linear FIR architectures.
  - Multi-profile `.namb` bundles.
- **Strict Real-Time Safety Guarantees:**
  - Zero heap allocations (`malloc`, `free`, `Box`, `Vec`, `String`, `Arc`) on the audio callback thread.
  - Zero mutexes, `RwLock`s, or blocking system calls on the audio loop.
  - SPSC lock-free ringbuffers and command channels with asynchronous 3-tier Garbage Collection (GC) off-RT.
  - Zero `log::*` invocations on the hot-path, utilizing atomic bitmasks (`RtStatusFlags`) and pre-allocated SPSC log rings.
  - Panic containment via `std::panic::catch_unwind` guards around RT callbacks, preventing process crashes and unfinalized recordings.
- **Cabinet IR UPOLS Convolution:**
  - Partitioned FFT convolution engine for cabinet impulse responses (`.wav`).
  - Configurable partition sizes (`32`, `64`, `128`, `256` samples) via `--cabsim-partition`, allowing custom balance between algorithmic latency and CPU utilization.
  - Optional cabinet loading mode (`--cab-optional`) to warn and continue without cab-sim if an IR is missing or unloadable.
- **Asynchronous 32-Bit Float Stereo WAV Recording:**
  - Powered by Linux `io_uring` (`tokio-uring`) without thread contention or hot-path latency spikes.
  - Automatic 4 GiB RIFF file segmentation (`_partN.wav`).
  - Noise gate silence trimming: only enqueues audio blocks when the silence gate is open.
  - Periodic WAV header sync every 3 seconds for crash durability.
  - Free disk space monitoring and low-space warnings (1 GiB / 5 min thresholds).
  - Clean finalization on termination signals (`SIGINT`, `SIGTERM`) with extended grace window (5 s).
- **Anti-Aliasing Polyphase Oversampling:**
  - Half-band polyphase FIR oversampling (`2x`, `4x`, and `off`) around the non-linear neural inference stage.
- **Adaptive Compute (Auto-Slimming):**
  - Host CPU pressure detection dynamically downgrades multi-profile `.namb` models (`--slim auto`) to prevent buffer underruns during CPU spikes.
- **Production SIMD Vectorization:**
  - Strict `x86-64-v3` architecture baseline (AVX2, FMA, BMI2) achieving < 3% DSP load of a 1.33 ms quantum.
- **Linux Low-Latency OS & Kernel Tuning:**
  - PM QoS DMA latency pinning to 0 µs (`/dev/cpu_dma_latency`).
  - Dynamic `/proc/interrupts` IRQ profiling with automatic audio thread pinning to the least-interrupted CPU core.
  - Memory locking via `mlockall(MCL_CURRENT | MCL_FUTURE)`.
  - Transparent Huge Pages (THP) disablement (`PR_SET_THP_DISABLE`).
- **Resilient Backend Lifecycle:**
  - Bounded automatic reconnection engine handling PipeWire daemon restarts (`systemctl --user restart pipewire`), suspend/resume cycles, and interface unplugging with progressive exponential backoff (6 attempts, 250 ms → 4 s, ~11.75 s budget).
  - Fail-fast mode (`--fail-fast`) and configurable reconnect budget (`--reconnect-timeout`).
- **Command-Line Interface (CLI):**
  - Polymorphic silence gate (`--gate MODE`): `on` (-70 dBFS default with 10 dB Schmitt hysteresis), `off` (pass-through), or explicit dBFS threshold (`[-96, -20] dBFS`).
  - Input staging (`-i, --input-gain`) and output staging (`-o, --output-gain`) from -20.0 to +20.0 dB.
  - Activation precision selection: `standard` (exact) vs `fast` (Padé polynomial approximations).
  - Diagnostic bundles (`--diagnose` and `--diagnose-full`) for technical support and troubleshooting.
  - Classified exit codes (`0` Clean, `1` Forced/generic, `2` Usage, `3` Model, `4` Cab IR, `5` Backend, `6` Recording).
- **Multi-Stage Compiler Optimization Pipeline (`utils/build-release.sh`):**
  - Profile-Guided Optimization (PGO) over multi-topology neural workloads.
  - Machine code basic block reordering via LLVM BOLT.
  - Automated generation of filtered DSP hotspot reports (`target/dsp_hotpath.asm`).
- **Flatpak Distribution (`io.github.fabiohl.NAMAudioPipe`):**
  - Standalone desktop application targeting `org.freedesktop.Platform` 25.08.
  - Scoped low-latency audio permissions (`--filesystem=xdg-run/pipewire-0`, `--socket=pulseaudio`, `--share=ipc`, `--device=all`, `--filesystem=home:ro`, `--filesystem=xdg-music`).
  - XDG desktop integration and complete hicolor icon theme hierarchy (SVG + 64x64 to 512x512 PNGs).

[1.2.0]: https://github.com/fabiohl/NAM-Audio-Pipe/compare/v1.1.0...v1.2.0

[1.1.0]: https://github.com/fabiohl/NAM-Audio-Pipe/compare/v1.0.0...v1.1.0

[1.0.0]: https://github.com/fabiohl/NAM-Audio-Pipe/releases/tag/v1.0.0
