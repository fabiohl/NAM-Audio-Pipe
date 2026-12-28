// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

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
    /// Pinned `ENGINE_COMMIT` value from the environment.
    pub engine_commit: String,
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
        json!({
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
        })
    }

    /// Parses [`CeremonyProvenance`] from a JSON value if all required fields match.
    pub fn from_json(val: &Value) -> Option<Self> {
        Some(Self {
            git_sha: val.get("git_sha")?.as_str()?.to_string(),
            git_dirty: val.get("git_dirty")?.as_bool()?,
            cargo_lock_sha256: val.get("cargo_lock_sha256")?.as_str()?.to_string(),
            rustc_vv_sha256: val.get("rustc_vv_sha256")?.as_str()?.to_string(),
            engine_commit: val.get("engine_commit")?.as_str()?.to_string(),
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

    let git_sha = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let git_dirty = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| !s.trim().is_empty())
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

    let engine_commit = std::env::var("ENGINE_COMMIT").unwrap_or_else(|_| "unknown".to_string());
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

    let paranoid_before = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(2);

    CeremonyProvenance {
        git_sha,
        git_dirty,
        cargo_lock_sha256,
        rustc_vv_sha256,
        engine_commit,
        run_id,
        proof_subject,
        ts,
        cpu_bench,
        isolated,
        governor,
        perf_event_paranoid_before: paranoid_before,
        perf_event_paranoid_after: paranoid_before,
    }
}

/// Loads optional BOLT LBR evidence from `ab-opt-bolt-lbr.json` if present.
pub fn derive_bolt_lbr(dir: &Path) -> Option<CeremonyBoltLbr> {
    let bolt_lbr_file = dir.join("ab-opt-bolt-lbr.json");
    let content = fs::read_to_string(&bolt_lbr_file).ok()?;
    let val: Value = serde_json::from_str(&content).ok()?;
    CeremonyBoltLbr::from_json(&val)
}
