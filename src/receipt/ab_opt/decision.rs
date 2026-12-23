// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use serde_json::{Map, Value, json};

use super::metrics::{
    BOLT_MAX_TAIL_REGRESSION_PCT, MARGIN_EPSILON, PROMOTION_MARGIN_PCT, TOPOLOGIES, envelope,
    extract_metrics_map, mean_topology_gains, median_topology_num, pmu_gains, pmu_gains_topology,
    require_full_coverage, variant_doc,
};
use super::provenance::{CeremonyBoltLbr, CeremonyProvenance};

/// Per-topology comparison metrics across plain, PGO, and optional PGO+BOLT variants.
#[derive(Debug, Clone)]
pub struct TopologyEval {
    pub topology: String,
    pub plain_p99: f64,
    pub plain_max: f64,
    pub plain_mean: f64,
    pub pgo_p99: f64,
    pub pgo_max: f64,
    pub pgo_mean: f64,
    pub bolt_p99: Option<f64>,
    pub bolt_max: Option<f64>,
    pub bolt_mean: Option<f64>,
    pub pgo_gain_pct_p99: f64,
    pub pgo_gain_pct_max: f64,
    pub pgo_gain_pct_mean: f64,
    pub bolt_gain_pct_p99: Option<f64>,
    pub bolt_gain_pct_max: Option<f64>,
    pub bolt_gain_pct_mean: Option<f64>,
    pub bolt_vs_plain_gain_pct_p99: Option<f64>,
    pub pgo_promoted: bool,
    pub bolt_promoted: bool,
    pub bolt_vs_plain_promoted: bool,
}

/// Final aggregated A/B ceremony verdict, topology evaluations, and serialized JSON receipt.
#[derive(Debug, Clone)]
pub struct AbOptDecision {
    pub doc: Map<String, Value>,
    pub verdict: String,
    pub verdict_reason: String,
    pub rollback: String,
    pub plain_p99: f64,
    pub plain_max: f64,
    pub pgo_p99: f64,
    pub pgo_max: f64,
    pub bolt_p99: Option<f64>,
    pub bolt_max: Option<f64>,
    pub pgo_gain: Map<String, Value>,
    pub pmu_pgo_gain: Map<String, Value>,
    pub bolt_gain: Option<Map<String, Value>>,
    pub pmu_bolt_gain: Option<Map<String, Value>>,
    pub min_bolt_gain_pct: Option<f64>,
    pub min_bolt_max_gain_pct: Option<f64>,
    pub effective_reproducible_gain: bool,
    pub bolt_reproducible_gain: bool,
    pub topologies: Vec<TopologyEval>,
    pub provenance: Option<CeremonyProvenance>,
    pub bolt_lbr: Option<CeremonyBoltLbr>,
}

