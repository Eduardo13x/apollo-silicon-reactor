const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const {
  MAX_MESSAGE_BYTES,
  NavigationTracker,
  buildEvent,
  encodeBounded,
  normalizeMetrics,
  randomOpaqueId,
} = require('../extensions/apollo-webflow-chromium/protocol.js');

const FORBIDDEN = ['url', 'origin', 'title', 'text', 'cookie', 'header', 'body', 'dom', 'host', 'path'];

function contentHarness() {
  const observers = new Map();
  const listeners = new Map();
  const timers = new Map();
  const reports = [];
  let now = 0;
  let nextTimer = 0;
  const navigation = { responseStart: 20, domContentLoadedEventEnd: 0, loadEventEnd: 0 };
  const context = {
    ApolloWebFlowProtocol: require('../extensions/apollo-webflow-chromium/protocol.js'),
    PerformanceObserver: function(callback) { this.observe = ({ type }) => observers.set(type, callback); },
    performance: { now: () => now, timeOrigin: 0, getEntriesByType: () => [navigation] },
    setTimeout: (callback, delay) => { const id = ++nextTimer; timers.set(id, { callback, due: now + delay }); return id; },
    clearTimeout: (id) => timers.delete(id),
    addEventListener: (name, callback) => listeners.set(name, callback),
    chrome: { runtime: { id: 'contract', sendMessage: (message) => { reports.push(message); return Promise.resolve(); } } },
  };
  vm.runInNewContext(fs.readFileSync(require.resolve('../extensions/apollo-webflow-chromium/content.js'), 'utf8'), context);
  return {
    reports, navigation,
    paint(at) { now = at; observers.get('paint')({ getEntries: () => [{ name: 'first-contentful-paint', startTime: at }] }); },
    largestPaint(at) { now = at; observers.get('largest-contentful-paint')({ getEntries: () => [{ startTime: at }] }); },
    load(at) { now = at; navigation.loadEventEnd = at; navigation.domContentLoadedEventEnd = at - 100; listeners.get('load')(); },
    advance(at) { now = at; for (const [id, timer] of timers) { if (timer.due <= at) { timers.delete(id); timer.callback(); } } },
    restore() { listeners.get('pagehide')(); listeners.get('pageshow')({ persisted: true }); },
  };
}

test('FCP reports partial vitals without claiming load or DOM completion', () => {
  const page = contentHarness();
  page.paint(100);
  page.advance(850);
  assert.equal(page.reports.length, 1);
  assert.equal(page.reports[0].navigationComplete, false);
  assert.equal(page.reports[0].metrics.fcpMs, 100);
  assert.equal(page.reports[0].metrics.loadMs, undefined);
  assert.equal(page.reports[0].metrics.domReadyMs, undefined);
  page.load(3000);
  page.advance(3750);
  assert.equal(page.reports[1].navigationComplete, true);
  assert.equal(page.reports[1].metrics.loadMs, 3000);
});

test('a late largest paint reaches the daemon even with no new input or load', () => {
  const page = contentHarness();
  page.paint(100);
  page.advance(850);
  page.largestPaint(1400);
  page.advance(2200);
  assert.equal(page.reports.length, 2);
  assert.equal(page.reports[1].metrics.lcpMs, 1400);
  assert.equal(page.reports[1].navigationComplete, false);
});

test('restored documents do not present the original load and paint as a new measurement', () => {
  const page = contentHarness();
  page.paint(100);
  page.load(400);
  page.advance(1150);
  assert.equal(page.reports.at(-1).metrics.loadMs, 400);
  page.restore();
  page.advance(10000);
  assert.equal(page.reports.at(-1).metrics.loadMs, undefined);
  assert.equal(page.reports.at(-1).metrics.fcpMs, undefined);
  assert.equal(page.reports.at(-1).metrics.ttfbMs, undefined);
});

