# CallbackTest

.NET 6 sample API for receiving PrintDog print callback pushes.

## Run

```powershell
dotnet run --project .\CallbackTest.Api\CallbackTest.Api.csproj --urls http://127.0.0.1:5005
```

Configure PrintDog with:

```toml
[webhook]
url = "http://127.0.0.1:5005/printdog/callback"
signing_secret = "printdog-test-secret"
```

Configure this API with the same secret:

```powershell
$env:Callback__SigningSecret = "printdog-test-secret"
dotnet run --project .\CallbackTest.Api\CallbackTest.Api.csproj --urls http://127.0.0.1:5005
```

## Endpoints

- `GET /health` returns API health.
- `GET /` returns a small endpoint list for browser launches.
- `POST /printdog/callback` receives callback JSON, parses the job payload, optionally validates `X-Printdog-Signature`, stores the request in memory, and returns a push result.
- `GET /callbacks/latest` returns the latest parsed callback.
- `GET /callbacks` returns the last 100 parsed callbacks.
- `DELETE /callbacks` clears the in-memory callback list.

## Test

```powershell
dotnet run --project .\CallbackTest.Tests\CallbackTest.Tests.csproj
```
