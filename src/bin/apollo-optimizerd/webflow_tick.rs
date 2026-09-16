use std::collections::VecDeque;

use apollo_engine::engine::webflow_controller::{
    WebFlowController, WebFlowCounters, WebFlowIntent, WebFlowRolloutPhase, WebFlowTickInput,
    WebWorldObservation, MAX_WEBFLOW_EVENT_AGE_MS,
};
use apollo_engine::engine::webflow_types::{
    ExtensionStatus, FeatureCapabilities, OpaqueId, ReceivedWebFlowEvent, WebFlowEvent,
    WebFlowMetrics, WebFlowPhase, WebFlowSource, WebFlowTransport, WebVitalsDelta,
    WebVitalsNavigationKey, WebVitalsSnapshotResult, WebVitalsSnapshotTracker,
    MAX_WEB_VITALS_NAVIGATIONS, WEBFLOW_SCHEMA_VERSION,
};

/// Bounded per-metric sample ring for browser Web Vitals. The extension is an
/// untrusted producer, so the window is fixed-size and never grows with input.
///
/// The `event_duration` ring holds individual `PerformanceEventTiming.duration`
/// values, **not** interactions: it cannot yield INP, only the tail of single
/// entries above the collector's threshold.
const MAX_VITALS_SAMPLES: usize = 64;
const MAX_BROWSER_SEQUENCE_BASELINES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SequenceAdmission {
    Accepted,
    Duplicate,
    OutOfOrder,
}

#[derive(Debug, Default)]
struct BrowserSequenceAdmission {
    baselines: VecDeque<(OpaqueId, u64)>,
    duplicates: u64,
    out_of_order: u64,
    evictions: u64,
}

impl BrowserSequenceAdmission {
    fn admit(&mut self, browser: OpaqueId, sequence: u64) -> SequenceAdmission {
        if let Some(index) = self.baselines.iter().position(|(id, _)| *id == browser) {
            let previous = self.baselines[index].1;
            if sequence == previous {
                self.duplicates = self.duplicates.saturating_add(1);
                return SequenceAdmission::Duplicate;
            }
            if sequence < previous {
                self.out_of_order = self.out_of_order.saturating_add(1);
                return SequenceAdmission::OutOfOrder;
            }
            self.baselines.remove(index);
        } else if self.baselines.len() == MAX_BROWSER_SEQUENCE_BASELINES {
            self.baselines.pop_front();
            self.evictions = self.evictions.saturating_add(1);
        }
        self.baselines.push_back((browser, sequence));
        SequenceAdmission::Accepted
    }