test('a periodic report while a slow page loads is nonterminal', () => {
  const page = contentHarness();
  page.advance(10_000);
  assert.equal(page.reports[0].navigationComplete, false);
  assert.equal(page.reports[0].metrics.loadMs, undefined);
  page.load(30_000);
  page.advance(30_750);
  assert.equal(page.reports[1].navigationComplete, true);
});

test('the closed v2 schema accepts passive vitals separately from settled', () => {
  assert.equal(buildEvent({ ...ids(), sequence: 1, phase: 'vitals', source: 'extension-vitals' }).phase, 'vitals');
});

test('the background forwards partial and legacy reports as vitals, completed reports as settled', async () => {
  const listeners = {};
  const nativeEvents = [];
  const event = (name) => ({ addListener: (callback) => { listeners[name] = callback; } });
  const chrome = {
    webNavigation: Object.fromEntries(['onBeforeNavigate', 'onCommitted', 'onDOMContentLoaded', 'onCompleted', 'onErrorOccurred'].map((name) => [name, event(name)])),
    tabs: { onRemoved: event('removed') },
    storage: { local: { get: async () => ({ siteSecret: Array(32).fill(7), siteSecretCreated: Date.now() }) } },
    runtime: {
      onMessage: event('message'), onStartup: event('startup'), onInstalled: event('installed'),
      connectNative: () => ({ onDisconnect: { addListener() {} }, postMessage: (message) => nativeEvents.push(message) }),
    },
    action: { onClicked: event('clicked') },
  };
  vm.runInNewContext(fs.readFileSync(require.resolve('../extensions/apollo-webflow-chromium/background.js'), 'utf8'), {
    importScripts() {}, ApolloWebFlowProtocol: require('../extensions/apollo-webflow-chromium/protocol.js'),
    chrome, URL, TextEncoder, crypto: { subtle: {
      importKey: async () => true,
      sign: async (_algorithm, _key, bytes) => Array(16).fill(new TextDecoder().decode(bytes).includes('final.example') ? 2 : 1),
    } },
  });
  listeners.onBeforeNavigate({ frameId: 0, tabId: 1, url: 'https://start.example/' });
  const flush = () => new Promise((resolve) => setImmediate(resolve));
  await flush();
  listeners.onCommitted({ frameId: 0, tabId: 1, documentId: 'old-document', url: 'https://final.example/' });
  await flush();
  assert.equal(nativeEvents[0].site_bucket, undefined, 'a pending URL is not the document origin');
  assert.equal(nativeEvents[1].site_bucket[0], 2, 'bind the bucket to the final document');
  const sender = { tab: { id: 1 }, frameId: 0, documentId: 'old-document' };
  listeners.message({ type: 'apollo-webflow-vitals', navigationComplete: false, metrics: { fcpMs: 100 } }, sender);
  await flush();
  assert.equal(nativeEvents.at(-1).phase, 'vitals');
  assert.equal(nativeEvents.at(-1).metrics.first_contentful_paint_ms, 100);
  listeners.message({ type: 'apollo-webflow-vitals', metrics: {} }, sender);
  await flush();
  assert.equal(nativeEvents.at(-1).phase, 'vitals');
  listeners.message({ type: 'apollo-webflow-vitals', navigationComplete: true, metrics: { loadMs: 3000 } }, sender);
  await flush();
  assert.equal(nativeEvents.at(-1).phase, 'settled');
  assert.equal(nativeEvents.at(-1).metrics.load_ms, 3000);

  listeners.onBeforeNavigate({ frameId: 0, tabId: 1 });
  await flush();
  const awaitingCommit = nativeEvents.length;
  listeners.message({ type: 'apollo-webflow-vitals', metrics: { loadMs: 9000 } }, sender);
  await flush();
  assert.equal(nativeEvents.length, awaitingCommit, 'outgoing page cannot populate the pending navigation');

  listeners.onCommitted({ frameId: 0, tabId: 1, documentId: 'new-document' });
  await flush();
  const committed = nativeEvents.length;
  const vitals = { type: 'apollo-webflow-vitals', metrics: { fcpMs: 700 } };
  listeners.message(vitals, sender);
  listeners.message(vitals, { ...sender, documentId: 'new-document', frameId: 1 });
  listeners.onCompleted({ tabId: 1, frameId: 0, documentId: 'old-document' });
  await flush();
  assert.equal(nativeEvents.length, committed, 'only the committed top frame may provide data');

  listeners.message(vitals, { ...sender, documentId: 'new-document' });
  await flush();
  assert.equal(nativeEvents.length, committed + 1);
  assert.equal(nativeEvents.at(-1).metrics.first_contentful_paint_ms, 700);
  assert.ok(!JSON.stringify(nativeEvents).includes('new-document'), 'document IDs stay in the worker');
});

