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

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nam_audio_pipe::receipt::build::{extract_engine_provenance, resolve_engine_identity};
use neural_amp_modeler_rs::common::diagnostics::format::timestamp;
use neural_amp_modeler_rs::math::common::SIMD_MATH;
use neural_amp_modeler_rs::rt_hardening::pin_current_thread;
use neural_amp_modeler_rs::testing::qa::criterion::parse_criterion_median_ns;
use neural_amp_modeler_rs::testing::qa::env::{EnvProbe, HardwareClass};
use neural_amp_modeler_rs::testing::qa::pick_core::resolve_bench_core;
use neural_amp_modeler_rs::testing::qa::verify::{
    RustcCompatibility, check_rustc_compatibility, isa_family_incompatible,
};
use serde::{Deserialize, Serialize};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContractProvenance {
    git_commit: String,
    git_dirty: bool,
    effective_isa: String,
    cpu_model: String,
    rustc: String,
    host_triple: String,
    cargo_profile: String,
    hardware_class: String,
    frequency_governor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    avx512_feature_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_dirty: Option<bool>,
}

/// Resolves the effective contract hardware class, mapping AVX-512 silicon
/// running with `avx512` disabled to `x86_avx2_c8i`.
fn effective_hardware_class_for(
    hardware_class: HardwareClass,
    avx512_feature_active: bool,
) -> &'static str {
    if hardware_class == HardwareClass::X86Avx512Server && !avx512_feature_active {
        "x86_avx2_c8i"
    } else {
        hardware_class.as_str()
    }
}

fn effective_hardware_class(env_probe: &EnvProbe) -> &'static str {
    effective_hardware_class_for(env_probe.hardware_class, SIMD_MATH.is_avx512)
}

