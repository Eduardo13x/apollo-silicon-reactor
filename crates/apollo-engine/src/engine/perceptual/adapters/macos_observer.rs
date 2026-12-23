//! Real non-browser adapter, built only from signals Apollo already collects.
//!
//! It sees the foreground application, a scheduler/WindowServer responsiveness
//! proxy and a fluidity score. It does **not** see input delay, processing or
//! presentation, so it never emits them — the validator refuses the payload if
//! it tries. It requires no new permission and no kernel access.
//!
//! What it produces is a `PerceptualWindow`: during this span the foreground was
//! X and the machine felt this responsive. That is genuinely weaker evidence
//! than a browser episode, and the modality says so rather than dressing it up.

use crate::engine::perceptual::capabilities::PerceptualCapabilities;
use crate::engine::perceptual::types::*;
use crate::engine::perceptual::validation::{validate_envelope, PerceptualValidationError};

use super::{AdapterHealth, PerceptualAdapter};

/// Span summarised by one window observation.
pub const WINDOW_MS: u32 = 8_000;

/// One sample of what the daemon already knows about responsiveness.
#[derive(Debug, Clone, Copy, Default)]
pub struct ForegroundResponseSample {
    /// Hash of the foreground application. Never its name.
    pub foreground_hash: u64,
    /// 0.0 responsive … 1.0 sluggish, from the scheduler/WindowServer proxy.
    pub perceptual_latency_score: f64,
    /// 0.0 … 1.0, higher is smoother.
    pub fluidity_score: f64,
    pub human_active: bool,
}

#[derive(Debug, Default)]
pub struct MacOsGenericObservationAdapter {
    producer_id: PerceptualId,
    samples: Vec<ForegroundResponseSample>,
    window_started_at_ms: u64,
    last_sample_at_ms: Option<u64>,
    sequence: u64,
    health: AdapterHealth,
}

impl MacOsGenericObservationAdapter {
    pub fn new(producer_id: PerceptualId) -> Self {
        Self {
            producer_id,
            ..Self::default()
        }
    }

    pub fn reset_window(&mut self) {
        self.samples.clear();
        self.last_sample_at_ms = None;
    }

    /// Feed one cycle's worth of signal. Cheap by construction: this runs on the
    /// daemon's hot path and must not allocate per sample beyond the window.
    pub fn observe(&mut self, sample: ForegroundResponseSample, now_ms: u64) {
        if self.last_sample_at_ms.is_some_and(|last| now_ms < last)
            || self
                .samples
                .last()
                .is_some_and(|last| last.foreground_hash != sample.foreground_hash)
        {
            self.reset_window();
        }
        self.last_sample_at_ms = Some(now_ms);
        if sample.foreground_hash == 0
            || !sample.perceptual_latency_score.is_finite()
            || !sample.fluidity_score.is_finite()
            || !(0.0..=1.0).contains(&sample.perceptual_latency_score)
            || !(0.0..=1.0).contains(&sample.fluidity_score)
        {
            self.health.rejected_total = self.health.rejected_total.saturating_add(1);
            return;
        }
        if self.samples.is_empty() {
            self.window_started_at_ms = now_ms;
        }
        // Bounded: a window is a fixed span, not an unbounded accumulation.
        if self.samples.len() < 512 {
            self.samples.push(sample);
        }
    }

