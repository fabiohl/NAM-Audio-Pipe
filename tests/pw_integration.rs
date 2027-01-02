// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PipeWire Pipeline Integration (End-to-End) Test
//!
//! Validates the full lifecycle of the PipeWire host: context initialization,
//! SPSC channel setup, gain parameter injection, and graceful shutdown.
//!
//! Requires a running PipeWire daemon (session or system). Without it, the test
//! is skipped by the `#[ignore]` attribute; `utils/tests-long.sh` PHASE8
//! auto-detects the daemon via `pw-cli info`.

use nam_audio_pipe::standalone::cli;
use nam_audio_pipe::standalone::pw_host::{self, PipewireHostConfig, StreamStatusFlags};
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{self, GcOverflowBuffer, RtStatusFlags};
use neural_amp_modeler_rs::dsp::oversample::OversampleFactor;
use rtrb::RingBuffer;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

mod common;

/// Minimum number of sampled E2E observations in the measurement window
/// (playback samples 1 in 16 callbacks, so 64 sampled observations = 1024
/// real audio quantums) so the reservoir and histogram carry a meaningful tail.
const E2E_MEASURE_SAMPLES: u64 = 64;

/// Minimum wall-clock measurement window (whichever is longer with the sample
/// target, so a coarse quantum still yields a real time series).
const E2E_MIN_WINDOW: Duration = Duration::from_secs(3);

/// Hard ceiling for the measurement window: 6 seconds (strictly below the
/// 10-second periodic telemetry reset in `poll_rt_status`, which resets
/// `e2e_hist` and `e2e_exact` every 100 polls × 100 ms = 10 s).
const E2E_MAX_WINDOW: Duration = Duration::from_secs(6);

/// The script (`utils/tests-long.sh` PHASE8) only executes
/// this test after `pw-cli info 0` succeeded. A `pw-cli` failure INSIDE the
/// test therefore means the daemon vanished mid-run or the script↔test
/// probes diverged — a silent `return` would let the script print
/// `LIVE_PW=RAN` with zero DSP executed. Fail closed instead: panic.
fn assert_daemon_probe_consistent() {
    if !common::probe_pipewire_daemon() {
        panic!(
            "pw-cli info 0 failed inside the test after the script probe \
             passed — daemon vanished or probes diverged. Refusing to emit \
             LIVE_PW=RAN without real DSP execution."
        );
    }
}

/// Tests the basic initialization and communication of the PipeWire pipeline.
///
/// This test simulates the full lifecycle of the engine:
/// 1. Creation of SPSC RingBuffers for commands and telemetry.
/// 2. Spawning the audio thread (host).
/// 3. Sending gain parameters via the control channel.
///
/// Measures end-to-end metrics for a given buffer size.
fn run_smoke_session(buffer_size: u32) -> (u64, u64, u64, u32, u32, u32, u32) {
    let (mut param_prod, param_cons) = RingBuffer::new(4);
    let (gc_prod, gc_cons) = RingBuffer::new(4);
    let (res_prod, res_cons) = RingBuffer::new(2);
    let (cs_prod, cs_cons) = RingBuffer::new(2);
    let (sl_prod, sl_cons) = RingBuffer::new(2);
    let (os_prod, os_cons) = RingBuffer::new(2);

    let gc_overflow = Arc::new(GcOverflowBuffer::new(64));
    let rt_status = Arc::new(RtStatusFlags::default());

    let rt_clone = rt_status.clone();
    let gc_overflow_clone = gc_overflow.clone();
    let sys = SystemSnapshot::capture();
    let stream_status = Arc::new(StreamStatusFlags::new());
    let stream_status_clone = stream_status.clone();

    spsc::SHUTDOWN.store(false, Ordering::Relaxed);

    let pw_thread = thread::spawn(move || {
        pw_host::run_pipewire_host(
            param_cons,
            gc_prod,
            gc_overflow_clone,
            res_cons,
            res_prod,
            cs_cons,
            cs_prod,
            rt_clone,
            PipewireHostConfig {
                buffer_size,
                cabsim_partition: cli::CABSIM_PARTITION_DEFAULT,
                sys,
                ir_raw_samples: None,
                ir_raw_samples_r: None,
                ir_source_rate: 0,
                full_wavenet_model_l: None,
                full_wavenet_model_r: None,
                has_model_r: false,
                model_data: None,
                slimmable_producer: sl_prod,
                os_producer: os_prod,
                oversample: OversampleFactor::Off,
                cpu_receipt: common::deterministic_cpu_receipt(),
                fail_fast: true,
                reconnect_timeout: None,
                gate_config: cli::GateConfig::Off,
                gate_mode: Default::default(),
                stream_status: Some(stream_status_clone),
                recording_status: None,
                banner: Default::default(),
                activation: neural_amp_modeler_rs::math::activations::ActivationPrecision::Standard,
                ir_level_policy: nam_audio_pipe::standalone::cli::IrLevelPolicy::PeakNormalized,
                output_limit: Default::default(),
                dc_blocker: false,
            },
            gc_cons,
            sl_cons,
            os_cons,
            None,
        )
    });

    thread::sleep(Duration::from_millis(50));
    let _ = param_prod.push(neural_amp_modeler_rs::common::spsc::ParamPayload::InputGain(2.5));
    let _ = param_prod.push(neural_amp_modeler_rs::common::spsc::ParamPayload::OutputGain(-1.0));

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let mut tone = ToneDriver::new(&dir);
    let attached = tone.wait_for_sink_and_attach(Duration::from_secs(5));
    assert!(
        attached,
        "ToneDriver could not attach to NAM capture sink for buffer_size={}",
        buffer_size
    );

    // Wait for the pipeline to reach steady streaming state (at least 2 E2E cycles recorded)
    let warmup_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < warmup_deadline {
        if stream_status.e2e_hist.total_count() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        stream_status.e2e_hist.total_count() >= 2,
        "pipeline did not reach steady streaming state for buffer_size={buffer_size}"
    );

    // Bring-up transient snapshot: the single expected discard/starvation at the
    // first quantum is counted separately (`bringup_discard`) from the
    // steady-state drops, which must be exactly zero.
    let bringup_starvation = stream_status
        .playback_bridge_starvation
        .load(Ordering::Relaxed);
    let bringup_discard = stream_status.bridge_dropped_frames.load(Ordering::Relaxed);
    stream_status.e2e_hist.reset();
    #[cfg(any(feature = "testing", feature = "heap-audit"))]
    stream_status.e2e_exact.reset();

    // Measurement window: at least E2E_MEASURE_SAMPLES samples AND at least
    // E2E_MIN_WINDOW of wall clock (bounded by E2E_MAX_WINDOW).
    let measure_start = Instant::now();
    loop {
        let samples = stream_status.e2e_hist.total_count();
        if samples >= E2E_MEASURE_SAMPLES && measure_start.elapsed() >= E2E_MIN_WINDOW {
            break;
        }
        if measure_start.elapsed() >= E2E_MAX_WINDOW {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    // Sample steady-state metrics while audio is actively streaming
    let last_n_samples = rt_status.last_n_samples.load(Ordering::Relaxed);
    let current_starvation = stream_status
        .playback_bridge_starvation
        .load(Ordering::Relaxed);
    let current_drops = stream_status.bridge_dropped_frames.load(Ordering::Relaxed);
    let starvation = current_starvation.saturating_sub(bringup_starvation);
    let dropped_frames = current_drops.saturating_sub(bringup_discard);

    let samples = stream_status.e2e_hist.total_count();
    // Statistical minimums for tail percentiles: p99 needs at least 500 E2E
    // samples, p999 at least 1000. Below the p999 minimum the field is reported
    // as `insufficient_samples` instead of a number that looks authoritative.
    const P99_MIN_SAMPLES: u64 = 500;
    const P999_MIN_SAMPLES: u64 = 1000;
    let latency =
        nam_audio_pipe::standalone::rt_setup::telemetry::latency_summary(&stream_status.e2e_hist);
    let p50_ns = latency.p50_ns;
    let p99_ns = latency.p99_ns;
    let p999_ns = latency.p999_ns;
    let max_ns = latency.max_ns;
    assert!(
        p50_ns <= p99_ns && p99_ns <= p999_ns && p999_ns <= max_ns,
        "E2E percentiles must be monotonic and clamped to max: \
         p50={p50_ns} p99={p99_ns} p999={p999_ns} max={max_ns}"
    );

    // Exact-sample percentiles from the testing-only reservoir. The log-linear
    // histogram quantises the tail, so on a bucket boundary `p50 == p99 == p999`;
    // these complement the bucketed fields (parsers keep working) and must stay
    // distinct when the samples differ. They never feed the gate above. Reporting
    // `0` without the `testing`/`heap-audit` reservoir keeps the receipt shape
    // (and the `--no-default-features` compile) intact; this daemon test is
    // `#[ignore]`d, so that build never reaches here in practice.
    #[cfg(any(feature = "testing", feature = "heap-audit"))]
    let (p50_exact_ns, p99_exact_ns, p999_exact_ns) = (
        stream_status.e2e_exact.percentile_exact(0.50),
        stream_status.e2e_exact.percentile_exact(0.99),
        stream_status.e2e_exact.percentile_exact(0.999),
    );
    #[cfg(not(any(feature = "testing", feature = "heap-audit")))]
    let (p50_exact_ns, p99_exact_ns, p999_exact_ns) = (0u64, 0u64, 0u64);

    let p99_exact_coverage = if samples <= 2048 { "full" } else { "partial" };

    spsc::SHUTDOWN.store(true, Ordering::Relaxed);

    let host_result = match pw_thread.join() {
        Ok(result) => result,
        Err(_) => {
            panic!("The PipeWire thread suffered a fatal panic for buffer_size={buffer_size}!")
        }
    };

    if let Err(e) = host_result {
        panic!(
            "run_pipewire_host failed while the PipeWire daemon is up for buffer_size={buffer_size}: {e:#}"
        );
    }

    assert!(
        last_n_samples > 0,
        "no audio quantum was processed (last_n_samples == 0) for buffer_size={buffer_size}; \
         LIVE_PW must reflect real DSP execution, not merely daemon presence"
    );

    let mut rate = stream_status
        .playback_negotiated_rate
        .load(Ordering::Relaxed);
    if rate == 0 {
        rate = stream_status
            .capture_negotiated_rate
            .load(Ordering::Relaxed);
    }
    if rate == 0 {
        rate = 48000;
    }

    let quantum = last_n_samples;
    let quantum_ns = (quantum as u64) * 1_000_000_000 / (rate as u64);

    let p999_field = if samples >= P999_MIN_SAMPLES {
        p999_ns.to_string()
    } else {
        "insufficient_samples".to_owned()
    };
    let p999_exact_field = if samples >= P999_MIN_SAMPLES {
        p999_exact_ns.to_string()
    } else {
        "insufficient_samples".to_owned()
    };

    println!(
        "E2E_METRICS buffer_size={buffer_size} samples={samples} p50_ns={p50_ns} p99_ns={p99_ns} \
         p999_ns={p999_field} max_ns={max_ns} p50_exact_ns={p50_exact_ns} p99_exact_ns={p99_exact_ns} \
         p999_exact_ns={p999_exact_field} starvation={starvation} \
         bringup_discard={bringup_discard} steady_dropped={dropped_frames} quantum={quantum} rate={rate} \
         p99_source=histogram p99_exact_coverage={p99_exact_coverage}"
    );

    assert!(
        samples >= P99_MIN_SAMPLES,
        "p99 E2E is statistically invalid: {samples} sample(s) < {P99_MIN_SAMPLES} for buffer_size={buffer_size}"
    );

    // Steady-state contract: after warm-up the bridge must not starve nor
    // discard. Bring-up transients are reported separately, never hidden.
    assert_eq!(
        starvation, 0,
        "zero steady-state starvation expected for buffer_size={buffer_size}"
    );
    assert_eq!(
        dropped_frames, 0,
        "steady-state dropped frames must be zero for buffer_size={buffer_size} \
         (bring-up was {bringup_discard})"
    );

    let effective_p99_ns = if p99_exact_ns > 0 {
        p99_exact_ns
    } else {
        p99_ns
    };
    let env = common::rt_env::RtCalibration::probe();
    if env.calibrated() {
        // Tight gate relative to the host quantum: the bridge is one quantum
        // deep, so p99 must stay under 1.25·q + 100 µs and the maximum under
        // 1.5·q. Prefer the exact reservoir p99 when available so log-linear
        // histogram bucket clamping (`p99_ns == max_ns`) does not skew the p99 check.
        let p99_limit = quantum_ns + quantum_ns / 4 + 100_000;
        let max_limit = quantum_ns + quantum_ns / 2;
        assert!(
            effective_p99_ns <= p99_limit,
            "p99 E2E ({effective_p99_ns} ns) exceeded 1.25·q + 100 µs ({p99_limit} ns) for buffer_size={buffer_size}"
        );
        assert!(
            max_ns <= max_limit,
            "max E2E ({max_ns} ns) exceeded 1.5·q ({max_limit} ns) for buffer_size={buffer_size}"
        );
        println!(
            "TEST_RESULT[e2e_tight_gate]=PASS buffer_size={buffer_size} p99_ns={effective_p99_ns} \
             max_ns={max_ns} quantum_ns={quantum_ns} {}",
            env.format_env()
        );
    } else {
        // Legacy permissive threshold as an explicit fallback on uncertified hosts.
        let max_allowed_p99 = 2 * quantum_ns + 15_000_000;
        assert!(
            effective_p99_ns <= max_allowed_p99,
            "p99 e2e ({effective_p99_ns} ns) exceeded 2 quantums + hw overhead ({max_allowed_p99} ns) for buffer_size={buffer_size}"
        );
        println!(
            "TEST_RESULT[e2e_tight_gate]=GAP:non_isolated_env buffer_size={buffer_size} p99_ns={effective_p99_ns} \
             max_ns={max_ns} quantum_ns={quantum_ns}"
        );
    }

    (
        p50_ns,
        effective_p99_ns,
        max_ns,
        starvation,
        dropped_frames,
        quantum,
        rate,
    )
}

/// Restores the calling thread's CPU affinity and scheduler policy after
/// opportunistic isolated-CPU calibration in [`test_pipewire_integration`].
struct RtThreadCalibrateGuard {
    orig_cpuset: Option<libc::cpu_set_t>,
    orig_sched: Option<(i32, libc::sched_param)>,
}

impl RtThreadCalibrateGuard {
    fn arm_if_isolated_available() -> Self {
        let isolated = common::rt_env::isolated_cpus();
        let target_cpu = isolated.into_iter().find(|&cpu| {
            let online_path = format!("/sys/devices/system/cpu/cpu{cpu}/online");
            match std::fs::read_to_string(&online_path) {
                Ok(v) => v.trim() == "1",
                Err(_) => {
                    std::path::Path::new(&format!("/sys/devices/system/cpu/cpu{cpu}")).is_dir()
                }
            }
        });
        let Some(cpu) = target_cpu else {
            return Self {
                orig_cpuset: None,
                orig_sched: None,
            };
        };

        let env = common::rt_env::RtCalibration::probe();
        if env.calibrated() {
            return Self {
                orig_cpuset: None,
                orig_sched: None,
            };
        }

        let orig_cpuset = if !env.pinned_single_cpu || !env.cpu_isolated {
            // SAFETY: `cpu_set_t` is a C bitmask initialized immediately by `sched_getaffinity`.
            let mut prev: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            // SAFETY: `pid = 0` queries the calling thread into the valid `cpu_set_t` buffer.
            let rc = unsafe {
                libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut prev)
            };
            let _ = neural_amp_modeler_rs::rt_hardening::pin_current_thread(Some(cpu as usize));
            (rc == 0).then_some(prev)
        } else {
            None
        };

        let orig_sched = if !env.sched_fifo {
            // SAFETY: `sched_getscheduler(0)` queries the calling thread without pointers.
            let prev_policy = unsafe { libc::sched_getscheduler(0) };
            let mut prev_param = libc::sched_param { sched_priority: 0 };
            // SAFETY: `sched_getparam(0, &mut prev_param)` writes into the stack `sched_param`.
            let rc = unsafe { libc::sched_getparam(0, &mut prev_param) };
            let _ = common::rt_env::try_promote_sched_fifo(80);
            (prev_policy >= 0 && rc == 0).then_some((prev_policy, prev_param))
        } else {
            None
        };

        Self {
            orig_cpuset,
            orig_sched,
        }
    }
}

impl Drop for RtThreadCalibrateGuard {
    fn drop(&mut self) {
        if let Some((policy, ref param)) = self.orig_sched {
            // SAFETY: restoring the caller's original scheduler policy and priority (`pid = 0`).
            unsafe {
                libc::sched_setscheduler(0, policy, param);
            }
        }
        if let Some(ref cpuset) = self.orig_cpuset {
            // SAFETY: restoring the caller's original CPU affinity mask (`pid = 0`).
            unsafe {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), cpuset);
            }
        }
    }
}

