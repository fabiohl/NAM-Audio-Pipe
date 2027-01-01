// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::path::Path;

use crate::receipt::build::hash_file;
use crate::receipt::long::verify_release_certification_file;

use super::model::{
    ARTIFACT_EXERCISED_KEY, ARTIFACT_SHA256_KEY, ReleaseLongAudit, ReleaseLongPhaseSummary,
};

pub(super) fn summarize_long_audit(
    content: &str,
    expected_run_id: Option<&str>,
    fails: &mut Vec<String>,
    gaps: &mut Vec<String>,
    reasons: &mut Vec<String>,
) -> ReleaseLongAudit {
    let mut phases = Vec::new();
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut status = "UNKNOWN".to_string();
    let mut tests_executed = 0u64;
    let mut duration_ms = 0u64;
    for (idx, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                fails.push(format!("long_receipt_line_{}_invalid", idx + 1));
                reasons.push(format!("long audit line {} invalid JSON: {e}", idx + 1));
                continue;
            }
        };
        let phase_id = value
            .get("phase_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let phase_status = value
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let phase_tests = value
            .get("tests_executed")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let phase_duration = value
            .get("duration_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let mut phase_gaps = Vec::new();
        if let Some(array) = value.get("gaps").and_then(|v| v.as_array()) {
            for gap in array {
                if let Some(gap) = gap.as_str().filter(|g| !g.is_empty()) {
                    phase_gaps.push(gap.to_string());
                    gaps.push(format!("{phase_id}:{gap}"));
                    reasons.push(format!(
                        "long audit phase '{phase_id}' declares gap: '{gap}'"
                    ));
                }
            }
        }
        if !phase_id.is_empty() && !seen_ids.insert(phase_id.clone()) {
            fails.push(format!("long_phase_{phase_id}_duplicate"));
            reasons.push(format!(
                "long audit line {} duplicates phase_id '{phase_id}'",
                idx + 1
            ));
        }
        if let Some(expected) = expected_run_id {
            match value.get("run_id").and_then(|v| v.as_str()) {
                Some(rid) if !rid.is_empty() && rid != expected => {
                    fails.push("run_id_mismatch_long".to_string());
                    reasons.push(format!(
                        "long audit line {} run_id ({rid}) != build receipt ({expected})",
                        idx + 1
                    ));
                }
                Some(rid) if !rid.is_empty() => {}
                _ => {
                    fails.push("run_id_missing_long".to_string());
                    reasons.push(format!(
                        "long audit line {} has no run_id to reconcile with the build receipt",
                        idx + 1
                    ));
                }
            }
        }
        if phase_id == "overall" {
            status = phase_status.clone();
            tests_executed = phase_tests;
            duration_ms = phase_duration;
        }
        if phase_status != "PASSED" {
            fails.push(format!("long_phase_{phase_id}_status_{phase_status}"));
            reasons.push(format!(
                "long audit phase '{phase_id}' status is '{phase_status}', expected 'PASSED'"
            ));
        }
        phases.push(ReleaseLongPhaseSummary {
            phase_id,
            status: phase_status,
            tests_executed: phase_tests,
            gaps: phase_gaps,
            artifact_sha256: value
                .get(ARTIFACT_SHA256_KEY)
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            artifact_exercised: value.get(ARTIFACT_EXERCISED_KEY).and_then(|v| v.as_bool()),
        });
    }
    ReleaseLongAudit {
        receipt_path: String::new(),
        status,
        tests_executed,
        duration_ms,
        phases,
        strict_evidence: "missing".to_string(),
    }
}

