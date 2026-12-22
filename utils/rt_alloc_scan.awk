# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#
# rt_alloc_scan.awk — fail-closed static scanner for RT-path allocations in NAM-Audio-Pipe.
#
# Usage: awk -f utils/rt_alloc_scan.awk <file.rs>...
#
# Flags heap-allocating or RT-hostile patterns in the PipeWire real-time sources
# (`src/standalone/pw_host/rt_callback/`, `src/standalone/pw_host/output_pw/`,
# `src/recording/pool.rs`). Excluded from the scan:
#   - `#[cfg(test)]` modules (the test half of a file is never on the RT path).
#   - text inside string literals, line comments and block comments.
#   - sibling `*_test.rs` files: the caller filters them (repo convention: test
#     modules are included via `#[cfg(test)] #[path = "..."] mod`).
#
# Exit status: 0 when the scanned code is clean, 1 when any pattern matches
# (fail-closed). This is the SOURCE-level half of the zero-alloc contract; the
# binary-level half is `utils/dsp-hotpath-filter.py` driven by
# `utils/codegen-profile.json`, and the dynamic half is the heap-audit lane.
# Textual matching cannot follow transitive allocations: any new heap API on the
# audio thread must be added to the pattern list below.

BEGIN {
    patterns[1]  = "Box::new"
    patterns[2]  = "Box::leak"
    patterns[3]  = "Box::into_raw"
    patterns[4]  = "into_boxed_(str|slice)"
    patterns[5]  = "Vec::new"
    patterns[6]  = "Vec::with_capacity"
    patterns[7]  = "vec!"
    patterns[8]  = "with_capacity"
    patterns[9]  = "format!"
    patterns[10] = "String::new"
    patterns[11] = "to_string\\("
    patterns[12] = "to_owned\\("
    patterns[13] = "Arc::new"
    patterns[14] = "Rc::new"
    patterns[15] = "HashMap"
    patterns[16] = "BTreeMap"
    patterns[17] = "HashSet"
    patterns[18] = "BTreeSet"
    patterns[19] = "VecDeque"
    patterns[20] = "collect\\(\\)"
    patterns[21] = "Box<dyn"
    patterns[22] = "std::mem::take"
    patterns[23] = "drop_in_place"
    patterns[24] = "println!|eprintln!|print!|eprint!"
    patterns[25] = "log::(error|warn|info|debug|trace)!|\\b(error|warn|info|debug|trace)!\\("
    patterns[26] = "take_slimmable_rebuild"
    patterns[27] = "peek_slimmable_rebuild"
    patterns[28] = "confirm_slimmable_rebuild"
    patterns[29] = "wavenet_slimmable_targets"
    patterns[30] = "set_wavenet_full_ch\\("
    patterns[31] = "set_wavenet_slimmable_info"
    N = 31
    matches = ""
}

# Returns `line` with string literals, line comments and block comments blanked
# so brace counting and pattern matching ignore their contents.
function stripped(line,    out, i, n, c, in_str) {
    out = ""
    n = length(line)
    in_str = 0
    for (i = 1; i <= n; i++) {
        c = substr(line, i, 1)
        if (in_block_cm) {
            if (c == "*" && substr(line, i + 1, 1) == "/") { in_block_cm = 0; i++ }
            out = out " "
            continue
        }
        if (in_str) {
            if (c == "\\") { i++; out = out "  "; continue }
            if (c == "\"") in_str = 0
            out = out " "
            continue
        }
        if (c == "\"") { in_str = 1; out = out " "; continue }
        if (c == "/" && substr(line, i + 1, 1) == "/") break
        if (c == "/" && substr(line, i + 1, 1) == "*") { in_block_cm = 1; i++; out = out "  "; continue }
        out = out c
    }
    return out
}

# Counts `{`/`}` of a stripped line into `region_depth`, marking `seen_open`
# once the test module's opening brace has been observed.
function depth_count(s,    i, n, c) {
    n = length(s)
    for (i = 1; i <= n; i++) {
        c = substr(s, i, 1)
        if (c == "{") { region_depth++; seen_open = 1 }
        else if (c == "}" && seen_open) region_depth--
    }
}

function scan(line,    i) {
    for (i = 1; i <= N; i++) {
        if (line ~ patterns[i]) {
            matches = matches sprintf("%s:%d: %s\n            %s\n", FILENAME, FNR, patterns[i], line)
            return 1
        }
    }
    return 0
}

FNR == 1 {
    skipping = 0
    pending_test = 0
    region_depth = 0
    seen_open = 0
    in_block_cm = 0
}

function begin_skip(s) {
    skipping = 1
    region_depth = 0
    seen_open = 0
    depth_count(s)
    if (seen_open && region_depth <= 0) skipping = 0
    if (!seen_open && s ~ /;[ \t]*$/) skipping = 0
}

{
    s = stripped($0)

    if (skipping == 1) {
        depth_count(s)
        if (seen_open && region_depth <= 0) skipping = 0
        next
    }

    if (pending_test == 1) {
        if ($0 ~ /^[ \t]*#\[/ || $0 ~ /^[ \t]*$/) next
        pending_test = 0
        begin_skip(s)
        next
    }
    if ($0 ~ /^[ \t]*#\[cfg\((test\)|any\(test[,)])/) {
        pending_test = 1
        next
    }

    # Whitelisted off-RT constructor: `RecordingPool::new` runs once at recorder
    # setup, before any stream exists; its `Arc`/`Box` allocations are off-RT.
    if (FILENAME ~ /recording\/pool\.rs$/ && $0 ~ /^[ \t]*pub fn new\(\) -> Self \{/) {
        begin_skip(s)
        next
    }

    scan(s)
}

END {
    if (matches != "") {
        printf "%s", matches
        exit 1
    }
}
