# Phone presence request vectors

Each sample contains the daemon's channel-0 `presence.request` body, the
matching phone handler reply body, and the frame kind and body returned to the
asking module. The daemon test captures the real handler output and normalizes
only the random request ID and wall-clock deadline. The `unavailable` example
also shows the module ID fallback when no display name is supplied.

Regenerate after a deliberate wire change with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact operator_confirm::tests::phone_tests::phone_vectors_match_real_handler_exchange_with_shortcut_off
```
