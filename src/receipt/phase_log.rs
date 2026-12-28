// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Typed verdicts of a long-suite phase derived from its log.
//!
//! `utils/tests-long.sh` runs each phase and hands the log to
//! `pipe_long_receipt append --from-log`, which resolves the verdict here. Only
//! typed evidence decides it: the exit code, the `TEST_RESULT[<name>]=…` markers
//! emitted by the harnesses, cargo's `Running <target>` / `test result:` summaries
//! and the engine's canonical gap markers. Free text is only quoted as a
//! diagnostic fail reason, never as a decision input.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use neural_amp_modeler_rs::testing::receipt::{
    count_before, count_tests_executed_from_log, detect_gap_markers,
};

const MARKER_KEY: &str = "TEST_RESULT[";
const FAIL_REASON_MAX_CHARS: usize = 512;

/// Machine-derived status of a single long-audit phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Phase exited cleanly and met all required `TEST_RESULT` markers.
    Passed,
    /// Phase reported a non-strict `GAP` or skipped execution.
    Skipped,
    /// Phase exited non-zero, timed out, or failed a required marker check.
    Failed,
}

/// Complete parsed verdict and metadata extracted from a phase execution log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseVerdict {
    /// Derived outcome of the phase.
    pub verdict: Verdict,
    /// Detected `GAP` markers emitted during execution.
    pub gaps: Vec<String>,
    /// Concise failure summary when `verdict == Verdict::Failed`.
    pub fail_reason: Option<String>,
    /// Total executed tests: legacy maximum of well-formed marker lines and
    /// Cargo test results (kept for schema compatibility).
    pub tests_executed: u64,
    /// Cargo test results parsed from `test result:` lines (separate unit).
    pub cargo_tests: u64,
    /// Distinct PASS matrix cells (`TEST_RESULT[...]=PASS` names, repeats not counted).
    pub matrix_cells: u64,
    /// SHA-256 digest of the reference C++ oracle binary, if logged.
    pub oracle_sha256: Option<String>,
    /// SHA-256 digest of verified test fixtures, if logged.
    pub fixture_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MarkerState {
    Pass,
    Fail,
    Gap(String),
    Skip(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Marker {
    name: String,
    state: MarkerState,
    line: String,
}

/// A `--require` item: `name[|alternative…][:min]`. A trailing `*` on a name
/// matches every marker sharing that prefix; `min` counts `PASS` markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    alternatives: Vec<String>,
    min: usize,
}

impl Requirement {
    /// Parses a `--require` specification string (`name[|alt…][:min]`).
    pub fn parse(spec: &str) -> Result<Self, String> {
        let (names, min) = match spec.rsplit_once(':') {
            Some((names, count)) => (
                names,
                count
                    .parse::<usize>()
                    .map_err(|_| format!("invalid minimum in --require {spec}"))?,
            ),
            None => (spec, 1),
        };
        let alternatives: Vec<String> = names
            .split('|')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        if alternatives.is_empty() {
            return Err(format!("empty --require item: {spec}"));
        }
        Ok(Self { alternatives, min })
    }

    fn label(&self) -> &str {
        self.alternatives[0].trim_end_matches('*')
    }

    fn matches(&self, name: &str) -> bool {
        self.alternatives
            .iter()
            .any(|alt| match alt.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => name == alt,
            })
    }
}

