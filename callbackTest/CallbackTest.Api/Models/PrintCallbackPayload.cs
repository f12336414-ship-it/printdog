using System.Text.Json;
using System.Text.Json.Serialization;

namespace CallbackTest.Api.Models;

public sealed class PrintCallbackPayload
{
    [JsonPropertyName("event")]
    public string Event { get; set; } = "";

    [JsonPropertyName("job")]
    public PrintJob Job { get; set; } = new();
}

public sealed class PrintJob
{
    [JsonPropertyName("id")]
    public string Id { get; set; } = "";

    [JsonPropertyName("name")]
    public string? Name { get; set; }

    [JsonPropertyName("printer")]
    public string? Printer { get; set; }

    [JsonPropertyName("status")]
    public string Status { get; set; } = "";

    [JsonPropertyName("original_filename")]
    public string? OriginalFilename { get; set; }

    [JsonPropertyName("file_path")]
    public string? FilePath { get; set; }

    [JsonPropertyName("metadata_path")]
    public string? MetadataPath { get; set; }

    [JsonPropertyName("content_type")]
    public string? ContentType { get; set; }

    [JsonPropertyName("size_bytes")]
    public long? SizeBytes { get; set; }

    [JsonPropertyName("idempotency_key")]
    public string? IdempotencyKey { get; set; }

    [JsonPropertyName("webhook_url")]
    public string? WebhookUrl { get; set; }

    [JsonPropertyName("attempts")]
    public long? Attempts { get; set; }

    [JsonPropertyName("max_attempts")]
    public long? MaxAttempts { get; set; }

    [JsonPropertyName("last_error")]
    public string? LastError { get; set; }

    [JsonPropertyName("created_at")]
    public DateTimeOffset? CreatedAt { get; set; }

    [JsonPropertyName("updated_at")]
    public DateTimeOffset? UpdatedAt { get; set; }

    [JsonPropertyName("queued_at")]
    public DateTimeOffset? QueuedAt { get; set; }

    [JsonPropertyName("started_at")]
    public DateTimeOffset? StartedAt { get; set; }

    [JsonPropertyName("completed_at")]
    public DateTimeOffset? CompletedAt { get; set; }

    [JsonPropertyName("canceled_at")]
    public DateTimeOffset? CanceledAt { get; set; }

    [JsonPropertyName("storage_mode")]
    public string? StorageMode { get; set; }

    [JsonPropertyName("output_path")]
    public string? OutputPath { get; set; }

    [JsonPropertyName("output_filename")]
    public string? OutputFilename { get; set; }

    [JsonPropertyName("output_sha256")]
    public string? OutputSha256 { get; set; }

    [JsonPropertyName("previous_output_exists")]
    public bool? PreviousOutputExists { get; set; }

    [JsonPropertyName("previous_output_size_bytes")]
    public long? PreviousOutputSizeBytes { get; set; }

    [JsonPropertyName("previous_output_sha256")]
    public string? PreviousOutputSha256 { get; set; }

    [JsonPropertyName("previous_output_modified_at")]
    public string? PreviousOutputModifiedAt { get; set; }

    [JsonPropertyName("source_job_name")]
    public string? SourceJobName { get; set; }

    [JsonPropertyName("source_document_name")]
    public string? SourceDocumentName { get; set; }

    [JsonExtensionData]
    public Dictionary<string, JsonElement>? Extra { get; set; }
}
