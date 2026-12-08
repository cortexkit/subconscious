# Board wait roots

These are real handler replies for a fixed board fixture:

- `state.json`: `board.state` for `ag_root_waiter`.
- `read.json`: the Basal `board.read` reply for the same agent.
- `versions-watch.json`: a `board.versions_watch` change notice when the target
  owner drops its item. As in the board versions samples, the watch sends the
  new version, not the board. Read `board.state` to fetch the changed waits.

In lane order, the fixture shows a chain ending at an open user question, a
chain ending at a peer wait, a removed first-hop target, an unknown first-hop
target due six hours after its wait started, and a direct external wait without
`root`. Root agent IDs identify the leaf owner or the peer named by a peer wait.

`SHA256SUMS` covers the UTF-8 JSON replies, including the trailing newline.
Run the matching test to compare the handlers' output with these files:

```sh
cargo nextest run -p prefrontal-core-module --lib --bins -E 'test(board_wait_root_samples_match_live_replies)'
```

To regenerate, run the same command with `UPDATE_NATIVE_BOARD_SAMPLES` set to
the absolute path of the checkout's `test-vectors` directory.
