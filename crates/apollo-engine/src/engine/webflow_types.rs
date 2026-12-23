//! Privacy-safe, bounded contracts for browser navigation observations.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// v2 adds the per-interaction fields (`inp_estimate_ms`, `interaction_count`,
/// component totals) and renames the entry-duration tail. v1 payloads remain
/// readable: every new field is `Option`/`default`, and a v1 producer simply
/// reports no interaction data.
pub const WEBFLOW_SCHEMA_VERSION: u16 = 2;
pub const MIN_SUPPORTED_WEBFLOW_SCHEMA_VERSION: u16 = 1;
/// An untrusted page must not be able to claim an unbounded interaction count.
pub const MAX_WEBFLOW_INTERACTIONS: u32 = 4_096;
/// A transport segment longer than this is a clock anomaly, not a measurement.
pub const MAX_WEBFLOW_TRANSPORT_MS: u64 = 60_000;
pub const MAX_PRODUCER_VERSION_CHARS: usize = 16;

/// What produced an event, so a stale extension explains its own zeros rather
/// than presenting them as an absence of activity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProducerKind {
    #[default]
    Unknown,
    ChromiumExtension,
    DaemonInference,
}

/// Capabilities the producer claims, as a bit set. An absent bit means "this
/// producer cannot report it", which is a different statement from "it reported
/// nothing" — the distinction a stale extension needs to explain its own zeros.
///
/// ponytail: a plain u32 with named constants rather than a bitflags
/// dependency. Upgrade path: swap for `bitflags` if this ever needs set
/// algebra beyond contains/insert.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FeatureCapabilities(pub u32);

impl FeatureCapabilities {
    pub const INTERACTION_GROUPING: u32 = 1 << 0;
    pub const COMPONENT_BREAKDOWN: u32 = 1 << 1;
    pub const TRANSPORT_TIMING: u32 = 1 << 2;
    pub const FAST_PROBE: u32 = 1 << 3;
    pub const CLOCK_SYNC: u32 = 1 << 4;
    /// Everything a v2 extension is expected to provide.
    pub const V2_EXPECTED: u32 =
        Self::INTERACTION_GROUPING | Self::COMPONENT_BREAKDOWN | Self::TRANSPORT_TIMING;

    pub const fn contains(self, bit: u32) -> bool {
        self.0 & bit == bit
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Bits the producer claims that this build does not know about. Non-zero
    /// means the producer is newer than the daemon.
    pub const fn unknown_bits(self) -> u32 {
        self.0
            & !(Self::INTERACTION_GROUPING
                | Self::COMPONENT_BREAKDOWN
                | Self::TRANSPORT_TIMING
                | Self::FAST_PROBE
                | Self::CLOCK_SYNC)
    }

    pub const fn missing_v2(self) -> u32 {
        Self::V2_EXPECTED & !self.0
    }
}

pub const MAX_WEBFLOW_MESSAGE_BYTES: usize = 16 * 1024;
pub const MAX_WEBFLOW_INGRESS_EVENTS: usize = 256;
pub const MAX_WEBFLOW_EVENTS_PER_CYCLE: usize = 128;
pub const MAX_WEBFLOW_TIMING_MS: u32 = 120_000;
pub const MAX_WEBFLOW_RESOURCE_COUNT: u32 = 100_000;
pub const MAX_WEBFLOW_TRANSFER_BYTES: u64 = 16 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OpaqueId([u8; 16]);

impl OpaqueId {
    pub fn new(bytes: [u8; 16]) -> Result<Self, WebFlowValidationError> {
        if bytes == [0; 16] {
            return Err(WebFlowValidationError::ZeroIdentity);
        }
        Ok(Self(bytes))
    }

