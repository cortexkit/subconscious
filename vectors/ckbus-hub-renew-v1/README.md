# `ckbus.hub_renew` v1 samples

These are JSON message bodies, without frame headers. Each file ends with a newline for display; the bus sends compact JSON without that newline. `request.json` uses a fixed test hub pin. The new pin is different.

`reply-renewing.json` acknowledges a saved request. `reply-renewed.json` is the answer to a retry of the same key once the new id is known.

The `.error.json` files cover all refusal codes. Read `code`, not `message`. `not_ready` and `hub_renewing` include a retry delay in milliseconds. `hub_changed` includes the current pin.

The ck-bus test `requested_renewal_matches_wire_vectors` compares these files to the handler's replies. From this directory, check the hashes with `shasum -a 256 -c SHA256SUMS`.
