// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Fail-closed validation and cell reconciliation for the PGO coverage matrix receipt.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const MIN_TOTAL_BLOCKS: u64 = 1000;
const MIN_CELL_BLOCKS: u64 = 4;
const TOPOLOGIES: [&str; 3] = ["wavenet_a1", "wavenet_a2", "lstm"];
const OPTIONAL_TOPOLOGIES: [&str; 1] = ["other"];
const DSP_GROUPS: [&str; 6] = [
    "resampler",
    "inference",
    "oversample",
    "cabsim",
    "bridge",
    "recording",
];
const MATRIX_DIMENSIONS: [(&str, &[&str]); 6] = [
    ("rates", &["44100", "48000", "96000"]),
    ("quantums", &["32", "64", "128", "256", "512", "1024"]),
    ("oversampling", &["Off", "2x", "4x"]),
    ("cabsim", &["ir", "bypass"]),
    ("recording", &["no", "yes"]),
    ("gate", &["on", "off"]),
];

struct PgoCellTotals {
    topo_blocks: BTreeMap<&'static str, u64>,
    min_blocks: BTreeMap<&'static str, u64>,
    min_frames: BTreeMap<&'static str, u64>,
    group_min_frames: BTreeMap<(&'static str, &'static str), u64>,
    cov: BTreeMap<&'static str, BTreeMap<String, u64>>,
    present_optional: Vec<&'static str>,
}

fn get_u64(doc: &serde_json::Value, path: &[&str]) -> u64 {
    let mut node = doc;
    for key in path {
        node = match node.get(*key) {
            Some(v) => v,
            None => return 0,
        };
    }
    node.as_u64().unwrap_or(0)
}

fn cell_u64(cell: &serde_json::Value, key: &str, idx: usize) -> Result<u64, String> {
    cell.get(key)
        .and_then(|v| v.as_u64())
        .ok_or_else(|| format!("PGO cell[{idx}] is missing valid integer field '{key}'"))
}

fn cell_str<'a>(cell: &'a serde_json::Value, key: &str, idx: usize) -> Result<&'a str, String> {
    cell.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("PGO cell[{idx}] is missing valid string field '{key}'"))
}

fn check_known_topology_keys(
    doc: &serde_json::Value,
    path: &[&str],
    label: &str,
    present_optional: &[&str],
) -> Result<(), String> {
    let mut node = doc;
    for key in path {
        node = match node.get(*key) {
            Some(v) => v,
            None => return Ok(()),
        };
    }
    let obj = node
        .as_object()
        .ok_or_else(|| format!("PGO {label} must be a JSON object"))?;
    for key in obj.keys() {
        if TOPOLOGIES.contains(&key.as_str()) {
            continue;
        }
        if OPTIONAL_TOPOLOGIES.contains(&key.as_str()) {
            if !present_optional.contains(&key.as_str()) {
                return Err(format!(
                    "PGO {label} declares topology '{key}' with no matching cells"
                ));
            }
            continue;
        }
        return Err(format!("PGO {label} declares unknown topology '{key}'"));
    }
    Ok(())
}

