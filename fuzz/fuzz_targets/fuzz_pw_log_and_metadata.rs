// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nam_audio_pipe::testing::fuzz_hooks::{
    parse_sink_name_from_metadata, render_decoded_pipewire_log,
};

// First byte encodes:
//   - bit 0: 0 => metadata parser, 1 => PipeWire log renderer
//   - bits 1..=3: SPA log level (0..=7)
//   - bits 4..=7: synthetic line offset
fuzz_target!(|data: &[u8]| {
    let Some((&header, payload)) = data.split_first() else {
        return;
    };
    if (header & 1) == 0 {
        let _ = parse_sink_name_from_metadata(payload);
    } else {
        let level = u32::from((header >> 1) & 0x7);
        let line = i32::from(header >> 4);
        let mut parts = payload.splitn(3, |&b| b == 0);
        let topic = String::from_utf8_lossy(parts.next().unwrap_or(&[]));
        let file = String::from_utf8_lossy(parts.next().unwrap_or(&[]));
        let msg = String::from_utf8_lossy(parts.next().unwrap_or(&[]));
        let _ = render_decoded_pipewire_log(level, &topic, &file, line, &msg);
    }
});
