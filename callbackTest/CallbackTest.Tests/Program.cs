using System.Net;
using System.Net.Http.Json;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using CallbackTest.Api;

var tests = new (string Name, Func<Task> Run)[]
{
    ("accepts signed callback and returns parsed push result", AcceptsSignedCallback),
    ("rejects invalid signature", RejectsInvalidSignature),
    ("rejects invalid payload", RejectsInvalidPayload),
    ("stores latest callback", StoresLatestCallback)
};

var failed = 0;
foreach (var test in tests)
{
    try
    {
        await test.Run();
        Console.WriteLine($"PASS {test.Name}");
    }
    catch (Exception ex)
    {
        failed++;
        Console.WriteLine($"FAIL {test.Name}");
        Console.WriteLine(ex);
    }
}

if (failed > 0)
{
    Environment.Exit(1);
}

static async Task AcceptsSignedCallback()
{
    const string secret = "printdog-test-secret";
    var url = ReserveLocalUrl();
    await using var app = AppHost.Build(new[]
    {
        "--urls", url,
        "--Callback:SigningSecret", secret,
        "--Callback:SignatureToleranceSeconds", "600"
    });
    await app.StartAsync();

    using var client = CreateLocalClient(url);
    var payload = SamplePayload("job-signed", "completed");
    using var request = new HttpRequestMessage(HttpMethod.Post, "/printdog/callback")
    {
        Content = new StringContent(payload, Encoding.UTF8, "application/json")
    };
    request.Headers.Add("X-Printdog-Signature", Sign(payload, secret));

    var response = await client.SendAsync(request);
    var body = await ReadJson(response);

    AssertEqual(HttpStatusCode.OK, response.StatusCode, "status");
    AssertEqual(true, body.RootElement.GetProperty("success").GetBoolean(), "success");
    AssertEqual("received", body.RootElement.GetProperty("code").GetString(), "code");
    AssertEqual("completed", body.RootElement.GetProperty("event").GetString(), "event");
    AssertEqual("job-signed", body.RootElement.GetProperty("jobId").GetString(), "jobId");
    AssertEqual("completed", body.RootElement.GetProperty("jobStatus").GetString(), "jobStatus");
    AssertEqual(true, body.RootElement.GetProperty("signatureValid").GetBoolean(), "signatureValid");
}

static async Task RejectsInvalidSignature()
{
    const string secret = "printdog-test-secret";
    var url = ReserveLocalUrl();
    await using var app = AppHost.Build(new[]
    {
        "--urls", url,
        "--Callback:SigningSecret", secret
    });
    await app.StartAsync();

    using var client = CreateLocalClient(url);
    using var request = new HttpRequestMessage(HttpMethod.Post, "/printdog/callback")
    {
        Content = new StringContent(SamplePayload("job-bad-signature", "completed"), Encoding.UTF8, "application/json")
    };
    request.Headers.Add("X-Printdog-Signature", $"t={DateTimeOffset.UtcNow.ToUnixTimeSeconds()},v1=bad");

    var response = await client.SendAsync(request);
    var body = await ReadJson(response);

    AssertEqual(HttpStatusCode.Unauthorized, response.StatusCode, "status");
    AssertEqual(false, body.RootElement.GetProperty("success").GetBoolean(), "success");
    AssertEqual("invalid_signature", body.RootElement.GetProperty("code").GetString(), "code");
}

static async Task RejectsInvalidPayload()
{
    var url = ReserveLocalUrl();
    await using var app = AppHost.Build(new[] { "--urls", url });
    await app.StartAsync();

    using var client = CreateLocalClient(url);
    var response = await client.PostAsync(
        "/printdog/callback",
        new StringContent("{\"event\":\"completed\",\"job\":{\"status\":\"completed\"}}", Encoding.UTF8, "application/json"));
    var body = await ReadJson(response);

    AssertEqual(HttpStatusCode.BadRequest, response.StatusCode, "status");
    AssertEqual(false, body.RootElement.GetProperty("success").GetBoolean(), "success");
    AssertEqual("invalid_payload", body.RootElement.GetProperty("code").GetString(), "code");
}

