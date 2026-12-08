# Account-deletion rendezvous samples

`rendezvous.json` records HTTP and WebSocket messages from the rendezvous test service. The
HTTP replies and WebSocket frames are unchanged. Only two test-rig request headers were
removed. Request credentials and challenge responses are test placeholders and should not be
sent to a live service. `SHA256SUMS` covers the sanitized recording.

The contract also specifies close code `4011` with reason `account_deleted` for open control
connections. The sample file does not record a close, so the tests exercise that code separately.
