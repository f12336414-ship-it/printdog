using CallbackTest.Api.Models;

namespace CallbackTest.Api.Services;

public sealed class PrintCallbackParseResult
{
    public bool Succeeded { get; init; }

    public int StatusCode { get; init; }

    public string? ErrorCode { get; init; }

    public string? Message { get; init; }

    public string? RawBody { get; init; }

    public PrintCallbackPayload? Payload { get; init; }

    public SignatureValidation? Signature { get; init; }

    public static PrintCallbackParseResult Success(
        string rawBody,
        PrintCallbackPayload payload,
        SignatureValidation signature)
    {
        return new PrintCallbackParseResult
        {
            Succeeded = true,
            StatusCode = StatusCodes.Status200OK,
            RawBody = rawBody,
            Payload = payload,
            Signature = signature
        };
    }

    public static PrintCallbackParseResult Failure(int statusCode, string errorCode, string message)
    {
        return new PrintCallbackParseResult
        {
            Succeeded = false,
            StatusCode = statusCode,
            ErrorCode = errorCode,
            Message = message
        };
    }
}
