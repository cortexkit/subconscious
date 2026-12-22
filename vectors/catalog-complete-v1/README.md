# Complete catalog v1 samples

Release tag: `catalog-complete-v1`.

These channel-0 `catalog.list` bodies show the member `catalog_complete`. They
come from the daemon's real control handler. Each file has one trailing LF that
is not part of the frame body. Frame headers are not included. The module IDs
are invented, except `ckbus`, the Message Bus.

| File | Body |
| --- | --- |
| `catalog-list.request.json` | The request for the whole list. |
| `catalog-list.starting.reply.json` | The daemon starts. Its settings name `ckbus` and `sample-notes`, but only `sample-notes` is listed so far: `false`. |
| `catalog-list.complete.reply.json` | Both modules are listed: `true`. |
| `catalog-list.replacing.reply.json` | The settings are read again and name `sample-tasks` instead of `sample-notes`. The old module is ending and still listed, the new one isn't listed yet: `false`. |
| `catalog-list.no-message-bus.reply.json` | Another daemon, whose settings name only `sample-notes`: `true`, without a Message Bus. |
| `catalog-list.message-bus.request.json` | The request narrowed to `ckbus`. |
| `catalog-list.message-bus.starting.reply.json` | Its reply during the start above: no row and `false`. The Message Bus is set up but not listed yet. |
| `catalog-list.message-bus.absent.reply.json` | Its reply from the daemon without a Message Bus: no row and `true`. |

How to read a reply that doesn't list a module:

- `true`: the module isn't set up on this computer.
- `false`: ask again. The generation rises when the value changes, so
  `catalog.watch` tells you when.
- No `catalog_complete`: an older daemon, so you can't know.

Use the value only with the rows of the same reply.

`subc_ops` holds the daemon's advertised operations, recorded on Linux.
Regenerate on Linux from the repository root:

```sh
UPDATE_CATALOG_COMPLETE_VECTORS=1 scripts/test-daemon-lib.sh -- catalog_complete_v1_vectors
```

Run the same test without `UPDATE_CATALOG_COMPLETE_VECTORS` to compare the
bodies and `SHA256SUMS` byte for byte. Run
`bash scripts/gate.sh fast vector vectors/catalog-complete-v1/` to check the
checksums separately. The sets `catalog-icon-v1`, `catalog-installed-v1` and
`catalog-state-v1` were recorded before replies carried `catalog_complete`, and
keep their bytes without it.
