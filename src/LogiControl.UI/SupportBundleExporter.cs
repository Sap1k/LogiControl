// SPDX-License-Identifier: GPL-3.0-or-later

using System.IO.Compression;
using System.IO;
using System.Text.Json;
using LogiControl.Protocol;

namespace LogiControl.UI;

public static class SupportBundleExporter
{
    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        WriteIndented = true,
    };

    public static void Export(string path, DiagnosticSnapshot snapshot, bool includePrivateDetails)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(path);
        ArgumentNullException.ThrowIfNull(snapshot);
        DiagnosticSnapshot output = includePrivateDetails ? snapshot : Redact(snapshot);
        using var archive = ZipFile.Open(path, ZipArchiveMode.Create);
        WriteJson(archive, "diagnostics.json", output);
        WriteJson(archive, "telemetry.json", output.Telemetry);
        WriteJson(archive, "events.json", output.RecentEvents);
        WriteJson(archive, "manifest.json", new
        {
            schemaVersion = 1,
            createdAt = DateTimeOffset.UtcNow,
            privateDetailsIncluded = includePrivateDetails,
            entries = new[] { "diagnostics.json", "telemetry.json", "events.json" },
        });
    }

    private static DiagnosticSnapshot Redact(DiagnosticSnapshot snapshot)
    {
        BrokerControlSnapshot state = snapshot.State with
        {
            ActiveExecutablePath = RedactPath(snapshot.State.ActiveExecutablePath),
            ActiveApplicationName = PrivacyRedactor.Text(snapshot.State.ActiveApplicationName),
            ActiveProfileName = PrivacyRedactor.Text(snapshot.State.ActiveProfileName),
            Wheels = snapshot.State.Wheels.Select(wheel => wheel with
            {
                ConfigurationId = Guid.Empty,
                DevicePath = "[redacted device path]",
                DriverInfPath = RedactPath(wheel.DriverInfPath),
            }).ToArray(),
        };
        DiagnosticEntry[] events = snapshot.RecentEvents.Select(entry => entry with
        {
            Message = PrivacyRedactor.Text(entry.Message),
        }).ToArray();
        return snapshot with { State = state, RecentEvents = events };
    }

    private static string? RedactPath(string? path) => string.IsNullOrWhiteSpace(path)
        ? path
        : $"[redacted]\\{Path.GetFileName(path)}";

    private static void WriteJson<T>(ZipArchive archive, string name, T value)
    {
        ZipArchiveEntry entry = archive.CreateEntry(name, CompressionLevel.SmallestSize);
        using Stream stream = entry.Open();
        JsonSerializer.Serialize(stream, value, JsonOptions);
    }
}
