// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Versioned Criterion performance contract (`rt_gate`) for `NAM-Audio-Pipe`.
//!
//! Subcommands:
//!   `pipe_perf_gate contract --save [<contract.json>]`
//!   `pipe_perf_gate contract --check [<contract.json>]`
//!
//! Exit codes:
//!   0 — Contract satisfied (or saved).
//!   1 — Regression detected, missing/invalid contract, or incomplete suite run.
//!   2 — Invalid CLI arguments.
//!   3 — Host `hardware_class` differs from the contract (`NOT_VERIFIED`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nam_audio_pipe::receipt::build::{extract_engine_provenance, resolve_engine_identity};
use neural_amp_modeler_rs::common::diagnostics::format::timestamp;
use neural_amp_modeler_rs::math::common::SIMD_MATH;
use neural_amp_modeler_rs::testing::qa::env::EnvProbe;

#[path = "pipe_perf_gate_contract/criterion.rs"]
mod criterion;
#[path = "pipe_perf_gate_contract/schema.rs"]
mod schema;

use criterion::execute_suite_and_collect;
use schema::{
    ContractBenchmarkEntry, ContractEnvelopes, ContractProvenance, PerfContract, detect_active_isa,
    effective_hardware_class, effective_limit_us, load_and_validate_contract,
    report_engine_provenance_for_check, verify_contract_environment,
};
#[cfg(test)]
use schema::{baseline_dirty_reason, effective_hardware_class_for, format_engine_provenance_lines};

#[cfg(test)]
use neural_amp_modeler_rs::testing::qa::env::HardwareClass;

const SCHEMA_VERSION: u32 = 1;
const BENCH_SUITE: &str = "rt_gate";
const DEFAULT_LATENCY_MULT: f64 = 1.1;
const DEFAULT_LATENCY_FLOOR_US: f64 = 0.05;
const MICRO_BATCH: u64 = 64;

const CANONICAL_BENCHMARKS: &[(&str, u64)] = &[
    ("PIPE_Stage/SPA_Capture_Validate_64", MICRO_BATCH),
    ("PIPE_Stage/Bridge_Playback_Deliver_64", MICRO_BATCH),
    ("PIPE_Stage/Recording_Enqueue_Audio_64", MICRO_BATCH),
    ("PIPE_Stage/Recording_Enqueue_Silence_64", MICRO_BATCH),
    ("PIPE_Stage/SPSC_Drain_Saturated", MICRO_BATCH),
    ("PIPE_Stage/RtLogRing_Push_64", MICRO_BATCH),
    ("PIPE_Overhead/Passthrough_64", MICRO_BATCH),
    ("PIPE_Overhead/Passthrough_256", MICRO_BATCH),
    ("PIPE_Overhead/CabBypass_Crossfade_WAV_64", MICRO_BATCH),
    ("PIPE_Overhead/CabBypass_Crossfade_NAM_64", MICRO_BATCH),
    ("PIPE_Overhead/Gate_EcoSilence_Closed_64", MICRO_BATCH),
    ("PIPE_FullCycle/RealLoad_4Stage_64", MICRO_BATCH),
    ("PIPE_FullCycle/RealLoad_4Stage_256", MICRO_BATCH),
];

enum Mode {
    Check,
    Save,
}

pub(crate) fn run(args: &[String]) -> i32 {
    let mut mode: Option<Mode> = None;
    let mut contract_arg: Option<PathBuf> = None;

    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--check" => {
                if mode.is_some() {
                    eprintln!("CONTRACT: --check and --save are mutually exclusive");
                    print_usage();
                    return 2;
                }
                mode = Some(Mode::Check);
            }
            "--save" => {
                if mode.is_some() {
                    eprintln!("CONTRACT: --check and --save are mutually exclusive");
                    print_usage();
                    return 2;
                }
                mode = Some(Mode::Save);
            }
            other if other.starts_with('-') => {
                eprintln!("CONTRACT: unknown flag `{other}`");
                print_usage();
                return 2;
            }
            path => {
                if contract_arg.is_some() {
                    eprintln!("CONTRACT: unexpected extra argument `{path}`");
                    print_usage();
                    return 2;
                }
                contract_arg = Some(PathBuf::from(path));
            }
        }
    }

    let Some(mode) = mode else {
        eprintln!("CONTRACT: either --check or --save is required");
        print_usage();
        return 2;
    };

    let env_probe = EnvProbe::probe();
    let contract_path = contract_arg.unwrap_or_else(|| {
        PathBuf::from(format!(
            "docs/perf-contract_{}.json",
            effective_hardware_class(&env_probe)
        ))
    });

    match mode {
        Mode::Check => run_check(&contract_path, &env_probe),
        Mode::Save => run_save(&contract_path, &env_probe),
    }
}

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         pipe_perf_gate contract --check [<contract.json>]\n  \
         pipe_perf_gate contract --save [<contract.json>]"
    );
}