    pub const fn bytes(self) -> [u8; 16] {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OpaqueBucket([u8; 16]);

impl OpaqueBucket {
    pub fn new(bytes: [u8; 16]) -> Result<Self, WebFlowValidationError> {
        if bytes == [0; 16] {
            return Err(WebFlowValidationError::ZeroIdentity);
        }
        Ok(Self(bytes))
    }

    pub const fn bytes(self) -> [u8; 16] {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebFlowPhase {
    Started,
    Committed,
    DomReady,
    Loaded,
    Vitals,
    Settled,
    Failed,
    Abandoned,
}

impl WebFlowPhase {
    pub const fn terminal(self) -> bool {
        matches!(self, Self::Settled | Self::Failed | Self::Abandoned)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebFlowSource {
    ExtensionLifecycle,
    ExtensionVitals,
    DaemonInference,
}

impl WebFlowSource {
    pub const fn confidence_q(self) -> u16 {
        match self {
            Self::ExtensionVitals => 10_000,
            Self::ExtensionLifecycle => 9_000,
            Self::DaemonInference => 5_000,
        }
    }

    pub const fn precision_rank(self) -> u8 {
        match self {
            Self::DaemonInference => 0,
            Self::ExtensionLifecycle => 1,
            Self::ExtensionVitals => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebFlowErrorClass {
    Network,
    NameResolution,
    Connection,
    Tls,
    Timeout,
    Cancelled,
    Browser,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFlowMetrics {
    /// Whether this particular content script could register the paint probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paint_supported: Option<bool>,
    /// Direct browser navigation-to-FCP marker; does not establish usability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_contentful_paint_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_ready_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lcp_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Max single `PerformanceEventTiming.duration`, not INP. See
    /// `RuntimeMetrics::browser_event_duration_tail_ms`.
    pub event_duration_ms: Option<u32>,
    /// Web Vitals INP: high percentile over interactions grouped by
    /// `interactionId`. Distinct series from `event_duration_ms`; never join them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inp_estimate_ms: Option<u32>,
    /// Cumulative browser-observed interaction durations (fixed bins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_latency_histogram: Option<[u16; 10]>,
    /// Interactions (not entries) behind `inp_estimate_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_count: Option<u32>,
    /// Interactions the collector refused to track once bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactions_dropped: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_delay_total_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_total_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_total_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cls_milli: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_task_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_task_total_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_class: Option<WebFlowErrorClass>,
}

pub const WEB_INTERACTION_UPPER_MS: [u32; 9] = [16, 32, 64, 96, 128, 256, 512, 1024, 2048];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserInteractionDistribution {
    pub observed_interactions: u16,
    pub p95_upper_ms: Option<u32>,
    pub p95_above_2048_ms: bool,
}

/// Numeric checkpoints from one recently observed browser navigation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserNavigationTiming {
    pub ttfb_ms: Option<u32>,
    pub fcp_ms: Option<u32>,
    pub lcp_ms: Option<u32>,
    pub load_ms: Option<u32>,
}

impl WebFlowMetrics {
    fn validate(self) -> Result<(), WebFlowValidationError> {
        if let Some(bins) = self.interaction_latency_histogram {
            let total: u32 = bins.into_iter().map(u32::from).sum();
            if total > 256
                || self.interaction_count != Some(total)
                || self.interactions_dropped != Some(0)
            {
                return Err(WebFlowValidationError::MetricOutOfRange);
            }
        }
        if self.paint_supported == Some(false) && self.first_contentful_paint_ms.is_some() {
            return Err(WebFlowValidationError::MetricOutOfRange);
        }
        for value in [
            self.first_contentful_paint_ms,
            self.ttfb_ms,
            self.dom_ready_ms,
            self.load_ms,
            self.lcp_ms,
            self.event_duration_ms,
            self.inp_estimate_ms,
            self.input_delay_total_ms,
            self.processing_total_ms,
            self.presentation_total_ms,
            self.long_task_total_ms,
        ]
        .into_iter()
        .flatten()
        {
            if value > MAX_WEBFLOW_TIMING_MS {
                return Err(WebFlowValidationError::MetricOutOfRange);
            }
        }
        if self
            .interaction_count
            .is_some_and(|value| value > MAX_WEBFLOW_INTERACTIONS)
            || self
                .interactions_dropped
                .is_some_and(|value| value > MAX_WEBFLOW_INTERACTIONS)
        {
            return Err(WebFlowValidationError::MetricOutOfRange);
        }
        if self.cls_milli.is_some_and(|value| value > 100_000)
            || self
                .long_task_count
                .is_some_and(|value| value > MAX_WEBFLOW_RESOURCE_COUNT)
            || self
                .resource_count
                .is_some_and(|value| value > MAX_WEBFLOW_RESOURCE_COUNT)
            || self
                .transfer_bytes
                .is_some_and(|value| value > MAX_WEBFLOW_TRANSFER_BYTES)
        {
            return Err(WebFlowValidationError::MetricOutOfRange);
        }
        Ok(())
    }
}

/// Per-hop transport timing. Every field is stamped by exactly one component
/// **in that component's own clock**, and only same-clock differences are ever
/// computed. Nothing here establishes a shared timeline: proving that an action
/// landed before a paint would need an offset protocol with an error bound,
/// which 0A-obs deliberately does not claim to have.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFlowTransport {
    /// Browser clock. Content script hands the message to the runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_send_started_at_ms: Option<u64>,
    /// Browser clock. Service worker receives it — the gap over the field above
    /// contains the MV3 cold start, the one unknown that decides feasibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_worker_received_at_ms: Option<u64>,
    /// Browser clock. Service worker posts to the native host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_message_started_at_ms: Option<u64>,
    /// Depth of the per-tab promise queue when this event was enqueued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_queue_depth: Option<u32>,
    /// Whether the service worker had to be woken for this event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_worker_cold_start: Option<bool>,
}

impl WebFlowTransport {
    /// Browser-clock only: content script hand-off to native post. Includes the
    /// service-worker cold start and the per-tab queue.
    pub fn client_segment_ms(&self) -> Option<u64> {
        let start = self.content_send_started_at_ms?;
        let end = self.native_message_started_at_ms?;
        end.checked_sub(start)
    }

    /// Browser-clock only: how long the message waited for the service worker.
    pub fn service_worker_wake_ms(&self) -> Option<u64> {
        let start = self.content_send_started_at_ms?;
        let end = self.service_worker_received_at_ms?;
        end.checked_sub(start)
    }

    pub fn is_plausible(&self) -> bool {
        [self.client_segment_ms(), self.service_worker_wake_ms()]
            .into_iter()
            .flatten()
            .all(|value| value <= MAX_WEBFLOW_TRANSPORT_MS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFlowEvent {
    pub schema_version: u16,
    pub browser_session_id: OpaqueId,
    pub tab_session_id: OpaqueId,
    pub navigation_id: OpaqueId,
    pub sequence: u64,
    pub phase: WebFlowPhase,
    pub source: WebFlowSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_bucket: Option<OpaqueBucket>,
    #[serde(default)]
    pub metrics: WebFlowMetrics,
    #[serde(default, skip_serializing_if = "WebFlowTransport::is_default")]
    pub transport: WebFlowTransport,
    /// Who produced this event and what it can report. Absent on v1 payloads,
    /// which is itself the signal that a stale extension is running.
    #[serde(default)]
    pub producer_kind: ProducerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_version: Option<String>,
    #[serde(default)]
    pub feature_capabilities: FeatureCapabilities,
}

impl WebFlowTransport {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl WebFlowEvent {
    pub fn validate(&self) -> Result<(), WebFlowValidationError> {
        if self.schema_version > WEBFLOW_SCHEMA_VERSION
            || self.schema_version < MIN_SUPPORTED_WEBFLOW_SCHEMA_VERSION
        {
            return Err(WebFlowValidationError::UnsupportedSchema);
        }
        if self.sequence == 0 {
            return Err(WebFlowValidationError::ZeroSequence);
        }
        if self.browser_session_id.bytes() == [0; 16]
            || self.tab_session_id.bytes() == [0; 16]
            || self.navigation_id.bytes() == [0; 16]
            || self
                .site_bucket
                .is_some_and(|bucket| bucket.bytes() == [0; 16])
        {
            return Err(WebFlowValidationError::ZeroIdentity);
        }
        for version in [
            self.extension_version.as_deref(),
            self.bridge_version.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if version.is_empty() || version.chars().count() > MAX_PRODUCER_VERSION_CHARS {
                return Err(WebFlowValidationError::MetricOutOfRange);
            }
        }
        if !self.transport.is_plausible()
            || (self.metrics.interaction_latency_histogram.is_some()
                && self.source != WebFlowSource::ExtensionVitals)
        {
            return Err(WebFlowValidationError::MetricOutOfRange);
        }
        self.metrics.validate()
    }

    pub fn bounded_json(&self) -> Result<Vec<u8>, WebFlowValidationError> {
        self.validate()?;
        let bytes =
            serde_json::to_vec(self).map_err(|_| WebFlowValidationError::SerializationFailed)?;
        if bytes.len() > MAX_WEBFLOW_MESSAGE_BYTES {
            return Err(WebFlowValidationError::PayloadTooLarge);
        }
        Ok(bytes)
    }

    pub fn from_bounded_json(bytes: &[u8]) -> Result<Self, WebFlowValidationError> {
        if bytes.len() > MAX_WEBFLOW_MESSAGE_BYTES {
            return Err(WebFlowValidationError::PayloadTooLarge);
        }
        let event: Self =
            serde_json::from_slice(bytes).map_err(|_| WebFlowValidationError::MalformedPayload)?;
        event.validate()?;
        Ok(event)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedWebFlowEvent {
    pub event: WebFlowEvent,
    pub received_at_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebFlowIngressCounters {
    pub accepted: u64,
    pub invalid: u64,
    pub dropped: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebFlowIngressOutcome {
    Accepted,
    Invalid,
    Dropped,
}

impl WebFlowIngressOutcome {
    pub const fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }
}

#[derive(Debug, Default)]
pub struct WebFlowIngress {
    queue: VecDeque<ReceivedWebFlowEvent>,
    counters: WebFlowIngressCounters,
}

impl WebFlowIngress {
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(MAX_WEBFLOW_INGRESS_EVENTS),
            counters: WebFlowIngressCounters::default(),
        }
    }

    pub fn accept_at(&mut self, event: WebFlowEvent, received_at_ms: u64) -> WebFlowIngressOutcome {
        if received_at_ms == 0 || event.validate().is_err() {
            self.counters.invalid = self.counters.invalid.saturating_add(1);
            return WebFlowIngressOutcome::Invalid;
        }
        if self.queue.len() == MAX_WEBFLOW_INGRESS_EVENTS {
            self.counters.dropped = self.counters.dropped.saturating_add(1);
            return WebFlowIngressOutcome::Dropped;
        }
        self.queue.push_back(ReceivedWebFlowEvent {
            event,
            received_at_ms,
        });
        self.counters.accepted = self.counters.accepted.saturating_add(1);
        WebFlowIngressOutcome::Accepted
    }

    pub fn drain(&mut self, maximum: usize) -> Vec<ReceivedWebFlowEvent> {
        let count = maximum
            .min(MAX_WEBFLOW_EVENTS_PER_CYCLE)
            .min(self.queue.len());
        self.queue.drain(..count).collect()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub const fn counters(&self) -> WebFlowIngressCounters {
        self.counters
    }
}

static PROCESS_WEBFLOW_INGRESS: OnceLock<Mutex<WebFlowIngress>> = OnceLock::new();

fn process_webflow_ingress() -> &'static Mutex<WebFlowIngress> {
    PROCESS_WEBFLOW_INGRESS.get_or_init(|| Mutex::new(WebFlowIngress::new()))
}

pub fn webflow_monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .clamp(1, u64::MAX as u128) as u64
}

pub fn accept_process_webflow(event: WebFlowEvent) -> WebFlowIngressOutcome {
    accept_process_webflow_at(event, webflow_monotonic_ms())
}

pub fn accept_process_webflow_at(
    event: WebFlowEvent,
    received_at_ms: u64,
) -> WebFlowIngressOutcome {
    process_webflow_ingress()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .accept_at(event, received_at_ms)
}

pub fn drain_process_webflow(maximum: usize) -> Vec<ReceivedWebFlowEvent> {
    process_webflow_ingress()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain(maximum)
}

pub fn discard_process_webflow() {
    process_webflow_ingress()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .queue
        .clear();
}

pub fn process_webflow_ingress_counters() -> WebFlowIngressCounters {
    process_webflow_ingress()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .counters()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebFlowValidationError {
    UnsupportedSchema,
    ZeroIdentity,
    ZeroSequence,
    MetricOutOfRange,
    PayloadTooLarge,
    SerializationFailed,
    MalformedPayload,
}

impl fmt::Display for WebFlowValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedSchema => "unsupported WebFlow schema",
            Self::ZeroIdentity => "WebFlow identity must be nonzero",
            Self::ZeroSequence => "WebFlow sequence must be nonzero",
            Self::MetricOutOfRange => "WebFlow metric is out of range",
            Self::PayloadTooLarge => "WebFlow payload exceeds 16384 bytes",
            Self::SerializationFailed => "WebFlow payload serialization failed",
            Self::MalformedPayload => "malformed WebFlow payload",
        })
    }
}

impl std::error::Error for WebFlowValidationError {}

/// Maximum number of browser/tab/navigation baselines retained by the
/// cumulative Web Vitals normalizer. The extension already bounds its own
/// navigation state; this independent bound protects the daemon from a
/// producer that rotates identities indefinitely.
pub const MAX_WEB_VITALS_NAVIGATIONS: usize = 128;

/// Identity of one cumulative Web Vitals series. A navigation id alone is not
/// sufficient: browser and tab sessions can be recycled independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WebVitalsNavigationKey {
    pub browser_session_id: OpaqueId,
    pub tab_session_id: OpaqueId,
    pub navigation_id: OpaqueId,
}

impl WebVitalsNavigationKey {
    pub const fn new(
        browser_session_id: OpaqueId,
        tab_session_id: OpaqueId,
        navigation_id: OpaqueId,
    ) -> Self {
        Self {
            browser_session_id,
            tab_session_id,
            navigation_id,
        }
    }

    pub const fn from_event(event: &WebFlowEvent) -> Self {
        Self::new(
            event.browser_session_id,
            event.tab_session_id,
            event.navigation_id,
        )
    }
}

/// Cumulative counters carried by a WebFlow snapshot. Non-cumulative gauges
/// such as LCP, INP and transfer timing deliberately do not belong here: a
/// later snapshot cannot be subtracted from them safely.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebVitalsSnapshot {
    pub interaction_count: Option<u32>,
    pub interactions_dropped: Option<u32>,
    pub input_delay_total_ms: Option<u32>,
    pub processing_total_ms: Option<u32>,
    pub presentation_total_ms: Option<u32>,
}

impl WebVitalsSnapshot {
    pub const fn from_metrics(metrics: &WebFlowMetrics) -> Self {
        Self {
            interaction_count: metrics.interaction_count,
            interactions_dropped: metrics.interactions_dropped,
            input_delay_total_ms: metrics.input_delay_total_ms,
            processing_total_ms: metrics.processing_total_ms,
            presentation_total_ms: metrics.presentation_total_ms,
        }
    }

    /// Aggregate total of the components actually reported by this snapshot.
    /// Missing capabilities remain missing instead of being treated as a
    /// measured zero.
    pub fn component_total_ms(self) -> Option<u32> {
        let mut total = 0u32;
        let mut observed = false;
        for value in [
            self.input_delay_total_ms,
            self.processing_total_ms,
            self.presentation_total_ms,
        ]
        .into_iter()
        .flatten()
        {
            observed = true;
            total = total.saturating_add(value);
        }
        if observed {
            Some(total)
        } else {
            None
        }
    }

    fn has_counter_regression(self, previous: Self) -> bool {
        [
            (self.interaction_count, previous.interaction_count),
            (self.interactions_dropped, previous.interactions_dropped),
        ]
        .into_iter()
        .any(|(current, prior)| match (current, prior) {
            (Some(current), Some(prior)) => current < prior,
            _ => false,
        })
    }
}

impl From<&WebFlowMetrics> for WebVitalsSnapshot {
    fn from(metrics: &WebFlowMetrics) -> Self {
        Self::from_metrics(metrics)
    }
}

/// Normalized increments derived from one cumulative Web Vitals series.
/// Components are always reconciled as one aggregate; `component_total_ms`
/// is the only total a consumer should use for the component breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebVitalsDelta {
    pub key: WebVitalsNavigationKey,
    pub sequence: u64,
    pub interaction_count: Option<u32>,
    pub interactions_dropped: Option<u32>,
    pub input_delay_total_ms: Option<u32>,
    pub processing_total_ms: Option<u32>,
    pub presentation_total_ms: Option<u32>,
}

impl WebVitalsDelta {
    pub fn component_total_ms(self) -> Option<u32> {
        WebVitalsSnapshot {
            interaction_count: None,
            interactions_dropped: None,
            input_delay_total_ms: self.input_delay_total_ms,
            processing_total_ms: self.processing_total_ms,
            presentation_total_ms: self.presentation_total_ms,
        }
        .component_total_ms()
    }

    pub fn has_activity(self) -> bool {
        self.interaction_count.is_some_and(|value| value > 0)
            || self.interactions_dropped.is_some_and(|value| value > 0)
            || self.input_delay_total_ms.is_some_and(|value| value > 0)
            || self.processing_total_ms.is_some_and(|value| value > 0)
            || self.presentation_total_ms.is_some_and(|value| value > 0)
    }

    /// Re-express the delta using the existing WebFlow metric shape without
    /// adding fields to the wire schema. Non-cumulative gauges are absent by
    /// design because this value represents an increment, not a snapshot.
    pub fn to_metrics(self) -> WebFlowMetrics {
        WebFlowMetrics {
            interaction_count: self.interaction_count,
            interactions_dropped: self.interactions_dropped,
            input_delay_total_ms: self.input_delay_total_ms,
            processing_total_ms: self.processing_total_ms,
            presentation_total_ms: self.presentation_total_ms,
            ..WebFlowMetrics::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebVitalsSnapshotResult {
    /// A positive increment is ready for downstream consumers.
    Delta(WebVitalsDelta),
    /// The first snapshot established a baseline but carried no activity.
    Baseline,
    /// A fresh sequence carried no positive increment.
    NoChange,
    /// A fresh sequence regressed one or more counters; it became the new
    /// baseline and intentionally produced no fabricated delta.
    Reset,
    Duplicate,
    OutOfOrder,
    InvalidSequence,
    InvalidEvent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebVitalsTrackerCounters {
    pub accepted: u64,
    pub invalid: u64,
    pub deltas_emitted: u64,
    pub baselines_created: u64,
    pub no_change: u64,
    pub duplicates: u64,
    pub out_of_order: u64,
    pub counter_regressions: u64,
    pub resets: u64,
    pub evictions: u64,
    pub clears: u64,
}

#[derive(Debug, Clone, Copy)]
struct WebVitalsNavigationBaseline {
    key: WebVitalsNavigationKey,
    sequence: u64,
    snapshot: WebVitalsSnapshot,
}

#[derive(Debug, Clone, Copy)]
struct RawWebVitalsDelta {
    interaction_count: Option<u64>,
    interactions_dropped: Option<u64>,
    components: [Option<u64>; 3],
}

impl WebVitalsSnapshot {
    fn delta_from(self, previous: Self) -> RawWebVitalsDelta {
        RawWebVitalsDelta {
            interaction_count: cumulative_delta(self.interaction_count, previous.interaction_count),
            interactions_dropped: cumulative_delta(
                self.interactions_dropped,
                previous.interactions_dropped,
            ),
            components: [
                cumulative_delta(self.input_delay_total_ms, previous.input_delay_total_ms),
                cumulative_delta(self.processing_total_ms, previous.processing_total_ms),
                cumulative_delta(self.presentation_total_ms, previous.presentation_total_ms),
            ],
        }
    }
}

fn cumulative_delta(current: Option<u32>, previous: Option<u32>) -> Option<u64> {
    current.map(|current| match previous {
        // Individual browser timing components can move between buckets
        // when a longer entry replaces the prior representative. The
        // aggregate decides whether the producer reset; a component that
        // moved downward contributes zero before deterministic
        // reconciliation to that aggregate delta.
        Some(previous) => u64::from(current.saturating_sub(previous)),
        None => u64::from(current),
    })
}

/// Reconcile component increments to the aggregate increment using integer
/// arithmetic. Valid monotonic snapshots take the fast path where the values
/// already sum exactly. The proportional path is a deterministic guard for a
/// saturated or partially populated producer: it only scales measured values
/// down and uses largest remainder with lower component index as the tie-break.
fn reconcile_component_deltas(
    raw: [Option<u64>; 3],
    aggregate_total_ms: Option<u64>,
) -> [Option<u32>; 3] {
    let raw_total = raw
        .into_iter()
        .flatten()
        .fold(0u64, |total, value| total.saturating_add(value));
    let target = aggregate_total_ms.unwrap_or(raw_total).min(raw_total);
    if target == raw_total {
        return raw.map(|value| value.map(|value| value.min(u64::from(u32::MAX)) as u32));
    }
    if raw_total == 0 {
        return raw.map(|value| value.map(|_| 0));
    }

    let mut scaled = [0u64; 3];
    let mut remainders = [0u128; 3];
    let mut base_total = 0u64;
    for (index, value) in raw.into_iter().enumerate() {
        if let Some(value) = value {
            let numerator = u128::from(value) * u128::from(target);
            scaled[index] = (numerator / u128::from(raw_total)) as u64;
            remainders[index] = numerator % u128::from(raw_total);
            base_total = base_total.saturating_add(scaled[index]);
        }
    }

    let mut remainder = target.saturating_sub(base_total);
    let mut order = [0usize, 1, 2];
    order.sort_by(|left, right| {
        remainders[*right]
            .cmp(&remainders[*left])
            .then_with(|| left.cmp(right))
    });
    for index in order {
        if remainder == 0 {
            break;
        }
        if raw[index].is_some() {
            scaled[index] = scaled[index].saturating_add(1);
            remainder -= 1;
        }
    }

    [
        raw[0].map(|_| scaled[0].min(u64::from(u32::MAX)) as u32),
        raw[1].map(|_| scaled[1].min(u64::from(u32::MAX)) as u32),
        raw[2].map(|_| scaled[2].min(u64::from(u32::MAX)) as u32),
    ]
}

/// Bounded normalizer for cumulative Web Vitals snapshots. It is deliberately
/// independent from the v2 transport structs so callers can use it at the
/// single ingress boundary before dashboard, perception and learning consume
/// the data.
#[derive(Debug, Default)]
pub struct WebVitalsSnapshotTracker {
    baselines: VecDeque<WebVitalsNavigationBaseline>,
    counters: WebVitalsTrackerCounters,
}

impl WebVitalsSnapshotTracker {
    pub fn new() -> Self {
        Self {
            baselines: VecDeque::with_capacity(MAX_WEB_VITALS_NAVIGATIONS),
            counters: WebVitalsTrackerCounters::default(),
        }
    }

    pub fn record_event(&mut self, event: &WebFlowEvent) -> WebVitalsSnapshotResult {
        if event.validate().is_err() {
            self.counters.invalid = self.counters.invalid.saturating_add(1);
            return WebVitalsSnapshotResult::InvalidEvent;
        }
        self.record(
            WebVitalsNavigationKey::from_event(event),
            event.sequence,
            WebVitalsSnapshot::from_metrics(&event.metrics),
        )
    }

    pub fn normalize(
        &mut self,
        key: WebVitalsNavigationKey,
        sequence: u64,
        snapshot: WebVitalsSnapshot,
    ) -> WebVitalsSnapshotResult {
        self.record(key, sequence, snapshot)
    }

    pub fn record(
        &mut self,
        key: WebVitalsNavigationKey,
        sequence: u64,
        snapshot: WebVitalsSnapshot,
    ) -> WebVitalsSnapshotResult {
        if sequence == 0 {
            self.counters.invalid = self.counters.invalid.saturating_add(1);
            return WebVitalsSnapshotResult::InvalidSequence;
        }

        if let Some(index) = self
            .baselines
            .iter()
            .position(|baseline| baseline.key == key)
        {
            let baseline = self.baselines[index];
            if sequence == baseline.sequence {
                self.counters.duplicates = self.counters.duplicates.saturating_add(1);
                return WebVitalsSnapshotResult::Duplicate;
            }
            if sequence < baseline.sequence {
                self.counters.out_of_order = self.counters.out_of_order.saturating_add(1);
                return WebVitalsSnapshotResult::OutOfOrder;
            }

            let aggregate_regressed = match (
                snapshot.component_total_ms(),
                baseline.snapshot.component_total_ms(),
            ) {
                (Some(current), Some(previous)) => current < previous,
                _ => false,
            };
            let regressed =
                snapshot.has_counter_regression(baseline.snapshot) || aggregate_regressed;
            self.counters.accepted = self.counters.accepted.saturating_add(1);
            if regressed {
                self.counters.counter_regressions =
                    self.counters.counter_regressions.saturating_add(1);
                self.counters.resets = self.counters.resets.saturating_add(1);
                self.replace_baseline(index, key, sequence, snapshot);
                return WebVitalsSnapshotResult::Reset;
            }

            let raw = snapshot.delta_from(baseline.snapshot);
            let aggregate_delta = match (
                snapshot.component_total_ms(),
                baseline.snapshot.component_total_ms(),
            ) {
                (Some(current), Some(previous)) => Some(u64::from(current - previous)),
                (Some(current), None) => Some(u64::from(current)),
                _ => None,
            };
            let components = reconcile_component_deltas(raw.components, aggregate_delta);
            let delta = WebVitalsDelta {
                key,
                sequence,
                interaction_count: raw
                    .interaction_count
                    .map(|value| value.min(u64::from(u32::MAX)) as u32),
                interactions_dropped: raw
                    .interactions_dropped
                    .map(|value| value.min(u64::from(u32::MAX)) as u32),
                input_delay_total_ms: components[0],
                processing_total_ms: components[1],
                presentation_total_ms: components[2],
            };
            self.replace_baseline(index, key, sequence, snapshot);
            if delta.has_activity() {
                self.counters.deltas_emitted = self.counters.deltas_emitted.saturating_add(1);
                WebVitalsSnapshotResult::Delta(delta)
            } else {
                self.counters.no_change = self.counters.no_change.saturating_add(1);
                WebVitalsSnapshotResult::NoChange
            }
        } else {
            self.counters.accepted = self.counters.accepted.saturating_add(1);
            self.counters.baselines_created = self.counters.baselines_created.saturating_add(1);
            if self.baselines.len() == MAX_WEB_VITALS_NAVIGATIONS {
                self.baselines.pop_front();
                self.counters.evictions = self.counters.evictions.saturating_add(1);
            }
            self.baselines.push_back(WebVitalsNavigationBaseline {
                key,
                sequence,
                snapshot,
            });
            // Extension snapshots are cumulative for the current navigation.
            // The first one may already contain its whole history, so counting
            // it as an increment would attribute work that happened before the
            // daemon began observing the navigation.
            WebVitalsSnapshotResult::Baseline
        }
    }

    fn replace_baseline(
        &mut self,
        index: usize,
        key: WebVitalsNavigationKey,
        sequence: u64,
        snapshot: WebVitalsSnapshot,
    ) {
        let baseline = self
            .baselines
            .remove(index)
            .expect("baseline index found before replacement");
        debug_assert_eq!(baseline.key, key);
        self.baselines.push_back(WebVitalsNavigationBaseline {
            key,
            sequence,
            snapshot,
        });
    }

    pub fn len(&self) -> usize {
        self.baselines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.baselines.is_empty()
    }

    pub const fn counters(&self) -> WebVitalsTrackerCounters {
        self.counters
    }

    /// Forget all navigation baselines while retaining diagnostic counters.
    /// This is the lifecycle hook for sleep, session changes and kill-switch
    /// resets; callers can immediately start a new series at sequence one.
    pub fn clear(&mut self) -> usize {
        let cleared = self.baselines.len();
        self.baselines.clear();
        self.counters.clears = self.counters.clears.saturating_add(1);
        cleared
    }
}

#[cfg(test)]
mod schema_v2_tests {
    use super::*;

    fn opaque(byte: u8) -> OpaqueId {
        OpaqueId::new([byte.max(1); 16]).expect("nonzero opaque id")
    }

    fn event(metrics: WebFlowMetrics) -> WebFlowEvent {
        WebFlowEvent {
            schema_version: WEBFLOW_SCHEMA_VERSION,
            browser_session_id: opaque(1),
            tab_session_id: opaque(2),
            navigation_id: opaque(3),
            sequence: 1,
            phase: WebFlowPhase::Settled,
            source: WebFlowSource::ExtensionVitals,
            site_bucket: None,
            metrics,
            transport: WebFlowTransport::default(),
            producer_kind: ProducerKind::ChromiumExtension,
            extension_version: None,
            bridge_version: None,
            feature_capabilities: FeatureCapabilities::default(),
        }
    }

    #[test]
    fn a_v1_producer_still_validates_and_simply_reports_no_interactions() {
        // The deployed extension is v1. Refusing its payloads would blind the
        // daemon during the rollout window.
        let mut legacy = event(WebFlowMetrics {
            event_duration_ms: Some(440),
            ..WebFlowMetrics::default()
        });
        legacy.schema_version = MIN_SUPPORTED_WEBFLOW_SCHEMA_VERSION;
        assert!(legacy.validate().is_ok());
        assert_eq!(legacy.metrics.inp_estimate_ms, None);
        assert_eq!(legacy.metrics.interaction_count, None);
        assert_eq!(legacy.metrics.first_contentful_paint_ms, None);
    }

    #[test]
    fn a_future_schema_is_still_refused() {
        let mut future = event(WebFlowMetrics::default());
        future.schema_version = WEBFLOW_SCHEMA_VERSION + 1;
        assert_eq!(
            future.validate(),
            Err(WebFlowValidationError::UnsupportedSchema)
        );
    }

    #[test]
    fn an_untrusted_interaction_count_cannot_be_unbounded() {
        let hostile = event(WebFlowMetrics {
            interaction_count: Some(MAX_WEBFLOW_INTERACTIONS + 1),
            ..WebFlowMetrics::default()
        });
        assert_eq!(
            hostile.validate(),
            Err(WebFlowValidationError::MetricOutOfRange)
        );
        let dropped = event(WebFlowMetrics {
            interactions_dropped: Some(MAX_WEBFLOW_INTERACTIONS + 1),
            ..WebFlowMetrics::default()
        });
        assert_eq!(
            dropped.validate(),
            Err(WebFlowValidationError::MetricOutOfRange)
        );
    }

    #[test]
    fn every_interaction_timing_is_range_checked_like_the_legacy_ones() {
        for build in [
            |value| WebFlowMetrics {
                first_contentful_paint_ms: Some(value),
                ..WebFlowMetrics::default()
            },
            |value| WebFlowMetrics {
                inp_estimate_ms: Some(value),
                ..WebFlowMetrics::default()
            },
            |value| WebFlowMetrics {
                input_delay_total_ms: Some(value),
                ..WebFlowMetrics::default()
            },
            |value| WebFlowMetrics {
                processing_total_ms: Some(value),
                ..WebFlowMetrics::default()
            },
            |value| WebFlowMetrics {
                presentation_total_ms: Some(value),
                ..WebFlowMetrics::default()
            },
        ] {
            let hostile = event(build(MAX_WEBFLOW_TIMING_MS + 1));
            assert_eq!(
                hostile.validate(),
                Err(WebFlowValidationError::MetricOutOfRange)
            );
        }
    }

    #[test]
    fn the_two_latency_series_travel_as_independent_fields() {
        // Schema discontinuity made structural: a payload can carry the entry
        // tail, the interaction estimate, both, or neither.
        let both = event(WebFlowMetrics {
            event_duration_ms: Some(440),
            inp_estimate_ms: Some(184),
            interaction_count: Some(312),
            ..WebFlowMetrics::default()
        });
        assert!(both.validate().is_ok());
        let round_trip = WebFlowEvent::from_bounded_json(&both.bounded_json().expect("encodes"))
            .expect("decodes");
        assert_eq!(round_trip.metrics.event_duration_ms, Some(440));
        assert_eq!(round_trip.metrics.inp_estimate_ms, Some(184));
        assert_eq!(round_trip.metrics.interaction_count, Some(312));
    }

    #[test]
    fn navigation_paint_marker_round_trips_independently_of_interaction_timing() {
        let event = event(WebFlowMetrics {
            paint_supported: Some(true),
            first_contentful_paint_ms: Some(315),
            inp_estimate_ms: Some(184),
            ..WebFlowMetrics::default()
        });
        assert!(event.validate().is_ok());
        let restored = WebFlowEvent::from_bounded_json(&event.bounded_json().unwrap()).unwrap();
        assert_eq!(restored.metrics.first_contentful_paint_ms, Some(315));
        assert_eq!(restored.metrics.paint_supported, Some(true));
        assert_eq!(restored.metrics.inp_estimate_ms, Some(184));
    }

    #[test]
    fn unsupported_paint_probe_does_not_claim_a_measured_fcp() {
        let invalid = event(WebFlowMetrics {
            paint_supported: Some(false),
            first_contentful_paint_ms: Some(40),
            ..WebFlowMetrics::default()
        });
        assert_eq!(
            invalid.validate(),
            Err(WebFlowValidationError::MetricOutOfRange)
        );
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn only_same_clock_differences_are_computed() {
        let transport = WebFlowTransport {
            content_send_started_at_ms: Some(1_000),
            service_worker_received_at_ms: Some(1_280),
            native_message_started_at_ms: Some(1_312),
            tab_queue_depth: Some(2),
            service_worker_cold_start: Some(true),
        };
        // Both segments live entirely in the browser clock.
        assert_eq!(transport.service_worker_wake_ms(), Some(280));
        assert_eq!(transport.client_segment_ms(), Some(312));
        assert!(transport.is_plausible());
    }

    #[test]
    fn a_partial_transport_yields_no_segment_rather_than_a_guess() {
        let partial = WebFlowTransport {
            service_worker_received_at_ms: Some(1_280),
            ..WebFlowTransport::default()
        };
        assert_eq!(partial.client_segment_ms(), None);
        assert_eq!(partial.service_worker_wake_ms(), None);
        assert!(partial.is_plausible(), "absence is not implausibility");
    }

    #[test]
    fn a_backwards_clock_yields_no_segment_instead_of_underflowing() {
        let regressed = WebFlowTransport {
            content_send_started_at_ms: Some(2_000),
            native_message_started_at_ms: Some(1_000),
            ..WebFlowTransport::default()
        };
        assert_eq!(regressed.client_segment_ms(), None);
    }

    #[test]
    fn an_implausible_segment_is_refused_at_validation() {
        let event = WebFlowEvent {
            schema_version: WEBFLOW_SCHEMA_VERSION,
            browser_session_id: OpaqueId::new([1; 16]).expect("id"),
            tab_session_id: OpaqueId::new([2; 16]).expect("id"),
            navigation_id: OpaqueId::new([3; 16]).expect("id"),
            sequence: 1,
            phase: WebFlowPhase::Settled,
            source: WebFlowSource::ExtensionVitals,
            site_bucket: None,
            metrics: WebFlowMetrics::default(),
            producer_kind: ProducerKind::ChromiumExtension,
            extension_version: None,
            bridge_version: None,
            feature_capabilities: FeatureCapabilities::default(),
            transport: WebFlowTransport {
                content_send_started_at_ms: Some(0),
                native_message_started_at_ms: Some(MAX_WEBFLOW_TRANSPORT_MS + 1),
                ..WebFlowTransport::default()
            },
        };
        assert_eq!(
            event.validate(),
            Err(WebFlowValidationError::MetricOutOfRange)
        );
    }
}

/// What the daemon can say about the producer feeding it. Exists so a zero on
/// the dashboard always carries its cause: a stale extension, a schema
/// mismatch and an idle browser produce identical counters otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExtensionStatus {
    /// No event of any kind has arrived.
    #[default]
    NoExtensionData,
    /// Events arrive, but from a producer older than the current schema.
    StaleV1,
    /// A v2 producer with every expected capability.
    ActiveV2,
    /// A v2 producer missing capabilities this build expects.
    PartialCapabilities,
    /// The producer claims a schema this build cannot interpret.
    SchemaMismatch,
}

impl ExtensionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoExtensionData => "NO EXTENSION DATA",
            Self::StaleV1 => "EXT v1 STALE",
            Self::ActiveV2 => "EXT v2 ACTIVE",
            Self::PartialCapabilities => "PARTIAL CAPABILITIES",
            Self::SchemaMismatch => "SCHEMA MISMATCH",
        }
    }

    /// Compact form for the 32-column quadrant.
    pub fn short(self) -> &'static str {
        match self {
            Self::NoExtensionData => "no-data",
            Self::StaleV1 => "v1-stale",
            Self::ActiveV2 => "v2-active",
            Self::PartialCapabilities => "v2-partial",
            Self::SchemaMismatch => "mismatch",
        }
    }

    /// Derive the status from what has actually been observed. `rejected_schema`
    /// counts payloads refused for an uninterpretable schema — those never
    /// reach the accepted counters, so they must be passed in separately.
    pub fn classify(
        accepted_v1: u64,
        accepted_v2: u64,
        rejected_schema: u64,
        capabilities: FeatureCapabilities,
    ) -> Self {
        if accepted_v1 == 0 && accepted_v2 == 0 {
            return if rejected_schema > 0 {
                Self::SchemaMismatch
            } else {
                Self::NoExtensionData
            };
        }
        if accepted_v2 == 0 {
            return Self::StaleV1;
        }
        if capabilities.missing_v2() != 0 {
            return Self::PartialCapabilities;
        }
        Self::ActiveV2
    }
}

#[cfg(test)]
mod producer_identity_tests {
    use super::*;

    #[test]
    fn a_silent_browser_and_a_refused_schema_are_distinguishable() {
        assert_eq!(
            ExtensionStatus::classify(0, 0, 0, FeatureCapabilities::default()),
            ExtensionStatus::NoExtensionData
        );
        assert_eq!(
            ExtensionStatus::classify(0, 0, 3, FeatureCapabilities::default()),
            ExtensionStatus::SchemaMismatch
        );
    }

    #[test]
    fn a_stale_extension_explains_its_own_zeros() {
        // The exact case in production today: v1 events flow, so the browser is
        // plainly alive, yet every interaction counter reads zero.
        assert_eq!(
            ExtensionStatus::classify(120, 0, 0, FeatureCapabilities::default()),
            ExtensionStatus::StaleV1
        );
        assert_eq!(ExtensionStatus::StaleV1.as_str(), "EXT v1 STALE");
    }

    #[test]
    fn a_v2_producer_missing_a_capability_is_not_reported_as_healthy() {
        let partial = FeatureCapabilities(FeatureCapabilities::INTERACTION_GROUPING);
        assert_eq!(
            ExtensionStatus::classify(0, 40, 0, partial),
            ExtensionStatus::PartialCapabilities
        );
        assert_ne!(partial.missing_v2(), 0);
    }

    #[test]
    fn a_fully_capable_v2_producer_is_active() {
        let full = FeatureCapabilities(FeatureCapabilities::V2_EXPECTED);
        assert_eq!(
            ExtensionStatus::classify(0, 40, 0, full),
            ExtensionStatus::ActiveV2
        );
        assert_eq!(full.missing_v2(), 0);
        assert_eq!(full.unknown_bits(), 0);
    }

    #[test]
    fn a_newer_producer_is_detected_without_being_misread() {
        let newer = FeatureCapabilities(FeatureCapabilities::V2_EXPECTED | 1 << 20);
        assert_ne!(newer.unknown_bits(), 0, "unknown bits are surfaced");
        assert_eq!(newer.missing_v2(), 0, "and do not mask the known ones");
    }

    #[test]
    fn a_producer_version_string_is_bounded() {
        let mut event = WebFlowEvent {
            schema_version: WEBFLOW_SCHEMA_VERSION,
            browser_session_id: OpaqueId::new([1; 16]).expect("id"),
            tab_session_id: OpaqueId::new([2; 16]).expect("id"),
            navigation_id: OpaqueId::new([3; 16]).expect("id"),
            sequence: 1,
            phase: WebFlowPhase::Settled,
            source: WebFlowSource::ExtensionVitals,
            site_bucket: None,
            metrics: WebFlowMetrics::default(),
            transport: WebFlowTransport::default(),
            producer_kind: ProducerKind::ChromiumExtension,
            extension_version: Some("2.0.0".to_string()),
            bridge_version: None,
            feature_capabilities: FeatureCapabilities(FeatureCapabilities::V2_EXPECTED),
        };
        assert!(event.validate().is_ok());
        event.extension_version = Some("x".repeat(MAX_PRODUCER_VERSION_CHARS + 1));
        assert_eq!(
            event.validate(),
            Err(WebFlowValidationError::MetricOutOfRange)
        );
        event.extension_version = Some(String::new());
        assert_eq!(
            event.validate(),
            Err(WebFlowValidationError::MetricOutOfRange)
        );
    }
}

#[cfg(test)]
mod web_vitals_normalization_tests {
    use super::*;

    fn opaque(byte: u8) -> OpaqueId {
        OpaqueId::new([byte.max(1); 16]).expect("nonzero opaque id")
    }

    fn key(byte: u8) -> WebVitalsNavigationKey {
        WebVitalsNavigationKey::new(opaque(byte), opaque(byte + 1), opaque(byte + 2))
    }

    fn snapshot(
        interactions: u32,
        input_delay: u32,
        processing: u32,
        presentation: u32,
    ) -> WebVitalsSnapshot {
        WebVitalsSnapshot {
            interaction_count: Some(interactions),
            interactions_dropped: Some(0),
            input_delay_total_ms: Some(input_delay),
            processing_total_ms: Some(processing),
            presentation_total_ms: Some(presentation),
        }
    }

    fn delta(result: WebVitalsSnapshotResult) -> WebVitalsDelta {
        match result {
            WebVitalsSnapshotResult::Delta(delta) => delta,
            other => panic!("expected delta, got {other:?}"),
        }
    }

    #[test]
    fn cumulative_snapshots_establish_a_baseline_then_emit_only_new_measurement() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let first = tracker.record(key(1), 1, snapshot(2, 3, 5, 7));
        let second = delta(tracker.record(key(1), 2, snapshot(5, 10, 15, 27)));

        assert_eq!(first, WebVitalsSnapshotResult::Baseline);

        assert_eq!(second.interaction_count, Some(3));
        assert_eq!(second.input_delay_total_ms, Some(7));
        assert_eq!(second.processing_total_ms, Some(10));
        assert_eq!(second.presentation_total_ms, Some(20));
        assert_eq!(second.component_total_ms(), Some(37));
    }

    #[test]
    fn duplicate_sequence_is_ignored_without_refreshing_the_baseline() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let first = tracker.record(key(1), 1, snapshot(1, 2, 3, 4));
        let duplicate = tracker.record(key(1), 1, snapshot(9, 20, 30, 40));
        let next = delta(tracker.record(key(1), 2, snapshot(2, 4, 6, 8)));

        assert_eq!(first, WebVitalsSnapshotResult::Baseline);
        assert_eq!(duplicate, WebVitalsSnapshotResult::Duplicate);
        assert_eq!(next.interaction_count, Some(1));
        assert_eq!(next.component_total_ms(), Some(9));
        assert_eq!(tracker.counters().duplicates, 1);
    }

    #[test]
    fn out_of_order_sequence_is_ignored_without_rewinding_state() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let _ = tracker.record(key(1), 2, snapshot(2, 4, 6, 8));
        let stale = tracker.record(key(1), 1, snapshot(1, 2, 3, 4));
        let next = delta(tracker.record(key(1), 3, snapshot(3, 6, 9, 12)));

        assert_eq!(stale, WebVitalsSnapshotResult::OutOfOrder);
        assert_eq!(next.interaction_count, Some(1));
        assert_eq!(next.input_delay_total_ms, Some(2));
        assert_eq!(next.processing_total_ms, Some(3));
        assert_eq!(next.presentation_total_ms, Some(4));
        assert_eq!(tracker.counters().out_of_order, 1);
    }

    #[test]
    fn counter_regression_resets_the_baseline_and_emits_no_false_delta() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let _ = tracker.record(key(1), 1, snapshot(8, 10, 20, 30));
        let reset = tracker.record(key(1), 2, snapshot(2, 3, 4, 5));
        let after_reset = delta(tracker.record(key(1), 3, snapshot(3, 5, 7, 9)));

        assert_eq!(reset, WebVitalsSnapshotResult::Reset);
        assert_eq!(after_reset.interaction_count, Some(1));
        assert_eq!(after_reset.input_delay_total_ms, Some(2));
        assert_eq!(after_reset.processing_total_ms, Some(3));
        assert_eq!(after_reset.presentation_total_ms, Some(4));
        assert_eq!(tracker.counters().counter_regressions, 1);
        assert_eq!(tracker.counters().resets, 1);
    }

    #[test]
    fn navigation_identity_isolated_by_browser_tab_and_navigation() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let first_key = key(1);
        let second_key = WebVitalsNavigationKey::new(opaque(1), opaque(2), opaque(9));

        let first = tracker.record(first_key, 1, snapshot(4, 8, 12, 16));
        let second = tracker.record(second_key, 1, snapshot(2, 3, 5, 7));

        assert_eq!(first, WebVitalsSnapshotResult::Baseline);
        assert_eq!(second, WebVitalsSnapshotResult::Baseline);
        assert_eq!(tracker.len(), 2);
    }

    #[test]
    fn tracker_evicts_oldest_navigation_at_the_bound() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        for byte in 1..=MAX_WEB_VITALS_NAVIGATIONS as u8 {
            let _ = tracker.record(key(byte), 1, snapshot(1, 1, 1, 1));
        }
        assert_eq!(tracker.len(), MAX_WEB_VITALS_NAVIGATIONS);

        let _ = tracker.record(key(250), 1, snapshot(1, 1, 1, 1));
        let evicted_baseline = tracker.record(key(1), 1, snapshot(2, 2, 2, 2));

        assert_eq!(tracker.len(), MAX_WEB_VITALS_NAVIGATIONS);
        assert_eq!(evicted_baseline, WebVitalsSnapshotResult::Baseline);
        assert_eq!(tracker.counters().evictions, 2);
    }

