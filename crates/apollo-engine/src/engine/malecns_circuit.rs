//! A measured MaleCNS v1.0 pathway, not a randomly generated topology.
//! Only ALPN -> KC -> MBON connections are retained. Normalized count-based
//! propagation and the telemetry adapter are engineering assumptions, not
//! measured electrophysiology or a whole-animal simulation.

use std::sync::OnceLock;

use serde::Deserialize;

pub const PN_COUNT: usize = 155;
pub const KC_COUNT: usize = 1912;
pub const MBON_COUNT: usize = 45;
pub const EDGE_COUNT: usize = 33_596;
pub const DATASET: &str = "male-cns:v1.0/right-ALPN-KC-MBON";

/// SHA-256 of the generated `malecns-right-mb-v1.json`, as recorded in
/// `assets/MALECNS-NOTICE.md`. Exposed as a const so a record of what the
/// circuit said can name the exact bytes that said it, rather than pointing at
/// prose no machine reads.
///
/// ponytail: this is the *recorded* hash, not one computed from [`DATA`] at
/// build time — apollo-engine has no digest dependency and this campaign is not
/// the place to add one. The ceiling is that editing the asset without editing
/// the notice would leave this stale. Upgrade path: a `build.rs` that hashes
/// the asset and emits this const, at the cost of a `sha2` build dependency.
pub const CIRCUIT_SHA256: &str = "23b3a0922ebf966715988b1cd0c7f2c94aa97c0349d9edf5f2846452eed37180";

const DATA: &str = include_str!("../../assets/malecns-right-mb-v1.json");

#[derive(Deserialize)]
struct MeasuredCircuit {
    schema: u16,
    dataset: String,
    side: String,
    pn: Vec<u64>,
    kc: Vec<u64>,
    mbon: Vec<u64>,
    pn_kc: Vec<[usize; 3]>,
    kc_mbon: Vec<[usize; 3]>,
}

struct Circuit {
    pn_kc: Vec<(u16, u16, f32)>,
    kc_mbon: Vec<(u16, u16, f32)>,
}

static CIRCUIT: OnceLock<Result<Circuit, &'static str>> = OnceLock::new();

/// Called when the engine is constructed, before entering its control loop.
pub fn initialize() -> bool {
    CIRCUIT.get_or_init(load).is_ok()
}

fn load() -> Result<Circuit, &'static str> {
    let data: MeasuredCircuit =
        serde_json::from_str(DATA).map_err(|_| "invalid connectome JSON")?;
    if data.schema != 1
        || data.dataset != "male-cns:v1.0"
        || data.side != "R"
        || data.pn.len() != PN_COUNT
        || data.kc.len() != KC_COUNT
        || data.mbon.len() != MBON_COUNT
        || data.pn_kc.len() != 11_062
        || data.kc_mbon.len() != 22_534
    {
        return Err("unexpected connectome identity or dimensions");
    }
    for ids in [&data.pn, &data.kc, &data.mbon] {
        if ids.iter().any(|id| *id == 0) || ids.windows(2).any(|p| p[0] >= p[1]) {
            return Err("invalid neuron identities");
        }
    }
    Ok(Circuit {
        pn_kc: normalize(&data.pn_kc, PN_COUNT, KC_COUNT)?,
        kc_mbon: normalize(&data.kc_mbon, KC_COUNT, MBON_COUNT)?,
    })
}

fn normalize(
    edges: &[[usize; 3]],
    sources: usize,
    targets: usize,
) -> Result<Vec<(u16, u16, f32)>, &'static str> {
    let mut totals = vec![0_u64; targets];
    let mut previous = None;
    for &[source, target, count] in edges {
        if source >= sources
            || target >= targets
            || count == 0
            || count > 1_000_000
            || previous.is_some_and(|key| key >= (source, target))
        {
            return Err("invalid or duplicate measured edge");
        }
        previous = Some((source, target));
        totals[target] += count as u64;
    }
    if totals.contains(&0) {
        return Err("disconnected target");
    }
    Ok(edges
        .iter()
        .map(|&[source, target, count]| {
            (
                source as u16,
                target as u16,
                count as f32 / totals[target] as f32,
            )
        })
        .collect())
}

