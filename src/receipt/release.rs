// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Release certification for the canonical Pipe artifact.
//!
//! `utils/build-release.sh` builds `target/dist/nam-audio-pipe` and emits
//! `target/dist/build-receipt.json`; `utils/tests-long.sh --artifact` audits
//! exactly those bytes and records the artifact SHA in every JSONL phase line.
//! `utils/build-release.sh --certify` reconciles all three and writes
//! `target/dist/release-receipt.json` with `status: CERTIFIED|REJECTED`.
//!
//! Certification is fail-closed: the artifact bytes must match the build
//! receipt, every long-audit line must declare the same SHA, both receipts must
//! be strict and gap-free, and the long-audit campaign must pass.

mod audit;
mod certify;
mod model;

pub use certify::{declared_flatpak_path, evaluate_certification, verify_release_receipt};
pub use model::{
    ArtifactConsistency, ReleaseArtifacts, ReleaseLongAudit, ReleaseLongPhaseSummary,
    ReleaseReceipt, verify_receipt_artifact,
};