    fn clear(&mut self) {
        self.baselines.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WebVitalsPresentation {
    metrics: WebFlowMetrics,
    transport: WebFlowTransport,
    schema_version: u16,
    extension_version: Option<String>,
    bridge_version: Option<String>,
    feature_capabilities: FeatureCapabilities,
}

impl WebVitalsPresentation {
    fn from_event(event: &WebFlowEvent) -> Self {
        let mut metrics = event.metrics;
        metrics.interaction_count = None;
        metrics.interactions_dropped = None;
        metrics.input_delay_total_ms = None;
        metrics.processing_total_ms = None;
        metrics.presentation_total_ms = None;
        Self {
            metrics,
            transport: event.transport,
            schema_version: event.schema_version,
            extension_version: event.extension_version.clone(),
            bridge_version: event.bridge_version.clone(),
            feature_capabilities: event.feature_capabilities,
        }
    }
}

#[derive(Debug, Default)]
struct WebVitalsPresentationTracker {
    presentations: VecDeque<(WebVitalsNavigationKey, WebVitalsPresentation)>,
}

impl WebVitalsPresentationTracker {
    fn changed(&mut self, event: &WebFlowEvent) -> bool {
        let key = WebVitalsNavigationKey::from_event(event);
        let presentation = WebVitalsPresentation::from_event(event);
        if let Some(index) = self
            .presentations
            .iter()
            .position(|(existing, _)| *existing == key)
        {
            let unchanged = self.presentations[index].1 == presentation;
            self.presentations.remove(index);
            self.presentations.push_back((key, presentation));
            return !unchanged;
        }
        if self.presentations.len() == MAX_WEB_VITALS_NAVIGATIONS {
            self.presentations.pop_front();
        }
        self.presentations.push_back((key, presentation));
        true
    }

    fn clear(&mut self) {
        self.presentations.clear();
    }
}

/// Nearest-rank p95 over a bounded sample window. Selection is linear and only
/// copies the ring once; no full ordering is needed for one percentile.
fn vitals_p95(samples: impl IntoIterator<Item = u32>) -> Option<f64> {
    let mut values: Vec<u32> = samples.into_iter().collect();
    if values.is_empty() {
        return None;
    }
    let rank = ((values.len() as f64) * 0.95).ceil() as usize;
    let index = rank.clamp(1, values.len()) - 1;
    let (_, percentile, _) = values.select_nth_unstable(index);
    Some(f64::from(*percentile))
}

#[derive(Debug, Default)]
struct VitalsWindow {
    lcp_ms: VecDeque<u32>,
    event_duration_ms: VecDeque<u32>,
    /// Corrected per-interaction series. Kept apart from the entry-duration
    /// ring above so the two can never be folded into one reading.
    inp_estimate_ms: VecDeque<u32>,
    interaction_count: u64,
    interactions_dropped: u64,
    input_delay_total_ms: u64,
    processing_total_ms: u64,
    presentation_total_ms: u64,
    /// Browser-clock transport segments. Same-clock differences only.
    client_segment_ms: VecDeque<u32>,
    service_worker_wake_ms: VecDeque<u32>,
    cold_starts: u64,
    transport_samples: u64,
    max_tab_queue_depth: u32,
    /// Producer negotiation. A zero interaction count means something quite
    /// different when v1 events are flowing than when nothing arrives at all.
    accepted_v1: u64,
    accepted_v2: u64,
    last_extension_version: Option<String>,
    last_capabilities: FeatureCapabilities,
    last_event_at_ms: u64,
}

impl VitalsWindow {
    fn record_gauges(&mut self, metrics: &WebFlowMetrics) {
        for (value, ring) in [
            (metrics.lcp_ms, &mut self.lcp_ms),
            (metrics.event_duration_ms, &mut self.event_duration_ms),
            (metrics.inp_estimate_ms, &mut self.inp_estimate_ms),
        ] {
            let Some(value) = value else {
                continue;
            };
            if ring.len() >= MAX_VITALS_SAMPLES {
                ring.pop_front();
            }
            ring.push_back(value);
        }
    }

    fn record_delta(&mut self, delta: WebVitalsDelta) {
        self.interaction_count = self
            .interaction_count
            .saturating_add(u64::from(delta.interaction_count.unwrap_or(0)));
        self.interactions_dropped = self
            .interactions_dropped
            .saturating_add(u64::from(delta.interactions_dropped.unwrap_or(0)));
        self.input_delay_total_ms = self
            .input_delay_total_ms
            .saturating_add(u64::from(delta.input_delay_total_ms.unwrap_or(0)));
        self.processing_total_ms = self
            .processing_total_ms
            .saturating_add(u64::from(delta.processing_total_ms.unwrap_or(0)));
        self.presentation_total_ms = self
            .presentation_total_ms
            .saturating_add(u64::from(delta.presentation_total_ms.unwrap_or(0)));
    }

    fn clear(&mut self) {
        self.lcp_ms.clear();
        self.event_duration_ms.clear();
        self.inp_estimate_ms.clear();
        self.interaction_count = 0;
        self.interactions_dropped = 0;
        self.input_delay_total_ms = 0;
        self.processing_total_ms = 0;
        self.presentation_total_ms = 0;
        self.client_segment_ms.clear();
        self.service_worker_wake_ms.clear();
        self.cold_starts = 0;
        self.transport_samples = 0;
        self.max_tab_queue_depth = 0;
    }

    fn record_producer(&mut self, event: &WebFlowEvent, now_ms: u64) {
        if event.source == WebFlowSource::DaemonInference {
            return;
        }
        if event.schema_version >= 2 {
            self.accepted_v2 = self.accepted_v2.saturating_add(1);
        } else {
            self.accepted_v1 = self.accepted_v1.saturating_add(1);
        }
        if let Some(version) = event.extension_version.as_deref() {
            self.last_extension_version = Some(version.to_string());
        }
        if !event.feature_capabilities.is_empty() {
            self.last_capabilities = event.feature_capabilities;
        }
        self.last_event_at_ms = now_ms;
    }

    fn record_transport(&mut self, transport: &WebFlowTransport) {
        let mut observed = false;
        for (value, ring) in [
            (transport.client_segment_ms(), &mut self.client_segment_ms),
            (
                transport.service_worker_wake_ms(),
                &mut self.service_worker_wake_ms,
            ),
        ] {
            let Some(value) = value else { continue };
            observed = true;
            if ring.len() >= MAX_VITALS_SAMPLES {
                ring.pop_front();
            }
            ring.push_back(value.min(u64::from(u32::MAX)) as u32);
        }
        if transport.service_worker_cold_start == Some(true) {
            self.cold_starts = self.cold_starts.saturating_add(1);
        }
        self.max_tab_queue_depth = self
            .max_tab_queue_depth
            .max(transport.tab_queue_depth.unwrap_or(0));
        if observed {
            self.transport_samples = self.transport_samples.saturating_add(1);
        }
    }

    fn client_segment_p95_ms(&self) -> Option<f64> {
        vitals_p95(self.client_segment_ms.iter().copied())
    }

    fn service_worker_wake_p95_ms(&self) -> Option<f64> {
        vitals_p95(self.service_worker_wake_ms.iter().copied())
    }

    fn inp_estimate_p95_ms(&self) -> Option<f64> {
        vitals_p95(self.inp_estimate_ms.iter().copied())
    }

    fn lcp_p95_ms(&self) -> Option<f64> {
        vitals_p95(self.lcp_ms.iter().copied())
    }

    fn event_duration_tail_ms(&self) -> Option<f64> {
        vitals_p95(self.event_duration_ms.iter().copied())
    }

    /// Widest sample count backing the published p95s, so a reader can tell a
    /// three-sample guess from a settled measurement.
    fn samples(&self) -> u64 {
        [
            self.lcp_ms.len(),
            self.event_duration_ms.len(),
            self.inp_estimate_ms.len(),
            self.client_segment_ms.len(),
            self.service_worker_wake_ms.len(),
        ]
        .into_iter()
        .max()
        .unwrap_or(0) as u64
    }
}

pub fn is_supported_browser(name: &str) -> bool {
    const BROWSERS: &[&str] = &[
        "Brave Browser",
        "Google Chrome",
        "Microsoft Edge",
        "Chromium",
        "Arc",
        "Vivaldi",
        "Opera",
    ];
    let name = name.trim();
    BROWSERS.iter().any(|browser| {
        name == *browser
            || name
                .strip_prefix(browser)
                .is_some_and(|suffix| suffix.starts_with(' ') || suffix.starts_with(" Helper"))
    })
}

#[derive(Debug, Clone, Copy)]
pub struct WebFlowCycleInput<'a> {
    pub now_ms: u64,
    pub events: &'a [ReceivedWebFlowEvent],
    pub foreground_browser: bool,
    pub foreground_identity_available: bool,
    pub interaction_active: bool,
    pub browser_socket_active: bool,
    pub pressure_constrained: bool,
    pub thermal_constrained: bool,
    pub low_power: bool,
    pub sleeping: bool,
    pub kill_switch: bool,
    pub session_revision: u64,
    pub capability_revision: u64,
    pub control_p95_ms: f64,
    pub profile_matches: bool,
    pub failures_total: u64,
    pub rollback_failures_total: u64,
    pub protected_actions_total: u64,
}

#[derive(Debug, Clone)]
pub struct WebFlowCycleOutput {
    pub observation: WebWorldObservation,
    pub intent: Option<WebFlowIntent>,
    pub admitted: bool,
    pub mesh_events: Vec<WebFlowEvent>,
    pub counters: WebFlowCounters,
    pub rollout: WebFlowRolloutPhase,
    pub valid_health_cycles: u64,
    pub rollout_blocker: &'static str,
    /// p95 over the bounded Web Vitals window, `None` until the extension has
    /// reported at least one sample of that metric.
    pub lcp_p95_ms: Option<f64>,
    pub event_duration_tail_ms: Option<f64>,
    pub inp_estimate_ms: Option<f64>,
    pub interaction_count: u64,
    pub interactions_dropped: u64,
    pub input_delay_total_ms: u64,
    pub processing_total_ms: u64,
    pub presentation_total_ms: u64,
    pub transport_client_segment_p95_ms: Option<f64>,
    pub transport_sw_wake_p95_ms: Option<f64>,
    pub transport_cold_starts: u64,
    pub transport_samples: u64,
    pub transport_max_queue_depth: u32,
    pub extension_status: ExtensionStatus,
    pub extension_version: Option<String>,
    pub accepted_v1_total: u64,
    pub accepted_v2_total: u64,
    pub schema_rejected_total: u64,
    pub last_event_at_ms: u64,
    pub capabilities_bits: u32,
    /// Samples behind those p95s.
    pub vitals_samples: u64,
    pub vitals_deltas_total: u64,
    pub vitals_duplicates_total: u64,
    pub vitals_out_of_order_total: u64,
    pub vitals_resets_total: u64,
    pub vitals_evictions_total: u64,
}

pub struct WebFlowRuntime {
    controller: WebFlowController,
    inference_sequence: u64,
    inference_active: bool,
    last_exact_at_ms: Option<u64>,
    rollout: WebFlowRolloutPhase,
    valid_health_cycles: u64,
    baseline_failures: Option<(u64, u64, u64)>,
    rollout_blocker: &'static str,
    vitals: VitalsWindow,
    vitals_tracker: WebVitalsSnapshotTracker,
    presentation_tracker: WebVitalsPresentationTracker,
    sequence_admission: BrowserSequenceAdmission,
    vitals_session_revision: u64,
    vitals_capability_revision: u64,
    /// Payloads refused because their schema cannot be interpreted. Counted
    /// apart from accepted events so a mismatch never presents as silence.
    schema_rejected_total: u64,
}

impl WebFlowRuntime {
    pub fn new(rollout: WebFlowRolloutPhase) -> Self {
        Self {
            controller: WebFlowController::new(rollout),
            inference_sequence: 0,
            inference_active: false,
            last_exact_at_ms: None,
            rollout,
            schema_rejected_total: 0,
            valid_health_cycles: 0,
            baseline_failures: None,
            rollout_blocker: if rollout == WebFlowRolloutPhase::Shadow {
                "collecting-samples"
            } else {
                "configured"
            },
            vitals: VitalsWindow::default(),
            vitals_tracker: WebVitalsSnapshotTracker::new(),
            presentation_tracker: WebVitalsPresentationTracker::default(),
            sequence_admission: BrowserSequenceAdmission::default(),
            vitals_session_revision: 0,
            vitals_capability_revision: 0,
        }
    }