fn run_check(contract_path: &Path, env_probe: &EnvProbe) -> i32 {
    let contract = match load_and_validate_contract(contract_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("CONTRACT: status=FAIL reason={err}");
            return 1;
        }
    };

    if let Err(code) = verify_contract_environment(&contract, env_probe) {
        return code;
    }

    report_engine_provenance_for_check(&contract.provenance);

    if env_probe.frequency_governor != "performance" {
        eprintln!(
            "CONTRACT: WARN frequency_governor={} (expected performance)",
            env_probe.frequency_governor
        );
    }

    let measured = match execute_suite_and_collect() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("CONTRACT: status=FAIL reason={err}");
            return 1;
        }
    };

    compare_and_report_measurements(&contract, &measured, contract_path)
}

fn compare_and_report_measurements(
    contract: &PerfContract,
    measured: &BTreeMap<String, f64>,
    contract_path: &Path,
) -> i32 {
    let mut regressed = Vec::new();
    let mut missing = Vec::new();

    println!(
        "{:<48} {:>10} {:>10} {:>10} {:>8}",
        "Benchmark", "Base(us)", "Curr(us)", "Limit(us)", "Status"
    );
    for entry in &contract.benchmarks {
        let limit_us = effective_limit_us(
            entry.median_latency_us,
            contract.envelopes.latency_mult,
            contract.envelopes.latency_floor_us,
            entry.batch_factor,
        );
        let Some(&curr_ns) = measured.get(&entry.id) else {
            println!(
                "{:<48} {:>10.4} {:>10} {:>10.4} {:>8}",
                entry.id, entry.median_latency_us, "MISSING", limit_us, "FAIL"
            );
            missing.push(entry.id.clone());
            continue;
        };
        let curr_us = (curr_ns / 1_000.0) / (entry.batch_factor as f64);
        let status = if curr_us > limit_us {
            regressed.push((entry.id.clone(), entry.median_latency_us, curr_us, limit_us));
            "FAIL"
        } else {
            "PASS"
        };
        println!(
            "{:<48} {:>10.4} {:>10.4} {:>10.4} {:>8}",
            entry.id, entry.median_latency_us, curr_us, limit_us, status
        );
    }

    let unexpected: Vec<&String> = measured
        .keys()
        .filter(|id| !CANONICAL_BENCHMARKS.iter().any(|(c, _)| c == &id.as_str()))
        .collect();
    for id in &unexpected {
        eprintln!("CONTRACT: uncontracted Criterion result detected: {id}");
    }

    let passed = contract.benchmarks.len() - regressed.len() - missing.len();
    if regressed.is_empty() && missing.is_empty() && unexpected.is_empty() {
        println!(
            "CONTRACT: status=PASS passed={}/{} path={}",
            passed,
            contract.benchmarks.len(),
            contract_path.display()
        );
        0
    } else {
        eprintln!(
            "CONTRACT: status=FAIL passed={}/{} regressed={} missing={} unexpected={}",
            passed,
            contract.benchmarks.len(),
            regressed.len(),
            missing.len(),
            unexpected.len()
        );
        1
    }
}

