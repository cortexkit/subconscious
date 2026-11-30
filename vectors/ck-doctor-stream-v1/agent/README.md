# Agent samples

Invocation: `ck doctor --agent --stream`. The test uses a scripted Pi RPC process, a private fixture talk folder and, in `question`, the nested fix relay. Only the `text_path` value is normalized to `<text_path>` in stdout. The API-key sample records `"key":"<redacted>"` on stdin; it sends a sentinel during regeneration and checks that it is absent from stdout even when Pi echoes it across two deltas.

- `setup`: install the fixture runtime, consent, then close stdin.
- `api-key`: rejected key, retry, sign-in success, consent and redacted output.
- `consent-declined`: answer no; there is no prompt sent to Pi.
- `question`: reply, a status command and a nested fix; the fix and its follow-up check events carry the matching command id.
- `stop-late`: abort an answer; a late delta keeps the stopped answer's id.
- `busy`: a second question before `idle` is ignored.
- `signin-refused`: provider refuses sign-in mid-talk; ck asks for sign-in again.
- `provider-error`: a provider error after `idle` returns the talk to `ready`.