/// Resolves the active engine ISA string (distinguishing host AVX-512 silicon
/// from the policy-active AVX2 engine dispatch when `avx512` is disabled).
fn detect_active_isa(env_probe: &EnvProbe) -> String {
    if SIMD_MATH.is_avx512 {
        "AVX-512".to_string()
    } else if env_probe.effective_isa == "AVX-512" {
        "x86-64-v3 (AVX2/FMA/F16C/BMI)".to_string()
    } else {
        env_probe.effective_isa.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContractEnvelopes {
    latency_mult: f64,
    latency_floor_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContractBenchmarkEntry {
    id: String,
    batch_factor: u64,
    median_latency_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PerfContract {
    schema_version: u32,
    schema_notes: String,
    generated_at: String,
    bench_suite: String,
    provenance: ContractProvenance,
    envelopes: ContractEnvelopes,
    benchmarks: Vec<ContractBenchmarkEntry>,
}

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

fn effective_limit_us(
    base_us: f64,
    latency_mult: f64,
    latency_floor_us: f64,
    batch_factor: u64,
) -> f64 {
    let effective_floor_us = latency_floor_us / (batch_factor.max(1) as f64);
    (base_us * latency_mult).max(base_us + effective_floor_us)
}

fn baseline_dirty_reason(prov: &ContractProvenance) -> Option<&'static str> {
    if prov.git_dirty {
        Some("baseline_git_dirty")
    } else if prov.engine_dirty == Some(true) {
        Some("baseline_engine_dirty")
    } else {
        None
    }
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

fn verify_contract_environment(contract: &PerfContract, env_probe: &EnvProbe) -> Result<(), i32> {
    if let Some(reason) = baseline_dirty_reason(&contract.provenance) {
        eprintln!("CONTRACT: status=NOT_VERIFIED reason={reason}");
        return Err(3);
    }

    let expected_hw = effective_hardware_class(env_probe);
    if contract.provenance.hardware_class != expected_hw {
        eprintln!(
            "CONTRACT: status=NOT_VERIFIED reason=hardware_class_mismatch expected={} actual={}",
            contract.provenance.hardware_class, expected_hw
        );
        return Err(3);
    }

    if !contract.provenance.cpu_model.is_empty() && env_probe.cpu_model.is_empty() {
        eprintln!(
            "CONTRACT: status=NOT_VERIFIED reason=cpu_model_missing expected={} actual=<empty>",
            contract.provenance.cpu_model
        );
        return Err(3);
    }

    if !contract.provenance.cpu_model.is_empty()
        && !env_probe.cpu_model.is_empty()
        && contract.provenance.cpu_model != env_probe.cpu_model
    {
        eprintln!(
            "CONTRACT: status=NOT_VERIFIED reason=cpu_model_mismatch expected={} actual={}",
            contract.provenance.cpu_model, env_probe.cpu_model
        );
        return Err(3);
    }

    if let Some(expected_avx512) = contract.provenance.avx512_feature_active
        && expected_avx512 != SIMD_MATH.is_avx512
    {
        eprintln!(
            "CONTRACT: status=NOT_VERIFIED reason=avx512_feature_mismatch expected={} actual={}",
            expected_avx512, SIMD_MATH.is_avx512
        );
        return Err(3);
    }

    if let Some(expected_backend) = contract.provenance.engine_backend.as_deref() {
        if expected_backend != SIMD_MATH.name {
            eprintln!(
                "CONTRACT: status=NOT_VERIFIED reason=engine_backend_mismatch expected={} actual={}",
                expected_backend, SIMD_MATH.name
            );
            return Err(3);
        }
    } else {
        eprintln!("CONTRACT: WARN engine_backend=missing_in_baseline");
    }

    let active_isa = detect_active_isa(env_probe);
    let contract_isa = if contract.provenance.effective_isa.trim().is_empty() {
        "unknown"
    } else {
        contract.provenance.effective_isa.as_str()
    };
    if isa_family_incompatible(contract_isa, &active_isa) {
        eprintln!(
            "CONTRACT: status=NOT_VERIFIED reason=effective_isa_mismatch expected={} actual={}",
            contract_isa, active_isa
        );
        return Err(3);
    }

    if !contract.provenance.cargo_profile.trim().is_empty()
        && contract.provenance.cargo_profile.trim() != "bench"
    {
        eprintln!(
            "CONTRACT: status=NOT_VERIFIED reason=cargo_profile_mismatch expected={} actual=bench",
            contract.provenance.cargo_profile
        );
        return Err(3);
    }

    match check_rustc_compatibility(&contract.provenance.rustc, Some(&env_probe.rustc_version)) {
        RustcCompatibility::Match => {}
        RustcCompatibility::Drift { contract, report } => {
            eprintln!("CONTRACT: WARN rustc_drift expected=\"{contract}\" actual=\"{report}\"");
        }
        RustcCompatibility::MissingReport => {
            eprintln!(
                "CONTRACT: status=NOT_VERIFIED reason=rustc_missing expected=\"{}\" actual=\"{}\"",
                contract.provenance.rustc, env_probe.rustc_version
            );
            return Err(3);
        }
    }

    Ok(())
}

fn format_engine_provenance_lines(
    prov: &ContractProvenance,
    engine_prov: &nam_audio_pipe::receipt::build::EngineProvenance,
) -> Vec<String> {
    let mut lines = Vec::new();
    if engine_prov.dependency_type == "crates.io" {
        let checksum = engine_prov.checksum.as_deref().unwrap_or("missing");
        let short_sum = &checksum[..checksum.len().min(12)];
        lines.push(format!(
            "CONTRACT: engine_source=crates.io engine_version={} engine_checksum={checksum}",
            engine_prov.version
        ));
        if let Some(expected_ver) = prov.engine_version.as_deref() {
            if expected_ver != engine_prov.version {
                lines.push(format!(
                    "CONTRACT: WARN engine_version_drift expected=\"{expected_ver}\" actual=\"{}\"",
                    engine_prov.version
                ));
            }
        } else if let Some(base_commit) = prov.engine_commit.as_deref() {
            lines.push(format!(
                "CONTRACT: WARN engine_source_transition baseline_engine_commit=\"{base_commit}\" current=\"crates.io@{}:{short_sum}\"",
                engine_prov.version
            ));
        } else {
            lines.push("CONTRACT: WARN engine_version=missing_in_baseline".to_string());
        }
        if let Some(expected_sum) = prov.engine_checksum.as_deref()
            && expected_sum != checksum
        {
            lines.push(format!(
                "CONTRACT: WARN engine_checksum_drift expected=\"{expected_sum}\" actual=\"{checksum}\""
            ));
        }
        return lines;
    }

    let baseline_commit = prov.engine_commit.as_deref().unwrap_or("missing");
    let current_commit = engine_prov.resolved_commit.as_deref().unwrap_or("unknown");
    lines.push(format!(
        "CONTRACT: engine_commit={} baseline_engine_commit={} engine_dirty={:?}",
        current_commit, baseline_commit, engine_prov.resolved_dirty
    ));
    if prov.engine_commit.is_none() {
        lines.push("CONTRACT: WARN engine_commit=missing_in_baseline".to_string());
    } else if baseline_commit != current_commit {
        lines.push(format!(
            "CONTRACT: WARN engine_commit_drift expected=\"{baseline_commit}\" actual=\"{current_commit}\""
        ));
    }
    if engine_prov.resolved_dirty == Some(true) {
        lines.push(
            "CONTRACT: WARN engine_dirty=true (results reflect uncommitted engine changes)"
                .to_string(),
        );
    }
    if !engine_prov.is_pinned() {
        lines.push(format!(
            "CONTRACT: WARN engine_unpinned dependency_type={} pinned={:?} resolved={:?}",
            engine_prov.dependency_type, engine_prov.pinned_commit, engine_prov.resolved_commit
        ));
    }
    lines
}

fn report_engine_provenance_for_check(prov: &ContractProvenance) {
    let engine_id = resolve_engine_identity(Path::new("."));
    let engine_prov = extract_engine_provenance(Path::new("Cargo.lock")).with_identity(engine_id);
    for line in format_engine_provenance_lines(prov, &engine_prov) {
        eprintln!("{line}");
    }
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

fn load_and_validate_contract(path: &Path) -> Result<PerfContract, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("missing_contract path={} err={err}", path.display()))?;
    let contract: PerfContract = serde_json::from_str(&raw)
        .map_err(|err| format!("malformed_contract path={} err={err}", path.display()))?;

    if contract.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported_schema_version expected={SCHEMA_VERSION} actual={}",
            contract.schema_version
        ));
    }
    if contract.bench_suite != BENCH_SUITE {
        return Err(format!(
            "wrong_bench_suite expected={BENCH_SUITE} actual={}",
            contract.bench_suite
        ));
    }
    if !contract.envelopes.latency_mult.is_finite()
        || contract.envelopes.latency_mult < 1.0
        || !contract.envelopes.latency_floor_us.is_finite()
        || contract.envelopes.latency_floor_us < 0.0
    {
        return Err("invalid_envelopes".to_string());
    }

    let mut seen = BTreeSet::new();
    for entry in &contract.benchmarks {
        if entry.batch_factor == 0
            || !entry.median_latency_us.is_finite()
            || entry.median_latency_us <= 0.0
        {
            return Err(format!("invalid_entry id={}", entry.id));
        }
        if !seen.insert(entry.id.as_str()) {
            return Err(format!("duplicate_entry id={}", entry.id));
        }
    }

    let expected: BTreeSet<&str> = CANONICAL_BENCHMARKS.iter().map(|&(id, _)| id).collect();
    if seen != expected {
        return Err(format!(
            "contract_coverage_mismatch expected_count={} actual_count={}",
            expected.len(),
            seen.len()
        ));
    }

    Ok(contract)
}

