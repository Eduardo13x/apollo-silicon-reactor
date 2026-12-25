# Saga authority provisioning

This note records the live provisioning gap and the prepared, fail-closed
setup. It does not authorize installation, key creation, or daemon restart.

## Live audit

The installed daemon is `/usr/local/libexec/apollo-optimizerd`, launchd label
`com.eduardocortez.systemoptimizerd`. The active plist starts only:

```text
/usr/local/libexec/apollo-optimizerd daemon --profile balanced-root
```

It defines no `APOLLO_SAGA_AUTHORITY_SOCKET`, `APOLLO_SAGA_AUTHORITY_KEY_FILE`,
`APOLLO_SAGA_AUTHORITY_UID`, or `APOLLO_SAGA_JOURNAL_DIR`. No
`anchor-authority` process is running, and no authority launch daemon is
installed. The repository install script and deploy scripts also omit those
variables.

Daemon startup accepts authority only when all of these are already true:

- the socket path is absolute and the independent authority process is listening;
- the key file is an absolute, owned, private, 32-byte regular file;
- `APOLLO_SAGA_AUTHORITY_UID` is the daemon uid allowed to call that authority;
- the reserved read-only probe `load([0; 32])` succeeds.

If the socket variable is absent, the daemon starts and withholds certified
adaptive effects with `saga-authority-unconfigured`. If the variable is present
and the probe fails, daemon startup fails. Authority is never derived from
`learned_state.json`, and the daemon never creates a local substitute.

## Initialization order

The authority process is independent. It opens a private directory, creates or
checks `authority.lineage`, binds the socket, and serves one client uid. The
daemon waits up to 15 seconds for that socket to answer the reserved probe.
A socket that is still missing after that budget is a failed start, not a
bypass. Authentication and protocol failures are not retried.

When authority is configured, decision-ledger and cognitive-runtime restore
from `learned_state.json` is refused. Recovery then requires an absolute
`APOLLO_SAGA_JOURNAL_DIR` and an authenticated `global-learning.head` whose
generation matches the live RSI generation. A missing head fails daemon
startup. Historic JSON is not promoted.

Generation 0 is the RSI baseline. The journal head must be created for that
same generation by `provision-learning`. The daemon never recreates a missing
head on its own.

## Prepared apply path

`scripts/provision-saga-authority.sh` defaults to dry-run. `--apply` refuses
unless `APOLLO_AUTHORIZE_SAGA_PROVISION=yes` is set by the operator. The script
creates the private directory, key, journal directory, authority launch daemon,
and daemon environment only on that authorized apply. It waits for launchd to
finish a bootout before bootstrap, retries the known I/O error 5 window, and
runs `provision-learning` before restarting the daemon. It does not invent a
second authority inside the optimizer daemon.

The installed daemon binary must be able to run `provision-learning` for the
live generation. A binary that rejects generation 0 cannot start on a host
whose RSI generation is still 0.

## Observed start failure

After the first authorized apply, the authority process stayed up and the
daemon exited with `global learning head missing`. The installed binary also
rejected `provision-learning --generation 0`. That left launchd retrying a
fail-closed start.

## Non-claims

Preparing these files does not provision production authority, restart the
daemon, or demonstrate Saga mathematical acceptance. Live cognitive admission
remains withheld until an authorized provision, learning-head bootstrap, and
restart succeed.
