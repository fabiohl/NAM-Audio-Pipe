// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::decision::TopologyEval;

/// Canonical topology keys evaluated during the A/B optimization ceremony.
pub const TOPOLOGIES: [&str; 3] = ["wavenet_a1", "wavenet_a2", "lstm"];
/// Minimum number of interleaved benchmark runs required per variant.
pub const MIN_RUNS: u64 = 3;
/// Default promotion margin percentage applied when comparing variant cycles.
pub const PROMOTION_MARGIN_PCT: f64 = 1.0;
/// Maximum allowed BOLT max-latency tail regression percentage before falling back to PGO-only.
pub const BOLT_MAX_TAIL_REGRESSION_PCT: f64 = 10.0;
/// Numerical tolerance floor used for floating-point promotion comparisons.
pub const MARGIN_EPSILON: f64 = 1e-9;

/// Per-run latency and frame count metrics extracted from a variant receipt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunMetrics {
    /// 99th-percentile cycle count per processed block.
    pub p99: f64,
    /// Maximum observed cycle count per processed block.
    pub max: f64,
    /// Total frames processed during the measured run.
    pub samples: u64,
}

/// Validates and extracts [`RunMetrics`] from a serialized benchmark run entry.
pub fn run_metrics(r: &Value) -> Option<RunMetrics> {
    let cycles = r.get("cycles")?;
    let p99 = cycles.get("p99")?.as_f64()?;
    let max = cycles.get("max")?.as_f64()?;
    let mean = cycles.get("mean")?.as_f64()?;
    if !p99.is_finite() || !max.is_finite() || !mean.is_finite() {
        return None;
    }
    if p99 <= 0.0 || max <= 0.0 || max < p99 {
        return None;
    }
    let samples = r.get("frames_processed")?.as_u64()?;
    if samples == 0 {
        return None;
    }
    Some(RunMetrics { p99, max, samples })
}

/// Indexes validated run metrics by `(topology, run_index)`, rejecting duplicates or missing values.
pub fn extract_metrics_map(
    runs: &[Value],
    name: &str,
) -> Result<BTreeMap<(String, u64), RunMetrics>, String> {
    let mut map = BTreeMap::new();
    for r in runs {
        let topo = r
            .get("topology")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!("{name} run event is missing a topology"))?;
        let run_idx = r
            .get("run")
            .and_then(Value::as_u64)
            .filter(|run| *run >= 1)
            .ok_or_else(|| format!("{name} run event for topology '{topo}' is missing run"))?;
        let metrics = run_metrics(r).ok_or_else(|| {
            format!(
                "{name} run {run_idx} of topology '{topo}' has non-finite, non-positive or missing cycles/metrics"
            )
        })?;
        if map.insert((topo.to_string(), run_idx), metrics).is_some() {
            return Err(format!(
                "{name} receipt repeats topology '{topo}' run {run_idx}"
            ));
        }
    }
    Ok(map)
}

/// Verifies every `(topology, run_index)` pair is present across `TOPOLOGIES` and `1..=runs`.
pub fn require_full_coverage(
    map: &BTreeMap<(String, u64), RunMetrics>,
    name: &str,
    runs: u64,
) -> Result<(), String> {
    if runs < MIN_RUNS {
        return Err(format!(
            "--runs must be at least {MIN_RUNS} (got {runs}); tail comparison below that is not certifiable"
        ));
    }
    for topo in TOPOLOGIES {
        for run_idx in 1..=runs {
            if !map.contains_key(&(topo.to_string(), run_idx)) {
                return Err(format!(
                    "{name} receipt is missing topology '{topo}' run {run_idx} (INCONCLUSIVE/GAP)"
                ));
            }
        }
    }
    let expected = TOPOLOGIES.len() * runs as usize;
    if map.len() != expected {
        return Err(format!(
            "{name} receipt has {} topology/run pairs, expected exactly {expected}",
            map.len()
        ));
    }
    Ok(())
}

/// Computes the median `(p99, max, mean)` cycle envelope across all run events.
pub fn envelope(runs: &[Value], name: &str, expected: u64) -> Result<(f64, f64, f64), String> {
    let actual = runs.len() as u64;
    if actual < expected {
        return Err(format!(
            "{name} receipt has {actual} run events, expected at least {expected}"
        ));
    }
    let get = |field: &str| {
        median_num(runs, field).ok_or_else(|| format!("{name} receipt is missing cycles.{field}"))
    };
    Ok((get("p99")?, get("max")?, get("mean")?))
}

