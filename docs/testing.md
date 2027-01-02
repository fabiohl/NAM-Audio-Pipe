<!--
SPDX-License-Identifier: GPL-3.0-or-later
Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
-->

# Automated Test Suite & Verification Architecture - `NAM-Audio-Pipe`

This document details the automated testing architecture, verification suites, regression gates, and compiler optimization pipeline for **NAM-Audio-Pipe** ([`../`](../)).

> **Documentation Philosophy**: Source code is the primordial source of truth. This guide does not transcribe implementation details line-by-line; instead, it establishes the testing architecture, explains the *why* behind design invariants, defines critical real-time contracts, and guides developers on running and extending test suites safely.

---

## 1. Scope & Crate Features Taxonomy

`NAM-Audio-Pipe` testing relies on feature flags defined in [`Cargo.toml`](../Cargo.toml):

| Feature Flag       | Purpose                                                                                                          | Operational Scope                                                         |
|:------------------ |:---------------------------------------------------------------------------------------------------------------- |:------------------------------------------------------------------------- |
| **`default`**      | Empty default feature set. Channel topology is a runtime choice (port configuration), not a Cargo feature.       | Production builds and baseline compilation checks.                        |
| *(removed)*        | The former `dual-mono` feature was removed with engine `5.0.0`; stereo `DualMono` processing is always compiled. | Not applicable.                                                           |
| **`testing`**      | Propagates `NeuralAmpModeler-rs/testing`, `dep:serde`, `dep:sha2`.                                               | Mandatory for executing unit, integration, and verification tests.        |
| **`heap-audit`**   | Enables counting allocators to verify 0 heap allocations in RT paths.                                            | Used in the long suite's `heap-audit` phase and RT callback safety tests. |
| **`rt-hardening`** | Mirrors `NeuralAmpModeler-rs/rt-hardening` for matrix uniformity.                                                | Unconditionally active in `[dependencies]`; opt-in feature mirror.        |

### 1.1 Dependency Graph & Binary Targets

- **Engine Feature Graph**: In [`Cargo.toml`](../Cargo.toml), `NeuralAmpModeler-rs` is declared as `NeuralAmpModeler-rs = { version = "5.0.0", features = ["rt-hardening"] }` (engine default features are not disabled). The engine `5.0.0` has no `dual-mono` feature; channel topology is selected at runtime through `ChannelMode`.
- **`--no-default-features` Behavior**: The crate's `default` feature set is empty and `rt-hardening` is already enabled unconditionally in `[dependencies]`, so `--no-default-features` and default builds are equivalent; only `testing`/`heap-audit` add capability.
- **Target Declarations (`autobins = false`)**: All binary and bench targets are declared explicitly:
  - `nam-audio-pipe` (`src/main.rs`): Production standalone audio host.
  - `io_uring_probe` (`src/bin/io_uring_probe.rs`): Standalone capability probe for Linux `io_uring`.
  - `pgo_workload` (`src/bin/pgo_workload.rs` + `pgo_workload/{cli,models,receipt,runner}.rs`, `required-features = ["testing"]`): Synthetic training matrix generator for PGO.
  - `pipe_long_receipt` (`src/bin/pipe_long_receipt.rs` + `pipe_long_receipt/{append,build_receipt,release}.rs`, `required-features = ["testing"]`): Receipt generator and validator for `tests-long.sh`.
  - `pipe_perf_gate` (`src/bin/pipe_perf_gate.rs` + `pipe_perf_gate_contract.rs` + `pipe_perf_gate_contract/{schema,criterion}.rs`): CPU topology resolver and versioned Criterion contract runner for pinning RT and benchmark execution.
  - `ab_opt_bench` (`src/bin/ab_opt_bench.rs` + `ab_opt_bench/{cli,pmu,runner}.rs`, `required-features = ["testing"]`): Microarchitectural cycle evaluation harness driving the four production Pipe stages (SPA capture validation → `RtSwapHarness` DSP → recording pool → `DspBridge` playback delivery).
  - `pipe_ab_opt` (`src/bin/pipe_ab_opt.rs`): A/B optimization ceremony verdict evaluator.
  - `rt_gate` (`benches/rt_gate.rs`, `required-features = ["testing"]`): authoritative Criterion suite for the Pipe-owned RT hot paths (`PIPE_Stage`, `PIPE_Overhead`, `PIPE_FullCycle`).
  - `multichannel_gate` (`benches/multichannel_gate.rs`, `required-features = ["testing"]`): supplementary Criterion suite for standalone `1→2` amp/cabinet policies (not part of `rt_gate`).
  - `cab_stereo_ir` (`benches/cab_stereo_ir.rs`, `required-features = ["testing"]`): supplementary mono-amp mono/stereo IR cabinet-cost suite (not part of `rt_gate`).

---

## 2. Automated Test Inventory

The test architecture separates fast unit tests (verifying isolated module contracts) from integration tests (exercising the full audio graph, disk I/O, IPC, and operating system interfaces).

```text
NAM-Audio-Pipe Test Hierarchy
├── Unit Tests (src/...)
│   ├── CLI & Validation           -> Argument parsing, buffer size & gate domains
│   ├── Real-Time Setup & Hardware -> Thread priority, CPU affinity, PM QoS, activation modes
│   ├── Audio Callback (RT)        -> DSP staging, panic containment, zero-alloc, SPA buffer validation
│   ├── SPSC Resource Swaps        -> Lock-free dynamic model/IR/resampler/oversampling updates
│   ├── Host FSM & Reconnect       -> Stream state transitions, bounded backoff, ControlPlaneWakeup
│   └── Asynchronous Recording     -> Lock-free slot pool, worker lifecycle, disk serialization
└── Integration Tests (tests/...)
    ├── e2e_cli.rs                 -> Black-box subprocess CLI validation & exit codes
    ├── recording.rs               -> Bit-exact WAV persistence, zero-sample streams, io_uring
    ├── recording_fault_injection.rs -> Byte-exact PCM roundtrips, RIFF chunk walker, leak sweeps
    ├── pw_integration.rs          -> Live PipeWire context, stream binding & reconnect
    ├── service_resilience.rs      -> POSIX signal bursts, graceful finalization & fail-closed FSM
    ├── stereo_fidelity.rs         -> Bit-identical L/R channel processing & SNR oracles (> 120 dB)
    ├── activation_fidelity.rs     -> Fast Padé vs Standard activations, resampler lifecycle
    ├── cabsim_partition_latency.rs -> Decoupled CabSim partition latency verification
    ├── cabinet_stereo_ir_mono_amp_test.rs -> Mono amp + stereo WAV IR: right channel runs the right IR (drain, bypass, recording)
    ├── oversampling_latency.rs    -> Oversampling filter delay alignment and unit conversion
    ├── pipe_offline_parity.rs     -> Exact parity against f64 and C++ NAMCore reference oracles
    ├── pipe_chain_absolute_latency.rs -> Zero-shift absolute latency of the full chain vs f64 oracle (impulse, no search)
    ├── fixtures_freshness.rs      -> Integrity gate for committed model and fixture assets
    ├── swap_stress.rs             -> Multi-producer lock-free swap stress under RT load
    ├── soak_extended.rs           -> Accelerated-timeline soak (320k blocks, RSS stability)
    ├── endurance.rs               -> Real wall-clock endurance (fail-closed validation windows)
    ├── rt_metrics.rs              -> Nanosecond deadline & inter-callback tail jitter profiling
    └── distribution_qa.rs         -> AppStream XML & dist-binary packaging smoke
```

---

### 2.1 Unit Tests (Module-Level)

Each unit test verifies strict architectural invariants directly within the relevant module:

#### CLI & Argument Parsing

- **Location**: [`src/standalone/cli_test.rs`](../src/standalone/cli_test.rs)
- **Contract**: Parses command-line flags, model/IR paths, gain stages (`[-96.0, +30.0]` dB), oversampling factors, and diagnostic modes (`--diagnose`, `--diagnose-full`).
- **Key Invariants**:
  - **Buffer Size Domain**: Strictly `{0} ∪ {2^k | 16 ≤ 2^k ≤ 8192}`. Valid values (`0, 16, 32, ..., 8192`) are accepted; invalid values fail fast with a typed `BufferSizeError` before any PipeWire connection.
  - **Silence Gate Domain**: Polymorphic mode handling:
    - Literals `on`/`true`/`default` map to `GateConfig::default_on()` (open at `-70.0 dBFS`, close at `-80.0 dBFS`).
    - Literals `off`/`false`/`0` map to `GateConfig::Off` (linear threshold `0.0`, permanently open FSM).
    - Numeric thresholds `[-96.0, 0.0]` dBFS derive the close threshold via 10 dB Schmitt hysteresis: `close = max(open − 10 dB, −96 dB)`.
    - `--gate-mode` accepts `silence` (`EcoSilence`), `musical` (`ModernMusical`) and `legacy` (`LegacyNamPlugin`); the detector always observes `user_input_gain`-scaled input.
    - Positive finite inputs auto-normalize with an informative `log::info!` line (`60` → `-60.0 dBFS`).
    - Out-of-domain, non-finite, or malformed inputs reject immediately with exit code 2.

#### Real-Time Thread Setup & PM QoS

- **Location**: [`src/standalone/rt_setup/rt_setup_test.rs`](../src/standalone/rt_setup/rt_setup_test.rs), [`src/standalone/rt_setup/pm_qos.rs`](../src/standalone/rt_setup/pm_qos.rs), [`src/standalone/rt_setup/thread.rs`](../src/standalone/rt_setup/thread.rs)
- **Contract**: Configures thread scheduling, CPU affinity, activation precision mode, and power management constraints.
- **Key Invariants**:
  - Interacts with `/dev/cpu_dma_latency` to pin DMA latency to 0 µs, preventing CPU C-state entry latency spikes during audio streaming.
  - Detects default hardware sinks via `pw-metadata` with a 500 ms watchdog timeout and filters out self-capture loopback nodes.
  - Real-time thread setup explicitly sets thread-local `ActivationPrecision` (`Standard` universal default or `Fast` Padé) on the actual data thread prior to the first DSP quantum, overriding any pre-existing TLS on thread pools or across reconnect cycles.

#### Telemetry & Status Polling

- **Location**: [`src/standalone/rt_setup/telemetry.rs`](../src/standalone/rt_setup/telemetry.rs), [`telemetry/state.rs`](../src/standalone/rt_setup/telemetry/state.rs), [`telemetry_test.rs`](../src/standalone/rt_setup/telemetry_test.rs)
- **Contract**: Periodically reads atomic bitmasks (`RtStatusFlags`) and latency histograms (`LatencyHistogramView`, `latency_summary`) from the RT thread and publishes throttled off-RT logs.
- **Key Invariants**:
  - **Episode Latches**: Flag and counter signals emit at most once per anomaly episode and re-arm only after the condition clears.
  - **Gate Log Throttling**: Limits gate transition logs to at most one entry per `GATE_LOG_MIN_INTERVAL`, folding rapid chatters into `(×N)` counters.
  - **Diagnostic Format**: Emits concise `[Exxxx | MNEMONIC]` lines without dumping bloated log traces.
  - **Latency Histogram Reset Protocol**: The RT side only records (`fetch_add`/`fetch_max`/`fetch_min` per bucket); the telemetry reader summarises and then resets (`swap` per bucket). No bucket is torn and neither side blocks; a sample racing the sweep may be dropped (best-effort reset).
  - **Explicit Budget Thresholds**: The DSP self-measurement (85 %), adaptive-FSM sample (full period) and off-RT deadline check (100 %) share named helpers in `src/standalone/pw_host/overload.rs`; the numeric values are unchanged.
  - **Thread/Cabinet Signals**: `playback_thread_divergence` counts playback quanta running off the marked capture data thread, and `cab_rate_stale` signals a cabinet slot bypassed because its rate differs from the host quantum. Both are reported at most once per episode.

#### Shared Memory Bridge

- **Location**: [`src/standalone/pw_host/bridge.rs`](../src/standalone/pw_host/bridge.rs)
- **Contract**: Allocates shared memory for zero-copy lock-free ping-pong transfer between PipeWire capture and playback streams.
- **Key Invariants**: Enforces runtime system page size alignment (supporting 4, 16, and 64 KiB layouts) with full page padding, applies `madvise` memory hints (`MADV_DONTFORK`, `MADV_DONTDUMP`), and verifies atomic generation counter progression.

#### Real-Time Audio Callback & Gain Staging

- **Location**: [`src/standalone/pw_host/rt_callback/process_test.rs`](../src/standalone/pw_host/rt_callback/process_test.rs)
- **Contract**: Executes per-quantum audio processing on the PipeWire real-time thread.
- **Key Invariants**:
  - Zero heap allocation/deallocation on the hot-path (verified under `feature = "heap-audit"`).
  - Handles buffer quantum sizes up to `MAX_BRIDGE_BUF` (8192 frames) without dropping or truncating blocks.
  - Tracks overruns in both blocks and frames (`OVERRUN_COUNT` and `OVERRUN_FRAMES_COUNT`), preserving the reconciliation invariant: `captured_frames == enqueued_frames + lost_frames`.
  - Classifies SPA chunk windows (`Valid`/`Absent`/`Malformed`): corrupt chunks (`SPA_CHUNK_FLAG_CORRUPTED`) or invalid strides raise `RT_STATUS_HOST_CONTRACT_VIOLATION` (E2304) and mute output fail-closed.

