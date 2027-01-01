// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![allow(
    dead_code,
    reason = "shared integration test helper items are each consumed by a subset of test binaries"
)]

//! Shared helpers for NAM-Audio-Pipe integration test binaries.
//!
//! Single source of truth for the PipeWire daemon probe so
//! `pw_integration` and `recording` can never drift apart —
//! probe-consistency guarantees depend on exactly one
//! definition of "daemon reachable".
//!
//! Also the single source of truth for the recording worker handshake
//! helpers, the temporary-capture-directory factory, the `SHUTDOWN` guard and
//! the per-binary test mutex — `tests/recording.rs` and
//! `tests/recording_fault_injection.rs` must never drift apart on the
//! `RecordingInit`/`RecordingStatus::Active` contract.
//!
//! The `swap` submodule holds deterministic model builders and synthetic
//! signal factories shared by the swap-stress and extended-soak harnesses;
//! the `proc` submodule holds the `/proc` telemetry readers shared by
//! the accelerated-soak and real-endurance harnesses.

pub mod pmu;
pub mod private_pw;
pub mod proc;
pub mod rt_env;
pub mod swap;
pub mod temp_dir;
pub mod wav_ir;

use nam_audio_pipe::recording::transport::RecordingReceiver;
use nam_audio_pipe::recording::{
    RecordingInit, RecordingStatus, SharedRecordingStatus, spawn_recording_worker,
    wait_for_recording_init,
};
use nam_audio_pipe::standalone::rt_setup::affinity::{CpuSelectionReason, CpuSelectionReceipt};
use neural_amp_modeler_rs::common::spsc::SHUTDOWN;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Deterministic CPU selection receipt for integration tests: core 0 with a
/// one-element housekeeping set, no topology scan. Only used to satisfy the
/// [`PipewireHostConfig`] contract — integration harnesses never rely on the
/// affinity telemetry.
pub fn deterministic_cpu_receipt() -> CpuSelectionReceipt {
    CpuSelectionReceipt {
        selected_cpu: 0,
        is_dedicated: false,
        package_id: None,
        core_id: None,
        smt_siblings: vec![0],
        is_isolated: false,
        is_nohz_full: false,
        reason: CpuSelectionReason::ConservativeHeuristic {
            cpu: 0,
            capacity: 1024,
            irq_count: 0,
            explanation: "deterministic integration harness receipt",
        },
        housekeeping_cpus: vec![0],
        topology: Vec::new(),
    }
}

