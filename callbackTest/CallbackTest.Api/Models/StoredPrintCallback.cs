namespace CallbackTest.Api.Models;

public sealed class StoredPrintCallback
{
    public string Id { get; init; } = "";

    public DateTimeOffset ReceivedAt { get; init; }

    public PrintCallbackPayload Payload { get; init; } = new();

    public string RawBody { get; init; } = "";

    public SignatureValidation Signature { get; init; } = new();
}
