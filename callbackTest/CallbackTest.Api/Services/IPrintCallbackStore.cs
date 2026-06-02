using CallbackTest.Api.Models;

namespace CallbackTest.Api.Services;

public interface IPrintCallbackStore
{
    StoredPrintCallback Add(PrintCallbackPayload payload, string rawBody, SignatureValidation signature);

    StoredPrintCallback? Latest();

    IReadOnlyList<StoredPrintCallback> List();

    void Clear();
}
