# What `ck account` says while it adds a computer

`samples.json` is a copy, byte for byte, of the samples that come with the contract
of these lines, draft 6 of 31 December 2026. The owners of `ck account` wrote both.
Each member is one run of the program, a list with one entry for each line.

`earlier-work-yes.jsonl` and `earlier-work-no.jsonl` are runs of
`ck account devices accept --json` on a computer that was in another account.
The second also shows what the program says when nobody answers.

All codes, addresses and accounts in it are invented.

The unit tests of `ck_hub_setup::add_computer` let a stand-in program say each run
and look at the pages that setup draws from it. When the contract changes, copy the
new file here. A run that the tests don't know makes them fail.