function ids() {
  return {
    browserSessionId: Array(16).fill(1),
    tabSessionId: Array(16).fill(2),
    navigationId: Array(16).fill(3),
  };
}

test('opaque IDs are sixteen nonzero bytes', () => {
  const id = randomOpaqueId((bytes) => bytes.fill(7));
  assert.equal(id.length, 16);
  assert.ok(id.every((byte) => byte === 7));
  assert.throws(() => randomOpaqueId((bytes) => bytes.fill(0)));
});

test('wire event contains only the closed privacy-safe schema', () => {
  const event = buildEvent({
    ...ids(),
    sequence: 1,
    phase: 'started',
    source: 'extension-lifecycle',
    siteBucket: Array(16).fill(9),
    metrics: { ttfbMs: 20, resourceCount: 7, transferBytes: 12_000 },
  });
  const encoded = JSON.stringify(event).toLowerCase();
  for (const forbidden of FORBIDDEN) {
    assert.equal(encoded.includes(`"${forbidden}"`), false, forbidden);
  }
  // The closed set grows only with producer identity — never with content.
  assert.deepEqual(Object.keys(event).sort(), [
    'browser_session_id',
    'extension_version',
    'feature_capabilities',
    'metrics',
    'navigation_id',
    'phase',
    'producer_kind',
    'schema_version',
    'sequence',
    'site_bucket',
    'source',
    'tab_session_id',
  ]);
  assert.ok(encodeBounded(event).byteLength <= MAX_MESSAGE_BYTES);
});

test('metrics are clamped and unknown fields are discarded', () => {
  const metrics = normalizeMetrics({
    ttfbMs: -9,
    loadMs: 999_999,
    clsMilli: 150_000,
    resourceCount: 999_999,
    transferBytes: Number.MAX_SAFE_INTEGER,
    title: 'must disappear',
    rawUrl: 'https://example.test/private',
  });
  assert.deepEqual(metrics, {
    ttfb_ms: 0,
    load_ms: 120_000,
    cls_milli: 100_000,
    resource_count: 100_000,
    transfer_bytes: 17_179_869_184,
  });
});

test('paint milestone remains an optional bounded navigation measurement, distinct from usability', () => {
  assert.deepEqual(normalizeMetrics({ fcpMs: 315.3 }), { first_contentful_paint_ms: 315 });
  assert.deepEqual(normalizeMetrics({ fcpMs: Infinity }), {});
  assert.deepEqual(normalizeMetrics({ fcpMs: -50 }), { first_contentful_paint_ms: 0 });
  const content = require('node:fs').readFileSync('extensions/apollo-webflow-chromium/content.js', 'utf8');
  assert.ok(content.includes("observe('paint'"));
  assert.ok(content.includes("entry.name === 'first-contentful-paint'"));
  assert.ok(!content.includes('contentUsableMs'));
  assert.deepEqual(normalizeMetrics({ paintSupported: false }), { paint_supported: false });
  assert.deepEqual(normalizeMetrics({ paintSupported: true }), { paint_supported: true });
  assert.ok(content.includes('{ durationThreshold: 16 }'));
});

