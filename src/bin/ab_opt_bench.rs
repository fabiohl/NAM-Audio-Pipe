// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

#![cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    allow(
        dead_code,
        unused_imports,
        reason = "benchmark harness uses architecture-specific counters on x86_64 and aarch64"
    )
)]

//! A/B optimization benchmark — measures the DSP hot-path envelope of the
//! **current binary** so `plain → PGO → PGO+BOLT` builds can be compared.
//!
//! # What it measures
//!
//! Runs a deterministic, fixed workload (the same cell configuration across
//! every measured binary) through the **four production stages of
//! `NAM-Audio-Pipe`** in a tight loop and retains, per run:
//!
//! * **Full Pipe cycle:** capture SPA validation
//!   (`resolve_capture_chunk_window` + `handle_spa_pair_fail_closed`) →
//!   `RtSwapHarness::run_callback` (the real
//!   `run_capture_dsp_pipeline` with `ParamSmoother`s, gate, CabSim and
//!   oversampling) → recording pool enqueue (`send_recording_audio`) →
//!   `DspBridge` playback delivery (`deliver_playback_pair_fail_closed`), at
//!   the production quantum (256 frames). The retired block-wise
//!   `capture_dsp_pipeline` and the bare `capture_dsp_pipeline_streaming`
//!   shortcut are never measured.
//! * **Per-block cycles** (serialized `RDTSC`) — min/mean/p50/p99/p999/max in
//!   cycles and nanoseconds. The **p99 and max** are the tail latency the
//!   promotion rule is judged on.
//! * **PMU counters** (via `perf_event_open`, when the kernel/paranoid level
//!   permits): `cycles`, `instructions`, **iTLB misses** and **I-cache
//!   misses**, accumulated over the whole measured window. Typed
//!   availability: an unsupported/permission-denied event is recorded as
//!   `"unavailable"` with the cause — never silently zero.
//!
//! The harness itself is compiled three ways by
//! [`utils/ab-opt-ceremony.sh`](../utils/ab-opt-ceremony.sh) (plain, PGO,
//! PGO+BOLT) and each emits a per-variant receipt; the ceremony compares them
//! and declares whether BOLT **proves** a gain over PGO (rollback:
//! PGO-ONLY is the explicit fallback when BOLT does not).
//!
//! # Running
//!
//! ```sh
//! cargo run --features testing --release --bin ab_opt_bench \
//!   -- --variant plain --runs 3 --blocks 20000
//! ```
//!
//! Receipt: `target/logs/ab-opt-receipt-<variant>.json` (+ `.txt`).
//!
//! > **Dev-environment caveat:** micro-benchmarks on a
//! > shared host are noisy. The harness truncates a warmup prefix of every run
//! > and pins to the optimal CPU (best-effort); the promotion rule still
//! > requires a reproducible gain across all runs before BOLT is announced.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use nam_audio_pipe::testing::bench::{
    Stats, counter_freq_hz, cycles_to_ns, cycles_to_ns_f64, pin_thread,
};
use nam_audio_pipe::testing::json::{JsonValue, kv, obj};

#[path = "ab_opt_bench/cli.rs"]
mod cli;
#[path = "ab_opt_bench/pmu.rs"]
mod pmu;
#[path = "ab_opt_bench/runner.rs"]
mod runner;

use cli::{TopoFilter, parse_args};
use pmu::PmcSet;
use runner::{CellCfg, run_measured};

const IR_FILENAME: &str = "cabsim_ir_pgo.wav";
const DEFAULT_RECEIPT_JSON: &str = "target/logs/ab-opt-receipt.json";

const DEFAULT_RATE: u32 = 48_000;
/// Production capture quantum (PipeWire default in NAM-Audio-Pipe): the
/// bench must measure the same block size the audio thread runs at — a 64-frame
/// quantum reports a different cost envelope than the deployed 256-frame one.
const DEFAULT_QUANTUM: usize = 256;
const DEFAULT_OS: &str = "Off";
const DEFAULT_BLOCKS: u64 = 20_000;
const DEFAULT_WARMUP: u64 = 2_000;
const DEFAULT_RUNS: usize = 3;

