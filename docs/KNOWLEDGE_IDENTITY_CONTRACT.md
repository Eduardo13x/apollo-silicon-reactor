# Knowledge identity contract

Execution identity and knowledge identity are different questions.

## Execution identity

`WorldIdentity::shares_authority_with` remains the execution boundary. An
effect, a newly accepted learning episode, forecast adjacency, and predictable
block streaks still require the same daemon epoch, process revision, session,
workload, capability, thermal revision, kill-switch, and sleep state, with
revision moving forward.

A transferred knowledge score never satisfies that check.

## Knowledge identity

RLCD lookup may consult a historical record when:

- the cognitive generation matches;
- `knowledge_context_similarity` is non-zero, which requires the same
  capability revision;
- transferability `validity * similarity` is at least `0.30`.

Similarity degrades across daemon epoch, process revision, workload, session,
thermal revision, kill-switch, and sleep. The record has no wall-clock stamp,
so antiquity uses the restored RLCD sequence gap:
`freshness = exp(-age / 2048)`. Nomination lookup has no drift sample, so
drift is not invented on this path.

A consulted historical record may only cap probability and confidence. The
degraded cap cannot fall below the unchanged apply floor. It cannot raise a
producer score, revive the global harm penalty, merge feedback across an
authority boundary, or authorize an effect.

Generation mismatch and capability mismatch stay scope mismatches.

## Non-claims

The `0.30` floor and the similarity factors are compile-time consultation
limits. They are not a production calibration and they are not Saga authority.
