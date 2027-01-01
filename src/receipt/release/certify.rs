// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::receipt::LONG_ROSTER;
use crate::receipt::build::{
    BuildArtifacts, BuildOptimizations, BuildProvenance, BuildReceipt, EngineProvenance,
    PackageInfo, PgoWorkloadInfo, hash_file,
};
use crate::receipt::jsonl::verify_long_jsonl_strict;
use neural_amp_modeler_rs::testing::receipt::now_iso8601;

use super::audit::{summarize_long_audit, verify_declared_artifact, verify_text_strict_evidence};
use super::model::{
    ArtifactConsistency, ReleaseArtifacts, ReleaseLongAudit, ReleaseReceipt,
    verify_receipt_artifact,
};

type ReleasePayload = (
    PackageInfo,
    BuildProvenance,
    EngineProvenance,
    BuildOptimizations,
    Option<PgoWorkloadInfo>,
    ReleaseArtifacts,
);

/// Reconciles the canonical artifact, the build receipt and the long audit.
pub fn evaluate_certification(
    artifact_path: &Path,
    build_receipt_path: &Path,
    long_receipt_path: &Path,
    text_receipt_path: &Path,
    strict_requested: bool,
) -> ReleaseReceipt {
    let mut fails = Vec::new();
    let mut gaps = Vec::new();
    let mut reasons = Vec::new();

    let (actual_sha, art_exists) = if artifact_path.exists() {
        match hash_file(artifact_path) {
            Ok(h) => (h, true),
            Err(e) => {
                fails.push("artifact_hash_failed".to_string());
                reasons.push(format!("failed to compute artifact SHA-256: {e}"));
                ("unknown".to_string(), true)
            }
        }
    } else {
        fails.push("artifact_missing".to_string());
        reasons.push(format!("artifact not found: {}", artifact_path.display()));
        ("absent".to_string(), false)
    };

    let build_receipt = validate_build_receipt(
        build_receipt_path,
        &actual_sha,
        art_exists,
        &mut fails,
        &mut gaps,
        &mut reasons,
    );

    let expected_run_id = build_receipt
        .as_ref()
        .and_then(|receipt| receipt.provenance.run_id.as_deref())
        .filter(|id| !id.is_empty());
    if build_receipt.is_some() && expected_run_id.is_none() {
        fails.push("build_run_id_missing".to_string());
        reasons.push(
            "build receipt provenance is missing run_id required for cross-receipt reconciliation"
                .to_string(),
        );
    }
    let (consistency, mut long_audit) = validate_long_audit(
        long_receipt_path,
        artifact_path,
        expected_run_id,
        &mut fails,
        &mut gaps,
        &mut reasons,
    );

    verify_text_strict_evidence(
        text_receipt_path,
        long_receipt_path,
        expected_run_id,
        &mut long_audit,
        &mut fails,
        &mut reasons,
    );

    fails.sort();
    fails.dedup();
    gaps.sort();
    gaps.dedup();
    reasons.sort();
    reasons.dedup();

    let status = if fails.is_empty() && gaps.is_empty() {
        "CERTIFIED".to_string()
    } else {
        "REJECTED".to_string()
    };

    let (package, provenance, engine_provenance, optimizations, pgo_workload, artifacts) =
        resolve_release_payload(build_receipt, artifact_path, actual_sha, &consistency);
    let verdict = derive_verdict(&optimizations);

    ReleaseReceipt {
        schema_version: "1.0.0".to_string(),
        timestamp_utc: now_iso8601(),
        status,
        strict_mode: strict_requested,
        fails,
        gaps,
        reasons,
        package,
        provenance,
        engine_provenance,
        optimizations,
        pgo_workload,
        artifacts,
        long_audit,
        verdict,
    }
}

