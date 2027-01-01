# Supervisor reads v1

`samples.jsonl` pairs channel-0 request bodies with tagged response, stream-data
or error bodies. `channel` and `corr` come from the daemon frame. Stream rows
repeat the opening request so they can be used as standalone examples.

The test that checks these samples remain current runs a real daemon listener
with isolated data, runtime and configuration homes. It sends every request
over an authenticated connection.
It captures live spawn, exit, and health probe frames. The activity sample is
appended to the real ledger before subscribing; the cached health summary
comes from the test provider's periodic probe reply. The
log reader reads fixture log files, including a cut line, pages with the
opaque cursor returned by the daemon and follows an append and a module removal.
The service's own page and subscription snapshot show its dated log and
redirected stderr together.

The list and process samples seed the committed samples (native counter
kinds, CPU history and agent-command identities); the list's separate root
resource reads and module states are live. `cpu_last_hour` is adjacent to
`tree` in the existing daemon reply. The clean and signaled exits are real;
the bounded terminal-ring sample seeds two exits into a one-entry ring to
demonstrate dropped counts. The test normalizes volatile PIDs, observation
times, live resource counters, build identifiers, executable paths and digests.

[`versions.json`](versions.json) shows the required module fields and the version
fields, with unrelated diagnostics omitted: `aft` has its own release, `ckbus`
comes with `core` and is stopped, `subc-mcp` still runs `0.2.74` while `0.2.75`
waits, and `manual-build` doesn't match the installer receipt. The daemon's
`release` is separate from its library `version`.

Regenerate on Linux from the repository root:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- supervisor_reads_v1_vectors
```

Run the same command without `UPDATE_GOLDEN` to compare the live samples and the
checksum manifest byte for byte. Set `SUPERVISOR_READS_VECTOR_OUTPUT` to an
existing writable directory to regenerate away from a read-only checkout.
