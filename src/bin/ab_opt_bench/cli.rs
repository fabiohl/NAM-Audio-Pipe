// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! CLI parsing for `ab_opt_bench`.

use std::path::PathBuf;

use nam_audio_pipe::standalone::rt_setup::affinity::select_optimal_cpu;

use super::{
    DEFAULT_BLOCKS, DEFAULT_OS, DEFAULT_QUANTUM, DEFAULT_RATE, DEFAULT_RECEIPT_JSON, DEFAULT_RUNS,
    DEFAULT_WARMUP, MODE_2X, MODE_4X, MODE_OFF,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TopoFilter {
    All,
    A1,
    A2,
    Lstm,
}

#[derive(Debug)]
pub(super) struct Cfg {
    pub variant: String,
    pub runs: usize,
    pub blocks: u64,
    pub warmup: u64,
    pub rate: u32,
    pub quantum: usize,
    pub os: &'static str,
    pub cabsim_ir: bool,
    pub topology: TopoFilter,
    pub receipt_json: PathBuf,
    pub cpu: Option<usize>,
}

impl Default for Cfg {
    fn default() -> Self {
        Self {
            variant: "unset".to_string(),
            runs: DEFAULT_RUNS,
            blocks: DEFAULT_BLOCKS,
            warmup: DEFAULT_WARMUP,
            rate: DEFAULT_RATE,
            quantum: DEFAULT_QUANTUM,
            os: DEFAULT_OS,
            cabsim_ir: true,
            topology: TopoFilter::All,
            receipt_json: PathBuf::from(DEFAULT_RECEIPT_JSON),
            cpu: None,
        }
    }
}

const USAGE: &str = "usage: ab_opt_bench [--variant NAME] [--runs N] [--blocks N] [--warmup N] \
                     [--rate Hz] [--quantum N] [--oversample Off|2x|4x] [--cabsim ir|bypass] \
                     [--topology all|a1|a2|lstm] [--cpu N] [--receipt PATH]";

/// Parses the CLI arguments into a [`Cfg`].
///
/// Returns a typed usage error (never panics) so the caller can report it and
/// exit with the conventional usage status `2`. `--help`/`-h` and `--variant`
/// keep their existing behaviour.
pub(super) fn parse_args_from<I: IntoIterator<Item = String>>(args: I) -> Result<Cfg, String> {
    let mut cfg = Cfg::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--variant" => {
                cfg.variant = args
                    .next()
                    .ok_or_else(|| "--variant <name> requires a value".to_string())?;
            }
            "--runs" => {
                cfg.runs = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--runs requires a numeric value <N>".to_string())?;
            }
            "--blocks" => {
                cfg.blocks = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--blocks requires a numeric value <N>".to_string())?;
            }
            "--warmup" => {
                cfg.warmup = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--warmup requires a numeric value <N>".to_string())?;
            }
            "--rate" => {
                cfg.rate = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--rate requires a numeric value <Hz>".to_string())?;
            }
            "--quantum" => {
                cfg.quantum = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--quantum requires a numeric value <N>".to_string())?;
            }
            "--oversample" => {
                cfg.os = match args.next().as_deref() {
                    Some("Off") => MODE_OFF,
                    Some("2x") => MODE_2X,
                    Some("4x") => MODE_4X,
                    other => return Err(format!("--oversample must be Off|2x|4x, got {other:?}")),
                };
            }
            "--cabsim" => {
                cfg.cabsim_ir = match args.next().as_deref() {
                    Some("ir") => true,
                    Some("bypass") => false,
                    other => return Err(format!("--cabsim must be ir|bypass, got {other:?}")),
                };
            }
            "--topology" => {
                cfg.topology = match args.next().as_deref() {
                    Some("all") => TopoFilter::All,
                    Some("a1") => TopoFilter::A1,
                    Some("a2") => TopoFilter::A2,
                    Some("lstm") => TopoFilter::Lstm,
                    other => {
                        return Err(format!("--topology must be all|a1|a2|lstm, got {other:?}"));
                    }
                };
            }
            "--cpu" => {
                cfg.cpu = args.next().and_then(|v| v.parse().ok());
            }
            "--receipt" => {
                cfg.receipt_json = PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--receipt <path> requires a value".to_string())?,
                );
            }
            "--help" | "-h" => {
                eprintln!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if cfg.runs < 1 {
        return Err("--runs must be >= 1".to_string());
    }
    if cfg.blocks < 1000 {
        return Err("--blocks must be >= 1000".to_string());
    }
    if cfg.cpu.is_none() {
        cfg.cpu = select_optimal_cpu();
    }
    Ok(cfg)
}

/// Parses the process arguments, exiting with status `2` and the usage block on
/// a malformed invocation (never panicking on bad argv).
pub(super) fn parse_args() -> Cfg {
    match parse_args_from(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("ab_opt_bench: {msg}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}