test('unimplemented page collectors remain unavailable instead of reporting zero', () => {
  const content = require('node:fs').readFileSync('extensions/apollo-webflow-chromium/content.js', 'utf8');
  for (const name of ['clsMilli', 'longTaskCount', 'longTaskTotalMs', 'resourceCount', 'transferBytes']) {
    assert.ok(content.includes(name + ': undefined,'), name);
  }
});

test('oversized or malformed events fail closed', () => {
  assert.throws(() => buildEvent({ ...ids(), sequence: 0, phase: 'started', source: 'extension-lifecycle' }));
  assert.throws(() => buildEvent({ ...ids(), sequence: 1, phase: 'invented', source: 'extension-lifecycle' }));
  const huge = buildEvent({ ...ids(), sequence: 1, phase: 'started', source: 'extension-lifecycle' });
  huge.metrics = { padding: 'x'.repeat(MAX_MESSAGE_BYTES) };
  assert.throws(() => encodeBounded(huge));
});

test('navigation tracker abandons replacement and remains bounded to 64 tabs', () => {
  const tracker = new NavigationTracker(64, () => Array(16).fill(5));
  const first = tracker.start(1);
  const replacement = tracker.start(1);
  assert.deepEqual(replacement.abandoned.navigationId, first.navigationId);
  for (let tabId = 2; tabId <= 80; tabId += 1) tracker.start(tabId);
  assert.equal(tracker.size, 64);
  assert.equal(tracker.get(1), undefined);
});

test('extension sources never contain forbidden content APIs', () => {
  const fs = require('node:fs');
  for (const file of ['background.js', 'content.js']) {
    const source = fs.readFileSync(`extensions/apollo-webflow-chromium/${file}`, 'utf8').toLowerCase();
    for (const forbidden of ['document.body', 'innertext', 'outerhtml', 'cookies.get', 'webrequest']) {
      assert.equal(source.includes(forbidden), false, `${file}: ${forbidden}`);
    }
  }
});

test('manifest public key pins the expected native-host extension ID', () => {
  const crypto = require('node:crypto');
  const manifest = require('../extensions/apollo-webflow-chromium/manifest.json');
  const digest = crypto.createHash('sha256').update(Buffer.from(manifest.key, 'base64')).digest('hex').slice(0, 32);
  const extensionId = digest.replace(/[0-9a-f]/g, (nibble) => String.fromCharCode(97 + Number.parseInt(nibble, 16)));
  assert.equal(extensionId, 'mhagiddoeecedoknmhdlhghdnglglbhp');
});

// ── 0A-obs: interaction folding ─────────────────────────────────────────────
// The previous collector took max(entry.duration) over entries above a 40 ms
// threshold and published it as INP. These pin the corrected semantics.

const {
  foldInteractions,
  inpEstimateMs,
  componentTotals,
  interactionLatencyHistogram,
  MAX_TRACKED_INTERACTIONS,
} = require('../extensions/apollo-webflow-chromium/protocol.js');

function entry(overrides = {}) {
  return {
    interactionId: 1,
    startTime: 1000,
    processingStart: 1010,
    processingEnd: 1030,
    duration: 48,
    cancelable: true,
    ...overrides,
  };
}

test('entries sharing an interactionId fold into one interaction', () => {
  const { interactions } = foldInteractions([
    entry({ duration: 16 }),
    entry({ duration: 48 }),
    entry({ duration: 32 }),
  ]);
  assert.equal(interactions.size, 1);
  assert.equal(interactions.get(1).totalMs, 48, 'the longest entry defines the latency');
  assert.equal(interactions.get(1).entryCount, 3);
});

test('interactionId 0 is not an interaction and is discarded', () => {
  const { interactions } = foldInteractions([
    entry({ interactionId: 0, duration: 900 }),
    entry({ interactionId: undefined, duration: 900 }),
  ]);
  assert.equal(interactions.size, 0);
  assert.equal(inpEstimateMs(interactions), undefined);
});

