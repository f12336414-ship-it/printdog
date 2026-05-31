# Print Completion Notifications

This document explains the two ways a client learns that a job has finished
printing:

1. **Pull** — poll the job by its ID and read its `status`.
2. **Push** — register an HTTP endpoint that printdog calls when a job reaches a
   terminal state.

Both mechanisms already exist in the daemon; this is integration documentation,
not a feature proposal. No client should need both — pick pull for simple
scripts and push for event-driven integrations.

---

## 1. Pull: query a job by ID

When a job is created (whether by HTTP upload or by the print driver / capture
path), printdog assigns it an `id` (e.g. `job_01H...`). The client polls:

```
GET /jobs/{id}
```

Response (`200`):

```json
{
  "job": {
    "id": "job_01H...",
    "status": "completed",
    "printer": "PrintDog",
    "original_filename": "invoice.pdf",
    "size_bytes": 20480,
    "created_at": "2026-05-31T08:00:00.000Z",
    "completed_at": "2026-05-31T08:00:03.120Z",
    "last_error": null,
    "...": "other fields omitted"
  }
}
```

### How to decide "finished"

Read `job.status`. The terminal states are:

| `status`     | Meaning                                                       |
|--------------|--------------------------------------------------------------|
| `completed`  | Printed (or captured to PDF) successfully. **Done.**         |
| `failed`     | All print attempts exhausted. **Done, unsuccessful.**       |
| `canceled`   | Canceled before/while printing. **Done, unsuccessful.**     |

Non-terminal states (`received`, `stored`, `queued`, `processing`,
`dispatching`, `printing`) mean keep polling. `needs_attention` is **not**
terminal — it signals the operator should look at the job, but the worker may
still resolve it to `completed` or `failed` later.

A simple client loop: poll `GET /jobs/{id}` on an interval (e.g. every 1–2s)
until `status` is one of `completed` / `failed` / `canceled`. Read
`completed_at` for the finish timestamp and `last_error` when `status` is
`failed`.

### Status history

To see every state transition (with timestamps and messages) instead of just
the current one:

```
GET /jobs/{id}/events
```

### Errors & auth

- Unknown ID → `404` with `{ "error": { "message": "..." } }`.
- If `security.require_auth = true`, send the token on every request as either
  `Authorization: Bearer <token>` or `x-api-key: <token>`. Missing/invalid →
  `401`.

---

## 2. Push: webhook on completion

printdog can POST to a client-supplied HTTP endpoint when a job reaches a
terminal state. The client implements an endpoint matching the contract below
and registers its URL.

### Registering the callback URL

There are two registration paths; the one that applies depends on how the job
was created.

| Job source                          | How to set the callback URL                          |
|-------------------------------------|------------------------------------------------------|
| HTTP upload (`POST /jobs`)          | Per-job: `webhook_url` multipart field               |
| HTTP from-path (`POST /jobs/from-path`) | Per-job: `webhook_url` JSON field                |
| Driver print → capture-to-PDF       | **Global** `[webhook] url` only (see note below)     |

> **Capture / driver-printed jobs cannot register a per-job URL today.** Jobs
> that arrive through the print driver's named-pipe / capture path are recorded
> with `webhook_url = None` (`src/sources/pipe/acceptor.rs`), because the
> print-ticket wire format carries no webhook field. These jobs fire the webhook
> **only if a global `[webhook] url` is configured.** If you need per-print
> callbacks on the capture path, that is a separate change to `printdog-wire`,
> the driver, and the pipe acceptor — out of scope for this document.

#### Global webhook (covers every job, including capture)

`printdog.toml`:

```toml
[webhook]
url = "https://your-host.example.com/printdog/webhook"
# signing_secret = "replace-with-a-long-random-secret"   # enables HMAC signature
timeout_secs    = 10     # per-attempt HTTP timeout
max_attempts    = 3      # total delivery attempts before giving up
poll_interval_ms = 1000  # how often the outbox worker drains pending deliveries
batch_size      = 16
```

Or via environment variables: `PRINTDOG_WEBHOOK_URL`,
`PRINTDOG_WEBHOOK_SIGNING_SECRET`.

The global URL is operator-owned and **may target an internal host**
(e.g. `http://10.0.0.5/hook`). Per-job `webhook_url` values supplied by API
clients are restricted to public hosts (loopback / private / link-local
addresses are rejected as SSRF protection).

### What the client receives

`printdog` sends:

```
POST <your callback url>
Content-Type: application/json
X-Printdog-Signature: t=1717142400,v1=<hmac-sha256-hex>   # only if signing_secret is set
```

Body:

```json
{
  "event": "completed",
  "job": { "id": "job_01H...", "status": "completed", "...": "full job object" }
}
```

`event` is the terminal status string — `completed`, `failed`, or `canceled` —
or `needs_attention`. The `job` object is the same shape returned by
`GET /jobs/{id}`.

> A single job may produce **more than one** delivery (e.g. a `needs_attention`
> notification followed by a terminal `completed`). Treat deliveries as events,
> not as a single final callback.

### Delivery semantics (what the client must tolerate)

- **At-least-once.** Retries on network error or any non-`2xx` response, with
  exponential backoff + jitter, up to `max_attempts`. The same event may arrive
  more than once → **handle idempotently** (dedupe on `job.id` + `event`).
- **Success = HTTP 2xx.** Respond `2xx` quickly; do heavy work asynchronously.
  A slow handler (beyond `timeout_secs`) counts as a failed attempt and will be
  retried.
- **Redirects are not followed** — register the final URL.
- Response bodies are read but capped (~4 KB) and used only for logging.

### Verifying the signature (recommended)

When `signing_secret` is configured, each request carries
`X-Printdog-Signature: t=<unix_seconds>,v1=<hex>`. To verify:

1. Read `t` and `v1` from the header.
2. Compute `HMAC_SHA256(signing_secret, "<t>.<raw_request_body>")` — note the
   literal `.` between the timestamp and the **raw** (unparsed) body bytes.
3. Compare the lowercase hex digest to `v1` using a constant-time comparison.
4. Optionally reject if `t` is too far from the current time (replay window).

Example (Node.js):

```js
const crypto = require("crypto");

function verify(req, rawBody, secret) {
  const header = req.headers["x-printdog-signature"] || "";
  const parts = Object.fromEntries(header.split(",").map((kv) => kv.split("=")));
  const expected = crypto
    .createHmac("sha256", secret)
    .update(`${parts.t}.${rawBody}`)
    .digest("hex");
  const a = Buffer.from(parts.v1 || "", "hex");
  const b = Buffer.from(expected, "hex");
  return a.length === b.length && crypto.timingSafeEqual(a, b);
}
```

---

## Choosing pull vs. push

- **Pull** is simplest and needs no client-side server. Good for scripts and
  one-off uploads that can wait. Costs one request per poll.
- **Push** is best for many jobs or near-real-time reaction, and is the only
  practical option for driver/capture jobs (poll only if you already hold the
  job ID). Requires the client to run a reachable HTTPS endpoint and handle
  retries/duplicates.
