// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Subcommands for appending phases, computing the overall summary, and validating the JSONL long receipt.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::str::FromStr;

use nam_audio_pipe::receipt::LONG_ROSTER;
use nam_audio_pipe::receipt::jsonl::{verify_long_jsonl, verify_long_jsonl_strict};
use nam_audio_pipe::receipt::phase_log::{self, Requirement, Verdict};
use neural_amp_modeler_rs::testing::receipt::{
    LongAuditReceipt, LongPhaseReceipt, LongPhaseStatus, LongReason, count_tests_executed_from_log,
    detect_gap_markers, now_iso8601,
};

use super::{DEFAULT_OUT, append_line, die_usage, parse_flags, required, split_list, write_file};

struct AppendResolution {
    status: LongPhaseStatus,
    tests_executed: u64,
    cargo_tests: Option<u64>,
    matrix_cells: Option<u64>,
    fail_reason: Option<String>,
    oracle_sha256: Option<String>,
    fixture_sha256: Option<String>,
}

fn resolve_append_from_log(
    flags: &std::collections::HashMap<String, String>,
    log: &str,
    gaps: &mut Vec<String>,
) -> AppendResolution {
    let rc: i32 = match flags.get("rc") {
        Some(v) => match v.parse() {
            Ok(n) => n,
            Err(_) => die_usage("append", "--rc must be an integer"),
        },
        None => 0,
    };
    let requirements: Vec<Requirement> = split_list(flags.get("require"))
        .iter()
        .map(|spec| Requirement::parse(spec).unwrap_or_else(|e| die_usage("append", &e)))
        .collect();
    let targets = split_list(flags.get("require-target"));
    let verdict = match phase_log::derive(Path::new(log), rc, &requirements, &targets) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("append: {e}");
            exit(1);
        }
    };
    for gap in verdict.gaps {
        if !gaps.contains(&gap) {
            gaps.push(gap);
        }
    }
    let status = match verdict.verdict {
        Verdict::Passed => LongPhaseStatus::Passed,
        Verdict::Skipped => LongPhaseStatus::Skipped,
        Verdict::Failed => LongPhaseStatus::Failed,
    };
    AppendResolution {
        status,
        tests_executed: verdict.tests_executed,
        cargo_tests: Some(verdict.cargo_tests),
        matrix_cells: Some(verdict.matrix_cells),
        fail_reason: verdict.fail_reason,
        oracle_sha256: verdict.oracle_sha256,
        fixture_sha256: verdict.fixture_sha256,
    }
}

fn parse_optional_u64(
    flags: &std::collections::HashMap<String, String>,
    name: &str,
) -> Option<u64> {
    flags.get(name).map(|v| {
        v.parse::<u64>().unwrap_or_else(|_| {
            die_usage(
                "append",
                &format!("--{name} must be a non-negative integer"),
            )
        })
    })
}

fn resolve_append_from_status(
    flags: &std::collections::HashMap<String, String>,
    gaps: &mut Vec<String>,
) -> AppendResolution {
    let status = match required(flags, "status")
        .and_then(|s| LongPhaseStatus::from_str(s).map_err(|e| e.to_string()))
    {
        Ok(s) => s,
        Err(e) => die_usage("append", &e),
    };
    let log_path = flags.get("log").map(PathBuf::from);
    let tests_executed = parse_optional_u64(flags, "tests-executed").unwrap_or_else(|| {
        log_path
            .as_deref()
            .map(count_tests_executed_from_log)
            .unwrap_or(0)
    });
    let cargo_tests = parse_optional_u64(flags, "cargo-tests").or_else(|| {
        log_path.as_deref().and_then(|path| {
            let text = fs::read_to_string(path).ok()?;
            text.lines()
                .any(|line| line.trim_start().starts_with("test result:"))
                .then(|| count_tests_executed_from_log(path))
        })
    });
    let matrix_cells = parse_optional_u64(flags, "matrix-cells");
    if gaps.is_empty()
        && let Some(id) = status.gap_id()
    {
        gaps.push(id.to_string());
    }
    if let Some(path) = log_path.as_deref() {
        for marker in detect_gap_markers(path) {
            if !gaps.contains(&marker) {
                gaps.push(marker);
            }
        }
    }
    AppendResolution {
        status,
        tests_executed,
        cargo_tests,
        matrix_cells,
        fail_reason: flags.get("fail-reason").cloned(),
        oracle_sha256: None,
        fixture_sha256: None,
    }
}

