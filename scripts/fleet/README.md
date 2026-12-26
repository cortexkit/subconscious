# Fleet checks

These run when something prompts them.

| script | question |
| --- | --- |
| `ci-redness.sh` | how long each repo's default branch has been failing CI |
| `check-repo-protection.sh` | which repos have no working off-machine copy |
| `reap-orphan-lsp.sh` | which language servers outlived their project root |
| `verify-running-image.sh` | is each module running the binary on disk |
| `spec-shrink-census.ts` | which spec sections lost content between rounds |
| `prod-body-coverage.sh` | how much of each file a test-excluding scan reads |

These refuse to report rather than returning a clean result when their own
instrument cannot produce a positive answer. That property is the point of them:
each was written after a survey returned a confident, wrong, reassuring number.

## check-repo-protection.sh: probe the remote, do not read the config

`git remote -v` renders identically for a working remote and a tombstone. The
config records an intention; only `ls-remote` establishes the fact.

A config-only survey run here classified a 1,465-commit repo as protected. Its
remote was configured to a GitHub repository that does not exist, so every push
anyone believed was happening had been failing silently.

Three states, and the first is deliberately louder than the second because it is
the one that masquerades as safe:

- **DEAD REMOTE** — configured, unreachable. Believed protected, is not.
- **NO REMOTE** — nothing configured. Visibly unprotected.
- **UNPUSHED** — reachable, commits ahead. Protected but stale.

The third is the quietest and was invisible to both earlier passes: a repo with a
working remote passes a presence check and a liveness check while holding 83
unpushed commits. Only the ahead-count sees it.

The script refuses to report if *no* remote anywhere is reachable, because in
that case every unreachable result is a statement about this machine rather than
about any repository — the failure where an error blamed on your own environment
stops being investigated.

A repo with no remote is not automatically unprotected: two here are superseded
husks whose history was grafted into another workspace and verified as ancestors
of its HEAD. Pushing those would create a second lineage. Ask the owner before
treating an unprotected reading as work to rescue.

## reap-orphan-lsp.sh: language servers that outlived their root

Worktrees get reclaimed while a language server is still indexing them. The
server is never told, so it holds its whole index in RAM forever. Two sweeps on
one night each recovered roughly 40 GB.

It classifies by whether a process's working directory still exists, and runs a
positive control first: if the probe cannot return a live path for any process,
the probe is broken and every "orphan" is a null rather than a finding. It also
matches on the executable rather than a command-line substring — `pgrep -f
<name>` matches the script itself, and in a reaper that is a self-kill.

This is a stopgap. The durable fix is the owning tool reclaiming a root when its
directory disappears.