fn execute_suite_and_collect() -> Result<BTreeMap<String, f64>, String> {
    let bench_exe = prebuild_bench_executable()?;
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target"));
    let criterion_dir = env::var_os("CRITERION_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| target_dir.join("criterion"));

    clear_stale_new_dirs(&criterion_dir)?;

    let explicit = env::var("NAM_BENCH_CORE").ok();
    match resolve_bench_core(explicit.as_deref(), None) {
        Some(core) => match pin_current_thread(Some(core as usize)) {
            Ok(()) => println!("CONTRACT: bench_core=cpu{core}"),
            Err(err) => eprintln!("CONTRACT: WARN affinity_failed cpu={core} err={err:?}"),
        },
        None => eprintln!("CONTRACT: WARN bench_core=unpinned"),
    }

    let status = Command::new(&bench_exe)
        .arg("--bench")
        .stdin(Stdio::null())
        .status()
        .map_err(|err| format!("spawn_bench_failed exe={} err={err}", bench_exe.display()))?;
    if !status.success() {
        return Err(format!("bench_execution_failed status={status}"));
    }

    collect_criterion_medians_ns(&criterion_dir)
}

fn prebuild_bench_executable() -> Result<PathBuf, String> {
    let output = Command::new("cargo")
        .args([
            "bench",
            "--locked",
            "--features",
            "testing",
            "--bench",
            BENCH_SUITE,
            "--no-run",
            "--message-format=json",
        ])
        .stderr(Stdio::inherit())
        .output()
        .map_err(|err| format!("cargo_bench_no_run_spawn_failed err={err}"))?;

    if !output.status.success() {
        return Err(format!(
            "cargo_bench_no_run_failed status={}",
            output.status
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut executable: Option<PathBuf> = None;
    for line in stdout.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
            continue;
        }
        let Some(target) = value.get("target") else {
            continue;
        };
        if target.get("name").and_then(|v| v.as_str()) != Some(BENCH_SUITE) {
            continue;
        }
        let is_bench = target
            .get("kind")
            .and_then(|v| v.as_array())
            .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("bench")));
        if !is_bench {
            continue;
        }
        if let Some(exe) = value.get("executable").and_then(|v| v.as_str()) {
            executable = Some(PathBuf::from(exe));
        }
    }

    executable.ok_or_else(|| format!("bench_executable_not_found target={BENCH_SUITE}"))
}