#### EcoSilence Cabinet-Tail Continuity

- **Location**: [`src/standalone/pw_host/rt_callback/process_test.rs`](../src/standalone/pw_host/rt_callback/process_test.rs) (real behavior harness) and its `tail_continuity` suite in [`tail_continuity_test.rs`](../src/standalone/pw_host/rt_callback/tail_continuity_test.rs)
- **Contract**: A gate-closed cabinet tail is audio and must traverse the same post-cabinet chain as the open path — per-channel DC blocker, per-frame output and output-calibration smoothers, then the output/clipping stage exactly once — while neural inference stays skipped for CPU economy.
- **Key Invariants**:
  - The drained tail reuses the preallocated pipeline buffers and performs no allocation, lock, I/O, log, panic or syscall; `tail_hysteresis`, cabinet stereo routing, quantum length and bypass/latency behavior are preserved.
  - The tests reconstruct the cabinet output from the exact gate-gated input (UPOLS latency = one partition) and replay the DC blocker and both smoothers as an independent `f64` recurrence; delivered audio must match within `6e-5` absolute (open/reopen rounding measures `< 6e-8`).
  - Covered: asymmetric stereo WAV IR with DC input and output/calibration moves across fade and drain, a DC-off stable-gain convolution control, mono neural `1x1`, neural `1x2` with a partially drained final quantum (`count < n`), steady/transition bypass, no-cabinet markers, and recording content/marker separation.
  - A drained quantum reports `n_pw = n`/`silence_frames = 0`; only an exhausted tail may emit a zero-frame intentional-silence marker. The marker freezes the post-cabinet state; reopening resumes from the end-of-tail state (bounded DC free-response residual, documented in `architecture.md`).
  - Timing/deadline/jitter certification of the active-tail callback remains an operator gate; this suite proves functional continuity only.

#### Real-Time Panic Containment

- **Location**: [`src/standalone/pw_host/rt_callback/mod.rs`](../src/standalone/pw_host/rt_callback/mod.rs)
- **Contract**: Isolates unexpected panics within the RT callback to prevent crashing the host daemon or triggering C-FFI aborts.
- **Key Invariants**:
  - Wraps RT closure bodies in `catch_unwind(AssertUnwindSafe)` once per quantum.
  - On panic, latches the fatal atomic flag `RT_STATUS_PANIC_CAPTURED` (bit 31) and immediately mutes audio.
  - Subsequent callback invocations exit instantly, preventing repetitive panic loops while awaiting graceful teardown.
  - A wrapper hook defers the diagnostic bundle and crash-file write when the panic is on the marked RT thread: only the payload is copied to a pre-allocated slot, and the control loop flushes it off-RT after observing the latch.
  - The playback callback has its own RT role (`rt_log_mark::rt_mark_playback_thread`) when it runs off the capture RT thread. At most one live thread holds that role; it owns a separate log ring and drainer, so each SPSC producer keeps a single writer. A refused thread keeps the synchronous log path and is counted as divergent.
  - Release profile inherits `panic = "unwind"`, ensuring unwinding containment remains functional in shipped production artifacts.

#### Lock-Free SPSC Resource Swaps & Rebuild Handlers

- **Location**: [`src/standalone/pw_host/rt_callback/commands.rs`](../src/standalone/pw_host/rt_callback/commands.rs), [`cabsim_swap.rs`](../src/standalone/pw_host/rt_callback/cabsim_swap.rs), [`os_swap.rs`](../src/standalone/pw_host/rt_callback/os_swap.rs), [`rate_sync.rs`](../src/standalone/pw_host/rt_callback/rate_sync.rs), [`resampler_swap.rs`](../src/standalone/pw_host/rt_callback/resampler_swap.rs), [`slimmable_swap.rs`](../src/standalone/pw_host/rt_callback/slimmable_swap.rs), [`src/standalone/cabinet/`](../src/standalone/cabinet/)
- **Contract**: Enables non-blocking, zero-allocation runtime swaps of neural models, cabinet IRs, sample rate converters, and oversampling engines.
- **Key Invariants**:
  - Command rings use bounded SPSC queues. The audio thread drains pending updates without blocking, while old resources cascade to an off-RT garbage collection (GC) queue for safe deallocation.
  - Resampler rebuild generation tracking is strictly idempotent across callbacks while a rebuild is in flight.
  - Slimmable submodel updates swap left and right channels as an atomic pair (`SlimModelPair`), preventing generation or channel count mismatches.

#### Backend State Machine & Fail-Fast SLA

- **Location**: [`src/standalone/pw_host/status_test.rs`](../src/standalone/pw_host/status_test.rs)
- **Contract**: Manages host operational state transitions (`Starting` → `Running` → `Degraded`/`Failed` → `Terminated`).
- **Key Invariants**:
  - **Sticky Failure**: Once marked `Failed`, the state cannot be reverted to `Running` except through a formal reconnection handshake (`begin_reconnect`).
  - **Fail-Fast SLA**: The main control loop observes stream failure and initiates teardown in under 200 ms (assisted by `ControlPlaneWakeup`).

#### Bounded Reconnection Policy

- **Location**: [`src/standalone/pw_host/reconnect_test.rs`](../src/standalone/pw_host/reconnect_test.rs)
- **Contract**: Implements automated reconnection to the PipeWire daemon when interrupted.
- **Key Invariants**:
  - **Default Policy**: 6 attempts with progressive backoff (250 → 500 → 1000 → 2000 → 4000 → 4000 ms), capped at a total budget of 11,750 ms.
  - **Fail-Fast Mode**: `--fail-fast` sets attempts to 0, terminating immediately on stream disconnect.
  - **Stability Reset**: After 60 seconds (`STABLE_RESET`) of uninterrupted healthy streaming, the attempt budget fully replenishes.

#### Asynchronous Recording Engine & Guard Lifecycle

- **Location**: [`src/recording/`](../src/recording/)
- **Contract**: Manages lock-free audio capture to disk without blocking the real-time processing thread.
- **Key Invariants**:
  - **RAII Teardown**: `RecordingWorkerGuard` guarantees bounded worker joins, stopping worker threads and flushing headers safely on drop.
  - **Loss Accounting**: If overruns occurred during recording, the process exits with code 6 (`ExitKind::Recording`), detailing lost frames in `SuccessWithLoss`.
  - **Intentional Silence vs. Loss**: Gate-closed `Silence` quanta travel as zero-copy frame-count markers and are written as zeros (duration preserved); real overruns are counted, never padded. Silence deferred behind an unconfirmed header barrier is rate-tagged: it is only promoted into the segment whose barrier confirms the same sample rate, otherwise it is accounted as loss instead of corrupting the part's duration. Covered by `recording::disk::disk_test::intentional_silence_markers_preserve_wav_duration`, `deferred_silence_rate_change_keeps_wav_durations_coherent`, `recording::transport::transport_test::deferred_silence_across_rate_change_is_counted_as_loss`, `deferred_silence_same_rate_is_promoted_behind_barrier`, `deferred_silence_rate_change_keeps_new_batch`, `write_error_releases_in_flight_pool_slot`, `low_space_checked_under_continuous_load`, and the `heap-audit`-gated `recording_silence_rt_path_allocates_zero`.
  - **Memory Subsystem Efficiency**: The `RecordingPool` slot transport reduces memory subsystem traffic by ~57% compared to the retired by-value SPSC ring (the RT thread writes each slot in place and publishes a 4-byte descriptor).

#### PipeWire Log Redirection & Off-RT Log Ring

- **Location**: [`src/standalone/pw_host/log_redirect.rs`](../src/standalone/pw_host/log_redirect.rs) (`log_redirect/{install,render}.rs`) and [`rt_log_ring.rs`](../src/standalone/pw_host/rt_log_ring.rs) (`rt_log_ring/record.rs`)
- **Contract**: Intercepts C-ABI PipeWire logs and routes them safely away from the real-time audio thread.
- **Key Invariants**:
  - Non-RT threads use a fixed 1024-byte stack buffer with allocation-free UTF-8 conversion via pure-Rust Rust 1.99 variadics.
  - Audio threads marked via TLS (`rt_log_mark`) bypass `vsnprintf` entirely: the raw format literal is copied with a bounded byte loop into a pre-allocated SPSC ring (1024 records × 352 B = 352 KiB per seat) with an `rt_unformatted` flag. The drainer renders it with the `[rt-unformatted]` marker (variadic arguments are intentionally dropped), avoiding blocking `log::*` macros and libc allocation on the audio thread. Setting `NAM_PW_LOG_SYNC=1` at install time skips the ring and restores the synchronous path bit-for-bit; that mode is a diagnostic rollback and is explicitly **not** RT-safe.

---

### 2.2 Integration Test Suites ([`tests/`](../tests/))

Integration tests validate full-system behavior against real external interfaces, subprocesses, and filesystems:

| Integration Test File                                                                     | Primary Architectural Focus                                                                                                                                                                                                                                                                                                                                                                                 | Execution Tier / Phase                                                      |
|:----------------------------------------------------------------------------------------- |:----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |:--------------------------------------------------------------------------- |
| [`tests/e2e_cli.rs`](../tests/e2e_cli.rs)                                                 | Subprocess black-box CLI smoke tests, argument domains, and typed exit codes.                                                                                                                                                                                                                                                                                                                               | Fast Dev / `phase0`                                                         |
| [`tests/recording.rs`](../tests/recording.rs)                                             | Asynchronous disk writer loop, zero-sample streams, byte-size equality, and `pw-play` live testing.                                                                                                                                                                                                                                                                                                         | `#[ignore]` / `phase9`                                                      |
| [`tests/recording_fault_injection.rs`](../tests/recording_fault_injection.rs)             | RIFF chunk walker, bit-exact PCM roundtrips, disk exhaustion resilience, and descriptor leak sweeps.                                                                                                                                                                                                                                                                                                        | Fast Dev (`phase0`, RIFF parser) / `#[ignore]` / `phase9`                   |
| [`tests/pw_integration.rs`](../tests/pw_integration.rs)                                   | Live PipeWire context creation, dual-stream graph binding, follower-chain causal ordering (`PW_STREAM_FLAG_TRIGGER`), idle/resume edges, daemon restart resilience, and concurrent-instance isolation (input/playback identity, volume/mute, error and frozen-peer windows).                                                                                                                                | Fast Dev (`phase0`: owned-node identity) / `phase7`; `#[ignore]` / `phase8` |
| [`tests/service_resilience.rs`](../tests/service_resilience.rs)                           | Real `SIGTERM` signals, 500 ms burst grace windows, starvation silence, and fail-closed format violations.                                                                                                                                                                                                                                                                                                  | Fast Dev / `phase0`; `#[ignore]` / `phase8`                                 |
| [`tests/stereo_fidelity.rs`](../tests/stereo_fidelity.rs)                                 | Independent dual-channel L/R DSP processing and bit-exact parity against mono baseline (SNR > 120 dB).                                                                                                                                                                                                                                                                                                      | Fast Dev / `phase0`                                                         |
| [`tests/activation_fidelity.rs`](../tests/activation_fidelity.rs)                         | TLS propagation of `ActivationPrecision` (`Fast` Padé vs `Standard`), and resampler lifecycle fidelity.                                                                                                                                                                                                                                                                                                     | Fast Dev / `phase0`                                                         |
| [`tests/cabsim_partition_latency.rs`](../tests/cabsim_partition_latency.rs)               | Proves CabSim partition latency is strictly shaped independent of host quantum bounds.                                                                                                                                                                                                                                                                                                                      | Fast Dev / `phase0`                                                         |
| [`tests/oversampling_latency.rs`](../tests/oversampling_latency.rs)                       | End-to-end DSP latency accounting across oversampling ratios with impulse peak alignment.                                                                                                                                                                                                                                                                                                                   | Fast Dev / `phase0`, `phase2`                                               |
| [`tests/oversampling_fallbacks.rs`](../tests/oversampling_fallbacks.rs)                   | Oversampling factor cycling, heap-clean fallback, and degraded-factor zero-latency/scratch invariants.                                                                                                                                                                                                                                                                                                      | Fast Dev / `phase0`, `phase2`                                               |
| [`tests/pipe_offline_parity.rs`](../tests/pipe_offline_parity.rs)                         | Selected steady-state numerical comparisons against f64 and C++ NAMCore (`NAM_CORE_RENDER_BIN`); see limitations below.                                                                                                                                                                                                                                                                                     | `#[ignore]` / `phase10`                                                     |
| [`tests/pipe_chain_absolute_latency.rs`](../tests/pipe_chain_absolute_latency.rs)         | Absolute latency of the full chain at 48 kHz (blocks 128/32) and 44.1 kHz: impulse after warmup, zero-shift ESR vs f64 oracle with shifted controls (no best-shift search). The production-default 48 kHz native case adds the default-on Musical gate (fully open), 5 Hz DC blocker, 20 Hz input/output gain-smoothing ramp, mono WAV cabinet IR (128-sample latency), and distinct DualMono L/R channels. | Fast Dev / `phase0`                                                         |
| [`tests/calibration_modes_test.rs`](../tests/calibration_modes_test.rs)                   | Input calibration / output modes parity, startup metadata policy, pre-nonlinearity saturation & gate isolation.                                                                                                                                                                                                                                                                                             | Fast Dev / `phase0`                                                         |
| [`tests/musical_gate_parity_test.rs`](../tests/musical_gate_parity_test.rs)               | Legacy gate comparisons against an f64 transcription of the C++ gate equation (`44.1/48/96 kHz`), ordering, stereo cases, recording & RT `heap-audit`; not a complete C++ plugin comparison.                                                                                                                                                                                                                | Fast Dev / `phase0`                                                         |
| [`tests/cabinet_stereo_ir_mono_amp_test.rs`](../tests/cabinet_stereo_ir_mono_amp_test.rs) | Mono amp + stereo WAV IR regression: right IR reaches the right channel (peak alignment), gate-closed drain keeps channels distinct, bypass mirrors the mono dry signal, and `send_recording_audio` delivers distinct L/R to the recording pool.                                                                                                                                                            | Fast Dev / `phase0`; `#[ignore]` `t_e` / `phase9`                           |
| [`tests/cabinet_slot_and_bypass_test.rs`](../tests/cabinet_slot_and_bypass_test.rs)       | Single exclusive cabinet slot (`.wav`/`.nam`/`.namb`, `1→1`/`1→2`, well-formed WaveNet post-stack `head` acceptance), fail-closed guards (unbuildable head weights, MIMO, inconsistent containers), `Linear`/`Sequential` (including `1→2→1` interior) `f64`/C++ oracle parity, `--cab-bypass` constant latency/crossfade across `44.1/48/96 kHz`, `testing,heap-audit` & `--no-default-features`.          | Fast Dev / `phase0`                                                         |
| [`tests/ir_policy_and_output_limit_test.rs`](../tests/ir_policy_and_output_limit_test.rs) | Cabinet IR level policies (`loudness-normalized`, `rms`, `peak-normalized`, `preserved`, `legacy-nam-plugin`) and playback-only output limiting (`soft-clip`, `true-peak`, `clamp`, `off`), including parser coverage, zero-latency soft-clip, true-peak latency publication, and raw float WAV recording untouched.                                                                                        | Fast Dev / `phase0`                                                         |
| [`tests/fixtures_freshness.rs`](../tests/fixtures_freshness.rs)                           | Cryptographic SHA-256 validation of committed test model fixtures against `.manifest.sha256`.                                                                                                                                                                                                                                                                                                               | Fast Dev / `phase0`                                                         |
| [`tests/swap_stress.rs`](../tests/swap_stress.rs)                                         | Multi-producer concurrent swap flood (models, IRs, resamplers, gains) under live audio processing.                                                                                                                                                                                                                                                                                                          | `phase1`, `phase2`                                                          |
| [`tests/soak_extended.rs`](../tests/soak_extended.rs)                                     | Accelerated timeline soak (320,000 blocks), zero minor/major page faults, and stable RSS (< 512 KiB drift).                                                                                                                                                                                                                                                                                                 | `#[ignore]` / `phase1`                                                      |
| [`tests/endurance.rs`](../tests/endurance.rs)                                             | Real wall-clock endurance testing at 48 kHz / 64 frames (`NAM_ENDURANCE_SECONDS`, default 30 s).                                                                                                                                                                                                                                                                                                            | `#[ignore]` / `phase6`                                                      |
| [`tests/rt_metrics.rs`](../tests/rt_metrics.rs)                                           | Nanosecond monotonic clock profiling: deadline gate (< 85% quantum budget), tail jitter, and concurrency.                                                                                                                                                                                                                                                                                                   | `#[ignore]` / `phase3`, `phase4`, `phase5`                                  |
| [`tests/aliasing_harness.rs`](../tests/aliasing_harness.rs)                               | Reduced per-instance raw-pointer lifecycle audit for the host instance state (re-derivation per `'host` iteration, teardown `&mut` then fresh derivation; 4/4 under Miri, Stacked and Tree Borrows).                                                                                                                                                                                                        | `utils/dynamic-audit.sh`                                                    |
| [`tests/distribution_qa.rs`](../tests/distribution_qa.rs)                                 | Strict AppStream XML validation (`io.github.fabiohl.NAMAudioPipe.metainfo.xml`) and binary smoke checks.                                                                                                                                                                                                                                                                                                    | Fast Dev / `phase0`                                                         |