const TOPOLOGY_WAVENET_A1: &str = "wavenet_a1";
const TOPOLOGY_WAVENET_A2: &str = "wavenet_a2";
const TOPOLOGY_LSTM: &str = "lstm";
const MODE_OFF: &str = "Off";
const MODE_2X: &str = "2x";
const MODE_4X: &str = "4x";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Topology {
    WavenetA1,
    WavenetA2,
    Lstm,
}

impl Topology {
    fn label(self) -> &'static str {
        match self {
            Self::WavenetA1 => TOPOLOGY_WAVENET_A1,
            Self::WavenetA2 => TOPOLOGY_WAVENET_A2,
            Self::Lstm => TOPOLOGY_LSTM,
        }
    }
}

/// Resolves the mandatory A1/A2/LSTM fixture set (same fail-closed resolution
/// as the PGO workload).
fn resolve_models() -> Vec<(PathBuf, Topology)> {
    let search_dirs = {
        let mut dirs = Vec::new();
        if let Ok(dir) = std::env::var("NAM_FIXTURES_DIR") {
            dirs.push(PathBuf::from(dir));
        }
        dirs.push(PathBuf::from("tests/fixtures/models"));
        dirs
    };
    let mut resolved: Vec<(PathBuf, Topology)> = Vec::new();
    for (name, topo) in [
        ("wavenet_a1_standard.nam", Topology::WavenetA1),
        ("a2_example.nam", Topology::WavenetA2),
        ("lstm.nam", Topology::Lstm),
    ] {
        let mut found = false;
        for dir in &search_dirs {
            let path = dir.join(name);
            if path.is_file() {
                resolved.push((path, topo));
                found = true;
                break;
            }
        }
        if !found {
            eprintln!("ab_opt_bench: FATAL: mandatory fixture {name} not found in {search_dirs:?}");
            std::process::exit(1);
        }
    }
    resolved
}

