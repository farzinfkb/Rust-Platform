# HTTP API contract

What every endpoint built on the kits looks like to a client. The kits implement it (`kit-http`,
`kit-api`), the OpenAPI document of an app describes it per route, and `kit-tsgen` turns that document
into TypeScript types. A change here is additive, or it is a breaking release.

## Errors

Every error has a 4xx or 5xx status and this JSON body:

```json
{
  "error": {
    "code": "validation_failed",
    "message": "The submitted data is invalid.",
    "fields": {"email": ["The e-mail address is not valid."]},
    "details": {"ids": [7]}
  }
}
```

| Key | Meaning |
|---|---|
| `code` | Stable and machine-readable: branch on it. All codes of an app are the `ErrorCode` enum of its OpenAPI document; new ones may be added |
| `message` | Text for a person, in the language of `Accept-Language` (`fa`, `ar`, `en`; `fa` when none of them is asked for). Never branch on it |
| `fields` | Only for errors of single inputs: texts per field, in the same language. Problems of the whole body are under `body`, of the query string under `query` (a NUL character under its parameter), of a header under its name |
| `details` | Only where a route documents it: extra data such as the ids at fault |

Codes any app may answer with:

| Status | Code | When |
|---|---|---|
| 400 | `ambiguous_credentials` | A session cookie together with a bearer token, or more than one `Authorization` header |
| 401 | `not_authenticated` | Nobody is signed in |
| 403 | `permission_denied` | The caller lacks the permission |
| 403 | `session_required` | An API token on a route for signed-in people only |
| 403 | `csrf_failed` | `X-CSRFToken` does not match the `csrftoken` cookie |
| 403 | `account_deleted` | The account was erased |
| 404 | `not_found` | No such path or item; also an id of the wrong form |
| 405 | `method_not_allowed` | The path exists, but not with this method |
| 409, 422 | `idempotency_conflict`, `idempotency_mismatch` | See [Idempotency](#idempotency) |
| 412, 428 | `precondition_failed`, `precondition_required` | See [Concurrent edits](#concurrent-edits) |
| 413 | `payload_too_large` | The body is over the limit |
| 422 | `validation_failed` | The input is not valid; see `fields` |
| 429 | `rate_limited` | Too many requests; `Retry-After` gives the seconds to wait |
| 500 | `internal_error` | A fault of the server; the body says nothing of the cause |

## Authentication

A browser sends the `sessionid` cookie, and with every method but `GET` the header `X-CSRFToken` with
the value of the `csrftoken` cookie. Webhooks and unsubscribe links carry their own proof and need no
header. A program sends `Authorization: Bearer <token>`. A token reaches
only routes that name a permission it holds; on public routes it counts as anonymous.

## Lists

- **Pages:** `?page=` (from 1) and `?page_size=` (default 20; more than 100 is reduced to 100). The
  answer is `{"results": [...], "count": <items in the whole list>}`. A page after the last one is 404;
  page 1 of an empty list is not.
- **Cursors:** the answer also has `next_cursor`. Send it back as `?cursor=` for the next, older items;
  `null` means there are none. A cursor is opaque.

## Idempotency

A route that documents `Idempotency-Key` runs once per key: 1 to 128 visible ASCII characters. The same
key after the first request ended gives its answer again. While the first one still runs, a route either
waits for it or answers `idempotency_conflict`: try again shortly. The same key with different data is
`idempotency_mismatch`. Where the header is required, a missing one is `validation_failed`.

## Concurrent edits

A route that documents `If-Match` takes the `ETag` of the item as it was read. If the item changed
meanwhile the answer is 412 `precondition_failed`; where the header is required, a missing one is 428
`precondition_required`. A `GET` that documents `If-None-Match` answers 304 without a body when nothing
changed.

## Values

- Money is `{"amount": "<decimal string>", "currency": "<code>"}`, never a JSON number. One
  exception until the next breaking release: the amounts of `FxPaidToday` on the dashboard are plain
  numbers, `amount_h` in hundredths of a unit and `total_irr` in rials.
- CSV downloads are UTF-8 with a byte-order mark and CRLF lines. A transfer that breaks off is
  incomplete; discard it.
