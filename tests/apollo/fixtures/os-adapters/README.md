# OS adapter fixtures (C02)

Fake process identities, permission failures, and clock jumps for recovery tests.

**Contract:** these fixtures are documentation and JSON stubs for injectors. They must **no live mutation** — no `kill`, no Mach policy writes, no sysctl from ordinary unit/integration selectors.

| Fixture idea | Intent |
|--------------|--------|
| live-pid.json | Stable pid+start_time for ProcessIdentity |
| recycled-pid.json | Same pid, new start_time after reuse |
| permission-denied.json | EPERM / capability unsupported |
| absent-thermal.json | Sensor UNSUPPORTED (not zero) |
| grant-expired.json | Grant past expires_monotonic_ns |
| crash-between-stages.json | PREPARED persisted, APPLY interrupted |

Concrete JSON files land with C03+ telemetry/recovery tests; this README is the C02 no-mutation guard.