    pub fn needs_daemon_inference_probe(&self, now_ms: u64) -> bool {
        self.last_exact_at_ms
            .is_none_or(|last| now_ms.saturating_sub(last) > 10_000)
    }

    pub fn tick(&mut self, input: WebFlowCycleInput<'_>) -> WebFlowCycleOutput {
        self.observe_health(input);
        // Lifecycle invalidation precedes sequence admission and snapshot
        // normalization. No consumer can observe an event under a baseline
        // that the controller is about to discard.
        if input.sleeping
            || input.kill_switch
            || input.session_revision != self.vitals_session_revision
            || input.capability_revision != self.vitals_capability_revision
        {
            self.vitals.clear();
            self.vitals_tracker.clear();
            self.presentation_tracker.clear();
            self.sequence_admission.clear();
            self.last_exact_at_ms = None;
            self.inference_active = false;
            self.vitals_session_revision = input.session_revision;
            self.vitals_capability_revision = input.capability_revision;
        }
        let mut events = Vec::with_capacity(input.events.len().saturating_add(1));
        for received in input.events {
            let fresh = received.event.validate().is_ok()
                && received.received_at_ms != 0
                && received.received_at_ms <= input.now_ms
                && input.now_ms.saturating_sub(received.received_at_ms) <= MAX_WEBFLOW_EVENT_AGE_MS;
            if !fresh || received.event.source == WebFlowSource::DaemonInference {
                events.push(received.clone());
                continue;
            }
            if self
                .sequence_admission
                .admit(received.event.browser_session_id, received.event.sequence)
                == SequenceAdmission::Accepted
            {
                events.push(received.clone());
            }
        }
        let newest_exact_at_ms = events
            .iter()
            .filter(|received| {
                received.event.source != WebFlowSource::DaemonInference
                    && received.received_at_ms != 0
                    && received.received_at_ms <= input.now_ms
                    && input.now_ms.saturating_sub(received.received_at_ms)
                        <= MAX_WEBFLOW_EVENT_AGE_MS
                    && received.event.validate().is_ok()
            })
            .map(|received| received.received_at_ms)
            .max();
        let exact_present = newest_exact_at_ms.is_some();
        let mut mesh_events = Vec::with_capacity(events.len().saturating_add(1));
        for received in &events {
            // Only fresh, schema-valid, first-party measurements. Daemon
            // inference carries no timings and must never fabricate a vital.
            if received.event.source == WebFlowSource::DaemonInference
                || received.received_at_ms == 0
                || received.received_at_ms > input.now_ms
                || input.now_ms.saturating_sub(received.received_at_ms) > MAX_WEBFLOW_EVENT_AGE_MS
                || received.event.validate().is_err()
            {
                continue;
            }
            if received.event.source == WebFlowSource::ExtensionVitals {
                let normalized = self.vitals_tracker.record_event(&received.event);
                if matches!(
                    normalized,
                    WebVitalsSnapshotResult::Duplicate
                        | WebVitalsSnapshotResult::OutOfOrder
                        | WebVitalsSnapshotResult::InvalidSequence
                        | WebVitalsSnapshotResult::InvalidEvent
                ) {
                    continue;
                }
                let presentation_changed = self.presentation_tracker.changed(&received.event);
                if matches!(normalized, WebVitalsSnapshotResult::NoChange) && !presentation_changed
                {
                    continue;
                }
                let mut event = received.event.clone();
                event.metrics.interaction_count = None;
                event.metrics.interactions_dropped = None;
                event.metrics.input_delay_total_ms = None;
                event.metrics.processing_total_ms = None;
                event.metrics.presentation_total_ms = None;
                if let WebVitalsSnapshotResult::Delta(delta) = normalized {
                    self.vitals.record_delta(delta);
                    let metrics = delta.to_metrics();
                    event.metrics.interaction_count = metrics.interaction_count;
                    event.metrics.interactions_dropped = metrics.interactions_dropped;
                    event.metrics.input_delay_total_ms = metrics.input_delay_total_ms;
                    event.metrics.processing_total_ms = metrics.processing_total_ms;
                    event.metrics.presentation_total_ms = metrics.presentation_total_ms;
                }
                if presentation_changed {
                    self.vitals.record_gauges(&received.event.metrics);
                    self.vitals.record_transport(&received.event.transport);
                    self.vitals.record_producer(&received.event, input.now_ms);
                } else {
                    event.metrics.ttfb_ms = None;
                    event.metrics.dom_ready_ms = None;
                    event.metrics.load_ms = None;
                    event.metrics.lcp_ms = None;
                    event.metrics.event_duration_ms = None;
                    event.metrics.inp_estimate_ms = None;
                    event.metrics.cls_milli = None;
                    event.metrics.long_task_count = None;
                    event.metrics.long_task_total_ms = None;
                    event.metrics.resource_count = None;
                    event.metrics.transfer_bytes = None;
                    event.metrics.error_class = None;
                    event.transport = WebFlowTransport::default();
                }
                mesh_events.push(event);
            } else {
                mesh_events.push(received.event.clone());
                self.vitals.record_transport(&received.event.transport);
                self.vitals.record_producer(&received.event, input.now_ms);
            }
        }
        if let Some(received_at_ms) = newest_exact_at_ms {
            self.last_exact_at_ms = Some(
                self.last_exact_at_ms
                    .map_or(received_at_ms, |previous| previous.max(received_at_ms)),
            );
        }
        if input.sleeping || input.kill_switch {
            self.inference_active = false;
        }
        let exact_fresh = self
            .last_exact_at_ms
            .is_some_and(|last| input.now_ms.saturating_sub(last) <= 10_000);
        let infer_now = !exact_present
            && !exact_fresh
            && input.foreground_browser
            && input.foreground_identity_available
            && input.interaction_active
            && input.browser_socket_active
            && !input.sleeping
            && !input.kill_switch;
        if infer_now && !self.inference_active {
            self.inference_sequence = self.inference_sequence.saturating_add(1).max(1);
            let marker = self.inference_sequence.to_le_bytes()[0].max(1);
            let inferred = ReceivedWebFlowEvent {
                event: WebFlowEvent {
                    schema_version: WEBFLOW_SCHEMA_VERSION,
                    browser_session_id: OpaqueId::new([0xD1; 16]).expect("static inference id"),
                    tab_session_id: OpaqueId::new([0xD2; 16]).expect("static inference id"),
                    navigation_id: OpaqueId::new([marker; 16]).expect("nonzero inference id"),
                    sequence: self.inference_sequence,
                    phase: WebFlowPhase::Started,
                    source: WebFlowSource::DaemonInference,
                    site_bucket: None,
                    metrics: WebFlowMetrics::default(),
                    // Daemon-synthesised: no transport hops to record.
                    transport: WebFlowTransport::default(),
                    producer_kind: Default::default(),
                    extension_version: None,
                    bridge_version: None,
                    feature_capabilities: Default::default(),
                },
                received_at_ms: input.now_ms,
            };
            mesh_events.push(inferred.event.clone());
            events.push(inferred);
        }
        self.inference_active = infer_now;

        let output = self.controller.tick(
            WebFlowTickInput {
                now_ms: input.now_ms,
                foreground_browser: input.foreground_browser,
                identity_available: input.foreground_identity_available,
                pressure_constrained: input.pressure_constrained,
                thermal_constrained: input.thermal_constrained,
                low_power: input.low_power,
                sleeping: input.sleeping,
                kill_switch: input.kill_switch,
                session_revision: input.session_revision,
            },
            events,
        );
        let tracker_counters = self.vitals_tracker.counters();
        WebFlowCycleOutput {
            observation: output.observation,
            intent: output.intent,
            admitted: output.admitted,
            mesh_events,
            counters: output.counters,
            rollout: self.rollout,
            valid_health_cycles: self.valid_health_cycles,
            rollout_blocker: self.rollout_blocker,
            lcp_p95_ms: self.vitals.lcp_p95_ms(),
            event_duration_tail_ms: self.vitals.event_duration_tail_ms(),
            inp_estimate_ms: self.vitals.inp_estimate_p95_ms(),
            interaction_count: self.vitals.interaction_count,
            interactions_dropped: self.vitals.interactions_dropped,
            input_delay_total_ms: self.vitals.input_delay_total_ms,
            processing_total_ms: self.vitals.processing_total_ms,
            presentation_total_ms: self.vitals.presentation_total_ms,
            transport_client_segment_p95_ms: self.vitals.client_segment_p95_ms(),
            transport_sw_wake_p95_ms: self.vitals.service_worker_wake_p95_ms(),
            transport_cold_starts: self.vitals.cold_starts,
            transport_samples: self.vitals.transport_samples,
            transport_max_queue_depth: self.vitals.max_tab_queue_depth,
            extension_status: ExtensionStatus::classify(
                self.vitals.accepted_v1,
                self.vitals.accepted_v2,
                self.schema_rejected_total,
                self.vitals.last_capabilities,
            ),
            extension_version: self.vitals.last_extension_version.clone(),
            accepted_v1_total: self.vitals.accepted_v1,
            accepted_v2_total: self.vitals.accepted_v2,
            schema_rejected_total: self.schema_rejected_total,
            last_event_at_ms: self.vitals.last_event_at_ms,
            capabilities_bits: self.vitals.last_capabilities.0,
            vitals_samples: self.vitals.samples(),
            vitals_deltas_total: tracker_counters.deltas_emitted,
            vitals_duplicates_total: tracker_counters
                .duplicates
                .saturating_add(self.sequence_admission.duplicates),
            vitals_out_of_order_total: tracker_counters
                .out_of_order
                .saturating_add(self.sequence_admission.out_of_order),
            vitals_resets_total: tracker_counters.resets,
            vitals_evictions_total: tracker_counters
                .evictions
                .saturating_add(self.sequence_admission.evictions),
        }
    }

