# Contributing

Read [`docs/decisions.md`](docs/decisions.md) first: it records why things are the way they are.

## Set up

You need the Rust toolchain in `rust-toolchain.toml` (rustup installs it), PostgreSQL 18 and `ffmpeg`.

```bash
scripts/dev-db                    # create the local dev database
cargo test -p <crate>             # one crate
SKIP_CONSUMERS=1 scripts/check    # the gate CI runs
```

`scripts/dev-db` uses a local server. With Docker instead:

```bash
docker compose up -d --wait
```

## Rules

The bar for every change is [`docs/quality.md`](docs/quality.md). In short:

- **Modules are independent.** Each `mod-*` has its own crate, its own Postgres schema and
  forward-only migrations. Modules talk through IDs, the traits in `ports` and outbox events,
  never through each other's tables or types.
- **Pure logic stays pure.** It lives in a `core` module without I/O. The gate builds `kit-tsgen`,
  `kit-money` and `kit-crypto` for wasm32; no other crate is checked for it yet, so for those the rule
  is a matter of review.
- **Contract first.** Publish the port, API or event before implementing it.
- **Additive by default.** `kit-api` changes are additive only. Anything breaking is listed in
  `CHANGELOG.md` with what to change.
- **A fix comes with a test** that fails without it.
- **No brand names** in technical names (crates, schemas, tables, routes, variables). No secrets in
  git, in logs or in `Debug` output.
- **People sign commits, tools do not.** No generated trailers or signatures in commits, pull
  requests or files.
- Code that touches authentication, money or cryptography gets a second review before merge.

## License of contributions

The code is under [`AGPL-3.0-only`](LICENSE) with the attribution term in [`NOTICE`](NOTICE). By opening
a pull request you confirm that the contribution is yours to give, you license it under the same terms, and
you allow the copyright holder to license it under other terms too. Open an issue before larger work.

## Releases

All crates share one version and one tag, `vX.Y.Z`. A tag is cut only after the full gate, which
also builds and tests the projects that depend on the platform.