pub(super) fn verify_declared_artifact(
    label: &str,
    path: &Option<String>,
    expected: &Option<String>,
    fails: &mut Vec<String>,
    reasons: &mut Vec<String>,
) {
    match (path, expected) {
        (None, None) => {}
        (Some(path), Some(expected)) => match hash_file(path) {
            Ok(actual) if &actual == expected => {}
            Ok(actual) => {
                fails.push(format!("{label}_sha_mismatch"));
                reasons.push(format!(
                    "{label} SHA-256 mismatch at {path}: disk ({actual}) != build receipt ({expected})"
                ));
            }
            Err(e) => {
                fails.push(format!("{label}_unreadable"));
                reasons.push(format!("cannot hash {label} at {path}: {e}"));
            }
        },
        (Some(path), None) => {
            fails.push(format!("{label}_sha_missing"));
            reasons.push(format!(
                "{label} at {path} has no SHA-256 in the build receipt"
            ));
        }
        (None, Some(_)) => {
            fails.push(format!("{label}_path_missing"));
            reasons.push(format!("{label} SHA-256 is present without a path"));
        }
    }
}

pub(super) fn verify_text_strict_evidence(
    path: &Path,
    jsonl_path: &Path,
    expected_run_id: Option<&str>,
    long_audit: &mut ReleaseLongAudit,
    fails: &mut Vec<String>,
    reasons: &mut Vec<String>,
) {
    if !path.exists() {
        fails.push("long_text_receipt_missing".to_string());
        reasons.push(format!(
            "strict long text receipt not found: {}",
            path.display()
        ));
        return;
    }
    match verify_release_certification_file(path) {
        Ok(receipt) => {
            match (expected_run_id, receipt.run_id.as_deref()) {
                (Some(exp), Some(actual)) if !exp.is_empty() && actual == exp => {}
                (Some(exp), Some(actual)) => {
                    fails.push("long_text_receipt_run_id_mismatch".to_string());
                    reasons.push(format!(
                        "strict long text receipt run_id ({actual}) != expected ({exp})"
                    ));
                    return;
                }
                (Some(_), None) => {
                    fails.push("long_text_receipt_run_id_missing".to_string());
                    reasons.push(
                        "strict long text receipt is missing RUN_ID: to bind it to the JSONL run"
                            .to_string(),
                    );
                    return;
                }
                (None, _) => {
                    fails.push("build_run_id_missing".to_string());
                    reasons
                        .push("cannot reconcile strict text receipt without a build run_id".into());
                    return;
                }
            }
            if receipt
                .long_run_id
                .as_deref()
                .is_none_or(|id| id.is_empty())
            {
                fails.push("long_text_receipt_long_run_id_missing".to_string());
                reasons.push(
                    "strict long text receipt is missing LONG_RUN_ID: to identify this long run"
                        .to_string(),
                );
                return;
            }
            let Some(declared_jsonl_sha) = receipt.jsonl_sha256.as_deref() else {
                fails.push("long_text_receipt_jsonl_sha_missing".to_string());
                reasons.push(
                    "strict long text receipt is missing LONG_JSONL_SHA256: binding it to the JSONL receipt"
                        .to_string(),
                );
                return;
            };
            match hash_file(jsonl_path) {
                Ok(actual_sha) if actual_sha.eq_ignore_ascii_case(declared_jsonl_sha) => {
                    long_audit.strict_evidence = "text-receipt:verified".to_string();
                }
                Ok(actual_sha) => {
                    fails.push("long_text_receipt_jsonl_sha_mismatch".to_string());
                    reasons.push(format!(
                        "strict long text receipt LONG_JSONL_SHA256 ({declared_jsonl_sha}) != JSONL on disk ({actual_sha})"
                    ));
                }
                Err(e) => {
                    fails.push("long_jsonl_unreadable".to_string());
                    reasons.push(format!(
                        "cannot hash long JSONL receipt {}: {e}",
                        jsonl_path.display()
                    ));
                }
            }
        }
        Err(e) => {
            fails.push("long_text_receipt_not_strict".to_string());
            reasons.push(format!(
                "strict long text receipt {} failed verification: {e}",
                path.display()
            ));
        }
    }
}
