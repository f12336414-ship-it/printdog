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

These show how a vendor **builds the callback endpoint and parses the incoming
parameters into a typed model, then dispatches on `event`** — `completed` reads
`output_path` / `output_sha256`, `failed` reads `last_error`. Signature checking
is shown as a single `verify(...)` call; its implementation is in *Verifying the
signature* above. Persist idempotently on `job.id + event`, then return `2xx`.

**C# (ASP.NET Core minimal API)**

```csharp
using System.Text.Json;
using System.Text.Json.Serialization;

// 1) Model the payload (JSON is snake_case; map it with attributes)
record Notification(
    [property: JsonPropertyName("event")] string Event,
    [property: JsonPropertyName("job")]   JobInfo Job);

record JobInfo(
    [property: JsonPropertyName("id")]                    string Id,
    [property: JsonPropertyName("printer")]              string Printer,
    [property: JsonPropertyName("status")]               string Status,
    [property: JsonPropertyName("completed_at")]         string? CompletedAt,
    [property: JsonPropertyName("last_error")]           string? LastError,
    [property: JsonPropertyName("output_path")]          string? OutputPath,
    [property: JsonPropertyName("output_sha256")]        string? OutputSha256,
    [property: JsonPropertyName("source_document_name")] string? SourceDocumentName);

app.MapPost("/printdog/callback", async (HttpRequest req) =>
{
    using var reader = new StreamReader(req.Body);
    string rawBody = await reader.ReadToEndAsync();

    string? sig = req.Headers["X-Printdog-Signature"];     // 2) verify (see above)
    if (!string.IsNullOrEmpty(sig) && !Verify(sig, rawBody))
        return Results.Unauthorized();

    var n = JsonSerializer.Deserialize<Notification>(rawBody)!;   // 3) parse
    JobInfo job = n.Job;

    switch (n.Event)                                       // 4) dispatch on event
    {
        case "completed": await OnPrinted(job.Id, job.Printer, job.OutputPath, job.OutputSha256); break;
        case "failed":    await OnFailed(job.Id, job.LastError); break;
        case "canceled":  await OnCanceled(job.Id); break;
        case "needs_attention": await OnNeedsAttention(job.Id, job.LastError); break;
    }
    return Results.NoContent();                            // 5) idempotent on Id+Event
});
```

**Java (Spring Boot)**

```java
import com.fasterxml.jackson.annotation.*;
import com.fasterxml.jackson.databind.*;

// 1) Model the payload; ignore fields you don't use
@JsonIgnoreProperties(ignoreUnknown = true)
record JobInfo(String id, String printer, String status,
               @JsonProperty("completed_at") String completedAt,
               @JsonProperty("last_error") String lastError,
               @JsonProperty("output_path") String outputPath,
               @JsonProperty("output_sha256") String outputSha256,
               @JsonProperty("source_document_name") String sourceDocumentName) {}

@JsonIgnoreProperties(ignoreUnknown = true)
record Notification(String event, JobInfo job) {}

@PostMapping(value = "/printdog/callback", consumes = "application/json")
public ResponseEntity<Void> callback(
        @RequestHeader(value = "X-Printdog-Signature", required = false) String sig,
        @RequestBody String rawBody) throws Exception {
    if (sig != null && !verify(sig, rawBody)) return ResponseEntity.status(401).build();  // 2) verify

    Notification n = new ObjectMapper().readValue(rawBody, Notification.class);  // 3) parse
    JobInfo job = n.job();

    switch (n.event()) {                                   // 4) dispatch on event
        case "completed" -> onPrinted(job.id(), job.printer(), job.outputPath(), job.outputSha256());
        case "failed" -> onFailed(job.id(), job.lastError());
        case "canceled" -> onCanceled(job.id());
        case "needs_attention" -> onNeedsAttention(job.id(), job.lastError());
    }
    return ResponseEntity.noContent().build();             // 5) idempotent on id+event
}
```

**Python (Flask)**

```python
from flask import Flask, request, abort

app = Flask(__name__)

@app.post("/printdog/callback")
def callback():
    raw = request.get_data()                       # raw bytes (needed by verify)
    sig = request.headers.get("X-Printdog-Signature")
    if sig and not verify(sig, raw):               # 2) verify (see above)
        abort(401)

    data = request.get_json()                      # 3) parse
    event, job = data["event"], data["job"]        # optional fields via job.get(...)

    if event == "completed":                       # 4) dispatch on event
        on_printed(job["id"], job["printer"], job.get("output_path"), job.get("output_sha256"))
    elif event == "failed":
        on_failed(job["id"], job.get("last_error"))
    elif event == "canceled":
        on_canceled(job["id"])
    elif event == "needs_attention":
        on_needs_attention(job["id"], job.get("last_error"))

    return "", 204                                 # 5) idempotent on id+event
```

**Node.js (Express)**

```js
// express.raw keeps the unparsed body needed by verify
app.post("/printdog/callback", express.raw({ type: "application/json" }), (req, res) => {
  const raw = req.body;                            // Buffer
  const sig = req.headers["x-printdog-signature"];
  if (sig && !verify(sig, raw)) return res.sendStatus(401);   // 2) verify (see above)

  const { event, job } = JSON.parse(raw.toString("utf8"));    // 3) parse

  switch (event) {                                 // 4) dispatch on event
    case "completed": onPrinted(job.id, job.printer, job.output_path, job.output_sha256); break;
    case "failed":    onFailed(job.id, job.last_error); break;
    case "canceled":  onCanceled(job.id); break;
    case "needs_attention": onNeedsAttention(job.id, job.last_error); break;
  }
  res.sendStatus(204);                             // 5) idempotent on id+event
});
```

**Rust (axum 0.7 + serde)**

```rust
use axum::{body::Bytes, http::{HeaderMap, StatusCode}, routing::post, Router};
use serde::Deserialize;

// 1) Model the payload; unlisted fields are ignored
#[derive(Deserialize)]
struct Notification { event: String, job: JobInfo }

#[derive(Deserialize)]
struct JobInfo {
    id: String,
    printer: String,
    status: String,
    #[serde(default)] completed_at: Option<String>,
    #[serde(default)] last_error: Option<String>,
    #[serde(default)] output_path: Option<String>,
    #[serde(default)] output_sha256: Option<String>,
    #[serde(default)] source_document_name: Option<String>,
}

async fn callback(headers: HeaderMap, body: Bytes) -> StatusCode {
    if let Some(sig) = headers.get("X-Printdog-Signature").and_then(|v| v.to_str().ok()) {
        if !verify(sig, &body) { return StatusCode::UNAUTHORIZED; }   // 2) verify (see above)
    }
    let Ok(n) = serde_json::from_slice::<Notification>(&body) else {  // 3) parse
        return StatusCode::BAD_REQUEST;
    };
    let job = n.job;
    match n.event.as_str() {                                          // 4) dispatch on event
        "completed" => on_printed(&job.id, &job.printer, job.output_path.as_deref(), job.output_sha256.as_deref()).await,
        "failed" => on_failed(&job.id, job.last_error.as_deref()).await,
        "canceled" => on_canceled(&job.id).await,
        "needs_attention" => on_needs_attention(&job.id, job.last_error.as_deref()).await,
        _ => {}
    }
    StatusCode::NO_CONTENT                                            // 5) idempotent on id+event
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