/// Computes the median of `cycles.<field>` across all provided run entries.
pub fn median_num(runs: &[Value], field: &str) -> Option<f64> {
    if runs.is_empty() {
        return None;
    }
    let mut values: Vec<f64> = runs
        .iter()
        .filter_map(|run| run.get("cycles")?.get(field)?.as_f64())
        .collect();
    if values.len() != runs.len() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    values.get(values.len() / 2).copied()
}

/// Computes the median of `cycles.<field>` filtered to a single `topology`.
pub fn median_topology_num(runs: &[Value], topology: &str, field: &str) -> Option<f64> {
    let mut values: Vec<f64> = runs
        .iter()
        .filter(|r| r.get("topology").and_then(Value::as_str) == Some(topology))
        .filter_map(|run| run.get("cycles")?.get(field)?.as_f64())
        .collect();
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    values.get(values.len() / 2).copied()
}

/// Returns the rounded median cycle count for `cycles.<field>`.
pub fn median_cycles(runs: &[Value], field: &str) -> Option<u64> {
    median_num(runs, field).map(|value| value.round() as u64)
}

/// Computes the median PMU counter `key` for a single `topology` when all runs report availability `"ok"`.
pub fn median_topology_pmu(runs: &[Value], topology: &str, key: &str) -> Option<u64> {
    let topo_runs: Vec<&Value> = runs
        .iter()
        .filter(|r| r.get("topology").and_then(Value::as_str) == Some(topology))
        .collect();
    if topo_runs.is_empty() {
        return None;
    }
    let available = topo_runs.iter().all(|run| {
        run.get("pmu_availability")
            .and_then(|a| a.get(key))
            .and_then(Value::as_str)
            == Some("ok")
    });
    if !available {
        return None;
    }
    let mut values: Vec<u64> = topo_runs
        .iter()
        .filter_map(|run| run.get("pmu")?.get(key)?.as_u64())
        .collect();
    if values.len() != topo_runs.len() {
        return None;
    }
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

/// Computes percentage PMU counter deltas from `from` to `to` for a single `topology`.
pub fn pmu_gains_topology(from: &[Value], to: &[Value], topology: &str) -> Map<String, Value> {
    let mut map = Map::new();
    for key in ["cycles", "instructions", "itlb_misses", "icache_misses"] {
        let new = median_topology_pmu(to, topology, key).map(|v| v as f64);
        let old = median_topology_pmu(from, topology, key).map(|v| v as f64);
        map.insert(key.to_string(), json!(pct(new, old)));
    }
    map
}

/// Computes the median PMU counter `key` across runs when all runs report availability `"ok"`.
pub fn median_pmu(runs: &[Value], key: &str) -> Option<u64> {
    if runs.is_empty() {
        return None;
    }
    let available = runs.iter().all(|run| {
        run.get("pmu_availability")
            .and_then(|a| a.get(key))
            .and_then(Value::as_str)
            == Some("ok")
    });
    if !available {
        return None;
    }
    let mut values: Vec<u64> = runs
        .iter()
        .filter_map(|run| run.get("pmu")?.get(key)?.as_u64())
        .collect();
    if values.len() != runs.len() {
        return None;
    }
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

/// Sums per-topology median values for `cycles.<field>` across all [`TOPOLOGIES`].
pub fn sum_topology_medians(runs: &[Value], field: &str) -> Option<f64> {
    let mut sum = 0.0;
    for topo in TOPOLOGIES {
        sum += median_topology_num(runs, topo, field)?;
    }
    Some(sum)
}

/// Computes relative percentage change `(new - old) / old * 100.0`.
pub fn pct(new: Option<f64>, old: Option<f64>) -> Option<f64> {
    let (new, old) = (new?, old?);
    if old == 0.0 {
        return None;
    }
    Some((new - old) / old * 100.0)
}

/// Builds the legacy aggregate cycle summary object for a variant's runs.
pub fn variant_doc(runs: &[Value]) -> Value {
    let p99 = sum_topology_medians(runs, "p99")
        .map(|v| v.round() as u64)
        .or_else(|| median_cycles(runs, "p99"));
    let max = sum_topology_medians(runs, "max")
        .map(|v| v.round() as u64)
        .or_else(|| median_cycles(runs, "max"));
    let mean = sum_topology_medians(runs, "mean").or_else(|| median_num(runs, "mean"));
    json!({
        "aggregation": "sum_of_topology_medians",
        "deprecated": "aggregated across topologies; see 'topologies' for authoritative metrics",
        "median_p99_cycles": p99,
        "median_max_cycles": max,
        "median_mean_cycles": mean,
    })
}

/// Computes mean relative percentage gains (`p99`, `max`, `mean`) across evaluated topologies.
pub fn mean_topology_gains(evals: &[TopologyEval], is_bolt: bool) -> Map<String, Value> {
    let avg = |vals: Vec<Option<f64>>| -> Option<f64> {
        let valid: Vec<f64> = vals.into_iter().flatten().collect();
        if valid.is_empty() {
            None
        } else {
            Some(valid.iter().sum::<f64>() / valid.len() as f64)
        }
    };
    let mut map = Map::new();
    let p99 = avg(evals
        .iter()
        .map(|e| {
            if is_bolt {
                e.bolt_gain_pct_p99
            } else {
                Some(e.pgo_gain_pct_p99)
            }
        })
        .collect());
    let max = avg(evals
        .iter()
        .map(|e| {
            if is_bolt {
                e.bolt_gain_pct_max
            } else {
                Some(e.pgo_gain_pct_max)
            }
        })
        .collect());
    let mean = avg(evals
        .iter()
        .map(|e| {
            if is_bolt {
                e.bolt_gain_pct_mean
            } else {
                Some(e.pgo_gain_pct_mean)
            }
        })
        .collect());
    map.insert("p99".to_string(), json!(p99));
    map.insert("max".to_string(), json!(max));
    map.insert("mean".to_string(), json!(mean));
    map
}

/// Computes relative percentage cycle gains (`p99`, `max`, `mean`) from `from` to `to`.
pub fn gains(from: &[Value], to: &[Value]) -> Map<String, Value> {
    let mut map = Map::new();
    for field in ["p99", "max", "mean"] {
        let vals: Vec<f64> = TOPOLOGIES
            .iter()
            .filter_map(|topo| {
                pct(
                    median_topology_num(to, topo, field),
                    median_topology_num(from, topo, field),
                )
            })
            .collect();
        let mean_pct = if vals.len() == TOPOLOGIES.len() {
            Some(vals.iter().sum::<f64>() / vals.len() as f64)
        } else {
            pct(median_num(to, field), median_num(from, field))
        };
        map.insert(field.to_string(), json!(mean_pct));
    }
    map
}

/// Computes aggregate relative percentage PMU gains from `from` to `to`.
pub fn pmu_gains(from: &[Value], to: &[Value]) -> Map<String, Value> {
    let mut map = Map::new();
    for key in ["cycles", "instructions", "itlb_misses", "icache_misses"] {
        let vals: Vec<f64> = TOPOLOGIES
            .iter()
            .filter_map(|topo| {
                let new = median_topology_pmu(to, topo, key).map(|v| v as f64);
                let old = median_topology_pmu(from, topo, key).map(|v| v as f64);
                pct(new, old)
            })
            .collect();
        let mean_pct = if vals.len() == TOPOLOGIES.len() {
            Some(vals.iter().sum::<f64>() / vals.len() as f64)
        } else {
            let new = median_pmu(to, key).map(|v| v as f64);
            let old = median_pmu(from, key).map(|v| v as f64);
            pct(new, old)
        };
        map.insert(key.to_string(), json!(mean_pct));
    }
    map
}

/// Formats an optional percentage value with two decimal places (or `"n/a"`).
pub fn fmt(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}%"))
}

/// Formats an optional numeric metric, trimming `.00` when integral (or `"n/a"`).
pub fn fmt_num(value: Option<f64>) -> String {
    value.map_or_else(
        || "n/a".to_string(),
        |v| {
            if v.fract() == 0.0 {
                format!("{v:.0}")
            } else {
                format!("{v:.2}")
            }
        },
    )
}

/// Reads and parses JSONL run events for `variant` from `dir`.
pub fn read_runs(dir: &Path, variant: &str) -> Result<Vec<Value>, String> {
    let mut path = dir.join(format!("ab-opt-{variant}.json"));
    if !path.exists() && variant.contains('+') {
        let alt_dash = dir.join(format!("ab-opt-{}.json", variant.replace('+', "-")));
        let alt_underscore = dir.join(format!("ab-opt-{}.json", variant.replace('+', "_")));
        if alt_dash.exists() {
            path = alt_dash;
        } else if alt_underscore.exists() {
            path = alt_underscore;
        }
    }
    let content =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut runs = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
        if value.get("event").and_then(Value::as_str) == Some("run") {
            runs.push(value);
        }
    }
    Ok(runs)
}
