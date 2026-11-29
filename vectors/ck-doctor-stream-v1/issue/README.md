# Issue samples

The generator freezes the clock and log-template hash key. It uses fixture manifests, logs, presence and GitHub. No issue is filed outside the fixture.

- `preview`: `ck doctor --issue --json --preview` prints one `ck.doctor.issue_preview/v1` object, not a stream handshake. It includes two public targets, each with its own report.
- `approved`: `ck doctor --issue --json --stream --submit <digest>` with the preview digest, one approval and successful filing of each target's saved text.
- `cancelled`: stdin closes while the send-set prompt is waiting.
- `changed-snapshot`: a destination is no longer public, so ck refuses before prompting and nothing is filed.