/// Probes for a reachable PipeWire daemon via `pw-cli info 0`.
///
/// `true` only when the command succeeds — the same check
/// the long suite uses to gate the live PipeWire phase.
pub fn probe_pipewire_daemon() -> bool {
    std::process::Command::new("pw-cli")
        .args(["info", "0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Waits until the PipeWire daemon is reachable (`pw-cli info 0`), polling
/// every 200 ms until `timeout`.
pub fn wait_for_pipewire_daemon(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if probe_pipewire_daemon() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    false
}

/// Waits until the PipeWire graph is fully functional again.
///
/// `true` once the daemon is reachable (`pw-cli info 0`) AND at least one
/// `Audio/Sink` node is registered in the graph — the sink the host's playback
/// stream binds to. After a full daemon teardown (the disruptive opt-in
/// bounce tests) the daemon may come back before the graph re-registers the
/// hardware sink; a test starting against a settling graph would observe
/// `no target node available`. Polls every 200 ms until `timeout`.
pub fn wait_for_audio_graph(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if !probe_pipewire_daemon() {
            std::thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        if graph_has_media_class("Audio/Sink") {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    false
}

/// Whether the PipeWire graph currently contains a node with the given
/// `media.class` (via `pw-dump`).
fn graph_has_media_class(media_class: &str) -> bool {
    let Ok(out) = std::process::Command::new("pw-dump")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.contains(&format!("\"media.class\": \"{media_class}\""))
}

/// Helper that checks whether a node from `pw-dump` represents the NAM-Audio-Pipe
/// capture sink node, optionally matching a specific `application.process.id`.
pub fn parse_nam_sink_in_dump(dump_bytes: &[u8], target_pid: Option<u32>) -> bool {
    if let Ok(serde_json::Value::Array(items)) =
        serde_json::from_slice::<serde_json::Value>(dump_bytes)
    {
        for item in &items {
            let is_node =
                item.get("type").and_then(|t| t.as_str()) == Some("PipeWire:Interface:Node");
            let props = item.get("info").and_then(|i| i.get("props"));
            let name = props
                .and_then(|p| p.get("node.name"))
                .and_then(|n| n.as_str());

            if is_node && name == Some("NAM-Audio-Pipe-input") {
                if let Some(expected_pid) = target_pid {
                    let pid_match = props
                        .and_then(|p| p.get("application.process.id"))
                        .and_then(|p| {
                            p.as_u64()
                                .map(|v| v as u32)
                                .or_else(|| p.as_str().and_then(|s| s.parse::<u32>().ok()))
                        });
                    if pid_match == Some(expected_pid) {
                        return true;
                    }
                } else {
                    return true;
                }
            }
        }
    }
    // Fallback when target_pid is None and JSON parse was unavailable:
    if target_pid.is_none() {
        let text = String::from_utf8_lossy(dump_bytes);
        text.contains("\"node.name\": \"NAM-Audio-Pipe-input\"")
    } else {
        false
    }
}

/// Whether the NAM-Audio-Pipe capture sink node is currently registered in the
/// graph — i.e. the host reconnected and its fresh `Audio/Sink` is live.
pub fn graph_has_nam_sink() -> bool {
    graph_has_nam_sink_matching(None)
}

/// Whether the NAM-Audio-Pipe capture sink node belonging to `target_pid` is
/// currently registered in the graph.
pub fn graph_has_nam_sink_pid(target_pid: u32) -> bool {
    graph_has_nam_sink_matching(Some(target_pid))
}

/// Matches NAM-Audio-Pipe capture sink node in live `pw-dump`, optionally matching
/// a specific target PID (`application.process.id`).
pub fn graph_has_nam_sink_matching(target_pid: Option<u32>) -> bool {
    let Ok(out) = std::process::Command::new("pw-dump")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    parse_nam_sink_in_dump(&out.stdout, target_pid)
}

/// Waits until the NAM-Audio-Pipe capture sink node is registered in the
/// graph (the host reconnected after a daemon bounce).
pub fn wait_for_nam_sink(timeout: std::time::Duration) -> bool {
    wait_for_nam_sink_matching(timeout, None)
}

/// Waits until the NAM-Audio-Pipe capture sink node belonging to `pid` is
/// registered in the graph.
pub fn wait_for_nam_sink_pid(timeout: std::time::Duration, pid: u32) -> bool {
    wait_for_nam_sink_matching(timeout, Some(pid))
}

/// Waits until the NAM-Audio-Pipe capture sink node matching `target_pid`
/// is registered in the graph.
pub fn wait_for_nam_sink_matching(timeout: std::time::Duration, target_pid: Option<u32>) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if graph_has_nam_sink_matching(target_pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

/// Writes a `seconds`-long silent stereo WAV (48 kHz, s16) at `path`.
///
/// The daemon-bounce acceptance plays it into the NAM capture sink so the
/// graph deterministically schedules the capture node — a silent stream still
/// produces real quantums (`last_n_samples` advances) without any audible
/// tone reaching the hardware.
///
/// ⚠️ WARNING: these helpers rely on the noise gate remaining CLOSED to keep the graph
/// scheduled without opening the DSP path. If any future test reuses them under `--gate off`,
/// the structural behavior changes (the "silence" would be processed as an active signal).
/// Do not use with the gate disabled (`cli::GateConfig::Off`).
pub fn generate_silent_wav(path: &Path, seconds: u32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create silent wav");
    for _ in 0..seconds * spec.sample_rate {
        for _ in 0..spec.channels {
            writer.write_sample(0i16).expect("write silent sample");
        }
    }
    writer.finalize().expect("finalize silent wav");
}

/// Whether `pw-play` (PipeWire's CLI media player) is available.
pub fn pw_play_available() -> bool {
    std::process::Command::new("pw-play")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether `pw-record` (PipeWire's CLI recorder) is available.
pub fn pw_record_available() -> bool {
    std::process::Command::new("pw-record")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn apply_pw_dir(cmd: &mut std::process::Command, runtime_dir: Option<&Path>) {
    cmd.env("LC_ALL", "C");
    if let Some(dir) = runtime_dir {
        cmd.env("PIPEWIRE_RUNTIME_DIR", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("PIPEWIRE_REMOTE", "pipewire-0");
    }
}

/// Polls `pw-link <direction_flag>` until `needle` appears in the port listing.
pub fn wait_for_pw_port_in_dir(
    runtime_dir: Option<&Path>,
    direction_flag: &str,
    needle: &str,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        let mut cmd = std::process::Command::new("pw-link");
        apply_pw_dir(&mut cmd, runtime_dir);
        if let Ok(out) = cmd.arg(direction_flag).output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains(needle)
        {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

/// Links two PipeWire ports with `pw-link` in the specified (or current) runtime dir.
pub fn pw_link_ports_in_dir(
    runtime_dir: Option<&Path>,
    src_port: &str,
    dst_port: &str,
) -> Result<(), String> {
    let mut cmd = std::process::Command::new("pw-link");
    apply_pw_dir(&mut cmd, runtime_dir);
    let out = cmd
        .args([src_port, dst_port])
        .output()
        .map_err(|e| format!("failed to spawn pw-link {src_port} -> {dst_port}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("File exists") {
        return Ok(());
    }
    Err(format!(
        "pw-link {src_port} -> {dst_port} failed ({:?}): {}",
        out.status,
        stderr.trim()
    ))
}

/// Links stereo `NAM-Audio-Pipe-playback` outputs into `Private-Null-Sink`.
pub fn link_nam_playback_to_null_in_dir(
    runtime_dir: Option<&Path>,
    timeout: std::time::Duration,
) -> bool {
    if !wait_for_pw_port_in_dir(
        runtime_dir,
        "-o",
        "NAM-Audio-Pipe-playback:output_FL",
        timeout,
    ) || !wait_for_pw_port_in_dir(runtime_dir, "-i", "Private-Null-Sink:playback_FL", timeout)
    {
        return false;
    }
    pw_link_ports_in_dir(
        runtime_dir,
        "NAM-Audio-Pipe-playback:output_FL",
        "Private-Null-Sink:playback_FL",
    )
    .is_ok()
        && pw_link_ports_in_dir(
            runtime_dir,
            "NAM-Audio-Pipe-playback:output_FR",
            "Private-Null-Sink:playback_FR",
        )
        .is_ok()
}

/// Links `Private-Null-Sink` monitors into `NAM-Audio-Pipe-input`.
pub fn link_null_monitor_to_nam_input_in_dir(
    runtime_dir: Option<&Path>,
    timeout: std::time::Duration,
) -> bool {
    if !wait_for_pw_port_in_dir(runtime_dir, "-o", "Private-Null-Sink:monitor_FL", timeout)
        || !wait_for_pw_port_in_dir(
            runtime_dir,
            "-i",
            "NAM-Audio-Pipe-input:playback_FL",
            timeout,
        )
    {
        return false;
    }
    pw_link_ports_in_dir(
        runtime_dir,
        "Private-Null-Sink:monitor_FL",
        "NAM-Audio-Pipe-input:playback_FL",
    )
    .is_ok()
        && pw_link_ports_in_dir(
            runtime_dir,
            "Private-Null-Sink:monitor_FR",
            "NAM-Audio-Pipe-input:playback_FR",
        )
        .is_ok()
}

/// Links a stereo tone source node's outputs to `NAM-Audio-Pipe-input` and routes playback to `Private-Null-Sink`.
pub fn link_tone_and_playback_in_current_env(
    tone_node: &str,
    timeout: std::time::Duration,
) -> bool {
    link_tone_to_target_in_dir(None, tone_node, "NAM-Audio-Pipe-input", timeout)
        && link_nam_playback_to_null_in_dir(None, timeout)
}

/// Links stereo output ports of `src_node` to stereo playback ports of `dst_node`.
pub fn link_tone_to_target_in_dir(
    runtime_dir: Option<&Path>,
    src_node: &str,
    dst_node: &str,
    timeout: std::time::Duration,
) -> bool {
    let src_fl = format!("{src_node}:output_FL");
    let src_fr = format!("{src_node}:output_FR");
    let dst_fl = format!("{dst_node}:playback_FL");
    let dst_fr = format!("{dst_node}:playback_FR");
    if !wait_for_pw_port_in_dir(runtime_dir, "-o", &src_fl, timeout)
        || !wait_for_pw_port_in_dir(runtime_dir, "-i", &dst_fl, timeout)
    {
        return false;
    }
    pw_link_ports_in_dir(runtime_dir, &src_fl, &dst_fl).is_ok()
        && pw_link_ports_in_dir(runtime_dir, &src_fr, &dst_fr).is_ok()
}

/// Initializes the `NamLogger` backend once per test binary (best-effort).
///
/// The opt-in daemon-bounce tests spawn the real `run_pipewire_host` and need
/// its off-RT `log::*` output to be diagnosable; without a backend the host's
/// reconnect warnings/errors are silently discarded. `NamLogger::init` is a
/// global one-shot, so repeated calls (multiple tests in one binary) simply
/// no-op.
pub fn init_test_logger() {
    use neural_amp_modeler_rs::common::diagnostics::logger::{LoggerConfig, NamLogger};
    let level_filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|v| v.parse::<log::LevelFilter>().ok())
        .unwrap_or(log::LevelFilter::Info);
    let _ = NamLogger::init(LoggerConfig::new(level_filter).with_stderr(true));
}

/// Serializes tests that touch the shared filesystem, the process-wide
/// `SHUTDOWN` flag or a process-wide rlimit. Compiled per integration binary,
/// so each binary gets its own mutex instance.
pub static TEST_MUTEX: Mutex<()> = Mutex::new(());

/// Monotonic per-process sequence for temporary capture directories.
///
/// Keeps every `temp_dir()` call unique even within the same process, and is
/// paired with a plain `create_dir` (i.e. `mkdir(2)`) so a pre-existing entry
/// — directory, file or attacker-placed symlink (CWE-377/379) — is never
/// followed or reused; the factory simply moves to the next name.
static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Creates a fresh, exclusive temporary directory for capture files.
///
/// `mkdir(2)` fails with `EEXIST` when the name is already taken (including by
/// a symlink), so a pre-created `/tmp/nam-audio-pipe-test-<pid>-<seq>` entry can never
/// redirect the test's writes — the caller retries on the next sequence value.
pub fn temp_dir() -> PathBuf {
    loop {
        let dir = std::env::temp_dir().join(format!(
            "nam-audio-pipe-test-{}-{:x}",
            std::process::id(),
            TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("failed to create temp dir {}: {e}", dir.display()),
        }
    }
}

/// RAII guard that removes the temp directory on drop (even on panic).
pub struct DirGuard(PathBuf);

impl DirGuard {
    pub fn new(dir: PathBuf) -> Self {
        Self(dir)
    }
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// RAII guard restoring the previous process-global `SHUTDOWN` value.
///
/// Gives every test a clean slate (`false`) on construction and restores the
/// value observed before the test on drop — the single definition of "what
/// `SHUTDOWN` means after a test" shared by all integration binaries.
pub struct ShutdownGuard(bool);

impl ShutdownGuard {
    pub fn new() -> Self {
        Self(SHUTDOWN.swap(false, Ordering::AcqRel))
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        SHUTDOWN.store(self.0, Ordering::Release);
    }
}

/// Builds a `RecordingInit` bound to `dir` plus the handshake receiver, the
/// observable status and the RT failure flag, so a test can drive the worker's
/// startup handshake and assert on its outcome.
pub fn recording_init_for(
    dir: &Path,
) -> (
    RecordingInit,
    tokio::sync::oneshot::Receiver<anyhow::Result<PathBuf>>,
    SharedRecordingStatus,
    Arc<AtomicBool>,
) {
    let status: SharedRecordingStatus = Arc::new(Mutex::new(RecordingStatus::Starting));
    let failed_flag = Arc::new(AtomicBool::new(false));
    let (init_tx, init_rx) = tokio::sync::oneshot::channel();
    let init = RecordingInit::new(
        status.clone(),
        init_tx,
        Arc::clone(&failed_flag),
        dir.to_path_buf(),
    );
    (init, init_rx, status, failed_flag)
}

/// Spawns a recording worker for `receiver`, waits for the startup handshake
/// and returns the join handle plus the observable handles.
pub fn spawn_ready_worker(
    receiver: RecordingReceiver,
    dir: &Path,
) -> (
    std::thread::JoinHandle<anyhow::Result<()>>,
    SharedRecordingStatus,
    Arc<AtomicBool>,
) {
    let (init, init_rx, status, failed_flag) = recording_init_for(dir);
    let handle =
        spawn_recording_worker(receiver, init, Vec::new()).expect("spawn recording worker");
    let ready_dir = wait_for_recording_init(init_rx, std::time::Duration::from_secs(5))
        .expect("recording worker must confirm readiness via the startup handshake");
    assert_eq!(
        ready_dir.as_path(),
        dir,
        "handshake must confirm the configured output directory"
    );
    match &*status.lock().unwrap() {
        RecordingStatus::Active { path, .. } => assert!(
            path.as_path() == dir || path.parent() == Some(dir),
            "status must be Active with path in configured output dir, got {path:?}"
        ),
        other => panic!("status must be Active after the handshake, got {other:?}"),
    }
    (handle, status, failed_flag)
}
