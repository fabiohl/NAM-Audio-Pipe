// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

/// Path declared for `NeuralAmpModeler-rs` under `[patch.crates-io]`, if any.
pub fn engine_patch_path(cargo_toml: &str) -> Option<String> {
    let mut in_patch = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_patch = trimmed == "[patch.crates-io]";
            continue;
        }
        if in_patch && trimmed.starts_with("NeuralAmpModeler-rs") {
            let rest = trimmed.split_once("path")?.1;
            let start = rest.find('"')? + 1;
            let end = start + rest[start..].find('"')?;
            return Some(rest[start..end].to_string());
        }
    }
    None
}

/// `ENGINE_COMMIT` declared in a `variables.env` file.
pub fn pinned_engine_commit(variables_env: &str) -> Option<String> {
    variables_env.lines().find_map(|line| {
        let value = line.trim().strip_prefix("ENGINE_COMMIT=")?;
        Some(value.trim().trim_matches('"').to_string())
    })
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_in_repo_root(dir: &Path, args: &[&str]) -> Option<String> {
    let canonical = fs::canonicalize(dir).ok()?;
    let top = git_stdout(&canonical, &["rev-parse", "--show-toplevel"])?;
    if fs::canonicalize(top).ok()? != canonical {
        return None;
    }
    git_stdout(&canonical, args)
}

/// Resolved identity `(resolved_commit, resolved_dirty, pinned_commit)` for the
/// engine source declared under `[patch.crates-io]` (if present).
pub fn resolve_patched_engine_identity(
    project_root: &Path,
) -> (Option<String>, Option<bool>, Option<String>) {
    let pinned_commit = fs::read_to_string(project_root.join("variables.env"))
        .ok()
        .and_then(|s| pinned_engine_commit(&s));
    let Some(patch) = fs::read_to_string(project_root.join("Cargo.toml"))
        .ok()
        .and_then(|s| engine_patch_path(&s))
    else {
        return (None, None, pinned_commit);
    };
    let engine_dir = project_root.join(patch);
    let resolved_commit = git_in_repo_root(&engine_dir, &["rev-parse", "HEAD"]);
    let resolved_dirty =
        git_in_repo_root(&engine_dir, &["status", "--porcelain"]).map(|status| !status.is_empty());
    (resolved_commit, resolved_dirty, pinned_commit)
}

/// Environment, git, toolchain, and CPU provenance captured for an A/B ceremony.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CeremonyProvenance {
    /// Git commit SHA at ceremony execution time.
    pub git_sha: String,
    /// Whether the working tree had uncommitted changes.
    pub git_dirty: bool,
    /// SHA-256 digest of `Cargo.lock`.
    pub cargo_lock_sha256: String,
    /// SHA-256 digest of `rustc -vV` output.
    pub rustc_vv_sha256: String,
    /// Resolved engine commit SHA (from `[patch.crates-io]` HEAD when patched, else environment).
    pub engine_commit: String,
    /// Whether the patched engine checkout had uncommitted changes, when inspected.
    pub engine_dirty: Option<bool>,
    /// Unique identifier tying ceremony logs and receipts together.
    pub run_id: String,
    /// Benchmark binary evaluated by the ceremony (e.g. `ab_opt_bench`).
    pub proof_subject: String,
    /// UTC ISO-8601 timestamp when provenance was recorded.
    pub ts: String,
    /// CPU core index selected for pinned benchmark runs.
    pub cpu_bench: String,
    /// Snapshot of `/sys/devices/system/cpu/isolated` during the run.
    pub isolated: String,
    /// Active CPU frequency scaling governor during measurement.
    pub governor: String,
    /// Value of `kernel.perf_event_paranoid` observed before the ceremony.
    pub perf_event_paranoid_before: i32,
    /// Value of `kernel.perf_event_paranoid` restored after the ceremony.
    pub perf_event_paranoid_after: i32,
}

impl CeremonyProvenance {
    /// Serializes provenance metadata into the receipt JSON object schema.
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "git_sha": self.git_sha,
            "git_dirty": self.git_dirty,
            "cargo_lock_sha256": self.cargo_lock_sha256,
            "rustc_vv_sha256": self.rustc_vv_sha256,
            "engine_commit": self.engine_commit,
            "run_id": self.run_id,
            "proof_subject": self.proof_subject,
            "ts": self.ts,
            "cpu_bench": self.cpu_bench,
            "isolated": self.isolated,
            "governor": self.governor,
            "perf_event_paranoid_before": self.perf_event_paranoid_before,
            "perf_event_paranoid_after": self.perf_event_paranoid_after,
        });
        if let Some(dirty) = self.engine_dirty
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("engine_dirty".to_string(), json!(dirty));
        }
        obj
    }

    /// Parses [`CeremonyProvenance`] from a JSON value if all required fields match.
    pub fn from_json(val: &Value) -> Option<Self> {
        Some(Self {
            git_sha: val.get("git_sha")?.as_str()?.to_string(),
            git_dirty: val.get("git_dirty")?.as_bool()?,
            cargo_lock_sha256: val.get("cargo_lock_sha256")?.as_str()?.to_string(),
            rustc_vv_sha256: val.get("rustc_vv_sha256")?.as_str()?.to_string(),
            engine_commit: val.get("engine_commit")?.as_str()?.to_string(),
            engine_dirty: val.get("engine_dirty").and_then(Value::as_bool),
            run_id: val.get("run_id")?.as_str()?.to_string(),
            proof_subject: val.get("proof_subject")?.as_str()?.to_string(),
            ts: val.get("ts")?.as_str()?.to_string(),
            cpu_bench: val.get("cpu_bench")?.as_str()?.to_string(),
            isolated: val.get("isolated")?.as_str()?.to_string(),
            governor: val.get("governor")?.as_str()?.to_string(),
            perf_event_paranoid_before: val.get("perf_event_paranoid_before")?.as_i64()? as i32,
            perf_event_paranoid_after: val.get("perf_event_paranoid_after")?.as_i64()? as i32,
        })
    }
}

