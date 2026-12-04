# Ask thread delivered v1

Tag: `ask-thread-delivered-vectors-v1`. Which person-authored clarification
entries have been confirmed in the asking Alfonso's chat.

Each JSON file holds a real `ask.get` reply and a `watch_pending_for_user`
change frame for the same row. The watch omits reminder bookkeeping, as
before. The producer captured them through its real handlers, and the files
are copied here byte for byte. Generated ids are replaced by placeholders,
times are fixed at `1700000000000`, and the watch's process-lifetime
identifier is 32 zeroes.

The field the samples pin:

- `deliveredMs` on a thread entry: the epoch-millisecond time at which a
  person-authored (`who: "user"`) clarification was confirmed in the Alfonso's
  chat. It belongs to that entry, not to the full thread. It never precedes
  the entry's `atMs`, and agent entries never carry it. Absent means the entry
  has not been confirmed there: unconfirmed, or the inbox stopped trying
  without delivering it.

| File | What the capture shows |
| --- | --- |
| `mixed-thread-not-landed.json` | Neither person entry has landed. Both have the same text and timestamp, with an agent entry between them. |
| `watch-change-landed.json` | The watch change frame emitted when the later person entry gains `deliveredMs`. The agent entry beside it still has no `deliveredMs`; the earlier person entry and ask revision are unchanged. |
| `unconfirmed.json` | The earlier person entry has an unconfirmed receipt and still has no `deliveredMs`. An appended agent entry supplies the watch change while the item is unconfirmed. |

`SHA256SUMS` holds the producer's own digest lines for these files, so
`shasum -a 256 -c SHA256SUMS` in this directory proves the copies are
unchanged. Never edit the JSON by hand: a changed sample comes from the
producer, with its new digests.

PROVENANCE: copied byte for byte from prefrontal tag
`ask-thread-delivered-vectors-v1` (commit `38dfcdb235`),
folder `test-vectors/ask-thread-delivered-v1/`, never from a working tree.
The producer test is
`phone_watch::tests::ask_thread_delivered_vectors_capture_landing_and_late_receipts`
in `crates/prefrontal-core-module/src/ask_thread_delivered_vectors_tests.rs`.
