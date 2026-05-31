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

### What the client receives — request parameters

`printdog` makes a single `POST` to the registered URL.

**Request line**

```
POST <your callback url>  HTTP/1.1
```

**Headers**

| Header | Always present | Notes |
|---|---|---|
| `Content-Type` | yes | `application/json`; body is UTF-8 JSON. |
| `X-Printdog-Signature` | only if `signing_secret` is set | `t=<unix_seconds>,v1=<hmac-sha256-hex>`. The signed message is the string `"<t>.<raw_request_body>"` (timestamp + literal `.` + the **unparsed** body). |

**Top-level body fields**

| Field | Type | Notes |
|---|---|---|
| `event` | string | Event type — see table below. |
| `job` | object | The job object, identical in shape to `GET /jobs/{id}`. |

**`event` values**

| `event` | Meaning |
|---|---|
| `completed` | Printed / capture PDF generated. |
| `failed` | All attempts exhausted; see `job.last_error`. |
| `canceled` | Job was canceled. |
| `needs_attention` | Needs operator attention — **not terminal**; a later `completed`/`failed` may still arrive. |

**`job` — core fields**

| Field | Type | Nullable | Notes |
|---|---|---|---|
| `id` | string | no | Job ID (one half of the idempotency key). |
| `name` | string | yes | Job name. |
| `printer` | string | no | Printer / queue name. |
| `status` | string | no | Same as `event` (completed/failed/canceled/needs_attention). |
| `original_filename` | string | yes | Original upload filename (API jobs). |
| `content_type` | string | yes | MIME type, e.g. `application/pdf`. |
| `size_bytes` | number | no | Byte size. |
| `idempotency_key` | string | yes | Idempotency key supplied at creation. |
| `webhook_url` | string | yes | Per-job callback URL (`null` for driver/capture jobs). |
| `attempts` | number | no | Print attempts so far. |
| `max_attempts` | number | no | Max print attempts. |
| `last_error` | string | yes | Failure reason; set when `status=failed`. |
| `created_at` | string | no | RFC3339, e.g. `2026-05-31T08:00:03.120Z`. |
| `updated_at` | string | no | RFC3339. |
| `queued_at` | string | yes | RFC3339. |
| `started_at` | string | yes | RFC3339. |
| `completed_at` | string | yes | RFC3339 (written on `completed`). |
| `canceled_at` | string | yes | RFC3339. |
| `storage_mode` | string | no | `internal` (daemon storage) or `capture_pdf_dir` (capture direct-write). |

**`job` — capture-mode fields** (present when `storage_mode = capture_pdf_dir`, else `null`)

| Field | Type | Notes |
|---|---|---|
| `output_path` | string | Absolute path of the generated PDF. |
| `output_filename` | string | Generated PDF filename. |
| `output_sha256` | string | SHA256 of the generated PDF. |
| `previous_output_exists` | bool | Whether the destination existed before a same-name overwrite. |
| `previous_output_size_bytes` | number | Size of the overwritten file. |
| `previous_output_sha256` | string | SHA256 of the overwritten file. |
| `previous_output_modified_at` | string | Mtime of the overwritten file. |
| `source_job_name` | string | Job name from the print ticket. |
| `source_document_name` | string | Document name from the print ticket, e.g. `1111.txt - 记事本`. |

`job` also carries `file_path` / `metadata_path` (internal storage paths) for
troubleshooting; clients normally don't need them.

**Full body example** (a capture-mode job that printed successfully)

```json
{
  "event": "completed",
  "job": {
    "id": "job_01HXYZ8K9P2QABCDEF",
    "name": "1111.txt",
    "printer": "PrintDog",
    "status": "completed",
    "original_filename": null,
    "content_type": "application/pdf",
    "size_bytes": 20480,
    "idempotency_key": null,
    "webhook_url": null,
    "attempts": 1,
    "max_attempts": 3,
    "last_error": null,
    "created_at": "2026-05-31T08:00:03.000Z",
    "updated_at": "2026-05-31T08:00:03.120Z",
    "queued_at": null,
    "started_at": null,
    "completed_at": "2026-05-31T08:00:03.120Z",
    "canceled_at": null,
    "storage_mode": "capture_pdf_dir",
    "output_path": "D:/PrintDogOut/1111.pdf",
    "output_filename": "1111.pdf",
    "output_sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
    "source_document_name": "1111.txt - 记事本"
  }
}
```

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
   Do **not** re-serialize the parsed JSON; sign the original bytes.
3. Compare the lowercase hex digest to `v1` using a constant-time comparison.
4. Optionally reject if `t` is too far from the current time (replay window).

### Client endpoint examples

Each example: ① verifies `X-Printdog-Signature` over the **raw body**, ② parses
`event` + `job`, ③ persists idempotently on `job.id + event`, ④ returns `2xx`.
Replace `your-signing-secret` with the configured `signing_secret`.

**C# (ASP.NET Core minimal API)**