/// Tests the basic initialization and communication of the PipeWire pipeline across
/// multiple buffer sizes (64, 128, 256), asserting zero starvation and emitting E2E_METRICS.
#[test]
#[ignore = "requires pipewire + pw-play + pw-link; run by utils/tests-long.sh PHASE8 via PrivatePipewire"]
fn test_pipewire_integration() {
    common::private_pw::run_in_private_pw("test_pipewire_integration", "e2e_tight_gate", || {
        assert_daemon_probe_consistent();

        let _daemon_lock = common::TEST_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _shutdown = common::ShutdownGuard::new();
        let _rt_calibrate = RtThreadCalibrateGuard::arm_if_isolated_available();

        pipewire::init();
        println!("PipeWire initialized successfully.");

        for &buf_size in &[64, 128, 256] {
            run_smoke_session(buf_size);
            // Bounded graph settling delay between consecutive sessions
            thread::sleep(Duration::from_millis(100));
        }
    });
}

/// Builds a `cpu_set_t` covering online non-isolated (housekeeping) CPUs so
/// auxiliary test drivers (`pw-play`) never contend with the RT thread on an
/// isolated core under `SCHED_FIFO`.
#[cfg(target_os = "linux")]
fn housekeeping_cpuset() -> Option<libc::cpu_set_t> {
    let online_raw = std::fs::read_to_string("/sys/devices/system/cpu/online").ok()?;
    let online = common::rt_env::parse_cpu_ranges(online_raw.trim());
    let isolated = common::rt_env::isolated_cpus();
    let housekeeping: Vec<u32> = online
        .iter()
        .copied()
        .filter(|cpu| !isolated.contains(cpu))
        .collect();
    let target = if housekeeping.is_empty() {
        online
    } else {
        housekeeping
    };
    if target.is_empty() {
        return None;
    }
    // SAFETY: `cpu_set_t` is an opaque C bitmask initialized via `CPU_ZERO` / `CPU_SET`.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is stack-allocated and each `cpu` comes from `/sys/devices/system/cpu/online`.
    unsafe {
        libc::CPU_ZERO(&mut set);
        for cpu in target {
            libc::CPU_SET(cpu as usize, &mut set);
        }
    }
    Some(set)
}

