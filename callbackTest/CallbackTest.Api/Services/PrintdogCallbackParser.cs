using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using CallbackTest.Api.Models;
using Microsoft.Extensions.Options;
using Microsoft.Net.Http.Headers;

namespace CallbackTest.Api.Services;

public sealed class PrintdogCallbackParser
{
    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        PropertyNameCaseInsensitive = true
    };

    private readonly CallbackOptions _options;

    public PrintdogCallbackParser(IOptions<CallbackOptions> options)
    {
        _options = options.Value;
    }

    public async Task<PrintCallbackParseResult> ParseAsync(
        HttpRequest request,
        CancellationToken cancellationToken)
    {
        if (!IsJsonRequest(request))
        {
            return PrintCallbackParseResult.Failure(
                StatusCodes.Status415UnsupportedMediaType,
                "unsupported_media_type",
                "content type must be application/json");
        }

        string rawBody;
        using (var reader = new StreamReader(
                   request.Body,
                   Encoding.UTF8,
                   detectEncodingFromByteOrderMarks: false,
                   bufferSize: 1024,
                   leaveOpen: true))
        {
            rawBody = await reader.ReadToEndAsync();
        }

        if (string.IsNullOrWhiteSpace(rawBody))
        {
            return PrintCallbackParseResult.Failure(
                StatusCodes.Status400BadRequest,
                "empty_payload",
                "request body is empty");
        }

        PrintCallbackPayload? payload;
        try
        {
            payload = JsonSerializer.Deserialize<PrintCallbackPayload>(rawBody, JsonOptions);
        }
        catch (JsonException ex)
        {
            return PrintCallbackParseResult.Failure(
                StatusCodes.Status400BadRequest,
                "invalid_payload",
                $"request body is not valid print callback json: {ex.Message}");
        }

        var validationError = ValidatePayload(payload);
        if (validationError is not null)
        {
            return PrintCallbackParseResult.Failure(
                StatusCodes.Status400BadRequest,
                "invalid_payload",
                validationError);
        }

        var signature = ValidateSignature(
            request.Headers["X-Printdog-Signature"].FirstOrDefault(),
            rawBody);
        if (!signature.Valid)
        {
            return PrintCallbackParseResult.Failure(
                StatusCodes.Status401Unauthorized,
                "invalid_signature",
                signature.Error ?? "callback signature is invalid");
        }

        return PrintCallbackParseResult.Success(rawBody, payload!, signature);
    }

    private static bool IsJsonRequest(HttpRequest request)
    {
        if (string.IsNullOrWhiteSpace(request.ContentType))
        {
            return true;
        }

        return MediaTypeHeaderValue.TryParse(request.ContentType, out var mediaType)
               && string.Equals(mediaType.MediaType.Value, "application/json", StringComparison.OrdinalIgnoreCase);
    }

    private static string? ValidatePayload(PrintCallbackPayload? payload)
    {
        if (payload is null)
        {
            return "payload is required";
        }

        if (string.IsNullOrWhiteSpace(payload.Event))
        {
            return "event is required";
        }

        if (payload.Job is null)
        {
            return "job is required";
        }

        if (string.IsNullOrWhiteSpace(payload.Job.Id))
        {
            return "job.id is required";
        }

        if (string.IsNullOrWhiteSpace(payload.Job.Status))
        {
            return "job.status is required";
        }

        return null;
    }

    private SignatureValidation ValidateSignature(string? headerValue, string rawBody)
    {
        var hasHeader = !string.IsNullOrWhiteSpace(headerValue);
        if (!_options.RequiresSignature)
        {
            return SignatureValidation.NotRequired(hasHeader);
        }

        if (!hasHeader)
        {
            return SignatureValidation.Rejected(false, "X-Printdog-Signature header is required");
        }

        var parts = ParseSignatureHeader(headerValue!);
        if (!parts.TryGetValue("t", out var timestampText) || !parts.TryGetValue("v1", out var signatureText))
        {
            return SignatureValidation.Rejected(true, "signature header must contain t and v1");
        }

        if (!long.TryParse(timestampText, out var timestamp))
        {
            return SignatureValidation.Rejected(true, "signature timestamp is invalid");
        }

        if (_options.SignatureToleranceSeconds > 0)
        {
            var now = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
            if (Math.Abs(now - timestamp) > _options.SignatureToleranceSeconds)
            {
                return SignatureValidation.Rejected(true, "signature timestamp is outside tolerance", timestamp);
            }
        }

        var expected = ComputeSignature(_options.SigningSecret!, timestamp, rawBody);
        if (!FixedTimeEqualsHex(expected, signatureText))
        {
            return SignatureValidation.Rejected(true, "signature digest does not match", timestamp);
        }

        return SignatureValidation.Accepted(timestamp);
    }

    private static Dictionary<string, string> ParseSignatureHeader(string headerValue)
    {
        var parts = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        foreach (var segment in headerValue.Split(',', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
        {
            var pair = segment.Split('=', 2, StringSplitOptions.TrimEntries);
            if (pair.Length == 2)
            {
                parts[pair[0]] = pair[1];
            }
        }

        return parts;
    }

    private static string ComputeSignature(string secret, long timestamp, string rawBody)
    {
        var signedPayload = $"{timestamp}.{rawBody}";
        using var hmac = new HMACSHA256(Encoding.UTF8.GetBytes(secret));
        var digest = hmac.ComputeHash(Encoding.UTF8.GetBytes(signedPayload));
        return Convert.ToHexString(digest).ToLowerInvariant();
    }

    private static bool FixedTimeEqualsHex(string expectedHex, string actualHex)
    {
        try
        {
            var expected = Convert.FromHexString(expectedHex);
            var actual = Convert.FromHexString(actualHex);
            return CryptographicOperations.FixedTimeEquals(expected, actual);
        }
        catch (FormatException)
        {
            return false;
        }
    }
}
