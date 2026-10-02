# Experiment protocol (C05 stub)

Profile under test: `config/apollo/profiles/m4-16g-balanced-v1.json`.

## Modes

Order rotation required when measuring: `disabled` → `observe` → `active` (and permutations). Do not pool reports across workloads or modes.

## Energy

Zero samples ⇒ `energy_evaluable=false` (not “0 W savings validated”).

## Runner

```bash
./tools/apollo-check "bench overhead"
```

Live host energy/CPU sampling remains deferred; C05 locks contracts and the versioned profile so C10/C17 can refuse autonomous experimentation without a profile.