/// Configures a `pw-play` child process to run on housekeeping CPUs with
/// `SCHED_OTHER`, preventing it from inheriting `SCHED_FIFO` and single-core
/// isolated affinity from `pipe_perf_gate pin -- chrt -f 80`.
fn demote_child_to_housekeeping(cmd: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let cpuset = housekeeping_cpuset();
        // SAFETY: `pre_exec` runs between `fork` and `exec` and only invokes
        // async-signal-safe `sched_setscheduler` and `sched_setaffinity` syscalls
        // on `pid = 0` using pre-computed stack values.
        unsafe {
            cmd.pre_exec(move || {
                let param = libc::sched_param { sched_priority: 0 };
                let _ = libc::sched_setscheduler(0, libc::SCHED_OTHER, &param);
                if let Some(ref set) = cpuset {
                    let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), set);
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

/// Helper to spawn a silent tone against the active PipeWire daemon (explicitly linked for PrivatePipewire).
fn spawn_silent_tone(node_name: &str, wav: &std::path::Path) -> Option<std::process::Child> {
    let mut cmd = std::process::Command::new("pw-play");
    cmd.args([
        "-P",
        &format!("node.name={node_name} node.autoconnect=false"),
        "--volume",
        "0",
    ])
    .arg(wav)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    demote_child_to_housekeeping(&mut cmd);
    cmd.spawn().ok()
}

/// Best-effort termination of the tone process.
fn kill_tone(mut tone: Option<std::process::Child>) {
    if let Some(child) = tone.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// RAII silent-tone driver for the PipeWire smoke acceptances.
struct ToneDriver {
    node_name: String,
    wav_path: std::path::PathBuf,
    child: Option<std::process::Child>,
}

impl ToneDriver {
    /// Generates the silent WAV inside `dir`.
    fn new(dir: &std::path::Path) -> Self {
        let wav_path = dir.join("silence.wav");
        common::generate_silent_wav(&wav_path, 30);
        let node_name = format!("nam_smoke_tone_{}", std::process::id());
        Self {
            node_name,
            wav_path,
            child: None,
        }
    }

    /// Waits for the NAM capture sink to register in the graph, spawns `pw-play`, and
    /// links both input and playback ports against the private graph.
    fn wait_for_sink_and_attach(&mut self, timeout: Duration) -> bool {
        if !common::wait_for_nam_sink(timeout) {
            return false;
        }
        self.attach();
        common::link_tone_and_playback_in_current_env(&self.node_name, timeout)
    }

    /// (Re)attaches the tone if not currently running.
    fn attach(&mut self) {
        if self.child.is_none() {
            self.child = spawn_silent_tone(&self.node_name, &self.wav_path);
        }
    }

    /// Stops the tone (best-effort).
    fn detach(&mut self) {
        kill_tone(self.child.take());
    }
}

impl Drop for ToneDriver {
    fn drop(&mut self) {
        self.detach();
    }
}

/// RAII guard that kills and reaps a child process on drop (even on panic).
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// RAII silent-tone driver connected to the private PipeWire daemon.
struct PrivateToneDriver {
    runtime_dir: std::path::PathBuf,
    wav_path: std::path::PathBuf,
    child: Option<std::process::Child>,
}

impl PrivateToneDriver {
    fn new(runtime_dir: &std::path::Path, dir: &std::path::Path) -> Self {
        let wav_path = dir.join("silence.wav");
        common::generate_silent_wav(&wav_path, 30);
        Self {
            runtime_dir: runtime_dir.to_path_buf(),
            wav_path,
            child: None,
        }
    }

    fn apply_envs(&self, cmd: &mut std::process::Command) {
        cmd.env("PIPEWIRE_RUNTIME_DIR", &self.runtime_dir);
        cmd.env("XDG_RUNTIME_DIR", &self.runtime_dir);
        cmd.env("PIPEWIRE_REMOTE", "pipewire-0");
    }

    fn wait_for_sink_and_attach(&mut self, target_pid: Option<u32>, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let mut cmd = std::process::Command::new("pw-dump");
            self.apply_envs(&mut cmd);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            if cmd
                .output()
                .ok()
                .is_some_and(|out| common::parse_nam_sink_in_dump(&out.stdout, target_pid))
            {
                self.attach();
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn attach(&mut self) {
        if self.child.is_none() {
            let mut cmd = std::process::Command::new("pw-play");
            self.apply_envs(&mut cmd);
            cmd.args(["--target", "NAM-Audio-Pipe-input", "--volume", "0"])
                .arg(&self.wav_path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            demote_child_to_housekeeping(&mut cmd);
            self.child = cmd.spawn().ok();
        }
    }

    fn detach(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for PrivateToneDriver {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Smoke test: verifies that the private, isolated PipeWire daemon starts up,
/// provides a working UNIX socket, and shuts down cleanly upon Drop without
/// leaving temporary files or orphan processes.
#[test]
fn private_pw_starts_and_dies_cleanly() {
    let pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            println!("TEST_RESULT[pw_private_daemon]=GAP:pipewire_binary_missing");
            println!("TEST_RESULT[private_pw_smoke]=GAP:pipewire_binary_missing");
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            println!("TEST_RESULT[pw_private_daemon]=GAP:wireplumber_missing");
            println!("TEST_RESULT[private_pw_smoke]=GAP:wireplumber_missing");
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire: {e:?}"),
    };

    let dir = pw.dir().to_path_buf();
    let socket = pw.socket_path();
    assert!(
        dir.is_dir(),
        "tempdir must exist while private pipewire is active"
    );
    assert!(
        socket.exists(),
        "socket must exist while private pipewire is active"
    );

    drop(pw);

    assert!(!socket.exists(), "socket must be cleaned up on drop");
    assert!(!dir.exists(), "tempdir must be removed on drop");

    println!("TEST_RESULT[pw_private_daemon]=PASS");
    println!("TEST_RESULT[private_pw_smoke]=PASS");
}

fn pw_tool_version(tool: &str) -> String {
    std::process::Command::new(tool)
        .arg("--version")
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn pw_tool_summary() -> String {
    format!(
        "pipewire=[{}] wireplumber=[{}] pw-dump=[{}] pw-cli=[{}]",
        pw_tool_version("pipewire"),
        pw_tool_version("wireplumber"),
        pw_tool_version("pw-dump"),
        pw_tool_version("pw-cli"),
    )
}

fn generate_stereo_ref_wav(
    path: &std::path::Path,
    seconds: u32,
    freq_l: f32,
    freq_r: f32,
    amp: f32,
) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create stereo reference wav");
    let total_frames = (seconds as usize) * (spec.sample_rate as usize);
    let scale = amp * f32::from(i16::MAX);
    let sr = spec.sample_rate as f32;
    for i in 0..total_frames {
        let t = (i as f32) / sr;
        let l = (scale * (2.0 * std::f32::consts::PI * freq_l * t).sin()) as i16;
        let r = (scale * (2.0 * std::f32::consts::PI * freq_r * t).sin()) as i16;
        writer.write_sample(l).expect("write ref L");
        writer.write_sample(r).expect("write ref R");
    }
    writer.finalize().expect("finalize stereo reference wav");
}

fn goertzel_magnitude(samples: &[f32], sample_rate: f32, target_hz: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let omega = 2.0 * std::f32::consts::PI * target_hz / sample_rate;
    let coeff = 2.0 * omega.cos();
    let mut s_prev = 0.0f64;
    let mut s_prev2 = 0.0f64;
    let coeff = f64::from(coeff);
    for &sample in samples {
        let s = f64::from(sample) + coeff * s_prev - s_prev2;
        s_prev2 = s_prev;
        s_prev = s;
    }
    let power = (s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2).max(0.0);
    (2.0 * power.sqrt() / (samples.len() as f64)) as f32
}

fn read_f32_stereo_wav(path: &std::path::Path) -> (Vec<f32>, Vec<f32>, u32) {
    let mut reader = hound::WavReader::open(path)
        .unwrap_or_else(|e| panic!("open captured wav {}: {e}", path.display()));
    let spec = reader.spec();
    assert_eq!(
        spec.channels,
        2,
        "captured wav {} must be stereo, got {} channels",
        path.display(),
        spec.channels
    );
    let mut left = Vec::new();
    let mut right = Vec::new();
    match spec.sample_format {
        hound::SampleFormat::Float => {
            let samples: Vec<f32> = reader
                .samples::<f32>()
                .map(|s| s.expect("read f32 wav sample"))
                .collect();
            for frame in samples.as_chunks::<2>().0 {
                left.push(frame[0]);
                right.push(frame[1]);
            }
        }
        hound::SampleFormat::Int => {
            let scale = 1.0f32 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            let samples: Vec<i32> = reader
                .samples::<i32>()
                .map(|s| s.expect("read int wav sample"))
                .collect();
            for frame in samples.as_chunks::<2>().0 {
                left.push(frame[0] as f32 * scale);
                right.push(frame[1] as f32 * scale);
            }
        }
    }
    (left, right, spec.sample_rate)
}

fn assert_stereo_reference_window(
    left: &[f32],
    right: &[f32],
    sample_rate: f32,
    freq_l: f32,
    freq_r: f32,
    label: &str,
) -> (f32, f32) {
    assert!(
        left.len() >= 24_000 && right.len() >= 24_000,
        "{label}: expected >= 24000 captured frames per channel, got L={} R={}",
        left.len(),
        right.len()
    );
    assert!(
        left.iter().all(|s| s.is_finite()) && right.iter().all(|s| s.is_finite()),
        "{label}: captured audio contains non-finite samples"
    );
    let active_l = left
        .iter()
        .position(|s| s.abs() > 0.05)
        .unwrap_or_else(|| panic!("{label}: channel L is silent (no sample > 0.05)"));
    let active_r = right
        .iter()
        .position(|s| s.abs() > 0.05)
        .unwrap_or_else(|| panic!("{label}: channel R is silent (no sample > 0.05)"));
    // Skip a short onset ramp (2048 frames ~ 42 ms) after first active sample.
    let win_len = 12_000usize;
    let start_l = (active_l + 2048).min(left.len().saturating_sub(win_len));
    let start_r = (active_r + 2048).min(right.len().saturating_sub(win_len));
    let slice_l = &left[start_l..start_l + win_len];
    let slice_r = &right[start_r..start_r + win_len];

    let rms = |s: &[f32]| -> f32 { (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt() };
    let peak = |s: &[f32]| -> f32 { s.iter().fold(0.0f32, |a, &b| a.max(b.abs())) };
    let (rms_l, rms_r) = (rms(slice_l), rms(slice_r));
    let (peak_l, peak_r) = (peak(slice_l), peak(slice_r));
    assert!(
        rms_l > 0.05 && peak_l > 0.10,
        "{label}: channel L too quiet (rms={rms_l:.4}, peak={peak_l:.4})"
    );
    assert!(
        rms_r > 0.05 && peak_r > 0.10,
        "{label}: channel R too quiet (rms={rms_r:.4}, peak={peak_r:.4})"
    );

    let l_at_l = goertzel_magnitude(slice_l, sample_rate, freq_l);
    let l_at_r = goertzel_magnitude(slice_l, sample_rate, freq_r);
    let r_at_l = goertzel_magnitude(slice_r, sample_rate, freq_l);
    let r_at_r = goertzel_magnitude(slice_r, sample_rate, freq_r);
    assert!(
        l_at_l > 0.05 && l_at_l > 4.0 * l_at_r,
        "{label}: channel L must match {freq_l}Hz reference (mag_{freq_l}={l_at_l:.4}, mag_{freq_r}={l_at_r:.4})"
    );
    assert!(
        r_at_r > 0.05 && r_at_r > 4.0 * r_at_l,
        "{label}: channel R must match {freq_r}Hz reference (mag_{freq_r}={r_at_r:.4}, mag_{freq_l}={r_at_l:.4})"
    );
    println!(
        "{label}: stereo audio OK rms_l={rms_l:.4} rms_r={rms_r:.4} peak_l={peak_l:.4} peak_r={peak_r:.4} \
         L@{freq_l}Hz={l_at_l:.4} L@{freq_r}Hz={l_at_r:.4} R@{freq_l}Hz={r_at_l:.4} R@{freq_r}Hz={r_at_r:.4}"
    );
    (rms_l, rms_r)
}

fn assert_links_present(
    pw: &common::private_pw::PrivatePipewire,
    expected_links: &[(&str, &str)],
    label: &str,
) {
    let mut cmd = std::process::Command::new("pw-link");
    pw.apply_envs(&mut cmd);
    let out = cmd
        .env("LC_ALL", "C")
        .arg("-l")
        .output()
        .expect("spawn pw-link -l");
    assert!(
        out.status.success(),
        "{label}: pw-link -l failed ({:?})",
        out.status
    );
    let listing = String::from_utf8_lossy(&out.stdout);
    let mut current_src: Option<&str> = None;
    let mut observed = std::collections::HashSet::new();
    for line in listing.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("|->") {
            if let Some(src) = current_src {
                observed.insert((src.trim(), rest.trim()));
            }
        } else if !line.starts_with(' ') && !line.trim().is_empty() {
            current_src = Some(line.trim());
        }
    }
    for &(src, dst) in expected_links {
        assert!(
            observed.contains(&(src, dst)),
            "{label}: missing expected PipeWire link {src} -> {dst}\npw-link -l:\n{listing}"
        );
    }
}

fn observe_node_spa_rate(
    pw: &common::private_pw::PrivatePipewire,
    node_name: &str,
    owner_pid: u32,
) -> Option<u32> {
    let dump = pw_dump_json(pw)?;
    let node = pw_owned_node(&dump, node_name, owner_pid).ok()?;
    let rate = node
        .pointer("/info/params/Format/0/rate")
        .and_then(serde_json::Value::as_u64)?;
    u32::try_from(rate).ok()
}

fn capture_and_verify_reconnect_phase(
    pw: &common::private_pw::PrivatePipewire,
    child: &mut ChildGuard,
    child_pid: u32,
    ref_wav: &std::path::Path,
    out_wav: &std::path::Path,
    phase_label: &str,
) -> ((f32, f32), (Option<u32>, Option<u32>)) {
    let _ = std::fs::remove_file(out_wav);
    let play_node = format!("nam_reconnect_play_{phase_label}_{child_pid}");
    let rec_node = format!("nam_reconnect_rec_{phase_label}_{child_pid}");

    let mut play_cmd = std::process::Command::new("pw-play");
    pw.apply_envs(&mut play_cmd);
    play_cmd
        .args([
            "-P",
            &format!("node.name={play_node} node.autoconnect=false"),
            "--volume",
            "1.0",
        ])
        .arg(ref_wav)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    demote_child_to_housekeeping(&mut play_cmd);
    let _play_guard = ChildGuard(play_cmd.spawn().expect("spawn pw-play reference driver"));

    let mut rec_cmd = std::process::Command::new("pw-record");
    pw.apply_envs(&mut rec_cmd);
    rec_cmd
        .args([
            "-P",
            &format!("node.name={rec_node} node.autoconnect=false"),
            "--target",
            "0",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--channel-map",
            "FL,FR",
            "--format",
            "f32",
            "--volume",
            "1.0",
        ])
        .arg(out_wav)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    demote_child_to_housekeeping(&mut rec_cmd);
    let mut rec_guard = ChildGuard(rec_cmd.spawn().expect("spawn pw-record tap"));

    let play_fl = format!("{play_node}:output_FL");
    let play_fr = format!("{play_node}:output_FR");
    let rec_fl = format!("{rec_node}:input_FL");
    let rec_fr = format!("{rec_node}:input_FR");

    let link_timeout = Duration::from_secs(5);
    assert!(
        pw.wait_for_port("-o", &play_fl, link_timeout)
            && pw.wait_for_port("-o", &play_fr, link_timeout)
            && pw.wait_for_port("-i", "NAM-Audio-Pipe-input:playback_FL", link_timeout)
            && pw.wait_for_port("-i", "NAM-Audio-Pipe-input:playback_FR", link_timeout)
            && pw.wait_for_port("-o", "NAM-Audio-Pipe-playback:output_FL", link_timeout)
            && pw.wait_for_port("-o", "NAM-Audio-Pipe-playback:output_FR", link_timeout)
            && pw.wait_for_port("-i", "Private-Null-Sink:playback_FL", link_timeout)
            && pw.wait_for_port("-i", "Private-Null-Sink:playback_FR", link_timeout)
            && pw.wait_for_port("-o", "Private-Null-Sink:monitor_FL", link_timeout)
            && pw.wait_for_port("-o", "Private-Null-Sink:monitor_FR", link_timeout)
            && pw.wait_for_port("-i", &rec_fl, link_timeout)
            && pw.wait_for_port("-i", &rec_fr, link_timeout),
        "{phase_label}: required stereo PipeWire ports did not appear within 5s"
    );

    let links: [(&str, &str); 6] = [
        (&play_fl, "NAM-Audio-Pipe-input:playback_FL"),
        (&play_fr, "NAM-Audio-Pipe-input:playback_FR"),
        (
            "NAM-Audio-Pipe-playback:output_FL",
            "Private-Null-Sink:playback_FL",
        ),
        (
            "NAM-Audio-Pipe-playback:output_FR",
            "Private-Null-Sink:playback_FR",
        ),
        ("Private-Null-Sink:monitor_FL", &rec_fl),
        ("Private-Null-Sink:monitor_FR", &rec_fr),
    ];
    for &(src, dst) in &links {
        pw.link_ports(src, dst)
            .unwrap_or_else(|e| panic!("{phase_label}: failed to link {src} -> {dst}: {e}"));
    }
    assert_links_present(pw, &links, phase_label);

    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "{phase_label}: nam-audio-pipe exited prematurely during audio capture"
    );
    assert_links_present(pw, &links, &format!("{phase_label}-steady"));
    let rate_in = observe_node_spa_rate(pw, "NAM-Audio-Pipe-input", child_pid);
    let rate_pb = observe_node_spa_rate(pw, "NAM-Audio-Pipe-playback", child_pid);

    terminate_child_gracefully(&mut rec_guard.0);
    drop(_play_guard);

    let (left, right, sr) = read_f32_stereo_wav(out_wav);
    let rms = assert_stereo_reference_window(&left, &right, sr as f32, 440.0, 660.0, phase_label);
    (rms, (rate_in, rate_pb))
}

/// Acceptance test: a momentary PipeWire daemon restart must be recovered by
/// the bounded reconnect cycle with live stereo L/R audio continuity, intact
/// links, and clean capture->playback ordering.
///
/// Runs entirely against a private, isolated PipeWire daemon without touching
/// the host user's PipeWire session.
#[test]
fn test_pipewire_bounded_reconnect_recovers_audio_after_daemon_restart() {
    let tools_available = ["pw-dump", "pw-cli", "pw-link"].iter().all(|tool| {
        std::process::Command::new(tool)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    });
    if !tools_available {
        println!("TEST_RESULT[daemon_bounce_reconnect]=GAP:pw_tools_unavailable");
        eprintln!("SKIP: pw-dump/pw-cli/pw-link unavailable");
        return;
    }

    let mut pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            println!("TEST_RESULT[daemon_bounce_reconnect]=GAP:pipewire_binary_missing");
            println!("TEST_RESULT[pw_private_daemon]=GAP:pipewire_binary_missing");
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            println!("TEST_RESULT[daemon_bounce_reconnect]=GAP:wireplumber_missing");
            println!("TEST_RESULT[pw_private_daemon]=GAP:wireplumber_missing");
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire: {e:?}"),
    };

    if !common::pw_play_available() {
        println!("TEST_RESULT[daemon_bounce_reconnect]=GAP:pw_play_unavailable");
        eprintln!("SKIP: pw-play unavailable; cannot drive the graph deterministically.");
        return;
    }
    if !common::pw_record_available() {
        println!("TEST_RESULT[daemon_bounce_reconnect]=GAP:pw_record_unavailable");
        eprintln!("SKIP: pw-record unavailable; cannot verify audio recovery.");
        return;
    }

    let _daemon_lock = common::TEST_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let ref_wav = dir.join("stereo_ref_440_660.wav");
    let pre_wav = dir.join("capture_pre.wav");
    let post_wav = dir.join("capture_post.wav");
    generate_stereo_ref_wav(&ref_wav, 20, 440.0, 660.0, 0.25);

    println!(
        "pw_reconnect env runtime={} {}",
        pw.dir().display(),
        pw_tool_summary()
    );

    let stderr_path = dir.join("reconnect-stderr.log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr log");

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nam-audio-pipe"));
    pw.apply_envs(&mut cmd);
    cmd.arg("--buffer-size")
        .arg("128")
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    let child = cmd.spawn().expect("failed to spawn nam-audio-pipe");
    let mut child = ChildGuard(child);
    let child_pid = child.0.id();

    let wait_both_nodes = |pw_ref: &common::private_pw::PrivatePipewire, timeout: Duration| {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(d) = pw_dump_json(pw_ref)
                && pw_owned_node(&d, "NAM-Audio-Pipe-input", child_pid).is_ok()
                && pw_owned_node(&d, "NAM-Audio-Pipe-playback", child_pid).is_ok()
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };

    // Phase 1: pre-restart non-silent stereo reference capture and link verification.
    assert!(
        wait_both_nodes(&pw, Duration::from_secs(5)),
        "host capture/playback nodes never registered before daemon bounce"
    );
    let ((pre_rms_l, pre_rms_r), (pre_rate_in, pre_rate_pb)) =
        capture_and_verify_reconnect_phase(&pw, &mut child, child_pid, &ref_wav, &pre_wav, "pre");

    // Phase 2: bounce the private daemon while the session is live.
    pw.kill_hard();
    std::thread::sleep(Duration::from_millis(200));
    pw.restart()
        .expect("failed to restart private pipewire daemon");

    // Phase 3: wait for bounded reconnect to re-register both nodes owned by `child_pid`.
    let reconnect_start = Instant::now();
    assert!(
        wait_both_nodes(&pw, Duration::from_secs(10)),
        "host never re-registered both capture/playback nodes after daemon bounce"
    );
    let reconnect_elapsed = reconnect_start.elapsed();

    let ((post_rms_l, post_rms_r), (post_rate_in, post_rate_pb)) =
        capture_and_verify_reconnect_phase(&pw, &mut child, child_pid, &ref_wav, &post_wav, "post");

    let ratio_l = post_rms_l / pre_rms_l;
    let ratio_r = post_rms_r / pre_rms_r;
    assert!(
        (0.5..=2.0).contains(&ratio_l) && (0.5..=2.0).contains(&ratio_r),
        "post-restart RMS diverged from pre-restart reference: pre=({pre_rms_l:.4},{pre_rms_r:.4}) post=({post_rms_l:.4},{post_rms_r:.4})"
    );

    let observed_zero_rate = [pre_rate_in, pre_rate_pb, post_rate_in, post_rate_pb]
        .iter()
        .any(|r| matches!(r, None | Some(0)));
    if observed_zero_rate {
        let post_recovered =
            matches!((post_rate_in, post_rate_pb), (Some(a), Some(b)) if a > 0 && b > 0);
        if post_recovered {
            println!(
                "TEST_RESULT[spa_zero_rate_transition]=PASS \
                 pre=({pre_rate_in:?},{pre_rate_pb:?}) post=({post_rate_in:?},{post_rate_pb:?})"
            );
        } else {
            println!(
                "TEST_RESULT[spa_zero_rate_transition]=FAIL \
                 pre=({pre_rate_in:?},{pre_rate_pb:?}) post=({post_rate_in:?},{post_rate_pb:?})"
            );
            panic!(
                "SPA zero-rate transition did not recover positive rates post-bounce: \
                 pre=({pre_rate_in:?},{pre_rate_pb:?}) post=({post_rate_in:?},{post_rate_pb:?})"
            );
        }
    } else {
        // PrivatePipewire may negotiate the nominal positive rate directly without emitting an
        // intermediate rate=0/missing pod across a daemon bounce. Log the observed rates as
        // informative telemetry instead of a blocking GAP; the zero-rate fail-closed contract
        // itself is verified deterministically by unit tests (spa_format / output_pw).
        println!(
            "SPA_ZERO_RATE_TRANSITION: not_emitted_by_private_pw (informative) \
             pre=({pre_rate_in:?},{pre_rate_pb:?}) post=({post_rate_in:?},{post_rate_pb:?})"
        );
    }

    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        !stderr.contains("Playback callback fired ahead of the capture quantum"),
        "capture->playback ordering regressed across daemon bounce:\n{stderr}"
    );
    assert!(
        !stderr.contains("E2304"),
        "unexpected E2304 SPA contract violation across daemon bounce:\n{stderr}"
    );
    assert!(
        !stderr.to_ascii_lowercase().contains("panic"),
        "unexpected panic across daemon bounce:\n{stderr}"
    );

    // Orderly cooperative shutdown via SIGTERM.
    // SAFETY: `child_pid` is the live host child tracked by this test and no memory
    // is dereferenced; the child is reaped by the wait loop below.
    unsafe {
        libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
    }
    let started = Instant::now();
    let deadline = started + Duration::from_secs(5);
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                assert!(
                    Instant::now() < deadline,
                    "child did not exit on SIGTERM within 5s"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    };
    assert!(
        status.success(),
        "recovered host must exit 0 on SIGTERM, got {status:?}"
    );
    let runtime_dir = pw.dir().to_path_buf();
    let socket = pw.socket_path();
    drop(pw);
    assert!(!socket.exists(), "private socket must be cleaned up");
    assert!(
        !runtime_dir.exists(),
        "private runtime dir must be cleaned up"
    );
    println!(
        "Bounded reconnect recovered stereo audio after daemon bounce: \
         reconnect={reconnect_elapsed:?} shutdown={:?} ratio_l={ratio_l:.3} ratio_r={ratio_r:.3} \
         spa_rates_pre=({pre_rate_in:?},{pre_rate_pb:?}) spa_rates_post=({post_rate_in:?},{post_rate_pb:?}) cleanup=ok",
        started.elapsed()
    );
    println!("TEST_RESULT[daemon_bounce_reconnect]=PASS");
}

/// Acceptance test: with the daemon inaccessible, the bounded reconnect cycle
/// must exhaust its retry budget and terminate the host cleanly with an error
/// (fail-fast fallback) — never spin forever.
///
/// Runs entirely against a private, isolated PipeWire daemon without touching
/// the host user's PipeWire session.
#[test]
fn test_pipewire_reconnect_exhaustion_terminates_with_error() {
    let mut pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            println!("TEST_RESULT[daemon_bounce_exhaustion]=GAP:pipewire_binary_missing");
            println!("TEST_RESULT[pw_private_daemon]=GAP:pipewire_binary_missing");
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            println!("TEST_RESULT[daemon_bounce_exhaustion]=GAP:wireplumber_missing");
            println!("TEST_RESULT[pw_private_daemon]=GAP:wireplumber_missing");
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire: {e:?}"),
    };

    if !common::pw_play_available() {
        println!("TEST_RESULT[daemon_bounce_exhaustion]=GAP:pw_play_unavailable");
        eprintln!("SKIP: pw-play unavailable; cannot drive the graph deterministically.");
        return;
    }

    let _daemon_lock = common::TEST_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let mut tone = PrivateToneDriver::new(pw.dir(), &dir);

    let stderr_path = dir.join("exhaustion-stderr.log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr log");

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nam-audio-pipe"));
    pw.apply_envs(&mut cmd);
    cmd.arg("--buffer-size")
        .arg("128")
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    let child = cmd.spawn().expect("failed to spawn nam-audio-pipe");
    let mut child = ChildGuard(child);
    let child_pid = child.0.id();

    // Drive a healthy session first
    assert!(
        tone.wait_for_sink_and_attach(Some(child_pid), Duration::from_secs(5)),
        "host capture sink never registered in the graph"
    );
    std::thread::sleep(Duration::from_millis(1500));

    // Stop the private daemon and keep it down: retries must fail and budget must be exhausted
    pw.kill_hard();

    let started = Instant::now();
    // The per-episode backoff budget is ~11.75 s (6 attempts, 250 ms → 4 s);
    // allow generous margin for detection latency and each failed handshake.
    let deadline = started + Duration::from_secs(20);
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                assert!(
                    Instant::now() < deadline,
                    "host did not terminate after reconnect budget was exhausted"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    };

    assert!(
        !status.success(),
        "an inaccessible daemon must exhaust retries and exit non-zero, got {status:?}"
    );
    println!(
        "Exhaustion acceptance passed: child exited {status:?} after {:?}",
        started.elapsed()
    );
    println!("TEST_RESULT[daemon_bounce_exhaustion]=PASS");
}

/// Acceptance test: with `--fail-fast`, a forced backend failure (the stream
/// observing a post-streaming disconnect when the daemon is killed) must tear the
/// host down and exit with a non-zero code inside the SLA (< 5 s).
///
/// Runs entirely against a private, isolated PipeWire daemon without touching
/// the host user's PipeWire session.
#[test]
fn test_pipewire_fail_fast_stream_error_terminates_within_sla() {
    let mut pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            println!("TEST_RESULT[daemon_bounce_failfast]=GAP:pipewire_binary_missing");
            println!("TEST_RESULT[pw_private_daemon]=GAP:pipewire_binary_missing");
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            println!("TEST_RESULT[daemon_bounce_failfast]=GAP:wireplumber_missing");
            println!("TEST_RESULT[pw_private_daemon]=GAP:wireplumber_missing");
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire: {e:?}"),
    };

    if !common::pw_play_available() {
        println!("TEST_RESULT[daemon_bounce_failfast]=GAP:pw_play_unavailable");
        eprintln!("SKIP: pw-play unavailable; cannot drive the graph deterministically.");
        return;
    }

    let _daemon_lock = common::TEST_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let mut tone = PrivateToneDriver::new(pw.dir(), &dir);

    let stderr_path = dir.join("fail-fast-stderr.log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create child stderr log");

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nam-audio-pipe"));
    pw.apply_envs(&mut cmd);
    cmd.arg("--fail-fast")
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    let child = cmd
        .spawn()
        .expect("failed to spawn nam-audio-pipe --fail-fast");
    let mut child = ChildGuard(child);
    let child_pid = child.0.id();

    // Drive a healthy session first
    assert!(
        tone.wait_for_sink_and_attach(Some(child_pid), Duration::from_secs(5)),
        "host capture sink never registered / tone never attached"
    );
    std::thread::sleep(Duration::from_millis(1500));

    // Force backend failure by killing the private daemon
    let stop_start = Instant::now();
    pw.kill_hard();

    let deadline = stop_start + Duration::from_secs(5);
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                assert!(
                    Instant::now() < deadline,
                    "fail-fast child did not exit within the SLA"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    };

    assert!(
        !status.success(),
        "a forced backend failure with --fail-fast must exit non-zero, got {status:?}"
    );
    assert!(
        stop_start.elapsed() < Duration::from_secs(5),
        "fail-fast shutdown must complete within the SLA (took {:?})",
        stop_start.elapsed()
    );
    println!(
        "Fail-fast stream-error acceptance passed: child exited {status:?} after {:?}",
        stop_start.elapsed()
    );
    println!("TEST_RESULT[daemon_bounce_failfast]=PASS");
}

/// Reproduces a follower -> capture -> playback chain on the running PipeWire
/// daemon (`pw-play` -> `pw-loopback` follower -> `NAM-Audio-Pipe-input` ->
/// `NAM-Audio-Pipe-playback`) and measures steady-state and idle-input metrics.
#[test]
#[ignore = "requires pipewire + pw-play + pw-loopback + pw-link; follower ordering repro"]
fn test_pipewire_follower_chain_ordering() {
    common::private_pw::run_in_private_pw("test_pipewire_follower_chain_ordering", "", || {
        assert_daemon_probe_consistent();
        assert!(
            common::pw_play_available(),
            "pw-play must be available for follower ordering repro"
        );

        let _daemon_lock = common::TEST_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _shutdown = common::ShutdownGuard::new();
        let _rt_calibrate = RtThreadCalibrateGuard::arm_if_isolated_available();

        pipewire::init();

        let (_param_prod, param_cons) = RingBuffer::new(4);
        let (gc_prod, gc_cons) = RingBuffer::new(4);
        let (res_prod, res_cons) = RingBuffer::new(2);
        let (cs_prod, cs_cons) = RingBuffer::new(2);
        let (sl_prod, sl_cons) = RingBuffer::new(2);
        let (os_prod, os_cons) = RingBuffer::new(2);

        let gc_overflow = Arc::new(GcOverflowBuffer::new(64));
        let rt_status = Arc::new(RtStatusFlags::default());
        let stream_status = Arc::new(StreamStatusFlags::new());

        let rt_clone = rt_status.clone();
        let gc_overflow_clone = gc_overflow.clone();
        let stream_status_clone = stream_status.clone();
        let sys = SystemSnapshot::capture();
        let buffer_size = 128u32;

        spsc::SHUTDOWN.store(false, Ordering::Relaxed);

        let pw_thread = thread::spawn(move || {
            pw_host::run_pipewire_host(
                param_cons,
                gc_prod,
                gc_overflow_clone,
                res_cons,
                res_prod,
                cs_cons,
                cs_prod,
                rt_clone,
                PipewireHostConfig {
                    buffer_size,
                    cabsim_partition: cli::CABSIM_PARTITION_DEFAULT,
                    sys,
                    ir_raw_samples: None,
                    ir_raw_samples_r: None,
                    ir_source_rate: 0,
                    full_wavenet_model_l: None,
                    full_wavenet_model_r: None,
                    has_model_r: false,
                    model_data: None,
                    slimmable_producer: sl_prod,
                    os_producer: os_prod,
                    oversample: OversampleFactor::Off,
                    cpu_receipt: common::deterministic_cpu_receipt(),
                    fail_fast: true,
                    reconnect_timeout: None,
                    gate_config: cli::GateConfig::Off,
                    gate_mode: Default::default(),
                    stream_status: Some(stream_status_clone),
                    recording_status: None,
                    banner: Default::default(),
                    activation:
                        neural_amp_modeler_rs::math::activations::ActivationPrecision::Standard,
                    ir_level_policy: nam_audio_pipe::standalone::cli::IrLevelPolicy::PeakNormalized,
                    output_limit: Default::default(),
                    dc_blocker: false,
                },
                gc_cons,
                sl_cons,
                os_cons,
                None,
            )
        });

        assert!(
            common::wait_for_nam_sink(Duration::from_secs(5)),
            "NAM-Audio-Pipe-input sink did not register in time"
        );
        assert!(
            common::link_nam_playback_to_null_in_dir(None, Duration::from_secs(5)),
            "failed to link NAM-Audio-Pipe-playback to Private-Null-Sink"
        );

        let dir = common::temp_dir();
        let _dir_guard = common::DirGuard::new(dir.clone());
        let wav_path = dir.join("follower-silence.wav");
        common::generate_silent_wav(&wav_path, 30);

        // Intermediate follower node feeding NAM-Audio-Pipe-input.
        let mut loopback_cmd = std::process::Command::new("pw-loopback");
        loopback_cmd
            .args([
                "-n",
                "nam_follower_test",
                "-c",
                "2",
                "-i",
                "media.class=Audio/Sink node.name=nam_follower_in",
                "-o",
                "node.name=nam_follower_out",
                "-P",
                "NAM-Audio-Pipe-input",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        demote_child_to_housekeeping(&mut loopback_cmd);
        let loopback = ChildGuard(loopback_cmd.spawn().expect("failed to spawn pw-loopback"));

        assert!(
            common::link_tone_to_target_in_dir(
                None,
                "nam_follower_out",
                "NAM-Audio-Pipe-input",
                Duration::from_secs(5),
            ),
            "pw-loopback follower ports could not link to NAM-Audio-Pipe-input"
        );

        let tone_node = format!("nam_follower_tone_{}", std::process::id());
        let mut tone_cmd = std::process::Command::new("pw-play");
        tone_cmd
            .args([
                "-P",
                &format!("node.name={tone_node} node.autoconnect=false"),
                "--volume",
                "0",
            ])
            .arg(&wav_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        demote_child_to_housekeeping(&mut tone_cmd);
        let tone = ChildGuard(tone_cmd.spawn().expect("failed to spawn pw-play"));
        assert!(
            common::link_tone_to_target_in_dir(
                None,
                &tone_node,
                "nam_follower_in",
                Duration::from_secs(5),
            ),
            "pw-play tone could not link to nam_follower_in"
        );

        let warmup_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < warmup_deadline {
            if stream_status.e2e_hist.total_count() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            stream_status.e2e_hist.total_count() >= 2,
            "follower chain did not reach streaming state"
        );

        let bringup_early = stream_status
            .playback_early_callbacks
            .load(Ordering::Relaxed);
        let bringup_starvation = stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed);
        let bringup_discard = stream_status.bridge_dropped_frames.load(Ordering::Relaxed);
        let startup_divergence = stream_status
            .playback_thread_divergence
            .load(Ordering::Relaxed);
        stream_status.e2e_hist.reset();
        #[cfg(any(feature = "testing", feature = "heap-audit"))]
        stream_status.e2e_exact.reset();

        let measure_start = Instant::now();
        loop {
            let samples = stream_status.e2e_hist.total_count();
            if (samples >= E2E_MEASURE_SAMPLES && measure_start.elapsed() >= E2E_MIN_WINDOW)
                || measure_start.elapsed() >= E2E_MAX_WINDOW
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        let last_n_samples = rt_status.last_n_samples.load(Ordering::Relaxed);
        let steady_early = stream_status
            .playback_early_callbacks
            .load(Ordering::Relaxed)
            .saturating_sub(bringup_early);
        let steady_starvation = stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed)
            .saturating_sub(bringup_starvation);
        let steady_dropped = stream_status
            .bridge_dropped_frames
            .load(Ordering::Relaxed)
            .saturating_sub(bringup_discard);
        let total_divergence = stream_status
            .playback_thread_divergence
            .load(Ordering::Relaxed);
        let steady_divergence = total_divergence.saturating_sub(startup_divergence);

        let samples = stream_status.e2e_hist.total_count();
        let latency = nam_audio_pipe::standalone::rt_setup::telemetry::latency_summary(
            &stream_status.e2e_hist,
        );
        #[cfg(any(feature = "testing", feature = "heap-audit"))]
        let (p50_exact_ns, p99_exact_ns, p999_exact_ns) = (
            stream_status.e2e_exact.percentile_exact(0.50),
            stream_status.e2e_exact.percentile_exact(0.99),
            stream_status.e2e_exact.percentile_exact(0.999),
        );
        #[cfg(not(any(feature = "testing", feature = "heap-audit")))]
        let (p50_exact_ns, p99_exact_ns, p999_exact_ns) = (0u64, 0u64, 0u64);

        println!(
            "FOLLOWER_METRICS buffer_size={buffer_size} samples={samples} \
             bringup_early={bringup_early} steady_early={steady_early} \
             bringup_starvation={bringup_starvation} steady_starvation={steady_starvation} \
             bringup_discard={bringup_discard} steady_dropped={steady_dropped} \
             startup_divergence={startup_divergence} steady_divergence={steady_divergence} \
             p50_ns={} p99_ns={} p999_ns={} max_ns={} \
             p50_exact_ns={p50_exact_ns} p99_exact_ns={p99_exact_ns} p999_exact_ns={p999_exact_ns}",
            latency.p50_ns, latency.p99_ns, latency.p999_ns, latency.max_ns
        );

        // Phase B: idle/paused input (disconnect follower + tone while host remains active).
        drop(tone);
        drop(loopback);
        let idle_pre_early = stream_status
            .playback_early_callbacks
            .load(Ordering::Relaxed);
        let idle_pre_starvation = stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed);
        let idle_pre_muted = stream_status
            .playback_muted_callbacks
            .load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(500));
        let idle_early = stream_status
            .playback_early_callbacks
            .load(Ordering::Relaxed)
            .saturating_sub(idle_pre_early);
        let idle_starvation = stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed)
            .saturating_sub(idle_pre_starvation);
        let idle_muted = stream_status
            .playback_muted_callbacks
            .load(Ordering::Relaxed)
            .saturating_sub(idle_pre_muted);
        println!(
            "FOLLOWER_IDLE_METRICS idle_early={idle_early} idle_starvation={idle_starvation} \
             idle_muted={idle_muted}"
        );

        // Phase C: producer resume after idle/disconnect.
        let resume_pre_samples = stream_status.e2e_hist.total_count();
        let mut resume_tone = ToneDriver::new(&dir);
        assert!(
            resume_tone.wait_for_sink_and_attach(Duration::from_secs(5)),
            "resumed ToneDriver could not attach to NAM-Audio-Pipe-input"
        );
        let resume_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < resume_deadline {
            if stream_status.e2e_hist.total_count() >= resume_pre_samples + 4 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            stream_status.e2e_hist.total_count() >= resume_pre_samples + 4,
            "pipeline did not resume streaming after idle disconnect"
        );
        drop(resume_tone);

        let trigger_errors = stream_status
            .playback_trigger_errors
            .load(Ordering::Relaxed);
        let mut rate = stream_status
            .playback_negotiated_rate
            .load(Ordering::Relaxed);
        if rate == 0 {
            rate = stream_status
                .capture_negotiated_rate
                .load(Ordering::Relaxed);
        }
        if rate == 0 {
            rate = 48_000;
        }
        let quantum_ns = (last_n_samples as u64) * 1_000_000_000 / (rate as u64);
        let effective_p99_ns = if p99_exact_ns > 0 {
            p99_exact_ns
        } else {
            latency.p99_ns
        };

        spsc::SHUTDOWN.store(true, Ordering::Relaxed);
        let host_result = pw_thread.join().expect("PipeWire host thread panicked");
        assert!(host_result.is_ok(), "host failed: {host_result:?}");
        assert!(
            !rt_status.check_flag(neural_amp_modeler_rs::common::spsc::RT_STATUS_PANIC_CAPTURED),
            "RT panic flag must stay clear across follower, idle, and resume phases"
        );
        assert!(last_n_samples > 0, "no audio quantum processed");
        assert!(
            samples > 0,
            "follower chain Phase A collected zero E2E samples after reset"
        );
        assert_eq!(
            steady_early, 0,
            "steady-state playback_early_callbacks must be zero (got {steady_early})"
        );
        assert_eq!(
            trigger_errors, 0,
            "playback_trigger_errors must be zero (got {trigger_errors})"
        );
        assert_eq!(
            steady_starvation, 0,
            "steady-state starvation must be zero (got {steady_starvation})"
        );
        assert_eq!(
            steady_dropped, 0,
            "steady-state dropped frames must be zero (got {steady_dropped})"
        );
        assert_eq!(
            idle_early, 0,
            "idle playback_early_callbacks must be zero (got {idle_early})"
        );
        assert_eq!(
            idle_starvation, 0,
            "idle starvation must be zero (got {idle_starvation})"
        );
        assert!(
            effective_p99_ns < quantum_ns,
            "follower chain p99 E2E ({effective_p99_ns} ns) must stay below 1 quantum ({quantum_ns} ns)"
        );
        assert_eq!(
            total_divergence, 0,
            "single-data-loop playback_thread_divergence must be zero (got startup={startup_divergence}, steady={steady_divergence})"
        );
        println!(
            "TEST_RESULT[follower_chain_ordering]=PASS trigger_errors={trigger_errors} \
             steady_early={steady_early} steady_starvation={steady_starvation} \
             steady_dropped={steady_dropped} idle_early={idle_early} \
             idle_starvation={idle_starvation} p99_ns={effective_p99_ns} quantum_ns={quantum_ns}"
        );
    });
}

fn generate_tone_silence_tone_wav(path: &std::path::Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create tone-silence-tone wav");
    let one_sec = spec.sample_rate as usize;
    let amp = 0.25f32 * f32::from(i16::MAX);
    let write_tone = |w: &mut hound::WavWriter<std::io::BufWriter<std::fs::File>>| {
        for i in 0..one_sec {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (spec.sample_rate as f32);
            let s = (amp * phase.sin()) as i16;
            w.write_sample(s).expect("write L");
            w.write_sample(s).expect("write R");
        }
    };
    write_tone(&mut writer);
    for _ in 0..one_sec {
        writer.write_sample(0i16).expect("write silence L");
        writer.write_sample(0i16).expect("write silence R");
    }
    write_tone(&mut writer);
    writer.finalize().expect("finalize tone-silence-tone wav");
}

fn terminate_child_gracefully(child: &mut std::process::Child) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `child.id()` is a live OS process owned by `child`; SIGTERM
        // requests clean WAV/host teardown before `wait()`.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

fn spawn_pw_f32p_recorder(
    node_name: String,
    samples_l: std::sync::Arc<std::sync::Mutex<Vec<f32>>>,
    samples_r: std::sync::Arc<std::sync::Mutex<Vec<f32>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    use nam_audio_pipe::standalone::pw_host::output_pw::{
        SpaPodStorage, build_stereo_f32p_format_pod,
    };
    use pipewire as pw;
    use pw::properties::properties;
    use std::sync::atomic::Ordering;

    std::thread::spawn(move || {
        pw::init();
        let main_loop = pw::main_loop::MainLoopBox::new(None).expect("pw MainLoopBox");
        let context = pw::context::ContextBox::new(main_loop.loop_(), None).expect("pw ContextBox");
        let core = context.connect(None).expect("pw Core connect");

        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::MEDIA_CLASS => "Audio/Sink",
            *pw::keys::NODE_NAME => node_name.as_str(),
            "audio.position" => "FL,FR",
            "node.autoconnect" => "false",
        };
        let stream = pw::stream::StreamBox::new(&core, &node_name, props).expect("pw StreamBox");

        let samples_l_cb = std::sync::Arc::clone(&samples_l);
        let samples_r_cb = std::sync::Arc::clone(&samples_r);
        let _listener = stream
            .add_local_listener::<()>()
            .process(move |stream: &pw::stream::Stream, _| {
                let Some(mut buf) = stream.dequeue_buffer() else {
                    return;
                };
                let push_plane =
                    |d: &mut pw::spa::buffer::Data,
                     dst: &std::sync::Arc<std::sync::Mutex<Vec<f32>>>| {
                        let chunk = d.chunk();
                        let offset = chunk.offset() as usize;
                        let size = chunk.size() as usize;
                        if size >= 4
                            && let Some(raw) = d.data()
                            && offset + size <= raw.len()
                        {
                            let n = size / std::mem::size_of::<f32>();
                            let mut guard = dst.lock().expect("samples lock");
                            for &chunk4 in raw[offset..offset + n * 4].as_chunks::<4>().0 {
                                guard.push(f32::from_le_bytes(chunk4));
                            }
                        }
                    };
                let datas = buf.datas_mut();
                if let Some(d0) = datas.get_mut(0) {
                    push_plane(d0, &samples_l_cb);
                }
                if let Some(d1) = datas.get_mut(1) {
                    push_plane(d1, &samples_r_cb);
                }
            })
            .register()
            .expect("register pw recorder listener");

        let mut format_storage = SpaPodStorage::new();
        let format_pod =
            build_stereo_f32p_format_pod(&mut format_storage).expect("stereo f32p pod");
        stream
            .connect(
                pw::spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
                &mut [format_pod],
            )
            .expect("connect pw recorder stream");

        while !stop.load(Ordering::Acquire) {
            main_loop
                .loop_()
                .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(25)));
        }
    })
}

