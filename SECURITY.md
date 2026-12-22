# Security policy

Please report vulnerabilities privately through
[GitHub security advisories](https://github.com/farzinfkb/Rust-Platform/security/advisories/new),
not in a public issue. Include the crate, the version and, if you can, a failing test.

Fixes go into the latest release only. Security fixes are marked as such in
[`CHANGELOG.md`](CHANGELOG.md).

## What the code promises

- Secrets are compared in constant time and never appear in `Debug` output, logs or errors.
- Secrets at rest are sealed with ChaCha20-Poly1305, with associated data naming the row.
- Passwords are hashed with Argon2id; sessions and API tokens are stored only as hashes.
- `unsafe` code is forbidden in the whole workspace.
- Dependencies are checked against the RustSec database in CI (`deny.toml` lists every accepted
  advisory with its reason).
