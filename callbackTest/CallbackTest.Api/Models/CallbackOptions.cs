namespace CallbackTest.Api.Models;

public sealed class CallbackOptions
{
    public string? SigningSecret { get; set; }

    public int SignatureToleranceSeconds { get; set; } = 300;

    public bool RequiresSignature => !string.IsNullOrWhiteSpace(SigningSecret);
}