/// Verifies that non-silent audio passes through `NAM-Audio-Pipe-input -> DspBridge ->
/// PW_STREAM_FLAG_TRIGGER -> NAM-Audio-Pipe-playback` without outputting zeros,
/// resumes cleanly after a `--gate-mode silence` closure, and emits zero false
/// `Playback callback fired ahead of the capture quantum` (`DEF-REG-01`) warnings.
///
/// Uses a dedicated `pw-loopback` silent virtual sink so nothing reaches hardware speakers.
#[test]
#[ignore = "requires pipewire + pw-play + pw-record + pw-link"]
fn test_pipewire_non_silent_output_and_gate_silence_transition() {
    common::private_pw::run_in_private_pw(
        "test_pipewire_non_silent_output_and_gate_silence_transition",
        "",
        || {
            assert_daemon_probe_consistent();
            assert!(
                common::pw_play_available(),
                "pw-play must be available for non-silent PipeWire output test"
            );
            assert!(
                std::process::Command::new("pw-record")
                    .arg("--version")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success()),
                "pw-record must be available for non-silent PipeWire output test"
            );

            let _daemon_lock = common::TEST_MUTEX
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _shutdown = common::ShutdownGuard::new();

            let dir = common::temp_dir();
            let _dir_guard = common::DirGuard::new(dir.clone());
            let in_wav = dir.join("tone_silence_tone.wav");
            let stderr_path = dir.join("nam-non-silent-stderr.log");
            generate_tone_silence_tone_wav(&in_wav);

            let pid = std::process::id();
            let rec_name = format!("nam_test_rec_{pid}");
            let rec_samples = std::sync::Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
            let rec_samples_r = std::sync::Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
            let rec_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let rec_handle = spawn_pw_f32p_recorder(
                rec_name.clone(),
                std::sync::Arc::clone(&rec_samples),
                std::sync::Arc::clone(&rec_samples_r),
                std::sync::Arc::clone(&rec_stop),
            );

            let rec_deadline = Instant::now() + Duration::from_secs(5);
            let mut rec_ready = false;
            while Instant::now() < rec_deadline {
                if let Ok(out) = std::process::Command::new("pw-link").arg("-i").output() {
                    let listing = String::from_utf8_lossy(&out.stdout);
                    if listing.contains(&format!("{rec_name}:playback_FL")) {
                        rec_ready = true;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(25));
            }
            assert!(rec_ready, "pw F32P sink {rec_name} did not appear");

            let rec_dir = dir.join("nam_rec");
            std::fs::create_dir_all(&rec_dir).expect("create rec_dir");
            let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr log");
            let mut nam_cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nam-audio-pipe"));
            nam_cmd
                .env("PIPEWIRE_NODE", &rec_name)
                .args(["--fail-fast", "--record", "--record-dir"])
                .arg(&rec_dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::from(stderr_file));
            let mut nam_child =
                ChildGuard(nam_cmd.spawn().expect("failed to spawn nam-audio-pipe"));
            let nam_pid = nam_child.0.id();

            assert!(
                common::wait_for_nam_sink_pid(Duration::from_secs(5), nam_pid),
                "NAM-Audio-Pipe-input never registered for pid {nam_pid}"
            );
            assert!(
                common::link_tone_to_target_in_dir(
                    None,
                    "NAM-Audio-Pipe-playback",
                    &rec_name,
                    Duration::from_secs(5),
                ),
                "failed to link NAM-Audio-Pipe-playback to {rec_name}"
            );
            thread::sleep(Duration::from_millis(200));

            let play_name = format!("nam_test_play_{pid}");
            let mut play_cmd = std::process::Command::new("pw-play");
            play_cmd
                .args([
                    "-P",
                    &format!("node.name={play_name} node.autoconnect=false"),
                ])
                .arg(&in_wav)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            demote_child_to_housekeeping(&mut play_cmd);
            let mut play_child = ChildGuard(play_cmd.spawn().expect("failed to spawn pw-play"));

            assert!(
                common::link_tone_to_target_in_dir(
                    None,
                    &play_name,
                    "NAM-Audio-Pipe-input",
                    Duration::from_secs(5),
                ),
                "pw-play node {play_name} could not link to NAM-Audio-Pipe-input"
            );

            let links_snapshot = std::process::Command::new("pw-link")
                .arg("-l")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();

            let play_status = play_child.0.wait().expect("wait pw-play");
            assert!(play_status.success(), "pw-play failed: {play_status:?}");

            thread::sleep(Duration::from_millis(200));
            rec_stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = rec_handle.join();
            terminate_child_gracefully(&mut nam_child.0);

            let samples: Vec<f32> = rec_samples.lock().expect("samples lock").clone();
            let samples_r: Vec<f32> = rec_samples_r.lock().expect("samples_r lock").clone();
            assert!(
                samples.len() >= 48_000 && samples_r.len() >= 48_000,
                "expected >= 1s of recorded stereo frames, got L={} R={}",
                samples.len(),
                samples_r.len()
            );
            let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            let overall_peak = samples.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
            let overall_peak_r = samples_r.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
            if overall_peak > 0.10 {
                assert!(
                    overall_peak_r > 0.10,
                    "expected non-silent R channel on external F32P tap, got peak_r={overall_peak_r}"
                );
                let first_active = samples
                    .iter()
                    .position(|&s| s.abs() > 0.10)
                    .expect("overall_peak > 0.10 implies active sample");
                let tone2_search_start = (first_active + 72_000).min(samples.len());
                let first_half_peak = samples
                    [first_active..(first_active + 48_000).min(samples.len())]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                let second_half_peak = samples[tone2_search_start..]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                assert!(
                    first_half_peak > 0.10,
                    "expected non-silent playback in first tone window, got peak={first_half_peak}"
                );
                assert!(
                    second_half_peak > 0.10,
                    "expected non-silent playback after gate-silence resume, got peak={second_half_peak}"
                );
            } else {
                let pb_peak = stderr
                    .lines()
                    .find_map(|line| {
                        line.split("Playback telemetry:")
                            .nth(1)
                            .and_then(|rest| rest.split("peak=").nth(1))
                            .and_then(|v| v.split_whitespace().next())
                            .and_then(|v| v.parse::<f32>().ok())
                    })
                    .unwrap_or(0.0);
                assert!(
                    pb_peak > 0.10,
                    "expected non-silent playback output (tap peak={overall_peak}, playback post-limiter peak={pb_peak})\nlinks:\n{links_snapshot}\nstderr:\n{stderr}"
                );
                let rec_wav = std::fs::read_dir(&rec_dir)
                    .ok()
                    .and_then(|mut d| d.find_map(|e| e.ok().map(|e| e.path())))
                    .expect("internal --record wav must exist");
                let mut rec_reader =
                    hound::WavReader::open(&rec_wav).expect("open internal --record wav");
                let rec_ch = rec_reader.spec().channels as usize;
                let rec_samples: Vec<f32> = rec_reader
                    .samples::<f32>()
                    .step_by(rec_ch.max(1))
                    .map(|s| s.expect("rec sample"))
                    .collect();
                let rec_active = rec_samples
                    .iter()
                    .position(|&s| s.abs() > 0.10)
                    .expect("internal --record wav must contain first tone");
                let rec_tone2_start = (rec_active + 72_000).min(rec_samples.len());
                let rec_first_peak = rec_samples
                    [rec_active..(rec_active + 48_000).min(rec_samples.len())]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                let rec_second_peak = rec_samples[rec_tone2_start..]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                assert!(
                    rec_first_peak > 0.10,
                    "expected non-silent first tone in internal --record wav, got peak={rec_first_peak}"
                );
                assert!(
                    rec_second_peak > 0.10,
                    "expected non-silent second tone after silence in internal --record wav, got peak={rec_second_peak}"
                );
            }
            assert!(
                !stderr.contains("Playback callback fired ahead of the capture quantum"),
                "intentional gate silence must not trigger false Early callback logs:\n{stderr}"
            );
            assert!(
                !stderr.contains("E2304"),
                "unexpected E2304 SPA contract violation in live PipeWire session:\n{stderr}"
            );
            assert!(
                !stderr.to_ascii_lowercase().contains("panic"),
                "unexpected panic in live PipeWire session:\n{stderr}"
            );
            println!("TEST_RESULT[non_silent_gate_transition]=PASS");
        },
    );
}