/// O(measured edges + neurons), fixed stack buffers and no per-call allocation.
/// Returning None disables the forecast; there is no random-topology fallback.
pub fn encode(features: &[f32]) -> Option<[f32; MBON_COUNT]> {
    if features.is_empty() || features.len() > 256 || features.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let circuit = CIRCUIT.get()?.as_ref().ok()?;
    let mut pn = [0.0_f32; PN_COUNT];
    // Explicit non-biological adapter: alternate ON/OFF channels of bounded
    // telemetry. Internal connections below remain the measured graph.
    for (index, value) in pn.iter_mut().enumerate() {
        let feature = features[(index / 2) % features.len()];
        let bounded = feature / (1.0 + feature.abs());
        *value = (0.5
            + if index % 2 == 0 {
                0.5 * bounded
            } else {
                -0.5 * bounded
            })
        .clamp(0.0, 1.0);
    }
    Some(propagate(circuit, &pn))
}

fn propagate(circuit: &Circuit, pn: &[f32; PN_COUNT]) -> [f32; MBON_COUNT] {
    let mut kc = [0.0_f32; KC_COUNT];
    for &(source, target, weight) in &circuit.pn_kc {
        kc[target as usize] += pn[source as usize] * weight;
    }
    // Population inhibition is a declared approximation, not an added
    // biological synapse. No recurrent or modulatory edges are being claimed.
    let inhibition = kc.iter().sum::<f32>() / KC_COUNT as f32;
    for value in &mut kc {
        *value = (*value - inhibition).max(0.0);
    }
    let mut mbon = [0.0_f32; MBON_COUNT];
    for &(source, target, weight) in &circuit.kc_mbon {
        mbon[target as usize] += kc[source as usize] * weight;
    }
    mbon
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malecns_measured_asset_has_exact_identity_and_bounded_graph() {
        assert!(initialize());
        let circuit = CIRCUIT.get().unwrap().as_ref().unwrap();
        assert_eq!(circuit.pn_kc.len() + circuit.kc_mbon.len(), EDGE_COUNT);
        let data: MeasuredCircuit = serde_json::from_str(DATA).unwrap();
        assert!(data.mbon.contains(&10013));
        assert_eq!(data.pn.len() + data.kc.len() + data.mbon.len(), 2112);
    }

    #[test]
    fn malecns_real_edges_drive_outputs_and_ablation_removes_them() {
        assert!(initialize());
        let a = encode(&[0.9, 0.0, 0.1, 0.8]).unwrap();
        let b = encode(&[0.0, 0.9, 0.8, 0.1]).unwrap();
        assert_eq!(a, encode(&[0.9, 0.0, 0.1, 0.8]).unwrap());
        assert!(a.iter().zip(b).any(|(x, y)| (*x - y).abs() > 1e-6));
        assert!(a.iter().any(|x| *x > 0.0));
        assert_eq!(
            propagate(
                &Circuit {
                    pn_kc: vec![],
                    kc_mbon: vec![]
                },
                &[0.5; PN_COUNT]
            ),
            [0.0; MBON_COUNT]
        );
        assert!(encode(&[f32::NAN]).is_none());
        assert!(encode(&[]).is_none());
    }

    #[test]
    fn malecns_rejects_forged_indices_counts_and_duplicates() {
        assert!(normalize(&[[2, 0, 1]], 1, 1).is_err());
        assert!(normalize(&[[0, 0, 0]], 1, 1).is_err());
        assert!(normalize(&[[0, 0, 1], [0, 0, 2]], 1, 1).is_err());
        assert!(normalize(&[[0, 0, 1]], 1, 2).is_err());
    }
}
