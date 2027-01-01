// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Engine dependency provenance extraction from `Cargo.lock`, `Cargo.toml`, and `variables.env`.

use super::EngineProvenance;
use std::fs;
use std::path::Path;

pub use crate::receipt::ab_opt::{engine_patch_path, pinned_engine_commit};

/// Extract the `NeuralAmpModeler-rs` provenance from `Cargo.lock`.
///
/// The lockfile is the single source of truth: a crates.io dependency declares
/// `source = "registry+..."` plus a checksum; a path dependency has neither.
pub fn extract_engine_provenance(cargo_lock_path: &Path) -> EngineProvenance {
    let Ok(content) = fs::read_to_string(cargo_lock_path) else {
        return EngineProvenance {
            dependency_type: "missing_lockfile".to_string(),
            version: "unknown".to_string(),
            checksum: None,
            resolved_commit: None,
            resolved_dirty: None,
            pinned_commit: None,
        };
    };
    let mut in_pkg = false;
    let mut version = "unknown".to_string();
    let mut checksum = None;
    let mut dep_type = "workspace_or_path".to_string();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_pkg = false;
        } else if trimmed == "name = \"NeuralAmpModeler-rs\"" {
            in_pkg = true;
        } else if in_pkg {
            if let Some(v) = trimmed.strip_prefix("version = \"") {
                version = v.trim_end_matches('"').to_string();
            } else if let Some(s) = trimmed.strip_prefix("source = \"") {
                let src = s.trim_end_matches('"');
                if src.starts_with("registry+") {
                    dep_type = "crates.io".to_string();
                } else if src.starts_with("git+") {
                    dep_type = "git".to_string();
                } else {
                    dep_type = src.to_string();
                }
            } else if let Some(c) = trimmed.strip_prefix("checksum = \"") {
                checksum = Some(c.trim_end_matches('"').to_string());
            } else if trimmed.starts_with("[[") {
                break;
            }
        }
    }
    EngineProvenance {
        dependency_type: dep_type,
        version,
        checksum,
        resolved_commit: None,
        resolved_dirty: None,
        pinned_commit: None,
    }
}

/// Identity of the engine source actually consumed by a path dependency.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EngineSourceIdentity {
    /// Resolved git commit SHA of the sibling engine checkout, if detected.
    pub resolved_commit: Option<String>,
    /// Whether the sibling engine checkout has uncommitted changes.
    pub resolved_dirty: Option<bool>,
    /// Expected `ENGINE_COMMIT` pinned in `variables.env`, if declared.
    pub pinned_commit: Option<String>,
}

/// Resolve the engine source actually used by the project's `[patch.crates-io]`
/// path, comparing its HEAD and worktree state with `variables.env` `ENGINE_COMMIT`.
/// Only the path declared by the project is followed; no sibling layout is assumed.
pub fn resolve_engine_identity(project_root: &Path) -> EngineSourceIdentity {
    let (resolved_commit, resolved_dirty, pinned_commit) =
        crate::receipt::ab_opt::resolve_patched_engine_identity(project_root);
    EngineSourceIdentity {
        resolved_commit,
        resolved_dirty,
        pinned_commit,
    }
}

impl EngineProvenance {
    /// Attaches resolved local/git repository identity metadata when not sourced from `crates.io`.
    pub fn with_identity(mut self, identity: EngineSourceIdentity) -> Self {
        if self.dependency_type != "crates.io" {
            self.resolved_commit = identity.resolved_commit;
            self.resolved_dirty = identity.resolved_dirty;
            self.pinned_commit = identity.pinned_commit;
        }
        self
    }

    /// Crates.io sources are pinned by the lockfile checksum. Path or git sources
    /// are pinned only when the resolved HEAD equals `ENGINE_COMMIT` and the tree is clean.
    pub fn is_pinned(&self) -> bool {
        if self.dependency_type == "crates.io" {
            return true;
        }
        match (
            &self.resolved_commit,
            &self.pinned_commit,
            self.resolved_dirty,
        ) {
            (Some(resolved), Some(pinned), Some(false)) => resolved == pinned,
            _ => false,
        }
    }
}
