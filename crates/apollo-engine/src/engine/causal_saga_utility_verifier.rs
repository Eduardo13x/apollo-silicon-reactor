//! Independently replay Apollo's conservative utility equations from the
//! retained twenty-axis world-state transition, never from producer outputs.
//! Contract v1: binary64, ordered left-to-right accumulation, explicit clamp,
//! missing axes excluded, zero tolerance for same-platform deterministic math.
use super::telemetry_medallion::{ActuatorFamily, UtilityDecomposition, WorldStateDelta};

fn weighted_gain(world: &WorldStateDelta, terms: &[(usize, f64, f64)]) -> f64 {
    let axes = world.values();
    let mut numerator = 0.0;
    let mut denominator = 0.0;
    for (axis, weight, direction) in terms.iter().copied() {
        if world.is_observed(axis) {
            numerator += weight * direction * axes[axis];
            denominator += weight;
        }
    }
    if denominator <= f64::EPSILON {
        0.0
    } else {
        (numerator / denominator).clamp(-1.0, 1.0)
    }
}

fn action_cost(family: ActuatorFamily) -> f64 {
    use ActuatorFamily::*;
    match family {
        Freeze | Quarantine => 0.020,
        Sysctl => 0.015,
        Throttle | PredictivePreThrottle => 0.010,
        Memorystatus | PredictivePurge => 0.008,
        Boost | MarkovPrewarm | ChromiumPurge => 0.004,
        ThreadQos | InteractionQos | IoShaping | ChromiumEcore | ChromiumJetsam => 0.003,
        Spotlight | PredictiveThreshold | PredictiveProfile | Coordinated | Unfreeze => 0.005,
    }
}

fn recompute(family: ActuatorFamily, state: WorldStateDelta) -> UtilityDecomposition {
    // These weights are intentionally copied, not imported from the producer.
    // Any producer change must update the contract version and both proof paths.
    let experience_gain = weighted_gain(
        &state,
        &[
            (1, 0.40, 1.0),
            (2, 0.25, -1.0),
            (11, 0.12, -1.0),
            (12, 0.10, -1.0),
            (7, 0.08, -1.0),
            (4, 0.05, -1.0),
        ],
    );
    let performance_gain = weighted_gain(
        &state,
        &[
            (4, 0.22, -1.0),
            (7, 0.18, -1.0),
            (11, 0.15, -1.0),
            (13, 0.12, -1.0),
            (14, 0.10, -1.0),
            (15, 0.08, -1.0),
            (12, 0.08, -1.0),
            (10, 0.07, -1.0),
        ],
    );
    let stability_gain = weighted_gain(
        &state,
        &[
            (17, 0.20, -1.0),
            (0, 0.15, -1.0),
            (8, 0.12, -1.0),
            (9, 0.12, -1.0),
            (10, 0.12, -1.0),
            (6, 0.12, -1.0),
            (5, 0.10, -1.0),
            (7, 0.07, -1.0),
        ],
    );
    let resource_gain = weighted_gain(
        &state,
        &[
            (0, 0.18, -1.0),
            (8, 0.14, -1.0),
            (9, 0.12, -1.0),
            (10, 0.10, -1.0),
            (6, 0.10, -1.0),
            (4, 0.10, -1.0),
            (13, 0.08, -1.0),
            (16, 0.06, -1.0),
            (14, 0.06, -1.0),
            (15, 0.06, -1.0),
        ],
    );
    let energy_gain = weighted_gain(
        &state,
        &[
            (3, 0.50, -1.0),
            (5, 0.20, -1.0),
            (4, 0.10, -1.0),
            (16, 0.10, -1.0),
            (18, 0.10, -1.0),
        ],
    );
    let self_cost_gain = weighted_gain(&state, &[(18, 0.70, -1.0), (19, 0.30, -1.0)]);
    let system_gain = (0.30 * stability_gain
        + 0.25 * performance_gain
        + 0.20 * resource_gain
        + 0.15 * energy_gain
        + 0.10 * self_cost_gain)
        .clamp(-1.0, 1.0);
    let human_gain = experience_gain;
    let intervention_cost = action_cost(family);
    let mut apollo_utility =
        (0.60 * human_gain + 0.40 * system_gain - intervention_cost).clamp(-1.0, 1.0);
    if (state.is_observed(1) && state.fluidity < -0.02
        || state.is_observed(7) && state.stall > 0.02)
        && (!apollo_utility.is_finite() || apollo_utility > -0.02)
    {
        apollo_utility = -0.02;
    }
    if stability_gain < -0.03 && apollo_utility > -0.03 {
        apollo_utility = -0.03;
    }
    UtilityDecomposition {
        experience_gain,
        performance_gain,
        stability_gain,
        resource_gain,
        energy_gain,
        self_cost_gain,
        observed_axes: state.observed_axes,
        system_gain,
        human_gain,
        intervention_cost,
        apollo_utility,
    }
}

/// Rejects a rehashed Gold record whose utility fields do not follow the
/// retained sensor-axis equation. Does not authenticate the physical sensors.
pub(crate) fn verifies(
    family: ActuatorFamily,
    state: WorldStateDelta,
    actual: UtilityDecomposition,
) -> bool {
    if !state.is_finite() {
        return false;
    }
    let expected = recompute(family, state);
    let a = [
        actual.experience_gain,
        actual.performance_gain,
        actual.stability_gain,
        actual.resource_gain,
        actual.energy_gain,
        actual.self_cost_gain,
        actual.system_gain,
        actual.human_gain,
        actual.intervention_cost,
        actual.apollo_utility,
    ];
    let b = [
        expected.experience_gain,
        expected.performance_gain,
        expected.stability_gain,
        expected.resource_gain,
        expected.energy_gain,
        expected.self_cost_gain,
        expected.system_gain,
        expected.human_gain,
        expected.intervention_cost,
        expected.apollo_utility,
    ];
    actual.observed_axes == expected.observed_axes
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.is_finite() && x.to_bits() == y.to_bits())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_math_matches_producer_for_all_families_and_sensor_masks() {
        for family in ActuatorFamily::ALL {
            for mask in [0, 1, 1 << 1, 1 << 7, 0xfffff, 0xaaaaa, 0x55555] {
                let mut state = WorldStateDelta::default().with_observed_axes(mask);
                state.fluidity = -0.08;
                state.stall = 0.11;
                state.energy = -0.07;
                state.cpu = 0.04;
                state.latency = 0.12;
                let truth = super::super::telemetry_medallion::decompose_utility(family, state);
                assert!(verifies(family, state, truth), "{family:?} {mask:#x}");
                let mut forged = truth;
                forged.apollo_utility += 0.001;
                assert!(!verifies(family, state, forged));
                forged = truth;
                forged.observed_axes ^= 1;
                assert!(!verifies(family, state, forged));
            }
        }
    }
}