pub(super) fn cmd_append(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("append", &e),
    };
    let phase_id = match required(&flags, "phase-id") {
        Ok(v) => v.clone(),
        Err(e) => die_usage("append", &e),
    };
    if !LONG_ROSTER.contains(&phase_id.as_str()) {
        die_usage(
            "append",
            &format!(
                "unknown phase id '{phase_id}' (canonical: {})",
                LONG_ROSTER.join(", ")
            ),
        );
    }
    let name = match required(&flags, "name") {
        Ok(v) => v.clone(),
        Err(e) => die_usage("append", &e),
    };
    let duration_ms: u64 = match required(&flags, "duration-ms") {
        Ok(v) => match v.parse() {
            Ok(n) => n,
            Err(_) => die_usage("append", "--duration-ms must be a non-negative integer"),
        },
        Err(e) => die_usage("append", &e),
    };
    let out = flags
        .get("out")
        .cloned()
        .unwrap_or_else(|| DEFAULT_OUT.to_string());
    let mut gaps: Vec<String> = split_list(flags.get("gaps"));

    let resolved = match flags.get("from-log") {
        Some(log) => resolve_append_from_log(&flags, log, &mut gaps),
        None => resolve_append_from_status(&flags, &mut gaps),
    };

    let run_id = flags
        .get("run-id")
        .cloned()
        .or_else(|| env::var("NAM_RUN_ID").ok().filter(|v| !v.is_empty()));

    // A FAILED phase gets the typed cause required by strict validation. The
    // distinction is derived from the phase log, never invented: tests ran and
    // failed, or the phase failed before executing any test.
    let reason = if resolved.status == LongPhaseStatus::Failed {
        Some(if resolved.tests_executed > 0 {
            LongReason::TestFailure
        } else {
            LongReason::PreflightFailure
        })
    } else {
        None
    };

    let receipt = LongPhaseReceipt {
        phase_id,
        name,
        status: resolved.status,
        duration_ms,
        tests_executed: resolved.tests_executed,
        cargo_tests: resolved.cargo_tests,
        matrix_cells: resolved.matrix_cells,
        gaps,
        timestamp: now_iso8601(),
        oracle_sha256: flags
            .get("oracle-sha256")
            .cloned()
            .or(resolved.oracle_sha256),
        fixture_sha256: flags
            .get("fixture-sha256")
            .cloned()
            .or(resolved.fixture_sha256),
        artifact_sha256: flags.get("artifact-sha256").cloned(),
        run_id,
        reason,
        fail_reason: resolved.fail_reason,
        ..Default::default()
    };
    if let Err(e) = append_line(&out, &receipt.render_jsonl_line()) {
        eprintln!("append: failed to write receipt to {out}: {e}");
        exit(1);
    }
    eprintln!(
        "✓ pipe long-audit receipt: {} {} ({} tests, {} ms)",
        receipt.phase_id, receipt.status, receipt.tests_executed, receipt.duration_ms
    );
    for gap in &receipt.gaps {
        println!("GAP {gap}");
    }
    exit(match receipt.status {
        LongPhaseStatus::Passed if receipt.gaps.is_empty() => 0,
        LongPhaseStatus::Passed | LongPhaseStatus::Skipped => 10,
        LongPhaseStatus::Failed => 11,
        _ => 12,
    });
}

pub(super) fn cmd_summary(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("summary", &e),
    };
    let out = flags
        .get("out")
        .cloned()
        .unwrap_or_else(|| DEFAULT_OUT.to_string());
    let mut audit = match LongAuditReceipt::parse_jsonl_file(Path::new(&out)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("summary: cannot build summary from {out}: {e}");
            exit(1);
        }
    };
    if audit.phases.is_empty() {
        eprintln!("summary: no phase entries in {out} — nothing to summarize");
        exit(1);
    }
    audit.push_summary();
    propagate_overall_artifact_sha(&mut audit);
    let overall = audit
        .phases
        .last()
        .expect("push_summary always appends the overall line");
    if let Err(e) = write_file(&out, &audit.render_jsonl()) {
        eprintln!("summary: failed to write overall line to {out}: {e}");
        exit(1);
    }
    eprintln!(
        "✓ pipe long-audit receipt: overall {} ({} tests, {} ms, {} gaps)",
        overall.status,
        overall.tests_executed,
        overall.duration_ms,
        overall.gaps.len()
    );
    println!("OVERALL: {}", overall.status.as_str());
    exit(0);
}

fn propagate_overall_artifact_sha(audit: &mut LongAuditReceipt) {
    // Propagate the artifact and run_id declared by every phase into the
    // derived overall line so release certification can bind the whole
    // campaign to one SHA and run identifier.
    let mut declared_sha: Option<String> = None;
    let mut sha_complete = true;
    let mut declared_run: Option<String> = None;
    let mut run_complete = true;
    for phase in &audit.phases {
        if phase.phase_id == "overall" {
            continue;
        }
        match (&declared_sha, &phase.artifact_sha256) {
            (None, Some(sha)) => declared_sha = Some(sha.clone()),
            (Some(expected), Some(sha)) if expected != sha => exit(1),
            (Some(_), None) => sha_complete = false,
            _ => {}
        }
        match (&declared_run, phase.run_id.as_deref()) {
            (None, Some(id)) if !id.is_empty() => declared_run = Some(id.to_string()),
            (Some(expected), Some(id)) if expected != id => run_complete = false,
            (Some(_), None) | (Some(_), Some("")) => run_complete = false,
            _ => {}
        }
    }
    if let Some(overall) = audit.phases.last_mut() {
        if sha_complete && let Some(sha) = declared_sha {
            overall.artifact_sha256 = Some(sha);
        }
        if run_complete && let Some(run_id) = declared_run {
            overall.run_id = Some(run_id);
        }
    }
}

pub(super) fn cmd_validate(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("validate", &e),
    };
    let out = flags
        .get("out")
        .cloned()
        .unwrap_or_else(|| DEFAULT_OUT.to_string());
    let strict = flags.contains_key("strict");
    let path = Path::new(&out);
    if !path.exists() {
        eprintln!("validate: receipt file not found: {out}");
        exit(1);
    }
    let result = if strict {
        verify_long_jsonl_strict(path)
    } else {
        verify_long_jsonl(path)
    };
    match result {
        Ok(audit) => {
            let fail_reason_count = audit
                .phases
                .iter()
                .filter(|phase| phase.fail_reason.is_some())
                .count();
            let label = if strict { "STRICT: PASSED" } else { "VALID" };
            println!(
                "{label}: {} receipt line(s) in {out} ({} tests, {} ms, {} fail_reason(s)) | OVERALL: {}",
                audit.phases.len(),
                audit.tests_executed_total(),
                audit.duration_ms_total(),
                fail_reason_count,
                audit.summary_receipt().status.as_str()
            );
            exit(0);
        }
        Err(e) => {
            eprintln!("validate: {e}");
            exit(1);
        }
    }
}