test('consecutive clicks are separate interactions, not one maximum', () => {
  const { interactions } = foldInteractions([
    entry({ interactionId: 1, duration: 20 }),
    entry({ interactionId: 2, duration: 300 }),
    entry({ interactionId: 3, duration: 24 }),
  ]);
  assert.equal(interactions.size, 3);
  assert.equal(inpEstimateMs(interactions), 300, 'worst interaction below the percentile floor');
});

test('repeated keys each count as their own interaction', () => {
  const entries = Array.from({ length: 12 }, (_, index) =>
    entry({ interactionId: index + 1, duration: 8 + index }));
  const { interactions } = foldInteractions(entries);
  assert.equal(interactions.size, 12);
});

test('fast interactions are represented, not filtered away', () => {
  const { interactions } = foldInteractions([entry({ duration: 8 })]);
  assert.equal(interactions.size, 1, 'no 40 ms threshold hides them');
  assert.equal(inpEstimateMs(interactions), 8);
});

test('components reconcile with the total for the winning entry', () => {
  const { interactions } = foldInteractions([
    entry({ startTime: 1000, processingStart: 1012, processingEnd: 1040, duration: 60 }),
  ]);
  const i = interactions.get(1);
  assert.equal(i.inputDelayMs, 12);
  assert.equal(i.processingMs, 28);
  assert.equal(i.presentationMs, 20);
  assert.equal(i.inputDelayMs + i.processingMs + i.presentationMs, i.totalMs);
});

test('a cancelled event keeps its flag so it can be excluded downstream', () => {
  const { interactions } = foldInteractions([entry({ cancelable: false })]);
  assert.equal(interactions.get(1).cancelable, false);
});

test('an entry with no paint still yields nonnegative components', () => {
  const { interactions } = foldInteractions([
    entry({ startTime: 1000, processingStart: 1010, processingEnd: 1200, duration: 100 }),
  ]);
  const i = interactions.get(1);
  assert.ok(i.presentationMs >= 0, 'processingEnd past the paint must not go negative');
});

test('late entries update an existing interaction only when longer', () => {
  const first = foldInteractions([entry({ duration: 200 })]);
  const second = foldInteractions([entry({ duration: 40 })], first);
  assert.equal(second.interactions.get(1).totalMs, 200);
  const third = foldInteractions([entry({ duration: 260 })], second);
  assert.equal(third.interactions.get(1).totalMs, 260);
});