The offline parity harness disables the gate, DC blocker and gain smoothing, and its metric searches for a best alignment over a steady-state window. It does not certify production defaults, startup, published latency, playback, or the complete C++ plugin. The production-default case in `pipe_chain_absolute_latency` covers the default Musical gate (open-window integration), 5 Hz DC blocker, 20 Hz gain ramp, mono cabinet IR latency, and distinct stereo channels at native 48 kHz without resampler dependence; it does not attempt full dynamic gate-oracle parity (covered by `musical_gate_parity_test`). The cross-rate offline parity harness and the CLAP multi-rate parity harness use the independent `f64` linear-phase polyphase sinc oracle (`neural_amp_modeler_rs::testing::f64_resampler`); the impulse absolute-latency harness intentionally keeps the production resampler to align group delay and validate latency accounting, so it is not an independent resampler-quality oracle.

---

## 3. Verification Scripts & QA Suite (`utils/`)

Executable verification scripts in [`utils/`](../utils/) automate testing across different developer and CI phases:

### 3.1 Static Quality Gate ([`utils/lints.sh`](../utils/lints.sh))

Class A script. Budget: 150 lines. It runs the following steps in order and aborts on the first failure:

1. **Formatting (`fmt`):** `cargo fmt --all` is applied during local development; with `CI=true` it verifies via `-- --check`.
2. **Compilation matrix (`check`):** `cargo check --locked` for all-targets/all-features and all-targets/no-default-features.
3. **Strict Clippy (`clippy`):** The same compilation matrix with `-- -D warnings`, plus a native default-feature pass (`cargo clippy --locked --all-targets -- -D warnings`) that does not enable `testing`, so the `unwrap_used`/`expect_used` lints stay active as in production.
4. **Cross-target Clippy (`cross_target_check`):** On Linux x86_64/aarch64 hosts with the opposite Rust target and cross C sysroot installed (`/usr/<multiarch>/include/bits/wordsize.h`), runs `PKG_CONFIG_ALLOW_CROSS=1 cargo clippy --locked --lib --target <cross_target> -- -D warnings`; a missing target or sysroot is a declared `GAP`, never a silent pass.
5. **Documentation (`doc`):** `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --all-features` must build with zero warnings.
6. **SPDX headers (`spdx`):** Every tracked `.rs`, `.sh`, `.py`, `build.rs`, and `Cargo.toml` must carry `GPL-3.0-or-later` or `MIT`.
7. **Text policies (`policies`):** Verifies documented `#[allow(...)]`/`#[expect(...)]` suppressions carry `reason = "..."`, enforces centralized `log::set_max_level`, and rejects private governance references and internal sprint markers outside `CHANGELOG.md`.
8. **RT allocation scan (`rt_alloc_scan`):** Runs `utils/verify_no_rt_alloc.sh` (`utils/rt_alloc_scan.awk`) over `src/standalone/pw_host/rt_callback/`, `src/standalone/pw_host/output_pw/`, `src/recording/pool/` + `src/recording/pool.rs`, `src/standalone/pw_host/stream_status/` + `src/standalone/pw_host/stream_status.rs`, and `src/standalone/pw_host/rt_log_ring/record.rs` (excluding `*_test.rs` and testing-only `harness/`).
9. **Packaging (`packaging`):** Mandatory Flatpak/AppStream/desktop paths, plus `appstreamcli validate --no-net --strict` and `desktop-file-validate`.
10. **Script budget (`script-budget`):** Verifies that every `utils/*.sh` script (recursive `utils/` search) declares `# Orçamento: <n>` and stays within its budget.

### 3.2 Quick Discipline ([`utils/tests-quick.sh`](../utils/tests-quick.sh))

Class A script running in the development profile: `cargo test --locked --features testing --no-fail-fast -- --nocapture` on the default build (Cargo `default = []`; `dual-mono` is a runtime `ChannelMode` default, not a Cargo feature or profile), followed by the quick `heap-audit` smoke on `oversampling_fallbacks`. `#[ignore]` tests are skipped by construction. Any structured `TEST_RESULT[<id>]=GAP:<reason>` line emitted during the test run is propagated as a typed GAP (`RESULT: PASS_WITH_GAPS`) instead of being hidden inside captured stdout. Before finishing, the script also explicitly probes the PipeWire CLI prerequisites and records typed GAPs without parsing human test logs: `pipewire_binary_missing` (`pipewire`), `wireplumber_missing` (`wireplumber`), `pw_play_unavailable` (`pw-play`), `pw_record_unavailable` (`pw-record`), and `pw_tools_unavailable` (`pw-cli`/`pw-link`/`pw-dump`), so a returning libtest case is never reported as private-daemon or audio coverage. Emits `scope=full`, never builds release, never emits receipts, and must complete within 5 minutes with a warm cache.

### 3.3 Long Audit Suite ([`utils/tests-long.sh`](../utils/tests-long.sh))

Class B script, operator-only. It records every phase result instead of aborting on the first failure, runs all `#[ignore]` product suites in release mode, and, with `--artifact`, binds the machine-readable receipt to the exact SHA-256 of `target/dist/nam-audio-pipe`.

> [!CAUTION]
> **Human Operator Exclusive:** AI agents may inspect `--help` but must never execute this suite.

`--strict` promotes any `GAP` to `FAIL` and exports `NAM_RT_STRICT=1`; `NAM_PHASE_TIMEOUT_S` overrides the per-phase timeout. The 11 canonical phases are:

| Receipt `phase_id` | Canonical Phase  | Harness & Invariant Evaluated                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | Default Timeout | Output Log File                       |
|:------------------ |:---------------- |:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |:---------------:|:------------------------------------- |
| **`phase0`**       | `catch-all`      | `cargo test --locked --features testing --release --no-fail-fast` (all non-ignored tests; excludes the four private-daemon `pw_integration` tests with `--skip`; includes `e2e_cli`, `distribution_qa`, `stereo_fidelity`, `activation_fidelity`, `fixtures_freshness`, `oversampling_latency`, `oversampling_fallbacks`, `cabsim_partition_latency`, `pipe_chain_absolute_latency`, `calibration_modes_test`, `musical_gate_parity_test`, `cabinet_slot_and_bypass_test`, `cabinet_stereo_ir_mono_amp_test`, `ir_policy_and_output_limit_test`, `recording_fault_injection` RIFF parser tests, `service_resilience` non-ignored tests, `pw_integration::test_pw_owned_node_rejects_ambiguous_and_missing_identity`, `--lib`). | 900 s           | `target/logs/long-catch-all.log`      |
| **`phase1`**       | `soak`           | `tests/soak_extended.rs` (320k blocks, compressed timeline) + `tests/swap_stress.rs`; asserts stable RSS.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 1800 s          | `target/logs/long-soak.log`           |
| **`phase2`**       | `heap-audit`     | `cargo test --locked --features "testing heap-audit" --release` over `--lib`, `tests/swap_stress.rs`, `tests/oversampling_latency.rs`, `tests/oversampling_fallbacks.rs`, `tests/musical_gate_parity_test.rs`, and `tests/cabinet_slot_and_bypass_test.rs`; verifies no `tests/*.rs` with `feature = "heap-audit"` is omitted and asserts zero heap allocations on RT paths.                                                                                                                                                                                                                                                                                                                                                   | 1800 s          | `target/logs/long-heap-audit.log`     |
| **`phase3`**       | `rt-deadline`    | `tests/rt_metrics.rs` (`deadline`, 10k quantums): `rt_deadline_gate_10k_quantums` isolates the DSP loop and `rt_deadline_full` charges all four production stages; both fail above 85% of the quantum budget (`SCHED_FIFO` when available). With `--artifact`, also runs `rt_deadline_artifact_binary` against the preserved binary in a private daemon (see the Pipe-cell rules below).                                                                                                                                                                                                                                                                                                                                       | 900 s           | `target/logs/long-rt-deadline.log`    |
| **`phase4`**       | `rt-jitter`      | `tests/rt_metrics.rs` (`jitter`, 10k callbacks under contention; tail jitter $p99.99 \le 0.75 \cdot T$ on isolated CPU).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 900 s           | `target/logs/long-rt-jitter.log`      |
| **`phase5`**       | `concurrency`    | `tests/rt_metrics.rs` (`concurrent`; 16 threads racing swap requests, stream transitions, and SPSC rings without deadlocks, plus the `rt_cell_*` coverage cells).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 900 s           | `target/logs/long-concurrency.log`    |
| **`phase6`**       | `endurance`      | `tests/endurance.rs` (real timeline at 48 kHz/64 frames, `NAM_ENDURANCE_SECONDS`; fail-closed validation windows, zero major faults, and `MAX_COMPACTION_MINOR_FAULTS` = 64 under `mlockall` + `compact_unevictable_allowed=1`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | 1800 s          | `target/logs/long-endurance.log`      |
| **`phase7`**       | `pw-resilience`  | `tests/pw_integration.rs` against isolated private daemons (`PrivatePipewire`); asserts reconnection and exhaustion handling. Runs the four non-ignored private-daemon tests by name exactly once (`catch-all` excludes those four test names with explicit `--skip`). When `PrivatePipewire` negotiates a positive nominal rate directly without emitting `rate=0`, `SPA_ZERO_RATE_TRANSITION` is logged as informative telemetry (not a blocking `GAP`); emitting `rate=0`/missing without recovering a positive rate fails closed. | 900 s           | `target/logs/long-pw-resilience.log`  |
| **`phase8`**       | `pw-live`        | Ignored `tests/pw_integration.rs` and `tests/service_resilience.rs` tests against isolated private daemons (`PrivatePipewire`/`run_in_private_pw`), with no `--skip`; requires `pipewire_contract_validator`, `sigterm_acceptance`, and `double_signal`. Missing `pipewire` prerequisites yield typed GAP markers; no `pw_live_host_daemon_suspended` GAP is recorded.                                                                                                                                                                                                                                                                                                                                                         | 900 s           | `target/logs/long-pw-live.log`        |
| **`phase9`**       | `recording`      | `io_uring_probe` and live PipeWire capability gates, then ignored tests in `tests/recording.rs`, `tests/recording_fault_injection.rs`, and `tests/cabinet_stereo_ir_mono_amp_test.rs` (`t_e`, `--ignored`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | 1200 s          | `target/logs/long-recording.log`      |
| **`phase10`**      | `offline-parity` | `tests/pipe_offline_parity.rs` plus `--diagnose` on the canonical artifact when `--artifact` is used. Compares against f64 oracle and NAMCore C++ oracle (`NAM_CORE_RENDER_BIN`). Outside `--strict`, a missing C++ oracle records a GAP while still running the f64 oracle and artifact smoke; under `--strict`, missing `NAM_CORE_RENDER_BIN` fails closed.                                                                                                                                                                                                                                                                                                                                                                  | 900 s           | `target/logs/long-offline-parity.log` |

Every phase writes `target/logs/long-<name>.log`. Each run gets a distinct `LONG_RUN_ID` (keeping `NAM_RUN_ID` bound to the build) and appends its structured phases to the run-scoped staging receipt `target/logs/long-audit-receipt.<LONG_RUN_ID>.partial.jsonl` (with the run-scoped `long-receipt.<LONG_RUN_ID>.partial.txt` text view). Only after `summary` and `validate` succeed on a complete run does `tests-long.sh` append `LONG_JSONL_SHA256:` to the text view, snapshot both prior canonical receipts, and promote `target/logs/long-receipt.txt` and `target/logs/long-audit-receipt.jsonl` with paired rollback on normal failure (note: two renames are not a single crash-atomic filesystem transaction). `certify` rejects missing or mismatched `LONG_RUN_ID:` or `LONG_JSONL_SHA256:`; a start, error, interruption or partial run never deletes or overwrites the previous canonical receipts.

`--only <name>[,<name>]` (or `--only=<name>[,<name>]`) accepts only canonical non-empty phase names (missing, empty, or blank-component arguments fail before `lib_init` with exit code `2`). Any `kernel.perf_event_paranoid` adjustment via `sudo -n sysctl` occurs only after phase validation (so `--help` and invalid usage never alter the host), and every normal or post-init precondition exit restores it before `finish` so failure to restore `kernel.perf_event_paranoid` is recorded as `PHASE: paranoid-restore FAIL` and causes `RESULT: FAIL` with non-zero exit. It sets `SCOPE=partial` and emits `MODE: partial`, preserving `target/long` and keeping the run-scoped staging files (`target/logs/long-audit-receipt.<NAM_RUN_ID>.partial.jsonl` and the `long-receipt.<NAM_RUN_ID>.partial.txt` text view) without promoting them. Non-selected phases are recorded as `SKIPPED`. A partial receipt is audited cleanly but strictly rejected by `pipe_long_receipt certify`. Without `--only`, the receipt can be validated via `pipe_long_receipt validate [--strict]` and, only after success, certified for release.

Receipt phase lines carry additive `cargo_tests` (Cargo test results) and `matrix_cells` (distinct PASS cells) fields when derivable. `append --from-log` populates both from the phase log; `--status` mode may pass them with `--cargo-tests`/`--matrix-cells` or derive `cargo_tests` from `--log`. The legacy `tests_executed` field remains the per-phase maximum for schema compatibility, but `summary` sums a single unit when every phase declares the same additive unit (`cargo_tests` preferred, else `matrix_cells`), falling back to the legacy sum only for old/mixed receipts; gaps stay in the separate `gaps` list and are never counted as tests. A phase with any declared gap is emitted as `SKIPPED` (exit `10` from `append`) and `tests-long.sh` records its `PHASE: ... GAP`, never as a phase PASS.

#### 3.3.0 PipeWire Contract Validator (`pw-live`)

**Private-daemon execution.** All ignored tests in `tests/pw_integration.rs` and `tests/service_resilience.rs` (including the integration smoke, follower-chain ordering, non-silent output, `SIGTERM`/double-signal acceptances, `test_pipewire_contract_validator`, and the concurrent-instance isolation test) run against isolated `PrivatePipewire` daemons via `run_in_private_pw`/`PrivatePipewire::start`; none connects to or mutates the host session daemon. `utils/tests-long.sh --only pw-live` runs them with `cargo test --locked --features testing --release --no-fail-fast --test pw_integration --test service_resilience -- --ignored --test-threads=1 --nocapture` (no `--skip`) and requires the markers `pipewire_contract_validator`, `sigterm_acceptance`, and `double_signal`. They remain `#[ignore]`d for quick runs; missing `pipewire` prerequisites produce typed GAP markers, and the phase records no `pw_live_host_daemon_suspended` gap. Isolation is conditional on a clean environment: `run_in_private_pw` treats `NAM_PRIVATE_PW_CHILD` as its prepared-child marker (`tests/common/private_pw.rs`), so these tests do not claim isolation if that variable is spoofed or injected.

`tests/pw_integration.rs::test_pipewire_contract_validator` (`#[ignore = "long: ..."]`, phase `pw-live`) validates the NAM-Audio-Pipe graph contract end to end against a private, isolated PipeWire daemon with its own isolated WirePlumber session manager (no system daemon). The validator never connects to, reads mutations into, or falls back to the live session daemon: when a private daemon or session manager cannot start it records a typed GAP.

Node identity: each node is matched by `node.name` **and** by its owning client PID. Ownership resolves `node → client.id → Client.application.process.id`, because the playback stream does not carry its own `application.process.id` in the private graph. Zero or several matches are an error (ambiguity is rejected); identity is revalidated immediately before the `Props` mutation. Teardown checks only nodes owned by the host PID it spawned.

| Check                     | Observable (via `pw-dump` / `pw-cli`)                                                                                                                            | Result tag                                                                                                                                                                                                                 |
|:------------------------- |:---------------------------------------------------------------------------------------------------------------------------------------------------------------- |:-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Volume isolation          | `channelmix.lock-volumes == true`, `state.restore-props == false`, `state.default-volume == 1.0` on `NAM-Audio-Pipe-input` and `NAM-Audio-Pipe-playback`         | test assertion                                                                                                                                                                                                             |
| SPA format (advertised)   | `EnumFormat`: `F32P`, 2 channels, positions `FL,FR`                                                                                                              | test assertion                                                                                                                                                                                                             |
| SPA format (negotiated)   | `Format` of **each** node, when present: `F32P`, 2 channels, `FL,FR`, positive rate. A present but invalid format fails; a missing one is GAP naming the node(s) | `spa_format_negotiated` = `PASS` only when both nodes are valid; otherwise `GAP:format_unnegotiated_node=<input\|playback\|input,playback>`. The aggregate `pipewire_contract_validator` is never `PASS` while this is GAP |
| `props_guard` restoration | `pw-cli s <input> Props '{ volume: 0.25, mute: true }'` is logged by the guard, then `Props[0]` returns to `volume=1.0`, `mute=false`                            | `props_guard_restore`                                                                                                                                                                                                      |
| Teardown                  | after `SIGTERM` the host exits 0 and no `NAM-Audio-Pipe*` node owned by its PID remains in `pw-dump`; an unreadable graph counts as not proven                   | `pipewire_teardown`                                                                                                                                                                                                        |

Missing `pipewire`, `wireplumber`, `pw-dump`, or `pw-cli` produce typed GAPs (`GAP:pipewire_binary_missing`, `GAP:wireplumber_missing`, `GAP:pw_tools_unavailable`) instead of a false pass or misleading daemon error. The validator also explicitly links the private graph (`link_null_monitor_to_nam_input` and `link_nam_playback_to_null_sink` via `pw-link`); format negotiation is still asynchronous, so a node whose `Format` is absent after the 3 s probe window records `GAP:format_unnegotiated_node=<input\|playback\|input,playback>` rather than PASS. Run it with `cargo test --locked --features testing --release --test pw_integration test_pipewire_contract_validator -- --ignored --nocapture --test-threads=1`.

`tests/pw_integration.rs::test_two_concurrent_instances_isolated_teardown` (`#[ignore = "long: ..."]`, phase `pw-live`) covers two host instances on the **same** private daemon: input and playback node IDs/owner PID/volume/mute are snapshotted before the run; an external `Props` mutation on A is restored by A while B stays untouched; a failing third instance (`--buffer-size 1`) exits non-zero without perturbing A/B; a 150 ms `SIGSTOP` window verifies B's guard still restores while A's snapshots stay intact; and teardown checks only the stopped host's PID. `test_pw_owned_node_rejects_ambiguous_and_missing_identity` (Fast Dev) proves zero or duplicate node matches are rejected. The long receipt remains operator-certified, but the isolated test was executed directly and reported `TEST_RESULT[two_instances_isolation]=PASS`.

#### 3.3.1 Hosted CI and Manual Long Workflow (GitHub Actions)

- **`ci.yml`:** Static analysis and fast test disciplines execute across isolated matrix jobs:
  - `x86_64-linux-lints`: Runs `utils/lints.sh` with strict Clippy, cross-target aarch64 Clippy, AppStream, and doc gates (blocking).
  - `x86_64-linux-quick`: Runs `utils/tests-quick.sh` once in the default build (`default = []`; `DualMono` is the runtime default channel mode, not a Cargo feature or profile) (blocking).
  - `linux-arm64-lints`: Validates compilation and lints on ARM64 architecture, including cross-target x86_64 Clippy (blocking gate).
  - `linux-arm64-quick`: Blocking quick test gate on ARM64 (`ubuntu-26.04-arm`; bare-metal hardware and RT-deadline certification remain unperformed on ARM).
  - `msrv`: Enforces minimum supported Rust version (`1.99.0`) using `--workspace --locked --all-targets --all-features`.
  - **Deterministic Provenance**: Each job sources [`variables.env`](../variables.env) (`ENGINE_COMMIT`), writes `target/logs/ci-provenance.log`, and uploads `target/logs/**` (including `*-status.tsv` carriers).
- **`long.yml`:** Hosted long-QA workflow with zero inputs. `long-qa` runs only on `workflow_dispatch` (`timeout-minutes: 300` per leg) and is a two-leg matrix with the identical phase list and an independent PipeWire graph per leg: `x86_64-linux` (`ubuntu-26.04`, x86-64-v3) and `linux-arm64` (`ubuntu-26.04-arm`, aarch64), mirroring the Linux platforms of the quick CI; `fail-fast` is disabled. Provisions the C++ parity oracle (`NAM_CORE_RENDER_BIN`), a private D-Bus session, and persistent PipeWire sink/source nodes (`ci-null-sink`, `ci-null-source`). Executes hosted-safe phases (`catch-all`, `soak`, `heap-audit`, `concurrency`, `endurance`, `pw-resilience`, `pw-live`, `recording`, `offline-parity`), leaving isolated hardware phases (`rt-deadline`, `rt-jitter`) for bare-metal operator execution. After the long QA phase, a dedicated `Benchmark smoke (functional, non-RT)` step runs `cargo bench --locked --features testing --bench rt_gate -- --test`, exercising every `rt_gate` preflight/post-bench assertion once without saving a baseline or asserting a latency statistic. The native-rate `offline-parity` gate is host-qualified: `x86_64-linux` uses the engine contract's safety envelope unchanged, while `linux-arm64` applies a dedicated `1.0e-10` ESR gate to the 48 kHz LSTM case (measured `2.719e-11`, SNR 105.66 dB, versus `1.115e-11` on x86-64-v3; the engine f64 baselines are host-stable, so the difference is the full f32 chain's host-specific floor). Logs and receipts are uploaded per leg as `long-logs-receipts-<leg>`. In the same workflow, the `dynamic-audit` job runs only on `workflow_dispatch` as four parallel `ubuntu-26.04` legs (`fail-fast: false`, floating `nightly` with `miri,rust-src`, segregated `Swatinem/rust-cache` via `shared-key: dynamic-<phase>`, with PipeWire/libspa/clang dev headers): `miri` (`timeout-minutes: 45`), `asan` (`timeout-minutes: 45`), `tsan` (`timeout-minutes: 45`), and `fuzz` (`--only fuzz --fuzz-seconds 60`, `timeout-minutes: 30`, installing `cargo-fuzz` `0.13.2` via `cargo install --locked`). Each leg publishes `qa-summary` and uploads `target/logs/**` (`dynamic-audit-logs-<phase>`); on failure, `fuzz` also uploads `fuzz/artifacts/**` (`if-no-files-found: ignore`).

### 3.4 Integrated Scenario Matrix

This matrix defines the daemon-side end-to-end verification scenarios for `NAM-Audio-Pipe`. A cell is
**M** (mandatory for release) or **E** (experimental: evidence is
recorded but cannot block release). Missing evidence is a `GAP`, never a PASS.

Each cell records: host rate, quantum (frames), channel configuration
(`dual-mono` vs mono is a runtime `ChannelMode` choice; the `--no-default-features` build check is explicit), model/IR SHA,
binary SHA-256, warmup, measurement duration, timed callbacks, starvation/early
counters (`playback_bridge_starvation`, `playback_early_callbacks`,
`playback_muted_callbacks`), dropped generations and xruns.

| ID  | Scenario                  | Channels | Rate (kHz)  | Quantum | Cabinet | Events                           | Gate                                                                                                                 | Evidence                               | Gate Class |
|:--- |:------------------------- |:-------- |:----------- |:------- |:------- |:-------------------------------- |:-------------------------------------------------------------------------------------------------------------------- |:-------------------------------------- |:---------- |
| D1  | Native offline parity     | mono     | 48          | 128     | none    | none                             | f64 ESR <= per-fixture native gate; C++ oracle when provisioned                                                      | `long-offline-parity.log`              | M          |
| D2  | Resampled offline parity  | mono     | 44.1/96->48 | 128     | none    | none                             | f64/C++ ESR <= 1.0e-9, SNR >= 90.0 dB (44.1: 9.89e-12 / 110.05 dB; 96: 1.02e-11 / 109.81 dB LSTM)                    | `long-offline-parity.log`              | M          |
| D3  | 44.1/48/96 kHz gate & cab | stereo   | 44.1/48/96  | 128     | WAV/NAM | bypass/fade                      | musical gate ESR <= 1.0e-11 vs f64; cab slot & bypass parity                                                         | `long-catch-all.log`                   | M          |
| D4  | Deadline                  | stereo   | 48          | 64      | none    | none                             | deadline gate < 85% of quantum (harness stages; artifact DSP max sampled every 16 eligible callbacks, >=100 samples) | `long-rt-deadline.log`                 | M          |
| D5  | Deadline resampled        | stereo   | 44.1        | 32      | none    | none                             | deadline gate < 85% of quantum (harness stages; artifact DSP max sampled every 16 eligible callbacks, >=100 samples) | `long-rt-deadline.log`                 | M          |
| D6  | Jitter (isolated core)    | stereo   | 48          | 64      | none    | none                             | jitter p99.99 <= 75% of quantum over 10 000 callbacks                                                                | `long-rt-jitter.log`                   | M          |
| D7  | Concurrency               | stereo   | 48          | 64      | none    | 16 threads swap/stream           | no deadlock, no torn block, zero payload loss                                                                        | `long-concurrency.log`                 | M          |
| D8  | Live PipeWire             | stereo   | 48          | 64/128  | none    | follower, idle/resume, reconnect | stream resumes; `playback_early_callbacks == 0`, `playback_trigger_errors == 0`, `< 1` quantum E2E                   | `long-pw-live.log`                     | M          |
| D9  | Recording (io_uring)      | stereo   | 48          | 64      | none    | start/stop, ENOSPC               | failure surfaced, no RT block; zero lost frames while healthy                                                        | `long-recording.log`                   | M          |
| D10 | Cabinet NAM swap          | stereo   | 48          | 64      | NAM     | off-RT rebuild                   | one structural install/callback; `pops = installed + retired`                                                        | `long-soak.log` + counters             | M          |
| D11 | Soak + heap audit         | stereo   | 48          | 64      | WAV     | none                             | stable RSS (< 512 KiB); zero heap allocs on RT paths                                                                 | `long-soak.log`, `long-heap-audit.log` | M          |
| D12 | Physical loopback         | stereo   | 48/44.1     | 32/64   | none    | impulse                          | capture->playback vs impulse; includes interface + graph                                                             | hardware trace (GAP if absent)         | E          |
| D13 | 96 kHz live + cabinet     | stereo   | 96          | 128     | WAV     | automation                       | deadline and starvations counters                                                                                    | `long-rt-deadline.log`                 | E          |
| D14 | Linux ARM64 native        | stereo   | 48          | 64      | none    | none                             | CI lints/quick blocking; RT hardware gates experimental                                                              | CI receipt (GAP locally)               | E          |

Rules for the Pipe cells:

- `./utils/tests-long.sh` is operator-only. `--only` runs are `partial` and
  cannot be certified.
- `--strict` turns any GAP into FAIL. A missing `NAM_CORE_RENDER_BIN` is a GAP
  and therefore fails strict mode; it is never silently skipped.
- `utils/tests-long.sh --artifact` binds the receipt to the binary SHA-256.
  A PASS without the SHA, or from a skipped phase, is not a PASS.
  The SHA is **provenance**, not execution by itself: attaching it to a receipt alone does not prove that `target/dist/nam-audio-pipe` was measured. Under `--artifact`, phase `rt-deadline` runs `rt_deadline_artifact_binary` against the preserved binary in a private daemon, checks its SHA-256 before and after execution, and requires `2. DSP Core` telemetry with at least 100 sampled DSP blocks, `quantums > 0`, `starvation=0` and `trigger_err=0`; it reports the `rt_deadline_binary` PASS/GAP result. Without `--artifact`, that test is skipped and only the harness tests run. The binary DSP maximum is sampled every 16 eligible callbacks (`(frame_count & 0xF) == 0` in `src/standalone/pw_host/rt_callback/process.rs`), with at least 100 samples, not the worst integral callback; `rt_deadline_full` is a complementary four-stage harness measurement, not real-callback proof. `offline-parity` runs `--diagnose` on the artifact as a functional smoke only, not as a deadline measurement.
- Plugin and Pipe gates are **not** interchangeable: this side uses the `rt_metrics` deadline gate (< 85% of the period; `rt_deadline_full` harness stages and the sampled artifact DSP max above, not the worst integral callback) and p99.99 jitter <= 75%; the plugin uses p99 < 85% of the period. A single generic threshold is forbidden.
- Capture→playback latency is per delivered generation; no global capture
  timestamp scalar is stored on the RT path.

#### 3.4.1 Manual Criteria for Identity, Cabinet, Loopback and TruePeak Checks

Each procedure records the cell fields listed above, its window and its result (`PASS`, `FAIL` or `GAP`). A missing field or an unrecorded limit is `GAP`, never `PASS`.

- **D8 model and target identity after reconnect.** Record the model SHA-256, the IR SHA-256 (when a cabinet is used) and the playback node id before the reconnect and after the stream resumes. `PASS` when all three match their pre-reconnect values and `playback_trigger_errors == 0` in the window. Counters alone do not prove identity.
- **D8 persistent trigger errors.** `playback_trigger_errors` is latched by telemetry as one warning per episode and is cleared on a clean poll. No error code is assigned. The teardown summary prints `trigger_err` only when that warning was emitted. A nonzero counter is `FAIL` for the cell; record the warning text and its timestamp.
- **D10 / D13 cabinet scenario.** Record the cabinet type (WAV or NAM), host rate, quantum, event timestamps, and the `installed` and `retired` counts. `PASS` when the counts satisfy the Gate column of the cell.
- **D12 physical loopback.** Record the interface model, the graph (node list), host rate, quantum, impulse position in samples, measured capture→playback offset in samples, and the reported latency in samples. `PASS` when the measured offset equals the reported latency within a tolerance recorded by the operator before the run. Without a hardware trace or a recorded tolerance the cell is `GAP`.
- **D13 counters.** Record the per-class deadline violations (delivered-generation protocol, sampled 1/16) and the starvation count for the whole window. The cell passes when the run meets the D4 deadline gate and starvation is zero; any other count is `GAP` until the operator records a limit.
- **TruePeak reported latency.** Record the published latency before and after the first control-loop sync. Both values must equal the limiter-inclusive formulas in the latency ADR (`initial_latency` at the negotiated initial rate and `control_loop_latency` with `latency_limiter_applied`, the rate/look-ahead actually installed by playback RT). `FAIL` if either value differs from its formula; `GAP` if the sync event is not recorded.

---

## 4. Build & Release Chain ([`utils/build-release.sh`](../utils/build-release.sh))

`NAM-Audio-Pipe` employs a multi-stage Profile-Guided Optimization (PGO) and LLVM BOLT pipeline to maximize cache locality and execution speed. The build discipline **only builds**: it never runs test suites, and deposits the canonical artifact at `target/dist/nam-audio-pipe` alongside `target/dist/build-receipt.json`.

```mermaid
flowchart TD
    A["Source Code (x86-64-v3)"] --> B["env_verify"]
    B --> C["pgo_profile: instrument & capture workload"]
    C --> D["compile_binary: PGO recompilation (-Cprofile-use)"]
    D --> E["bolt_optimize: LLVM BOLT layout (strict: proof required)"]
    E --> F["codegen_report: filtered DSP hotspot gates"]
    F --> G["deliver_artifact: target/dist + build receipt"]
    G --> I["packaging: tarball / Flatpak (optional)"]
    G --> J["certify: reconcile artifact + receipts (no recompile)"]
    J --> K["install_artifact: verify-release, then ~/.local/bin + Flatpak (--certify --install only)"]
```

### 4.1 Release Execution Workflow

The operator (or external release automation) runs exactly three sequential commands:

1. `./utils/build-release.sh --strict [--package]` — builds the optimized binary and emits `build-receipt.json`. Under `--strict`, the A/B optimization ceremony proof (`target/logs/ab-opt-ceremony-receipt.json`) is **mandatory**: `env_verify` fails before any PGO/BOLT work when the receipt is absent or rejected. `PGO+BOLT`, `PGO-ONLY`, and `UNOPTIMIZED` (plain fallback) verdicts are accepted.
2. `./utils/tests-long.sh --strict --artifact` — audits the canonical artifact and binds every receipt line to its SHA-256.
3. `./utils/build-release.sh --strict --certify --install` — hashes the artifact again, reconciles build and long receipts, and writes `target/dist/release-receipt.json`. If certified, installs the binary atomically to `~/.local/bin/nam-audio-pipe` and updates the Flatpak user bundle.

### 4.2 A/B Optimization Ceremony & Promotion Policy

The A/B optimization ceremony (`utils/ab-opt-ceremony.sh` and `pipe_ab_opt compare`) evaluates DSP cycles across all canonical topologies (`wavenet_a1`, `wavenet_a2`, `lstm`) over at least 3 measured runs. `ab_opt_bench` drives the complete production cycle — SPA capture validation, `RtSwapHarness` DSP (`run_capture_dsp_pipeline` with smoothers/gate/CabSim/oversampling), recording pool enqueue and `DspBridge` playback delivery — while recycling recording slots outside the timed window, so PGO/BOLT profiles cover the Pipe-owned glue code rather than only the bare engine loop. Measured blocks are counted as delivered only when the bridge returns a fresh generation whose frame count equals the DSP output; a capture failure, an undelivered block or a frame-count mismatch aborts the run (`frames_processed` is the sum of delivered frames). The promotion rule operates on median `p99` cycles per topology with an explicit 1.0% margin (`PROMOTION_MARGIN_PCT = 1.0%`):

- **`PGO-ONLY`**: Satisfied when, for **all** topologies $t$:
  $$\text{median}(p99_{\text{pgo}}[t]) \le \text{median}(p99_{\text{plain}}[t]) \times (1 - 0.010)$$
- **`PGO+BOLT`**: Satisfied when `PGO-ONLY` holds **and**, for **all** topologies $t$:
  $$\text{median}(p99_{\text{bolt}}[t]) \le \text{median}(p99_{\text{pgo}}[t]) \times (1 - 0.010)$$
- **`UNOPTIMIZED`**: Returned when PGO fails to beat the plain baseline by at least 1.0% on any topology (`verdict_reason=pgo_margin_not_met`), or when the plain baseline is proven faster or lower jitter.

#### Hardware Microarchitecture & Branch Tracing (LBR)

LLVM BOLT requires hardware branch sampling via Intel Last Branch Records (LBR, `perf record -j any,u` or `-b`).

- **Intel Hardware**: LBR captures exact basic-block branch transitions, enabling accurate profile-guided basic block layout.
- **AMD Hardware (Zen 1–4) & Virtualization**: Hardware LBR is unavailable (`perf record -j any,u` fails with `not supported`). In fallback sampling mode (`cycles:u`), perf cannot trace branch history, causing LLVM BOLT to operate with 100% control-flow graph (CFG) discontinuity.
- **Empirical Degradation**: On AMD Zen 2 (Ryzen 7 5700U), non-LBR BOLT was measured to produce a -1.65% mean latency regression, -2.10% p99 regression, +26.1% max cycle spike in WaveNet A1, +152.5% max cycle spike in LSTM, and +61% instruction-cache misses.
- **Automated Guard & Instrumentation Fallback**: `ab-opt-ceremony.sh` validates engine pin/cleanliness upfront via `pipe_ab_opt check-engine`, removes stale `ab-opt-provenance.json`/`ab-opt-bolt-lbr.json` at startup, writes resolved `[patch.crates-io]` engine provenance via `pipe_ab_opt write-provenance` (never blindly copying `variables.env`), and actively probes for LBR support (`perf record -j any,u -o /dev/null -- true`). When LBR is absent (`LBR=0`), `ab-opt-ceremony.sh` records `gap bolt_lbr_unavailable` and falls back to `llvm-bolt -instrument` + `merge-fdata` (when `merge-fdata` is available) so BOLT is still empirically evaluated against PGO (`pgo+bolt` vs `pgo`); only if both LBR and `merge-fdata` are absent is BOLT bypassed with gap `bolt_lbr_unsupported`.

#### Promotion Fallback Invariants

1. `build-release.sh` detects `PGO+BOLT`, `PGO-ONLY`, or `UNOPTIMIZED` automatically via `pipe_long_receipt ceremony-proof --verify-engine` (which rejects `ceremony_engine_unpinned`, `ceremony_engine_dirty`, and `ceremony_engine_mismatch` for `path`/git engine dependencies).
2. **`PGO-ONLY` Fallback**: When BOLT does not beat PGO by $\ge 1.0\%$ across all topologies (`verdict_reason=bolt_margin_not_met`) or LBR is absent: `build-release.sh` emits `PHASE: bolt_optimize PASS`, sets `bolt_status=not_proven` and `bolt_proof=fallback_pgo_only` in the build receipt. Profile-use compilation proceeds with the PGO-optimized binary.
3. **`PLAIN-ONLY` Fallback (`UNOPTIMIZED`)**: When PGO does not beat the plain baseline by $\ge 1.0\%$ across all topologies (`verdict_reason=pgo_margin_not_met`), the plain compiler release binary (`RUSTFLAGS="-C target-cpu=x86-64-v3"`) is proven to have lower latency and lower jitter (e.g. dense SIMD/AVX2 WaveNet loops without complex branching). `build-release.sh` skips PGO instrumentation/use cycles and skips BOLT, compiling directly in plain release mode. It records `bolt_status=skipped_unoptimized` and `bolt_proof=fallback_plain`.
4. Under `--strict`, once a valid ceremony receipt passes the `env_verify` preflight, `build-release.sh` completes with `PASS` and delivers the certified binary without failure for all valid optimization verdicts (`PGO+BOLT`, `PGO-ONLY`, and `fallback_plain`).
5. In `--certify`, `evaluate_certification` accepts proven `PGO-ONLY` (recording `verdict="PGO-ONLY"`) and proven plain fallback (recording `verdict="PLAIN-ONLY"`, `status="CERTIFIED"`), verifying that the release binary matches the proven optimal configuration.

#### 4.2.1 Absolute deadline gates vs. relative Criterion gates

`tests/rt_metrics.rs` and `benches/rt_gate.rs` are complementary, not redundant:

- **`tests/rt_metrics.rs` (`rt-deadline`, Phase 3)** is the **absolute** certification gate. It runs on an isolated core with `SCHED_FIFO` and fails when `p99`/`max` exceeds 85% of the nominal quantum budget over 10,000 quantums. `rt_deadline_gate_10k_quantums` isolates the `RtSwapHarness` DSP loop, while `rt_deadline_full` charges all four production stages (SPA capture validation, DSP, recording enqueue, playback delivery) per cycle. Under `--artifact`, `rt_deadline_artifact_binary` also executes the preserved binary and judges the sampled `2. DSP Core` maximum (every 16 eligible callbacks, at least 100 samples), not the worst integral callback; without `--artifact` it is skipped.
- **`benches/rt_gate.rs`** is the **relative** Criterion regression suite for the Pipe-owned micro-stages. It detects small regressions between commits — including changes that remain below the absolute 85% ceiling — and is executed as a functional smoke in CI (`-- --test`), never as a jitter/deadline certification.

Both mechanisms must be preserved: the artifact deadline flow (with its sampling limits and `--artifact` precondition) and the Criterion suite localizing regressions in the Pipe glue code that the engine-only loop cannot see.

#### 4.2.2 `rt_gate` groups and execution

`benches/rt_gate.rs` uses a deterministic AC excitation (`sin(2π·440·t)` on L,
`-0.7·L` on R) and three groups of surgical targets:

| Group                | Targets                                                                                                                                                            | Purpose                                                                                                                                                          |
|:-------------------- |:------------------------------------------------------------------------------------------------------------------------------------------------------------------ |:---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`PIPE_Stage`**     | `SPA_Capture_Validate_64`, `Bridge_Playback_Deliver_64`, `Recording_Enqueue_Audio_64`, `Recording_Enqueue_Silence_64`, `SPSC_Drain_Saturated`, `RtLogRing_Push_64` | Pipe-owned micro-stages, batched 64×. Recording batches recycle all pool slots outside the timer; the log ring uses an isolated producer with no global install. |
| **`PIPE_Overhead`**  | `Passthrough_64`, `Passthrough_256`, `CabBypass_Crossfade_WAV_64`, `CabBypass_Crossfade_NAM_64`, `Gate_EcoSilence_Closed_64`                                       | `RtSwapHarness` orchestration and Pipe-only resources: stress and production quanta, WAV/neural cabinet bypass crossfade, and the closed-gate CPU-skip path.     |
| **`PIPE_FullCycle`** | `RealLoad_4Stage_64`, `RealLoad_4Stage_256`                                                                                                                        | End-to-end anchors mirroring `rt_deadline_full`: SPA capture → A1/A2 + CabSim DSP → recording enqueue → playback delivery.                                       |

All preflight/post-bench invariants (finite samples, non-silent effect,
`out_l != out_r` on stereo scenarios, zero recording overruns) run strictly
outside the timed region; the measured loops contain no assertions, logging,
allocations or pool recycling.

Local relative measurement on the notebook uses the CPU topology resolver:

```bash
cargo build --locked --release --bin pipe_perf_gate
./target/release/pipe_perf_gate pin -- cargo bench --locked --features testing --bench rt_gate -- --save-baseline pipe-local
```

The functional smoke is host-agnostic and is the only `rt_gate` form accepted
in shared CI runners:

```bash
cargo bench --locked --features testing --bench rt_gate -- --test
```

The expected group prefixes are documented in `benches/rt_gate.manifest`, while the exact 13 canonical targets and their batch factors are pinned in `src/bin/pipe_perf_gate_contract.rs`. Local regression tracking against a versioned hardware-class contract (`docs/perf-contract_<hardware_class>.json`, tolerance $\max(\text{base} \times 1.1, \text{base} + 0.05\text{ µs})$ across all 13 `MICRO_BATCH = 64` targets) is executed via `utils/perf-contract.sh --check` / `--save` (`pipe_perf_gate contract`).

Provenance of the committed `docs/perf-contract_x86_zen3_laptop.json`: it records `git_commit` `80ced2c…` with `git_dirty: false` and `engine_commit` `fd9a0fe…` with `engine_dirty: false`, so it was captured from clean trees with verifiable commits in both repositories. New captures for `--save` must come from a clean tree (`git status --porcelain` empty) with a verifiable commit. `perf-contract.sh --save` refuses a dirty tree (`pipe_perf_gate contract --save` exits `2` with `REFUSED git_dirty=true` and writes nothing) and refuses a dirty engine sibling (`REFUSED engine_dirty=true`).

**GitHub CI vs. notebook separation:** `long.yml` runs exactly the
`-- --test` smoke above as a dedicated `Benchmark smoke (functional, non-RT)`
step. It never passes `--save-baseline`, never compares timings, and never
selects `rt-deadline`/`rt-jitter`; a shared hosted runner cannot produce a
stable Criterion median. Relative `pipe-local` baselines and absolute
`tests/rt_metrics.rs` certification are operator-only, executed on the
notebook with an isolated core and `performance` governor. `ab_opt_bench`
drives the real four-stage Pipe pipeline (SPA capture → `RtSwapHarness` DSP →
recording pool → `DspBridge` delivery) for the PGO/BOLT ceremony and is not
part of the hosted smoke.

#### 4.2.2a Supplementary mono-amp WAV cabinet suite

`benches/cab_stereo_ir.rs` (`cargo bench --locked --features testing --bench cab_stereo_ir`)
measures the cabinet cost of a mono amp signal (bit-identical L/R input) through a
WAV IR that is either mono (`PIPE_StereoIR/MonoAmp_MonoIR_64`: one convolution,
mirrored) or distinct per channel (`PIPE_StereoIR/MonoAmp_StereoIR_64`: two
convolutions, right channel uses the right IR). It is **not** part of the `rt_gate`
contract; run it with its own `CRITERION_HOME` so the contract's Criterion results stay
separate. Each preflight asserts that the mono amp path is engaged and checks the
expected channel behaviour.

#### 4.2.3 Supplementary `1→2` multichannel suite

`benches/multichannel_gate.rs` (`cargo bench --locked --features testing --bench multichannel_gate`)
is a supplementary evidence suite for the standalone `1→2` amp policy (`L + R`
input, stereo output) and the `1→2` neural cabinet policy (`0.5 * (L + R)` input,
stereo output). It is **not** part of the `rt_gate`
contract or its 13 canonical targets. Measured on isolated `core 8` (`performance`
governor, `rustc 1.100.1`, 64-sample block, 48 kHz, `MICRO_BATCH = 64`):

| Target               | Per-block latency | % of 1.33 ms budget |
|:-------------------- | -----------------:| -------------------:|
| `Amp_1x1_64`         | 1.817 µs          | 0.14%               |
| `Amp_1x2_64`         | 2.107 µs          | 0.16%               |
| `Amp_1x1_Cab_1x1_64` | 1.917 µs          | 0.14%               |
| `Amp_1x1_Cab_1x2_64` | 2.255 µs          | 0.17%               |
| `Amp_1x2_Cab_1x2_64` | 2.589 µs          | 0.19%               |

The full new chain stays below 0.20% of the real-time budget. The certified
`rt_gate` results (`utils/perf-contract.sh --check`, 13/13 PASS) remain the
regression gate; this suite only proves the new route was actually exercised.

### 4.3 PGO Workload Coverage Matrix

During Phase 2, `src/bin/pgo_workload.rs` (with `pgo_workload/{cli,models,receipt,runner}.rs`) executes a comprehensive training matrix across all DSP kernels. Each cell drives the production streaming entry point (`capture_dsp_pipeline_streaming` with a `StreamingResampleBuffer` and a `signal_offset` that advances continuously across blocks), never the retired block-wise `capture_dsp_pipeline`:

| Matrix Dimension     | Evaluated Values                   | Weight Distribution                  |
|:-------------------- |:---------------------------------- |:------------------------------------ |
| **Sample Rates**     | 44.1 kHz, 48.0 kHz, 96.0 kHz       | 25% / 50% / 25%                      |
| **Quantum Sizes**    | 32, 64, 128, 256, 512, 1024 frames | 10% / **40%** / 15% / 20% / 10% / 5% |
| **Model Topologies** | WaveNet A1, WaveNet A2, LSTM       | Equal (33.3% each)                   |
| **Oversampling**     | Off, 2×, 4×                        | 60% / 20% / 20%                      |
| **Cabinet IR**       | Enabled (Convolution), Bypass      | 70% / 30%                            |
| **Noise Gate**       | Enabled, Disabled                  | 50% / 50%                            |
| **Recording Pool**   | Enabled, Disabled                  | 50% / 50%                            |

Each cell reads the `DspBridge` after every block through a fresh-generation reader. The receipt reports `bridge_frames` (frames published and consumed), `bridge_undelivered_blocks` and `bridge_frame_mismatch_blocks`; any undelivered block or count mismatch aborts the run. The bridge group is therefore judged on delivered frames, not on frames produced by the DSP.

The workload generates `target/logs/pgo-workload-receipt.json`, verifying that every model topology processes at least 1,000 blocks and no DSP stage is skipped. Under `--strict`, this phase only starts after the ceremony preflight accepts the A/B receipt; an `UNOPTIMIZED` verdict bypasses PGO instrumentation and profile-use compilation (plain fallback).

### 4.4 Static Assembly & Microarchitectural Gates

After BOLT layout optimization, `utils/dsp-hotpath-filter.py` analyzes the disassembled hot-path (`target/logs/codegen/dsp_hotpath.asm`, mirrored to `target/dsp_hotpath.asm`) on both `x86_64` and `aarch64` (auto-detected from the `objdump` ELF header, or forced via `--arch`), enforcing strict static architectural rules with target-by-target coverage ([`utils/codegen-profile.json`](../utils/codegen-profile.json)):

- **Target Coverage**: Tracks mandatory presence for `capture_dsp_pipeline`, `playback_dsp_cycle`, `process_dsp_buffer`, `tanh_and_accumulate`, `cabsim_adapter`, and `resampler`, plus the eight out-of-line RT drains (`receive_commands`, `install_load_model`, `discard_load_model`, `drain_cab_nam_payloads`, `drain_cabsims_with_slot_status`, `drain_os_engines_with_status`, `drain_resamplers_with_status`, `drain_slimmable_models`), each gated at `zmm: 0`, `libm: 0`, and `alloc: 0`. Optional/inlined targets (`"required": false`) cover `process_block_internal` (inlined into `capture_dsp_pipeline` under PGO+LTO and gated independently when emitted out-of-line), `conv_engine` (`ConvEngine::process`, absorbed into `CabSimAdapter::process_block` under PGO and gated independently when emitted out-of-line), `gated`, and `latency_histogram`.
- **Fail-Closed Disassembly & Direct-Call Scope**: Rejects empty profiles, duplicate target IDs, empty/partial disassembly, zero matched symbols, or symbols with zero decoded instructions before running filter gates; non-zero exits abort the build immediately. The filter verifies direct call/branch instructions only (indirect or transitive calls are outside static call-filter coverage).
- **Zero AVX-512 Vectors on x86-64-v3 Baseline**: Prohibits `zmm` registers, EVEX vector extensions (`xmm16-31`, `ymm16-31`), and opmasks (`%k0-%k7`) in baseline artifacts.
- **Zero `libm` and Allocations in RT Hotpaths**: Strictly forbids runtime heap allocation symbols (`alloc`, `__rust_alloc`) and scalar math library calls in DSP loops. Unwind landing pads are automatically excluded when no path from an allocation call returns and at least one path ends in `_Unwind_Resume` or `panic_in_cleanup` (fail-closed; reported as `unwind-cold landing-pad call(s) excluded`); no `free@GLIBC` / `free@plt` exception is permitted for the PipeWire buffer wrapper targets (`playback_dsp_cycle` and `process_dsp_buffer`): the terminal RT panic path forgets its payload instead of dropping it, and the SPA buffer is recycled by value on drop from the graph side.
- **Stack Spill Budget (`spills_lt`)**: The `capture_dsp_pipeline` target caps the number of `(%rsp)` stack references across its matched symbols at a strict `< 1950` (`gates.spills_lt`), keeping the RT capture callback frame under the `2000` ceiling. The per-symbol spill count is reported in `dsp_hotpath_summary.txt`.
- **No Double Counting**: `conv_engine` matches only out-of-line `ConvEngine::process` symbols; `CabSimAdapter::process_block` (including any inlined `ConvEngine::process` body) is accounted under `cabsim_adapter`.
- **PID-Scoped BOLT Readiness**: the live profiling driver collects every PipeWire `client.id` whose `pipewire.sec.pid` equals the freshly launched `nam-audio-pipe` PID, resolves the `node.id` of the `NAM-Audio-Pipe-input` node owned by one of those clients, and routes `pw-play` with `--target=<node.id>`. A residual or desktop instance can neither satisfy the readiness probe nor capture the profiling signal.

---

## 5. Developer Workflow & Execution Guide

All test commands must be executed from the root of the `./NAM-Audio-Pipe/` repository:

### 5.1 Utility Scripts Reference

| Script                            | Primary Responsibility                                                                                                                                                                                                                                    | Target Audience / Frequency           |
|:--------------------------------- |:--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |:------------------------------------- |
| **`utils/lints.sh`**              | Class A: formatting applied (verified in CI), check/clippy matrix, cross-target clippy, doc, SPDX, policies, RT allocation scan, packaging, script budget.                                                                                                | Continuous / Every commit             |
| **`utils/tests-quick.sh`**        | Class A: dev-profile `cargo test` (runtime default `DualMono`, not a Cargo feature) plus `heap-audit` smoke on `oversampling_fallbacks`, skipping `#[ignore]`.                                                                                            | Pre-merge / Fast testing              |
| **`utils/tests-long.sh`**         | Class B: 11-phase comprehensive audit (catch-all, soak, zero-alloc, RT, endurance, live PipeWire, f64 parity).                                                                                                                                            | Operator / Release qualification      |
| **`utils/perf-contract.sh`**      | Class A: versioned `rt_gate` Criterion contract (`--check`/`--save` against `docs/perf-contract_<hardware_class>.json`); reports exit `3` as `contract_not_verified` GAP under `--check`.                                                                   | Operator regression verification      |
| **`utils/build-release.sh`**      | Class C: multi-stage PGO/BOLT compilation, packaging, artifact delivery, and certification.                                                                                                                                                               | Production releases                   |
| **`utils/verify_no_rt_alloc.sh`** | Class D: source-level RT hot-path allocation scan (`utils/rt_alloc_scan.awk`) with canonical `_lib.sh` phase/carrier output; invoked by `utils/lints.sh` (`rt_alloc_scan`).                                                                               | Continuous (via lints) / source audit |
| **`utils/mod-update.sh`**         | Class D: fail-fast `rustup update` + optional external `cargo upgrade` + `cargo update` maintenance helper (stops before subsequent mutating steps on failure, records `rustup-missing`/`cargo-upgrade-missing` GAPs when absent, no automatic rollback). | Maintenance                           |
| **`utils/ab-opt-ceremony.sh`**    | Class D: plain vs PGO vs PGO+BOLT statistical A/B micro-benchmark ceremony for BOLT promotion proof.                                                                                                                                                      | Operator / Pre-release BOLT gate      |
| **`utils/dynamic-audit.sh`**      | Class D: out-of-band nightly dynamic audit (`miri`, `asan`, `tsan`, `fuzz`) with `--only <phase[,...]>` and `--fuzz-seconds <n>` (default `30`).                                                                                                          | Maintenance / Unsafe & parser audit   |

#### Dynamic Audit Details (`utils/dynamic-audit.sh`)

Requires floating `nightly` (`--component miri,rust-src`) and `cargo-fuzz` (`0.13.2` in CI), plus PipeWire/libspa/clang dev libraries. On `x86_64`, `RUSTFLAGS` always carries `-Ctarget-cpu=x86-64-v3`; `llvm-symbolizer` (including versioned `llvm-symbolizer-22..18`) is auto-detected. Missing toolchain/component records a preflight failure (`rc=2`) and exits `1` through `finish` (`RESULT: FAIL`).

- **Miri (`miri`):** Strict leak checking (no `-Zmiri-ignore-leaks` anywhere) with `-Zmiri-disable-isolation -Zmiri-strict-provenance` across `miri-pool` ($\ge 13$, 8 sequential `-Zmiri-seed` runs `0..7`), `miri-bridge` ($\ge 1$, 8 seeds), `miri-aliasing` ($\ge 4$, 8 seeds), `miri-aliasing-tb` ($\ge 4$, `-Zmiri-tree-borrows`), `miri-trigger` ($\ge 7$), and `miri-rt-panic` ($\ge 7$). Excluded due to Miri interpreter limitations (covered by ASan/TSan): `bridge::tests` (`madvise MADV_DONTFORK`), `rt_log_ring` (`Command::output`), `stream_status` (>5 min interpreter time), and `output_pw_test` (`pipewire::init` FFI).
- **ASan (`asan`):** 7 targets under `-Zbuild-std -Zsanitizer=address` (`detect_leaks=0`, zero suppressions): `asan-rt-callback` ($\ge 139$), `asan-output-pw` ($\ge 48$), `asan-swap-stress` ($\ge 5$), `asan-service-resilience` ($\ge 4$), `asan-resampler-rates` ($\ge 3$), `asan-aliasing` ($\ge 4$), and `asan-cabinet-slot` ($\ge 5$). `tests/recording.rs` is omitted because all 7 tests are `#[ignore]` (requires `io_uring` + `PrivatePipewire`).
- **TSan (`tsan`):** 7 targets under `-Zbuild-std -Zsanitizer=thread` and `setarch <arch> -R`, **zero suppressions** (no `utils/tsan-suppressions.txt` present; zero data races, including the 5 `fence()` sites): `tsan-pool` ($\ge 14$), `tsan-pw-host` ($\ge 424$), `tsan-swap-stress` ($\ge 5$), `tsan-service-resilience` ($\ge 4$), `tsan-recording-faults` ($\ge 3$), `tsan-aliasing` ($\ge 4$), and `tsan-rt-concurrency` ($\ge 2$, `--test rt_metrics concurrent_ -- --include-ignored --test-threads=1`, 300 s timeout).
- **Ignored-test GAP policy:** Any target in `dynamic-audit.sh` that passes with one or more `#[ignore]` tests skipped records a typed `GAP` (`<label>:ignored_<n>`, `PHASE: <label> GAP ignored_tests=<n>`) rather than emitting a clean `PASS`.
- **Fuzz (`fuzz/`):** 3 `cargo-fuzz` targets with curated seeds (`fuzz/seeds/`) and dictionaries (`fuzz/dict/`), bounded by `-max_len=65536 -rss_limit_mb=2048 -timeout=10`: `fuzz_cli_args` (`cli_args.dict`), `fuzz_cab_asset` (`cab_asset.dict`), and `fuzz_pw_log_and_metadata` (`pw_log_meta.dict`). Note: both `Cargo.toml` and `fuzz/Cargo.toml` currently carry `[patch.crates-io]` pointing at the local sibling checkout (`../NeuralAmpModeler-rs`), pinned via `ENGINE_COMMIT` in `variables.env`.
- **Measured durations (Ubuntu 26.04, `x86-64-v3`, floating `nightly`):** `asan` cold `199s`, `tsan` cold `122s` + `44s`, `fuzz` (3 targets × 60s, cold) `537s` + `61s`, full `scope=full` warm cache `693s`.

### 5.2 Direct Command Cheat Sheet

```bash
# -----------------------------------------------------------------------------
# 1. Static Quality Gate
# -----------------------------------------------------------------------------
./utils/lints.sh

# -----------------------------------------------------------------------------
# 2. Quick Discipline (development profile, non-ignored targets)
# -----------------------------------------------------------------------------
./utils/tests-quick.sh

# -----------------------------------------------------------------------------
# 3. Unit tests only
# -----------------------------------------------------------------------------
cargo test --features testing --lib

# -----------------------------------------------------------------------------
# 4. CLI end-to-end black-box tests
# -----------------------------------------------------------------------------
cargo test --features testing --test e2e_cli

# -----------------------------------------------------------------------------
# 5. Live PipeWire integration (requires a running daemon)
# -----------------------------------------------------------------------------
cargo test --features testing --release --test pw_integration -- --ignored --nocapture

# -----------------------------------------------------------------------------
# 6. Asynchronous recording integration (io_uring)
# -----------------------------------------------------------------------------
cargo test --features testing --release --test recording -- --ignored --nocapture

# -----------------------------------------------------------------------------
# 7. Distribution QA & packaging audit
# -----------------------------------------------------------------------------
cargo test --features testing --test distribution_qa

# -----------------------------------------------------------------------------
# 8. Release chain (human operator only): build -> long audit -> certify
# -----------------------------------------------------------------------------
./utils/build-release.sh --strict --package
./utils/tests-long.sh --strict --artifact
./utils/build-release.sh --strict --certify --install
```

---

## 6. Architectural Contracts & Quality Gates

The following contractual rules are enforced across test suites and CI checks:

| Quality Gate                 | Target Contract / Boundary Threshold                                                                                                                                                                                                                                                                                                                                                                                                                 | Enforcement Location                                              |
|:---------------------------- |:---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |:----------------------------------------------------------------- |
| **Real-Time Memory Safety**  | Exactly 0 heap allocations / deallocations in the RT callback.                                                                                                                                                                                                                                                                                                                                                                                       | Verified under `feature = "heap-audit"`                           |
| **Lock-Free Concurrency**    | Zero mutex locks or blocking system calls on the audio thread.                                                                                                                                                                                                                                                                                                                                                                                       | Architecture review & static analysis                             |
| **WAV Header Integrity**     | Finalized WAV `data` chunk header size must match the exact PCM payload bytes written to disk.                                                                                                                                                                                                                                                                                                                                                       | `tests/recording.rs`, `tests/recording_fault_injection.rs`        |
| **Buffer Size Domain**       | Strictly `{0} ∪ {2^k \| 16 ≤ 2^k ≤ 8192}`. Out-of-domain inputs reject fail-fast with typed `BufferSizeError`.                                                                                                                                                                                                                                                                                                                                       | `src/standalone/cli_domain/validators.rs`, `tests/e2e_cli.rs`     |
| **Silence Gate Domain**      | Polymorphic mode: `on`/`off` or `[-96.0, 0.0]` dBFS threshold with 10 dB Schmitt hysteresis. Rejected fail-fast on malformed inputs.                                                                                                                                                                                                                                                                                                                 | `src/standalone/cli_domain/gate.rs`, `tests/e2e_cli.rs`           |
| **RT Quantum Bounds**        | Maximum supported quantum is `MAX_BRIDGE_BUF` (8192 frames / 32,768 bytes). Larger descriptors reject fail-closed.                                                                                                                                                                                                                                                                                                                                   | `src/standalone/pw_host/rt_callback/pipeline.rs`                  |
| **RT Deadline Processing**   | Worst-case processing per quantum must be < 85% of quantum budget `(N/SR)` over 10,000 quantums.                                                                                                                                                                                                                                                                                                                                                     | `tests/rt_metrics.rs`, `utils/tests-long.sh` (`rt-deadline`)      |
| **Target CPU Baseline**      | Strictly `x86-64-v3` (AVX2, FMA, BMI2). No scalar runtime fallbacks.                                                                                                                                                                                                                                                                                                                                                                                 | `.cargo/config.toml`                                              |
| **AppStream XML Validity**   | Metainfo parses under strict XML; exactly one `<release>` tag matching `CARGO_PKG_VERSION` with a valid `date`.                                                                                                                                                                                                                                                                                                                                      | `tests/distribution_qa.rs`, `utils/lints.sh`                      |
| **Release Provenance**       | `target/dist/build-receipt.json` records artifact SHA-256, git provenance, locked engine provenance, and PGO/BOLT optimization evidence; reconciled fail-closed via `pipe_long_receipt build-status`.                                                                                                                                                                                                                                                | `src/receipt/build.rs` (`build/{ceremony,pgo_matrix,engine}.rs`), `utils/build-release.sh` |
| **Strict Release Preflight** | `--strict` fails in `env_verify` when `pipe_long_receipt engine-check --strict` rejects engine provenance or when the A/B ceremony receipt is absent/invalid (before PGO/BOLT); BOLT live profiling requires the launch PID's capture node `node.id` (resolved through its PipeWire clients) and plays the signal to that exact node.                                                                                                                | `utils/build-release.sh`                                          |
| **Metrology Tail Precision** | E2E latency gate enforces conservative histogram bounds (`p99_source=histogram`) with monotonic percentiles (`p50 <= p99 <= p999 <= max`, clamped to the exact maximum at the consumer); exact reservoir samples are labeled for coverage (`p99_exact_coverage=full\|partial`). Testing and heap-audit builds measure every playback callback; the gate requires at least 500 samples for p99 and reports `p999_ns=insufficient_samples` below 1000. | `tests/pw_integration.rs`, `src/standalone/rt_setup/telemetry.rs` |

### 6.1 End-to-End Cycle Timing Protocol

**Cycle definition.** A measured end-to-end cycle is one *delivered* bridge
generation: the interval from the capture callback start timestamp stamped in
that generation (`capture_tsc`, monotonic TSC nanoseconds) to the playback end
timestamp captured when the same generation is copied to the SPA output buffer
and the playback callback completes. The sampled DSP core time (`2. DSP Core`)
is a separate histogram; end-to-end timing never substitutes the sampled DSP
stage for the full callback path. Generations rejected as stale-epoch, muted,
missing/starvation or intentional-silence blocks are not delivered Fresh cycles
and are excluded from this metric.

**Deadline.** The deadline is the stream's own nominal quantum period, computed
from the geometry published by the capture callback per processed generation
(`StreamStatusFlags::publish_capture_cycle`, keyed by the capture start
timestamp):

`deadline_ns = floor(n_samples * 1_000_000_000 / rate)`

where `n_samples` and `rate` are copied into the same capture-cycle stamp as the
class, and no global fallback geometry is borrowed for a delivered cycle. A
sample is a deadline violation if and only if `e2e_nanos > deadline_ns`;
`e2e_nanos == deadline_ns` is not a violation. While geometry is missing or the
stamp was overwritten (lookup miss), the cycle is recorded in the dedicated
`unattributed` class with rate/quantum `0`, no violation, and the reported
deadline remains `0`.

**Classes and precedence.** Each delivered cycle with a valid stamp is assigned
to exactly one class using the fixed precedence
`renegotiation > swap > recording > normal`:

- `normal`: steady-state quantum with no transition signal.
- `swap`: `structural_applied > 0` in the capture prologue (resampler, cab-sim,
  neural cabinet, model/slimmable or oversampling swap) or a bridge epoch
  change relative to the previous processed capture cycle.
- `recording`: the recording transport has a producer and the recording
  failure flag is clear for the quantum.
- `renegotiation`: the active host rate changed relative to the previous
  processed capture cycle.
- `unattributed`: **GAP**. A delivered cycle whose capture-cycle stamp is
  missing or overwritten (table wrap) is counted here, never as `normal`, and
  has no deadline.
- `queue_full`: **GAP**. When the bridge writer skips a publication because the
  previous generation is still unconsumed, it increments the bridge drop
  counter but the skipped generation is never delivered to playback and no
  public per-delivered-cycle queue-full signal exists; the class slot is
  reserved and stays empty in production.

The capture callback publishes the class and geometry in a fixed 16-slot
lock-free atomic table keyed by the generation's capture timestamp; no
allocation, lock or channel is added to either RT path. A slot overwritten after
16 newer cycles misses the lookup and playback records the cycle as
`unattributed` (with zero geometry). Collection uses `Acquire` on the packed
stamp/class validation and saturating counters.

**Sampling.** Production measures one playback callback in 16 (`(count & 0xF) == 0`);
testing and heap-audit builds measure every callback. `N` is therefore the
number of *sampled cycles* in the telemetry window, not the total number of
callback invocations. The global `e2e_hist`, the optional exact reservoir, and
the per-class `e2e_class_metrics` buckets all receive the same sampled cycles.

**Reported fields.** Each class publishes a log-linear `LatencyHistogram` whose
sampled count `N`, exact maximum, p99 and p999 are reported off-RT in the
latency breakdown (percentiles clamped monotonically to the exact maximum), plus
a per-class `violations` count and the shared stream-derived `deadline_ns`.
Load context stays separate: the DSP core histogram and the 85 %-of-period
overload counter, adaptive-compute state, xruns/buffer misses and playback
scheduling/thread-divergence fields are reported alongside the timing window.
Platform provenance (architecture, OS, kernel, CPU features, host library
version, RT policy/affinity and huge-page state) comes from the diagnostic
system snapshot and RT telemetry; no wall-clock load average is synthesized.

**Error / GAP policy.** Missing rate or quantum geometry, an unmatched or
overwritten capture-class stamp and queue-full cycles are never assigned an
invented deadline or class: missing stamps are recorded in the `unattributed`
GAP bucket with no deadline, non-delivered silence/stale/muted generations are
excluded, and only delivered Fresh cycles with geometry enter the per-class
deadline-violation counters.

**Measurement scope.** Hosted CI runs are smoke checks only: they validate the
protocol and functional accounting on shared runners, which cannot certify
timing. Any deadline or tail-latency claim requires isolated-host measurement
by the operator with the target hardware, real-time scheduling and audio graph.

---

## 7. Script Contract & Automation Disciplines

All automation scripts in `utils/` follow a lean, predictable contract designed for deterministic automation and reproducible CI.

### 7.1 Script Classes & Error Handling

| Class                         | Scripts                                                                            | Error Handling                                                                                      | Rationale                                                             |
|:----------------------------- |:---------------------------------------------------------------------------------- |:--------------------------------------------------------------------------------------------------- |:--------------------------------------------------------------------- |
| **Class A — Interactive**     | `lints.sh`, `tests-quick.sh`, `perf-contract.sh`                                   | `set -euo pipefail`; aborts on first failure; `ERR` trap emits `RESULT: FAIL`.                      | Real-time developer loops; immediate failure conserves cycles.        |
| **Class B — Decoupled Audit** | `tests-long.sh`                                                                    | `set -o pipefail` (no `-e`, no `-u`); every phase records its status; exit `1` if any phase failed. | Pre-release audits collect all phase evidence without aborting early. |
| **Class C — Build**           | `build-release.sh`                                                                 | `set -euo pipefail`; aborts on first failure.                                                       | An intermediate build failure invalidates all downstream artifacts.   |
| **Class D — Manual Tool**     | `ab-opt-ceremony.sh`, `dynamic-audit.sh`, `verify_no_rt_alloc.sh`, `mod-update.sh` | `set -euo pipefail`.                                                                                | Operator-supervised, opt-in tools.                                    |

### 7.2 Output Protocol & Carrier Lifecycle (`utils/_lib.sh`)

1. **Phase Announcement**: `PHASE: <phase_name>`
2. **Phase Completion**: `PHASE: <phase_name> PASS|FAIL|GAP ... log=<path>`
3. **Unified Final Line**: `RESULT: PASS|PASS_WITH_GAPS|FAIL (<seconds>s) fails=<list|none> gaps=<list|none> scope=<full|partial>`
4. **Exit Codes**: `0` for success or `PASS_WITH_GAPS` outside strict mode; `1` for failure or gaps under `--strict`; `2` for usage errors. A usage/precondition failure detected after `lib_init` still closes through `finish`, so it emits exactly one `RESULT: FAIL` and writes the typed carrier before exiting `2`.
5. **Typed Status Carrier**: Each `finish` writes `target/logs/<script>-status.tsv`: one line, five TAB-separated columns:
   $$\text{<discipline>}\quad\text{<STATUS>}\quad\text{<gaps>}\quad\text{<fails>}\quad\text{<scope>}$$

### 7.3 Canonical Environment Variables

| Variable                                                               | Configured By                  | Read By                                 | Purpose & Semantics                                                                                                                                                                                                                                                                                                                                                                                            |
|:---------------------------------------------------------------------- |:------------------------------ |:--------------------------------------- |:-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `CI`                                                                   | CI Runner                      | `utils/lints.sh`                        | When `true`, verifies formatting via `--check` instead of applying changes.                                                                                                                                                                                                                                                                                                                                    |
| `NAM_RUN_ID`                                                           | `utils/_lib.sh` / CI           | All scripts & harnesses                 | Unique execution run identifier for isolating logs and receipts.                                                                                                                                                                                                                                                                                                                                               |
| `NAM_RT_STRICT`                                                        | `tests-long.sh --strict`       | `tests/rt_metrics.rs`                   | Promotes real-time GAP conditions to hard test failures.                                                                                                                                                                                                                                                                                                                                                       |
| `NAM_REQUIRE_CPP_ORACLE`                                               | `tests-long.sh --strict` / CI  | `tests/pipe_offline_parity.rs`          | Requires C++ NAMCore oracle presence; halts fail-closed if missing.                                                                                                                                                                                                                                                                                                                                            |
| `NAM_CORE_RENDER_BIN`                                                  | Shell / CI Runner              | `tests/pipe_offline_parity.rs`          | Absolute path to the compiled C++ reference render binary. Authoritative when set: an explicit value that is not a file fails closed in every mode (no silent fallback); unset, the engine fixture render is used and its absence is a `SKIP_CAPABILITY` GAP (hard failure under `NAM_REQUIRE_CPP_ORACLE=1`). Runs print `ORACLE_SOURCE[cpp]=<env-override\|engine-fallback>` and `ORACLE_SHA256[cpp]=<hash>`. |
| `NAM_PHASE_TIMEOUT_S`                                                  | Operator                       | `utils/tests-long.sh`                   | Overrides the per-phase timeout duration for long-audit test commands.                                                                                                                                                                                                                                                                                                                                         |
| `NAM_ENDURANCE_SECONDS`                                                | Operator                       | `tests/endurance.rs`                    | Wall-clock execution duration for the real-time endurance suite.                                                                                                                                                                                                                                                                                                                                               |
| `NAM_THERMAL_COOLDOWN_S`                                               | Operator                       | `utils/ab-opt-ceremony.sh`              | Cooling sleep in seconds between benchmark runs.                                                                                                                                                                                                                                                                                                                                                               |
| `NAM_BENCH_CORE`                                                       | Operator                       | `src/bin/pipe_perf_gate.rs`             | Explicit CPU core affinity for running benchmarks.                                                                                                                                                                                                                                                                                                                                                             |
| `NAM_LOG_LEVEL`                                                        | Operator                       | `src/main.rs`                           | Fallback log filter (`error`, `warn`, `info`, `debug`, `trace`) when `RUST_LOG` is unset.                                                                                                                                                                                                                                                                                                                      |
| `NAM_DISABLE_GATE`                                                     | Diagnostic (`testing` feature) | `src/main.rs`                           | When `1`, forces `DISABLE_GATE` on in `testing` builds.                                                                                                                                                                                                                                                                                                                                                        |
| `NAM_ARTIFACT_BIN` / `NAM_ARTIFACT_SHA256` / `NAM_RT_REQUIRE_ARTIFACT` | `tests-long.sh --artifact`     | `tests/rt_metrics.rs`                   | Preserved canonical binary path, expected SHA-256 digest, and mandatory flag for `rt_deadline_artifact_binary`.                                                                                                                                                                                                                                                                                                |
| `NAM_PW_LOG_SYNC`                                                      | Operator / diagnostic          | `src/standalone/pw_host/rt_log_ring.rs` | When `1`/`true` at install time, disables the RT log ring and restores the synchronous PW log path (diagnostic rollback, not RT-safe).                                                                                                                                                                                                                                                                         |
| `NAM_DIST_BIN`                                                         | Operator / distribution test   | `tests/distribution_qa.rs`              | Overrides the binary path used by distribution smoke checks.                                                                                                                                                                                                                                                                                                                                                   |

---

## 8. Coverage Matrix (Suite Hygiene)

Following the *"no tests for tests"* rule, the `NAM-Audio-Pipe` suite retains only product, PipeWire host, DSP, recording, public CLI, packaging, and fixture-integrity tests:

- **Removed (internal QA/receipts, 7 files / 66 tests):** `src/bin/{pgo_workload,ab_opt_bench,pipe_long_receipt}_test.rs` and `src/receipt/{ab_opt,build,release,long}_test.rs`.
- **Protected (retained):** RT/PipeWire pipeline, DSP, `recording`/`recording_fault_injection`, `e2e_cli`, `distribution_qa`, and `fixtures_freshness`.

---

## 9. References

- [NAM-Audio-Pipe Architecture](architecture.md) — Comprehensive threading model, host lifecycle, and memory layout.
- [`NeuralAmpModeler-rs`](https://github.com/fabiohl/NeuralAmpModeler-rs) — Agnostic neural DSP engine.
- [PipeWire Official Documentation](https://docs.pipewire.org/) — Linux audio graph daemon and SPA API reference.
