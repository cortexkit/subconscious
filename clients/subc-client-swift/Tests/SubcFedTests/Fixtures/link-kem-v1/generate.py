#!/usr/bin/env python3
"""Makes exchange.json: one quantum-safe exchange with every value by name.

Nothing here comes from SubcFed, so the values can show a mistake in it. ML-KEM-768
follows FIPS 203 step by step, because the pinned `cryptography` doesn't have it
and because fixed values need chosen randomness, which libraries refuse. It is
slow and leaks timing: for test values only.

Run it from any folder; `--check` compares instead of writing.
"""

import base64
import hashlib
import hmac
import json
import pathlib
import struct
import sys

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric.x25519 import X25519PrivateKey, X25519PublicKey
from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
from cryptography.hazmat.primitives.kdf.hkdf import HKDFExpand

HERE = pathlib.Path(__file__).resolve().parent

# --- ML-KEM-768 (FIPS 203) -------------------------------------------------

Q, K, DU, DV = 3329, 3, 10, 4


def bitrev7(value):
    return int(format(value, "07b")[::-1], 2)


ZETA = [pow(17, bitrev7(i), Q) for i in range(128)]
GAMMA = [pow(17, 2 * bitrev7(i) + 1, Q) for i in range(128)]


def ntt(f):
    f, i, length = list(f), 1, 128
    while length >= 2:
        for start in range(0, 256, 2 * length):
            zeta, i = ZETA[i], i + 1
            for j in range(start, start + length):
                t = zeta * f[j + length] % Q
                f[j + length], f[j] = (f[j] - t) % Q, (f[j] + t) % Q
        length //= 2
    return f


def inverse_ntt(f):
    f, i, length = list(f), 127, 2
    while length <= 128:
        for start in range(0, 256, 2 * length):
            zeta, i = ZETA[i], i - 1
            for j in range(start, start + length):
                t = f[j]
                f[j] = (t + f[j + length]) % Q
                f[j + length] = zeta * (f[j + length] - t) % Q
        length *= 2
    return [x * 3303 % Q for x in f]


def multiply(f, g):
    h = [0] * 256
    for i in range(128):
        a0, a1, b0, b1 = f[2 * i], f[2 * i + 1], g[2 * i], g[2 * i + 1]
        h[2 * i] = (a0 * b0 + a1 * b1 * GAMMA[i]) % Q
        h[2 * i + 1] = (a0 * b1 + a1 * b0) % Q
    return h


def add(*polynomials):
    return [sum(values) % Q for values in zip(*polynomials)]


def dot(row, column):
    return add(*(multiply(f, g) for f, g in zip(row, column)))


def encode_bits(values, width):
    bits = sum(value << (width * i) for i, value in enumerate(values))
    return bits.to_bytes(32 * width, "little")


def decode_bits(data, width):
    bits = int.from_bytes(data, "little")
    return [(bits >> (width * i)) & ((1 << width) - 1) for i in range(256)]


