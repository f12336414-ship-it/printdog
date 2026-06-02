using CallbackTest.Api.Models;

namespace CallbackTest.Api.Services;

public sealed class InMemoryPrintCallbackStore : IPrintCallbackStore
{
    private const int MaxRecords = 100;
    private readonly object _gate = new();
    private readonly List<StoredPrintCallback> _records = new();

    public StoredPrintCallback Add(PrintCallbackPayload payload, string rawBody, SignatureValidation signature)
    {
        var record = new StoredPrintCallback
        {
            Id = Guid.NewGuid().ToString("N"),
            ReceivedAt = DateTimeOffset.UtcNow,
            Payload = payload,
            RawBody = rawBody,
            Signature = signature
        };

        lock (_gate)
        {
            _records.Add(record);
            if (_records.Count > MaxRecords)
            {
                _records.RemoveRange(0, _records.Count - MaxRecords);
            }
        }

        return record;
    }

    public StoredPrintCallback? Latest()
    {
        lock (_gate)
        {
            return _records.Count == 0 ? null : _records[^1];
        }
    }

    public IReadOnlyList<StoredPrintCallback> List()
    {
        lock (_gate)
        {
            return _records.ToArray();
        }
    }

    public void Clear()
    {
        lock (_gate)
        {
            _records.Clear();
        }
    }
}
