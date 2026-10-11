//! Capability discovery and feasibility before planning (plan C06).

use crate::engine::recovery_telemetry::{
    freshness, FreshnessProfile, RecoverySnapshot, SignalFreshness,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Supported,
    Unsupported,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub action_kind: String,
    pub support: Support,
    pub privilege: String,
    pub reason_if_not: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CapabilityCatalog {
    pub os_version: String,
    pub privileged: bool,
    pub caps: BTreeMap<String, Capability>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exclusion {
    pub action_kind: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct DecisionContext {
    pub viable: Vec<String>,
    pub excluded: Vec<Exclusion>,
    pub profile_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRole {
    pub boot_id: String,
    pub pid: u32,
    pub role: &'static str,
}

pub fn discover_capabilities(os_version: &str, privileged: bool) -> CapabilityCatalog {
    let mut caps = BTreeMap::new();
    let add = |m: &mut BTreeMap<String, Capability>,
               kind: &str,
               support: Support,
               reason: Option<&str>| {
        m.insert(
            kind.into(),
            Capability {
                action_kind: kind.into(),
                support,
                privilege: if privileged {
                    "root".into()
                } else {
                    "user".into()
                },
                reason_if_not: reason.map(str::to_string),
            },
        );
    };
    add(
        &mut caps,
        "boost",
        if privileged {
            Support::Supported
        } else {
            Support::Unsupported
        },
        None,
    );
    add(
        &mut caps,
        "chromium_ecore",
        if privileged {
            Support::Supported
        } else {
            Support::Unsupported
        },
        None,
    );
    add(
        &mut caps,
        "freeze_windowserver",
        Support::Unsupported,
        Some("critical role excluded"),
    );
    add(
        &mut caps,
        "mystery_actuator",
        Support::Unknown,
        Some("unknown capability"),
    );
    if !privileged {
        caps.get_mut("boost").unwrap().reason_if_not = Some("permission absent".into());
    }
    CapabilityCatalog {
        os_version: os_version.into(),
        privileged,
        caps,
    }
}

pub fn is_critical_role(role: &ProcessRole) -> bool {
    matches!(role.role, "windowserver" | "launchd" | "kernel_task")
}

pub fn feasible(
    snapshot: &RecoverySnapshot,
    catalog: &CapabilityCatalog,
    profile_id: &str,
    media_metric_id: &str,
    media_profile: &FreshnessProfile,
    critical: &[ProcessRole],
) -> DecisionContext {
    let mut excluded = Vec::new();
    let mut viable = Vec::new();

    for (kind, cap) in &catalog.caps {
        match cap.support {
            Support::Unknown => excluded.push(Exclusion {
                action_kind: kind.clone(),
                reason: "unknown capability not executable".into(),
            }),
            Support::Unsupported => excluded.push(Exclusion {
                action_kind: kind.clone(),
                reason: cap
                    .reason_if_not
                    .clone()
                    .unwrap_or_else(|| "unsupported".into()),
            }),
            Support::Supported => {
                if kind.contains("windowserver")
                    || critical
                        .iter()
                        .any(|c| is_critical_role(c) && kind.contains("freeze"))
                {
                    excluded.push(Exclusion {
                        action_kind: kind.clone(),
                        reason: "critical process role".into(),
                    });
                    continue;
                }
                if let Some(m) = snapshot
                    .metrics
                    .iter()
                    .find(|m| m.metric_id == media_metric_id)
                {
                    let st = freshness(m, snapshot.monotonic_ns, media_profile);
                    if matches!(
                        st,
                        SignalFreshness::Stale
                            | SignalFreshness::Missing
                            | SignalFreshness::Unsupported
                            | SignalFreshness::Error
                    ) && (kind == "boost" || kind == "chromium_ecore")
                    {
                        // unknown/stale media blocks speculative actuation that requires media awareness
                        if st != SignalFreshness::Valid {
                            excluded.push(Exclusion {
                                action_kind: kind.clone(),
                                reason: format!("media signal {st:?}"),
                            });
                            continue;
                        }
                    }
                }
                viable.push(kind.clone());
            }
        }
    }

    DecisionContext {
        viable,
        excluded,
        profile_id: profile_id.into(),
    }
}
