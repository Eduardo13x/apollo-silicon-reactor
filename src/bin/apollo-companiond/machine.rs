//! Read-only, redacted technical projection from the already-running daemon.
//! Never exposes process tables, private claims, or privileged commands.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use apollo_engine::engine::protocol::{DaemonRequest, DaemonResponse};
use apollo_engine::engine::types::RuntimeMetrics;
use serde_json::{json, Value};

const ROOT_SOCKET: &str = "/var/run/apollo-optimizer.sock";
const MAX_DAEMON_RESPONSE: u64 = 1024 * 1024;
const MAX_AGGREGATE_AGE_MS: i64 = 5_000;
const MAX_MODEL_AGE_NS: u64 = 5_000_000_000;

/// Two independent clocks and one model-origin identity. A fresh daemon loop
/// is NOT evidence that the machine-understanding model published recently.
/// This validation has no data collection or privileged GetUnderstanding call.
struct ModelFreshness {
    daemon_available: bool,
    model_available: bool,
    daemon_age_ms: Option<i64>,
    model_age_ms: Option<u64>,
    reason: &'static str,
}

fn model_freshness(metrics: &RuntimeMetrics) -> ModelFreshness {
    model_freshness_at(
        metrics,
        chrono::Utc::now(),
        apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns(),
    )
}

fn model_freshness_at(
    metrics: &RuntimeMetrics,
    now_utc: chrono::DateTime<chrono::Utc>,
    now_host_ns: Option<u64>,
) -> ModelFreshness {
    let raw_age = metrics
        .last_cycle_at
        .map(|at| (now_utc - at).num_milliseconds());
    let daemon_age_ms = raw_age.filter(|age| *age >= 0);
    let daemon_available = raw_age.is_some_and(|age| (0..=MAX_AGGREGATE_AGE_MS).contains(&age));
    let model = &metrics.machine_understanding;
    let model_age_ns = match (now_host_ns, model.model_watermark_host_ns) {
        (Some(now), Some(watermark)) if watermark > 0 && now >= watermark => Some(now - watermark),
        _ => None,
    };
    let model_age_ms = model_age_ns.map(|ns| ns / 1_000_000);
    let epoch_valid =
        metrics.daemon_epoch > 0 && model.model_daemon_epoch == Some(metrics.daemon_epoch);
    let reason = if !daemon_available {
        "stale-or-unknown-timestamp"
    } else if !model.available {
        "machine-understanding-unavailable"
    } else if model.model_watermark_host_ns.is_none() || model.model_daemon_epoch.is_none() {
        "model-publication-unknown"
    } else if !epoch_valid {
        "model-daemon-epoch-mismatch"
    } else if model_age_ns.is_none_or(|age| age > MAX_MODEL_AGE_NS) {
        "model-publication-stale-or-future"
    } else {
        "fresh"
    };
    ModelFreshness {
        daemon_available,
        model_available: reason == "fresh",
        daemon_age_ms,
        model_age_ms,
        reason,
    }
}

pub fn technical_view() -> Value {
    match read_metrics() {
        Ok(metrics) => metrics_view(metrics),
        Err(reason) => json!({
            "kind": "system-status",
            "available": false,
            "source": "daemon-get-metrics",
            "reason": reason,
            "personal_content": false,
            "action_authority": false
        }),
    }
}

pub fn coverage_view() -> Value {
    let data = technical_view();
    coverage_from_technical(&data)
}

fn coverage_from_technical(data: &Value) -> Value {
    let daemon_available = data["available"].as_bool().unwrap_or(false);
    let available = daemon_available
        && data["machine_understanding"]["available"]
            .as_bool()
            .unwrap_or(false);
    let sources_present = available
        && ["sources_verified", "sources_partial", "sources_unavailable"]
            .iter()
            .any(|field| data["machine_understanding"][field].as_u64().unwrap_or(0) > 0);
    let missing = if !daemon_available {
        vec!["daemon-metrics-unavailable"]
    } else if !available {
        if data["machine_understanding"]["reason"] == "machine-understanding-unavailable" {
            vec!["machine-understanding-unavailable"]
        } else {
            vec!["machine-understanding-publication-unverified"]
        }
    } else if !sources_present {
        vec!["no-source-status-coverage"]
    } else {
        vec![]
    };
    json!({
        "kind": "machine-coverage",
        "available": available,
        "daemon_available": daemon_available,
        "source": "daemon-get-metrics",
        // Stale counters must not be accidentally presented as current
        // source coverage by a client that only displays this nested value.
        "model_freshness_reason": data["machine_understanding"]["reason"],
        "machine_understanding": if available {
            data.get("machine_understanding").cloned()
        } else {
            None
        },
        "missing": missing,
        "scope": "aggregate-read-only",
        "private_claims_exposed": false
    })
}

