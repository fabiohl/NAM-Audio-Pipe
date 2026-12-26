// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Thin public wrappers for internal parsers exercised by external harnesses.

/// Formats an already-decoded PipeWire log event into a `log::Level` and message string.
pub fn render_decoded_pipewire_log(
    level: u32,
    topic_str: &str,
    file_str: &str,
    line: i32,
    msg: &str,
) -> (log::Level, String) {
    crate::standalone::pw_host::log_redirect::render_decoded_pipewire_log(
        level, topic_str, file_str, line, msg,
    )
}

/// Parses the default sink name from raw `pw-metadata` stdout bytes.
pub fn parse_sink_name_from_metadata(raw_stdout: &[u8]) -> Option<String> {
    crate::standalone::rt_setup::pm_qos::parse_sink_name_from_metadata(raw_stdout)
}
