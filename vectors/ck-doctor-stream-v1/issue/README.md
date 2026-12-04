# Issue samples

The generator freezes the clock and log-template hash key. It uses fixture manifests, logs, presence and GitHub. No issue is filed outside the fixture.

- `preview`: `ck doctor --issue --json --preview` prints one `ck.doctor.issue_preview/v1` object, not a stream handshake. It includes two public targets, each with its own report. The fake GitHub CLI emits unreadable output, reported as `unknown`.
- `preview-with-words`: `--words-stdin` reads “The module stopped after I resumed my laptop.” followed by a newline. Both target bodies include those words, and the digest is different from the one without words.
- `preview-gh-missing`, `preview-gh-signed-out`, `preview-gh-signed-in`: the GitHub CLI is not on PATH, reports no configured account, or reports an active sign-in as `example-user`, respectively. The sign-in state does not change the report digest.
- `approved`: `ck doctor --issue --json --stream --submit <digest>` with the preview digest, one approval and successful filing of each target's saved text.
- `cancelled`: stdin closes while the send-set prompt is waiting.
- `changed-snapshot`: a destination is no longer public, so ck refuses before prompting and nothing is filed.
