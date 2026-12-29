# Presence answer results

Each JSON file is the body of a channel-0 `PUSH` to a ready, verified
Connected Devices registration that advertises `presence-result/v1`.
`counted-yes.json` and `counted-no.json` have the same verdict; the relay
already knows which answer it sent. The other files show why an answer did
not count. Each body includes only routing identifiers and the verdict.

Regenerate the samples and checksums from `subc_protocol::session::PresenceResult`:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-protocol --test presence_result presence_result_vectors_match_the_codec
```
