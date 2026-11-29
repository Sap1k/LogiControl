// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Protocol;
using System.Text.Json;
using System.Text;

namespace LogiControl.Broker;

public sealed class DiagnosticBuffer
{
    public const int Capacity = 256;
    public const int MaximumLogBytes = 1_048_576;
    public const int MaximumLogFiles = 3;

    private readonly object gate = new();
    private readonly Queue<DiagnosticEntry> entries = new(Capacity);
    private readonly string? logDirectory;

    public DiagnosticBuffer(string? logDirectory = null)
    {
        this.logDirectory = logDirectory;
        LoadRecentLog();
    }

    public void Add(string severity, string area, string message)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(severity);
        ArgumentException.ThrowIfNullOrWhiteSpace(area);
        ArgumentException.ThrowIfNullOrWhiteSpace(message);
        lock (gate)
        {
            while (entries.Count >= Capacity)
            {
                entries.Dequeue();
            }

            var entry = new DiagnosticEntry(
                DateTimeOffset.UtcNow,
                severity[..Math.Min(severity.Length, 16)],
                area[..Math.Min(area.Length, 64)],
                message[..Math.Min(message.Length, 512)]);
            entries.Enqueue(entry);
            AppendLog(entry);
        }
    }

    public IReadOnlyList<DiagnosticEntry> Snapshot()
    {
        lock (gate)
        {
            return entries.Reverse().ToArray();
        }
    }

    private void LoadRecentLog()
    {
        if (logDirectory is null)
        {
            return;
        }

        try
        {
            string path = Path.Combine(logDirectory, "broker.log");
            for (int index = 0; index < MaximumLogFiles; index++)
                BoundExistingLog(index == 0 ? path : path + $".{index}");
            if (!File.Exists(path))
            {
                return;
            }

            // Length was bounded above; a corrupt giant line cannot cause an unbounded read.
            using var file = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read);
            if (file.Length > MaximumLogBytes) return;
            using var reader = new StreamReader(file);
            while (reader.ReadLine() is string line)
            {
                try
                {
                    DiagnosticEntry? entry = JsonSerializer.Deserialize<DiagnosticEntry>(line);
                    if (entry is null || string.IsNullOrWhiteSpace(entry.Severity) || string.IsNullOrWhiteSpace(entry.Area) ||
                        string.IsNullOrWhiteSpace(entry.Message)) continue;
                    while (entries.Count >= Capacity) entries.Dequeue();
                    entries.Enqueue(entry with
                    {
                        Severity = entry.Severity[..Math.Min(entry.Severity.Length, 16)],
                        Area = entry.Area[..Math.Min(entry.Area.Length, 64)],
                        Message = entry.Message[..Math.Min(entry.Message.Length, 512)],
                    });
                }
                catch (JsonException) { } // Keep valid records after a damaged line.
            }
        }
        catch (Exception exception) when (exception is IOException or UnauthorizedAccessException or JsonException)
        {
        }
    }

    private void AppendLog(DiagnosticEntry entry)
    {
        if (logDirectory is null)
        {
            return;
        }

        try
        {
            Directory.CreateDirectory(logDirectory);
            string path = Path.Combine(logDirectory, "broker.log");
            byte[] record = Encoding.UTF8.GetBytes(JsonSerializer.Serialize(entry) + "\n");
            if (File.Exists(path) && new FileInfo(path).Length + record.Length > MaximumLogBytes)
            {
                string first = path + ".1";
                string second = path + ".2";
                if (File.Exists(second))
                {
                    File.Delete(second);
                }
                if (File.Exists(first))
                {
                    File.Move(first, second);
                }
                File.Move(path, first);
            }

            using var stream = new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.Read);
            stream.Write(record);
        }
        catch (Exception exception) when (exception is IOException or UnauthorizedAccessException)
        {
        }
    }

    private static void BoundExistingLog(string path)
    {
        if (!File.Exists(path)) return;
        using var stream = new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.Read);
        if (stream.Length <= MaximumLogBytes) return;
        // Repair older oversized logs using only a bounded tail; retain complete JSON lines.
        byte[] tail = new byte[MaximumLogBytes];
        stream.Seek(-MaximumLogBytes, SeekOrigin.End);
        stream.ReadExactly(tail);
        int start = Array.IndexOf(tail, (byte)'\n') + 1;
        if (start == 0) start = tail.Length;
        stream.Position = 0;
        stream.Write(tail.AsSpan(start));
        stream.SetLength(tail.Length - start);
    }
}