/// A bounded operational evidence view, derived solely from the existing
/// non-privileged GetMetrics aggregate. The per-source GetUnderstanding API is
/// root-scoped and MUST NOT be proxied through this user-session broker.
pub fn evidence_view() -> Value {
    match read_metrics() {
        Ok(metrics) => evidence_from_metrics(metrics),
        Err(_) => json!({
            "kind": "machine-evidence",
            "schema_version": 1,
            "scope": "aggregate-read-only",
            "source": "daemon-get-metrics",
            "available": false,
            "daemon_available": false,
            "machine_understanding_available": false,
            "reason": "daemon-metrics-unavailable",
            "sample_age_ms": null,
            "model_sample_age_ms": null,
            "model_freshness": "unverified",
            "daemon_epoch": null,
            "coverage": null,
            "self_model": null,
            "missing": ["daemon-metrics-unavailable"],
            "evidence_grade": "operational-aggregate-only",
            "limitations": ["source-statuses-not-entire-machine", "no-personal-or-causal-evidence", "no-actuation"],
            "personal_content": false,
            "action_authority": false,
            "observed_user_benefit": false,
            "causal_benefit_proven": false
        }),
    }
}

fn evidence_from_metrics(metrics: RuntimeMetrics) -> Value {
    let freshness = model_freshness(&metrics);
    let daemon_available = freshness.daemon_available;
    let model = metrics.machine_understanding;
    let available = freshness.model_available;
    let total = u32::from(model.sources_verified)
        + u32::from(model.sources_partial)
        + u32::from(model.sources_unavailable);
    let coverage = if available {
        let census_pair = |observed: Option<u32>, expected: Option<u32>| match (observed, expected)
        {
            (Some(observed), Some(expected)) if expected > 0 && observed <= expected => {
                Some(json!({"observed":observed,"expected":expected}))
            }
            _ => None,
        };
        Some(json!({
            "sources_verified": model.sources_verified,
            "sources_partial": model.sources_partial,
            "sources_unavailable": model.sources_unavailable,
            "sources_total": if total == 0 { None } else { Some(total) },
            "process_sampling": model.process_sampling,
            "verified_source_fraction": if total == 0 {
                None
            } else {
                Some(f64::from(model.sources_verified) / f64::from(total))
            },
            "process_census": census_pair(model.process_observed, model.process_expected),
            "service_census": census_pair(model.services_observed, model.services_expected),
            "fraction_definition": "verified-source-statuses-over-registered-source-statuses",
            "entire-machine-covered": false
        }))
    } else {
        None
    };
    let self_model = if available && (model.own_cycle_us.is_some() || model.own_rss_bytes.is_some())
    {
        Some(json!({
            "own_cycle_us": model.own_cycle_us,
            "own_rss_bytes": model.own_rss_bytes,
            "measurement": "apollo-runtime-own-cost-only"
        }))
    } else {
        None
    };
    let technical_tasks = if available
        && (model.technical_task_evidence.actual_worker_begins > 0
            || model.technical_task_evidence.restored_historical_only > 0
            || model.technical_task_evidence.event_delivery_loss_count > 0)
    {
        let task = model.technical_task_evidence;
        Some(json!({
            "kind":"technical-launchd-scan-readonly",
            "scope":"actual-worker-begin-terminal-only",
            "begins":task.actual_worker_begins,
            "succeeded":task.real_succeeded,
            "failed":task.real_failed,
            "censored":task.censored,
            "pending":task.pending,
            "restored_historical_only":task.restored_historical_only,
            "event_delivery_loss_count":task.event_delivery_loss_count,
            "complete_event_stream":task.complete_event_stream,
            "heldout_prequential_scored":task.heldout_prequential_scored,
            "heldout_model_mae_ms":task.heldout_model_mae_ms,
            "heldout_persistence_mae_ms":task.heldout_persistence_mae_ms,
            "independent_human_tasks_verified":false,
            "distinct_machines_verified":false,
            "causal_proof":false,
            "net_benefit_verified":false,
            "authority":false
        }))
    } else {
        None
    };
    let joint = &model.joint_resource_evidence;
    let complete_joint = joint.training_resolved == 8
        && joint.heldout_scored == 8
        && joint.pair_count == 17
        && joint.censored == 0;
    let joint_resources = if available
        && (joint.pair_count > 0
            || joint.retired_cohorts > 0
            || joint.historical_censored > 0
            || joint.historical_completed > 0)
    {
        Some(json!({
            "kind": "technical-joint-rss-pressure-prequential",
            "scope": "bounded-500ms-sensor-age-process-host-observations",
            "cohorts_started": joint.cohorts_started,
            "pair_count": joint.pair_count,
            "training_resolved": joint.training_resolved,
            "heldout_scored": joint.heldout_scored,
            "censored": joint.censored,
            "retired_cohorts": joint.retired_cohorts,
            "historical_censored": joint.historical_censored,
            "historical_completed": joint.historical_completed,
            "historical_rss_model_worse": joint.historical_rss_model_worse,
            "historical_pressure_model_worse": joint.historical_pressure_model_worse,
            "live": joint.live,
            "source_1_and_6_direct": joint.source_1_and_6_direct,
            "rss_model_mae_bytes": if complete_joint { joint.rss_model_mae_bytes } else { None },
            "rss_persistence_mae_bytes": if complete_joint { joint.rss_persistence_mae_bytes } else { None },
            "pressure_model_mae_fraction": if complete_joint { joint.pressure_model_mae_fraction } else { None },
            "pressure_persistence_mae_fraction": if complete_joint { joint.pressure_persistence_mae_fraction } else { None },
            "independent_task_verified": false,
            "causal_proof": false,
            "net_benefit_verified": false,
            "core_authority": false,
            "baseline": "observational-last-value-not-no-intervention"
        }))
    } else {
        None
    };
    let reason = freshness.reason;
    let missing = if !daemon_available {
        vec!["daemon-metrics-stale-or-unknown"]
    } else if !model.available {
        vec!["machine-understanding-unavailable"]
    } else if !available {
        vec!["machine-understanding-publication-unverified"]
    } else if total == 0 {
        vec!["no-source-status-coverage"]
    } else {
        vec![]
    };
    json!({
        "kind": "machine-evidence",
        "schema_version": 1,
        "scope": "aggregate-read-only",
        "source": "daemon-get-metrics",
        "available": available,
        "daemon_available": daemon_available,
        "machine_understanding_available": available,
        "reason": reason,
        "sample_age_ms": freshness.daemon_age_ms,
        "model_sample_age_ms": freshness.model_age_ms,
        "model_freshness": if available { "model-monotonic-watermark-and-epoch" } else { "unverified" },
        "daemon_epoch": if metrics.daemon_epoch == 0 { None } else { Some(metrics.daemon_epoch) },
        "coverage": coverage,
        "self_model": self_model,
        "technical_worker_tasks": technical_tasks,
        "joint_resources": joint_resources,
        "missing": missing,
        "evidence_grade": "operational-aggregate-only",
        "limitations": ["source-statuses-not-entire-machine", "no-personal-or-causal-evidence", "no-actuation"],
        "personal_content": false,
        "action_authority": false,
        "observed_user_benefit": false,
        "causal_benefit_proven": false
    })
}

