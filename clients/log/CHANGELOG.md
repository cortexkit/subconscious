# Changelog

## Unreleased

- A number out of range in `CK_LOG_MAX_AGE_DAYS` or `CK_LOG_ALARM_SEGMENT_MB`, such as `-1` or `0`, no longer stops a plugin from starting. The logger reports the value once on stderr and uses the default.

## 0.2.3

- Publish compiled ESM and type declarations, and depend on the published `@cortexkit/store` (`^0.2.1`; the `0.2.0` on npm lacks the private-files Windows check) instead of a sibling-directory path. Node 18+ and Bun can import the packed packages.
- Parse literal quotes and plain trailing brackets in free-text messages without rejecting the line. Rendered bytes and the documented ambiguity of trailing `key=value` message text are unchanged.

## 0.2.2

- Stop credential query-value redaction at closing parentheses and brackets so wrapped URLs retain the diagnostic text that follows them.
