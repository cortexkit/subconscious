# Full check

Each sample was recorded from the CLI with a fixture check program and a fixture
service. All check only `paper-archive` (Paper Archive). The tests supply the
system confirmation's answer without opening a desktop prompt.

- `no-stop`: the first attempt completes without a stop.
- `stop-error`: the first attempt needs a stop, and the retry finds an error.
- `declined`: the question was declined; the part stays running.
- `cancelled`: the app closes stdin during the stopped check; the part starts again.
- `restart-failed`: the check completes but the part does not start again.