    /// Close the window if the span elapsed and there was human activity.
    ///
    /// A window with no human activity is not a perceptual observation — nobody
    /// was waiting for anything — and emitting one would dilute every aggregate
    /// with idle time.
    pub fn close_window(&mut self, now_ms: u64) -> Option<PerceptualEventEnvelope> {
        if self.last_sample_at_ms.is_some_and(|last| now_ms < last) {
            self.reset_window();
            return None;
        }
        if self.samples.is_empty()
            || now_ms.saturating_sub(self.window_started_at_ms) < u64::from(WINDOW_MS)
        {
            return None;
        }
        let samples = std::mem::take(&mut self.samples);
        let mut sluggish_sum = 0.0;
        let mut fluidity_sum = 0.0;
        let mut signal_count = 0_u32;
        for sample in &samples {
            if !sample.human_active {
                continue;
            }
            signal_count = signal_count.saturating_add(1);
            sluggish_sum += sample.perceptual_latency_score.clamp(0.0, 1.0);
            fluidity_sum += sample.fluidity_score.clamp(0.0, 1.0);
        }
        if signal_count == 0 {
            return None;
        }
        let measured = f64::from(signal_count);
        let sluggishness = sluggish_sum / measured;
        let fluidity = fluidity_sum / measured;
        let foreground = samples.last().map_or(0, |s| s.foreground_hash);
        self.sequence = self.sequence.saturating_add(1);

        // Confidence is deliberately modest. This is a proxy over a window, and
        // the numbers say so rather than borrowing the browser's precision.
        let quality = PerceptualQuality {
            source_trust_q: 900,
            measurement_quality_q: 350,
            temporal_confidence_q: 300,
            correlation_confidence_q: 400,
            attribution_confidence_q: (fluidity * 500.0) as u16,
        }
        .clamped();

        Some(PerceptualEventEnvelope {
            schema_version: crate::engine::perceptual::validation::PERCEPTUAL_SCHEMA_VERSION,
            producer_id: self.producer_id,
            producer_version: BoundedVersion::new("1.0.0").expect("static version"),
            producer_kind: ProducerKind::MacOsObserver,
            source_kind: PerceptualSourceKind::GenericForegroundApplication,
            capabilities: PerceptualCapabilities::external_observer(),
            sequence: self.sequence,
            observation: PerceptualObservation::PerceptualWindow(PerceptualWindowObservation {
                header: ObservationHeader {
                    observed_at_ms: now_ms,
                    source_kind: PerceptualSourceKind::GenericForegroundApplication,
                    producer_kind: ProducerKind::MacOsObserver,
                    scope: InteractionScope {
                        producer_session_id: self.producer_id,
                        surface_session_id: None,
                        activity_session_id: None,
                        context_hash: Some(ContextBucket(foreground)),
                    },
                    quality,
                    // A window is complete on its own terms: there is no start
                    // event to match, and claiming Unique would imply one.
                    correlation: CorrelationState::CompletedOnly,
                    transport: PerceptualTransportTrace {
                        // In-process: no transport, and no pretence of one.
                        transport_quality_q: QUALITY_SCALE,
                        ..PerceptualTransportTrace::default()
                    },
                    legacy_contract: false,
                },
                window_ms: u32::try_from(now_ms.saturating_sub(self.window_started_at_ms))
                    .unwrap_or(u32::MAX),
                signal_count,
                sluggishness_q: (sluggishness * f64::from(QUALITY_SCALE)) as u16,
                measurement: PerceptualMeasurement {
                    // No total, no components: this source cannot see either,
                    // and absence is the honest report.
                    total_duration_ms: None,
                    components: Vec::new(),
                    measurement_mode: MeasurementMode::AggregateWindow,
                },
            }),
        })
    }
}

impl PerceptualAdapter for MacOsGenericObservationAdapter {
    fn source_kind(&self) -> PerceptualSourceKind {
        PerceptualSourceKind::GenericForegroundApplication
    }

    fn capabilities(&self) -> PerceptualCapabilities {
        PerceptualCapabilities::external_observer()
    }

    fn validate(
        &self,
        envelope: &PerceptualEventEnvelope,
    ) -> Result<(), PerceptualValidationError> {
        validate_envelope(envelope)
    }

    fn normalize(
        &mut self,
        envelope: PerceptualEventEnvelope,
        _now: MonotonicMillis,
    ) -> Vec<PerceptualObservation> {
        match self.validate(&envelope) {
            Ok(()) => {
                self.health.accepted_total = self.health.accepted_total.saturating_add(1);
                self.health.last_observation_at_ms = envelope.observation.header().observed_at_ms;
                vec![envelope.observation]
            }
            Err(_) => {
                self.health.rejected_total = self.health.rejected_total.saturating_add(1);
                Vec::new()
            }
        }
    }

