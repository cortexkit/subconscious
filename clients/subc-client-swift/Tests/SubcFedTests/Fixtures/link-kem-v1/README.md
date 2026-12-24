# One recorded quantum-safe exchange

`exchange.json` holds one connection between an iPhone (the dialer) and a
computer (the acceptor), with every value by name, as hexadecimal text:

- `handshake`: the private keys of the Noise IK handshake, its two messages and
  the handshake hash `h`.
- `kem`: the computer's ML-KEM-768 key as the 64-byte seed (`dk_seed`, `d || z`)
  and in its expanded form (`dk`), the encapsulation key `ek`, the ciphertext
  `ct` and the shared secret `ss`.
- `random`: the two random values from the hellos, `r_A` and `r_D`.
- `keys`: `PRK`, `t` and the two new keys, `K_DA` (dialer to acceptor) and `K_AD`.
- `hellos`: both hellos as whole frames.
- `records`: the Noise messages behind the handshake in their order, with sender,
  key, nonce, content and ciphertext. The computer's hello is cut into two
  messages. One call and its answer follow under the new keys.

All values are test values and protect nothing.

`generate.py` makes the file without using anything of SubcFed, so that a mistake
in the library can't hide in its own samples:

```
python3 -m pip install -r requirements.txt
python3 generate.py          # writes exchange.json
python3 generate.py --check  # compares it instead
```

`LinkKEMValuesTests.swift` replays the file. Samples from another library can take
its place: replace this folder, and adapt `LinkSample` there if they name the
values differently. Its tests need no change, and the seed may be missing.