fn collect_pgo_cell_totals(cells: &[serde_json::Value]) -> Result<PgoCellTotals, String> {
    let mut topo_blocks: BTreeMap<&'static str, u64> = TOPOLOGIES
        .iter()
        .chain(OPTIONAL_TOPOLOGIES.iter())
        .map(|&t| (t, 0))
        .collect();
    let mut min_blocks: BTreeMap<&'static str, u64> = TOPOLOGIES
        .iter()
        .chain(OPTIONAL_TOPOLOGIES.iter())
        .map(|&t| (t, u64::MAX))
        .collect();
    let mut min_frames: BTreeMap<&'static str, u64> = TOPOLOGIES
        .iter()
        .chain(OPTIONAL_TOPOLOGIES.iter())
        .map(|&t| (t, u64::MAX))
        .collect();
    let mut group_min_frames: BTreeMap<(&'static str, &'static str), u64> = BTreeMap::new();
    let mut cov: BTreeMap<&'static str, BTreeMap<String, u64>> = MATRIX_DIMENSIONS
        .iter()
        .map(|&(dim, vals)| {
            (
                dim,
                vals.iter()
                    .map(|&v| (v.to_string(), 0u64))
                    .collect::<BTreeMap<_, _>>(),
            )
        })
        .collect();

    for (idx, cell) in cells.iter().enumerate() {
        let topology = cell_str(cell, "topology", idx)?;
        let Some(&canonical_topo) = TOPOLOGIES
            .iter()
            .chain(OPTIONAL_TOPOLOGIES.iter())
            .find(|&&t| t == topology)
        else {
            return Err(format!(
                "PGO cell[{idx}] declares unknown topology '{topology}'"
            ));
        };
        let blocks = cell_u64(cell, "blocks", idx)?;
        if blocks < MIN_CELL_BLOCKS {
            return Err(format!(
                "PGO cell[{idx}] topology '{canonical_topo}' blocks={blocks} (required >= {MIN_CELL_BLOCKS})"
            ));
        }
        let frames = cell_u64(cell, "frames", idx)?;
        if frames == 0 {
            return Err(format!("PGO cell[{idx}] advanced 0 frames"));
        }

        let rate = cell_u64(cell, "rate_hz", idx)?.to_string();
        let quantum = cell_u64(cell, "quantum_frames", idx)?.to_string();
        let os = cell_str(cell, "oversampling", idx)?;
        let cabsim = cell_str(cell, "cabsim", idx)?;
        let recording = cell_str(cell, "recording", idx)?;
        let gate = cell_str(cell, "gate", idx)?;

        for (dim, val) in [
            ("rates", rate.as_str()),
            ("quantums", quantum.as_str()),
            ("oversampling", os),
            ("cabsim", cabsim),
            ("recording", recording),
            ("gate", gate),
        ] {
            let bucket = cov
                .get_mut(dim)
                .and_then(|m| m.get_mut(val))
                .ok_or_else(|| {
                    format!("PGO cell[{idx}] has unknown value '{val}' for dimension '{dim}'")
                })?;
            *bucket = bucket
                .checked_add(blocks)
                .ok_or_else(|| format!("PGO coverage overflow on '{dim}={val}'"))?;
        }

        let topo_total = topo_blocks
            .get_mut(canonical_topo)
            .expect("topology bucket");
        *topo_total = topo_total
            .checked_add(blocks)
            .ok_or_else(|| format!("PGO topology_blocks overflow on '{canonical_topo}'"))?;

        let mb = min_blocks.get_mut(canonical_topo).expect("min_blocks");
        *mb = (*mb).min(blocks);
        let mf = min_frames.get_mut(canonical_topo).expect("min_frames");
        *mf = (*mf).min(frames);

        for (group, field, only_positive) in [
            ("resampler", "resampler_frames", false),
            ("inference", "inference_frames", false),
            ("bridge", "bridge_frames", false),
            ("oversample", "oversample_frames", true),
            ("cabsim", "cabsim_frames", true),
            ("recording", "recording_frames", true),
        ] {
            let g_frames = cell_u64(cell, field, idx)?;
            if only_positive && g_frames == 0 {
                continue;
            }
            let slot = group_min_frames.entry((group, canonical_topo)).or_insert(0);
            if *slot == 0 || g_frames < *slot {
                *slot = g_frames;
            }
        }
    }

    let present_optional: Vec<&'static str> = OPTIONAL_TOPOLOGIES
        .iter()
        .copied()
        .filter(|&t| min_blocks[t] != u64::MAX)
        .collect();

    Ok(PgoCellTotals {
        topo_blocks,
        min_blocks,
        min_frames,
        group_min_frames,
        cov,
        present_optional,
    })
}