/// Hardware LBR profile evidence recorded when BOLT optimization was applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CeremonyBoltLbr {
    /// Number of hardware branch or instrumentation samples collected.
    pub samples: u64,
    /// SHA-256 digest of the merged BOLT `.fdata` profile.
    pub fdata_sha256: String,
    /// Profiling mode used to collect BOLT data (e.g. LBR or instrumentation).
    pub mode: String,
}

impl CeremonyBoltLbr {
    /// Serializes BOLT LBR evidence into JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "samples": self.samples,
            "fdata_sha256": self.fdata_sha256,
            "mode": self.mode,
        })
    }

    /// Parses [`CeremonyBoltLbr`] from a JSON value.
    pub fn from_json(val: &Value) -> Option<Self> {
        Some(Self {
            samples: val.get("samples")?.as_u64()?,
            fdata_sha256: val.get("fdata_sha256")?.as_str()?.to_string(),
            mode: val.get("mode")?.as_str()?.to_string(),
        })
    }
}

/// Derives ceremony provenance directly from the current repository and environment.
pub fn derive_provenance_fresh(
    bench_core: Option<&str>,
    paranoid_before: Option<i32>,
    paranoid_after: Option<i32>,
) -> CeremonyProvenance {
    let git_sha =
        git_stdout(Path::new("."), &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let git_dirty = git_stdout(Path::new("."), &["status", "--porcelain"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    let cargo_lock_sha256 = std::process::Command::new("sha256sum")
        .arg("Cargo.lock")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().next().map(|h| h.to_string()))
        .unwrap_or_else(|| "unknown".to_string());

    let rustc_vv_sha256 = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .ok()
        .and_then(|o| {
            let mut child = std::process::Command::new("sha256sum")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .ok()?;
            use std::io::Write;
            child.stdin.take()?.write_all(&o.stdout).ok()?;
            let out = child.wait_with_output().ok()?;
            String::from_utf8(out.stdout)
                .ok()
                .and_then(|s| s.split_whitespace().next().map(|h| h.to_string()))
        })
        .unwrap_or_else(|| "unknown".to_string());

    let (resolved_engine, engine_dirty, _pinned_engine) =
        resolve_patched_engine_identity(Path::new("."));
    let engine_commit = resolved_engine
        .or_else(|| std::env::var("ENGINE_COMMIT").ok())
        .unwrap_or_else(|| "unknown".to_string());
    let run_id = std::env::var("NAM_RUN_ID").unwrap_or_else(|_| "none".to_string());
    let proof_subject = "ab_opt_bench".to_string();

    let ts = std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let cpu_bench = bench_core
        .map(|s| s.to_string())
        .or_else(|| std::env::var("NAM_BENCH_CORE").ok())
        .unwrap_or_else(|| "none".to_string());

    let isolated = fs::read_to_string("/sys/devices/system/cpu/isolated")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let governor = fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu_bench}/cpufreq/scaling_governor"
    ))
    .map(|s| s.trim().to_string())
    .unwrap_or_else(|_| "unknown".to_string());

    let current_paranoid = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(2);

    CeremonyProvenance {
        git_sha,
        git_dirty,
        cargo_lock_sha256,
        rustc_vv_sha256,
        engine_commit,
        engine_dirty,
        run_id,
        proof_subject,
        ts,
        cpu_bench,
        isolated,
        governor,
        perf_event_paranoid_before: paranoid_before.unwrap_or(current_paranoid),
        perf_event_paranoid_after: paranoid_after.unwrap_or(current_paranoid),
    }
}

/// Loads cached provenance from `ab-opt-provenance.json` or derives it from the current environment.
pub fn derive_provenance(dir: &Path, bench_core: Option<&str>) -> CeremonyProvenance {
    let prov_file = dir.join("ab-opt-provenance.json");
    let cached_prov = fs::read_to_string(&prov_file)
        .ok()
        .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        .and_then(|v| CeremonyProvenance::from_json(&v));
    if let Some(prov) = cached_prov {
        return prov;
    }
    derive_provenance_fresh(bench_core, None, None)
}

/// Loads optional BOLT LBR evidence from `ab-opt-bolt-lbr.json` if present.
pub fn derive_bolt_lbr(dir: &Path) -> Option<CeremonyBoltLbr> {
    let bolt_lbr_file = dir.join("ab-opt-bolt-lbr.json");
    let content = fs::read_to_string(&bolt_lbr_file).ok()?;
    let val: Value = serde_json::from_str(&content).ok()?;
    CeremonyBoltLbr::from_json(&val)
}
