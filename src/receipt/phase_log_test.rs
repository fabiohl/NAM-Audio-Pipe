// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempLogFile(PathBuf);

impl TempLogFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempLogFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_log(content: &str) -> TempLogFile {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nam_audio_pipe_phase_log_test_{}_{id}.log",
        std::process::id()
    ));
    std::fs::write(&path, content).expect("write temp log");
    TempLogFile(path)
}

#[test]
fn typed_gap_marker_does_not_emit_duplicate_no_typed_result() {
    let log = write_temp_log(
        "Running tests/rt_metrics.rs\n\
         running 1 test\n\
         test rt_jitter_gate_10k_callbacks ... \
         TEST_RESULT[rt_jitter]=GAP:cpu_not_isolated env=pinned:1,isolated:0\n\
         ok\n\
         test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out\n",
    );
    let reqs = vec![Requirement::parse("rt_jitter").expect("parse req")];
    let verdict = derive(log.path(), 0, &reqs, &[]).expect("derive verdict");

    assert_eq!(verdict.verdict, Verdict::Skipped);
    assert_eq!(verdict.gaps, vec!["rt_jitter:cpu_not_isolated".to_string()]);
    assert!(
        !verdict
            .gaps
            .iter()
            .any(|g| g.contains("no_typed_rt_jitter_result")),
        "typed GAP marker must not also emit no_typed_rt_jitter_result: {:?}",
        verdict.gaps
    );
}

#[test]
fn missing_marker_still_emits_no_typed_result_gap() {
    let log = write_temp_log(
        "Running tests/rt_metrics.rs\n\
         running 1 test\n\
         test rt_jitter_gate_10k_callbacks ... ok\n\
         test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out\n",
    );
    let reqs = vec![Requirement::parse("rt_jitter").expect("parse req")];
    let verdict = derive(log.path(), 0, &reqs, &[]).expect("derive verdict");

    assert_eq!(verdict.verdict, Verdict::Skipped);
    assert_eq!(verdict.gaps, vec!["no_typed_rt_jitter_result".to_string()]);
}

#[test]
fn pass_marker_satisfies_requirement_without_gaps() {
    let log = write_temp_log(
        "Running tests/rt_metrics.rs\n\
         running 1 test\n\
         test rt_jitter_gate_10k_callbacks ... TEST_RESULT[rt_jitter]=PASS\n\
         ok\n\
         test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out\n",
    );
    let reqs = vec![Requirement::parse("rt_jitter").expect("parse req")];
    let verdict = derive(log.path(), 0, &reqs, &[]).expect("derive verdict");

    assert_eq!(verdict.verdict, Verdict::Passed);
    assert!(verdict.gaps.is_empty());
    assert_eq!(verdict.matrix_cells, 1);
}
