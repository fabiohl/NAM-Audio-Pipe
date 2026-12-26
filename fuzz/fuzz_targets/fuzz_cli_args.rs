// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nam_audio_pipe::standalone::cli::try_parse_args_from;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

const MAX_ARGS: usize = 64;

// Input is NUL-delimited argv tokens (argv[0] is synthesized so every fuzz input
// exercises argument parsing rather than just program-name skipping).
// Raw OsString preserves invalid UTF-8 sequences to fuzz conversion error paths.
fuzz_target!(|data: &[u8]| {
    let mut argv: Vec<OsString> = Vec::with_capacity(8);
    argv.push(OsString::from("nam-audio-pipe"));
    for part in data.split(|&b| b == 0).take(MAX_ARGS) {
        argv.push(OsString::from_vec(part.to_vec()));
    }
    let parser = lexopt::Parser::from_iter(argv);
    let _ = try_parse_args_from(parser);
});