fn pw_is_node(item: &serde_json::Value) -> bool {
    item.get("type").and_then(serde_json::Value::as_str) == Some("PipeWire:Interface:Node")
}

fn pw_node_name(node: &serde_json::Value) -> Option<&str> {
    node.pointer("/info/props/node.name")
        .and_then(serde_json::Value::as_str)
}

fn pw_prop_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    match value? {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// PID of the client that owns the node. Every stream of one host process shares the
/// PipeWire client, and only the client object carries `application.process.id`
/// for playback streams, so ownership resolves node -> `client.id` -> client PID.
fn pw_node_owner_pid(dump: &serde_json::Value, node: &serde_json::Value) -> Option<u32> {
    let client_id = pw_prop_u64(node.pointer("/info/props/client.id"))?;
    let client = dump.as_array()?.iter().find(|item| {
        item.get("type").and_then(serde_json::Value::as_str) == Some("PipeWire:Interface:Client")
            && item.get("id").and_then(serde_json::Value::as_u64) == Some(client_id)
    })?;
    u32::try_from(pw_prop_u64(
        client.pointer("/info/props/application.process.id"),
    )?)
    .ok()
}

/// Returns the single node named `name` created by `owner_pid`. Zero or several matches
/// are errors: a node is never selected by name alone.
fn pw_owned_node<'a>(
    dump: &'a serde_json::Value,
    name: &str,
    owner_pid: u32,
) -> Result<&'a serde_json::Value, String> {
    let owned: Vec<&serde_json::Value> = dump
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            pw_is_node(item)
                && pw_node_name(item) == Some(name)
                && pw_node_owner_pid(dump, item) == Some(owner_pid)
        })
        .collect();
    match owned.as_slice() {
        [node] => Ok(*node),
        [] => Err(format!("no node '{name}' owned by pid {owner_pid}")),
        many => Err(format!(
            "{} nodes '{name}' owned by pid {owner_pid}: ambiguous",
            many.len()
        )),
    }
}

