# `server.describe` operator prompt vectors, v1

These are channel-0 `server.describe` response bodies without frame headers. The
member `operator_prompt` says whether "Verify it's you" can be asked on the
daemon's computer. Reading it asks nobody. The test builds every answer with the
daemon's own code, using fixture values for the process and the account `ada`.
The bytes are compact JSON with no trailing newline.

| File | `state` | `reason` | Meaning |
| --- | --- | --- | --- |
| `ready.json` | `ready` | absent | Go on. macOS and Windows always answer this. |
| `setup-required.json` | `setup_required` | `rule_missing` | An administrator must install the rule once. |
| `setup-required-old-rule.json` | `setup_required` | `rule_outdated` | The rule of an earlier version works only at the computer's own screen, and nobody has a graphical session there. |
| `password-missing.json` | `password_missing` | absent | The account has no password to type. |
| `not-possible-no-polkit.json` | `not_possible` | `no_polkit` | polkit isn't there. |
| `not-possible-root.json` | `not_possible` | `root_user` | The daemon runs as root. |
| `legacy.json` | absent | absent | An older daemon, or one that couldn't read it in time. Go on, and let the request itself answer. |

Show `message` as it is. Treat an unknown `state` like an absent member, but still
show its `message`. `reason` is open: more values can follow.

Regenerate from the repository root and inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-daemon --lib operator_prompt::tests --locked
(cd vectors/server-describe-operator-prompt-v1 && sha256sum *.json > SHA256SUMS)
```

Without `UPDATE_GOLDEN`, the test compares every reply byte for byte. The fast gate
checks `SHA256SUMS`.
