use anyhow::Context;
use apollo_engine::engine::gold_distill::DistillEpisodeState;
use apollo_engine::engine::gold_distill_client;
use apollo_engine::engine::protocol::{DaemonRequest, DaemonResponse};
use apollo_engine::engine::types::RuntimeMetrics;

use super::send_request;

pub fn run() -> anyhow::Result<()> {
    if let Ok(key) = std::env::var("TYPESAFE_API_KEY") {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            let path = gold_distill_client::persist_key(trimmed)
                .context("no se pudo guardar ~/.config/apollo/typesafe.key")?;
            println!("clave guardada (0600) en {}", path.display());
        }
    }
    if gold_distill_client::load_key().is_none() {
        anyhow::bail!("no hay clave. export TYPESAFE_API_KEY=... y vuelve a correr distill-gold");
    }

    let metrics = match send_request(DaemonRequest::GetMetrics) {
        Ok(DaemonResponse::Metrics(metrics)) => Some(metrics),
        Ok(DaemonResponse::Error { message }) => {
            eprintln!("daemon: {message}");
            None
        }
        Ok(_) => None,
        Err(err) => {
            eprintln!("daemon no alcanzada: {err}");
            None
        }
    };

    let state = match metrics.as_ref() {
        Some(metrics) => state_from_metrics(metrics),
        None => DistillEpisodeState {
            action_key: "none".to_string(),
            ..DistillEpisodeState::default()
        },
    };
    let features = gold_distill_client::label_episode(&state)
        .map_err(|err| anyhow::anyhow!("TypeSafe: {}", err.as_str()))?;
    let decision = features.decision();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "action_key": state.action_key,
            "target": state.target,
            "foreground": state.foreground,
            "matcher_who": state.matcher_who,
            "regime": features.regime,
            "regime_confidence": features.regime_confidence,
            "target_visible": features.target_visible,
            "outcome_confounded": features.outcome_confounded,
            "ux_visible": features.ux_visible,
            "ux_confidence": features.ux_confidence,
            "who_agrees": features.who_agrees,
            "admit_gold": decision.admit_gold,
            "quality_scale": decision.quality_scale,
        }))?
    );
    Ok(())
}

fn state_from_metrics(metrics: &RuntimeMetrics) -> DistillEpisodeState {
    let ram_occupancy = if metrics.ram_total_bytes == 0 {
        0.0
    } else {
        metrics.ram_used_bytes as f64 / metrics.ram_total_bytes as f64
    };
    DistillEpisodeState {
        action_key: if metrics.last_episode_action.is_empty() {
            "none".to_string()
        } else {
            metrics.last_episode_action.clone()
        },
        target: metrics.last_episode_target.clone(),
        foreground: metrics
            .foreground_app
            .as_ref()
            .map(|app| app.name.clone())
            .unwrap_or_default(),
        matcher_who: metrics.reflex_match.who.clone(),
        matcher_kind: metrics.reflex_match.act.clone(),
        matcher_lane: metrics.reflex_match.lane.clone(),
        expected_utility: Some(metrics.last_episode_predicted_gain),
        measured_utility: Some(metrics.last_episode_utility),
        memory_pressure: metrics.memory_pressure,
        ram_occupancy,
        compressor_occupancy: metrics.compressed_memory_ratio,
        swap_bytes: metrics.swap_used_bytes,
        media_active: false,
        target_present_after: None,
        confounder_count: 0,
    }
}