fn validate_build_receipt(
    build_receipt_path: &Path,
    actual_sha: &str,
    art_exists: bool,
    fails: &mut Vec<String>,
    gaps: &mut Vec<String>,
    reasons: &mut Vec<String>,
) -> Option<BuildReceipt> {
    if !build_receipt_path.exists() {
        fails.push("build_receipt_missing".to_string());
        reasons.push(format!(
            "build receipt not found: {}",
            build_receipt_path.display()
        ));
        return None;
    }

    let receipt = match fs::read_to_string(build_receipt_path)
        .map_err(|e| e.to_string())
        .and_then(|c| serde_json::from_str::<BuildReceipt>(&c).map_err(|e| e.to_string()))
    {
        Ok(receipt) => receipt,
        Err(e) => {
            fails.push("build_receipt_invalid_schema".to_string());
            reasons.push(format!("build receipt schema validation failed: {e}"));
            return None;
        }
    };

    if art_exists && receipt.artifacts.artifact_sha256 != actual_sha {
        fails.push("artifact_sha_mismatch_build".to_string());
        reasons.push(format!(
            "artifact SHA-256 mismatch: disk ({actual_sha}) != build receipt ({})",
            receipt.artifacts.artifact_sha256
        ));
    }
    if !receipt.strict_mode {
        fails.push("build_not_strict".to_string());
        reasons.push("build receipt strict_mode is false".to_string());
    }
    let is_proven_pgo_only = receipt.optimizations.pgo_applied
        && !receipt.optimizations.bolt_applied
        && receipt.optimizations.bolt_proof == "fallback_pgo_only";
    let is_proven_plain_only = !receipt.optimizations.pgo_applied
        && !receipt.optimizations.bolt_applied
        && receipt.optimizations.bolt_proof == "fallback_plain";

    let valid_status = receipt.status == "PASSED"
        || ((is_proven_pgo_only || is_proven_plain_only) && receipt.status == "PASS_WITH_GAPS");

    if !valid_status {
        fails.push("build_status_not_passed".to_string());
        reasons.push(format!(
            "build receipt status is '{}', expected 'PASSED'",
            receipt.status
        ));
    }
    if !receipt.engine_provenance.is_pinned() {
        fails.push("build_engine_unpinned".to_string());
        reasons.push(format!(
            "engine provenance is not pinned: dependency_type='{}' resolved_commit={:?} pinned_commit={:?} resolved_dirty={:?}",
            receipt.engine_provenance.dependency_type,
            receipt.engine_provenance.resolved_commit,
            receipt.engine_provenance.pinned_commit,
            receipt.engine_provenance.resolved_dirty
        ));
    }
    if receipt.provenance.git_dirty {
        fails.push("build_worktree_dirty".to_string());
        reasons.push(
            "build receipt provenance records git_dirty=true; a certified release must come from a clean worktree"
                .to_string(),
        );
    }
    verify_declared_artifact(
        "tarball",
        &receipt.artifacts.tarball_path,
        &receipt.artifacts.tarball_sha256,
        fails,
        reasons,
    );
    verify_declared_artifact(
        "flatpak",
        &receipt.artifacts.flatpak_path,
        &receipt.artifacts.flatpak_sha256,
        fails,
        reasons,
    );
    verify_declared_artifact(
        "installed",
        &receipt.artifacts.installed_path,
        &receipt.artifacts.installed_sha256,
        fails,
        reasons,
    );
    for gap in &receipt.gaps {
        if (gap == "bolt_not_proven" || gap == "bolt_not_applied")
            && (is_proven_pgo_only || is_proven_plain_only)
        {
            continue;
        }
        if gap == "pgo_not_applied" && is_proven_plain_only {
            continue;
        }
        gaps.push(format!("build:{gap}"));
        reasons.push(format!("build receipt declares gap: '{gap}'"));
    }
    if receipt.optimizations.bolt_applied && receipt.optimizations.bolt_proof == "fallback_pgo_only"
    {
        fails.push("build_verdict_mismatch".to_string());
        reasons.push(
            "build receipt has bolt_applied=true but bolt_proof=fallback_pgo_only".to_string(),
        );
    }
    if (receipt.optimizations.pgo_applied || receipt.optimizations.bolt_applied)
        && receipt.optimizations.bolt_proof == "fallback_plain"
    {
        fails.push("build_verdict_mismatch".to_string());
        reasons.push(
            "build receipt has pgo_applied/bolt_applied=true but bolt_proof=fallback_plain"
                .to_string(),
        );
    }
    if !receipt.optimizations.pgo_applied && !is_proven_plain_only {
        fails.push("unoptimized_verdict".to_string());
        reasons.push(
            "build receipt optimizations reflect unoptimized verdict (pgo_applied=false)"
                .to_string(),
        );
    }
    Some(receipt)
}