    fn health(&self) -> AdapterHealth {
        self.health
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter() -> MacOsGenericObservationAdapter {
        MacOsGenericObservationAdapter::new(PerceptualId::new([0xA1; 16]).expect("id"))
    }

    fn sample(sluggish: f64, active: bool) -> ForegroundResponseSample {
        ForegroundResponseSample {
            foreground_hash: 0xBEEF,
            perceptual_latency_score: sluggish,
            fluidity_score: 0.84,
            human_active: active,
        }
    }

    #[test]
    fn a_window_needs_its_full_span_before_it_closes() {
        let mut adapter = adapter();
        adapter.observe(sample(0.2, true), 0);
        assert!(adapter.close_window(1_000).is_none());
        adapter.observe(sample(0.2, true), 1_000);
        assert!(adapter.close_window(u64::from(WINDOW_MS) + 1).is_some());
    }

    #[test]
    fn a_delayed_close_reports_the_actual_aggregation_span() {
        let mut adapter = MacOsGenericObservationAdapter::new(PerceptualId([1; 16]));
        adapter.observe(
            ForegroundResponseSample {
                foreground_hash: 1,
                perceptual_latency_score: 0.2,
                fluidity_score: 0.9,
                human_active: true,
            },
            1,
        );
        let envelope = adapter.close_window(121_001).unwrap();
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("window");
        };
        assert_eq!(window.window_ms, 121_000);
    }

