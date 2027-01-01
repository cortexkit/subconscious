# Connect samples

`setup.jsonl` shows the additional `ck.setup.event/v1` events in order. Other
Setup events can come before them. The folders and counts are fictitious.
Pi closes and OpenCode's background service reports that it is idle, so Setup
asks before ending it.
On input use the existing `answer` command with the question's `id` and either
`choice` or `choices` as described in [the Setup stream](../../docs/ck-json.md#cksetupeventv1).

`outcome-unknown.json` shows a command result following the loss of a reply.
The move can still be active; the recorded step is what the next run checks.

`settings.recorded.json` is the synthetic `app_move.settings` subset recorded
by Magic Context: before the move, ready, no settings, unreadable settings,
and the refusal before a named move is ready.
