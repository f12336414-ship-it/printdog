using System.Text.Json;
using System.Text.Json.Serialization;
using CallbackTest.Api.Models;
using CallbackTest.Api.Services;

namespace CallbackTest.Api;

public static class AppHost
{
    public static WebApplication Build(string[] args)
    {
        var builder = WebApplication.CreateBuilder(args);

        builder.Services.Configure<CallbackOptions>(builder.Configuration.GetSection("Callback"));
        builder.Services.AddSingleton<PrintdogCallbackParser>();
        builder.Services.AddSingleton<IPrintCallbackStore, InMemoryPrintCallbackStore>();
        builder.Services.Configure<Microsoft.AspNetCore.Http.Json.JsonOptions>(options =>
        {
            options.SerializerOptions.PropertyNamingPolicy = JsonNamingPolicy.CamelCase;
            options.SerializerOptions.DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull;
        });

        var app = builder.Build();
        MapEndpoints(app);
        return app;
    }

    private static void MapEndpoints(WebApplication app)
    {
        app.MapGet("/health", () => Results.Ok(new { status = "ok" }));

        app.MapGet("/", () => Results.Ok(new
        {
            status = "ok",
            service = "CallbackTest.Api",
            endpoints = new[]
            {
                "GET /health",
                "POST /printdog/callback",
                "GET /callbacks/latest",
                "GET /callbacks",
                "DELETE /callbacks"
            }
        }));

        app.MapPost("/printdog/callback", async (
            HttpRequest request,
            PrintdogCallbackParser parser,
            IPrintCallbackStore store,
            CancellationToken cancellationToken) =>
        {
            var parsed = await parser.ParseAsync(request, cancellationToken);
            if (!parsed.Succeeded)
            {
                return Results.Json(
                    PushResult.Failed(parsed.ErrorCode!, parsed.Message!),
                    statusCode: parsed.StatusCode);
            }

            var record = store.Add(parsed.Payload!, parsed.RawBody!, parsed.Signature!);
            return Results.Ok(PushResult.Received(record));
        });

        app.MapGet("/callbacks/latest", (IPrintCallbackStore store) =>
        {
            var latest = store.Latest();
            return latest is null ? Results.NotFound() : Results.Ok(latest);
        });

        app.MapGet("/callbacks", (IPrintCallbackStore store) => Results.Ok(store.List()));

        app.MapDelete("/callbacks", (IPrintCallbackStore store) =>
        {
            store.Clear();
            return Results.NoContent();
        });
    }
}
