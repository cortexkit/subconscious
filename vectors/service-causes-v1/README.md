# Service causes

One refusal per cause in `ck-subc --causes`, recorded by the daemon tests.
Each file is an ERROR body. The outer code and existing detail still describe
the wire decision; `detail.causes` tells an app what to translate.

The verification backoff sample fixes the clock at `1800000000000` Unix
milliseconds. Its `until` is that time plus the existing `retry_after_ms`.
For route opening, an explicitly terminal body never has a `wait` cause.
