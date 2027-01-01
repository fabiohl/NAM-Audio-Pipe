// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Versioned Criterion contract schema, environment compatibility checks, and engine provenance.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use nam_audio_pipe::receipt::build::{
    EngineProvenance, extract_engine_provenance, resolve_engine_identity,
};
use neural_amp_modeler_rs::math::common::SIMD_MATH;
use neural_amp_modeler_rs::testing::qa::env::{EnvProbe, HardwareClass};
use neural_amp_modeler_rs::testing::qa::verify::{
    RustcCompatibility, check_rustc_compatibility, isa_family_incompatible,
};
use serde::{Deserialize, Serialize};

use super::{BENCH_SUITE, CANONICAL_BENCHMARKS, SCHEMA_VERSION};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ContractProvenance {
    pub(super) git_commit: String,
    pub(super) git_dirty: bool,
    pub(super) effective_isa: String,
    pub(super) cpu_model: String,
    pub(super) rustc: String,
    pub(super) host_triple: String,
    pub(super) cargo_profile: String,
    pub(super) hardware_class: String,
    pub(super) frequency_governor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) engine_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) avx512_feature_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) engine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) engine_checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) engine_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) engine_dirty: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ContractEnvelopes {
    pub(super) latency_mult: f64,
    pub(super) latency_floor_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ContractBenchmarkEntry {
    pub(super) id: String,
    pub(super) batch_factor: u64,
    pub(super) median_latency_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PerfContract {
    pub(super) schema_version: u32,
    pub(super) schema_notes: String,
    pub(super) generated_at: String,
    pub(super) bench_suite: String,
    pub(super) provenance: ContractProvenance,
    pub(super) envelopes: ContractEnvelopes,
    pub(super) benchmarks: Vec<ContractBenchmarkEntry>,
}

/// Resolves the effective contract hardware class, mapping AVX-512 silicon
/// running with `avx512` disabled to `x86_avx2_c8i`.
pub(super) fn effective_hardware_class_for(
    hardware_class: HardwareClass,
    avx512_feature_active: bool,
) -> &'static str {
    if hardware_class == HardwareClass::X86Avx512Server && !avx512_feature_active {
        "x86_avx2_c8i"
    } else {
        hardware_class.as_str()
    }
}

pub(super) fn effective_hardware_class(env_probe: &EnvProbe) -> &'static str {
    effective_hardware_class_for(env_probe.hardware_class, SIMD_MATH.is_avx512)
}

/// Resolves the active engine ISA string (distinguishing host AVX-512 silicon
/// from the policy-active AVX2 engine dispatch when `avx512` is disabled).
pub(super) fn detect_active_isa(env_probe: &EnvProbe) -> String {
    if SIMD_MATH.is_avx512 {
        "AVX-512".to_string()
    } else if env_probe.effective_isa == "AVX-512" {
        "x86-64-v3 (AVX2/FMA/F16C/BMI)".to_string()
    } else {
        env_probe.effective_isa.to_string()
    }
}

pub(super) fn effective_limit_us(
    base_us: f64,
    latency_mult: f64,
    latency_floor_us: f64,
    batch_factor: u64,
) -> f64 {
    let effective_floor_us = latency_floor_us / (batch_factor.max(1) as f64);
    (base_us * latency_mult).max(base_us + effective_floor_us)
}

pub(super) fn baseline_dirty_reason(prov: &ContractProvenance) -> Option<&'static str> {
    if prov.git_dirty {
        Some("baseline_git_dirty")
    } else if prov.engine_dirty == Some(true) {
        Some("baseline_engine_dirty")
    } else {
        None
    }
}

pub(super) fn verify_contract_environment(
    contract: &PerfContract,
    env_probe: &EnvProbe,
) -> Result<(), i32> {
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

pub(super) fn format_engine_provenance_lines(
    prov: &ContractProvenance,
    engine_prov: &EngineProvenance,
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

pub(super) fn report_engine_provenance_for_check(prov: &ContractProvenance) {
    let engine_id = resolve_engine_identity(Path::new("."));
    let engine_prov = extract_engine_provenance(Path::new("Cargo.lock")).with_identity(engine_id);
    for line in format_engine_provenance_lines(prov, &engine_prov) {
        eprintln!("{line}");
    }
}

pub(super) fn load_and_validate_contract(path: &Path) -> Result<PerfContract, String> {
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