fn check_all_topology_keys(
    doc: &serde_json::Value,
    present_optional: &[&str],
) -> Result<(), String> {
    check_known_topology_keys(
        doc,
        &["topology_blocks"],
        "topology_blocks",
        present_optional,
    )?;
    check_known_topology_keys(
        doc,
        &["coverage", "topologies"],
        "coverage.topologies",
        present_optional,
    )?;
    check_known_topology_keys(
        doc,
        &["progress", "min_blocks_per_topology"],
        "progress.min_blocks_per_topology",
        present_optional,
    )?;
    check_known_topology_keys(
        doc,
        &["progress", "min_frames_per_topology"],
        "progress.min_frames_per_topology",
        present_optional,
    )?;
    for group in DSP_GROUPS {
        check_known_topology_keys(
            doc,
            &["progress", "groups", group, "min_frames_per_topology"],
            &format!("progress.groups.{group}.min_frames_per_topology"),
            present_optional,
        )?;
    }
    Ok(())
}

fn verify_topology_totals(doc: &serde_json::Value, totals: &PgoCellTotals) -> Result<(), String> {
    for topology in TOPOLOGIES.iter().chain(totals.present_optional.iter()) {
        let actual_total = totals.topo_blocks[topology];
        let declared_total = get_u64(doc, &["topology_blocks", topology]);
        if declared_total != actual_total {
            return Err(format!(
                "PGO topology_blocks['{topology}'] mismatch: declared {declared_total}, cells sum {actual_total}"
            ));
        }
        if doc
            .get("coverage")
            .and_then(|c| c.get("topologies"))
            .is_some()
        {
            let declared_cov = get_u64(doc, &["coverage", "topologies", topology]);
            if declared_cov != actual_total {
                return Err(format!(
                    "PGO coverage.topologies['{topology}'] mismatch: declared {declared_cov}, cells sum {actual_total}"
                ));
            }
        }
        let actual_min_blocks = totals.min_blocks[topology];
        if actual_min_blocks == u64::MAX {
            return Err(format!(
                "PGO receipt has no cells for topology '{topology}'"
            ));
        }
        if actual_min_blocks < MIN_CELL_BLOCKS {
            return Err(format!(
                "topology '{topology}' min cell blocks = {actual_min_blocks} (required >= {MIN_CELL_BLOCKS})"
            ));
        }
        let declared_min_blocks = get_u64(doc, &["progress", "min_blocks_per_topology", topology]);
        if declared_min_blocks != actual_min_blocks {
            return Err(format!(
                "PGO min_blocks_per_topology['{topology}'] mismatch: declared {declared_min_blocks}, cells min {actual_min_blocks}"
            ));
        }
        let actual_min_frames = totals.min_frames[topology];
        if actual_min_frames == 0 {
            return Err(format!("topology '{topology}' advanced 0 frames"));
        }
        let declared_min_frames = get_u64(doc, &["progress", "min_frames_per_topology", topology]);
        if declared_min_frames != actual_min_frames {
            return Err(format!(
                "PGO min_frames_per_topology['{topology}'] mismatch: declared {declared_min_frames}, cells min {actual_min_frames}"
            ));
        }
        for group in DSP_GROUPS {
            let actual_group = totals
                .group_min_frames
                .get(&(group, *topology))
                .copied()
                .unwrap_or(0);
            if actual_group == 0 {
                return Err(format!(
                    "DSP group '{group}' advanced 0 frames for topology '{topology}'"
                ));
            }
            let declared_group = get_u64(
                doc,
                &[
                    "progress",
                    "groups",
                    group,
                    "min_frames_per_topology",
                    topology,
                ],
            );
            if declared_group != actual_group {
                return Err(format!(
                    "PGO group '{group}' min_frames for '{topology}' mismatch: declared {declared_group}, cells min {actual_group}"
                ));
            }
        }
    }
    Ok(())
}

