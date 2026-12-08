# Ask keep-for-later vectors (v1)

These are requests and replies captured through the management wire handler on
the daemon-stamped desktop app route. The operation also admits attested paired
app and phone routes.

- `keep-with-note.json` marks an open user ask with a note of at most 200 characters.
- `keep-without-note.json` marks it without a note (`note` omitted).
- `clear.json` clears the mark (`note: null`). The ask stays open.
- `refused-not-open.json` and `refused-not-user.json` show the two lifecycle
  refusals.
- `get-kept.json` and `pending-kept.json` show the mark in the ask and pending
  list. An unmarked ask omits `kept_for_later` from read and watch rows.

The server-generated `at_ms` is replaced with `<served-at>`. The pending list's
process-local `asOf` watermark uses `<watch-incarnation>` and `<watch-seq>`.
`SHA256SUMS` pins the files. To regenerate from the repository root:

```sh
UPDATE_ASK_KEEP_FOR_LATER_VECTORS=1 cargo nextest run -p prefrontal-core-module --bins -E 'test(/ask_keep_for_later_vectors_match_real_handler/)'
```

Without the environment variable, the test compares the live captures to these
files byte for byte.