#[derive(Debug, Clone)]
struct OwnedNodeSnapshot {
    name: String,
    id: u64,
    owner_pid: u32,
    volume: f64,
    mute: bool,
}

fn owned_node_snapshot(
    dump: &serde_json::Value,
    name: &str,
    owner_pid: u32,
) -> Result<OwnedNodeSnapshot, String> {
    let node = pw_owned_node(dump, name, owner_pid)?;
    let id = node
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("node '{name}' owned by pid {owner_pid} has no id"))?;
    let props = node_props_zero(node)
        .ok_or_else(|| format!("node '{name}' owned by pid {owner_pid} has no Props[0]"))?;
    let volume = json_as_f64(props.get("volume"))
        .ok_or_else(|| format!("node '{name}' owned by pid {owner_pid} has no numeric volume"))?;
    let mute = match props.get("mute") {
        Some(serde_json::Value::Bool(v)) => *v,
        Some(serde_json::Value::String(v)) => v == "true",
        _ => {
            return Err(format!(
                "node '{name}' owned by pid {owner_pid} has no boolean mute"
            ));
        }
    };
    Ok(OwnedNodeSnapshot {
        name: name.to_owned(),
        id,
        owner_pid,
        volume,
        mute,
    })
}

fn instance_node_snapshots(
    dump: &serde_json::Value,
    owner_pid: u32,
) -> Result<(OwnedNodeSnapshot, OwnedNodeSnapshot), String> {
    Ok((
        owned_node_snapshot(dump, "NAM-Audio-Pipe-input", owner_pid)?,
        owned_node_snapshot(dump, "NAM-Audio-Pipe-playback", owner_pid)?,
    ))
}

