// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nam_audio_pipe::standalone::cabinet::{CabAssetKind, parse_and_validate_cab_nam};

// First byte bit 0 selects .nam (0) vs .namb (1).
fuzz_target!(|data: &[u8]| {
    let Some((&flags, payload)) = data.split_first() else {
        return;
    };
    let kind = if (flags & 1) == 0 {
        CabAssetKind::NamModel
    } else {
        CabAssetKind::NambModel
    };
    let _ = parse_and_validate_cab_nam(payload, kind);
});
