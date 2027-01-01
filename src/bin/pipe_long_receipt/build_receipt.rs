// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Build receipt creation and status query subcommands (`build-receipt`, `build-status`).

use std::env;
use std::fs;
use std::path::Path;
use std::process::exit;

use nam_audio_pipe::receipt::build::{
    BuildArtifacts, BuildOptimizations, BuildProvenance, BuildReceipt, PackageInfo,
    extract_engine_provenance, hash_file, parse_pgo_workload_receipt, resolve_engine_identity,
    validate_ab_opt_ceremony_receipt_with_engine,
};
use neural_amp_modeler_rs::testing::receipt::now_iso8601;

use super::{
    DEFAULT_ARTIFACT, DEFAULT_BUILD_RECEIPT, die_usage, parse_flags, required, write_file,
};

fn flag_or(flags: &std::collections::HashMap<String, String>, name: &str, default: &str) -> String {
    flags
        .get(name)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn resolve_bolt_proof(
    bolt_proof_flag: Option<String>,
    ceremony_receipt: Option<&str>,
    bolt_status: &str,
    git_commit: &str,
    cargo_lock_sha256: &str,
    expected_engine_commit: Option<&str>,
    gaps: &mut Vec<String>,
) -> String {
    if let Some(flag_proof) = bolt_proof_flag {
        return flag_proof;
    }
    if let Some(path) = ceremony_receipt {
        return match validate_ab_opt_ceremony_receipt_with_engine(
            path,
            Some(git_commit),
            Some(cargo_lock_sha256),
            expected_engine_commit,
        ) {
            Ok((proof_id, _, _, verdict)) => {
                if verdict == "UNOPTIMIZED" {
                    "fallback_plain".to_string()
                } else if verdict == "PGO-ONLY" || bolt_status == "not_proven" {
                    "fallback_pgo_only".to_string()
                } else {
                    proof_id
                }
            }
            Err(e) => {
                if bolt_status == "applied" {
                    gaps.push("bolt_proof_unverified".to_string());
                }
                format!("unverified:{}", e.reason_code())
            }
        };
    }
    if bolt_status == "not_proven" {
        return "fallback_pgo_only".to_string();
    }
    if bolt_status == "applied" {
        gaps.push("bolt_proof_unverified".to_string());
    }
    "skipped".to_string()
}

fn record_build_gaps(
    gaps: &mut Vec<String>,
    pgo_applied: bool,
    bolt_applied: bool,
    bolt_status: &str,
    bolt_proof: &str,
    codegen_status: &str,
    engine_pinned: bool,
) {
    let clean_bolt_fallback = bolt_proof == "fallback_plain" || bolt_proof == "fallback_pgo_only";
    if !pgo_applied && bolt_proof != "fallback_plain" {
        gaps.push("pgo_not_applied".to_string());
    }
    if bolt_status == "not_proven" && !clean_bolt_fallback {
        gaps.push("bolt_not_proven".to_string());
    } else if !bolt_applied && !clean_bolt_fallback {
        gaps.push("bolt_not_applied".to_string());
    }
    if codegen_status != "pass" {
        gaps.push(format!("codegen_gate_{codegen_status}"));
    }
    if !engine_pinned {
        gaps.push("engine_unpinned".to_string());
    }
    gaps.sort();
    gaps.dedup();
}

pub(super) fn cmd_build_receipt(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("build-receipt", &e),
    };
    let out = flag_or(&flags, "out", DEFAULT_BUILD_RECEIPT);
    let artifact_path = flag_or(&flags, "artifact", DEFAULT_ARTIFACT);
    let package_name = flag_or(&flags, "package-name", "nam-audio-pipe");
    let package_version = flag_or(&flags, "package-version", "1.0.0");
    let git_commit = flag_or(&flags, "git-commit", "unknown");
    let git_branch = flag_or(&flags, "git-branch", "unknown");
    let git_dirty = flags
        .get("git-dirty")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let cargo_lock = flag_or(&flags, "cargo-lock", "Cargo.lock");
    let rustc_version = flag_or(&flags, "rustc-version", "unknown");
    let rustflags = flags.get("rustflags").cloned().unwrap_or_default();
    let pgo_status = flag_or(&flags, "pgo-status", "skipped");
    let bolt_status = flag_or(&flags, "bolt-status", "skipped");
    let bolt_version = flags.get("bolt-version").cloned();
    let bolt_profile = flags.get("bolt-profile").cloned();
    let ceremony_receipt = flags.get("ceremony-receipt").cloned();
    let pgo_workload_receipt = flags.get("pgo-workload-receipt").cloned();
    let codegen_status = flag_or(&flags, "codegen-status", "unavailable");
    let tarball_path = flags.get("tarball-path").cloned();
    let flatpak_path = flags.get("flatpak-path").cloned();
    let installed_path = flags.get("installed-path").cloned();
    let strict = flags.contains_key("strict");
    let run_id = flags
        .get("run-id")
        .cloned()
        .or_else(|| env::var("NAM_RUN_ID").ok());

    let mut gaps: Vec<String> = super::split_list(flags.get("gaps"));

    let artifact = Path::new(&artifact_path);
    if !artifact.exists() {
        eprintln!("build-receipt: artifact not found: {artifact_path}");
        exit(1);
    }
    let artifact_sha256 = match hash_file(artifact) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("build-receipt: failed to hash artifact {artifact_path}: {e}");
            exit(1);
        }
    };

    let cargo_lock_path = Path::new(&cargo_lock);
    let cargo_lock_sha256 = hash_file(cargo_lock_path).unwrap_or_else(|_| "absent".to_string());
    let project_root = cargo_lock_path.parent().unwrap_or(Path::new("."));
    let engine_provenance = extract_engine_provenance(cargo_lock_path)
        .with_identity(resolve_engine_identity(project_root));

    let hash_opt = |opt: &Option<String>| opt.as_ref().and_then(|p| hash_file(Path::new(p)).ok());
    let tarball_sha256 = hash_opt(&tarball_path);
    let flatpak_sha256 = hash_opt(&flatpak_path);
    let installed_sha256 = hash_opt(&installed_path);

    let expected_engine_commit = (engine_provenance.dependency_type != "crates.io")
        .then_some(engine_provenance.resolved_commit.as_deref())
        .flatten();
    let bolt_proof = resolve_bolt_proof(
        flags.get("bolt-proof").cloned(),
        ceremony_receipt.as_deref(),
        &bolt_status,
        &git_commit,
        &cargo_lock_sha256,
        expected_engine_commit,
        &mut gaps,
    );

    let bolt_profile_sha256 = hash_opt(&bolt_profile);
    let pgo_workload = pgo_workload_receipt
        .as_deref()
        .and_then(parse_pgo_workload_receipt);

    let pgo_applied = pgo_status == "applied";
    let bolt_applied = bolt_status == "applied";
    record_build_gaps(
        &mut gaps,
        pgo_applied,
        bolt_applied,
        &bolt_status,
        &bolt_proof,
        &codegen_status,
        engine_provenance.is_pinned(),
    );

    let (status, fatal_strict_gaps) = compute_build_status(&gaps, &bolt_proof, strict);

    let receipt = BuildReceipt {
        schema_version: "1.0.0".to_string(),
        timestamp_utc: now_iso8601(),
        status: status.clone(),
        strict_mode: strict,
        gaps,
        package: PackageInfo {
            name: package_name,
            version: package_version,
        },
        provenance: BuildProvenance {
            git_commit,
            git_branch,
            git_dirty,
            cargo_lock_sha256,
            rustc_version,
            rustflags,
            run_id,
        },
        engine_provenance,
        optimizations: BuildOptimizations {
            pgo_applied,
            bolt_applied,
            bolt_proof,
            bolt_profile_sha256,
            bolt_version,
            codegen_status,
        },
        pgo_workload,
        artifacts: BuildArtifacts {
            artifact_path,
            artifact_sha256: artifact_sha256.clone(),
            tarball_path,
            tarball_sha256,
            flatpak_path,
            flatpak_sha256,
            installed_path,
            installed_sha256,
        },
    };

    let json = match serde_json::to_string_pretty(&receipt) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("build-receipt: failed to serialize json: {e}");
            exit(1);
        }
    };
    if let Err(e) = write_file(&out, &json) {
        eprintln!("build-receipt: failed to write {out}: {e}");
        exit(1);
    }
    if status == "FAILED" {
        eprintln!(
            "BUILD_RECEIPT: FAIL log={out} gaps={}",
            fatal_strict_gaps.join(",")
        );
        exit(1);
    }
    println!("BUILD_RECEIPT: {status} log={out} sha256={artifact_sha256}");
    exit(0);
}

