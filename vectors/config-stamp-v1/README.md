# Configuration stamp and unstamp v1 samples

These are channel-0 JSON request and reply bodies recorded from the daemon's real
configuration handlers. Frame headers are not included. Each file contains a
`request` and its `reply`; an ERROR reply has the usual `code` and `message`
members. A fixed test presence provider answers the person's approval check, but
all planning, freshness checks, admission checks, replies and commits go through
the real handler.

The synthetic home has user settings in modules `a`, `b`, `c` and `d`. Module `a`
also has a project settings file in effect for `project-one`. Module `b` names a
saved key. Neither that key's name nor its value appears in a plan: credential
references are redacted and fingerprinted. No module process is started.

All names, paths and digests are invented. Temporary paths become
`/home/example` and `/home/example/repos`; daemon incarnations, filesystem
identities and captured input fingerprints are normalized. Plan digests are
recomputed after normalization so that each request names the digest in its own
reply.

## Files

| File | Request and what a reader should show |
| --- | --- |
| `status-unstamped.json` | `config.status` before stamping. Approval is off; the store is unstamped and there are no file errors. |
| `stamp-unreadable.json` | `config.stamp` while `d`'s settings path is a directory rather than a readable regular file. Show the `path_invalid` refusal; no plan was created. |
| `stamp.json` | `config.stamp` after `d` is readable again. Show the complete reviewable stamp plan for the four user settings modules and daemon settings. Credential material stays redacted. |
| `plan-get-stamp.json` | `config.plan_get` for the stamp digest. This is exactly the stored review, not a newly captured plan. |
| `apply-stamp-approved.json` | `config.apply` for that digest after the person approves. Generation 1 is committed; no daemon restart is required. |
| `apply-stale.json` | `config.apply` after a reviewed settings file changes. Show `plan_stale`: the old review cannot be committed. |
| `apply-changed-since-review.json` | `config.apply` for the captured pending proposal after the file changes again. A capture plan reports the more specific `config_changed_since_review` instead of `plan_stale`. |
| `apply-declined.json` | `config.apply` when the person declines. Show `approval_declined`; the plan remains pending and can be read again. |
| `apply-terminal.json` | `config.apply` for a stamp from an owner-local caller without the trusted desktop mark or another way to approve it. Show `approval_surface_unavailable`. |
| `apply-non-owner.json` | `config.apply` from a connection without kernel-observed owner credentials. It is refused as `owner_required` before plan admission. |
| `status-stamped.json` | `config.status` after the approved stamp and settings activation. Approval is on. The one change that waits is the project's settings file, which `waiting_project_files` names. This is the moment before the service takes that file over, see below. |
| `status-hand-edited.json` | `config.status` after `a`'s user file is edited directly. Two changes wait now: that file and the project's. Until its own approval commits, reads still serve the approved value. |
| `pending-proposal.json` | `config.plan` with no edits, capturing that hand edit for review. It also carries the separate project-file approval, because the plan of `config.stamp` itself approves no project's file. |
| `unstamp.json` | `config.unstamp`, planning a return to file authority. This plan reviews the files as they exist now. |
| `plan-get-unstamp.json` | `config.plan_get` for the unstamp digest, returning the same stored review. |
| `apply-unstamp-approved.json` | `config.apply` after the trusted desktop's approval. Generation 2 turns approval off; no daemon restart is required. |
| `status-after-unstamp.json` | `config.status` after unstamp. The files are authoritative again and earlier approval history remains visible. The approved-but-inactive rows show the final settings delivery waiting for module acknowledgements. |
| `stamp-plan.programs.json` | `config.stamp` on a computer with three modules. `programs` in the view has a release, a build with a development record, and a program that is neither. Count the releases and name the others. |
| `stamp-plan.standard.json` | `config.stamp` on a computer that holds exactly what Setup installs. `standard` is true, and `config.apply` of the plan needs no check. |
| `stamp-plan.not-standard.json` | The same with another option for a module, another port and a setting that only the level Open has. `not_standard` says what differs; the plan needs the review. |
| `plan.module-set.json` | `config.plan` after Setup wrote the entry of one more module while protection is on. `module_set` names it, and "Verify it's you" can approve the plan. |
| `status.approval-on.json` | `config.status` after that stamp. `approval` says since when approval is on, and that a person confirmed it in the desktop app. |
| `status.approval-unknown-since.json` | The same after an older service has rewritten the store. Approval is on; say nothing about since when. |
| `status.approval-off-by-terminal.json` | `config.status` after somebody turned approval off in a terminal and confirmed it with "Verify it's you". An app shows that approval was turned off elsewhere. |

From daemon 0.75.3, the service takes over the settings files of projects by itself
right after an approved stamp, in a generation of its own. The recording leaves
that step out, so the samples from `status-stamped.json` to
`status-after-unstamp.json` and the `status.approval-*.json` ones show the store
without it: the project's file waits, and the unstamp is generation 2. A service
with a running module answers without that waiting file a moment later.
[The control plane reference](../../docs/control-plane.md#the-settings-files-of-projects-when-protection-goes-on)
describes the step.

The refusal names above are the current handler's exact behavior. In particular,
an idle plan's one-hour lifetime has a separate `plan_expired` refusal, while the
stale-input case requested here is `plan_stale`. A plan whose recorded settings-file
information changes is `config_changed_since_review`.

## Verification and regeneration

From the repository root on Linux, without the `dev-desktop-approval` feature:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_stamp_vectors_match_real_handler_bytes
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- program_and_approval_samples_match_real_handler_bytes
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- standard_installation_samples_match_real_handler_bytes
```

To record on a computer that can't write the checkout, such as a build server, set
`CONFIG_VECTOR_ROOT` to a copy of `vectors/`.

The second one records the samples with a dot after `stamp-plan` or `status`, and
in `config-settings-v1` those of `config.plan_program`. The third one records
those with `standard` and `module_set`. The others are older than the members
`programs`, `approval`, `standard`, `not_standard`, `safety_level` and
`module_set`, and show replies without them. Every time
in `approval` is replaced by the same one. Only a test build of the service knows
development records, so the word `development` is put in for other builds.

The tests write canonical sorted-key pretty JSON with one trailing LF and their
rows in `SHA256SUMS`. Without `UPDATE_GOLDEN`, they compare every sample and its
checksum row byte for byte. `scripts/gate.sh fast` checks the sums independently.
Git's `-text` attribute preserves the published bytes on every platform.

A sample in this set never changes in place. A new member of a reply gets samples
of its own beside them.
