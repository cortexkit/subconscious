# ck stack JSON v1 samples

These are stdout recordings of [`ck.stack.status/v1`][status] and
[`ck.stack.result/v1`][result]. Each `<name>.json` is one UTF-8 JSON object
followed by LF. The matching `<name>.exit` contains the decimal process exit
code followed by LF.

| Sample | Command | Exit | What happens |
|---|---|---:|---|
| `status-running` | `ck stack status --json` | 0 | A running daemon reports `aft` and `claustrum` healthy. |
| `status-offline` | `ck stack status --json` | 0 | The service is registered but stopped; the roster names stopped modules with unknown health, and the daemon version is unknown. |
| `status-not-set-up` | `ck stack status --json` | 0 | The data directory is empty of setup state: no registered service, configuration or roster. |
| `status-unfinished` | `ck stack status --json` | 0 | The service manager lists the service as running, but the service doesn't answer. Two things that setup does are missing: "Verify it's you", and the setting for saved keys; each row includes its cause. |
| `start-success` | `ck stack start --json --timeout 2` | 0 | Both modules are healthy; the stopped marker was removed. |
| `start-refusal` | `ck stack start --json` | 2 | The daemon's service file is missing. |
| `start-failure` | `ck stack start --json --timeout 2` | 1 | `claustrum` is running but unhealthy. |
| `start-timeout` | `ck stack start --json --timeout 2` | 0 | `claustrum` is running but listed in `not_health_checked` at the deadline. |

`unfinished` is `null` where `ck` can't say what a setup left undone, as in the samples of
a computer without a finished installation. An empty list would say that nothing is missing.

Read `schema` to identify the report. Status exit 0 means a report was
rendered, not that the stack is healthy. Use `source` to distinguish daemon
data from the `manager+roster` fallback. For start, use the exit code and
structured fields rather than parsing the diagnostic `message`. Unchecked
modules alone do not fail a start.

The Linux tests run `ck-under-test` against an isolated install, a scripted
service manager and daemon, and a fixture roster. Only that binary can stand in
for operator approval. In `status-running`, `daemon_pid` and
`daemon_start_time` become `4242` and `1700000000000`. In `start-refusal`, the
fixture's scratch directory in `message` becomes `/example`. No other output
bytes are changed.

Check or re-record from the repository root on Linux:

```sh
cargo test -p subc-core --test ck_cli stack_vectors::
cargo test -p subc-core --test ck_cli without_a_service_the_vaults_program_is_not_started
CK_RECORD_STACK="$PWD/vectors/ck-stack-v1" \
  cargo test -p subc-core --test ck_cli stack_vectors::
CK_RECORD_STACK="$PWD/vectors/ck-stack-v1" \
  cargo test -p subc-core --test ck_cli without_a_service_the_vaults_program_is_not_started
(cd vectors/ck-stack-v1 && LC_ALL=C shasum -a 256 *.exit *.json > SHA256SUMS)
```

[status]: ../../docs/ck-json.md#ckstackstatusv1
[result]: ../../docs/ck-json.md#ckstackresultv1