```csharp
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

app.MapPost("/printdog/callback", async (HttpRequest req) =>
{
    using var reader = new StreamReader(req.Body);
    string rawBody = await reader.ReadToEndAsync();          // raw body for signature

    string? sig = req.Headers["X-Printdog-Signature"];
    if (!string.IsNullOrEmpty(sig) && !VerifySignature(sig, rawBody, "your-signing-secret"))
        return Results.Unauthorized();

    using var doc = JsonDocument.Parse(rawBody);
    var root = doc.RootElement;
    string evt = root.GetProperty("event").GetString()!;
    var job = root.GetProperty("job");
    await SavePrintResult(job.GetProperty("id").GetString()!, evt,
                          job.GetProperty("status").GetString()!);   // idempotent
    return Results.NoContent();
});

static bool VerifySignature(string header, string body, string secret)
{
    var parts = header.Split(',').Select(p => p.Split('=', 2))
        .ToDictionary(p => p[0], p => p[1]);                 // t=...,v1=<hex>
    byte[] expected = new HMACSHA256(Encoding.UTF8.GetBytes(secret))
        .ComputeHash(Encoding.UTF8.GetBytes($"{parts["t"]}.{body}"));
    return CryptographicOperations.FixedTimeEquals(expected, Convert.FromHexString(parts["v1"]));
}
```

**Java (Spring Boot)**

```java
@PostMapping(value = "/printdog/callback", consumes = "application/json")
public ResponseEntity<Void> callback(
        @RequestHeader(value = "X-Printdog-Signature", required = false) String sig,
        @RequestBody String rawBody) throws Exception {       // raw body
    if (sig != null && !verify(sig, rawBody)) return ResponseEntity.status(401).build();

    JsonNode root = new ObjectMapper().readTree(rawBody);
    JsonNode job = root.get("job");
    savePrintResult(job.get("id").asText(), root.get("event").asText(), job.get("status").asText());
    return ResponseEntity.noContent().build();                // 204
}

private boolean verify(String header, String body) throws Exception {
    Map<String, String> p = new HashMap<>();
    for (String kv : header.split(",")) { String[] x = kv.split("=", 2); p.put(x[0], x[1]); }
    Mac mac = Mac.getInstance("HmacSHA256");
    mac.init(new SecretKeySpec("your-signing-secret".getBytes(StandardCharsets.UTF_8), "HmacSHA256"));
    byte[] expected = mac.doFinal((p.get("t") + "." + body).getBytes(StandardCharsets.UTF_8));
    return MessageDigest.isEqual(expected, HexFormat.of().parseHex(p.get("v1")));
}
```

**Python (Flask)**

```python
import hmac, hashlib
from flask import Flask, request, abort

app = Flask(__name__)
SECRET = b"your-signing-secret"

@app.post("/printdog/callback")
def callback():
    raw = request.get_data()                       # raw bytes for signature
    sig = request.headers.get("X-Printdog-Signature")
    if sig and not verify(sig, raw):
        abort(401)
    payload = request.get_json()
    job = payload["job"]
    save_print_result(job["id"], payload["event"], job["status"])   # idempotent
    return "", 204

def verify(header: str, raw: bytes) -> bool:
    parts = dict(kv.split("=", 1) for kv in header.split(","))
    expected = hmac.new(SECRET, parts["t"].encode() + b"." + raw, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, parts["v1"])
```

**Node.js (Express)**

```js
const crypto = require("crypto");
const SECRET = "your-signing-secret";

// express.raw keeps the unparsed body needed for the signature
app.post("/printdog/callback", express.raw({ type: "application/json" }), (req, res) => {
  const raw = req.body;                            // Buffer
  const sig = req.headers["x-printdog-signature"];
  if (sig && !verify(sig, raw)) return res.sendStatus(401);

  const { event, job } = JSON.parse(raw.toString("utf8"));
  savePrintResult(job.id, event, job.status);      // idempotent
  res.sendStatus(204);
});

function verify(header, raw) {
  const p = Object.fromEntries(header.split(",").map((kv) => kv.split("=")));
  const expected = crypto.createHmac("sha256", SECRET).update(`${p.t}.`).update(raw).digest();
  const got = Buffer.from(p.v1, "hex");
  return expected.length === got.length && crypto.timingSafeEqual(expected, got);
}
```

**Rust (axum 0.7)**

```rust
use axum::{body::Bytes, http::{HeaderMap, StatusCode}, routing::post, Router};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

const SECRET: &[u8] = b"your-signing-secret";

async fn callback(headers: HeaderMap, body: Bytes) -> StatusCode {
    if let Some(sig) = headers.get("X-Printdog-Signature").and_then(|v| v.to_str().ok()) {
        if !verify(sig, &body) { return StatusCode::UNAUTHORIZED; }
    }
    let Ok(p) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    save_print_result(
        p["job"]["id"].as_str().unwrap_or_default(),
        p["event"].as_str().unwrap_or_default(),
        p["job"]["status"].as_str().unwrap_or_default(),
    ).await;                                          // idempotent
    StatusCode::NO_CONTENT
}

fn verify(header: &str, raw: &[u8]) -> bool {
    let (mut t, mut v1) = ("", "");
    for kv in header.split(',') {
        match kv.split_once('=') {
            Some(("t", x)) => t = x,
            Some(("v1", x)) => v1 = x,
            _ => {}
        }
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET).unwrap();
    mac.update(t.as_bytes());
    mac.update(b".");
    mac.update(raw);
    hex::encode(mac.finalize().into_bytes()).as_bytes().ct_eq(v1.as_bytes()).into()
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