fn verify_coverage_totals(
    doc: &serde_json::Value,
    cov: &BTreeMap<&'static str, BTreeMap<String, u64>>,
) -> Result<(), String> {
    for (dim, required) in MATRIX_DIMENSIONS {
        for val in required {
            let actual = cov[dim][*val];
            let declared = get_u64(doc, &["coverage", dim, val]);
            if declared != actual {
                return Err(format!(
                    "PGO coverage['{dim}']['{val}'] mismatch: declared {declared}, cells sum {actual}"
                ));
            }
        }
    }
    Ok(())
}

fn reconcile_pgo_cells(doc: &serde_json::Value) -> Result<(), String> {
    let cells = doc
        .get("cells")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "PGO receipt is missing 'cells' array".to_string())?;
    if cells.is_empty() {
        return Err("PGO receipt 'cells' array is empty".to_string());
    }

    let totals = collect_pgo_cell_totals(cells)?;
    check_all_topology_keys(doc, &totals.present_optional)?;
    verify_topology_totals(doc, &totals)?;
    verify_coverage_totals(doc, &totals.cov)
}

/// Fail-closed validation of the PGO coverage matrix receipt.
///
/// Mirrors the worked contract of `pgo_workload`: every topology must advance
/// at least `MIN_TOTAL_BLOCKS` and `MIN_CELL_BLOCKS` per matrix cell, every
/// DSP group must advance frames, every matrix dimension value must be
/// exercised, no mandatory stage may be skipped, and individual `cells` must
/// reconcile against every declared aggregate without rejecting legitimate
/// duplicate dimension tuples from distinct models.
pub fn validate_pgo_matrix<P: AsRef<Path>>(path: P) -> Result<String, String> {
    let path = path.as_ref();
    let content = fs::read_to_string(path)
        .map_err(|e| format!("cannot read PGO receipt {}: {e}", path.display()))?;
    let doc: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| format!("cannot parse PGO receipt {}: {e}", path.display()))?;
    if doc.get("schema_version").and_then(|v| v.as_u64()) != Some(2) {
        return Err("PGO receipt schema_version must be 2 (matrix)".to_string());
    }
    for topology in TOPOLOGIES {
        let total = get_u64(&doc, &["topology_blocks", topology]);
        if total < MIN_TOTAL_BLOCKS {
            return Err(format!(
                "topology '{topology}' total blocks = {total} (required >= {MIN_TOTAL_BLOCKS})"
            ));
        }
        let min_cell = get_u64(&doc, &["progress", "min_blocks_per_topology", topology]);
        if min_cell < MIN_CELL_BLOCKS {
            return Err(format!(
                "topology '{topology}' min cell blocks = {min_cell} (required >= {MIN_CELL_BLOCKS})"
            ));
        }
        let frames = get_u64(&doc, &["progress", "min_frames_per_topology", topology]);
        if frames == 0 {
            return Err(format!("topology '{topology}' advanced 0 frames"));
        }
        for group in DSP_GROUPS {
            let group_frames = get_u64(
                &doc,
                &[
                    "progress",
                    "groups",
                    group,
                    "min_frames_per_topology",
                    topology,
                ],
            );
            if group_frames == 0 {
                return Err(format!(
                    "DSP group '{group}' advanced 0 frames for topology '{topology}'"
                ));
            }
        }
    }
    for (dimension, required) in MATRIX_DIMENSIONS {
        for value in required {
            if get_u64(&doc, &["coverage", dimension, value]) == 0 {
                return Err(format!(
                    "matrix dimension '{dimension}' value '{value}' was not exercised"
                ));
            }
        }
    }
    if doc.get("no_stage_skipped").and_then(|v| v.as_bool()) != Some(true) {
        return Err("no_stage_skipped is not true; a mandatory DSP stage was skipped".to_string());
    }
    reconcile_pgo_cells(&doc)?;
    Ok(format!(
        "PGO matrix valid: topologies={} cells_min={MIN_CELL_BLOCKS} blocks_min={MIN_TOTAL_BLOCKS}",
        TOPOLOGIES.join(",")
    ))
}
