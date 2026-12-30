# Changelog

## 0.4.1

- Read optional release notes declarations and select dated Markdown from versioned notes files.

## 0.4.0

- **Breaking:** `IndexAsset` has the new optional field `source_url`, a second location of a release archive.

## 0.3.7

- `current_target` answers `darwin-x64` on an Intel Mac, and `darwin-arm64` for an Intel program that macOS translates on Apple silicon.

## 0.3.6

- Add kept-generation helpers that read, stage, and retain an optional second release index signature.

## 0.3.5

- `IndexComponent::restore`: how a release is brought back from a backup, as the release declares it.

## 0.3.4

- Add `kept::read_unverified_generation`, which reads a kept list and its signature without checking them, for a program that has checked the same bytes before.

## 0.3.3

- Released versions of Alfonso are accepted from 0.2.1 on, the first public one. 0.2.0 was the number of the test builds.

## 0.3.2

- Released versions of Alfonso from 0.2.0 on are accepted, on every system. The new constant `RELEASE_FLOOR` holds that version for all of them, and `linux::LINUX_RELEASE_FLOOR` is the same value. Before, the Linux floor accepted no release at all.
- Add `meets_release_floor` and `RESERVED_RELEASE_FLOOR`, the floor that accepts nothing.
- Built with subc-os 0.1.83.

## 0.3.1

- Add `ReleaseIndex::admits(component, version)`: whether this list still allows a version of a component, by its listed version and its lowest allowed one.
- Add `kept::prune_generations_keeping`, which also keeps the generations with the given pair digests, for example the list that a downloaded but not yet installed program came from.

## 0.3.0

- Decode each component's named data formats (`formats`, kept raw so a malformed map refuses only its component) and its `repository` from the signed index.
- `IndexComponent` is now non-exhaustive, so future fields don't break callers. Build one by deserializing, not with a struct literal.

## 0.2.0

- Read and stage a release index and its detached signature on Linux, macOS
  and Windows. Limit read sizes, validate names and member types, and report
  temporary I/O errors separately from invalid data. On Windows, the current
  index pointer can be a regular file or a legacy symlink.
- Add `IndexComponent.min_version`; the index may omit it but cannot set it
  to null. Expose the host's release target label through `current_target`.
- Add `pair_digest`, which returns one domain-separated SHA-256 over the exact
  bytes of the index and its detached signature.
- Publish the kept release index with an atomic pointer swap on Unix and
  Windows, flushing staged data before publication.
- Prune by verified generation time and installed executable digests after
  commit. Without an installed inventory, or when any generation can't be read
  for a transient reason, leave all generations in place.

## 0.1.0

- Define the signed release index schema, including the optional executable
  digest, and verify it against the compiled Ed25519 key.
- Share Linux desktop app paths, the release floor, and generation-based
  storage for the kept index and signature.
