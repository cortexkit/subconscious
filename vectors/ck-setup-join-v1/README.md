# `ck.setup.join/v1` recordings

Each file records the stdout of `ck setup join --continue --json`, one JSON
object per line. A test account program and a test service supply the computer
and hub state. The examples contain no sign-in codes or real accounts.

| File | Result |
|---|---|
| `this-computer.jsonl` | No other computer is in the account. This computer becomes the message hub and starts the shared registry. |
| `shared.jsonl` | A peer is now reachable, and this computer has joined its hub after the safety wait. |
| `same-name.jsonl` | As `shared.jsonl`, with two computers of the same name. `works_with` has the `fingerprint` that the account program gave, and the sentence has its first eight digits. |
| `later.jsonl` | The other computer still isn't reachable. The service will retry. |
| `question.jsonl` | This computer has its own Fonsos, so Setup leaves the hub alone and names the choice for a person to review. |
| `failed.jsonl` | The computer is in the account, but the hub join could not finish. |
| `not-in-account.jsonl` | The account program refuses because this computer is no longer in the account. |
| `setup-running.jsonl` | Another command is changing the installation. Nothing was changed by this command. |
| `old-account.jsonl` | The account program does not know how to accept a computer. |

On x86-64 Linux, compare these recordings from the repository root:

```sh
cargo test -p subc-core --test ck_cli setup_stream::add_computer::setup_join
```

To record them again:

```sh
CK_RECORD_SETUP_JOIN="$PWD/vectors/ck-setup-join-v1" \
  cargo test -p subc-core --test ck_cli setup_stream::add_computer::setup_join
(cd vectors/ck-setup-join-v1 && sha256sum README.md *.jsonl > SHA256SUMS)
```