pub(super) fn cmd_engine_check(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("engine-check", &e),
    };
    let cargo_lock = flags
        .get("cargo-lock")
        .cloned()
        .unwrap_or_else(|| "Cargo.lock".to_string());
    let strict = flags.contains_key("strict");
    let cargo_lock_path = Path::new(&cargo_lock);
    let project_root = cargo_lock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let ep = extract_engine_provenance(cargo_lock_path)
        .with_identity(resolve_engine_identity(project_root));
    if ep.is_pinned() {
        println!(
            "ENGINE_PINNED: dependency_type={} commit={}",
            ep.dependency_type,
            ep.resolved_commit.as_deref().unwrap_or(&ep.version)
        );
        exit(0);
    }
    eprintln!(
        "ENGINE_UNPINNED: dependency_type={} pinned={:?} resolved={:?} dirty={:?}",
        ep.dependency_type, ep.pinned_commit, ep.resolved_commit, ep.resolved_dirty
    );
    if strict {
        exit(1);
    }
    exit(0);
}

pub(super) fn cmd_build_status(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("build-status", &e),
    };
    let receipt_path_str = match required(&flags, "receipt") {
        Ok(v) => v.clone(),
        Err(e) => die_usage("build-status", &e),
    };
    let receipt_path = Path::new(&receipt_path_str);
    if !receipt_path.exists() {
        eprintln!("build-status: receipt file not found: {receipt_path_str}");
        exit(1);
    }
    let content = match fs::read_to_string(receipt_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("build-status: failed to read {receipt_path_str}: {e}");
            exit(1);
        }
    };
    let receipt: BuildReceipt = match serde_json::from_str(&content) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("build-status: invalid build receipt schema: {e}");
            exit(1);
        }
    };

    let expected_run_id = flags
        .get("run-id")
        .cloned()
        .or_else(|| env::var("NAM_RUN_ID").ok())
        .filter(|s| !s.is_empty());

    if let Some(expected) = expected_run_id {
        match &receipt.provenance.run_id {
            Some(rid) if rid == &expected => {}
            Some(rid) => {
                eprintln!("build-status: run_id mismatch: receipt={rid} != expected={expected}");
                exit(1);
            }
            None => {
                eprintln!("build-status: receipt missing run_id, expected={expected}");
                exit(1);
            }
        }
    }

    println!("BUILD_STATUS: {}", receipt.status);
    if let Some(rid) = &receipt.provenance.run_id {
        println!("BUILD_RUN_ID: {rid}");
    }
    let (_, non_fallback_gaps) = compute_build_status(
        &receipt.gaps,
        &receipt.optimizations.bolt_proof,
        receipt.strict_mode,
    );
    for gap in &receipt.gaps {
        if non_fallback_gaps.contains(gap) {
            println!("GAP: {gap}");
        } else {
            println!("FALLBACK_GAP: {gap}");
        }
    }
    exit(0);
}

pub(super) fn compute_build_status(
    gaps: &[String],
    bolt_proof: &str,
    strict: bool,
) -> (String, Vec<String>) {
    let fatal_strict_gaps: Vec<String> = gaps
        .iter()
        .filter(|g| {
            if bolt_proof == "fallback_plain" {
                g.as_str() != "bolt_not_proven"
                    && g.as_str() != "pgo_not_applied"
                    && g.as_str() != "bolt_not_applied"
            } else if bolt_proof == "fallback_pgo_only" {
                g.as_str() != "bolt_not_proven" && g.as_str() != "bolt_not_applied"
            } else {
                true
            }
        })
        .cloned()
        .collect();

    let status = if !fatal_strict_gaps.is_empty() && strict {
        "FAILED".to_string()
    } else if !gaps.is_empty() {
        "PASS_WITH_GAPS".to_string()
    } else {
        "PASSED".to_string()
    };

    (status, fatal_strict_gaps)
}
