// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Typed build-provenance receipt schema for the canonical Pipe artifact
//! (`target/dist/build-receipt.json`).
//!
//! `utils/build-release.sh` owns the build; the receipt is emitted by
//! `src/bin/pipe_long_receipt.rs build-receipt` so the shell never fabricates
//! JSON and the engine provenance is always read from `Cargo.lock` (never from
//! a sibling checkout).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

mod ceremony;
mod engine;
mod pgo_matrix;

pub use ceremony::{
    CeremonyProofRejection, parse_ab_opt_ceremony_receipt, parse_pgo_workload_receipt,
    validate_ab_opt_ceremony_receipt, validate_ab_opt_ceremony_receipt_with_engine,
};
pub use engine::{
    EngineSourceIdentity, engine_patch_path, extract_engine_provenance, pinned_engine_commit,
    resolve_engine_identity,
};
pub use pgo_matrix::validate_pgo_matrix;

/// Machine-readable build receipt capturing git provenance, engine pin, optimizations, and artifacts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BuildReceipt {
    /// Receipt schema version identifier.
    pub schema_version: String,
    /// UTC ISO-8601 timestamp when the receipt was emitted.
    pub timestamp_utc: String,
    /// Overall build discipline outcome (`PASS`, `PASS_WITH_GAPS`, or `FAIL`).
    pub status: String,
    /// Whether the build ran under `--strict` fail-closed mode.
    pub strict_mode: bool,
    /// Typed gap identifiers recorded during the build.
    #[serde(default)]
    pub gaps: Vec<String>,
    /// Package name and version from `Cargo.toml`.
    pub package: PackageInfo,
    /// Repository, lockfile, toolchain, and run provenance.
    pub provenance: BuildProvenance,
    /// Resolved `neural-amp-modeler-rs` engine dependency provenance.
    pub engine_provenance: EngineProvenance,
    /// PGO, BOLT, and hot-path codegen verification summary.
    pub optimizations: BuildOptimizations,
    /// Optional PGO workload coverage summary when PGO ran.
    #[serde(default)]
    pub pgo_workload: Option<PgoWorkloadInfo>,
    /// Built binary and optional package artifact paths with SHA-256 digests.
    pub artifacts: BuildArtifacts,
}

/// Package name and semantic version recorded in [`BuildReceipt`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PackageInfo {
    /// Crate/package name.
    pub name: String,
    /// Semantic version string.
    pub version: String,
}

/// Repository, lockfile, toolchain, and run identifier provenance for a release build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildProvenance {
    /// Git commit SHA built.
    pub git_commit: String,
    /// Git branch name active at build time.
    pub git_branch: String,
    /// Whether the repository had uncommitted modifications.
    pub git_dirty: bool,
    /// SHA-256 digest of `Cargo.lock`.
    pub cargo_lock_sha256: String,
    /// `rustc --version` output string.
    pub rustc_version: String,
    /// Effective compiler flags used for the build.
    pub rustflags: String,
    /// Run identifier linking build, long-audit, and certification steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Resolved dependency provenance for `neural-amp-modeler-rs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineProvenance {
    /// Dependency source kind (e.g. `crates.io`, `git`, `path`, or `missing_lockfile`).
    pub dependency_type: String,
    /// Resolved crate version string.
    pub version: String,
    /// Registry checksum from `Cargo.lock`, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// Resolved commit SHA of a local or git engine checkout, when inspected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_commit: Option<String>,
    /// Whether the resolved engine checkout had uncommitted changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_dirty: Option<bool>,
    /// Expected `ENGINE_COMMIT` pinned in `variables.env`, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_commit: Option<String>,
}

/// Optimization pipeline status (PGO, BOLT, and hot-path codegen verification) for a build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildOptimizations {
    /// Whether Profile-Guided Optimization was applied to the final binary.
    pub pgo_applied: bool,
    /// Whether LLVM BOLT layout optimization was applied to the final binary.
    pub bolt_applied: bool,
    /// Promotion proof outcome (`proven`, `fallback_pgo_only`, `fallback_plain`, etc.).
    pub bolt_proof: String,
    /// SHA-256 digest of the BOLT profile data, when BOLT ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt_profile_sha256: Option<String>,
    /// Version string reported by `llvm-bolt`, when used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt_version: Option<String>,
    /// Result of the static hot-path disassembly gate (`dsp-hotpath-filter.py`).
    pub codegen_status: String,
}

/// Summary metrics from the PGO workload execution embedded in [`BuildReceipt`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PgoWorkloadInfo {
    /// PGO workload validation status string.
    pub status: String,
    /// Excitation signal gain recorded in the workload receipt, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excitation_gain: Option<f64>,
    /// Total matrix scenarios exercised during PGO profiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_scenarios: Option<u64>,
    /// Total callbacks processed during PGO profiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_callbacks: Option<u64>,
}

/// Output binary and distribution package paths paired with SHA-256 digests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildArtifacts {
    /// Path to the canonical built executable (`target/dist/nam-audio-pipe`).
    pub artifact_path: String,
    /// SHA-256 digest of `artifact_path`.
    pub artifact_sha256: String,
    /// Optional path to the generated `.tar.zst` archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarball_path: Option<String>,
    /// SHA-256 digest of `tarball_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarball_sha256: Option<String>,
    /// Optional path to the generated `.flatpak` bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flatpak_path: Option<String>,
    /// SHA-256 digest of `flatpak_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flatpak_sha256: Option<String>,
    /// Optional destination path where the binary was installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
    /// SHA-256 digest of `installed_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_sha256: Option<String>,
}

fn digest_to_hex(digest: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Compute the hex SHA-256 digest of a file.
pub fn hash_file<P: AsRef<Path>>(path: P) -> Result<String, std::io::Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    Ok(digest_to_hex(hasher.finalize()))
}
