# Releasing the CortexKit core

A `subc-core-v<version>` tag publishes files that already exist and were tested. It builds
nothing. The files come from a *candidate run*: a manual run of
[`release.yml`](../.github/workflows/release.yml) that builds, signs and notarizes the
archives and keeps them for 30 days.

Other `<crate>-v<version>` tags don't use this. They publish a crate to crates.io.

## 1. Build a candidate

`crates/subc-core/Cargo.toml` must already have the version you want to release, and the
commit must be the last one of a pushed branch.

```sh
gh workflow run release.yml --repo cortexkit/subconscious --ref <branch> -f candidate=true
gh run list --repo cortexkit/subconscious --workflow release.yml --event workflow_dispatch --limit 3
```

The run keeps these artifacts:

| Artifact | Content |
|---|---|
| `subc-core-candidate-<system>-<arch>` | The archives of one platform with their `.sha256` files. `linux-x64` also has the documentation pages and the cause lists of the service and of `ck`. |
| `subc-core-candidate-sums` | `SHA256SUMS` over every file of the release, sorted by name. The run's summary shows the same list. |

Each platform is built in parts on several machines at once. One job for each platform puts the
parts together, signs, checks and packs them. The run keeps the parts for 3 days as
`subc-core-part-<system>-<arch>-<part>`. Nothing publishes them.

Without `-f candidate=true` the run is a *rehearsal*: its macOS programs are signed but not
notarized, it adds a `ck` that can read a test release index, and it keeps its artifacts for
7 days. A tag refuses a rehearsal.

## 2. Test these files

```sh
gh run download <run id> --repo cortexkit/subconscious --pattern 'subc-core-candidate-*' --dir candidate
```

Don't repeat jobs of a candidate run after you have tested it. The run would keep its number,
but have newly built files, and the tag would refuse them. If something has to be built
again, start a new candidate run.

### Try the candidate before the tag

The files can be installed on other computers before they are public, through a signed
release list that this computer serves. The code of the public list makes it, so this also
shows whether the public list will accept every package. Write a config that names
`candidate` as the folder of `core` and `subc-core-v<version>` as its tag, and the other
components to try. The [worker's README](../infra/cortexkit-io-worker/README.md#candidate-list)
describes it.

```sh
<command that prints the signing key> | node infra/cortexkit-io-worker/scripts/candidate-list.ts build config.json out
node infra/cortexkit-io-worker/scripts/candidate-list.ts serve out --host <address of this computer> --port 8765
```

On the other computer, set `CK_RELEASE_INDEX_URL` to
`http://<address of this computer>:8765/index.json` for the install script and `ck`. `ck`
accepts the list only if it's signed with the key that it knows. An installer that accepts only a
test list on its own computer needs a forwarder there from `127.0.0.1:8765` to this computer,
and `http://127.0.0.1:8765/loopback/index.json`.

## 3. Set the tag

The tag must be annotated, on exactly the commit that the candidate was built from. Its
message names the run and the digest of its `SHA256SUMS`. The summary of the candidate run shows the
command with the right values:

```sh
git tag -a subc-core-v<version> <commit> -m subc-core-v<version> -m "Candidate-Run: <run id>" -m "Candidate-Sums: <digest>"
git push origin subc-core-v<version>
```

## What the tag's run does

1. It compares the tag with the crate's version, and refuses unless the commit's own run of
   `ci.yml` passed. It doesn't repeat those checks. On master, that run may itself rely on the
   green run of the pull request, if both have exactly the same files. Its checks then name
   the run that did the tests.
2. It refuses unless the named run is a successful manual run of `release.yml` in this
   repository, for the tagged commit, with every candidate artifact present and not expired.
3. It creates a draft release, downloads the artifacts, compares `SHA256SUMS` with the digest
   in the tag, and every file with its `.sha256` file and with `SHA256SUMS`.
4. It uploads the files to the draft, reads the draft's list of files back, and compares
   names and digests with `SHA256SUMS`.
5. Only then does the release become public.

A failure leaves the draft or no release at all, so no installer sees it. The error says what
to do. To correct a tag, delete it and set it again:

```sh
git push origin :refs/tags/subc-core-v<version>
git tag -d subc-core-v<version>
```

If the draft already has files of another candidate, delete the draft too. A release that is
already public is never changed: raise the version instead.

The rules are in `scripts/release/core_candidate.py`, with tests beside it. After publication,
`scripts/checks/ck-alpha-release-inventory.sh` checks the release from the outside, the way an
installer downloads it.
