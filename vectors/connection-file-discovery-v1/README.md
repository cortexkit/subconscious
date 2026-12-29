# Connection file discovery v1

`cases.json` records the ordered candidate paths shared by `subc-transport` and
`@cortexkit/subc-client`. The paths are examples; the ordering tests do not read
connection files at those paths. Windows paths are printed with forward slashes
so Rust's path assembly can check them on Unix as well.

Each case supplies a platform, environment, and account information (not
derived from the environment). `explicitPath`, when present, represents a
caller's named path. `installedDataHome`, when present, is the data folder read
from an installed service definition. `tempDir` is the OS temporary directory
handed to Rust's candidate builder; TypeScript computes it from the supplied
environment for these cases. `paths` lists the candidates, first to last.

`discover_reachable` and `discoverConnectionFile` can pass over a refused TCP
endpoint if there is another candidate. A timeout does not prove a daemon is
gone. They check the first endpoint, not the process ID in the connection file.

Windows exception: Rust checks the ACL of the open handle, which Node and Bun
cannot do. TypeScript discovery only accepts regular files inside the user's
profile with no detected link or reparse point. Other users cannot write into
another user's profile without administrator rights by default; the client
proves the file's key in both directions. An explicit path passed to
`SubcClient.connect` retains the existing Windows behavior instead.

`SHA256SUMS` covers the samples. To check the bytes, run
`sha256sum --check SHA256SUMS` in this directory.