/// Evaluates plain, PGO, and optional PGO+BOLT runs to compute promotion gates and the final receipt.
pub fn evaluate_ceremony(
    plain: &[Value],
    pgo: &[Value],
    bolt: &[Value],
    runs: u64,
    bolt_cause: Option<&str>,
    provenance: Option<CeremonyProvenance>,
    bolt_lbr: Option<CeremonyBoltLbr>,
) -> Result<AbOptDecision, String> {
    if plain.is_empty() || pgo.is_empty() {
        return Err("plain/pgo receipts are empty; cannot compare".to_string());
    }
    let bolt_applied = !bolt.is_empty();

    let (plain_p99, plain_max, _) = envelope(plain, "plain", runs)?;
    let (pgo_p99, pgo_max, _) = envelope(pgo, "pgo", runs)?;
    let (bolt_p99, bolt_max) = if bolt_applied {
        let env = envelope(bolt, "pgo+bolt", runs)?;
        (Some(env.0), Some(env.1))
    } else {
        (None, None)
    };

    let mut variants = Map::new();
    variants.insert("plain".to_string(), variant_doc(plain));
    variants.insert("pgo".to_string(), variant_doc(pgo));
    if bolt_applied {
        variants.insert("pgo+bolt".to_string(), variant_doc(bolt));
    }

    let pmu_pgo_gain = pmu_gains(plain, pgo);
    let pmu_bolt_gain = bolt_applied.then(|| pmu_gains(pgo, bolt));

    let plain_map = extract_metrics_map(plain, "plain")?;
    let pgo_map = extract_metrics_map(pgo, "pgo")?;
    let bolt_map = extract_metrics_map(bolt, "pgo+bolt")?;
    require_full_coverage(&plain_map, "plain", runs)?;
    require_full_coverage(&pgo_map, "pgo", runs)?;
    if bolt_applied {
        require_full_coverage(&bolt_map, "pgo+bolt", runs)?;
    }

    // Per-topology aggregation and formal promotion evaluation (1.0% margin)
    let mut topologies_doc = Map::new();
    let mut topology_evals = Vec::new();

    for topo in TOPOLOGIES {
        let pl_p99 = median_topology_num(plain, topo, "p99")
            .ok_or_else(|| format!("plain receipt is missing topology '{topo}' p99"))?;
        let pl_max = median_topology_num(plain, topo, "max")
            .ok_or_else(|| format!("plain receipt is missing topology '{topo}' max"))?;
        let pl_mean = median_topology_num(plain, topo, "mean")
            .ok_or_else(|| format!("plain receipt is missing topology '{topo}' mean"))?;

        let pg_p99 = median_topology_num(pgo, topo, "p99")
            .ok_or_else(|| format!("pgo receipt is missing topology '{topo}' p99"))?;
        let pg_max = median_topology_num(pgo, topo, "max")
            .ok_or_else(|| format!("pgo receipt is missing topology '{topo}' max"))?;
        let pg_mean = median_topology_num(pgo, topo, "mean")
            .ok_or_else(|| format!("pgo receipt is missing topology '{topo}' mean"))?;

        let bt_p99 = bolt_applied
            .then(|| median_topology_num(bolt, topo, "p99"))
            .flatten();
        let bt_max = bolt_applied
            .then(|| median_topology_num(bolt, topo, "max"))
            .flatten();
        let bt_mean = bolt_applied
            .then(|| median_topology_num(bolt, topo, "mean"))
            .flatten();

        // gain_pct = (new - old) / old * 100: negative means improvement
        // (fewer cycles). improvement_pct = (old - new) / old * 100 and must
        // reach PROMOTION_MARGIN_PCT on every topology to promote.
        let pgo_gain_pct_p99 = (pg_p99 - pl_p99) / pl_p99 * 100.0;
        let pgo_gain_pct_max = (pg_max - pl_max) / pl_max * 100.0;
        let pgo_gain_pct_mean = (pg_mean - pl_mean) / pl_mean * 100.0;

        let pgo_improvement_p99 = (pl_p99 - pg_p99) / pl_p99 * 100.0;
        let pgo_promoted = pgo_improvement_p99 >= (PROMOTION_MARGIN_PCT - MARGIN_EPSILON);

        let (
            bolt_gain_pct_p99,
            bolt_gain_pct_max,
            bolt_gain_pct_mean,
            bolt_promoted,
            bolt_vs_plain_gain_pct_p99,
            bolt_vs_plain_promoted,
        ) = if let (Some(bp99), Some(bmax), Some(bmean)) = (bt_p99, bt_max, bt_mean) {
            let gain_p99 = (bp99 - pg_p99) / pg_p99 * 100.0;
            let gain_max = (bmax - pg_max) / pg_max * 100.0;
            let gain_mean = (bmean - pg_mean) / pg_mean * 100.0;
            let improvement_p99 = (pg_p99 - bp99) / pg_p99 * 100.0;
            let promoted = improvement_p99 >= (PROMOTION_MARGIN_PCT - MARGIN_EPSILON);
            let vs_plain_gain_p99 = (bp99 - pl_p99) / pl_p99 * 100.0;
            let vs_plain_improvement_p99 = (pl_p99 - bp99) / pl_p99 * 100.0;
            let vs_plain_promoted =
                vs_plain_improvement_p99 >= (PROMOTION_MARGIN_PCT - MARGIN_EPSILON);
            (
                Some(gain_p99),
                Some(gain_max),
                Some(gain_mean),
                promoted,
                Some(vs_plain_gain_p99),
                vs_plain_promoted,
            )
        } else {
            (None, None, None, false, None, false)
        };

        let mut topo_entry = Map::new();
        let mut topo_vars = Map::new();
        topo_vars.insert(
            "plain".to_string(),
            json!({
                "median_p99_cycles": pl_p99.round() as u64,
                "median_max_cycles": pl_max.round() as u64,
                "median_mean_cycles": pl_mean,
            }),
        );
        topo_vars.insert(
            "pgo".to_string(),
            json!({
                "median_p99_cycles": pg_p99.round() as u64,
                "median_max_cycles": pg_max.round() as u64,
                "median_mean_cycles": pg_mean,
            }),
        );
        if bolt_applied {
            topo_vars.insert(
                "pgo+bolt".to_string(),
                json!({
                    "median_p99_cycles": bt_p99.map(|v| v.round() as u64),
                    "median_max_cycles": bt_max.map(|v| v.round() as u64),
                    "median_mean_cycles": bt_mean,
                }),
            );
        }
        topo_entry.insert("variants".to_string(), Value::Object(topo_vars));
        topo_entry.insert(
            "pgo_gain_pct".to_string(),
            json!({
                "p99": pgo_gain_pct_p99,
                "max": pgo_gain_pct_max,
                "mean": pgo_gain_pct_mean,
            }),
        );
        topo_entry.insert(
            "pmu_pgo_gain_pct".to_string(),
            Value::Object(pmu_gains_topology(plain, pgo, topo)),
        );
        if bolt_applied {
            topo_entry.insert(
                "bolt_gain_pct".to_string(),
                json!({
                    "p99": bolt_gain_pct_p99,
                    "max": bolt_gain_pct_max,
                    "mean": bolt_gain_pct_mean,
                }),
            );
            topo_entry.insert(
                "pmu_bolt_gain_pct".to_string(),
                Value::Object(pmu_gains_topology(pgo, bolt, topo)),
            );
            topo_entry.insert(
                "bolt_vs_plain_gain_pct".to_string(),
                json!({
                    "p99": bolt_vs_plain_gain_pct_p99,
                }),
            );
        }
        topo_entry.insert("pgo_promoted".to_string(), json!(pgo_promoted));
        topo_entry.insert("bolt_promoted".to_string(), json!(bolt_promoted));
        if bolt_applied {
            topo_entry.insert(
                "bolt_vs_plain_promoted".to_string(),
                json!(bolt_vs_plain_promoted),
            );
        }

        topologies_doc.insert(topo.to_string(), Value::Object(topo_entry));
        topology_evals.push(TopologyEval {
            topology: topo.to_string(),
            plain_p99: pl_p99,
            plain_max: pl_max,
            plain_mean: pl_mean,
            pgo_p99: pg_p99,
            pgo_max: pg_max,
            pgo_mean: pg_mean,
            bolt_p99: bt_p99,
            bolt_max: bt_max,
            bolt_mean: bt_mean,
            pgo_gain_pct_p99,
            pgo_gain_pct_max,
            pgo_gain_pct_mean,
            bolt_gain_pct_p99,
            bolt_gain_pct_max,
            bolt_gain_pct_mean,
            bolt_vs_plain_gain_pct_p99,
            pgo_promoted,
            bolt_promoted,
            bolt_vs_plain_promoted,
        });
    }

    let pgo_gain = mean_topology_gains(&topology_evals, false);
    let bolt_gain = bolt_applied.then(|| mean_topology_gains(&topology_evals, true));

    let no_pgo_regression = topology_evals
        .iter()
        .all(|e| e.pgo_gain_pct_p99 <= MARGIN_EPSILON);
    let any_pgo_promoted = topology_evals.iter().any(|e| e.pgo_promoted);
    let all_pgo_promoted = no_pgo_regression && any_pgo_promoted;

    let no_bolt_regression = bolt_applied
        && topology_evals.iter().all(|e| {
            e.bolt_gain_pct_p99.is_some_and(|g| g <= MARGIN_EPSILON)
                && e.bolt_gain_pct_max
                    .is_some_and(|g| g <= BOLT_MAX_TAIL_REGRESSION_PCT)
        });
    let any_bolt_promoted = bolt_applied && topology_evals.iter().any(|e| e.bolt_promoted);
    let all_bolt_promoted = no_bolt_regression && any_bolt_promoted;

    let no_bolt_vs_plain_regression = bolt_applied
        && topology_evals.iter().all(|e| {
            e.bolt_vs_plain_gain_pct_p99
                .is_some_and(|g| g <= MARGIN_EPSILON)
        });
    let any_bolt_vs_plain_promoted =
        bolt_applied && topology_evals.iter().any(|e| e.bolt_vs_plain_promoted);
    let all_bolt_vs_plain_promoted = no_bolt_vs_plain_regression && any_bolt_vs_plain_promoted;

    // Ledger records per-run diagnostic information
    let mut ledger = Vec::new();
    let mut min_bolt_gain_pct: Option<f64> = None;
    let mut min_bolt_max_gain_pct: Option<f64> = None;

    let gain_pct = |new: f64, old: f64| -> f64 {
        if old > 0.0 {
            (old - new) / old * 100.0
        } else {
            f64::NEG_INFINITY
        }
    };

    for topo in TOPOLOGIES {
        for run_idx in 1..=runs {
            let key = (topo.to_string(), run_idx);
            let plain_m = plain_map.get(&key).copied().ok_or_else(|| {
                format!(
                    "plain receipt is missing topology '{topo}' run {run_idx} (INCONCLUSIVE/GAP)"
                )
            })?;
            let pgo_m = pgo_map.get(&key).copied().ok_or_else(|| {
                format!("pgo receipt is missing topology '{topo}' run {run_idx} (INCONCLUSIVE/GAP)")
            })?;
            let bolt_m = bolt_map.get(&key).copied();

            let pgo_gain_pct = gain_pct(pgo_m.p99, plain_m.p99);
            let pgo_max_gain_pct = gain_pct(pgo_m.max, plain_m.max);

            let (bolt_gain_pct, bolt_max_gain_pct, bolt_promoted_this_run) = if let Some(bm) =
                bolt_m
            {
                let p99_gain = gain_pct(bm.p99, pgo_m.p99);
                let max_gain = gain_pct(bm.max, pgo_m.max);
                min_bolt_gain_pct = Some(min_bolt_gain_pct.map_or(p99_gain, |m| m.min(p99_gain)));
                min_bolt_max_gain_pct =
                    Some(min_bolt_max_gain_pct.map_or(max_gain, |m| m.min(max_gain)));
                let promoted = p99_gain.is_finite()
                    && max_gain.is_finite()
                    && p99_gain > 0.0
                    && max_gain > 0.0;
                (Some(p99_gain), Some(max_gain), promoted)
            } else {
                (None, None, false)
            };

            let effective_m = if bolt_promoted_this_run {
                bolt_m.unwrap_or(pgo_m)
            } else {
                pgo_m
            };

            let effective_gain_pct = gain_pct(effective_m.p99, plain_m.p99);
            let effective_max_gain_pct = gain_pct(effective_m.max, plain_m.max);

            let mut entry = Map::new();
            entry.insert("topology".to_string(), json!(topo));
            entry.insert("run".to_string(), json!(run_idx));
            entry.insert(
                "samples".to_string(),
                json!(pgo_m.samples.min(plain_m.samples)),
            );
            entry.insert("plain_p99_cycles".to_string(), json!(plain_m.p99));
            entry.insert("pgo_p99_cycles".to_string(), json!(pgo_m.p99));
            entry.insert("bolt_p99_cycles".to_string(), json!(bolt_m.map(|m| m.p99)));
            entry.insert("effective_p99_cycles".to_string(), json!(effective_m.p99));
            entry.insert("plain_max_cycles".to_string(), json!(plain_m.max));
            entry.insert("pgo_max_cycles".to_string(), json!(pgo_m.max));
            entry.insert("bolt_max_cycles".to_string(), json!(bolt_m.map(|m| m.max)));
            entry.insert("effective_max_cycles".to_string(), json!(effective_m.max));
            entry.insert("pgo_gain_pct".to_string(), json!(pgo_gain_pct));
            entry.insert("pgo_max_gain_pct".to_string(), json!(pgo_max_gain_pct));
            entry.insert("bolt_gain_pct".to_string(), json!(bolt_gain_pct));
            entry.insert("bolt_max_gain_pct".to_string(), json!(bolt_max_gain_pct));
            entry.insert("effective_gain_pct".to_string(), json!(effective_gain_pct));
            entry.insert(
                "effective_max_gain_pct".to_string(),
                json!(effective_max_gain_pct),
            );
            entry.insert(
                "bolt_promoted_this_run".to_string(),
                json!(bolt_promoted_this_run),
            );
            ledger.push(Value::Object(entry));
        }
    }

    let verdict: String;
    let verdict_reason: String;
    let rollback: String;

    if !all_pgo_promoted {
        if all_bolt_vs_plain_promoted {
            verdict = "PGO+BOLT".to_string();
            verdict_reason = "bolt_promoted_over_plain".to_string();
            rollback = String::new();
        } else {
            verdict = "UNOPTIMIZED".to_string();
            let regressed: Vec<String> = topology_evals
                .iter()
                .filter(|e| e.pgo_gain_pct_p99 > MARGIN_EPSILON)
                .map(|e| format!("{}: p99 {:+.2}%", e.topology, e.pgo_gain_pct_p99))
                .collect();
            if !regressed.is_empty() {
                verdict_reason = "pgo_regressed".to_string();
                rollback = format!(
                    "PGO regressed on topology ({}); plain release binary is the verified optimal version.",
                    regressed.join(", ")
                );
            } else {
                verdict_reason = "pgo_margin_not_met".to_string();
                let unpromoted: Vec<String> = topology_evals
                    .iter()
                    .filter(|e| !e.pgo_promoted)
                    .map(|e| format!("{}: p99 {:+.2}%", e.topology, e.pgo_gain_pct_p99))
                    .collect();
                rollback = format!(
                    "PGO did not achieve the 1.0% p99 margin on any topology ({}); plain release binary is the verified optimal version.",
                    unpromoted.join(", ")
                );
            }
        }
    } else if all_bolt_promoted {
        verdict = "PGO+BOLT".to_string();
        verdict_reason = "bolt_promoted".to_string();
        rollback = String::new();
    } else if bolt_applied {
        verdict = "PGO-ONLY".to_string();
        let regressed: Vec<String> = topology_evals
            .iter()
            .filter(|e| {
                e.bolt_gain_pct_p99.is_some_and(|g| g > MARGIN_EPSILON)
                    || e.bolt_gain_pct_max
                        .is_some_and(|g| g > BOLT_MAX_TAIL_REGRESSION_PCT)
            })
            .map(|e| {
                format!(
                    "{}: p99 {:+.2}% max {:+.2}%",
                    e.topology,
                    e.bolt_gain_pct_p99.unwrap_or(0.0),
                    e.bolt_gain_pct_max.unwrap_or(0.0)
                )
            })
            .collect();
        if !regressed.is_empty() {
            verdict_reason = "bolt_tail_regression".to_string();
            rollback = format!(
                "BOLT regressed p99 (> 0.0%) or max tail (> {BOLT_MAX_TAIL_REGRESSION_PCT:.1}%) on topology ({}); PGO-only is the explicit fallback.",
                regressed.join(", ")
            );
        } else {
            verdict_reason = "bolt_margin_not_met".to_string();
            let unpromoted: Vec<String> = topology_evals
                .iter()
                .filter(|e| !e.bolt_promoted)
                .map(|e| {
                    format!(
                        "{}: p99 {:+.2}%",
                        e.topology,
                        e.bolt_gain_pct_p99.unwrap_or(0.0)
                    )
                })
                .collect();
            rollback = format!(
                "BOLT did not achieve the 1.0% p99 margin on any topology (reason: bolt_margin_not_met; non-promoted: {}); PGO-only is the explicit fallback.",
                unpromoted.join(", ")
            );
        }
    } else {
        verdict = "PGO-ONLY".to_string();
        verdict_reason = "bolt_not_applied".to_string();
        rollback = "BOLT not applied on this host (PGO-only fallback).".to_string();
    }

    let effective_reproducible_gain = all_pgo_promoted || all_bolt_vs_plain_promoted;
    let bolt_reproducible_gain =
        all_bolt_promoted || (!all_pgo_promoted && all_bolt_vs_plain_promoted);

    let mut doc = Map::new();
    doc.insert("schema_version".to_string(), json!(2));
    doc.insert("tool".to_string(), json!("ab-opt-ceremony"));
    doc.insert("runs".to_string(), json!(runs));
    doc.insert("bolt_applied".to_string(), json!(bolt_applied));
    doc.insert(
        "promotion_margin_pct".to_string(),
        json!(PROMOTION_MARGIN_PCT),
    );
    doc.insert("verdict".to_string(), json!(verdict));
    doc.insert("verdict_reason".to_string(), json!(verdict_reason));
    doc.insert("topologies".to_string(), Value::Object(topologies_doc));
    doc.insert("variants".to_string(), Value::Object(variants));
    doc.insert("pgo_gain_pct".to_string(), Value::Object(pgo_gain.clone()));
    doc.insert(
        "pmu_pgo_gain_pct".to_string(),
        Value::Object(pmu_pgo_gain.clone()),
    );
    if let (Some(gain), Some(pmu_gain)) = (&bolt_gain, &pmu_bolt_gain) {
        doc.insert("bolt_gain_pct".to_string(), Value::Object(gain.clone()));
        doc.insert(
            "pmu_bolt_gain_pct".to_string(),
            Value::Object(pmu_gain.clone()),
        );
    }

    doc.insert("ledger".to_string(), Value::Array(ledger));
    doc.insert("min_bolt_gain_pct".to_string(), json!(min_bolt_gain_pct));
    doc.insert(
        "min_bolt_max_gain_pct".to_string(),
        json!(min_bolt_max_gain_pct),
    );
    doc.insert(
        "bolt_reproducible_gain".to_string(),
        json!(bolt_reproducible_gain),
    );
    doc.insert(
        "effective_reproducible_gain".to_string(),
        json!(effective_reproducible_gain),
    );
    if bolt_cause.is_some() || !bolt_applied {
        doc.insert(
            "bolt_cause".to_string(),
            json!(bolt_cause.unwrap_or("BOLT not requested")),
        );
    }
    if let Some(ref p) = provenance {
        doc.insert("provenance".to_string(), p.to_json());
    }
    if let Some(ref l) = bolt_lbr {
        doc.insert("bolt_lbr".to_string(), l.to_json());
    }
    doc.insert("rollback".to_string(), json!(rollback));

    Ok(AbOptDecision {
        doc,
        verdict,
        verdict_reason,
        rollback,
        plain_p99,
        plain_max,
        pgo_p99,
        pgo_max,
        bolt_p99,
        bolt_max,
        pgo_gain,
        pmu_pgo_gain,
        bolt_gain,
        pmu_bolt_gain,
        min_bolt_gain_pct,
        min_bolt_max_gain_pct,
        effective_reproducible_gain,
        bolt_reproducible_gain,
        topologies: topology_evals,
        provenance,
        bolt_lbr,
    })
}
