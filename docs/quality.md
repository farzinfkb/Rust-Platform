# Quality standard

Every change to this repository meets the bar below. The gate (`scripts/check`) enforces what a tool
can check; review covers the rest. A limit is never relaxed to let a change through: the change is
fixed, or the standard is changed on its own with a reason in [`decisions.md`](decisions.md).

| Area | Bar | Checked by |
|------|-----|------------|
| Safety | no `unsafe`; no `unwrap`/`expect` outside tests without a stated reason | gate (lints) |
| Warnings | none, from the compiler, Clippy or rustdoc, in any target | gate |
| Documentation | every public item says what its name does not: units, ranges, defaults, failures; no broken links | gate (`missing_docs`, rustdoc), review |
| Size | at most 800 lines of code per source file and 160 per function | gate |
| Visibility | nothing is `pub` that callers cannot reach | gate (`unreachable_pub`) |
| Tests | a fix comes with a test that fails without it; every route has a success, a refusal and a permission test | review |
| Dependencies | no known advisory, an allowed license, a known source; exceptions state why | gate / CI (`cargo deny`) |
| Security | limits on every input that costs memory or time; secrets and personal data never in logs, errors or `Debug`, so a database error is logged as `kit_db::Redacted`; checks and writes in one transaction | review |
| Performance | every query of a request path has an index and a `LIMIT`; no query in a loop over rows; no second pool connection inside a transaction; what a request pays before its handler (allocations of the kits, statements of the sign-in check) stays within the measured bound; a claim about speed comes with a number from before and after | tests for the bounds, review for the rest |
| Portability | `kit-tsgen`, `kit-money`, `kit-decimal`, `kit-crypto`, `kit-telegram`, `kit-telegram-reader`, `kit-websocket`, `kit-kv`, `kit-files`, `kit-av`, `kit-llm`, `kit-realtime`, `kit-webhook-in`, `kit-idempotency`, `kit-mcp`, `mod-tenancy`, `mod-access-keys`, `mod-conversations`, `mod-contacts`, `mod-events`, `mod-webhooks-out`, `kit-rules`, `kit-ai-agent`, `mod-ai-usage`, `mod-ai-runs`, `mod-knowledge`, `mod-triage` and `mod-ai-reply` build for wasm32 without default features and without warnings; in every other crate a `core` module has no I/O, which nothing builds for wasm32 yet | gate for the twenty-eight, review for the rest |
| Generated types | the reference output of `kit-tsgen` is valid TypeScript | gate (skipped without `tsc`), CI |
| Migrations | forward-only and registered; a file of the last release never changes | gate |
| Consumers | every configured project builds and passes on this checkout before a tag | gate (without `SKIP_CONSUMERS` and `ALLOW_MISSING_CONSUMERS`) |
| History | each commit has one purpose; people sign commits and files, tools do not | gate, review |
| Names | no brand in code; no name of a private project in any file or commit message | gate (with `PLATFORM_BRANDS` and `PLATFORM_PRIVATE_NAMES`) |

A new crate, and all changes since the last tag before the next one, are also read as a whole against this
table by somebody who did not write them. What they find is fixed before the tag, and a change that
leaves an area worse than it found it does not merge.

An exception to a lint is an `#[allow(..., reason = "...")]` on the smallest item, never on a crate
(test files aside).