def compress(values, width):
    return [((value << (width + 1)) + Q) // (2 * Q) % (1 << width) for value in values]


def decompress(values, width):
    return [(value * Q * 2 + (1 << width)) >> (width + 1) for value in values]


def sample_ntt(seed):
    stream, out, position = hashlib.shake_128(seed).digest(3 * 1024), [], 0
    while len(out) < 256:
        a, b, c = stream[position : position + 3]
        position += 3
        for value in (a + 256 * (b % 16), b // 16 + 16 * c):
            if value < Q and len(out) < 256:
                out.append(value)
    return out


def noise_polynomial(seed, index):
    bits = int.from_bytes(hashlib.shake_256(seed + bytes([index])).digest(128), "little")
    pairs = [((bits >> i) & 1) + ((bits >> (i + 1)) & 1) for i in range(0, 1024, 2)]
    return [(pairs[2 * i] - pairs[2 * i + 1]) % Q for i in range(256)]


def matrix(rho):
    return [[sample_ntt(rho + bytes([j, i])) for j in range(K)] for i in range(K)]


def kem_keys(seed):
    d, z = seed[:32], seed[32:]
    expanded = hashlib.sha3_512(d + bytes([K])).digest()
    rho, sigma = expanded[:32], expanded[32:]
    a = matrix(rho)
    s = [ntt(noise_polynomial(sigma, i)) for i in range(K)]
    e = [ntt(noise_polynomial(sigma, K + i)) for i in range(K)]
    t = [add(dot(a[i], s), e[i]) for i in range(K)]
    ek = b"".join(encode_bits(f, 12) for f in t) + rho
    return ek, b"".join(encode_bits(f, 12) for f in s) + ek + hashlib.sha3_256(ek).digest() + z


def encrypt(ek, message, randomness):
    t = [decode_bits(ek[384 * i : 384 * (i + 1)], 12) for i in range(K)]
    a = matrix(ek[384 * K :])
    y = [ntt(noise_polynomial(randomness, i)) for i in range(K)]
    e1 = [noise_polynomial(randomness, K + i) for i in range(K)]
    e2 = noise_polynomial(randomness, 2 * K)
    u = [add(inverse_ntt(dot([a[j][i] for j in range(K)], y)), e1[i]) for i in range(K)]
    v = add(inverse_ntt(dot(t, y)), e2, decompress(decode_bits(message, 1), 1))
    return b"".join(encode_bits(compress(f, DU), DU) for f in u) + encode_bits(compress(v, DV), DV)


def encapsulate(ek, message):
    mixed = hashlib.sha3_512(message + hashlib.sha3_256(ek).digest()).digest()
    return encrypt(ek, message, mixed[32:]), mixed[:32]


def decapsulate(dk, ct):
    s = [decode_bits(dk[384 * i : 384 * (i + 1)], 12) for i in range(K)]
    ek, h, z = dk[384 * K : 768 * K + 32], dk[768 * K + 32 : 768 * K + 64], dk[768 * K + 64 :]
    u = [decompress(decode_bits(ct[32 * DU * i : 32 * DU * (i + 1)], DU), DU) for i in range(K)]
    v = decompress(decode_bits(ct[32 * DU * K :], DV), DV)
    masked = inverse_ntt(dot(s, [ntt(f) for f in u]))
    message = encode_bits(compress([(x - y) % Q for x, y in zip(v, masked)], 1), 1)
    mixed = hashlib.sha3_512(message + h).digest()
    if encrypt(ek, message, mixed[32:]) != ct:
        return hashlib.shake_256(z + ct).digest(32)
    return mixed[:32]


# --- Noise_IK_25519_ChaChaPoly_BLAKE2s ---------------------------------------


def seal(key, nonce, plaintext, associated=b""):
    return ChaCha20Poly1305(key).encrypt(bytes(4) + struct.pack("<Q", nonce), plaintext, associated)


def noise_hkdf(chaining_key, material):
    prk = hmac.new(chaining_key, material, hashlib.blake2s).digest()
    first = hmac.new(prk, b"\x01", hashlib.blake2s).digest()
    return first, hmac.new(prk, first + b"\x02", hashlib.blake2s).digest()


def public(private):
    return X25519PrivateKey.from_private_bytes(private).public_key().public_bytes_raw()


def shared(private, peer):
    return X25519PrivateKey.from_private_bytes(private).exchange(X25519PublicKey.from_public_bytes(peer))


class Symmetric:
    def __init__(self, responder_static):
        self.ck = self.h = hashlib.blake2s(b"Noise_IK_25519_ChaChaPoly_BLAKE2s").digest()
        self.mix_hash(b"subc-fed/1")
        self.mix_hash(responder_static)

    def mix_hash(self, data):
        self.h = hashlib.blake2s(self.h + data).digest()

    def mix_key(self, material):
        self.ck, self.key = noise_hkdf(self.ck, material)

    def encrypt(self, plaintext):
        # Every key of IK encrypts exactly one field, so the nonce is always 0.
        ciphertext = seal(self.key, 0, plaintext, self.h)
        self.mix_hash(ciphertext)
        return ciphertext


def handshake(s_i, e_i, s_r, e_r):
    state = Symmetric(public(s_r))
    state.mix_hash(public(e_i))
    state.mix_key(shared(e_i, public(s_r)))
    message_1 = public(e_i) + state.encrypt(public(s_i))
    state.mix_key(shared(s_i, public(s_r)))
    message_1 += state.encrypt(b"")
    state.mix_hash(public(e_r))
    state.mix_key(shared(e_r, public(e_i)))
    state.mix_key(shared(e_r, public(s_i)))
    message_2 = public(e_r) + state.encrypt(b"")
    return message_1, message_2, state.h, *noise_hkdf(state.ck, b"")


# --- The case ----------------------------------------------------------------


def value(name, length=32):
    """Fixed test bytes, different for every name."""
    return hashlib.shake_256(b"SubcFed link-kem-v1 test value: " + name.encode()).digest(length)


def text(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def frame(header, body=b""):
    head = json.dumps(header, sort_keys=True, separators=(",", ":")).encode()
    return struct.pack("<I", len(head)) + head + struct.pack("<I", len(body)) + body


def hello(name, incarnation, link_kem, **more):
    return frame({
        "type": "hello", "versions": [1], "features": ["mgmt-v1", "effects-v1"], "max_body_bytes": 16777216,
        "max_in_flight": 64, "keepalive_interval_ms": 15000, "incarnation": incarnation, "ledger_epoch": "epoch-1",
        "device_name": name, "link_kem": link_kem, **more,
    })


def build():
    s_i, e_i, s_r, e_r = (value(name) for name in (
        "initiator static", "initiator ephemeral", "responder static", "responder ephemeral"))
    message_1, message_2, h, noise_da, noise_ad = handshake(s_i, e_i, s_r, e_r)

    seed = value("ML-KEM seed", 64)
    ek, dk = kem_keys(seed)
    ct, ss = encapsulate(ek, value("ML-KEM message"))
    assert decapsulate(dk, ct) == ss and (len(ek), len(dk), len(ct)) == (1184, 2400, 1088)
    r_a, r_d = value("r_A"), value("r_D")

    prk = hmac.new(h, ss + r_a + r_d, hashlib.sha256).digest()
    t = hashlib.sha256(ek + ct).digest()
    k_da, k_ad = (HKDFExpand(hashes.SHA256(), 32, label + t).derive(prk) for label in (
        b"ck-link-pq-v1 dialer to acceptor", b"ck-link-pq-v1 acceptor to dialer"))

    acceptor_hello = hello("Example computer", "11111111-1111-4111-8111-111111111111", {"ek": text(ek), "r": text(r_a)})
    dialer_hello = hello("Example phone", "22222222-2222-4222-8222-222222222222", {"ct": text(ct), "r": text(r_d)},
                         connection_attempt_id="0123456789abcdef0123456789abcdef")
    effect = {"incarnation": "22222222-2222-4222-8222-222222222222", "seq": 1}
    call = frame({"type": "call", "effect": effect, "module": "example", "surface": "management", "mutating": False,
                  "deadline_ms": 60000}, b'{"method":"read","params":{}}')
    reply = frame({"type": "call_frame", "effect": effect, "k": "response", "binary": False, "last": True}, b'{"ok":true}')

    records = []
    counters = {"acceptor": 0, "dialer": 0}
    for sender, key_name, key, plaintext in [
        # The acceptor's hello goes in two Noise messages, so that a reader has to put it together.
        ("acceptor", "noise", noise_ad, acceptor_hello[:700]),
        ("acceptor", "noise", noise_ad, acceptor_hello[700:]),
        ("dialer", "noise", noise_da, dialer_hello),
        ("dialer", "K_DA", k_da, call),
        ("acceptor", "K_AD", k_ad, reply),
    ]:
        nonce = counters[sender]
        counters[sender] += 1
        records.append({"from": sender, "key": key_name, "nonce": nonce, "plaintext": plaintext.hex(),
                        "ciphertext": seal(key, nonce, plaintext).hex()})

    return {
        "handshake": {
            "initiator_static_private": s_i.hex(), "initiator_ephemeral_private": e_i.hex(),
            "responder_static_private": s_r.hex(), "responder_ephemeral_private": e_r.hex(),
            "message_1": message_1.hex(), "message_2": message_2.hex(), "h": h.hex(),
        },
        "kem": {"dk_seed": seed.hex(), "dk": dk.hex(), "ek": ek.hex(), "ct": ct.hex(), "ss": ss.hex()},
        "random": {"r_A": r_a.hex(), "r_D": r_d.hex()},
        "keys": {"PRK": prk.hex(), "t": t.hex(), "K_DA": k_da.hex(), "K_AD": k_ad.hex()},
        "hellos": {"acceptor": acceptor_hello.hex(), "dialer": dialer_hello.hex()},
        "records": records,
    }


def main():
    made = json.dumps(build(), indent=1) + "\n"
    target = HERE / "exchange.json"
    if sys.argv[1:] == ["--check"]:
        if target.read_text() != made:
            sys.exit("exchange.json differs from what generate.py makes")
        print("exchange.json is current")
        return
    target.write_text(made)


if __name__ == "__main__":
    main()