    fn observe_health(&mut self, input: WebFlowCycleInput<'_>) {
        if self.rollout != WebFlowRolloutPhase::Shadow {
            return;
        }
        let current_failures = (
            input.failures_total,
            input.rollback_failures_total,
            input.protected_actions_total,
        );
        let baseline = *self.baseline_failures.get_or_insert(current_failures);
        if current_failures.0 > baseline.0
            || current_failures.1 > baseline.1
            || current_failures.2 > baseline.2
        {
            self.valid_health_cycles = 0;
            self.baseline_failures = Some(current_failures);
            self.rollout_blocker = "safety-failure";
            return;
        }
        let healthy = input.profile_matches
            && input.control_p95_ms.is_finite()
            && input.control_p95_ms < 75.0
            && !input.pressure_constrained
            && !input.thermal_constrained
            && !input.low_power
            && !input.sleeping
            && !input.kill_switch;
        if !healthy {
            self.rollout_blocker = if !input.profile_matches {
                "profile-mismatch"
            } else if !input.control_p95_ms.is_finite() || input.control_p95_ms >= 75.0 {
                "cycle-p95"
            } else {
                "system-constrained"
            };
            return;
        }
        self.valid_health_cycles = self.valid_health_cycles.saturating_add(1);
        self.rollout_blocker = "collecting-samples";
        if self.valid_health_cycles >= 500 {
            self.rollout = WebFlowRolloutPhase::Active;
            self.controller.set_rollout(WebFlowRolloutPhase::Active);
            self.rollout_blocker = "ready";
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::webflow_controller::WebFlowRolloutPhase;
    use apollo_engine::engine::webflow_types::{
        OpaqueId, ReceivedWebFlowEvent, WebFlowEvent, WebFlowMetrics, WebFlowPhase, WebFlowSource,
        WEBFLOW_SCHEMA_VERSION,
    };

    fn exact(sequence: u64) -> ReceivedWebFlowEvent {
        ReceivedWebFlowEvent {
            event: WebFlowEvent {
                schema_version: WEBFLOW_SCHEMA_VERSION,
                browser_session_id: OpaqueId::new([1; 16]).unwrap(),
                tab_session_id: OpaqueId::new([2; 16]).unwrap(),
                navigation_id: OpaqueId::new([3; 16]).unwrap(),
                sequence,
                phase: WebFlowPhase::Started,
                source: WebFlowSource::ExtensionLifecycle,
                site_bucket: None,
                metrics: WebFlowMetrics::default(),
                transport: WebFlowTransport::default(),
                producer_kind: Default::default(),
                extension_version: None,
                bridge_version: None,
                feature_capabilities: Default::default(),
            },
            received_at_ms: 100,
        }
    }

    fn input<'a>(events: &'a [ReceivedWebFlowEvent]) -> WebFlowCycleInput<'a> {
        WebFlowCycleInput {
            now_ms: 110,
            events,
            foreground_browser: true,
            foreground_identity_available: true,
            interaction_active: true,
            browser_socket_active: false,
            pressure_constrained: false,
            thermal_constrained: false,
            low_power: false,
            sleeping: false,
            kill_switch: false,
            session_revision: 1,
            capability_revision: 1,
            control_p95_ms: 35.0,
            profile_matches: true,
            failures_total: 0,
            rollback_failures_total: 0,
            protected_actions_total: 0,
        }
    }

