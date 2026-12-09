# Setup stream v1 samples

These are stdout recordings of `ck setup --stream`. See the
[wire contract](../../docs/ck-json.md#cksetupeventv1). The test CLI runs
the setup engine against a signed fixture index, scripted daemon responses,
and a fake recovery import command. Only fixture paths and the time-based
log filename are replaced. Recovery words appear on stdin only.

| Recording | What happens |
|---|---|
| `full-install.jsonl` | Confirm a fresh install, choose the first computer, download search models, and choose a safety level. |
| `search-unavailable.jsonl` | Add a computer, defer joining to the app, and acknowledge that local models are unavailable. |
| `declined.jsonl` | Cancel the proposed install. |
| `leave-question.jsonl` | Dismiss confirmation with a null choice. |
| `could-not-continue.jsonl` | The release index is unreachable; setup tells the reader to see the log and try again. |
| `failed-part.jsonl` | An asset fails verification; the stream gives a plain explanation. |
| `stopped.jsonl` | Interrupt setup during an asset download. |
| `bad-command.jsonl` | Refuse malformed and out-of-state input without closing the question. |
| `bad-args.jsonl` | Refuse a command-line flag that bypasses questions. |
| `plan-changed.jsonl` | Refuse to apply the confirmed plan after the installation changes. |
| `recovery-words.jsonl` | Ask for recovery words, retry after a refused entry, and import the next entry. |
| `stopped-recovery.jsonl` | Interrupt a recovery-word import and end after the vault restarts. |
| `dry-run.jsonl` | Show the plan without asking questions or applying changes. |

To record again from the repository root on Linux:

```sh
CK_RECORD_SETUP_STREAM="$PWD/vectors/ck-setup-stream-v1" \
  cargo test -p subc-core --test ck_cli setup_stream::
(cd vectors/ck-setup-stream-v1 && sha256sum README.md *.jsonl > SHA256SUMS)
```

Asset byte counts can vary with the build of the fixture executables.
