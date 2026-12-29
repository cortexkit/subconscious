# Changelog

## 0.1.9

- Plan indexed array insertions, removals and replacements at byte offsets, with trailing inline comments available for reinsertion and standalone comments left in place.

## 0.1.8

- A member that is added to an object goes into the last copy where the object's key is written more than once. JSON readers keep that copy; the member went into the first one and had no effect. `jsonc_object_span` and `jsonc_member_span` follow the same rule.

## 0.1.7

- Add `jsonc_duplicate_keys` and `JsoncDuplicateKey`: finds keys written more than once in the same object by walking the existing JSONC tokens once. Each result carries the key's JSON Pointer (built from unescaped names, with `~` and `/` escaped) and the one-based line of its second occurrence in the file as written, in the order second occurrences appear. No setting values are returned.

## 0.1.6

- One byte order mark at the start of a document is skipped, and an edit keeps it. Some Windows editors write it, and the file was refused as invalid JSON although nothing wrong is visible in it.

## 0.1.5

- Edits address the last of repeated keys, the copy JSON readers keep, instead of the first.
  Removing a key written more than once is refused, because it would expose an older copy.

## 0.1.4

- Add atomic batches of JSONC edits that can rename a member or wrap the root object without losing comments.