fn metrics_view(metrics: RuntimeMetrics) -> Value {
    let freshness = model_freshness(&metrics);
    let fresh = freshness.daemon_available;
    let engine = metrics.machine_understanding;
    let model_view = if freshness.model_available {
        json!({
            "available": true,
            "reason": "fresh",
            "model_sample_age_ms": freshness.model_age_ms,
            "schema_version": engine.schema_version,
            "entities": engine.entities,
            "relations": engine.relations,
            "episodes": engine.episodes,
            "sources_verified": engine.sources_verified,
            "sources_partial": engine.sources_partial,
            "sources_unavailable": engine.sources_unavailable,
            "forecast_pending": engine.forecast_pending,
            "forecast_resolved": engine.forecast_resolved,
            "expansion_candidates": engine.expansion_candidates,
            "expansion_admitted": engine.expansion_admitted,
            "research_completed": engine.research_completed,
            "own_cycle_us": engine.own_cycle_us,
            "own_rss_bytes": engine.own_rss_bytes,
            "action_effect": engine.action_effect,
            "data_quality": "aggregated"
        })
    } else {
        // No stale counters even in a nested public technical response.
        json!({
            "available": false,
            "reason": freshness.reason,
            "model_sample_age_ms": freshness.model_age_ms,
            "data_quality": "unavailable"
        })
    };
    json!({
        "kind": "system-status",
        "available": fresh,
        "source": "daemon-get-metrics",
        "reason": if fresh { "fresh" } else { "stale-or-unknown-timestamp" },
        "sample_age_ms": freshness.daemon_age_ms,
        "cycles": metrics.cycles,
        "daemon_epoch": metrics.daemon_epoch,
        "daemon_cycle_p95_ms": if metrics.daemon_cycle_p95_ms.is_finite() {
            Some(metrics.daemon_cycle_p95_ms)
        } else { None },
        "perceptual_latency_health": metrics.perceptual_latency_health,
        "machine_understanding": model_view,
        "personal_content": false,
        "action_authority": false,
        "causal_benefit_proven": false
    })
}