static async Task StoresLatestCallback()
{
    var url = ReserveLocalUrl();
    await using var app = AppHost.Build(new[] { "--urls", url });
    await app.StartAsync();

    using var client = CreateLocalClient(url);
    var response = await client.PostAsync(
        "/printdog/callback",
        new StringContent(SamplePayload("job-latest", "failed"), Encoding.UTF8, "application/json"));
    AssertEqual(HttpStatusCode.OK, response.StatusCode, "callback status");

    var latest = await client.GetFromJsonAsync<JsonElement>("/callbacks/latest");
    AssertEqual("job-latest", latest.GetProperty("payload").GetProperty("job").GetProperty("id").GetString(), "latest job id");
    AssertEqual("failed", latest.GetProperty("payload").GetProperty("event").GetString(), "latest event");
}

static string ReserveLocalUrl()
{
    var listener = new TcpListener(IPAddress.Loopback, 0);
    listener.Start();
    var port = ((IPEndPoint)listener.LocalEndpoint).Port;
    listener.Stop();
    return $"http://127.0.0.1:{port}";
}

static HttpClient CreateLocalClient(string url)
{
    return new HttpClient(new HttpClientHandler { UseProxy = false })
    {
        BaseAddress = new Uri(url)
    };
}

static async Task<JsonDocument> ReadJson(HttpResponseMessage response)
{
    var json = await response.Content.ReadAsStringAsync();
    return JsonDocument.Parse(json);
}

static string Sign(string rawBody, string secret)
{
    var timestamp = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
    var signedPayload = $"{timestamp}.{rawBody}";
    using var hmac = new HMACSHA256(Encoding.UTF8.GetBytes(secret));
    var digest = hmac.ComputeHash(Encoding.UTF8.GetBytes(signedPayload));
    return $"t={timestamp},v1={Convert.ToHexString(digest).ToLowerInvariant()}";
}

static string SamplePayload(string jobId, string status)
{
    var payload = new Dictionary<string, object?>
    {
        ["event"] = status,
        ["job"] = new Dictionary<string, object?>
        {
            ["id"] = jobId,
            ["name"] = "sample-print",
            ["printer"] = "default",
            ["status"] = status,
            ["original_filename"] = "callback-test.pdf",
            ["file_path"] = $"D:/printdog/data/files/jobs/{jobId}/document.pdf",
            ["metadata_path"] = $"D:/printdog/data/files/jobs/{jobId}/metadata.json",
            ["content_type"] = "application/pdf",
            ["size_bytes"] = 256,
            ["idempotency_key"] = null,
            ["webhook_url"] = "http://127.0.0.1:5000/printdog/callback",
            ["attempts"] = 1,
            ["max_attempts"] = 3,
            ["last_error"] = null,
            ["created_at"] = "2026-06-01T00:00:00Z",
            ["updated_at"] = "2026-06-01T00:00:01Z",
            ["queued_at"] = "2026-06-01T00:00:00Z",
            ["started_at"] = "2026-06-01T00:00:01Z",
            ["completed_at"] = "2026-06-01T00:00:02Z",
            ["canceled_at"] = null,
            ["storage_mode"] = "internal",
            ["output_path"] = null,
            ["output_filename"] = null,
            ["output_sha256"] = null,
            ["previous_output_exists"] = null,
            ["previous_output_size_bytes"] = null,
            ["previous_output_sha256"] = null,
            ["previous_output_modified_at"] = null,
            ["source_job_name"] = "sample-print",
            ["source_document_name"] = "callback-test.pdf"
        }
    };

    return JsonSerializer.Serialize(payload);
}

static void AssertEqual<T>(T expected, T actual, string name)
{
    if (!EqualityComparer<T>.Default.Equals(expected, actual))
    {
        throw new InvalidOperationException($"{name}: expected {expected}, actual {actual}");
    }
}
