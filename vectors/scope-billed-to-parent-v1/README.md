# Billing to a parent scope: samples of the control requests and answers

`control.json` captures [billing scope](../../docs/scopes.md#billing-to-a-parent)
traffic from the daemon's in-process routing test service. It contains a
`scope.apply` upsert, binds with a Fonso and project, a worker parent and an
unnamed parent, both `route.open` refusals, and a refused change of identity.
The sample names and the request/response wrappers are not frame body members.
Module IDs are normalized to descriptive test names.

To regenerate on Linux and review the diff:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- billed_scope_wire_samples_from_daemon
(cd vectors/scope-billed-to-parent-v1 && shasum -a 256 control.json > SHA256SUMS)
```