fn assert_node_snapshot_eq(actual: &OwnedNodeSnapshot, expected: &OwnedNodeSnapshot, label: &str) {
    assert_eq!(actual.name, expected.name, "{label}: node name changed");
    assert_eq!(actual.id, expected.id, "{label}: node id changed");
    assert_eq!(
        actual.owner_pid, expected.owner_pid,
        "{label}: node owner pid changed"
    );
    assert!(
        (actual.volume - expected.volume).abs() < 1e-6,
        "{label}: volume changed from {} to {}",
        expected.volume,
        actual.volume
    );
    assert_eq!(
        actual.mute, expected.mute,
        "{label}: mute changed from {} to {}",
        expected.mute, actual.mute
    );
}

fn assert_instance_snapshots_eq(
    dump: &serde_json::Value,
    owner_pid: u32,
    expected: &(OwnedNodeSnapshot, OwnedNodeSnapshot),
    label: &str,
) {
    let actual = instance_node_snapshots(dump, owner_pid)
        .unwrap_or_else(|e| panic!("{label}: instance pid {owner_pid} snapshot failed: {e}"));
    assert_node_snapshot_eq(&actual.0, &expected.0, &format!("{label}: input"));
    assert_node_snapshot_eq(&actual.1, &expected.1, &format!("{label}: playback"));
}

#[test]
fn test_pw_owned_node_rejects_ambiguous_and_missing_identity() {
    let dump = serde_json::json!([
        {
            "id": 10,
            "type": "PipeWire:Interface:Node",
            "info": {"props": {"node.name": "NAM-Audio-Pipe-input", "client.id": 1}}
        },
        {
            "id": 11,
            "type": "PipeWire:Interface:Node",
            "info": {"props": {"node.name": "NAM-Audio-Pipe-input", "client.id": 1}}
        },
        {
            "id": 1,
            "type": "PipeWire:Interface:Client",
            "info": {"props": {"application.process.id": 4242}}
        }
    ]);
    let ambiguous = pw_owned_node(&dump, "NAM-Audio-Pipe-input", 4242)
        .expect_err("two nodes with the same name and pid must be rejected");
    assert!(
        ambiguous.contains("ambiguous"),
        "ambiguous identity rejection must say so, got: {ambiguous}"
    );
    let missing = pw_owned_node(&dump, "NAM-Audio-Pipe-input", 9999)
        .expect_err("a node owned by another pid must not match");
    assert!(
        missing.contains("no node"),
        "missing identity rejection must say so, got: {missing}"
    );
}