test('a revised interaction moves buckets without adding another observation', () => {
  const first = foldInteractions([entry({ duration: 32 })]);
  assert.deepEqual(interactionLatencyHistogram(first.interactions), [0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
  const second = foldInteractions([entry({ duration: 90 })], first);
  const histogram = interactionLatencyHistogram(second.interactions);
  assert.deepEqual(histogram, [0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);

  const payload = { ...ids(), sequence: 1, phase: 'vitals', source: 'extension-vitals' };
  const publish = (count, dropped) => buildEvent({
    ...payload, metrics: { interactionCount: count, interactionsDropped: dropped, interactionLatencyHistogram: histogram },
  }).metrics.interaction_latency_histogram;
  assert.deepEqual(publish(1, 0), histogram);
  assert.equal(publish(2, 0), undefined);
  assert.equal(publish(1, 1), undefined);
});

test('duplicate identical entries do not inflate the interaction count', () => {
  const duplicated = [entry(), entry(), entry()];
  const { interactions } = foldInteractions(duplicated);
  assert.equal(interactions.size, 1);
});

test('the tracked population is bounded against a hostile page', () => {
  const entries = Array.from({ length: MAX_TRACKED_INTERACTIONS + 50 }, (_, index) =>
    entry({ interactionId: index + 1, duration: 10 }));
  const { interactions, dropped } = foldInteractions(entries);
  assert.equal(interactions.size, MAX_TRACKED_INTERACTIONS);
  assert.equal(dropped, 50, 'refusals are counted, not silent');
});

test('component totals sum across interactions', () => {
  const { interactions } = foldInteractions([
    entry({ interactionId: 1, startTime: 0, processingStart: 10, processingEnd: 30, duration: 50 }),
    entry({ interactionId: 2, startTime: 0, processingStart: 5, processingEnd: 25, duration: 40 }),
  ]);
  const totals = componentTotals(interactions);
  assert.equal(totals.inputDelay, 15);
  assert.equal(totals.processing, 40);
  assert.equal(totals.presentation, 35);
});

test('every event declares its producer identity and capabilities', () => {
  const event = buildEvent({ ...ids(), sequence: 1, phase: 'settled', source: 'extension-vitals', metrics: {} });
  assert.equal(event.schema_version, 2);
  assert.equal(event.producer_kind, 'chromium-extension');
  assert.equal(event.extension_version, require('../extensions/apollo-webflow-chromium/protocol.js').EXTENSION_VERSION);
  const caps = event.feature_capabilities;
  assert.ok(caps & 0b001, 'interaction grouping');
  assert.ok(caps & 0b010, 'component breakdown');
  assert.ok(caps & 0b100, 'transport timing');
});

test('the declared extension version matches the manifest', () => {
  const manifest = require('../extensions/apollo-webflow-chromium/manifest.json');
  const P = require('../extensions/apollo-webflow-chromium/protocol.js');
  assert.equal(manifest.version, P.EXTENSION_VERSION,
    'a drifting version would make the daemon report a wrong producer');
});

test('the content script gets the protocol helpers it depends on', () => {
  // content.js reads folding/percentile helpers from globalThis. An isolated
  // world does not inherit the service worker's importScripts, so protocol.js
  // must be injected alongside it — and before it.
  const fs = require('node:fs');
  const background = fs.readFileSync('extensions/apollo-webflow-chromium/background.js', 'utf8');
  const match = background.match(/js:\s*\[([^\]]+)\]/);
  assert.ok(match, 'registerContentScripts must declare a js list');
  const files = match[1].split(',').map((s) => s.trim().replace(/['"]/g, ''));
  assert.ok(files.includes('protocol.js'), 'protocol.js must be injected');
  assert.ok(
    files.indexOf('protocol.js') < files.indexOf('content.js'),
    'protocol.js must load before content.js',
  );

  const content = fs.readFileSync('extensions/apollo-webflow-chromium/content.js', 'utf8');
  assert.ok(
    !content.includes('const P = globalThis'),
    'the helpers must not be captured at load time: a stale registration can '
    + 'inject content.js without protocol.js, and a cached value would then '
    + 'stay undefined while the guard that read it still said "ready"',
  );
  assert.ok(content.includes('function helpers()'), 'resolve them per call');
});

test('the content script survives an orphaned extension context', () => {
  // Reloading the extension leaves content scripts running in open tabs;
  // sendMessage then throws synchronously and .catch() never sees it.
  const content = require('node:fs')
    .readFileSync('extensions/apollo-webflow-chromium/content.js', 'utf8');
  assert.ok(content.includes('chrome.runtime?.id'), 'must check the context is alive');
  assert.match(content, /try\s*\{[\s\S]*sendMessage[\s\S]*catch/, 'and guard the throw');
});

test('content script registration is idempotent across reloads', () => {
  // registerContentScripts persists across sessions; re-registering the same id
  // throws and silently leaves the previous js list active. That is exactly how
  // a stale registration injected content.js without protocol.js.
  const background = require('node:fs')
    .readFileSync('extensions/apollo-webflow-chromium/background.js', 'utf8');
  assert.ok(
    background.includes('updateContentScripts'),
    'an existing registration must be updated, not blindly re-registered',
  );
  assert.match(
    background,
    /registerContentScripts\(\[script\]\);\s*\}\s*catch/,
    'and a failed register must not end with no registration at all',
  );
});