    #[test]
    fn exact_event_produces_one_snapshot_observation_and_intent() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let events = [exact(1)];
        let output = runtime.tick(input(&events));
        assert_eq!(output.observation.active_navigations, 1);
        assert_eq!(
            output.observation.source,
            Some(WebFlowSource::ExtensionLifecycle)
        );
        assert!(output.intent.is_some());
        assert_eq!(output.mesh_events.len(), 1);
    }

    #[test]
    fn daemon_inference_requires_foreground_interaction_and_socket_activity() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut inferred = input(&[]);
        inferred.browser_socket_active = true;
        let output = runtime.tick(inferred);
        assert_eq!(
            output.observation.source,
            Some(WebFlowSource::DaemonInference)
        );
        assert!(output.intent.is_some());

        let mut quiet = input(&[]);
        quiet.browser_socket_active = true;
        quiet.interaction_active = false;
        let quiet_output = runtime.tick(quiet);
        assert_eq!(quiet_output.observation.accepted_events, 0);
    }

    #[test]
    fn active_daemon_inference_keeps_sampling_until_exact_evidence_arrives() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut inferred = input(&[]);
        inferred.browser_socket_active = true;
        runtime.tick(inferred);
        assert!(runtime.needs_daemon_inference_probe(200));
    }

    #[test]
    fn sleep_invalidates_active_webflow_episode() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Active);
        runtime.tick(input(&[exact(1)]));
        let mut sleeping = input(&[]);
        sleeping.sleeping = true;
        let output = runtime.tick(sleeping);
        assert!(output.intent.is_none());
        assert_eq!(output.observation.active_navigations, 0);
    }

    #[test]
    fn fresh_exact_episode_suppresses_daemon_inference_between_phases() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Active);
        runtime.tick(input(&[exact(1)]));
        let mut next = input(&[]);
        next.now_ms = 500;
        next.browser_socket_active = true;
        let output = runtime.tick(next);
        assert!(output.mesh_events.is_empty());
        assert_eq!(output.observation.active_navigations, 1);
        assert_eq!(
            output.observation.source,
            Some(WebFlowSource::ExtensionLifecycle)
        );
    }

    #[test]
    fn stale_exact_event_does_not_suppress_fresh_daemon_inference() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Active);
        let mut stale = exact(1);
        stale.received_at_ms = 100;
        let events = [stale];
        let mut cycle = input(&events);
        cycle.now_ms = 2_101;
        cycle.browser_socket_active = true;

        let output = runtime.tick(cycle);

        assert_eq!(output.counters.stale, 1);
        assert_eq!(
            output.observation.source,
            Some(WebFlowSource::DaemonInference)
        );
        assert!(output.admitted);
    }

    fn with_vitals(
        sequence: u64,
        lcp_ms: Option<u32>,
        event_duration_ms: Option<u32>,
    ) -> ReceivedWebFlowEvent {
        let mut received = exact(sequence);
        received.event.source = WebFlowSource::ExtensionVitals;
        received.event.metrics = WebFlowMetrics {
            lcp_ms,
            event_duration_ms,
            ..WebFlowMetrics::default()
        };
        received
    }

    #[test]
    fn reported_vitals_reach_the_published_p95_instead_of_being_dropped() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let events = [with_vitals(1, Some(1_200), Some(180))];

        let output = runtime.tick(input(&events));

        assert_eq!(output.lcp_p95_ms, Some(1_200.0));
        assert_eq!(output.event_duration_tail_ms, Some(180.0));
    }

    #[test]
    fn transport_only_samples_are_counted_in_published_vitals() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut event = exact(1);
        event.event.transport = WebFlowTransport {
            content_send_started_at_ms: Some(100),
            service_worker_received_at_ms: Some(112),
            native_message_started_at_ms: Some(125),
            tab_queue_depth: Some(1),
            service_worker_cold_start: Some(false),
        };

        let output = runtime.tick(input(&[event]));

        assert_eq!(output.transport_client_segment_p95_ms, Some(25.0));
        assert_eq!(output.transport_sw_wake_p95_ms, Some(12.0));
        assert_eq!(output.vitals_samples, 1);
    }

    #[test]
    fn cumulative_vitals_are_normalized_once_for_window_and_mesh() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut first = with_vitals(1, Some(1_200), Some(180));
        first.event.metrics.interaction_count = Some(10);
        first.event.metrics.input_delay_total_ms = Some(10);
        first.event.metrics.processing_total_ms = Some(20);
        first.event.metrics.presentation_total_ms = Some(70);
        let first_output = runtime.tick(input(&[first]));
        assert_eq!(first_output.interaction_count, 0);
        assert_eq!(first_output.presentation_total_ms, 0);

        let mut second = with_vitals(2, Some(1_100), Some(160));
        second.event.metrics.interaction_count = Some(12);
        second.event.metrics.input_delay_total_ms = Some(14);
        second.event.metrics.processing_total_ms = Some(25);
        second.event.metrics.presentation_total_ms = Some(86);
        let second_output = runtime.tick(input(&[second.clone()]));
        assert_eq!(second_output.interaction_count, 2);
        assert_eq!(second_output.input_delay_total_ms, 4);
        assert_eq!(second_output.processing_total_ms, 5);
        assert_eq!(second_output.presentation_total_ms, 16);
        assert_eq!(
            second_output.mesh_events[0].metrics.interaction_count,
            Some(2)
        );
        assert_eq!(
            second_output.mesh_events[0].metrics.presentation_total_ms,
            Some(16)
        );

        let duplicate = runtime.tick(input(&[second]));
        assert_eq!(duplicate.interaction_count, 2);
        assert!(duplicate.mesh_events.is_empty());
        assert_eq!(duplicate.vitals_duplicates_total, 1);
    }

    #[test]
    fn global_browser_sequence_rejects_an_older_event_from_another_navigation() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut newest = with_vitals(10, Some(1_200), Some(180));
        newest.event.metrics.interaction_count = Some(3);
        newest.event.metrics.presentation_total_ms = Some(30);
        runtime.tick(input(&[newest]));

        let mut older_other_navigation = with_vitals(9, Some(9_000), Some(900));
        older_other_navigation.event.navigation_id = OpaqueId::new([9; 16]).unwrap();
        older_other_navigation.event.metrics.interaction_count = Some(100);
        older_other_navigation.event.metrics.presentation_total_ms = Some(50_000);
        let rejected = runtime.tick(input(&[older_other_navigation]));

        assert!(rejected.mesh_events.is_empty());
        assert_eq!(rejected.interaction_count, 0);
        assert_eq!(rejected.presentation_total_ms, 0);
        assert_eq!(rejected.vitals_out_of_order_total, 1);
    }

    #[test]
    fn the_sample_count_travels_with_the_p95_so_a_guess_is_distinguishable() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        assert_eq!(runtime.tick(input(&[])).vitals_samples, 0);

        let output = runtime.tick(input(&[with_vitals(1, Some(1_200), Some(180))]));
        assert_eq!(output.vitals_samples, 1);
        assert_eq!(output.lcp_p95_ms, Some(1_200.0));

        for sequence in 2..=10 {
            runtime.tick(input(&[with_vitals(
                sequence,
                Some(1_200 + sequence as u32),
                Some(180),
            )]));
        }
        assert_eq!(runtime.vitals.samples(), 10);

        // Never exceeds the window, and drops with it on invalidation.
        for sequence in 11..=(MAX_VITALS_SAMPLES as u64 * 2) {
            runtime.tick(input(&[with_vitals(
                sequence,
                Some(1_200 + sequence as u32),
                None,
            )]));
        }
        assert_eq!(runtime.vitals.samples(), MAX_VITALS_SAMPLES as u64);

        let mut sleeping = input(&[]);
        sleeping.sleeping = true;
        assert_eq!(runtime.tick(sleeping).vitals_samples, 0);
    }

    #[test]
    fn a_metric_absent_from_the_report_stays_none_rather_than_becoming_zero() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let events = [with_vitals(1, Some(900), None)];

        let output = runtime.tick(input(&events));

        assert_eq!(output.lcp_p95_ms, Some(900.0));
        assert_eq!(output.event_duration_tail_ms, None);
    }

    #[test]
    fn daemon_inference_never_fabricates_a_vital() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut inferred = input(&[]);
        inferred.browser_socket_active = true;

        let output = runtime.tick(inferred);

        assert_eq!(
            output.observation.source,
            Some(WebFlowSource::DaemonInference)
        );
        assert_eq!(output.lcp_p95_ms, None);
        assert_eq!(output.event_duration_tail_ms, None);
    }

    #[test]
    fn a_stale_report_is_excluded_from_the_vitals_window() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let mut stale = with_vitals(1, Some(5_000), Some(900));
        stale.received_at_ms = 100;
        let events = [stale];
        let mut cycle = input(&events);
        cycle.now_ms = 2_101;

        let output = runtime.tick(cycle);

        assert_eq!(output.lcp_p95_ms, None);
        assert_eq!(output.event_duration_tail_ms, None);
    }

    #[test]
    fn the_vitals_window_is_bounded_and_evicts_oldest_first() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        // Feed far more samples than the window holds.
        for sequence in 1..=(MAX_VITALS_SAMPLES as u64 * 3) {
            let events = [with_vitals(sequence, Some(100 + sequence as u32), None)];
            runtime.tick(input(&events));
        }
        assert_eq!(runtime.vitals.lcp_ms.len(), MAX_VITALS_SAMPLES);

        // Refill the window entirely with slow samples: the fast ones must all
        // have been evicted, so p95 follows the new regime.
        for sequence in (MAX_VITALS_SAMPLES as u64 * 3 + 1)..=(MAX_VITALS_SAMPLES as u64 * 4) {
            let events = [with_vitals(
                sequence,
                Some(4_000 + (sequence % 2) as u32),
                None,
            )];
            runtime.tick(input(&events));
        }
        assert_eq!(runtime.vitals.lcp_ms.len(), MAX_VITALS_SAMPLES);
        assert_eq!(runtime.vitals.lcp_p95_ms(), Some(4_001.0));
    }

    #[test]
    fn capability_revision_change_invalidates_vitals_and_sequence_baselines() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let first = [with_vitals(7, Some(100), None)];
        let first_output = runtime.tick(input(&first));
        assert_eq!(first_output.vitals_samples, 1);

        let mut revised = input(&first);
        revised.capability_revision = 2;
        let revised_output = runtime.tick(revised);

        assert_eq!(revised_output.vitals_samples, 1);
        assert_eq!(revised_output.vitals_duplicates_total, 0);
        assert_eq!(revised_output.lcp_p95_ms, Some(100.0));
    }

    #[test]
    fn p95_is_a_tail_statistic_that_one_slow_page_cannot_swing() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        for sequence in 1..=(MAX_VITALS_SAMPLES as u64 - 1) {
            let healthy_jitter_ms = 90 + (sequence % 11) as u32;
            runtime.tick(input(&[with_vitals(
                sequence,
                Some(healthy_jitter_ms),
                None,
            )]));
        }

        // A single outlier in a 64-sample window sits above the 95th
        // percentile rank and must not move the reported value.
        let output = runtime.tick(input(&[with_vitals(9_999, Some(4_000), None)]));
        assert_eq!(output.lcp_p95_ms, Some(100.0));

        // A sustained tail does move it.
        for sequence in 10_000..10_008 {
            runtime.tick(input(&[with_vitals(
                sequence,
                Some(4_000 + (sequence - 10_000) as u32),
                None,
            )]));
        }
        assert!(runtime
            .vitals
            .lcp_p95_ms()
            .is_some_and(|p95| p95 >= 4_000.0));
    }

    #[test]
    fn sleep_and_session_change_drop_the_vitals_window() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Active);
        runtime.tick(input(&[with_vitals(1, Some(1_000), Some(120))]));
        assert!(runtime.vitals.lcp_p95_ms().is_some());

        let mut sleeping = input(&[]);
        sleeping.sleeping = true;
        let output = runtime.tick(sleeping);
        assert_eq!(output.lcp_p95_ms, None);
        assert_eq!(output.event_duration_tail_ms, None);

        runtime.tick(input(&[with_vitals(2, Some(1_000), Some(120))]));
        let mut relogin = input(&[]);
        relogin.session_revision = 99;
        let output = runtime.tick(relogin);
        assert_eq!(output.lcp_p95_ms, None);
    }

    #[test]
    fn repeated_identical_vitals_do_not_add_gauge_samples_or_mesh_events() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        let first = with_vitals(1, Some(1_200), Some(180));
        let mut repeated = first.clone();
        repeated.event.sequence = 2;

        let first_output = runtime.tick(input(&[first]));
        let repeated_output = runtime.tick(input(&[repeated]));

        assert_eq!(first_output.vitals_samples, 1);
        assert_eq!(repeated_output.vitals_samples, 1);
        assert!(repeated_output.mesh_events.is_empty());
    }

    #[test]
    fn lifecycle_change_forgets_exact_freshness_before_fallback_inference() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        runtime.tick(input(&[exact(1)]));

        let mut relogin = input(&[]);
        relogin.now_ms = 111;
        relogin.session_revision = 2;
        relogin.browser_socket_active = true;
        let output = runtime.tick(relogin);

        assert_eq!(
            output.observation.source,
            Some(WebFlowSource::DaemonInference)
        );
    }

    #[test]
    fn browser_detection_excludes_non_browser_electron_apps() {
        for name in [
            "Brave Browser",
            "Google Chrome",
            "Microsoft Edge",
            "Chromium",
            "Arc",
            "Vivaldi",
            "Opera",
        ] {
            assert!(is_supported_browser(name), "{name}");
        }
        for name in ["Slack", "Code", "Discord", "Notion", "Safari"] {
            assert!(!is_supported_browser(name), "{name}");
        }
    }

    #[test]
    fn five_hundred_healthy_cycles_promote_shadow_to_active() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        for _ in 0..499 {
            let output = runtime.tick(input(&[]));
            assert_eq!(output.rollout, WebFlowRolloutPhase::Shadow);
        }
        let events = [exact(1)];
        let output = runtime.tick(input(&events));
        assert_eq!(output.rollout, WebFlowRolloutPhase::Active);
        assert!(output.admitted);
    }

    #[test]
    fn unhealthy_cycles_do_not_advance_webflow_promotion() {
        let mut runtime = WebFlowRuntime::new(WebFlowRolloutPhase::Shadow);
        for _ in 0..500 {
            let mut unhealthy = input(&[]);
            unhealthy.control_p95_ms = 90.0;
            runtime.tick(unhealthy);
        }
        let events = [exact(1)];
        let output = runtime.tick(input(&events));
        assert_eq!(output.rollout, WebFlowRolloutPhase::Shadow);
        assert!(!output.admitted);
    }
}