    #[test]
    fn clear_forgets_baselines_but_preserves_diagnostics() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let _ = tracker.record(key(1), 1, snapshot(1, 1, 1, 1));
        assert_eq!(tracker.clear(), 1);

        let after_clear = tracker.record(key(1), 1, snapshot(5, 5, 5, 5));

        assert_eq!(after_clear, WebVitalsSnapshotResult::Baseline);
        assert_eq!(tracker.len(), 1);
        assert_eq!(tracker.counters().clears, 1);
    }

    #[test]
    fn component_reconciliation_is_deterministic_and_preserves_the_total() {
        let raw = [Some(2), Some(3), Some(5)];
        let first = reconcile_component_deltas(raw, Some(5));
        let second = reconcile_component_deltas(raw, Some(5));

        assert_eq!(first, [Some(1), Some(2), Some(2)]);
        assert_eq!(first, second);
        assert_eq!(first.into_iter().flatten().sum::<u32>(), 5);
    }

    #[test]
    fn component_redistribution_is_a_delta_when_the_aggregate_still_grows() {
        let mut tracker = WebVitalsSnapshotTracker::new();
        let _ = tracker.record(key(1), 1, snapshot(2, 10, 20, 30));

        let shifted = delta(tracker.record(key(1), 2, snapshot(3, 5, 30, 50)));

        assert_eq!(shifted.interaction_count, Some(1));
        assert_eq!(shifted.input_delay_total_ms, Some(0));
        assert_eq!(shifted.processing_total_ms, Some(8));
        assert_eq!(shifted.presentation_total_ms, Some(17));
        assert_eq!(shifted.component_total_ms(), Some(25));
        assert_eq!(tracker.counters().counter_regressions, 0);
    }

