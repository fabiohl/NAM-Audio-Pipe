// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Pure decision logic and statistical aggregation for the A/B optimization ceremony.
//!
//! Evaluates plain, PGO and (when applied) BOLT benchmark receipts against
//! promotion invariants and derives the structured receipt and machine verdict.

mod decision;
mod metrics;
mod provenance;

pub use decision::{AbOptDecision, TopologyEval, evaluate_ceremony};
pub use metrics::{
    BOLT_MAX_TAIL_REGRESSION_PCT, MARGIN_EPSILON, MIN_RUNS, PROMOTION_MARGIN_PCT, RunMetrics,
    TOPOLOGIES, envelope, extract_metrics_map, fmt, fmt_num, gains, mean_topology_gains,
    median_cycles, median_num, median_pmu, median_topology_num, median_topology_pmu, pct,
    pmu_gains, pmu_gains_topology, read_runs, require_full_coverage, run_metrics,
    sum_topology_medians, variant_doc,
};
pub use provenance::{
    CeremonyBoltLbr, CeremonyProvenance, derive_bolt_lbr, derive_provenance,
    derive_provenance_fresh, engine_patch_path, pinned_engine_commit,
    resolve_patched_engine_identity,
};
