# Update consent control examples

`operations.json` shows the three Connected Devices module calls, their
replies, and representative refusals. The approval is a fixture signed with
a test key; its public key and target computer appear alongside the examples.

Regenerate from the workspace root:

```sh
WRITE_UPDATE_CONSENT_VECTORS=1 scripts/test-daemon-lib.sh -- --exact control::update_consent::tests::update_consent_vectors
(cd vectors/update-consent-v1 && sha256sum operations.json > SHA256SUMS)
```