fn read_metrics() -> Result<RuntimeMetrics, &'static str> {
    let metadata = fs::symlink_metadata(ROOT_SOCKET).map_err(|_| "daemon-unavailable")?;
    if !metadata.file_type().is_socket() || metadata.uid() != 0 || metadata.mode() & 0o002 != 0 {
        return Err("daemon-socket-not-trusted");
    }
    let mut stream = UnixStream::connect(ROOT_SOCKET).map_err(|_| "daemon-unreachable")?;
    #[cfg(target_os = "macos")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        if unsafe { libc::getpeereid(std::os::fd::AsRawFd::as_raw_fd(&stream), &mut uid, &mut gid) }
            != 0
            || uid != 0
        {
            return Err("daemon-peer-not-trusted");
        }
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|_| "daemon-timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|_| "daemon-timeout")?;
    let request =
        serde_json::to_string(&DaemonRequest::GetMetrics).map_err(|_| "daemon-protocol-error")?;
    writeln!(stream, "{request}").map_err(|_| "daemon-io-error")?;
    let mut reader = BufReader::new(stream);
    let mut data = String::new();
    reader
        .by_ref()
        .take(MAX_DAEMON_RESPONSE + 1)
        .read_line(&mut data)
        .map_err(|_| "daemon-io-error")?;
    if data.len() > MAX_DAEMON_RESPONSE as usize || !data.ends_with('\n') {
        return Err("daemon-oversized-or-incomplete");
    }
    match serde_json::from_str::<DaemonResponse>(&data).map_err(|_| "daemon-protocol-error")? {
        DaemonResponse::Metrics(metrics) => Ok(metrics),
        _ => Err("daemon-metrics-unsupported"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projection_never_exposes_private_claims_even_when_unavailable() {
        let result = coverage_view();
        assert_eq!(result["private_claims_exposed"], false);
        assert_eq!(result["scope"], "aggregate-read-only");
        let view = technical_view();
        assert_eq!(view["personal_content"], false);
        assert_eq!(view["action_authority"], false);
    }

    #[test]
    fn old_metrics_timestamp_is_unknown_not_live() {
        let metrics = RuntimeMetrics::default();
        let data = metrics_view(metrics);
        assert_eq!(data["available"], false);
        assert_eq!(data["machine_understanding"]["available"], false);
        assert_eq!(data["reason"], "stale-or-unknown-timestamp");
    }

    #[test]
    fn m01_old_metrics_yields_unknown_not_zero_as_evidence() {
        let data = evidence_from_metrics(RuntimeMetrics::default());
        assert_eq!(data["available"], false);
        assert_eq!(data["coverage"], Value::Null);
        assert_eq!(data["self_model"], Value::Null);
        assert_eq!(data["reason"], "stale-or-unknown-timestamp");
    }

    #[test]
    fn m02_fresh_metrics_but_missing_model_must_show_missing_coverage() {
        let metrics = RuntimeMetrics {
            last_cycle_at: Some(chrono::Utc::now()),
            ..RuntimeMetrics::default()
        };
        let old = metrics_view(metrics.clone());
        let coverage = coverage_from_technical(&old);
        let evidence = evidence_from_metrics(metrics);
        assert_eq!(coverage["available"], false);
        assert_eq!(coverage["daemon_available"], true);
        assert_eq!(coverage["missing"][0], "machine-understanding-unavailable");
        assert_eq!(coverage["machine_understanding"], Value::Null);
        assert_eq!(evidence["daemon_available"], true);
        assert_eq!(evidence["machine_understanding_available"], false);
        assert_eq!(evidence["coverage"], Value::Null);
    }

    #[test]
    fn m03_partial_source_evidence_is_never_complete_world_coverage() {
        let mut metrics = RuntimeMetrics {
            last_cycle_at: Some(chrono::Utc::now()),
            daemon_epoch: 9,
            ..RuntimeMetrics::default()
        };
        let model = &mut metrics.machine_understanding;
        model.available = true;
        model.model_watermark_host_ns =
            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
        model.model_daemon_epoch = Some(9);
        model.sources_verified = 3;
        model.sources_partial = 1;
        model.sources_unavailable = 2;
        model.process_observed = Some(4);
        model.process_expected = Some(7);
        model.process_sampling.refreshed_censuses = 9;
        model.process_sampling.anchor_scheduled = 5;
        model.process_sampling.anchor_verified = 3;
        model.process_sampling.anchor_missed = 2;
        model.own_cycle_us = Some(75);
        model.own_rss_bytes = Some(4096);
        let data = evidence_from_metrics(metrics);
        assert_eq!(data["available"], true);
        assert_eq!(data["coverage"]["sources_total"], 6);
        assert_eq!(data["coverage"]["verified_source_fraction"], 0.5);
        assert_eq!(data["coverage"]["entire-machine-covered"], false);
        assert_eq!(data["limitations"][0], "source-statuses-not-entire-machine");
        assert_eq!(data["coverage"]["process_census"]["expected"], 7);
        assert_eq!(
            data["coverage"]["process_sampling"]["refreshed_censuses"],
            9
        );
        assert_eq!(data["coverage"]["process_sampling"]["anchor_scheduled"], 5);
        assert_eq!(data["coverage"]["process_sampling"]["anchor_verified"], 3);
        assert_eq!(data["coverage"]["process_sampling"]["anchor_missed"], 2);
        assert_eq!(data["self_model"]["own_cycle_us"], 75);
        assert_eq!(data["causal_benefit_proven"], false);
        assert_eq!(data["personal_content"], false);
    }

    #[test]
    fn r101_joint_metrics_hide_partial_and_stale_mae_without_causing_authority() {
        let mut metrics = fresh_model_fixture();
        let joint = &mut metrics.machine_understanding.joint_resource_evidence;
        joint.cohorts_started = 1;
        joint.pair_count = 16;
        joint.training_resolved = 8;
        joint.heldout_scored = 7;
        joint.rss_model_mae_bytes = Some(1024.0);
        joint.rss_persistence_mae_bytes = Some(2048.0);
        joint.historical_censored = 3;
        let partial = evidence_from_metrics(metrics.clone());
        let exposed = &partial["joint_resources"];
        assert_eq!(exposed["cohorts_started"], 1);
        assert_eq!(exposed["heldout_scored"], 7);
        assert_eq!(exposed["rss_model_mae_bytes"], Value::Null);
        assert_eq!(exposed["rss_persistence_mae_bytes"], Value::Null);
        assert_eq!(exposed["historical_censored"], 3);
        assert_eq!(exposed["core_authority"], false);
        assert_eq!(exposed["causal_proof"], false);
        metrics
            .machine_understanding
            .joint_resource_evidence
            .pair_count = 17;
        metrics
            .machine_understanding
            .joint_resource_evidence
            .heldout_scored = 8;
        metrics
            .machine_understanding
            .joint_resource_evidence
            .historical_completed = 1;
        let complete = evidence_from_metrics(metrics.clone());
        assert_eq!(complete["joint_resources"]["rss_model_mae_bytes"], 1024.0);
        metrics.machine_understanding.model_watermark_host_ns = Some(1);
        let stale = evidence_from_metrics(metrics);
        assert_eq!(stale["joint_resources"], Value::Null);
    }

    #[test]
    fn r103_completed_history_remains_visible_after_source_regrant() {
        let mut metrics = fresh_model_fixture();
        let joint = &mut metrics.machine_understanding.joint_resource_evidence;
        // Regrant reset all live cohort fields without erasing descriptive
        // historical completion. A completed cohort is not current authority.
        joint.cohorts_started = 1;
        joint.historical_completed = 1;
        joint.historical_rss_model_worse = 1;
        assert_eq!(joint.pair_count, 0);
        let view = evidence_from_metrics(metrics.clone());
        assert_eq!(view["joint_resources"]["cohorts_started"], 1);
        assert_eq!(view["joint_resources"]["historical_completed"], 1);
        assert_eq!(view["joint_resources"]["historical_rss_model_worse"], 1);
        assert_eq!(view["joint_resources"]["rss_model_mae_bytes"], Value::Null);
        assert_eq!(view["joint_resources"]["live"], false);
        assert_eq!(view["joint_resources"]["core_authority"], false);
        metrics.machine_understanding.model_watermark_host_ns = Some(1);
        assert_eq!(
            evidence_from_metrics(metrics)["joint_resources"],
            Value::Null
        );
    }

    #[test]
    fn m04_empty_denominator_and_invalid_census_never_become_faux_100_percent() {
        let mut metrics = RuntimeMetrics {
            last_cycle_at: Some(chrono::Utc::now()),
            daemon_epoch: 9,
            ..RuntimeMetrics::default()
        };
        metrics.machine_understanding.available = true;
        metrics.machine_understanding.model_watermark_host_ns =
            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
        metrics.machine_understanding.model_daemon_epoch = Some(9);
        metrics.machine_understanding.process_observed = Some(9);
        metrics.machine_understanding.process_expected = Some(4);
        let data = evidence_from_metrics(metrics);
        assert_eq!(data["coverage"]["sources_total"], Value::Null);
        assert_eq!(data["coverage"]["verified_source_fraction"], Value::Null);
        assert_eq!(data["coverage"]["process_census"], Value::Null);
        assert_eq!(data["self_model"], Value::Null);
        assert_eq!(data["missing"][0], "no-source-status-coverage");
    }

    #[test]
    fn m05_future_or_old_sample_never_authorizes_fresh_claims() {
        for timestamp in [
            chrono::Utc::now() + chrono::Duration::seconds(10),
            chrono::Utc::now() - chrono::Duration::minutes(1),
        ] {
            let mut metrics = RuntimeMetrics {
                last_cycle_at: Some(timestamp),
                daemon_epoch: 9,
                ..RuntimeMetrics::default()
            };
            metrics.machine_understanding.available = true;
            metrics.machine_understanding.model_watermark_host_ns =
                apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
            metrics.machine_understanding.model_daemon_epoch = Some(9);
            metrics.machine_understanding.sources_verified = 5;
            let data = evidence_from_metrics(metrics);
            assert_eq!(data["available"], false);
            assert_eq!(data["coverage"], Value::Null);
            assert_eq!(data["self_model"], Value::Null);
        }
    }

    fn fresh_model_fixture() -> RuntimeMetrics {
        let mut metrics = RuntimeMetrics {
            last_cycle_at: Some(chrono::Utc::now()),
            daemon_epoch: 9,
            ..RuntimeMetrics::default()
        };
        metrics.machine_understanding.available = true;
        metrics.machine_understanding.model_watermark_host_ns =
            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
        metrics.machine_understanding.model_daemon_epoch = Some(9);
        metrics.machine_understanding.sources_verified = 3;
        metrics.machine_understanding.sources_partial = 1;
        metrics.machine_understanding.sources_unavailable = 2;
        metrics
    }

    #[test]
    fn f01_f02_f05_legacy_or_wrong_epoch_cannot_authenticate_machine_publication() {
        let now_utc = chrono::Utc::now();
        let now_host_ns = 30_000_000_000_u64;
        let mut metrics = fresh_model_fixture();
        metrics.last_cycle_at = Some(now_utc);

        metrics.machine_understanding.model_watermark_host_ns = None;
        assert_eq!(
            model_freshness_at(&metrics, now_utc, Some(now_host_ns)).reason,
            "model-publication-unknown"
        );
        metrics.machine_understanding.model_watermark_host_ns = Some(now_host_ns);
        metrics.machine_understanding.model_daemon_epoch = None;
        assert_eq!(
            model_freshness_at(&metrics, now_utc, Some(now_host_ns)).reason,
            "model-publication-unknown"
        );
        metrics.machine_understanding.model_daemon_epoch = Some(10);
        assert_eq!(
            model_freshness_at(&metrics, now_utc, Some(now_host_ns)).reason,
            "model-daemon-epoch-mismatch"
        );
        metrics.machine_understanding.model_daemon_epoch = Some(9);
        metrics.daemon_epoch = 0;
        assert_eq!(
            model_freshness_at(&metrics, now_utc, Some(now_host_ns)).reason,
            "model-daemon-epoch-mismatch"
        );
        metrics.daemon_epoch = 9;
        assert!(model_freshness_at(&metrics, now_utc, Some(now_host_ns)).model_available);
    }

    #[test]
    fn f02_f05_f06_stale_future_and_unobserved_model_samples_fail_closed() {
        let now_utc = chrono::Utc::now();
        let now_host_ns = 30_000_000_000_u64;
        let mut metrics = fresh_model_fixture();
        metrics.last_cycle_at = Some(now_utc);
        for (watermark, now, expected) in [
            (
                Some(24_999_999_999),
                Some(now_host_ns),
                "model-publication-stale-or-future",
            ),
            (
                Some(now_host_ns + 1),
                Some(now_host_ns),
                "model-publication-stale-or-future",
            ),
            (
                Some(0),
                Some(now_host_ns),
                "model-publication-stale-or-future",
            ),
            (Some(now_host_ns), None, "model-publication-stale-or-future"),
        ] {
            metrics.machine_understanding.model_watermark_host_ns = watermark;
            let checked = model_freshness_at(&metrics, now_utc, now);
            assert!(!checked.model_available);
            assert_eq!(checked.reason, expected);
        }
        metrics.machine_understanding.model_watermark_host_ns = Some(now_host_ns);
        metrics.last_cycle_at = Some(now_utc - chrono::Duration::seconds(6));
        assert_eq!(
            model_freshness_at(&metrics, now_utc, Some(now_host_ns)).reason,
            "stale-or-unknown-timestamp"
        );
    }

    #[test]
    fn f03_f04_f05_fresh_daemon_old_machine_is_unknown_across_all_projections() {
        let mut metrics = fresh_model_fixture();
        let host_now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
            .expect("host monotonic for deterministic age comparison");
        // A prior model publication is retained while the daemon's timestamp
        // advances: this is exactly the rejected-world-snapshot failure mode.
        metrics.machine_understanding.model_watermark_host_ns =
            Some(host_now.saturating_sub(10_000_000_000));
        let technical = metrics_view(metrics.clone());
        let coverage = coverage_from_technical(&technical);
        let evidence = evidence_from_metrics(metrics);
        assert_eq!(technical["available"], true);
        assert_eq!(technical["machine_understanding"]["available"], false);
        assert_eq!(
            technical["machine_understanding"]["reason"],
            "model-publication-stale-or-future"
        );
        assert_eq!(
            technical["machine_understanding"]["sources_verified"],
            Value::Null
        );
        assert_eq!(coverage["daemon_available"], true);
        assert_eq!(coverage["available"], false);
        assert_eq!(coverage["machine_understanding"], Value::Null);
        assert_eq!(
            coverage["missing"][0],
            "machine-understanding-publication-unverified"
        );
        assert_eq!(evidence["available"], false);
        assert_eq!(evidence["coverage"], Value::Null);
        assert_eq!(evidence["self_model"], Value::Null);
        assert_eq!(evidence["reason"], "model-publication-stale-or-future");
        assert_eq!(evidence["causal_benefit_proven"], false);
    }

    #[test]
    fn f03_f05_fresh_matching_model_does_not_conflate_partial_with_verified() {
        let metrics = fresh_model_fixture();
        let technical = metrics_view(metrics.clone());
        let coverage = coverage_from_technical(&technical);
        let evidence = evidence_from_metrics(metrics);
        assert_eq!(technical["machine_understanding"]["available"], true);
        assert_eq!(coverage["available"], true);
        assert_eq!(evidence["available"], true);
        assert_eq!(evidence["coverage"]["sources_total"], 6);
        assert_eq!(evidence["coverage"]["verified_source_fraction"], 0.5);
        assert_eq!(
            evidence["model_freshness"],
            "model-monotonic-watermark-and-epoch"
        );
        assert_eq!(evidence["observed_user_benefit"], false);
    }
}
