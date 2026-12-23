# Confirmations answered at this computer

These samples show `operator.confirm` with `answer_at: "this_computer"`. A module
uses it when a yes must come from a person at the computer on which the module
runs. The names and the summary are invented.

| File | Body |
| --- | --- |
| `request.json` | The request as compact JSON in wire order, followed by a newline that is not part of the body. |
| `confirmed-by-a-person.json` | A person confirmed in a prompt that this computer showed: `interactive` is `true`. |
| `confirmed-without-a-prompt.json` | The yes came from something else, here a provider that approves without a prompt: `interactive` is `false`. |
| `refused-unknown-answer-at.json` | An unknown value of `answer_at`. The service refuses it before it asks anybody. |
| `refused-with-review.json` | `answer_at` together with `review`, refused in the same way. |

Except for `request.json`, each file holds the request body and the reply, with the
reply's frame type (`RESPONSE` or `ERROR`) and body. The keys are sorted.

The replies come from the service's real handler. The two confirmations use test
providers, because a test can't answer the operating system's prompt. The service
hands out `route_channel` and `route_epoch`, so the samples show fixed numbers
instead.

A reply without `answered_at` and `interactive` says nothing about where or how the
question was answered. An older service sends such a reply. Never take it for the
yes of a person at this computer.

Regenerate after a deliberate wire change with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact operator_confirm::tests::phone_tests::answer_at_tests::answer_at_vectors_match_the_real_exchange
```
