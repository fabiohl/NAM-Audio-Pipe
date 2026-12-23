// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::path::PathBuf;
use std::process;

use super::{DEFAULT_MIN_BLOCKS_PER_CELL, DEFAULT_TOTAL_SECONDS};

const DEFAULT_RECEIPT_PATH: &str = "target/logs/pgo-workload-receipt.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordArg {
    No,
    Yes,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateArg {
    On,
    Off,
    Both,
}

/// Manual CLI parsing (keeps the profiling harness dependency-free).
#[derive(Debug)]
pub(super) struct Cli {
    pub(super) record: RecordArg,
    pub(super) gate: GateArg,
    pub(super) seconds: f64,
    pub(super) min_blocks: u64,
    pub(super) receipt_path: PathBuf,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            record: RecordArg::Both,
            gate: GateArg::Both,
            seconds: DEFAULT_TOTAL_SECONDS,
            min_blocks: DEFAULT_MIN_BLOCKS_PER_CELL,
            receipt_path: PathBuf::from(DEFAULT_RECEIPT_PATH),
        }
    }
}

pub(super) const USAGE: &str = "usage: pgo_workload [--record|--no-record] [--gate on|off] [--seconds S] \
                     [--min-blocks N] [--receipt PATH]";

/// Parses the CLI arguments into a [`Cli`].
///
/// Returns a typed usage error (never panics) so the caller can report it and
/// exit with the conventional usage status `2`.
pub(super) fn parse_cli_from<I: IntoIterator<Item = String>>(args: I) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--record" => cli.record = RecordArg::Yes,
            "--no-record" => cli.record = RecordArg::No,
            "--gate" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--gate <on|off> requires a value".to_string())?;
                match val.as_str() {
                    "on" => cli.gate = GateArg::On,
                    "off" => cli.gate = GateArg::Off,
                    other => return Err(format!("--gate must be on|off, got {other:?}")),
                }
            }
            "--seconds" => {
                cli.seconds = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--seconds requires a numeric value <S>".to_string())?;
            }
            "--min-blocks" => {
                cli.min_blocks = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--min-blocks requires a numeric value <N>".to_string())?;
            }
            "--receipt" => {
                cli.receipt_path = PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--receipt <path> requires a value".to_string())?,
                );
            }
            "--help" | "-h" => {
                eprintln!("{USAGE}");
                process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if !cli.seconds.is_finite() || cli.seconds <= 0.0 {
        return Err("--seconds must be a finite value > 0".to_string());
    }
    if cli.min_blocks < 1 {
        return Err("--min-blocks must be >= 1".to_string());
    }
    Ok(cli)
}

/// Parses the process arguments, exiting with status `2` and the usage block on
/// a malformed invocation (never panicking on bad argv).
pub(super) fn parse_cli() -> Cli {
    match parse_cli_from(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(msg) => {
            eprintln!("pgo_workload: {msg}");
            eprintln!("{USAGE}");
            process::exit(2);
        }
    }
}
