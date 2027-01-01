// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use crate::standalone::colors::Colorize;

// DESIGN NOTE: The functions below write to stdout/stderr directly — the
// `NamLogger` backend is initialized before parsing, but `print_help` and
// `exit_with_error` are the canonical CLI surface and print unconditionally.
// This is standard POSIX practice for command-line tools.

/// Writes `text` to stdout, ignoring `BrokenPipe` (downstream closed) while
/// returning any other I/O error (`EIO`, `ENOSPC`, etc.).
pub fn try_write_stdout(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match lock.write_all(text.as_bytes()).and_then(|()| lock.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

/// Writes `text` to stdout, tolerating a closed pipe (`BrokenPipe`) instead of
/// panicking, and exiting non-zero on real output errors (`EIO`, `ENOSPC`).
pub fn write_stdout(text: &str) {
    if let Err(err) = try_write_stdout(text) {
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("Error writing to stdout: {err}\n"),
        );
        std::process::exit(crate::standalone::exit::EXIT_GENERIC);
    }
}

/// Displays a styled *argument* error and exits with the usage code
/// ([`ExitKind::Usage`](crate::standalone::exit::ExitKind::Usage)).
///
/// Argument errors keep their own wording because they are the only failures
/// where reading the help screen is the remediation; runtime failures use
/// [`exit_runtime_error`](crate::standalone::exit::exit_runtime_error) instead.
pub fn exit_with_error(msg: impl std::fmt::Display) -> ! {
    eprintln!("{} {}", "❌ Argument error:".red().bold(), msg);
    eprintln!("{}", "👉 Use '-h' to show the help screen".yellow());
    std::process::exit(crate::standalone::exit::ExitKind::Usage.code());
}
