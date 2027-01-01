// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Receipt tooling for the NAM-Audio-Pipe QA and release chain.
//!
//! `utils/tests-long.sh` appends one machine-readable line per completed phase
//! to `target/logs/long-audit-receipt.jsonl` using the engine receipt schema;
//! the human-readable `target/logs/long-receipt.txt` remains the derived view.
//! The suite-level `overall` line is derived in Rust by `summary`.
//!
//! `build-receipt` emits `target/dist/build-receipt.json` (artifact SHA, engine
//! provenance from `Cargo.lock`, PGO/BOLT evidence); `certify` reconciles that
//! receipt with the strict long audit and writes `release-receipt.json`.
//!
//! Subcommands: `append`, `summary`, `validate [--strict]`, `pgo-check`,
//! `bolt-proof`, `build-receipt`, `build-status`, `certify`, `verify-artifact`,
//! `verify-release`, `flatpak-path`.
//! Exit codes: 0 success; 1 I/O or verification error; 2 usage error;
//! 3 `flatpak-path` when the release declares no bundle.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::exit;

use nam_audio_pipe::receipt::LONG_ROSTER;

#[path = "pipe_long_receipt/append.rs"]
mod append;
#[path = "pipe_long_receipt/build_receipt.rs"]
mod build_receipt;
#[path = "pipe_long_receipt/release.rs"]
mod release;

use append::{cmd_append, cmd_summary, cmd_validate};
use build_receipt::{cmd_build_receipt, cmd_build_status, cmd_engine_check};
use release::{
    cmd_ceremony_proof, cmd_certify, cmd_flatpak_path, cmd_pgo_check, cmd_verify_artifact,
    cmd_verify_release,
};

const DEFAULT_OUT: &str = "target/logs/long-audit-receipt.jsonl";
const VALUE_LESS_FLAGS: &[&str] = &["strict", "verify-engine"];
const DEFAULT_ARTIFACT: &str = "target/dist/nam-audio-pipe";
const DEFAULT_BUILD_RECEIPT: &str = "target/dist/build-receipt.json";
const DEFAULT_RELEASE_RECEIPT: &str = "target/dist/release-receipt.json";
const DEFAULT_TEXT_RECEIPT: &str = "target/logs/long-receipt.txt";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        print_help();
        exit(2);
    }
    match args[0].as_str() {
        "append" => cmd_append(&args[1..]),
        "summary" => cmd_summary(&args[1..]),
        "validate" => cmd_validate(&args[1..]),
        "pgo-check" => cmd_pgo_check(&args[1..]),
        "ceremony-proof" => cmd_ceremony_proof(&args[1..]),
        "bolt-proof" => cmd_ceremony_proof(&args[1..]),
        "build-receipt" => cmd_build_receipt(&args[1..]),
        "build-status" => cmd_build_status(&args[1..]),
        "engine-check" => cmd_engine_check(&args[1..]),
        "certify" => cmd_certify(&args[1..]),
        "verify-artifact" => cmd_verify_artifact(&args[1..]),
        "verify-release" => cmd_verify_release(&args[1..]),
        "flatpak-path" => cmd_flatpak_path(&args[1..]),
        "-h" | "--help" => {
            print_help();
            exit(0);
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            print_help();
            exit(2);
        }
    }
}

fn print_help() {
    println!("NAM-Audio-Pipe Long-Audit Receipt (unified engine schema)");
    println!("Usage:");
    println!("  pipe_long_receipt append --phase-id <id> --name <name> --status <STATUS>");
    println!("                      --duration-ms <ms> [--tests-executed <n>] [--log <path>]");
    println!("                      [--gaps <a,b,...>] [--out <file>] [--fail-reason <text>]");
    println!("                      [--oracle-sha256 <hex>] [--fixture-sha256 <hex>]");
    println!("                      [--artifact-sha256 <hex>]");
    println!("  pipe_long_receipt append --phase-id <id> --name <name> --from-log <path>");
    println!("                      --duration-ms <ms> [--rc <n>] [--require <a|b[*][:min],...>]");
    println!("                      [--require-target <tests/x.rs,...>] [--gaps <a,b,...>]");
    println!("                      [--out <file>] [--artifact-sha256 <hex>]");
    println!("  pipe_long_receipt summary [--out <file>]");
    println!("  pipe_long_receipt validate [--out <file>] [--strict]");
    println!("  pipe_long_receipt pgo-check --receipt <file>");
    println!(
        "  pipe_long_receipt ceremony-proof --receipt <file> [--git-sha <sha>] [--lock-sha <sha>] [--engine-commit <sha>] [--verify-engine]"
    );
    println!(
        "  pipe_long_receipt build-receipt --artifact <path> [--out <file>] [--strict] [options...]"
    );
    println!("  pipe_long_receipt build-status --receipt <file> [--run-id <id>]");
    println!("  pipe_long_receipt engine-check [--cargo-lock <path>] [--strict]");
    println!(
        "  pipe_long_receipt certify [--artifact <path>] [--build-receipt <path>] [--long-receipt <path>] [--text-receipt <path>] [--out <file>] [--strict]"
    );
    println!("  pipe_long_receipt verify-artifact --out <file> --artifact <path>");
    println!(
        "  pipe_long_receipt verify-release [--release-receipt <path>] [--artifact <path>]   (prints artifact SHA-256)"
    );
    println!(
        "  pipe_long_receipt flatpak-path [--release-receipt <path>]   (exit 3 when no bundle)"
    );
    println!();
    println!(
        "Status values: PASSED, FAILED, SKIPPED, INCONCLUSIVE, SKIP_CAPABILITY, NOT_RUN, SIMULATED"
    );
    println!(
        "append exit codes: 0 PASSED, 10 SKIPPED (GAP lines on stdout), 11 FAILED, other = I/O or usage"
    );
    println!("Canonical roster: {}", LONG_ROSTER.join(", "));
    println!("Default output file: {DEFAULT_OUT}");
}

fn parse_flags(args: &[String]) -> Result<std::collections::HashMap<String, String>, String> {
    let mut flags = std::collections::HashMap::new();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let name = flag.strip_prefix("--").unwrap_or(flag.as_str()).to_string();
        if name.is_empty() {
            return Err(format!("{flag}: expected a flag name"));
        }
        if VALUE_LESS_FLAGS.contains(&name.as_str()) {
            flags.insert(name, String::new());
            continue;
        }
        let value = iter
            .next()
            .ok_or_else(|| format!("{flag} requires a value"))?;
        flags.insert(name, value.clone());
    }
    Ok(flags)
}

fn required<'a>(
    flags: &'a std::collections::HashMap<String, String>,
    name: &str,
) -> Result<&'a String, String> {
    flags
        .get(name)
        .ok_or_else(|| format!("missing required flag --{name}"))
}

fn split_list(value: Option<&String>) -> Vec<String> {
    value
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn ensure_parent_dir(out: &str) -> std::io::Result<()> {
    if let Some(parent) = Path::new(out).parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn append_line(out: &str, line: &str) -> std::io::Result<()> {
    ensure_parent_dir(out)?;
    let mut file = OpenOptions::new().create(true).append(true).open(out)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")
}

fn write_file(out: &str, content: &str) -> std::io::Result<()> {
    ensure_parent_dir(out)?;
    fs::write(out, content)
}

fn die_usage(subcommand: &str, message: &str) -> ! {
    eprintln!("{subcommand}: {message}");
    eprintln!("Run `pipe_long_receipt --help` for usage.");
    exit(2);
}