fn resolve_ir_path() -> PathBuf {
    for dir in [
        std::env::var("NAM_FIXTURES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::new()),
        PathBuf::from("tests/fixtures/models"),
    ] {
        if dir.is_dir() {
            let path = dir.join(IR_FILENAME);
            if path.is_file() {
                return path;
            }
        }
    }
    eprintln!("ab_opt_bench: FATAL: mandatory CabSim IR fixture {IR_FILENAME} not found.");
    std::process::exit(1);
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
struct RunRecordInput<'a> {
    variant: &'a str,
    topo: Topology,
    run_idx: usize,
    blocks: u64,
    total_frames: u64,
    stats: &'a Stats,
    freq_hz: u64,
    counts: &'a BTreeMap<&'static str, u64>,
    avail: Vec<(String, Option<String>)>,
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn build_run_record(input: RunRecordInput<'_>) -> JsonValue {
    let RunRecordInput {
        variant,
        topo,
        run_idx,
        blocks,
        total_frames,
        stats: st,
        freq_hz,
        counts,
        avail,
    } = input;
    let to_ns = |c: u64| cycles_to_ns(c, freq_hz);
    let mut run_obj = vec![
        kv("event", JsonValue::Str("run".into())),
        kv("variant", JsonValue::Str(variant.to_owned())),
        kv("topology", JsonValue::Str(topo.label().into())),
        kv("run", JsonValue::Int(run_idx as u64 + 1)),
        kv("blocks", JsonValue::Int(blocks)),
        kv("frames_processed", JsonValue::Int(total_frames)),
        kv(
            "cycles",
            obj(vec![
                kv("min", JsonValue::Int(st.min)),
                kv("mean", JsonValue::Num(st.mean)),
                kv("p50", JsonValue::Int(st.p50)),
                kv("p99", JsonValue::Int(st.p99)),
                kv("p999", JsonValue::Int(st.p999)),
                kv("max", JsonValue::Int(st.max)),
            ]),
        ),
        kv(
            "tail_latency_ns",
            obj(vec![
                kv("p99", JsonValue::Int(to_ns(st.p99))),
                kv("p999", JsonValue::Int(to_ns(st.p999))),
                kv("max", JsonValue::Int(to_ns(st.max))),
                kv("mean", JsonValue::Num(cycles_to_ns_f64(st.mean, freq_hz))),
            ]),
        ),
        kv(
            "pmu",
            obj(vec![
                kv(
                    "cycles",
                    JsonValue::Int(counts.get("cycles").copied().unwrap_or(0)),
                ),
                kv(
                    "instructions",
                    JsonValue::Int(counts.get("instructions").copied().unwrap_or(0)),
                ),
                kv(
                    "itlb_misses",
                    JsonValue::Int(counts.get("itlb_misses").copied().unwrap_or(0)),
                ),
                kv(
                    "icache_misses",
                    JsonValue::Int(counts.get("icache_misses").copied().unwrap_or(0)),
                ),
            ]),
        ),
    ];

    run_obj.push(kv(
        "pmu_availability",
        obj(avail
            .into_iter()
            .map(|(name, reason)| {
                kv(
                    &name,
                    if let Some(r) = reason {
                        JsonValue::Str(format!("unavailable: {r}"))
                    } else {
                        JsonValue::Str("ok".into())
                    },
                )
            })
            .collect()),
    ));
    obj(run_obj)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn main() -> ExitCode {
    neural_amp_modeler_rs::dsp::pipeline::DISABLE_GATE
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let cfg = parse_args();
    if let Err(e) = pin_thread(cfg.cpu) {
        eprintln!("ab_opt_bench: FATAL: {e}");
        return ExitCode::FAILURE;
    }
    let freq_hz = counter_freq_hz();
    let freq = freq_hz / 1_000_000;
    let models = resolve_models();
    let ir_path = resolve_ir_path();

    let scope: Vec<&(PathBuf, Topology)> = models
        .iter()
        .filter(|(_, t)| match cfg.topology {
            TopoFilter::All => true,
            TopoFilter::A1 => *t == Topology::WavenetA1,
            TopoFilter::A2 => *t == Topology::WavenetA2,
            TopoFilter::Lstm => *t == Topology::Lstm,
        })
        .collect();
    if scope.is_empty() {
        eprintln!("ab_opt_bench: FATAL: no topology in scope");
        return ExitCode::FAILURE;
    }

    eprintln!(
        "NAM A/B opt bench — variant={} runs={} blocks={} quantum={} rate={} os={} cabsim={} freq={:.3} GHz",
        cfg.variant,
        cfg.runs,
        cfg.blocks,
        cfg.quantum,
        cfg.rate,
        cfg.os,
        if cfg.cabsim_ir { "ir" } else { "bypass" },
        freq as f64 / 1000.0
    );
    if let Some(c) = cfg.cpu {
        eprintln!("  cpu = {c}");
    }

    let mut pmcs = PmcSet::open();
    let mut jsonl_lines: Vec<JsonValue> = Vec::new();
    let mut txt = String::new();
    txt.push_str(&format!(
        "NAM-Audio-Pipe A/B optimization bench\n\
         =====================================\n\
         variant={} runs={} blocks={} quantum={} rate={} os={} cabsim={}\n",
        cfg.variant,
        cfg.runs,
        cfg.blocks,
        cfg.quantum,
        cfg.rate,
        cfg.os,
        if cfg.cabsim_ir { "ir" } else { "bypass" }
    ));

    let cell_cfg = CellCfg {
        rate: cfg.rate,
        quantum: cfg.quantum,
        os: cfg.os,
        cabsim_ir: cfg.cabsim_ir,
    };

    for (path, topo) in &scope {
        for run in 0..cfg.runs {
            pmcs.reset();
            // Single-instance warmup and measurement: warmup runs on the same instance
            // without latency recording or PMU counting. When warmup completes, PMU counters
            // are enabled and measured blocks are recorded on the primed pipeline.
            let (cycles, total_frames) = run_measured(
                path,
                &cell_cfg,
                cfg.warmup,
                cfg.blocks,
                &ir_path,
                Some(&mut pmcs),
            );
            let counts = pmcs.counts();
            let st = Stats::of(cycles);
            let to_ns = |c: u64| cycles_to_ns(c, freq_hz);

            jsonl_lines.push(build_run_record(RunRecordInput {
                variant: &cfg.variant,
                topo: *topo,
                run_idx: run,
                blocks: cfg.blocks,
                total_frames,
                stats: &st,
                freq_hz,
                counts: &counts,
                avail: pmcs.availability(),
            }));

            txt.push_str(&format!(
                "  run {} {}: p99={} cyc ({} ns), max={} cyc ({} ns), mean={:.0} cyc | cycles={} instr={} itlb={} icache={}\n",
                topo.label(),
                run + 1,
                st.p99,
                to_ns(st.p99),
                st.max,
                to_ns(st.max),
                st.mean,
                counts.get("cycles").copied().unwrap_or(0),
                counts.get("instructions").copied().unwrap_or(0),
                counts.get("itlb_misses").copied().unwrap_or(0),
                counts.get("icache_misses").copied().unwrap_or(0),
            ));
        }
    }

    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut header = vec![
        kv("event", JsonValue::Str("header".into())),
        kv("suite", JsonValue::Str("ab-opt".into())),
        kv("variant", JsonValue::Str(cfg.variant.clone())),
        kv("runs", JsonValue::Int(cfg.runs as u64)),
        kv("blocks", JsonValue::Int(cfg.blocks)),
        kv("rate_hz", JsonValue::Int(cfg.rate as u64)),
        kv("quantum", JsonValue::Int(cfg.quantum as u64)),
        kv("oversample", JsonValue::Str(cfg.os.into())),
        kv(
            "cabsim",
            JsonValue::Str(if cfg.cabsim_ir { "ir" } else { "bypass" }.into()),
        ),
        kv(
            "tsc_ghz",
            JsonValue::Str(format!("{:.3}", freq as f64 / 1000.0)),
        ),
        kv("ts", JsonValue::Int(started)),
    ];
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid") {
        header.push(kv("perf_event_paranoid", JsonValue::Str(s.trim().into())));
    }
    if let Ok(s) = std::fs::read_to_string("/proc/loadavg") {
        header.push(kv("loadavg", JsonValue::Str(s.trim().into())));
    }

    let mut jsonl = String::new();
    jsonl.push_str(&obj(header).to_json_string());
    jsonl.push('\n');
    for line in &jsonl_lines {
        jsonl.push_str(&line.to_json_string());
        jsonl.push('\n');
    }

    if let Some(dir) = cfg.receipt_json.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&cfg.receipt_json, &jsonl) {
        eprintln!(
            "error: cannot write receipt {}: {e}",
            cfg.receipt_json.display()
        );
        return ExitCode::FAILURE;
    }
    let txt_path = cfg.receipt_json.with_extension("txt");
    let _ = std::fs::write(&txt_path, &txt);
    eprintln!("receipt: {}", cfg.receipt_json.display());
    eprintln!("verdict retained for the ceremony comparison (plain → PGO → PGO+BOLT)");
    ExitCode::SUCCESS
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn main() -> ExitCode {
    eprintln!(
        "GAP: ab_opt_bench is supported only on x86_64 and aarch64 (cycle counter and PMU unavailable on this architecture)"
    );
    println!("GAP ab_opt_bench_unsupported_arch");
    ExitCode::from(10u8)
}
