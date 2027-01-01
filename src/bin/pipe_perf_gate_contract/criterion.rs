// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Criterion suite prebuilding, execution, and median latency collection.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use neural_amp_modeler_rs::rt_hardening::pin_current_thread;
use neural_amp_modeler_rs::testing::qa::criterion::parse_criterion_median_ns;
use neural_amp_modeler_rs::testing::qa::pick_core::resolve_bench_core;

use super::BENCH_SUITE;

pub(super) fn execute_suite_and_collect() -> Result<BTreeMap<String, f64>, String> {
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
