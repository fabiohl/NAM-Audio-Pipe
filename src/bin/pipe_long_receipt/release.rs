// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Release verification and certification subcommands for `pipe_long_receipt`.

use std::path::{Path, PathBuf};
use std::process::exit;

use nam_audio_pipe::receipt::build::{
    extract_engine_provenance, resolve_engine_identity,
    validate_ab_opt_ceremony_receipt_with_engine, validate_pgo_matrix,
};
use nam_audio_pipe::receipt::release::{
    declared_flatpak_path, evaluate_certification, verify_receipt_artifact, verify_release_receipt,
};

use super::{
    DEFAULT_ARTIFACT, DEFAULT_BUILD_RECEIPT, DEFAULT_OUT, DEFAULT_RELEASE_RECEIPT,
    DEFAULT_TEXT_RECEIPT, die_usage, parse_flags, required, write_file,
};

pub(super) fn cmd_pgo_check(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("pgo-check", &e),
    };
    let receipt = match required(&flags, "receipt") {
        Ok(v) => v.clone(),
        Err(e) => die_usage("pgo-check", &e),
    };
    match validate_pgo_matrix(&receipt) {
        Ok(summary) => {
            println!("PGO_RECEIPT: PASS {summary}");
            exit(0);
        }
        Err(e) => {
            eprintln!("PGO_RECEIPT: FAIL {e}");
            exit(1);
        }
    }
}

pub(super) fn cmd_ceremony_proof(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("ceremony-proof", &e),
    };
    let receipt = match required(&flags, "receipt") {
        Ok(v) => v.clone(),
        Err(e) => die_usage("ceremony-proof", &e),
    };
    let git_sha = flags.get("git-sha").map(|s| s.as_str());
    let lock_sha = flags.get("lock-sha").map(|s| s.as_str());
    let verify_engine = flags.contains_key("verify-engine");
    let resolved_engine_commit = if let Some(explicit) = flags.get("engine-commit") {
        Some(explicit.clone())
    } else if verify_engine {
        let engine_prov = extract_engine_provenance(Path::new("Cargo.lock"))
            .with_identity(resolve_engine_identity(Path::new(".")));
        if engine_prov.dependency_type == "crates.io" {
            None
        } else if !engine_prov.is_pinned() {
            eprintln!("CEREMONY_PROOF_REJECTED: ceremony_engine_unpinned");
            exit(1);
        } else {
            engine_prov.resolved_commit
        }
    } else {
        None
    };

    match validate_ab_opt_ceremony_receipt_with_engine(
        &receipt,
        git_sha,
        lock_sha,
        resolved_engine_commit.as_deref(),
    ) {
        Ok((_proof_id, _samples, _fdata_sha, verdict)) => {
            println!("{verdict}");
            exit(0);
        }
        Err(rejection) => {
            eprintln!("CEREMONY_PROOF_REJECTED: {}", rejection.reason_code());
            exit(1);
        }
    }
}

pub(super) fn cmd_verify_artifact(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("verify-artifact", &e),
    };
    let out = match required(&flags, "out") {
        Ok(v) => v.clone(),
        Err(e) => die_usage("verify-artifact", &e),
    };
    let artifact = match required(&flags, "artifact") {
        Ok(v) => PathBuf::from(v),
        Err(e) => die_usage("verify-artifact", &e),
    };

    let verdict = verify_receipt_artifact(Path::new(&out), &artifact);
    println!("ARTIFACT_CONSISTENCY: {}", verdict.as_str());
    println!(
        "ARTIFACT_SHA256: {}",
        verdict.declared_sha256().unwrap_or("-")
    );
    if let Some(reason) = verdict.problem() {
        eprintln!("verify-artifact: {reason}");
    }
    exit(verdict.exit_code() as i32);
}

pub(super) fn cmd_verify_release(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("verify-release", &e),
    };
    let release = flags
        .get("release-receipt")
        .cloned()
        .unwrap_or_else(|| DEFAULT_RELEASE_RECEIPT.to_string());
    let artifact = flags
        .get("artifact")
        .cloned()
        .unwrap_or_else(|| DEFAULT_ARTIFACT.to_string());
    match verify_release_receipt(Path::new(&release), Path::new(&artifact)) {
        Ok(sha) => {
            println!("{sha}");
            exit(0);
        }
        Err(problems) => {
            for problem in &problems {
                eprintln!("verify-release: {problem}");
            }
            eprintln!("RELEASE_VERIFY: FAIL reasons={}", problems.len());
            exit(1);
        }
    }
}

pub(super) fn cmd_flatpak_path(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("flatpak-path", &e),
    };
    let release = flags
        .get("release-receipt")
        .cloned()
        .unwrap_or_else(|| DEFAULT_RELEASE_RECEIPT.to_string());
    match declared_flatpak_path(Path::new(&release)) {
        Ok(Some(path)) => {
            println!("{path}");
            exit(0);
        }
        Ok(None) => exit(3),
        Err(e) => {
            eprintln!("flatpak-path: cannot read {release}: {e}");
            exit(1);
        }
    }
}

pub(super) fn cmd_certify(args: &[String]) {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => die_usage("certify", &e),
    };
    let artifact = flags
        .get("artifact")
        .cloned()
        .unwrap_or_else(|| DEFAULT_ARTIFACT.to_string());
    let build_receipt = flags
        .get("build-receipt")
        .cloned()
        .unwrap_or_else(|| DEFAULT_BUILD_RECEIPT.to_string());
    let long_receipt = flags
        .get("long-receipt")
        .cloned()
        .unwrap_or_else(|| DEFAULT_OUT.to_string());
    let text_receipt = flags
        .get("text-receipt")
        .cloned()
        .unwrap_or_else(|| DEFAULT_TEXT_RECEIPT.to_string());
    let out = flags
        .get("out")
        .cloned()
        .unwrap_or_else(|| DEFAULT_RELEASE_RECEIPT.to_string());
    let strict = flags.contains_key("strict");

    let release_receipt = evaluate_certification(
        Path::new(&artifact),
        Path::new(&build_receipt),
        Path::new(&long_receipt),
        Path::new(&text_receipt),
        strict,
    );
    let json = match serde_json::to_string_pretty(&release_receipt) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("certify: failed to serialize release receipt: {e}");
            exit(1);
        }
    };
    if let Err(e) = write_file(&out, &json) {
        eprintln!("certify: failed to write {out}: {e}");
        exit(1);
    }
    if release_receipt.status == "CERTIFIED" {
        println!(
            "CERTIFIED: PASS log={out} sha256={}",
            release_receipt.artifacts.artifact_sha256
        );
        exit(0);
    }
    eprintln!(
        "REJECTED: FAIL log={out} reasons={}",
        release_receipt.reasons.join("; ")
    );
    exit(1);
}