fn run_save(contract_path: &Path, env_probe: &EnvProbe) -> i32 {
    if env_probe.git_dirty {
        eprintln!(
            "CONTRACT: REFUSED git_dirty=true; commit or stash the tree before --save (no contract written)"
        );
        return 2;
    }
    let engine_id = resolve_engine_identity(Path::new("."));
    if engine_id.resolved_dirty == Some(true) {
        eprintln!(
            "CONTRACT: REFUSED engine_dirty=true; commit or stash NeuralAmpModeler-rs before --save (no contract written)"
        );
        return 2;
    }
    let engine_prov =
        extract_engine_provenance(Path::new("Cargo.lock")).with_identity(engine_id.clone());
    if !engine_prov.is_pinned() {
        eprintln!(
            "CONTRACT: WARN engine_unpinned dependency_type={} pinned={:?} resolved={:?}",
            engine_prov.dependency_type, engine_prov.pinned_commit, engine_prov.resolved_commit
        );
    }
    if env_probe.frequency_governor != "performance" {
        eprintln!(
            "CONTRACT: WARN frequency_governor={} (expected performance)",
            env_probe.frequency_governor
        );
    }

    let measured = match execute_suite_and_collect() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("CONTRACT: status=FAIL reason={err}");
            return 1;
        }
    };

    let mut entries = Vec::with_capacity(CANONICAL_BENCHMARKS.len());
    for &(id, batch_factor) in CANONICAL_BENCHMARKS {
        let Some(&median_ns) = measured.get(id) else {
            eprintln!("CONTRACT: status=FAIL reason=missing_benchmark_measurement id={id}");
            return 1;
        };
        entries.push(ContractBenchmarkEntry {
            id: id.to_string(),
            batch_factor,
            median_latency_us: (median_ns / 1_000.0) / (batch_factor as f64),
        });
    }

    let contract = PerfContract {
        schema_version: SCHEMA_VERSION,
        schema_notes: format!(
            "All 13 rt_gate targets batch {MICRO_BATCH} iterations per Criterion sample (batch_factor={MICRO_BATCH}); persisted values are per-iteration median latencies in microseconds. Envelope: curr_us <= max(base_us * {DEFAULT_LATENCY_MULT}, base_us + {DEFAULT_LATENCY_FLOOR_US} / batch_factor)."
        ),
        generated_at: timestamp(),
        bench_suite: BENCH_SUITE.to_string(),
        provenance: ContractProvenance {
            git_commit: env_probe.git_commit.clone(),
            git_dirty: env_probe.git_dirty,
            effective_isa: detect_active_isa(env_probe),
            cpu_model: env_probe.cpu_model.clone(),
            rustc: env_probe.rustc_version.clone(),
            host_triple: env_probe.host_triple.clone(),
            cargo_profile: "bench".to_string(),
            hardware_class: effective_hardware_class(env_probe).to_string(),
            frequency_governor: env_probe.frequency_governor.clone(),
            engine_backend: Some(SIMD_MATH.name.to_string()),
            avx512_feature_active: Some(SIMD_MATH.is_avx512),
            engine_source: Some(engine_prov.dependency_type.clone()),
            engine_version: Some(engine_prov.version.clone()),
            engine_checksum: engine_prov.checksum.clone(),
            engine_commit: engine_prov.resolved_commit.clone(),
            engine_dirty: engine_prov.resolved_dirty,
        },
        envelopes: ContractEnvelopes {
            latency_mult: DEFAULT_LATENCY_MULT,
            latency_floor_us: DEFAULT_LATENCY_FLOOR_US,
        },
        benchmarks: entries,
    };

    if let Some(parent) = contract_path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!(
            "CONTRACT: status=FAIL reason=cannot_create_dir dir={} err={err}",
            parent.display()
        );
        return 1;
    }

    let json = match serde_json::to_string_pretty(&contract) {
        Ok(s) => format!("{s}\n"),
        Err(err) => {
            eprintln!("CONTRACT: status=FAIL reason=serialize_error err={err}");
            return 1;
        }
    };
    if let Err(err) = fs::write(contract_path, json) {
        eprintln!(
            "CONTRACT: status=FAIL reason=write_failed path={} err={err}",
            contract_path.display()
        );
        return 1;
    }

    println!(
        "CONTRACT: status=SAVED count={} hardware_class={} path={}",
        contract.benchmarks.len(),
        contract.provenance.hardware_class,
        contract_path.display()
    );
    0
}

#[cfg(test)]
#[path = "pipe_perf_gate_contract_test.rs"]
mod tests;