fn clear_stale_new_dirs(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|err| format!("read_criterion_dir_failed dir={} err={err}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("new") {
                fs::remove_dir_all(&path).map_err(|err| {
                    format!("remove_stale_new_failed path={} err={err}", path.display())
                })?;
            } else {
                clear_stale_new_dirs(&path)?;
            }
        }
    }
    Ok(())
}

fn collect_criterion_medians_ns(criterion_dir: &Path) -> Result<BTreeMap<String, f64>, String> {
    let mut results = BTreeMap::new();
    walk_criterion_new_dirs(criterion_dir, &mut results)?;
    Ok(results)
}

fn walk_criterion_new_dirs(dir: &Path, out: &mut BTreeMap<String, f64>) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|err| format!("read_criterion_dir_failed dir={} err={err}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()) == Some("new") {
            let bench_meta = path.join("benchmark.json");
            let estimates = path.join("estimates.json");
            if bench_meta.is_file() && estimates.is_file() {
                let meta_str = fs::read_to_string(&bench_meta).map_err(|err| {
                    format!(
                        "read_benchmark_json_failed path={} err={err}",
                        bench_meta.display()
                    )
                })?;
                let meta_val: serde_json::Value =
                    serde_json::from_str(&meta_str).map_err(|err| {
                        format!(
                            "parse_benchmark_json_failed path={} err={err}",
                            bench_meta.display()
                        )
                    })?;
                let full_id = meta_val
                    .get("full_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("missing_full_id path={}", bench_meta.display()))?;
                let est_str = fs::read_to_string(&estimates).map_err(|err| {
                    format!(
                        "read_estimates_json_failed path={} err={err}",
                        estimates.display()
                    )
                })?;
                let median_ns = parse_criterion_median_ns(&est_str, &estimates.to_string_lossy())
                    .map_err(|err| err.to_string())?;
                out.insert(full_id.to_string(), median_ns);
            }
        } else {
            walk_criterion_new_dirs(&path, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "pipe_perf_gate_contract_test.rs"]
mod tests;