/// Runs `pw-dump` against the private daemon and parses the object graph.
fn pw_dump_json(pw: &common::private_pw::PrivatePipewire) -> Option<serde_json::Value> {
    let mut cmd = std::process::Command::new("pw-dump");
    pw.apply_envs(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

/// Node `Props` element 0 (volume, mute, channel arrays) as exposed by `pw-dump`.
fn node_props_zero(node: &serde_json::Value) -> Option<&serde_json::Value> {
    node.pointer("/info/params/Props/0")
}

fn json_is_bool(value: Option<&serde_json::Value>, expected: bool) -> bool {
    match value {
        Some(serde_json::Value::Bool(b)) => *b == expected,
        Some(serde_json::Value::String(s)) => s == if expected { "true" } else { "false" },
        _ => false,
    }
}

fn json_as_f64(value: Option<&serde_json::Value>) -> Option<f64> {
    match value? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn is_unity(value: Option<f64>) -> bool {
    value.is_some_and(|v| (v - 1.0).abs() < 1e-5)
}

/// Asserts a SPA raw audio format object is the planar stereo `F32P` FL/FR contract.
fn assert_f32p_stereo(label: &str, format: &serde_json::Value) {
    assert_eq!(
        format.get("format").and_then(serde_json::Value::as_str),
        Some("F32P"),
        "{label}: negotiated SPA sample format must be F32P"
    );
    assert_eq!(
        format.get("channels").and_then(serde_json::Value::as_u64),
        Some(2),
        "{label}: negotiated channel count must be 2"
    );
    let positions: Vec<&str> = format
        .get("position")
        .and_then(serde_json::Value::as_array)
        .map(|p| p.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        positions,
        ["FL", "FR"],
        "{label}: channel positions must be FL,FR"
    );
}

/// PipeWire Contract Validator (`pw-live`): end-to-end check of the NAM-Audio-Pipe
/// graph contract against a private, isolated PipeWire daemon. The live session
/// daemon is never contacted: when no private daemon can start, the validator is a GAP.
///
/// 1. Stream properties lock volumes and disable session-manager restoration on
///    both `NAM-Audio-Pipe-input` and `NAM-Audio-Pipe-playback`.
/// 2. The advertised SPA format is planar stereo `F32P` FL,FR; each node's negotiated
///    format is validated when present, and a node without one is a GAP.
/// 3. An external `Props` mutation (`volume=0.25`, `mute=true`) is detected by the
///    `props_guard` and restored to unity unmuted gain.
/// 4. `SIGTERM` terminates the host cleanly and leaves no node created by the host.
///
/// Nodes are identified by name and by the host PID (`application.process.id`);
/// ambiguity is an error, and identity is revalidated before any mutation.
#[test]
#[ignore = "long: pipewire contract validator (props_guard, SPA format, teardown)"]
fn test_pipewire_contract_validator() {
    let tools_available = ["pw-dump", "pw-cli"].iter().all(|tool| {
        std::process::Command::new(tool)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    });
    if !tools_available {
        println!("TEST_RESULT[pipewire_contract_validator]=GAP:pw_tools_unavailable");
        eprintln!("SKIP: pw-dump/pw-cli unavailable");
        return;
    }

    let pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            println!("TEST_RESULT[pipewire_contract_validator]=GAP:pipewire_binary_missing");
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            println!("TEST_RESULT[pipewire_contract_validator]=GAP:wireplumber_missing");
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire: {e:?}"),
    };

    let _daemon_lock = common::TEST_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let stderr_path = dir.join("contract-stderr.log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr log");
    println!(
        "pw_contract env runtime={} {}",
        pw.dir().display(),
        pw_tool_summary()
    );

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nam-audio-pipe"));
    pw.apply_envs(&mut cmd);
    cmd.arg("--buffer-size")
        .arg("128")
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));
    let child = cmd.spawn().expect("failed to spawn nam-audio-pipe");
    let mut child = ChildGuard(child);
    let child_pid = child.0.id();

    assert!(
        pw.wait_for_nam_sink_pid(child_pid, Duration::from_secs(5)),
        "host capture sink never registered in the private graph"
    );
    assert!(
        pw.link_null_monitor_to_nam_input(Duration::from_secs(5)),
        "failed to link Private-Null-Sink monitors to NAM-Audio-Pipe-input"
    );
    assert!(
        pw.link_nam_playback_to_null_sink(Duration::from_secs(5)),
        "failed to link NAM-Audio-Pipe-playback to Private-Null-Sink"
    );

    const NODE_INPUT: &str = "NAM-Audio-Pipe-input";
    const NODE_PLAYBACK: &str = "NAM-Audio-Pipe-playback";
    let has_format = |d: &serde_json::Value, name: &str| {
        pw_owned_node(d, name, child_pid).is_ok_and(|node| {
            node.pointer("/info/params/Format/0")
                .is_some_and(|f| f.is_object())
        })
    };
    let format_deadline = Instant::now() + Duration::from_secs(3);
    let dump = loop {
        let d = pw_dump_json(&pw).expect("pw-dump must return the PipeWire graph");
        if (has_format(&d, NODE_INPUT) && has_format(&d, NODE_PLAYBACK))
            || Instant::now() >= format_deadline
        {
            break d;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let input = pw_owned_node(&dump, NODE_INPUT, child_pid)
        .unwrap_or_else(|e| panic!("capture sink node: {e}"));
    let playback = pw_owned_node(&dump, NODE_PLAYBACK, child_pid)
        .unwrap_or_else(|e| panic!("playback node: {e}"));

    let mut negotiated: Vec<&str> = Vec::new();
    let mut unnegotiated: Vec<&str> = Vec::new();
    for (label, node) in [("input", input), ("playback", playback)] {
        assert!(
            json_is_bool(node.pointer("/info/props/channelmix.lock-volumes"), true),
            "{label}: channelmix.lock-volumes must be true"
        );
        assert!(
            json_is_bool(node.pointer("/info/props/state.restore-props"), false),
            "{label}: state.restore-props must be false"
        );
        assert!(
            is_unity(json_as_f64(
                node.pointer("/info/props/state.default-volume")
            )),
            "{label}: state.default-volume must be 1.0"
        );
        let advertised = node
            .pointer("/info/params/EnumFormat/0")
            .unwrap_or_else(|| panic!("{label}: EnumFormat must advertise the stereo contract"));
        assert_f32p_stereo(label, advertised);

        match node
            .pointer("/info/params/Format/0")
            .filter(|f| f.is_object())
        {
            Some(format) => {
                assert_f32p_stereo(label, format);
                assert!(
                    json_as_f64(format.get("rate")).is_some_and(|r| r > 0.0),
                    "{label}: negotiated sample rate must be positive"
                );
                negotiated.push(label);
            }
            None => unnegotiated.push(label),
        }
    }
    if unnegotiated.is_empty() {
        println!("TEST_RESULT[spa_format_negotiated]=PASS");
    } else {
        let negotiated_list = if negotiated.is_empty() {
            "none".to_string()
        } else {
            negotiated.join(",")
        };
        println!(
            "TEST_RESULT[spa_format_negotiated]=GAP:format_unnegotiated_node={} negotiated={negotiated_list} (no session manager; ports unlinked in the private graph)",
            unnegotiated.join(",")
        );
    }

    let input_id = input
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .expect("input node id");
    assert!(
        node_props_zero(input).is_some_and(
            |p| is_unity(json_as_f64(p.get("volume"))) && json_is_bool(p.get("mute"), false)
        ),
        "baseline Props must be unity unmuted before the external mutation"
    );
    let revalidated = pw_dump_json(&pw).and_then(|d| {
        pw_owned_node(&d, NODE_INPUT, child_pid)
            .ok()
            .and_then(|n| n.get("id").and_then(serde_json::Value::as_u64))
    });
    assert_eq!(
        revalidated,
        Some(input_id),
        "input node identity changed before the external mutation"
    );

    let mut set = std::process::Command::new("pw-cli");
    pw.apply_envs(&mut set);
    let mutation = set
        .args([
            "s",
            &input_id.to_string(),
            "Props",
            "{ volume: 0.25, mute: true }",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("spawn pw-cli");
    assert!(
        mutation.success(),
        "pw-cli must accept the external Props mutation"
    );

    let detected_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        if log.contains("External PipeWire volume/mute change detected on capture stream") {
            break;
        }
        assert!(
            Instant::now() < detected_deadline,
            "props_guard never reported the external Props mutation"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let restore_deadline = Instant::now() + Duration::from_secs(5);
    let restored = loop {
        let state = pw_dump_json(&pw).and_then(|d| {
            pw_owned_node(&d, NODE_INPUT, child_pid)
                .ok()
                .and_then(node_props_zero)
                .map(|p| {
                    is_unity(json_as_f64(p.get("volume"))) && json_is_bool(p.get("mute"), false)
                })
        });
        if state == Some(true) {
            break true;
        }
        if Instant::now() >= restore_deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        restored,
        "props_guard must restore volume=1.0 and mute=false after the external mutation"
    );
    println!("TEST_RESULT[props_guard_restore]=PASS");

    // SAFETY: `child_pid` is the live host child tracked by this test and no memory
    // is dereferenced; the child is reaped by the wait loop below.
    unsafe {
        libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
    }
    let started = Instant::now();
    let exit_deadline = started + Duration::from_secs(5);
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                assert!(
                    Instant::now() < exit_deadline,
                    "host did not exit on SIGTERM within 5s"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    };
    assert!(
        status.success(),
        "host must exit 0 on SIGTERM, got {status:?}"
    );

    let teardown_deadline = Instant::now() + Duration::from_secs(5);
    let orphan_free = loop {
        // Fail closed: a graph that cannot be read does not prove teardown.
        let residual = match pw_dump_json(&pw) {
            None => true,
            Some(d) => d.as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    pw_is_node(item)
                        && pw_node_name(item).is_some_and(|n| n.starts_with("NAM-Audio-Pipe"))
                        && pw_node_owner_pid(&d, item) == Some(child_pid)
                })
            }),
        };
        if !residual {
            break true;
        }
        if Instant::now() >= teardown_deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        orphan_free,
        "NAM-Audio-Pipe nodes owned by pid {child_pid} remained in the graph after SIGTERM"
    );
    println!("TEST_RESULT[pipewire_teardown]=PASS");
    if unnegotiated.is_empty() {
        println!("TEST_RESULT[pipewire_contract_validator]=PASS");
    } else {
        println!(
            "TEST_RESULT[pipewire_contract_validator]=GAP:format_unnegotiated_node={}",
            unnegotiated.join(",")
        );
    }
}

/// Validates that two concurrent `nam-audio-pipe` instances running on the
/// same private PipeWire daemon stay strictly isolated, including error and
/// timeout/unresponsive windows:
///
/// 1. Both instances expose a unique input and playback node; identities,
///    volume and mute are recorded before any mutation.
/// 2. An external `Props` mutation on instance A's input node is detected and
///    restored by A's `props_guard`; B's input and playback snapshots stay
///    unchanged throughout.
/// 3. A failing third instance on the same daemon (invalid buffer size) exits
///    non-zero without disturbing A or B.
/// 4. While instance A is frozen with `SIGSTOP` (a bounded timeout/unresponsive
///    window), B's guard still detects and restores an external mutation and A's
///    node snapshots stay untouched.
/// 5. Terminating A with `SIGTERM` removes only A's nodes while B keeps both
///    nodes; terminating B exits cleanly with zero orphan nodes.
#[test]
#[ignore = "long: two concurrent instances isolation and teardown under PrivatePipewire"]
fn test_two_concurrent_instances_isolated_teardown() {
    let tools_available = ["pw-dump", "pw-cli"].iter().all(|tool| {
        std::process::Command::new(tool)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    });
    if !tools_available {
        println!("TEST_RESULT[two_instances_isolation]=GAP:pw_tools_unavailable");
        eprintln!("SKIP: pw-dump/pw-cli unavailable");
        return;
    }

    let pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            println!("TEST_RESULT[two_instances_isolation]=GAP:pipewire_binary_missing");
            eprintln!("SKIP: pipewire binary is missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            println!("TEST_RESULT[two_instances_isolation]=GAP:wireplumber_missing");
            eprintln!("SKIP: wireplumber binary is missing");
            return;
        }
        Err(e) => panic!("failed to start private pipewire: {e:?}"),
    };

    let _daemon_lock = common::TEST_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let stderr_a = dir.join("inst-a-stderr.log");
    let stderr_b = dir.join("inst-b-stderr.log");
    let stderr_c = dir.join("inst-c-stderr.log");
    println!(
        "pw_isolation env runtime={} {}",
        pw.dir().display(),
        pw_tool_summary()
    );

    let spawn_inst = |log_path: &std::path::Path, buffer_size: &str| -> ChildGuard {
        let log_file = std::fs::File::create(log_path).expect("create instance stderr log");
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nam-audio-pipe"));
        pw.apply_envs(&mut cmd);
        cmd.arg("--buffer-size")
            .arg(buffer_size)
            .current_dir(&dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(log_file));
        ChildGuard(cmd.spawn().expect("failed to spawn nam-audio-pipe"))
    };

    let wait_for_instance_nodes = |pid: u32| -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if pw_dump_json(&pw).is_some_and(|dump| instance_node_snapshots(&dump, pid).is_ok()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let mutate_props =
        |node_id: u64, owner_pid: u32, stderr_path: &std::path::Path, label: &str| {
            let mut set = std::process::Command::new("pw-cli");
            pw.apply_envs(&mut set);
            let mutation = set
                .args([
                    "s",
                    &node_id.to_string(),
                    "Props",
                    "{ volume: 0.25, mute: true }",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn pw-cli");
            assert!(mutation.success(), "pw-cli must accept mutation on {label}");

            let detect_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let log = std::fs::read_to_string(stderr_path).unwrap_or_default();
                if log.contains("External PipeWire volume/mute change detected on capture stream") {
                    break;
                }
                assert!(
                    Instant::now() < detect_deadline,
                    "{label} props_guard never reported external mutation"
                );
                std::thread::sleep(Duration::from_millis(50));
            }

            let restore_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let restored = pw_dump_json(&pw).and_then(|d| {
                    pw_owned_node(&d, "NAM-Audio-Pipe-input", owner_pid)
                        .ok()
                        .and_then(node_props_zero)
                        .map(|p| {
                            is_unity(json_as_f64(p.get("volume")))
                                && json_is_bool(p.get("mute"), false)
                        })
                });
                if restored == Some(true) {
                    break;
                }
                assert!(
                    Instant::now() < restore_deadline,
                    "{label} must restore unity unmuted Props"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        };

    let mut child_a = spawn_inst(&stderr_a, "128");
    let pid_a = child_a.0.id();
    assert!(
        wait_for_instance_nodes(pid_a),
        "instance A input/playback nodes never registered"
    );

    let mut child_b = spawn_inst(&stderr_b, "128");
    let pid_b = child_b.0.id();
    assert!(
        wait_for_instance_nodes(pid_b),
        "instance B input/playback nodes never registered"
    );
    assert_ne!(pid_a, pid_b, "instances must have distinct PIDs");

    let dump_initial = pw_dump_json(&pw).expect("pw-dump must return the PipeWire graph");
    let snapshot_a = instance_node_snapshots(&dump_initial, pid_a)
        .expect("instance A baseline input/playback snapshots");
    let snapshot_b = instance_node_snapshots(&dump_initial, pid_b)
        .expect("instance B baseline input/playback snapshots");
    for (label, snapshot) in [
        ("A input", &snapshot_a.0),
        ("A playback", &snapshot_a.1),
        ("B input", &snapshot_b.0),
        ("B playback", &snapshot_b.1),
    ] {
        assert!(
            is_unity(Some(snapshot.volume)) && !snapshot.mute,
            "{label} must start at unity volume and unmuted, got volume={} mute={}",
            snapshot.volume,
            snapshot.mute
        );
    }
    let mut node_ids = [
        snapshot_a.0.id,
        snapshot_a.1.id,
        snapshot_b.0.id,
        snapshot_b.1.id,
    ];
    node_ids.sort_unstable();
    assert!(
        node_ids.windows(2).all(|pair| pair[0] != pair[1]),
        "all four input/playback node IDs must be distinct: {node_ids:?}"
    );

    assert_ne!(
        snapshot_a.0.id, snapshot_b.0.id,
        "instance input nodes must have distinct IDs"
    );
    assert_ne!(
        snapshot_a.1.id, snapshot_b.1.id,
        "instance playback nodes must have distinct IDs"
    );

    // 1. External Props mutation on A, with B recorded before/during/after.
    mutate_props(snapshot_a.0.id, pid_a, &stderr_a, "instance A");
    let dump_during_a = pw_dump_json(&pw).expect("pw-dump during A mutation");
    assert_instance_snapshots_eq(&dump_during_a, pid_b, &snapshot_b, "B during A mutation");
    let dump_after_a_restore = pw_dump_json(&pw).expect("pw-dump after A restore");
    assert_instance_snapshots_eq(&dump_after_a_restore, pid_a, &snapshot_a, "A after restore");
    assert_instance_snapshots_eq(
        &dump_after_a_restore,
        pid_b,
        &snapshot_b,
        "B after A restore",
    );
    let log_b = std::fs::read_to_string(&stderr_b).unwrap_or_default();
    assert!(
        !log_b.contains("External PipeWire volume/mute change detected on capture stream"),
        "instance B props_guard must not react to instance A's mutation"
    );

    // 2. Error path: a third instance failing on the same daemon must not
    // perturb A or B. `--buffer-size 1` is rejected before stream creation.
    let mut child_c = spawn_inst(&stderr_c, "1");
    let pid_c = child_c.0.id();
    let error_deadline = Instant::now() + Duration::from_secs(5);
    let status_c = loop {
        match child_c.0.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                assert!(
                    Instant::now() < error_deadline,
                    "invalid instance C did not exit within 5s"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait failed for error instance C: {e}"),
        }
    };
    assert!(
        !status_c.success(),
        "invalid instance C must exit non-zero, got {status_c:?}"
    );
    let dump_after_error = pw_dump_json(&pw).expect("pw-dump after failing instance C");
    assert_instance_snapshots_eq(&dump_after_error, pid_a, &snapshot_a, "A after peer error");
    assert_instance_snapshots_eq(&dump_after_error, pid_b, &snapshot_b, "B after peer error");
    assert!(
        !dump_after_error.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| pw_node_owner_pid(&dump_after_error, item) == Some(pid_c))
        }),
        "failing instance C must not leave nodes owned by pid {pid_c}"
    );

    // 3. Timeout/unresponsive target window: freeze A, mutate B, and prove B's
    // guard still works while A's identity/Props remain untouched.
    // SAFETY: `pid_a` is the live host child tracked by this test.
    unsafe {
        libc::kill(pid_a as libc::pid_t, libc::SIGSTOP);
    }
    std::thread::sleep(Duration::from_millis(150));
    mutate_props(
        snapshot_b.0.id,
        pid_b,
        &stderr_b,
        "instance B while A frozen",
    );
    let dump_while_a_frozen = pw_dump_json(&pw).expect("pw-dump while A frozen");
    assert_instance_snapshots_eq(&dump_while_a_frozen, pid_a, &snapshot_a, "A while frozen");
    assert_instance_snapshots_eq(
        &dump_while_a_frozen,
        pid_b,
        &snapshot_b,
        "B after B restore",
    );
    // SAFETY: `pid_a` is the live host child tracked by this test.
    unsafe {
        libc::kill(pid_a as libc::pid_t, libc::SIGCONT);
    }
    std::thread::sleep(Duration::from_millis(100));

    let stop_and_check_clean = |child: &mut ChildGuard, pid: u32| {
        // SAFETY: `pid` is the live host child tracked by this test.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.0.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    assert!(
                        Instant::now() < exit_deadline,
                        "host pid {pid} did not exit on SIGTERM within 5s"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("try_wait failed for pid {pid}: {e}"),
            }
        };
        assert!(
            status.success(),
            "host pid {pid} must exit 0 on SIGTERM, got {status:?}"
        );
        let teardown_deadline = Instant::now() + Duration::from_secs(5);
        let orphan_free = loop {
            let residual = match pw_dump_json(&pw) {
                None => true,
                Some(d) => d.as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        pw_is_node(item)
                            && pw_node_name(item).is_some_and(|n| n.starts_with("NAM-Audio-Pipe"))
                            && pw_node_owner_pid(&d, item) == Some(pid)
                    })
                }),
            };
            if !residual {
                break true;
            }
            if Instant::now() >= teardown_deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            orphan_free,
            "NAM-Audio-Pipe nodes owned by pid {pid} remained after SIGTERM"
        );
    };

    // Tear down A and confirm B keeps both nodes with baseline Props.
    stop_and_check_clean(&mut child_a, pid_a);
    let dump_after_a = pw_dump_json(&pw).expect("pw-dump after stopping A");
    assert_instance_snapshots_eq(&dump_after_a, pid_b, &snapshot_b, "B after A teardown");

    // Tear down B cleanly.
    stop_and_check_clean(&mut child_b, pid_b);
    let runtime_dir = pw.dir().to_path_buf();
    let socket = pw.socket_path();
    drop(pw);
    assert!(!socket.exists(), "private socket must be cleaned up");
    assert!(
        !runtime_dir.exists(),
        "private runtime dir must be cleaned up"
    );
    println!("pw_isolation cleanup=ok");
    println!("TEST_RESULT[two_instances_isolation]=PASS");
}
