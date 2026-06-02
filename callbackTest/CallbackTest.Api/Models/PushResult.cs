namespace CallbackTest.Api.Models;

public sealed class PushResult
{
    public bool Success { get; init; }

    public string Code { get; init; } = "";

    public string Message { get; init; } = "";

    public string? CallbackId { get; init; }

    public string? Event { get; init; }

    public string? JobId { get; init; }

    public string? JobStatus { get; init; }

    public DateTimeOffset? ReceivedAt { get; init; }

    public bool? SignatureRequired { get; init; }

    public bool? SignaturePresent { get; init; }

    public bool? SignatureValid { get; init; }

    public static PushResult Received(StoredPrintCallback record)
    {
        return new PushResult
        {
            Success = true,
            Code = "received",
            Message = "print callback received",
            CallbackId = record.Id,
            Event = record.Payload.Event,
            JobId = record.Payload.Job.Id,
            JobStatus = record.Payload.Job.Status,
            ReceivedAt = record.ReceivedAt,
            SignatureRequired = record.Signature.Required,
            SignaturePresent = record.Signature.Present,
            SignatureValid = record.Signature.Valid
        };
    }

    public static PushResult Failed(string code, string message)
    {
        return new PushResult
        {
            Success = false,
            Code = code,
            Message = message
        };
    }
}
