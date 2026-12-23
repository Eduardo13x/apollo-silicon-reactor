'use strict';

const EVENT_DURATION_TAIL_THRESHOLD_MS = 40;

const metrics = {
  // Browser paint milestone, never a claim that content is usable.
  fcpMs: undefined,
  paintSupported: false,
  lcpMs: undefined,
  eventDurationMs: undefined,
  // These collectors are not implemented. An unavailable sensor must not
  // publish a fabricated measured zero into the learning pipeline.
  clsMilli: undefined,
  longTaskCount: undefined,
  longTaskTotalMs: undefined,
  resourceCount: undefined,
  transferBytes: undefined,
};
let quietTimer;
let restoredFromCache = false;
const startedAt = performance.now();

function resetQuietTimer() {
  clearTimeout(quietTimer);
  quietTimer = setTimeout(() => {
    quietTimer = undefined;
    report();
  }, 750);
}

function observe(type, callback, options = {}) {
  try {
    const observer = new PerformanceObserver((list) => callback(list.getEntries()));
    observer.observe({ type, buffered: true, ...options });
    return true;
  } catch (_) { return false; }
}

observe('largest-contentful-paint', (entries) => {
  const last = entries.at(-1);
  if (last && Number.isFinite(last.startTime) && last.startTime !== metrics.lcpMs) {
    metrics.lcpMs = last.startTime;
    if (quietTimer === undefined) resetQuietTimer();
  }
});
metrics.paintSupported = observe('paint', (entries) => {
  const fcp = entries.find((entry) => entry.name === 'first-contentful-paint');
  if (fcp && Number.isFinite(fcp.startTime) && fcp.startTime >= 0) {
    metrics.fcpMs = fcp.startTime;
    resetQuietTimer();
  }
});
// Interactions, grouped by interactionId — not individual entries.
//
// The folding, percentile and component maths live in protocol.js so they are
// unit-testable outside the browser; this file only wires them to the observer.
// The previous collector took max(entry.duration) above a 40 ms threshold and
// called it INP: that conflates the several entries of one interaction, counts
// interactionId === 0 (scroll, not an interaction), and hides every fast one.
// Resolved at CALL time, never cached at load time. A stale content-script
// registration can inject this file without protocol.js — `registerContentScripts`
// persists across sessions and a failed re-register leaves the old js list in
// place — and a value captured at load would then be permanently undefined
// while the guard that read it still said "ready".
function helpers() {
  const p = globalThis.ApolloWebFlowProtocol;
  return p && typeof p.foldInteractions === 'function' ? p : undefined;
}
let folded = { interactions: new Map(), dropped: 0 };

observe('event', (entries) => {
  const p = helpers();
  if (!p) return;
  folded = p.foldInteractions(entries, folded);
  resetQuietTimer();
}, { durationThreshold: 16 }); // Browser EventTiming minimum; faster interactions remain unavailable.
observe('first-input', (entries) => {
  const p = helpers();
  if (!p) return;
  folded = p.foldInteractions(entries, folded);
});

function eventDurationTailMs() {
  // Same quantity the old collector published, under its true name: the worst
  // interaction above the legacy threshold. Kept so the operator retains a
  // continuous series while the corrected one warms up. Not comparable to
  // inp_estimate_ms — different definitions, different populations.
  let tail;
  for (const i of folded.interactions.values()) {
    if (i.totalMs >= EVENT_DURATION_TAIL_THRESHOLD_MS) {
      tail = Math.max(tail || 0, i.totalMs);
    }
  }
  return tail;
}

function report() {
  const p = helpers();
  if (!p) return;
  const navigation = restoredFromCache ? undefined : performance.getEntriesByType('navigation')[0];
  const navigationComplete = Number.isFinite(navigation?.loadEventEnd) && navigation.loadEventEnd > 0;
  const completedTiming = (value) => Number.isFinite(value) && value > 0 ? value : undefined;
  const components = p.componentTotals(folded.interactions);
  const payload = {
    ...metrics,
    fcpMs: restoredFromCache ? undefined : metrics.fcpMs,
    lcpMs: restoredFromCache ? undefined : metrics.lcpMs,
    eventDurationMs: eventDurationTailMs(),
    inpEstimateMs: p.inpEstimateMs(folded.interactions),
    interactionCount: folded.interactions.size,
    interactionLatencyHistogram: folded.dropped === 0 ? p.interactionLatencyHistogram?.(folded.interactions) : undefined,
    interactionsDropped: folded.dropped,
    inputDelayTotalMs: components.inputDelay,
    processingTotalMs: components.processing,
    presentationTotalMs: components.presentation,
    ttfbMs: completedTiming(navigation?.responseStart),
    domReadyMs: completedTiming(navigation?.domContentLoadedEventEnd),
    loadMs: completedTiming(navigation?.loadEventEnd),
  };
  // Browser clock. The gap to `service_worker_received_at_ms` contains the
  // MV3 cold start, which is the unknown that decides whether any fast path
  // could ever exist. Fire-and-forget: never block the interaction thread.
  try {
    // `chrome.runtime.id` is undefined once the extension context is torn
    // down — reloading the extension orphans the content scripts already
    // running in open tabs, and sendMessage then throws synchronously.
    if (!chrome.runtime?.id) return;
    chrome.runtime.sendMessage({
      type: 'apollo-webflow-vitals',
      navigationComplete,
      metrics: payload,
      contentSendStartedAtMs: Math.round(performance.timeOrigin + performance.now()),
    }).catch(() => {});
  } catch (_) {
    // Orphaned context: nothing to report to, and nothing to recover.
  }
}

// A navigation or a closing tab ends the interaction population: carrying it
// across would attribute one page's latency to another.
addEventListener('pagehide', () => {
  report();
  folded = { interactions: new Map(), dropped: 0 };
}, { capture: true });

addEventListener('pageshow', (event) => { restoredFromCache ||= event.persisted === true; });

addEventListener('load', resetQuietTimer, { once: true });
setTimeout(report, Math.max(0, 10_000 - performance.now() + startedAt));
