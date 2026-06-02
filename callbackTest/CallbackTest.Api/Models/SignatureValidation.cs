namespace CallbackTest.Api.Models;

public sealed class SignatureValidation
{
    public bool Required { get; init; }

    public bool Present { get; init; }

    public bool Valid { get; init; }

    public long? Timestamp { get; init; }

    public string? Error { get; init; }

    public static SignatureValidation NotRequired(bool present)
    {
        return new SignatureValidation
        {
            Required = false,
            Present = present,
            Valid = true
        };
    }

    public static SignatureValidation Accepted(long timestamp)
    {
        return new SignatureValidation
        {
            Required = true,
            Present = true,
            Valid = true,
            Timestamp = timestamp
        };
    }

    public static SignatureValidation Rejected(bool present, string error, long? timestamp = null)
    {
        return new SignatureValidation
        {
            Required = true,
            Present = present,
            Valid = false,
            Timestamp = timestamp,
            Error = error
        };
    }
}