    #[test]
    fn foreground_change_does_not_relabel_the_previous_apps_window() {
        let mut adapter = adapter();
        adapter.observe(sample(0.9, true), 0);
        let mut next = sample(0.1, true);
        next.foreground_hash = 0xCAFE;
        adapter.observe(next, 7_000);
        assert!(
            adapter.close_window(8_001).is_none(),
            "new foreground needs its own window"
        );
        let envelope = adapter.close_window(15_001).unwrap();
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("window");
        };
        assert_eq!(
            window.header.scope.context_hash,
            Some(ContextBucket(0xCAFE))
        );
        assert_eq!(window.sluggishness_q, 100);
        assert_eq!(window.signal_count, 1);
    }

    #[test]
    fn explicit_scope_reset_drops_inflight_samples_without_reusing_sequence() {
        let mut adapter = adapter();
        adapter.observe(sample(0.9, true), 0);
        adapter.reset_window();
        adapter.observe(sample(0.1, true), 7_000);
        assert!(adapter.close_window(8_001).is_none());
        let envelope = adapter.close_window(15_001).unwrap();
        assert_eq!(envelope.sequence, 1);
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("window");
        };
        assert_eq!(window.signal_count, 1);
        assert_eq!(window.sluggishness_q, 100);
    }

    #[test]
    fn invalid_numbers_and_clock_regression_do_not_mint_healthy_samples() {
        let mut adapter = adapter();
        adapter.observe(sample(f64::NAN, true), 100);
        adapter.observe(sample(0.6, true), 200);
        let envelope = adapter.close_window(8_201).unwrap();
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("window");
        };
        assert_eq!(window.signal_count, 1);
        assert_eq!(window.sluggishness_q, 600);
        adapter.observe(sample(0.9, true), 10_000);
        adapter.observe(sample(0.2, true), 9_000);
        let envelope = adapter
            .close_window(17_001)
            .expect("new clock span closes independently");
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("window");
        };
        assert_eq!(window.signal_count, 1);
        assert_eq!(window.sluggishness_q, 200);
    }

    #[test]
    fn unmeasured_cycles_do_not_dilute_a_measured_window() {
        let mut adapter = adapter();
        adapter.observe(sample(0.8, true), 0);
        for step in 1..10 {
            adapter.observe(
                ForegroundResponseSample {
                    foreground_hash: 0xBEEF,
                    perceptual_latency_score: 0.0,
                    fluidity_score: 0.0,
                    human_active: false,
                },
                step * 10,
            );
        }
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("one measured sample still closes the window");
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("the adapter emits a window");
        };
        assert_eq!(window.signal_count, 1);
        assert_eq!(
            window.sluggishness_q,
            (0.8 * f64::from(QUALITY_SCALE)) as u16
        );
    }

    #[test]
    fn a_measured_responsive_zero_stays_in_the_window() {
        let mut adapter = adapter();
        adapter.observe(sample(0.0, true), 0);
        adapter.observe(sample(0.8, true), 10);
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("measured samples close the window");
        let PerceptualObservation::PerceptualWindow(window) = envelope.observation else {
            panic!("the adapter emits a window");
        };
        assert_eq!(window.signal_count, 2);
        assert_eq!(
            window.sluggishness_q,
            (0.4 * f64::from(QUALITY_SCALE)) as u16
        );
    }

    #[test]
    fn an_idle_window_is_not_a_perceptual_observation() {
        // Nobody was waiting, so there is nothing perceptual to report.
        let mut adapter = adapter();
        adapter.observe(sample(0.9, false), 0);
        adapter.observe(sample(0.9, false), 100);
        assert!(adapter.close_window(u64::from(WINDOW_MS) + 1).is_none());
    }

    #[test]
    fn the_adapter_never_emits_components_it_cannot_see() {
        let mut adapter = adapter();
        adapter.observe(sample(0.4, true), 0);
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("window closes");
        let measurement = envelope.observation.measurement();
        assert!(measurement.components.is_empty(), "no fabricated stages");
        assert_eq!(measurement.total_duration_ms, None, "absent, not zero");
        assert_eq!(
            measurement.measurement_mode,
            MeasurementMode::AggregateWindow
        );
    }

    #[test]
    fn what_it_emits_passes_the_core_validator() {
        let mut adapter = adapter();
        adapter.observe(sample(0.4, true), 0);
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("window closes");
        assert_eq!(adapter.validate(&envelope), Ok(()));
    }

    #[test]
    fn it_declares_lower_confidence_than_an_instrumented_source() {
        let mut adapter = adapter();
        adapter.observe(sample(0.4, true), 0);
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("window closes");
        let quality = envelope.observation.header().quality;
        assert!(
            quality.measurement_quality_q < 500,
            "a proxy must not claim instrumented confidence"
        );
        assert!(quality.overall_q() <= quality.source_trust_q);
    }

    #[test]
    fn the_foreground_travels_as_a_hash_never_as_a_name() {
        let mut adapter = adapter();
        adapter.observe(sample(0.4, true), 0);
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("window closes");
        let json = serde_json::to_string(&envelope.observation).expect("encodes");
        assert!(json.contains("context_hash"));
        for forbidden in ["Brave", "Chrome", "url", "title", "\"name\""] {
            assert!(!json.contains(forbidden), "{forbidden} must not appear");
        }
    }

    #[test]
    fn normalize_counts_acceptance_and_rejection_separately() {
        let mut adapter = adapter();
        adapter.observe(sample(0.4, true), 0);
        let envelope = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("window closes");
        assert_eq!(adapter.normalize(envelope, MonotonicMillis(1)).len(), 1);
        assert!(adapter.health().has_data());
        assert!(!adapter.health().is_rejecting_everything());
    }

    #[test]
    fn a_sequence_advances_so_replays_are_detectable_downstream() {
        let mut adapter = adapter();
        adapter.observe(sample(0.4, true), 0);
        let first = adapter
            .close_window(u64::from(WINDOW_MS) + 1)
            .expect("first");
        adapter.observe(sample(0.4, true), 20_000);
        let second = adapter.close_window(40_000).expect("second");
        assert!(second.sequence > first.sequence);
    }
}
