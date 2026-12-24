# Apollo: composable binary causal Saga — proof obligations

This is a **conditional** safety argument, not a certificate of intelligence,
physical actuation, causal benefit, or operational completeness.

## Operational obligations

1. Original inputs: each accepted stage retains the originating bounded
   observation, identity, parameters, state, and previous commitment. A digest
   without original evidence cannot independently justify a transformation.
2. Canonical bytes: the versioned APCB v1 frame commits every nested field,
   enum variant, sequence length, UTF-8 label, and finite IEEE-754 bit pattern.
   The independent grammar validator and typed decoder reject unknown versions,
   trailing data, unordered keys and noncanonical representations. Historic
   JSON learning frames and JSON Outcome envelopes are not re-certified.
3. Independent mathematics: verification must recompute utility, overlap,
   attribution and confidence from retained original inputs, without invoking
   the producer. IEEE-754 binary64 accumulation and rounding order are fixed;
   absent sensor axes are excluded, nonfinite values rejected, and a hash
   recomputed over forged results does not validate a false equation.
4. Causal continuity: each event's input equals the predecessor output, its
   sequence is contiguous, previous digest is correct, and the stage transition
   is legal. An independent journal replay checks the authenticated final
   count, head, stage and output.
5. Authority: a separately provisioned, linearizable, durable and
   rollback-resistant trust anchor is **assumed**, not obtained from local
   fsync, flock, HMAC, CAS of a local file, or persist_noclobber. Unique
   service keys and protected UID/storage are prerequisites. This round does
   **not** demonstrate that external rollback-resistant authority. HMAC on
   `decision-ledger.apcb`, restore capabilities, or journal frames is local
   integrity only. If the assumed external anchor is absent, classify the
   evidence as incomplete or not demonstrable.
6. Effects: a non-clonable permit authorizes an exact RootAction only after
   durable CAS and before effect. This is an at-most-once authorization
   opportunity; physical effects are not exactly-once. Spotlight requires
   an independent post-command per-volume readback. FreezeProcess requires a
   preauthorized durable exact restoration before SIGSTOP.
7. Learning: durable publication is allowed only after Outcome ancestry,
   generation, exact episode bytes and learning CAS are independently
   verified; recovered parameters must be consumed before subsequent decisions.

## Conditional compositional theorem

Let S0 be an independently authenticated initial state, I a safety invariant
and Ti(Si,Ei) a deterministic, versioned transition with retained original Ei.
Suppose that for every accepted step i, an independent verifier establishes
Si+1 = Ti(Si,Ei) and that I(Si) implies I(Si+1). Suppose additionally that
the exact output of step i is the exact input of step i+1, that an authenticated
lineage joins every step, that the external CAS is linearizable and cannot be
rolled back in the specified threat model, and that no unauthorized state
mutation bypasses the verified transition. Then induction on the number of
steps establishes I(Si) for each committed Si and trace continuity.

The conclusion does not prove real sensor acquisition, causally identified
physical effects, universal optimization, model accuracy, robustness against
privileged key compromise, or improved decisions. Cryptographic security
further assumes SHA-256 collision resistance and HMAC unforgeability.
When any premise is unavailable, classify the evidence as incomplete or not
demonstrable, not verified.

## Observable stage distinctions

| Stage | Can establish | Cannot establish |
|---|---|---|
| Materialized | Exact action projection | Effect occurred |
| Executed | Permit consumed before effect | Process modified |
| Executor receipt | Command result authenticated | Useful physical result |
| Spotlight readback | Per-volume indexing state observed | Counterfactual improvement |
| Gold | Bounded measured utility | Universal causal identification |
| Outcome CAS | Authenticated measured commitment | Learning persisted |
| Learned CAS | Durable learning candidate | Subsequent decision improves |
| Recovered state | Candidate restored | Privileged rollback resistance |

If a process may remain frozen while its restoration capability is unavailable
or corrupt, the correct result is an explicit unresolved safety incident, not
an invented authorization or blind effect retry.

## Test and replay scope

The local tests check binary canonicality, 9 RootAction variants, 14
UnifiedIntent variants, finite and signed-zero handling, independent utility
and attribution, HMAC-journal replay, concurrency, CAS ambiguity, and durable
restoration without live OS side effects. The codec microbenchmark reports
only encoded bytes and encoding latency, not daemon RSS or operational
overhead. The evaluator must preserve
authenticated-learned-journal-operational-proof-unavailable until it can
reproduce an actual full daemon observation/effect/learning trace.

## Reproduction record (local macOS build, 2026-12-23)

Run in the workspace root with the installed Rust toolchain:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
git diff --check
cargo check --workspace --all-targets
cargo build --workspace
cargo test --workspace -- --test-threads=4
cargo test -p apollo-engine --lib local_canonical_codec_latency_and_encoded_size -- --nocapture
```

The workspace-wide test command completed with **6,600 passing tests,
26 ignored and 0 failures across 135 reported test suites** on this machine.
These counts are not 6,600 proofs of physical autonomy; they include existing
tests, controlled synthetic fixtures, integration contracts and doctests.
Later local rounds may report different test counts; those counts are still
not production measurement.

## Remaining open premises

- External rollback-resistant authority is not demonstrated by HMAC, fsync,
  flock, persist_noclobber, or a local CAS file.
- `learned_state.json` is not saga authority for DecisionLedger or cognitive
  runtime when saga authority is configured. Those consumers restore from
  APCB / durable learning recovery. Historic JSON is not recertified.
- CLI `Restore` / `PanicRestore` only queue durable unfreeze. The socket
  response is `RestoreQueued { unfreeze_applied: false }`.
- FreezeProcess is not a mechanical exception. Thermal pre-throttle nominates
  candidates for CognitiveCore; Chromium freeze is refused at the unique
  producer seam and remains gated. Resource-interrupt freeze stays fail-closed
  without a retained nomination.
- If durable learning recovery fails before decide, certified materialization
  is withheld. DecisionLedger APCB is also persisted when cognitive pause
  skips `learning_tick`.
- Pre-effect originals may be retained as HMAC-authenticated APCB frames and
  independently replayed. That replay is local reasoning integrity, not a
  production observation/effect/learning proof. Learned journal replay still
  reports authenticated-learned-journal-operational-proof-unavailable.
- Outcome publication retains the Gold, receipt, measurement and attribution
  cohort as HMAC-authenticated APCB originals. Independent replay of those
  originals recomputes utility and attribution. It is not a production
  measurement and does not prove privileged rollback resistance.
- Unconfigured saga authority withholds certified adaptive effects. It must
  not force the dry-run fast path: that path skips sensing and AIS publication
  and leaves `daemon_epoch=0`, which Gate 3 classifies as fail-telemetry.
  Each withheld materialized action keeps its proposal identity and closes
  with `saga-authority-unconfigured`. That withhold is a named resolution.
  It is not a funnel reconciliation mismatch and it is not an admitted
  action that missed the queue.
- No production journal, AIS, or freeze/unfreeze measurement is claimed here.
The canonical codec benchmark is deliberately separate from build duration and
daemon operational overhead. The mandatory end-to-end proof still requires
authentic physical sensor frames, independently witnessed effects, a durable
lineage authority with the stated threat-model assumptions, and measured
multi-cycle benefit on controlled real workloads. An experimental positive
pre-effect CAS test **does not** discharge those remaining premises.
