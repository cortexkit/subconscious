# Accepting drain work reports

- `module-report.json` is the body the module sends on channel 0 after the
  service advertises `drain-waiting/v1` in its `HELLO_ACK`.
- `supervisor-list.json` is a client read during the same wait. The service
  advances the ages from the time of the report.
- `upgrade-wait.jsonl` is an excerpt from `ck upgrade --stream` (also printed
  by `--follow`). The accepting phase ends before the part's next progress
  event. It does not say why; an app that calls `supervisor.drain_now` directly
  knows whether its own call ended the phase from the `ended` reply field.

The samples use a fictional module and contain no names or titles of work.
