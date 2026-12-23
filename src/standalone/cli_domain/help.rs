// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use crate::standalone::cli_domain::output::write_stdout;
use crate::standalone::colors::Colorize;

/// Column where option descriptions begin in [`render_help`].
const HELP_DESC_COL: usize = 34;

fn write_help_section(out: &mut String, title: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "\n{}", title.yellow().bold());
}

fn write_help_option(out: &mut String, flag: &str, desc_lines: &[&str]) {
    use std::fmt::Write as _;
    let Some((first, rest)) = desc_lines.split_first() else {
        let _ = writeln!(out, "{flag}");
        return;
    };
    let flag_len = flag.chars().count();
    if flag_len + 2 <= HELP_DESC_COL {
        let pad = HELP_DESC_COL - flag_len;
        let _ = writeln!(out, "{flag}{:pad$}{first}", "");
    } else {
        let _ = writeln!(out, "{flag}");
        let _ = writeln!(out, "{:HELP_DESC_COL$}{first}", "");
    }
    for line in rest {
        let _ = writeln!(out, "{:HELP_DESC_COL$}{line}", "");
    }
}

/// Renders the formatted CLI help text.
pub fn render_help() -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let engine_version = neural_amp_modeler_rs::SystemSnapshot::capture().version;
    let _ = writeln!(
        out,
        "{}",
        format!(
            "🎸 NAM-Audio-Pipe v{} — Neural Amp Modeler (engine v{})",
            env!("CARGO_PKG_VERSION"),
            engine_version,
        )
        .bright_green()
        .bold()
    );

    write_help_section(&mut out, "Usage:");
    let _ = writeln!(out, "  nam-audio-pipe [OPTIONS]");

    write_help_section(&mut out, "Model & Cabinet:");
    write_help_option(
        &mut out,
        "  -m, --model <FILE>",
        &["Path to neural amp model (.nam or .namb); supports ~ and ../"],
    );
    write_help_option(
        &mut out,
        "  -c, --cab <FILE>",
        &[
            "Path to cabinet asset (.wav IR, or 1x1 / 1x2 .nam/.namb model);",
            "neural cabs run at unity gain; supports ~ and ../",
        ],
    );
    write_help_option(
        &mut out,
        "      --cab-bypass",
        &[
            "Bypass cabinet stage while preserving loaded asset and constant",
            "SPA latency (zero-click dry delay alignment)",
        ],
    );
    write_help_option(
        &mut out,
        "      --cab-optional",
        &[
            "Continue without cabinet if --cab is missing or fails to load",
            "(default: cab load error is fatal)",
        ],
    );
    write_help_option(
        &mut out,
        "      --cabsim-partition <N>",
        &[
            "Cab-sim UPOLS partition: 32, 64, 128, or 256 samples; fixes IR",
            "latency (lower = less latency, more CPU) [default: 128]",
        ],
    );
    write_help_option(
        &mut out,
        "      --ir-level-policy <MODE>",
        &[
            "Cab-sim IR gain policy: 'loudness-normalized' (K-weighted LUFS),",
            "'rms' (flat RMS), 'peak-normalized', 'preserved' (1:1 WAV), or",
            "'legacy-nam-plugin' (10^(-18/20) * 48000/fs)",
            "[default: loudness-normalized]",
        ],
    );

    write_help_section(&mut out, "Gain, Calibration & Output:");
    write_help_option(
        &mut out,
        "  -i, --input-gain <DB>",
        &["Input gain in dB [-96.0, 30.0] (e.g. -3.5, 12) [default: 0]"],
    );
    write_help_option(
        &mut out,
        "  -o, --output-gain <DB>",
        &["Output gain in dB [-96.0, 30.0] (e.g. 5.0, -10) [default: 0]"],
    );
    write_help_option(
        &mut out,
        "      --calibrate-input <on|off>",
        &[
            "Compensate ADC input against model 'input_level_dbu' metadata",
            "[default: off]",
        ],
    );
    write_help_option(
        &mut out,
        "      --input-calibration-level <DBU>",
        &[
            "Interface 0 dBFS reference level in dBu [-60.0, 60.0]",
            "[default: 12.0]",
        ],
    );
    write_help_option(
        &mut out,
        "      --dc-blocker <on|off>",
        &["Post-IR 5 Hz DC blocker (f64 TDF-II).", "[default: on]"],
    );
    write_help_option(
        &mut out,
        "      --strict-calibration",
        &[
            "Fail with exit code 3 when requested calibration metadata is",
            "missing (default: warn and fall back to unity)",
        ],
    );
    write_help_option(
        &mut out,
        "      --output-mode <MODE>",
        &[
            "Model output level mode: 'raw', 'normalized' (-18 LUFS), or",
            "'calibrated' (uses 'output_level_dbu') [default: normalized]",
        ],
    );
    write_help_option(
        &mut out,
        "      --output-limit <MODE>",
        &[
            "Hardware playback limit: 'soft-clip' (residual ADAA, zero",
            "latency), 'true-peak' (4x look-ahead), 'clamp' (hard [-1, 1])",
            "or 'off'. --record WAV stays raw and is never limited.",
            "[default: soft-clip]",
        ],
    );

    write_help_section(&mut out, "DSP & Noise Gate:");
    write_help_option(
        &mut out,
        "      --oversample <off|2x|4x>",
        &[
            "Half-band polyphase oversampling (SRI) around the neural stage",
            "for (1,1), dual-mono, and coupled (1,2) topologies;",
            "(2,1)/(2,2) and Linear models degrade to 'off'",
            "[default: off]",
        ],
    );
    write_help_option(
        &mut out,
        "      --activation <MODE>",
        &[
            "Activation math precision: 'standard' (exact) or 'fast'",
            "[default: standard]",
        ],
    );
    write_help_option(
        &mut out,
        "      --slim <auto|full|lite>",
        &[
            "Adaptive Compute model tier ('auto' = downscale under CPU load)",
            "[default: auto]",
        ],
    );
    write_help_option(
        &mut out,
        "      --gate <MODE>",
        &[
            "Noise gate: 'on' (-70 dB), 'off', or threshold in dB",
            "(e.g. -60, -45dB) [default: on]",
        ],
    );
    write_help_option(
        &mut out,
        "      --gate-mode <MODE>",
        &[
            "Gate topology: 'silence' (EcoSilence, CPU-skipping),",
            "'musical' (sidechain-HPF expander) or 'legacy' (C++ parity)",
            "[default: musical]",
        ],
    );

    write_help_section(&mut out, "PipeWire, Audio & Recording:");
    write_help_option(
        &mut out,
        "  -b, --buffer-size <SAMPLES>",
        &[
            "Fixed PipeWire block size: 0 (auto) or power of two in",
            "[16, 8192] (e.g. 64, 256, 512) [default: 256]",
        ],
    );
    write_help_option(
        &mut out,
        "      --cpu <INDEX>",
        &["Pin RT audio thread to an explicit CPU core index"],
    );
    write_help_option(
        &mut out,
        "      --record",
        &["Record processed audio (pre-output-limiter) to a 32-bit float WAV file"],
    );
    write_help_option(
        &mut out,
        "      --record-dir <DIR>",
        &[
            "Directory for WAV captures (created if missing)",
            "[default: $XDG_MUSIC_DIR/NAM-Audio-Pipe, ~/Music/NAM-Audio-Pipe,",
            "or current directory]",
        ],
    );
    write_help_option(
        &mut out,
        "      --fail-fast",
        &["Disable bounded reconnect cycle; exit on first stream failure"],
    );
    write_help_option(
        &mut out,
        "      --reconnect-timeout <SECS>",
        &[
            "Cap per-episode reconnect backoff budget in seconds",
            "[default: 11.75 s over 6 attempts]",
        ],
    );

    write_help_section(&mut out, "Diagnostics & General:");
    write_help_option(
        &mut out,
        "      --diagnose",
        &["Print technical support bundle and exit"],
    );
    write_help_option(
        &mut out,
        "      --diagnose-full",
        &["Print technical support bundle with unredacted paths and exit"],
    );
    write_help_option(
        &mut out,
        "      --pause",
        &["Wait for Enter before exiting --diagnose on a terminal"],
    );
    write_help_option(
        &mut out,
        "      --color <WHEN>",
        &[
            "Colorize output: 'auto' (TTY-based), 'always', or 'never'",
            "[default: auto]",
        ],
    );
    write_help_option(
        &mut out,
        "  -h, --help",
        &["Show this help message and exit"],
    );

    out
}

/// Prints usage instructions and help in the terminal.
pub fn print_help() {
    write_stdout(&render_help());
}