fn validate_long_audit(
    long_receipt_path: &Path,
    artifact_path: &Path,
    expected_run_id: Option<&str>,
    fails: &mut Vec<String>,
    gaps: &mut Vec<String>,
    reasons: &mut Vec<String>,
) -> (ArtifactConsistency, ReleaseLongAudit) {
    let mut consistency = ArtifactConsistency::Absent {
        reason: format!(
            "long audit receipt not found: {}",
            long_receipt_path.display()
        ),
    };
    let mut long_audit = ReleaseLongAudit {
        receipt_path: long_receipt_path.display().to_string(),
        status: "UNKNOWN".to_string(),
        tests_executed: 0,
        duration_ms: 0,
        phases: Vec::new(),
        strict_evidence: "missing".to_string(),
    };

    if !long_receipt_path.exists() {
        fails.push("long_receipt_missing".to_string());
        reasons.push(format!(
            "long audit receipt not found: {}",
            long_receipt_path.display()
        ));
        return (consistency, long_audit);
    }

    consistency = verify_receipt_artifact(long_receipt_path, artifact_path);
    if let Some(problem) = consistency.problem() {
        fails.push(format!("long_artifact_{}", consistency.as_str()));
        reasons.push(format!(
            "long audit artifact provenance {}: {problem}",
            consistency.as_str()
        ));
    }
    if let Err(e) = verify_long_jsonl_strict(long_receipt_path) {
        fails.push("long_receipt_not_strict_passed".to_string());
        reasons.push(format!("long audit strict verification failed: {e}"));
    }
    match fs::read_to_string(long_receipt_path) {
        Ok(content) => {
            long_audit = summarize_long_audit(&content, expected_run_id, fails, gaps, reasons);
            long_audit.receipt_path = long_receipt_path.display().to_string();
            let seen: BTreeSet<&str> = long_audit
                .phases
                .iter()
                .map(|p| p.phase_id.as_str())
                .collect();
            for required in LONG_ROSTER {
                if !seen.contains(required) {
                    fails.push(format!("long_phase_{required}_missing"));
                    reasons.push(format!(
                        "canonical phase '{required}' is missing from long audit receipt"
                    ));
                }
            }
        }
        Err(e) => {
            fails.push("long_receipt_read_failed".to_string());
            reasons.push(format!("failed to read long audit receipt: {e}"));
        }
    }

    (consistency, long_audit)
}

fn resolve_release_payload(
    build_receipt: Option<BuildReceipt>,
    artifact_path: &Path,
    actual_sha: String,
    consistency: &ArtifactConsistency,
) -> ReleasePayload {
    if let Some(receipt) = build_receipt {
        let BuildArtifacts {
            artifact_path: built_path,
            artifact_sha256,
            tarball_path,
            tarball_sha256,
            flatpak_path,
            flatpak_sha256,
            installed_path,
            installed_sha256,
        } = receipt.artifacts;
        (
            receipt.package,
            receipt.provenance,
            receipt.engine_provenance,
            receipt.optimizations,
            receipt.pgo_workload,
            ReleaseArtifacts {
                artifact_path: built_path,
                artifact_sha256,
                artifact_consistency: consistency.as_str().to_string(),
                tarball_path,
                tarball_sha256,
                flatpak_path,
                flatpak_sha256,
                installed_path,
                installed_sha256,
            },
        )
    } else {
        (
            PackageInfo {
                name: "nam-audio-pipe".to_string(),
                version: "unknown".to_string(),
            },
            BuildProvenance {
                git_commit: "unknown".to_string(),
                git_branch: "unknown".to_string(),
                git_dirty: true,
                cargo_lock_sha256: "unknown".to_string(),
                rustc_version: "unknown".to_string(),
                rustflags: String::new(),
                run_id: None,
            },
            EngineProvenance {
                dependency_type: "unknown".to_string(),
                version: "unknown".to_string(),
                checksum: None,
                resolved_commit: None,
                resolved_dirty: None,
                pinned_commit: None,
            },
            BuildOptimizations {
                pgo_applied: false,
                bolt_applied: false,
                bolt_proof: "none".to_string(),
                bolt_profile_sha256: None,
                bolt_version: None,
                codegen_status: "none".to_string(),
            },
            None,
            ReleaseArtifacts {
                artifact_path: artifact_path.display().to_string(),
                artifact_sha256: actual_sha,
                artifact_consistency: consistency.as_str().to_string(),
                tarball_path: None,
                tarball_sha256: None,
                flatpak_path: None,
                flatpak_sha256: None,
                installed_path: None,
                installed_sha256: None,
            },
        )
    }
}

fn derive_verdict(optimizations: &BuildOptimizations) -> Option<String> {
    if optimizations.bolt_applied {
        Some("PGO+BOLT".to_string())
    } else if optimizations.pgo_applied && optimizations.bolt_proof == "fallback_pgo_only" {
        Some("PGO-ONLY".to_string())
    } else if !optimizations.pgo_applied
        && !optimizations.bolt_applied
        && optimizations.bolt_proof == "fallback_plain"
    {
        Some("PLAIN-ONLY".to_string())
    } else {
        None
    }
}

