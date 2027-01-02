# App page requests and watch, version 1

Each JSON file is a channel-0 frame body, followed by a newline for storage.
The watch request sets `FLAG_SUBSCRIPTION`; the server sends each item as a
`PUSH` on the request correlation. The samples use a fixture pid, `4242`.
The refusal samples cover the page and watch checks; the existing launch
refusals are in [app-open-v1](../app-open-v1/README.md).

From the repository root, regenerate from the real control dispatcher with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact control::app_show::tests::app_show_vectors_match_real_handler_bytes
```

Without `UPDATE_GOLDEN`, the test compares the body bytes and checksums against
these files. In this directory, `sha256sum --check SHA256SUMS` also verifies
the JSON files independently.