    #[test]
    fn event_adapter_keeps_wire_event_unchanged_while_normalizing_metrics() {
        let event = WebFlowEvent {
            schema_version: WEBFLOW_SCHEMA_VERSION,
            browser_session_id: opaque(1),
            tab_session_id: opaque(2),
            navigation_id: opaque(3),
            sequence: 7,
            phase: WebFlowPhase::Settled,
            source: WebFlowSource::ExtensionVitals,
            site_bucket: None,
            metrics: WebFlowMetrics {
                interaction_count: Some(4),
                input_delay_total_ms: Some(8),
                processing_total_ms: Some(12),
                presentation_total_ms: Some(16),
                ..WebFlowMetrics::default()
            },
            transport: WebFlowTransport::default(),
            producer_kind: ProducerKind::ChromiumExtension,
            extension_version: None,
            bridge_version: None,
            feature_capabilities: FeatureCapabilities::default(),
        };
        let mut tracker = WebVitalsSnapshotTracker::new();

        assert_eq!(
            tracker.record_event(&event),
            WebVitalsSnapshotResult::Baseline
        );
        let mut second_event = event.clone();
        second_event.sequence = 8;
        second_event.metrics.interaction_count = Some(6);
        second_event.metrics.input_delay_total_ms = Some(12);
        second_event.metrics.processing_total_ms = Some(18);
        second_event.metrics.presentation_total_ms = Some(24);
        let normalized = match tracker.record_event(&second_event) {
            WebVitalsSnapshotResult::Delta(delta) => delta,
            other => panic!("expected delta, got {other:?}"),
        };

        assert_eq!(normalized.key.browser_session_id, event.browser_session_id);
        assert_eq!(normalized.sequence, second_event.sequence);
        assert_eq!(event.schema_version, WEBFLOW_SCHEMA_VERSION);
        assert_eq!(event.metrics.interaction_count, Some(4));
        assert_eq!(normalized.interaction_count, Some(2));
        assert_eq!(normalized.component_total_ms(), Some(18));
    }
}
