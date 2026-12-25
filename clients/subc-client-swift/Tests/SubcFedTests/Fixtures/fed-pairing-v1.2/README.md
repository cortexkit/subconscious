# Fed QR pairing vectors, version 1.2

`frames.json` replaces one case of the file of the same name in
[`fed-pairing-v1`](../fed-pairing-v1/README.md): `pairing_result_on_plain_ik`.
Every other case and file there still holds, and so does what it says about test
values and encodings. The case uses `plain_ik_control` of that folder's
`handshakes.json`.

What changed: on an ordinary session the accepting side's hello goes first, and
the dialing side sends its own only when it has read that one (fed-wire §6). In
this case the computer's first frame is a `pairing_result` and not a hello. The
phone therefore never sends a hello. Its first and only frame is
`bye {code:"fed_protocol_violation"}` with nonce 0. In version 1 it had sent its
hello at once, so the bye came second, with nonce 1.

`message_is_free_text` on that record means that the bye may also have a
`message`, whose text isn't part of the contract. The record therefore has no
ciphertext.

The production-comparison test is:

```sh
cargo test --locked -p cortexkit-fed-core --lib ordinary_session_pairing_frame_vectors
```

Published files never change; a change is a new version of this folder.
`SHA256SUMS` covers this README and the JSON file.