/// Re-checks a `CERTIFIED` release receipt against the bytes about to be installed.
/// Returns the verified artifact SHA-256, or every reconciliation problem found.
pub fn verify_release_receipt(
    release_path: &Path,
    artifact_path: &Path,
) -> Result<String, Vec<String>> {
    let receipt: ReleaseReceipt = fs::read_to_string(release_path)
        .map_err(|e| e.to_string())
        .and_then(|c| serde_json::from_str(&c).map_err(|e| e.to_string()))
        .map_err(|e| {
            vec![format!(
                "release receipt {} unreadable or invalid: {e}",
                release_path.display()
            )]
        })?;
    let actual = hash_file(artifact_path).map_err(|e| {
        vec![format!(
            "cannot hash artifact {}: {e}",
            artifact_path.display()
        )]
    })?;

    let mut problems = Vec::new();
    if receipt.status != "CERTIFIED" {
        problems.push(format!(
            "release receipt status is '{}', expected 'CERTIFIED'",
            receipt.status
        ));
    }
    if !receipt.fails.is_empty() || !receipt.gaps.is_empty() {
        problems.push("release receipt declares fails or gaps".to_string());
    }
    if receipt.artifacts.artifact_consistency != "match" {
        problems.push(format!(
            "release receipt artifact consistency is '{}', expected 'match'",
            receipt.artifacts.artifact_consistency
        ));
    }
    if actual != receipt.artifacts.artifact_sha256 {
        problems.push(format!(
            "artifact SHA-256 {actual} differs from release receipt {}",
            receipt.artifacts.artifact_sha256
        ));
    }
    match verify_receipt_artifact(Path::new(&receipt.long_audit.receipt_path), artifact_path) {
        ArtifactConsistency::Match { declared } if declared == actual => {}
        other => problems.push(format!(
            "long audit artifact provenance {}: {}",
            other.as_str(),
            other
                .problem()
                .unwrap_or_else(|| "declared SHA differs from artifact".to_string())
        )),
    }
    if let Err(e) = verify_long_jsonl_strict(Path::new(&receipt.long_audit.receipt_path)) {
        problems.push(format!("long audit strict verification failed: {e}"));
    }
    let run_reconciled = match (
        receipt.provenance.run_id.as_deref(),
        fs::read_to_string(&receipt.long_audit.receipt_path),
    ) {
        (Some(expected), Ok(content)) if !expected.is_empty() => {
            let mut count = 0usize;
            let mut ok = true;
            let mut seen_ids = BTreeSet::new();
            for line in content.lines().map(str::trim).filter(|l| !l.is_empty()) {
                count += 1;
                match serde_json::from_str::<serde_json::Value>(line) {
                    Ok(v) => {
                        let pid = v.get("phase_id").and_then(|p| p.as_str()).unwrap_or("");
                        if pid.is_empty() || !seen_ids.insert(pid.to_string()) {
                            ok = false;
                            break;
                        }
                        if v.get("run_id").and_then(|r| r.as_str()) != Some(expected) {
                            ok = false;
                            break;
                        }
                    }
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            ok && count > 0 && LONG_ROSTER.iter().all(|req| seen_ids.contains(*req))
        }
        _ => false,
    };
    if !run_reconciled {
        problems.push(
            "long audit run_id or roster does not reconcile with the release receipt".to_string(),
        );
    }

    let mut fails = Vec::new();
    verify_declared_artifact(
        "tarball",
        &receipt.artifacts.tarball_path,
        &receipt.artifacts.tarball_sha256,
        &mut fails,
        &mut problems,
    );
    verify_declared_artifact(
        "flatpak",
        &receipt.artifacts.flatpak_path,
        &receipt.artifacts.flatpak_sha256,
        &mut fails,
        &mut problems,
    );

    if problems.is_empty() {
        Ok(actual)
    } else {
        Err(problems)
    }
}

/// Flatpak bundle path declared by a release receipt; `None` when no bundle was packaged.
pub fn declared_flatpak_path(release_path: &Path) -> Result<Option<String>, String> {
    let content = fs::read_to_string(release_path).map_err(|e| e.to_string())?;
    let receipt: ReleaseReceipt = serde_json::from_str(&content).map_err(|e| e.to_string())?;
    Ok(receipt.artifacts.flatpak_path)
}
