// SPDX-License-Identifier: GPL-3.0-or-later

using System.Text;
using System.Text.Json;
using LogiControl.Protocol;

namespace LogiControl.Broker.Tests;

public sealed class DiagnosticBufferTests
{
    [Fact]
    public void FloodKeepsRingAndAllThreeUtf8LogFilesWithinTheirBounds()
    {
        using var folder = new LogFolder();
        var buffer = new DiagnosticBuffer(folder.Path);
        string unicode = new('\u754c', 600);
        for (int i = 0; i < 1_500; i++) buffer.Add("information", "test", $"{i}: {unicode}");
        buffer.Add("information", "test", "latest event");

        Assert.Equal(DiagnosticBuffer.Capacity, buffer.Snapshot().Count);
        Assert.Equal("latest event", buffer.Snapshot()[0].Message);
        Assert.All(buffer.Snapshot(), entry => Assert.True(entry.Message.Length <= 512));
        FileInfo[] logs = new DirectoryInfo(folder.Path).GetFiles("broker.log*");
        Assert.Equal(DiagnosticBuffer.MaximumLogFiles, logs.Length);
        Assert.All(logs, log => Assert.InRange(log.Length, 1, DiagnosticBuffer.MaximumLogBytes));
        Assert.True(logs.Sum(log => log.Length) <= (long)DiagnosticBuffer.MaximumLogBytes * DiagnosticBuffer.MaximumLogFiles);
        var restarted = new DiagnosticBuffer(folder.Path);
        Assert.Equal("latest event", restarted.Snapshot()[0].Message);
        Assert.InRange(restarted.Snapshot().Count, 1, DiagnosticBuffer.Capacity);
    }

    [Fact]
    public void RotationHappensBeforeNextRecordWouldExceedLimit()
    {
        using var folder = new LogFolder();
        var buffer = new DiagnosticBuffer(folder.Path);
        string path = System.IO.Path.Combine(folder.Path, "broker.log");
        using (var file = File.Create(path)) file.SetLength(DiagnosticBuffer.MaximumLogBytes - 1);
        buffer.Add("information", "test", "one more record");
        Assert.Equal(DiagnosticBuffer.MaximumLogBytes - 1, new FileInfo(path + ".1").Length);
        Assert.InRange(new FileInfo(path).Length, 1, 1024);
    }

    [Fact]
    public void OversizedExistingLogsRetainBoundedTailAndDamagedLinesDoNotHideLaterEvents()
    {
        using var folder = new LogFolder();
        var entry = new DiagnosticEntry(DateTimeOffset.UtcNow, "information", "test", "retained tail");
        byte[] line = Encoding.UTF8.GetBytes("\ncorrupt record\n" + JsonSerializer.Serialize(entry) + "\n");
        for (int i = 0; i < DiagnosticBuffer.MaximumLogFiles; i++)
        {
            string path = System.IO.Path.Combine(folder.Path, i == 0 ? "broker.log" : $"broker.log.{i}");
            using var file = File.Create(path);
            file.SetLength(DiagnosticBuffer.MaximumLogBytes * 10L);
            file.Position = file.Length;
            file.Write(line);
        }
        var buffer = new DiagnosticBuffer(folder.Path);
        Assert.Equal("retained tail", Assert.Single(buffer.Snapshot()).Message);
        Assert.All(new DirectoryInfo(folder.Path).GetFiles(), log => Assert.True(log.Length <= DiagnosticBuffer.MaximumLogBytes));
    }

    [Fact]
    public void UnavailableLogDirectoryDoesNotDiscardInMemoryEvents()
    {
        using var folder = new LogFolder();
        string blocked = System.IO.Path.Combine(folder.Path, "not-a-directory");
        File.WriteAllText(blocked, "occupied");
        var buffer = new DiagnosticBuffer(blocked);
        buffer.Add("warning", "test", "in memory");
        Assert.Equal("in memory", Assert.Single(buffer.Snapshot()).Message);
    }

    private sealed class LogFolder : IDisposable
    {
        public string Path { get; } = System.IO.Path.Combine(System.IO.Path.GetTempPath(), $"logicontrol-logs-{Guid.NewGuid():N}");
        public LogFolder() => Directory.CreateDirectory(Path);
        public void Dispose() => Directory.Delete(Path, recursive: true);
    }
}
