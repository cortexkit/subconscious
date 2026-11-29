# Board versions v3

Board replies in the board service's native v3 format, copied byte for byte
from its v3 sample set. `SHA256SUMS` is the producer's manifest, and
`BoardModelsTests` checks every sample against it.

In v3 a full board state names its board by `agentId` instead of `roomId` and
`sessionId`, and has no `lanes` list. The unchanged reply adds `agentId`.
Versions stay opaque `bv2-` strings.

- `state.json` and `state-runner.json`: empty boards for two heads that have
  not written their board yet.
- `unchanged.json`: a `board.state` reply for a matching `ifVersion`.
- `versions.json`: two board versions, then an unknown agent's `not_found`
  error.
- `state-rotten-wait.json`: one lane with two waits on finished targets; the
  wait answered before the head went idle is marked rotten, the other is not.

To refresh them, copy the producer's new v3 samples and its `SHA256SUMS`
together, then run the tests.