/// Derives the typed [`PhaseVerdict`] from a phase log file, exit status, and required markers.
pub fn derive(
    log: &Path,
    rc: i32,
    requirements: &[Requirement],
    targets: &[String],
) -> Result<PhaseVerdict, String> {
    let raw = fs::read_to_string(log).map_err(|e| format!("cannot read {}: {e}", log.display()))?;
    let text = strip_ansi(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let markers: Vec<Marker> = lines.iter().filter_map(|l| parse_marker(l)).collect();

    let mut gaps = detect_gap_markers(log);
    let mut failures: Vec<String> = Vec::new();
    if rc != 0 {
        failures.push(format!("rc={rc}"));
    }
    if lines
        .iter()
        .any(|l| l.trim_start().starts_with("test result: FAILED"))
    {
        failures.push("cargo_test_failed".to_string());
    }
    for marker in &markers {
        match &marker.state {
            MarkerState::Fail => failures.push(format!("marker_fail:{}", marker.name)),
            MarkerState::Gap(why) | MarkerState::Skip(why) => {
                push_unique(&mut gaps, format!("{}:{why}", marker.name));
            }
            MarkerState::Pass => {}
        }
    }
    // Matrix tests may execute several subcases inside a single Cargo
    // invocation. They emit one well-formed `TEST_RESULT[...]=<state>` line per
    // subcase; malformed marker lines are not evidence and are not counted.
    // Multi-target phases (e.g. `recording` + `recording_fault_injection`) may
    // run additional Cargo tests without `TEST_RESULT[...]`. The legacy field
    // keeps the maximum of both units and never undercounts Cargo's tally;
    // `cargo_tests` and `matrix_cells` expose the units separately (additive
    // receipt fields) so consumers never sum distinct units as test counts.
    let subcases = markers.len() as u64;
    let cargo_tests = count_tests_executed_from_log(log);
    let tests_executed = subcases.max(cargo_tests);
    let matrix_cells = markers
        .iter()
        .filter(|m| matches!(m.state, MarkerState::Pass))
        .map(|m| m.name.as_str())
        .collect::<BTreeSet<_>>()
        .len() as u64;
    if tests_executed == 0 {
        failures.push("zero_tests_executed".to_string());
    }
    for target in targets {
        if !target_executed(&lines, target) {
            failures.push(format!("target_not_executed:{target}"));
        }
    }
    let mut unmet_requirement = false;
    for requirement in requirements {
        // Only distinct PASS cells satisfy the minimum: GAP, SKIP and repeated
        // markers of the same cell never count toward it.
        let passed_cells: BTreeSet<&str> = markers
            .iter()
            .filter(|m| matches!(m.state, MarkerState::Pass) && requirement.matches(&m.name))
            .map(|m| m.name.as_str())
            .collect();
        if passed_cells.len() < requirement.min {
            unmet_requirement = true;
            let has_typed_non_pass = markers.iter().any(|m| {
                matches!(m.state, MarkerState::Gap(_) | MarkerState::Skip(_))
                    && requirement.matches(&m.name)
            });
            if !has_typed_non_pass {
                push_unique(
                    &mut gaps,
                    format!("no_typed_{}_result", requirement.label()),
                );
            }
        }
    }

    let oracle_sha256 = extract_sha256_markers(&lines, "ORACLE_SHA256[");
    let fixture_sha256 = extract_sha256_markers(&lines, "FIXTURE_SHA256[");

    if !failures.is_empty() {
        return Ok(PhaseVerdict {
            verdict: Verdict::Failed,
            gaps,
            fail_reason: Some(failure_reason(&lines, &markers, &failures)),
            tests_executed,
            cargo_tests,
            matrix_cells,
            oracle_sha256,
            fixture_sha256,
        });
    }
    Ok(PhaseVerdict {
        // A non-empty gap set is never `Passed`: it stays `Skipped` (GAP) even
        // when other tests ran, preserving fail-closed phase semantics for
        // direct API consumers as well as the receipt/script boundary.
        verdict: if !unmet_requirement && gaps.is_empty() {
            Verdict::Passed
        } else {
            Verdict::Skipped
        },
        gaps,
        fail_reason: None,
        tests_executed,
        cargo_tests,
        matrix_cells,
        oracle_sha256,
        fixture_sha256,
    })
}

fn extract_sha256_markers(lines: &[&str], key_prefix: &str) -> Option<String> {
    let mut digests: Vec<String> = Vec::new();
    for line in lines {
        let Some(start) = line.find(key_prefix) else {
            continue;
        };
        let rest = &line[start + key_prefix.len()..];
        let Some((_, after_eq)) = rest.split_once("]=") else {
            continue;
        };
        let digest = after_eq.split_whitespace().next().unwrap_or("").trim();
        if !digest.is_empty() && !digests.iter().any(|existing| existing == digest) {
            digests.push(digest.to_string());
        }
    }
    (!digests.is_empty()).then(|| digests.join(","))
}

fn failure_reason(lines: &[&str], markers: &[Marker], failures: &[String]) -> String {
    let detail = markers
        .iter()
        .find(|m| m.state == MarkerState::Fail)
        .map(|m| m.line.clone())
        .or_else(|| {
            lines
                .iter()
                .find(|l| l.contains("panicked at") || l.contains("assertion"))
                .map(|l| l.trim().to_string())
        })
        .unwrap_or_else(|| failures.join("; "));
    detail.chars().take(FAIL_REASON_MAX_CHARS).collect()
}

fn parse_marker(line: &str) -> Option<Marker> {
    let start = line.find(MARKER_KEY)? + MARKER_KEY.len();
    let close = start + line[start..].find(']')?;
    let name = &line[start..close];
    if name.trim().is_empty() {
        return None;
    }
    let rest = line[close + 1..].strip_prefix('=')?;
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
        .collect();
    let state = match token.split_once(':') {
        None => match token.as_str() {
            "PASS" => MarkerState::Pass,
            "FAIL" => MarkerState::Fail,
            "GAP" => MarkerState::Gap("unspecified".to_string()),
            "SKIP" => MarkerState::Skip("unspecified".to_string()),
            _ => return None,
        },
        Some(("GAP", why)) if !why.is_empty() => MarkerState::Gap(why.to_string()),
        Some(("SKIP", why)) if !why.is_empty() => MarkerState::Skip(why.to_string()),
        Some(_) => return None,
    };
    Some(Marker {
        name: name.to_string(),
        state,
        line: line.trim().to_string(),
    })
}

fn target_executed(lines: &[&str], target: &str) -> bool {
    let header = format!("Running {target}");
    let Some(at) = lines.iter().position(|l| {
        let trimmed = l.trim();
        trimmed == header || trimmed.starts_with(&format!("{header} "))
    }) else {
        return false;
    };
    // The summary must belong to this target's block: stop at the next target
    // header so another target's `test result:` is never attributed to it.
    for line in &lines[at + 1..] {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests ") {
            return false;
        }
        if trimmed.starts_with("test result:") {
            return count_before(line, " passed") + count_before(line, " measured") >= 1;
        }
    }
    false
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn push_unique(list: &mut Vec<String>, entry: String) {
    if !list.contains(&entry) {
        list.push(entry);
    }
}

#[cfg(test)]
#[path = "phase_log_test.rs"]
mod tests;
