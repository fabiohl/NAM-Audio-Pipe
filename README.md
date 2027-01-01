<!--
SPDX-License-Identifier: GPL-3.0-or-later
Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
-->

# NAM-Audio-Pipe

![License](https://img.shields.io/badge/License-GPL--3.0--or--later-blue.svg) ![Rust](https://img.shields.io/badge/Rust-1.99%2B-orange.svg) ![PipeWire](https://img.shields.io/badge/PipeWire-%E2%89%A5%200.3.41-brightgreen.svg) ![Arch](https://img.shields.io/badge/Arch-x86--64%20%7C%20ARM64-blue.svg) ![Latency](https://img.shields.io/badge/Latency-Sub--ms-red.svg) ![RT-Safe](https://img.shields.io/badge/RT--Safe-Zero--Alloc-brightgreen.svg) ![SIMD](https://img.shields.io/badge/SIMD-AVX2%20x86--64--v3-blueviolet.svg) ![Parity](https://img.shields.io/badge/Parity-Dual--Oracle%20110--150dB%20SNR-success.svg) ![Recording](https://img.shields.io/badge/Recording-io__uring%2032bit%20WAV-yellow.svg)

**NAM-Audio-Pipe** is an ultra-low latency, real-time standalone PipeWire host application for [Neural Amp Modeler (NAM)](https://www.neuralampmodeler.com/) simulation on Linux.

Turn your Linux machine into a world-class, instantaneous guitar amplifier or studio rig. Powered directly by the cutting-edge [`NeuralAmpModeler-rs`](https://github.com/fabiohl/NeuralAmpModeler-rs) engine (v5.0.0, pinned to `ENGINE_COMMIT` in `variables.env` / resolved in `Cargo.lock`), NAM-Audio-Pipe connects directly to your native PipeWire audio graph without requiring heavyweight digital audio workstations (DAWs), complex JACK bridging, or Wine emulation layers.

Whether practicing at home, tracking live in the studio, or performing on stage, NAM-Audio-Pipe is designed for studio-grade tone with **low-latency responsiveness**, **sub-millisecond buffer sizes** (no universal zero-xrun guarantee; depends on host scheduling and audio graph), and **one-touch lock-free WAV recording**.

---

## ⚡ Why NAM-Audio-Pipe?

NAM-Audio-Pipe inherits the relentless engineering, mathematical precision, and raw performance of the [`NeuralAmpModeler-rs`](https://github.com/fabiohl/NeuralAmpModeler-rs) core engine, wrapping it in a standalone Linux application designed specifically for musicians and audio professionals:

### 🎯 1. Dual-Oracle Numerical Parity with C++ NAMCore (Near-Bit-Exact on Covered Fixtures)

The underlying engine is verified under a continuous dual-oracle regression suite against both the reference C++ NAMCore (`v0.6.0`, $f32$) and a double-precision $f64$ mathematical oracle tracking 35 fidelity baselines in `NeuralAmpModeler-rs` (separate from PipeWire host parity tests in `tests/pipe_offline_parity.rs`):

- **WaveNet A1/A2 Fixtures**: Representative covered baselines such as `BossWN-standard` maintain ESR $2.31 \times 10^{-14}$ against NAMCore ($136.4\text{ dB}$ SNR) and $9.05 \times 10^{-15}$ against the $f64$ oracle.
- **ConvNet Fixtures**: `convnet_relu` achieves ESR $9.33 \times 10^{-16}$ ($150.3\text{ dB}$ SNR).
- **LSTM Fixtures**: Covered baselines achieve ESR $7.86 \times 10^{-13}$ ($121.0\text{ dB}$ SNR, `lstm` Official) to $8.51 \times 10^{-12}$ ($110.7\text{ dB}$ SNR, `BossLSTM-1×16`); 192 kHz LSTM sequences remain excluded from the historical golden scope. The current engine pin is Core `v0.6.2`; historical results do not by themselves certify that version.
- **Perceptual Metric Validation**: Covered baseline fixtures verify multi-resolution STFT distance (e.g., `BossWN-standard` $6.46 \times 10^{-6}$, `BossLSTM-1×16` $2.82 \times 10^{-5}$), spectral convergence, and LUFS loudness constancy within floating-point tolerances (non-zero ESR).
- **`1→1` / `1→2` Host Model Coverage**: Loads standard `.nam` (JSON) and pre-transposed `.namb` v2 (binary, Gate-Major LSTM / Interleaved-4 WaveNet with CRC32, $< 1\text{ ms}$ load time) models across WaveNet A1/A2, LSTM (1 & 2 layers), ConvNet, Linear FIR/FFT, and Sequential compositions (`1→1` and `1→2` external amp/cabinet geometries enforced off-RT; `Sequential 1→2→1` chains with internal multichannel stages are accepted, while multi-input, `>2`-out, and inconsistent-container MIMO models are rejected fail-closed).

### 🚀 2. Unmatched CPU Efficiency & Headroom

Hand-written vector SIMD compute kernels (`x86-64-v3` AVX2/FMA baseline) monomorphized at compile-time with zero virtual dispatch:

- **Massive Real-Time Headroom**: On modern hardware (e.g., AMD Ryzen 7 5700U), a WaveNet Standard model processes a 64-sample buffer in just **$41.26\text{ µs}$**—consuming only **$3.1\%$** of the available $1.33\text{ ms}$ real-time budget. Modern WaveNet A2 models execute in **$13.76\text{–}18.68\text{ µs}$** ($1.0\text{–}1.4\%$), and lighter LSTM profiles execute in as little as **$6.44\text{ µs}$** ($0.5\%$ CPU).
- **Const-Generic Optimization & Dynamic Topologies**: Features 24 distinct model variants (16 static const-generic profiles + zero-allocation dynamic fallbacks). Canonical channel counts ($CH=16, 12, 8, 4, 3$), kernel sizes, and receptive fields are monomorphized at compile time, enabling aggressive LLVM loop unrolling and register allocation.
- **Zero-Vtable Dispatch**: The static `dispatch_simd!` engine eliminates all indirect function pointers and vtable lookups on the audio path. Compute kernels utilize tap-major memory layouts and instruction-level parallelism (`sum0..sum3`) unrolling.
- **Adaptive Compute FSM**: Dynamic CPU load-monitoring state machine with hysteresis (`--slim auto`) that automatically throttles model complexity under system spikes (Full → Reduced → Minimal) using 32 ms click-free linear crossfades to prevent buffer dropouts.
- **Microarchitecture Layout Optimization**: Compiled with Profile-Guided Optimization (PGO) and LLVM BOLT instruction reordering, validated and promoted through the automated A/B optimization ceremony (`utils/ab-opt-ceremony.sh`) to maximize CPU Instruction Cache (I-Cache) and TLB hit rates.

### 🛡️ 3. Strict Hard Real-Time Determinism (The Three Laws of Audio DSP)

Engineered from the ground up for zero-dropout live playing:

- **Zero Heap Allocations**: Scratch memory, model weights, and resamplers are pre-allocated. No `malloc` or `free` ever occurs on the audio thread (audited via `CountingAllocator`).
- **Zero Mutex Locks & 3-Tier GC Cascade**: State changes, model swaps, and telemetries communicate across bounded lock-free Single-Producer Single-Consumer (SPSC) rings backed by a 3-tier garbage collection cascade (*SPSC queue → 16-slot parking lot → overwrite ring*), ensuring safe off-RT resource deallocation without audio thread stalls.
- **Zero Blocking I/O**: Filesystem access, socket IPC, and logging macros are strictly excluded from the audio callback.
- **Denormal & Subnormal Armor**: Injects symmetric $-220\text{ dBFS}$ deterministic dither ($1.0 \times 10^{-11}$) combined with hardware MXCSR FTZ/DAZ reassertion on every processing block, preventing 10–100× CPU microcode penalties during digital silence with zero net DC drift.

### 🔊 4. Studio-Grade Native DSP Suite

No external audio libraries or third-party wrappers needed:

- **Zero-Latency Cabinet Simulation & SPA Delay Accounting**: Single exclusive cabinet slot (`--cab`) supporting Uniformly Partitioned Overlap-Save (UPOLS) FFT convolution for `.wav` impulse responses (**$1.24\text{ µs}$** for 2048-sample IRs, configurable `--cabsim-partition` `32`–`256` samples) **or** 1-in/1-out or 1-in/2-out `.nam`/`.namb` neural cabinet models at strict unity gain (isolated from amp calibration and `--ir-level-policy`), plus independent `--cab-bypass` with 64-sample cosine crossfade. Algorithmic priming latency is strictly declared to the PipeWire graph scheduler via SPA latency properties (`SPA_PARAM_Latency`), preserving constant delay compensation even while cabinet bypass is engaged (see [`docs/latency-spa-adr.md`](docs/latency-spa-adr.md)).
- **Minimum-Phase Polyphase Sinc Resampling**: Native 256 phases × 64 taps Kaiser sinc resampler (Kaiser $\beta=12$, design target $>105\text{ dB}$ stopband attenuation above the transition band, $< 0.05\text{ dB}$ passband ripple in measured 48 kHz roundtrips, zero pre-ringing, $0.65\text{–}1.30\text{ µs}$ execution) seamlessly adapts 48 kHz models to any host sample rate (44.1 kHz, 96 kHz, 192 kHz).
- **Sample-Rate-Independent (SRI) Anti-Aliasing Oversampling**: Multi-stage half-band polyphase FIR filters (`Off`, `2x`, `4x`, $>100\text{ dB}$ stopband attenuation) paired with `SriModelBank` for `(1,1)`, Dual-Mono, and coupled `(1,2)` models suppress high-frequency foldover aliasing ("digital fizz" and phantom downward-pitching artifacts on high-gain leads and bends) while preserving 100% of the amp's native tonality and output level (`Linear` models bypass automatically at 0 latency; coupled `(2,1)`/`(2,2)` topologies fall back to `Off` without rate-shifting). Use `off` for cleans/light crunch and zero added delay, `2x` (`+12` native samples) for general high-gain, and `4x` (`+18` native samples) for maximum lead smoothness.
- **Selectable Activation Precision**: Choose between `standard` (exact Taylor minimax, +89.5 dB average SNR gain over `fast` on LSTM models) and `fast` (Padé polynomial minimax approximation) to tailor math precision against CPU cycles.
- **Selectable Noise Gate Topologies (`--gate-mode`)**: Choose between **`musical`** (default log-domain continuous expander triggering pre-calibration and attenuating post-model / pre-CabSim IR to preserve natural cabinet tails) and **`silence`** (dual-threshold Schmitt gate with CPU-skipping shutoff), plus `legacy`, which follows the C++ expander equation but detects before input calibration; it is not equivalent to the reference plugin's detector when calibration changes the signal level.
- **Deliberate DSP Architectural Boundaries**:
  - **Omission of Integrated Tone Stack (EQ)**: Omitted by deliberate design to keep the standalone pipeline lean, deterministic, and modular. Equalization and tone shaping are best placed within the PipeWire graph via dedicated audio filter nodes or external visual patchbays (e.g. `qpwgraph` + Calf/LSP/Carla plugins).
  - **Post-Cabinet DC Filter**: A 5 Hz DC blocker runs after the cabinet stage and before output trim, limiter and meters; it is enabled by default and can be disabled with `--dc-blocker off`.

### 💾 5. High-Performance Asynchronous WAV Recording (`--record`)

Capture your tone directly to pristine 32-bit float stereo WAV files without touching DAW software:

- **Zero-Impact `io_uring` Engine**: Audio samples travel through a pre-allocated 64 KiB slot pool transport with safe, non-nullable memory references (~57% lower memory traffic than traditional rings) and write to disk via Linux `tokio-uring`.
- **Crash-Resilient Header Checkpointing**: Automatically updates WAV header chunk lengths and invokes `fsync` every 3 seconds, so an abrupt process termination loses at most about 3 seconds of audio after the last checkpoint. Behavior under power loss is not verified.
- **Automatic 4 GiB RIFF File Splitting**: Seamlessly splits extended jam sessions into continuous, gapless `_partN.wav` segments.
- **Continuous Capture Across Gate Pauses**: In `--gate-mode silence`, a gate-closed quantum is committed as a zero-copy *intentional-silence marker* — the RT thread only sends the frame count and the disk worker writes the matching zero frames. The take keeps its real duration (including rehearsal pauses) without copying zeros on the audio thread. Genuine transport loss (pool starvation, full ring) is never padded: it is counted as overrun and reported as a lossy capture. `--gate-mode musical` records continuously with expanded tails.

### 🐧 6. Deep Linux Real-Time Hardening

Optimizes the operating system kernel for audio automatically on launch:

- Locks application memory into physical RAM (`mlockall`) to prevent disk paging.
- Pins Power Management DMA latency to 0 µs (`/dev/cpu_dma_latency`), eliminating CPU C-state wake-up lag.
- Profiles `/proc/interrupts` in real-time to bind the audio thread to the least-contended CPU core away from hardware device IRQs.
- Disables Transparent Huge Pages (THP) to prevent background kernel memory compaction jitter.

---

## 🎸 Quick Start for Beginners (Plug & Play in 60 Seconds)

Getting started with guitar on Linux has never been easier. You do not need to configure JACK, compile kernel patches, or launch complex software suites.

```text
       Guitar / Bass
             │ (1/4" Instrument Cable)
             ▼
┌─────────────────────────┐
│ USB Audio Interface     │
│ (Focusrite, Behringer,  │
│  PreSonus, MOTU, etc.)  │
└────────────┬────────────┘
             │ (USB)
             ▼
┌─────────────────────────────────────────────────────────────┐
│ Linux Machine (PipeWire Audio Graph)                        │
│                                                             │
│   [Capture: Guitar DI] ──► [NAM-Audio-Pipe] ──► [Speakers]  │
│                                  │                          │
│                                  └──► (WAV Recording)       │
└─────────────────────────────────────────────────────────────┘
```

### Step 1: Compiling System Dependencies

On Ubuntu, Debian, Pop!_OS, or Linux Mint:

```bash
sudo apt update && sudo apt install -y build-essential pkg-config clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev
```

### Step 2: Grab a Guitar Model (.nam) & Cabinet IR (.wav)

Download free community-created amp models and impulse responses from:

- [Tone3000](https://tone3000.com/)

### Step 3: Run and Play

Plug in your guitar, select your instrument input in your system sound settings, and launch:

```bash
# Basic amp playback:
nam-audio-pipe --model ~/models/MyFavoriteAmp.nam

# Complete rig with amp model and speaker cabinet:
nam-audio-pipe --model ~/models/Plexi50W.nam --cab ~/irs/Greenback4x12.wav
```

You will hear your guitar processed with full neural simulation in real time!

> ### 💡 Pro-Tip: Visual Patching & Innovative Routing with [`qpwgraph`](https://gitlab.freedesktop.org/rncbc/qpwgraph)
>
> On startup, **`NAM-Audio-Pipe Processed Output`** (`NAM-Audio-Pipe-playback`) auto-connects to your default speakers/headphones, while **`NAM-Audio-Pipe Input`** (`NAM-Audio-Pipe-input`, virtual `Audio/Sink`) starts **unconnected** so you choose which hardware interface or desktop application feeds the rig. PipeWire's dynamic multimedia graph lets you route **any audio source** through the neural amp rig with zero extra quantum latency.
>
> Using a visual patchbay tool such as **`qpwgraph`** (or `Helvum`), follow these routing rules:
>
> - **Guitar DI / Live Playing:** Connect your audio interface capture port (e.g., `capture_FL` / `capture_FR`) to **`NAM-Audio-Pipe Input`** (`playback_FL` / `playback_FR`). Note that the capture sink is created with `StreamFlags::EXCLUSIVE`, so only one input source should be patched into it at a time (use an external mixer node if you want to blend multiple sources).
> - **Creative Re-Amping & Tone Coloration (VLC / Browsers / Synths):** Patch your application (Firefox, Chromium, VLC, MPV, software synthesizers, or drum samplers) straight into **`NAM-Audio-Pipe Input`** — **and disconnect the application's direct link to your speakers/headphones** (otherwise you will hear the dry unprocessed signal mixed over the processed output).
> - **Never Patch `NAM-Audio-Pipe Input:monitor_FL/FR` to Speakers:** PipeWire's `Audio/Sink` monitor ports tap the incoming audio *before* DSP processing. Processed audio always exits exclusively from **`NAM-Audio-Pipe Processed Output`**.
> - **Jam Along with Backing Tracks:** Route your browser or music player directly to your speakers/headphones while keeping only your guitar routed through **`NAM-Audio-Pipe Input`**.
> - **Live Dynamic Re-Routing:** Connections can be made, broken, or rerouted on the fly while playing—no audio dropouts, no driver reloading, and no engine restarts needed.
>
> Install `qpwgraph` easily via your package manager:
>
> ```bash
> sudo apt install qpwgraph   # Debian / Ubuntu / Pop!_OS
> # or via Flatpak: flatpak install flathub org.rncbc.qpwgraph
> ```

---

## 🥊 Feature Showcase & Technical Matrix

| Capability                       | Technical Implementation                                                                                                                                | Practical Musician / Engineering Impact                                                                                                     |
|:-------------------------------- |:------------------------------------------------------------------------------------------------------------------------------------------------------- |:------------------------------------------------------------------------------------------------------------------------------------------- |
| **Neural Amp Simulation**        | `NeuralAmpModeler-rs` engine (WaveNet A1/A2, LSTM, ConvNet, Linear, Sequential — `1→1`/`1→2` external host routes)                                      | Authentic tube amp tone with exact dynamic feel; multi-input, `>2`-out, and inconsistent-container MIMO models rejected fail-closed off-RT  |
| **Native PipeWire Routing**      | Direct Client API (`libpipewire-0.3-dev` $\ge 0.3.41$) via `pipewire` crate                                                                             | Seamless integration with `qpwgraph`, `Helvum`, and system audio patchbays                                                                  |
| **Latency Benchmark**            | Native quantums down to 64 samples ($1.33\text{ ms}$ at 48 kHz)                                                                                         | Imperceptible latency matching real analog hardware amplifiers                                                                              |
| **SPA Latency Publication**      | Real-time `SPA_PARAM_Latency` synchronization based on active DSP stages and graph rate                                                                 | Exact host delay compensation preventing phase alignment errors in complex graphs                                                           |
| **Real-Time Safety**             | Strict zero heap allocations, zero mutex locks, zero blocking I/O                                                                                       | Designed to avoid audio-thread allocations, locks and blocking I/O; no universal xrun or glitch guarantee (see Thread Priority & Stability) |
| **Numerical Accuracy**           | Core engine dual-oracle verified against C++ NAMCore `v0.6.0` $f32$ & $f64$ (35 fidelity baselines)                                                     | Covered baselines span $110\text{–}150\text{ dB}$ SNR (non-zero ESR; LSTM 192 kHz & post-tag Core excluded)                                 |
| **Const-Generic Profiles**       | 24 model variants (16 static compile-time profiles $CH=16, 12, 8, 4, 3$ + dynamic fallbacks)                                                            | Compile-time loop unrolling and optimal register allocation for canonical architectures                                                     |
| **Low-Latency Cabinet Slot**     | Exclusive slot for `.wav` IR (UPOLS FFT) or `1x1` / `1x2` `.nam`/`.namb` cabs + `--cab-bypass`                                                          | Natural cabinet tone ($1.24\text{ µs}$ UPOLS for 2048-tap IRs) with constant-latency bypass                                                 |
| **Multi-Rate Resampling**        | 256-phase × 64-tap Kaiser sinc resampler (design target >105 dB stopband; measured ripple 0.042–0.048 dB, see engine docs)                              | Pristine 44.1/48/96/192 kHz rate conversion in 0.65–1.30 µs with zero pre-ringing                                                           |
| **Anti-Aliasing Oversampling**   | SRI polyphase banks + half-band FIR filtering (`off`, `2x`, `4x`, $>100\text{ dB}$ stopband)                                                            | Suppresses high-gain foldover aliasing while preserving native amp tone and level (`Linear` auto-bypasses at 0 latency)                     |
| **Activation Math Modes**        | `standard` (exact Taylor minimax) vs `fast` (Padé polynomial approximation)                                                                             | Balance maximum floating-point precision (+89.5 dB avg SNR vs `fast` on LSTM) against minimal CPU cycles                                    |
| **Calibration & Output Safety**  | Per-sample `ParamSmoother` trims/calibration, resilient metadata (strict opt-in), 5 Hz DC blocker, and `soft-clip`/`true-peak`/`clamp` playback limiter | Click-free gain staging, transparent DC removal, and protected monitoring with raw recording                                                |
| **Noise Gate Topologies**        | `musical` (default pre-IR quadratic expander), `silence` (10 dB Schmitt hysteresis, CPU-skip), or `legacy` (C++ expander equation)                      | Eliminates pickup noise cleanly or lets natural cabinet tails ring out smoothly                                                             |
| **Binary `.namb` v2 Format**     | Pre-transposed memory layout (Gate-Major LSTM, Interleaved-4 WaveNet) with CRC32                                                                        | Lightning-fast model loading and live hot-swapping in $< 1\text{ ms}$ (vs ~50 ms JSON)                                                      |
| **Denormal Armor**               | Symmetric −220 dBFS dither injection + hardware MXCSR FTZ/DAZ                                                                                           | Prevents 10–100× CPU microcode stalls on digital silence with zero net DC drift                                                             |
| **Asynchronous WAV Recording**   | Non-blocking slot pool transport with safe references + Linux `tokio-uring` engine                                                                      | Lossless 32-bit float stereo recording straight to disk with zero audio thread burden                                                       |
| **Crash Protection**             | Periodic 3-second header checkpointing & 5-second graceful signal shutdown                                                                              | Limits loss on abrupt process termination to audio after the last checkpoint (power-loss behavior not verified)                             |
| **Kernel Latency Tuning**        | Real-time PM QoS ($0\text{ µs}$), `mlockall`, THP disable, CPU IRQ isolation                                                                            | Prevents CPU sleep states and operating system scheduler interruptions                                                                      |
| **Adaptive Compute**             | Dynamic CPU pressure monitoring (`--slim auto`) with 32 ms crossfading                                                                                  | Automatically throttles model complexity under system overload to prevent dropouts                                                          |
| **Desktop & Flatpak Deployment** | Standalone Flatpak bundle with AppStream metadata & `.desktop` launcher                                                                                 | 1-click install and sandboxed execution across all modern Linux distributions                                                               |

---

## 🏆 Measured Audio Fidelity & CPU Headroom

NAM-Audio-Pipe delivers world-class audio fidelity backed by the strict quality contract and empirical baselines established in [`NeuralAmpModeler-rs`](https://github.com/fabiohl/NeuralAmpModeler-rs).

### Dual-Oracle Parity & Perceptual Validation

Accuracy is validated in the core engine against two co-equal reference oracles across 35 fidelity baselines (distinct from host integration parity tests in `tests/pipe_offline_parity.rs`):

1. **Canonical C++ NAMCore Reference (`v0.6.0`, $f32$):** Verifies tolerance-bounded numerical parity (non-zero ESR) on covered WaveNet A1/A2, LSTM, ConvNet, and Linear fixtures (excludes LSTM 192 kHz from the historical scope; Core `v0.6.2` is the current pin, not automatically certified by those measurements).
2. **Double-Precision Reference ($f64$):** Quantifies numerical ideality and isolates floating-point rounding divergence where supported by the `f64` oracle.

| Covered Baseline Fixture   | Error-to-Signal Ratio (ESR) | Signal-to-Noise Ratio (SNR) | Multi-Resolution STFT |
|:-------------------------- |:--------------------------- |:--------------------------- |:--------------------- |
| **`BossWN-standard`**      | $2.31 \times 10^{-14}$      | $136.4\text{ dB}$           | $6.46 \times 10^{-6}$ |
| **`WaveNet A2-FiLM-Full`** | $1.20 \times 10^{-14}$      | $139.2\text{ dB}$           | $7.13 \times 10^{-6}$ |
| **`convnet_relu`**         | $9.33 \times 10^{-16}$      | $150.3\text{ dB}$           | $8.14 \times 10^{-7}$ |
| **`lstm` (Official 1×3)**  | $7.86 \times 10^{-13}$      | $121.0\text{ dB}$           | $3.08 \times 10^{-5}$ |
| **`BossLSTM-1×16`**        | $8.51 \times 10^{-12}$      | $110.7\text{ dB}$           | $2.82 \times 10^{-5}$ |

Covered baseline fixtures satisfy spectral convergence and LUFS loudness constancy tolerances within floating-point precision; this is not a universal guarantee across all community topologies, nor does it certify the current Core `v0.6.2` pin or the complete reference plugin.

### 1. Bare DSP Engine Core Microbenchmarks (`NeuralAmpModeler-rs`)

Execution times for isolated DSP kernels measured per **64-sample block at 48 kHz** ($1.33\text{ ms}$ real-time deadline budget) on an AMD Ryzen 7 5700U (`x86-64-v3` AVX2 baseline). These are historical engine baseline measurements recorded against `NeuralAmpModeler-rs` v4.1.0 on `rustc 1.100.0`, not a fresh certification of the current engine pin; the crate MSRV remains `1.99.0`:

| Component / Profile                            | Execution Time | RT Deadline Budget Used | Max Theoretical Instances |
|:---------------------------------------------- |:-------------- |:----------------------- |:------------------------- |
| **WaveNet Standard (CH=16)**                   | **41.26 µs**   | 3.1%                    | ~32 instances             |
| **WaveNet Lite (CH=12)**                       | **51.86 µs**   | 3.9%                    | ~25 instances             |
| **WaveNet Feather (CH=8)**                     | **14.63 µs**   | 1.1%                    | ~91 instances             |
| **WaveNet Nano (CH=4)**                        | **11.97 µs**   | 0.9%                    | ~111 instances            |
| **WaveNet A2 Full (CH=8)**                     | **18.68 µs**   | 1.4%                    | ~71 instances             |
| **WaveNet A2 Lite (CH=3)**                     | **13.76 µs**   | 1.0%                    | ~96 instances             |
| **LSTM 1-Layer (Hidden=16)**                   | **6.44 µs**    | 0.5%                    | ~207 instances            |
| **LSTM 2-Layer (Hidden=8)**                    | **6.91 µs**    | 0.5%                    | ~192 instances            |
| **ConvNet**                                    | **9.30 µs**    | 0.7%                    | ~143 instances            |
| **Linear FIR (RF=4 Direct)**                   | **0.17 µs**    | 0.01%                   | >1,000 instances          |
| **DSP Resampler (44.1 kHz → 48 kHz)**          | **1.30 µs**    | 0.10%                   | >1,000 instances          |
| **Cabinet IR Simulation (UPOLS 2048 taps)**    | **1.24 µs**    | 0.09%                   | >1,000 instances          |
| **Full Pipeline Base (Model + CabSim, No OS)** | **41.81 µs**   | 3.1%                    | ~31 instances             |
| **Full Pipeline HQ (Model + CabSim + 4× OS)**  | **170.23 µs**  | 12.8%                   | ~7 instances              |

### 2. Standalone PipeWire Real-Time Host Execution (`nam-audio-pipe`)

In live operation, `nam-audio-pipe` runs as a native PipeWire SPA client executing the complete end-to-end audio processing chain (Capture callback $\rightarrow$ Input gain & Noise Gate $\rightarrow$ Neural Model inference $\rightarrow$ UPOLS Cabinet Convolution $\rightarrow$ SPSC lock-free transport $\rightarrow$ Playback output):

| Host Metric / Invariant                     | Measured Specification                                                                                                             | Architectural Guarantee                                                                                                                                         |
|:------------------------------------------- |:---------------------------------------------------------------------------------------------------------------------------------- |:--------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Native Quantum Support**                  | 64 samples ($1.33\text{ ms}$ at 48 kHz)                                                                                            | Scheduling and jitter depend on hardware and host configuration                                                                                                 |
| **Full Rig CPU Budget Used (64 samp)**      | **$< 8\%$** (WaveNet Standard + CabSim)                                                                                            | Over **$> 92\%$** CPU headroom preserved for system and desktop UI                                                                                              |
| **Real-Time Memory Allocations**            | **0 heap allocations**                                                                                                             | Audited via `CountingAllocator` under `heap-audit`; static RT allocation scan in `utils/lints.sh`                                                               |
| **Lock-Free Concurrency**                   | SPSC lock-free atomic queues                                                                                                       | Zero mutexes, zero blocking system calls in audio callback                                                                                                      |
| **Selected Offline Parity vs $f64$ Oracle** | Native 48 kHz gates: A1 ESR $< 1.05 \times 10^{-12}$, LSTM $< 2.71 \times 10^{-11}$ (x86_64; aarch64 LSTM $< 1.0 \times 10^{-10}$) | 44.1/96 kHz resampled cases use ESR $< 10^{-9}$; selected steady-state fixtures, not the complete production chain or a latency test (`pipe_offline_parity.rs`) |
| **Thread Priority & Stability**             | `SCHED_FIFO` (priority 80–95) with PM QoS $0\text{ µs}$                                                                            | Reduces scheduling risk when privileges and host configuration permit it; no universal xrun guarantee                                                           |

> **Why This Matters for Live Guitarists:** Efficient DSP and real-time scheduling can leave headroom for other work when the hardware, audio configuration and workload are suitable. Latency, scheduling stability and dropouts must still be measured for the actual system and session.

**Performance regression validation:** `benches/rt_gate.rs` is the relative Criterion suite for the Pipe-owned hot paths, pinned by versioned hardware-class contracts in `docs/perf-contract_<hardware_class>.json` and checked with `utils/perf-contract.sh --check`/`--save` (tolerance $\max(\text{base} \times 1.1, \text{base} + 0.05\ \text{µs})$ across all 13 `MICRO_BATCH = 64` targets). `PIPE_Stage` covers SPA capture validation, `DspBridge` playback delivery, recording enqueue, saturated SPSC drain, and the RT log ring; `PIPE_Overhead` covers stress/production quanta, WAV/NAM cabinet-bypass crossfades, and the closed-gate CPU-skip path; `PIPE_FullCycle` anchors the full four-stage pipeline (SPA → A1/A2 + CabSim → recording → playback). All probes run outside the timed region. The hosted `long.yml` executes `cargo bench --features testing --bench rt_gate -- --test` as a functional smoke (no baseline, no latency assertion); relative `pipe-local` baselines and absolute `rt-deadline`/`rt-jitter` certification remain operator-only on an isolated core. `ab_opt_bench` drives the real four-stage pipeline for the PGO/BOLT ceremony.

---

## 🎛️ Musician's Playbook: Common CLI Recipes

### 1. The Clean Studio Rig (Crystal Clear Tone)

Ideal for clean jazz, funk, or acoustic simulation:

```bash
nam-audio-pipe \
  --model models/TwinReverb-Clean.nam \
  --cab irs/OpenBack2x12.wav \
  --gate -75
```

*Tip: `--gate -75` sets a gentle threshold, preserving delicate fingerpicking tails.*

### 2. High-Gain Metal Lead with 4× Oversampling

Eliminates aliasing foldover on heavy distortion leads:

```bash
nam-audio-pipe \
  --model models/HighGainDrive.nam \
  --cab irs/Vintage4x12.wav \
  --oversample 4x \
  --gate -50
```

*Tip: `--gate -50` silences single-coil hum and high-gain hiss between riffs.*

### 3. Ultra-Low Latency Live Performance (64-Sample Quantum)

For maximum responsiveness during stage monitoring:

```bash
nam-audio-pipe \
  --model models/PlexiLead.nam \
  --cab irs/4x12-Greenback.wav \
  --buffer-size 64 \
  --activation fast
```

*Tip: `--activation fast` selects Padé polynomial activations for maximum CPU speed.*

### 4. Practice & Record Jam Session to Disk

Records your complete processed guitar take directly to a timestamped WAV file:

```bash
nam-audio-pipe \
  --model models/OverdriveAmp.nam \
  --cab irs/Cab1x12.wav \
  --record \
  --record-dir ~/Music/GuitarJams
```

*Files save as `capture_YYYYMMDD_HHMMSS.wav`. In `silence` gate mode, closed-gate pauses are preserved as zero frames; `musical` mode records continuously. Transport overruns are reported as loss.*

### 5. Running in Dry Bypass (Audio Interface / Latency Testing)

Stream dry audio through PipeWire without loading a model:

```bash
nam-audio-pipe --gate off
```

---

## 🖥️ Supported Platforms & Architectures

| Architecture                 | Platform Tier           | Continuous Integration                                                                 | Real-Time Hardware Certification                                                                                                                              | Notes                                                                                                                                                             |
|:---------------------------- |:----------------------- |:-------------------------------------------------------------------------------------- |:------------------------------------------------------------------------------------------------------------------------------------------------------------- |:----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Linux `x86_64`**           | **Tier 1 (Reference)**  | Blocking (`lints`, `quick`, `msrv`); manual hosted `long` QA + manual Miri audit       | Operator gate: bare-metal RT deadline/jitter and certification receipts bound to the artifact SHA (`docs/testing.md` §4–§5); CI success does not replace them | Requires `x86-64-v3` baseline (AVX2, FMA, BMI2). Supports full PGO + LLVM BOLT optimization pipeline.                                                             |
| **Linux on ARM (`aarch64`)** | **Tier 2 (Compatible)** | Blocking compile/lint (`linux-arm64-lints`) and quick test suite (`linux-arm64-quick`) | Not formally tested on bare-metal hardware                                                                                                                    | Compiles cleanly on native ARM64 runners (`ubuntu-26.04-arm`). Architecture flags are scoped in `.cargo/config.toml`, and pure-Rust SPA logging supports AAPCS64. |

> [!NOTE]
> **Linux on ARM Status**: While NAM-Audio-Pipe continuously compiles, passes static analysis, and is architecturally compatible on Linux on ARM (`aarch64`), formal validation on physical ARM audio workstations (such as real-time audio deadline certification, bare-metal ALSA/PipeWire driver testing, and hardware latency profiling) has not yet been formally conducted.

---

## 📦 Installation & Packaging Options

NAM-Audio-Pipe can be run directly via Cargo, compiled into a standalone hyper-optimized binary, or installed as a sandboxed Flatpak application.

### Option A: Standalone Flatpak Application (Recommended for Users)

NAM-Audio-Pipe is packaged as an autonomous desktop Flatpak (`io.github.fabiohl.NAMAudioPipe`), targeting the `org.freedesktop.Platform//26.08` runtime. It provides an isolated, reliable environment with direct low-latency PipeWire IPC access.

#### Install Local Bundle

```bash
# Latest published stable release:
flatpak install --user --reinstall target/dist/nam-audio-pipe-v1.3.0-linux-x86_64-v3.flatpak

# Local build from this development tree (Cargo.toml version 1.4.0, unreleased):
flatpak install --user --reinstall target/dist/nam-audio-pipe-v<version>-linux-x86_64-v3.flatpak
```

#### Run via Flatpak

```bash
# 1. Inspect environment diagnostics:
flatpak run io.github.fabiohl.NAMAudioPipe --diagnose

# 2. Run amp simulation reading models from your home directory:
flatpak run io.github.fabiohl.NAMAudioPipe \
  --model ~/models/Amp.nam \
  --cab ~/irs/Cabinet.wav \
  --buffer-size 64
```

The Flatpak bundle exports native desktop launchers and high-resolution icons to your application menu, including desktop actions for **Run in bypass** and **Diagnostics**.

---

### Option B: Simple Direct Cargo Build (Development & Testing)

For developers working on source code or rapid testing on `x86_64` or Linux on ARM:

```bash
# Direct development execution:
cargo run --release --bin nam-audio-pipe -- --model /path/to/amp_model.nam

# Build standard release binary:
cargo build --release --bin nam-audio-pipe
```

The compiled binary will be located at `target/release/nam-audio-pipe`.

> **Building on Linux on ARM (ARM64)**: Standard Cargo compilation works out-of-the-box (`cargo build --release --bin nam-audio-pipe`). Microarchitecture flags (`x86-64-v3`) in `.cargo/config.toml` are automatically scoped to `x86_64` targets, generating clean, native AArch64 code on ARM systems.

---

### Option C: Hyper-Optimized Native Binary (`./utils/build-release.sh`)

For maximum performance in mission-critical live setups and stage environments, compile using the automated multi-stage optimization pipeline combining **Profile-Guided Optimization (PGO)** and **LLVM BOLT**:

```bash
# 1. Build hyper-optimized PGO + LLVM BOLT binary into target/dist/:
./utils/build-release.sh --strict

# 2. Run the long audit against the canonical artifact:
./utils/tests-long.sh --strict --artifact

# 3. Certify and install locally to ~/.local/bin/nam-audio-pipe:
./utils/build-release.sh --strict --certify --install
```

| Canonical Option | Purpose                                                                                                                                                                                                  |
|:---------------- |:-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--strict`       | Enforces fail-closed mode: requires a valid A/B ceremony receipt (`target/logs/ab-opt-ceremony-receipt.json`) with verdict `PGO+BOLT`, `PGO-ONLY` or `UNOPTIMIZED`; a missing or rejected receipt aborts |
| `--package`      | Generates distribution tarball (`.tar.zst`) and Flatpak bundle (`.flatpak`) in `target/dist/`                                                                                                            |
| `--certify`      | Does not recompile: validates artifact SHA-256 and reconciles build receipt with long audit evidence                                                                                                     |
| `--install`      | Valid with `--certify`: installs the certified binary to `~/.local/bin/nam-audio-pipe` (and Flatpak if packaged)                                                                                         |
| `-h, --help`     | Displays command-line help screen and exits                                                                                                                                                              |

This automated builder executes:

1. **Profile-Guided Optimization (PGO)**: Instruments DSP kernels across quantum matrices (32 to 1024 frames) and model families, generating profile traces to guide branch prediction and loop vectorization.
2. **LLVM BOLT**: Rearranges basic blocks in machine code using Linux `perf` sample traces to minimize CPU Instruction Cache (I-Cache) and TLB misses.
3. **Automated A/B Optimization Ceremony**: Evaluates median P99 cycles across all canonical topologies (`wavenet_a1`, `wavenet_a2`, `lstm`) with an explicit 1.0% promotion margin (`utils/ab-opt-ceremony.sh`, using `llvm-bolt -instrument` + `merge-fdata` when hardware LBR is absent), cleanly falling back to proven PGO-only or proven plain release when higher-tier margins are not met.
4. **Static Hotspot Gates**: Enforces zero `zmm` registers (AVX-512 opt-in policy), zero `libm` calls in RT paths, and zero heap allocations.
5. **Verified Local Installation (`--certify --install`)**: Reconciles the build and audit receipts, then installs the verified artifact directly to `~/.local/bin/nam-audio-pipe`.

---

### Option D: Official Release & Certification Chain (Production)

For distributors and release publishing, the official release pipeline enforces strict separation between compilation, stress testing, and cryptographic verification:

```bash
# 1. Build canonical optimized release artifact and packages into target/dist/
./utils/build-release.sh --strict --package

# 2. Audit the canonical artifact under heavy soak, RT deadline, and zero-alloc stress
./utils/tests-long.sh --strict --artifact

# 3. Certify release compliance using the generated receipts and install without recompilation
./utils/build-release.sh --strict --certify --install
```

---

## 🎛️ Command-Line Interface (CLI) Reference

```text
nam-audio-pipe [OPTIONS]
```

| Flag / Option                     | Parameter Domain / Values                                                         | Default                                                                 | Operational Description                                                                                                                                                                                                                                                                                                                                                                                                                                          |
|:--------------------------------- |:--------------------------------------------------------------------------------- |:----------------------------------------------------------------------- |:---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `-m, --model <FILE>`              | Filepath (`.nam`, `.namb`)                                                        | *None (Bypass)*                                                         | Path to neural amplifier model file. Invalid path fails fast before PipeWire initialization.                                                                                                                                                                                                                                                                                                                                                                     |
| `-c, --cab <FILE>`                | Filepath (`.wav`, `.nam`, `.namb`)                                                | *None (Bypass)*                                                         | Path to cabinet asset (`.wav` IR or 1-in/1-out / 1-in/2-out neural cabinet). Invalid asset fails with code 4 unless `--cab-optional`.                                                                                                                                                                                                                                                                                                                            |
| `--cab-optional`                  | Flag                                                                              | `false`                                                                 | Missing or unreadable `--cab` warns and continues without cabinet simulation.                                                                                                                                                                                                                                                                                                                                                                                    |
| `--cab-bypass`                    | Flag                                                                              | `false`                                                                 | Starts with cabinet slot bypassed at constant SPA latency (crossfade & dry-delay aligned).                                                                                                                                                                                                                                                                                                                                                                       |
| `-i, --input-gain <DB>`           | Float (`-96.0` to `+30.0` dB)                                                     | `0.0`                                                                   | Input gain adjustment prior to neural inference.                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `-o, --output-gain <DB>`          | Float (`-96.0` to `+30.0` dB)                                                     | `0.0`                                                                   | Output gain adjustment after cabinet simulation.                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `-b, --buffer-size <SAMPLES>`     | `{0} ∪ {2^k \| 16 ≤ 2^k ≤ 8192}`                                                  | `256`                                                                   | PipeWire quantum block size in samples (`0` for auto-negotiation).                                                                                                                                                                                                                                                                                                                                                                                               |
| `--cabsim-partition <N>`          | `32`, `64`, `128`, `256` samples                                                  | `128`                                                                   | Cab-sim UPOLS partition size. Lower values reduce algorithmic latency at slight CPU cost.                                                                                                                                                                                                                                                                                                                                                                        |
| `--ir-level-policy <MODE>`        | `loudness-normalized`, `rms`, `peak-normalized`, `preserved`, `legacy-nam-plugin` | `loudness-normalized`                                                   | Cabinet IR gain policy applied per channel: continuous K-weighted LUFS normalization (default), flat RMS, peak normalization, 1:1 amplitude, or C++ scaling ($10^{-18/20} \times 48000/f_s$). Stereo WAVs load; with a stereo IR (distinct L/R taps) a mono amp output convolves the left IR into L and the right IR into R (two convolutions instead of one). Bit-identical L/R IRs are detected at load time and keep the single-convolution mirror fast path. |
| `--calibrate-input <on\|off>`     | `on`, `off`, `true`, `false`, `1`, `0`                                            | `off`                                                                   | Enables pre-nonlinearity input calibration using model `input_level_dbu`. Missing metadata warns and falls back to unity unless `--strict-calibration`.                                                                                                                                                                                                                                                                                                          |
| `--input-calibration-level <DBU>` | Float (`-60.0` to `+60.0` dBu)                                                    | `12.0`                                                                  | Reference 0 dBFS input level in dBu for input calibration and `calibrated` output mode.                                                                                                                                                                                                                                                                                                                                                                          |
| `--output-mode <MODE>`            | `raw`, `normalized`, `calibrated`                                                 | `normalized`                                                            | Output gain mode: unity (`raw`), `-18 LUFS` via `loudness` (`normalized`), or `output_level` (`calibrated`). Missing metadata warns and falls back to unity unless `--strict-calibration`.                                                                                                                                                                                                                                                                       |
| `--strict-calibration`            | Flag                                                                              | `false`                                                                 | Fails startup with exit code 3 when requested calibration/output metadata is missing (default is warn + unity fallback).                                                                                                                                                                                                                                                                                                                                         |
| `--dc-blocker <on\|off>`          | `on`, `off`, `true`, `false`, `1`, `0`                                            | `on`                                                                    | Post-IR 5 Hz DC blocker (`f64` TDF-II). Removes offset before output trim and the playback limiter.                                                                                                                                                                                                                                                                                                                                                              |
| `--output-limit <MODE>`           | `soft-clip`, `true-peak`, `clamp`, `off`                                          | `soft-clip`                                                             | Playback-only output protection: zero-latency residual-ADAA `soft-clip`, 4× look-ahead `true-peak` (latency included in the initial SPA snapshot and in the control loop using the applied limiter rate), hard `clamp`, or `off`. `--record` float WAV output is never limited.                                                                                                                                                                                  |
| `--oversample <off\|2x\|4x>`      | `off`, `2x`, `4x`                                                                 | `off`                                                                   | Half-band polyphase anti-aliasing oversampling factor.                                                                                                                                                                                                                                                                                                                                                                                                           |
| `--activation <MODE>`             | `standard`, `fast`                                                                | `standard`                                                              | Math precision: `standard` (exact Taylor minimax) vs `fast` (Padé polynomial approximation).                                                                                                                                                                                                                                                                                                                                                                     |
| `--slim <auto\|full\|lite>`       | `auto`, `full`, `lite`                                                            | `auto`                                                                  | Adaptive compute: automatically swaps submodels under CPU pressure to prevent dropouts.                                                                                                                                                                                                                                                                                                                                                                          |
| `--gate <MODE>`                   | `on`, `off`, or `[-96.0, 0.0]` dBFS                                               | `on` (`-70 dB`)                                                         | Gate enable/threshold configuration. Numeric thresholds derive the `GateConfig` closing threshold via the 10 dB Schmitt relation.                                                                                                                                                                                                                                                                                                                                |
| `--gate-mode <MODE>`              | `silence`, `musical`, `legacy`                                                    | `musical`                                                               | Noise gate topology: `musical` (continuous pre-IR log-domain expander, default), `silence` (block-RMS CPU-skipping gate), or `legacy` (C++ parity).                                                                                                                                                                                                                                                                                                              |
| `--cpu <INDEX>`                   | Integer core ID                                                                   | *Dynamic IRQ selection*                                                 | Manually binds the real-time audio thread to a specific CPU core.                                                                                                                                                                                                                                                                                                                                                                                                |
| `--record`                        | Flag                                                                              | `false`                                                                 | Enables asynchronous 32-bit float stereo WAV recording via `io_uring`.                                                                                                                                                                                                                                                                                                                                                                                           |
| `--record-dir <DIR>`              | Directory path                                                                    | `$XDG_MUSIC_DIR/NAM-Audio-Pipe` (or `~/Music/NAM-Audio-Pipe`, else `.`) | Output directory for saved audio takes (auto-created if missing).                                                                                                                                                                                                                                                                                                                                                                                                |
| `--fail-fast`                     | Flag                                                                              | `false`                                                                 | Disables bounded reconnect cycle: exits immediately on PipeWire daemon disconnect.                                                                                                                                                                                                                                                                                                                                                                               |
| `--reconnect-timeout <SECS>`      | Seconds (`integer >= 0`)                                                          | `11.75` (6 attempts)                                                    | Caps the per-episode reconnect retry backoff budget; at least one attempt is always kept (`0` still performs one retry).                                                                                                                                                                                                                                                                                                                                         |
| `--color <WHEN>`                  | `auto`, `always`, `never`                                                         | `auto` (respects `NO_COLOR`)                                            | Controls ANSI color output for diagnostic banners and terminal messages.                                                                                                                                                                                                                                                                                                                                                                                         |
| `--diagnose`                      | Flag                                                                              | `false`                                                                 | Emits technical diagnostic bundle and exits.                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `--diagnose-full`                 | Flag                                                                              | `false`                                                                 | Emits diagnostic bundle with unredacted raw paths and exits.                                                                                                                                                                                                                                                                                                                                                                                                     |
| `--pause`                         | Flag                                                                              | `false`                                                                 | Waits for Enter before exiting on interactive terminals (used by `.desktop` Diagnostics).                                                                                                                                                                                                                                                                                                                                                                        |
| `-h, --help`                      | Flag                                                                              | —                                                                       | Displays command-line help screen and exits.                                                                                                                                                                                                                                                                                                                                                                                                                     |

---

### Exit Code Taxonomy

NAM-Audio-Pipe returns typed exit codes to distinguish invocation mistakes from hardware or runtime failures:

| Exit Code | Classification   | Meaning / Trigger Condition                                                                                                                                                          | Remediation Guidance                                                     |
|:---------:|:---------------- |:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |:------------------------------------------------------------------------ |
| **0**     | Success          | Normal termination or successful `--help` / `--diagnose`.                                                                                                                            | None.                                                                    |
| **1**     | Generic / Forced | Uncategorized failure or hard escalation after termination grace window timeout.                                                                                                     | Inspect application error logs.                                          |
| **2**     | Usage Error      | Malformed CLI arguments, non-power-of-two/out-of-range buffer size, missing or unreadable input paths, or non-UTF-8 paths.                                                           | Review command syntax with `--help`.                                     |
| **3**     | Model Load Error | Model load/validation failure for a readable `.nam`/`.namb` (corrupt, unsupported architecture, invalid topology), or strict calibration metadata failure.                           | Verify `.nam`/`.namb` integrity or metadata.                             |
| **4**     | Cab Asset Error  | Cabinet asset load failure (malformed/unsupported `.wav` IR or `.nam`/`.namb` cab) or rejected 1x1/1x2 geometry; a missing/unreadable path is usage error 2 unless `--cab-optional`. | Check file format/geometry (must be 1x1 or 1x2) or use `--cab-optional`. |
| **5**     | Backend Error    | PipeWire daemon unreachable or stream initialization failed.                                                                                                                         | Check PipeWire daemon status (`systemctl --user status`).                |
| **6**     | Recording Error  | Recording directory unwritable, `io_uring` failed, or buffer overruns occurred.                                                                                                      | Check disk permissions and available space.                              |

---

## 🔀 PipeWire Graph Topology & Auto-Routing

On startup, NAM-Audio-Pipe registers dedicated capture and playback nodes in the PipeWire graph:

| Internal Node Name        | Patchbay Label (`qpwgraph`)       | Media Class           | Function in Audio Graph                                                              |
|:------------------------- |:--------------------------------- |:--------------------- |:------------------------------------------------------------------------------------ |
| `NAM-Audio-Pipe-input`    | `NAM-Audio-Pipe Input`            | `Audio/Sink` (Input)  | Exclusive virtual capture sink (starts unconnected) receiving guitar DI or app audio |
| `NAM-Audio-Pipe-playback` | `NAM-Audio-Pipe Processed Output` | `Stream/Output/Audio` | Auto-connected playback stream emitting processed audio to speakers or headphones    |

- **Causal Intra-Quantum Ordering**: Both nodes share scheduling groups (`node.group = "nam-audio-pipe-dsp"` / `node.link-group = "nam-audio-pipe-link-group"`), and the playback stream uses `PW_STREAM_FLAG_TRIGGER` driven by the capture RT callback so capture and playback run in sequence within the same quantum (zero extra quantum latency).
- **SPA Latency Compensation**: Stream latency properties (`SPA_PARAM_Latency`) publish the algorithmic delay (cab-sim partition latency + resampler + oversampling + the `true-peak` limiter look-ahead actually applied by playback RT) in sample units to the graph scheduler; see [`docs/latency-spa-adr.md`](docs/latency-spa-adr.md) §3.
- **Default-Sink Auto-Connect & Dual-Stream Isolation**: `NAM-Audio-Pipe-playback` delegates default hardware output selection to PipeWire/WirePlumber (`AUTOCONNECT`), while the isolated `DspBridge` separation between `Audio/Sink` capture and `Stream/Output/Audio` playback prevents `monitor_*` dry leakage and acoustic feedback loops.
- **Visual Patchbay Support**: Nodes are clearly labelled and easily connected using visual patchbays such as **`qpwgraph`**, **`Helvum`**, or **`Carla`**. Seamlessly patch physical guitar inputs, desktop browsers, media players, software synthesizers, or DAW tracks into `NAM-Audio-Pipe Input` (`NAM-Audio-Pipe-input`) for instant live processing and re-amping (remembering to disconnect the source's direct speaker link and leave `monitor_FL/FR` unconnected).

---

## 🧪 Quality Assurance & Verification Suite

NAM-Audio-Pipe maintains enterprise-grade reliability through an automated testing and verification suite located in [`utils/`](utils/):

```bash
# 1. Static quality gate (formatting applied/verified, check, clippy -D warnings, cross-target, doc, SPDX, policies, RT alloc scan, packaging, script budget):
./utils/lints.sh

# 2. Quick discipline (all non-ignored targets, development profile):
./utils/tests-quick.sh

# 3. Optional dynamic safety audit (floating nightly: Miri, ASan, TSan, cargo-fuzz):
./utils/dynamic-audit.sh --only miri

# 4. Release chain (human operator only): build -> long audit -> certify.
# The long suite covers accelerated soak, zero-alloc heap audit, RT deadline/jitter,
# endurance, live PipeWire, io_uring and offline f64 parity.
./utils/build-release.sh --strict --package
./utils/tests-long.sh --strict --artifact
./utils/build-release.sh --strict --certify --install
```

For complete architectural details on testing, verification phases, and real-time compliance criteria, consult [`docs/testing.md`](docs/testing.md).

---

## 📚 Technical Documentation Directory

- **[Gain staging contract](https://github.com/fabiohl/NeuralAmpModeler-rs/blob/main/docs/gain-staging.md):** chain order, per-sample smoothing, calibration resolution and host range contracts.

- **[Output protection](https://github.com/fabiohl/NeuralAmpModeler-rs/blob/main/docs/output-protection.md):** DC blocker, limiter policies, latency/PDC and the raw-recording invariant.

- [`docs/architecture.md`](docs/architecture.md) — Comprehensive architecture bible: dual-stream PipeWire topology, `DspBridge` shared memory layout, SPSC GC cascade, Linux RT hardening, and asynchronous `io_uring` WAV recording.

- [`docs/testing.md`](docs/testing.md) — Testing architecture, unit/integration inventory, 11-phase long audit suite, script contract, and compiler optimization pipeline.

- [`docs/latency-spa-adr.md`](docs/latency-spa-adr.md) — Architecture decision record: PipeWire SPA latency publication, sample-rate vs nanosecond evaluation invariants, UPOLS partition alignment, and graph delay compensation.

- [`CHANGELOG.md`](CHANGELOG.md) — Project release history, version milestones, and feature additions.

---

## 🙏 Credits & Acknowledgments

- **Steven Atkinson** — Creator of [Neural Amp Modeler (NAM)](https://github.com/sdatkinson/neural-amp-modeler) for revolutionizing open-source deep learning guitar modeling.
- **The PipeWire Project** (Wim Taymans and contributors) — For creating the high-performance Linux multimedia routing subsystem that makes ultra-low latency audio accessible to everyone.
- **Tone3000 / ToneHunt Community** — For hosting and curating thousands of exceptional, free neural amp models for guitarists worldwide.

---

## ⚖️ License & AI Transparency

### AI Transparency Note

The software architecture, real-time safety guarantees, DSP pipeline design, and microarchitectural optimizations are intellectual work (and passion) of the maintainer (**Fábio Lima**). Implementation and continuous refinement were accelerated through pair programming (*Vibe Coding*) using cutting-edge artificial intelligence models (Gemini, Claude, Grok, DeepSeek and others) within Google Antigravity IDE. AI is an amplifier of human intent, transforming ambitious vision into robust software.

### License

This project is licensed under the **GNU General Public License v3.0 or later** (**GPL-3.0-or-later**). See [LICENSE.txt](LICENSE.txt) for complete license terms. Third-party attribution for the Apache-2.0 `NeuralAmpModeler-rs` engine is in [NOTICE](NOTICE), which is included in the distributed tarball and Flatpak bundle.
