# Computer-pair device-approval vectors v1

These files pin the bytes for adding a computer with one sign-in and one
approval: one enrollment carrying the vault's machine Ed25519 key and
Connected Devices' X25519 and Ed25519 keys, approved under one 12-digit code.
They are byte-for-byte copies of the account service's published pair
transcript vectors, version `v1`, except `pair-proofs.json`, which is the
version `v3` copy: v3 changed only the computer name inside the signed metadata
to an invented one, so its metadata hash, transcripts and proofs differ.
`SHA256SUMS` lists the four data files and must match. There is no local
generator.

The family letters are the device-approval contract's transcript families:
F fingerprints and codes, Q registration proofs, A approve and cancel, P
possession challenges.

| File | Family | What it pins |
|---|---|---|
| `pair-fingerprint.json` | F | The `pair` fingerprint line (machine key, then X25519, then Ed25519), its digest and code, and refused key sets |
| `pair-proofs.json` | Q | The three registration proofs over one body, the metadata canonical JSON and hash, and refusals |
| `pair-actions.json` | A | Approve and cancel with `target_roster: pair` for a computer, a machine key and a phone (P-256) actor, and a refused predecessor |
| `pair-possession.json` | P | Collect, refresh and withdraw for each half over the pair fingerprint, and a crossed-key refusal |

All private keys and seeds in this directory are **public test-only keys**.
They protect nothing. The Swift tests read the F and A files. Pair views and
challenge replies recorded from the account service's real routes are in
`../device-approval-pair-v2`.
