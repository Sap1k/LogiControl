// SPDX-License-Identifier: GPL-3.0-or-later

using System.Diagnostics;
using System.IO;
using LogiControl.Client;

namespace LogiControl.UI;

public sealed class BrokerHostService : IAsyncDisposable
{
    private readonly bool fakeHid;
    private readonly string pipeName;
    private readonly SemaphoreSlim gate = new(1, 1);
    private HostState state = new(HostPhase.Disconnected, null, null);

    public BrokerHostService(bool fakeHid = false, string pipeName = BrokerControlClient.PipeName)
    {
        this.fakeHid = fakeHid;
        this.pipeName = pipeName;
    }

    public bool IsConnected => Volatile.Read(ref state) is { Phase: HostPhase.Connected, Client.IsConnected: true };

    public async Task<bool> EnsureRunningAsync(CancellationToken cancellationToken = default)
    {
        if (await TryConnectAsync(cancellationToken).ConfigureAwait(false))
        {
            return true;
        }

        if (pipeName != BrokerControlClient.PipeName)
            throw new InvalidOperationException("The isolated test broker is unavailable.");

        string brokerPath = FindBrokerPath() ??
            throw new FileNotFoundException(
                "LogiControl.Broker.exe was not found beside the UI or in the development output tree.");
        Process launchedProcess = Process.Start(new ProcessStartInfo(brokerPath, fakeHid ? "serve --fake-hid" : "serve")
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            WorkingDirectory = Path.GetDirectoryName(brokerPath)!,
        }) ?? throw new InvalidOperationException("The broker process could not be started.");
        HostState beforeLaunch = Volatile.Read(ref state);
        Volatile.Write(ref state, new HostState(HostPhase.StartingBroker, beforeLaunch.Client, launchedProcess));

        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(TimeSpan.FromSeconds(5));
        while (!timeout.IsCancellationRequested)
        {
            if (await TryConnectAsync(timeout.Token).ConfigureAwait(false))
            {
                return true;
            }

            await Task.Delay(150, timeout.Token).ConfigureAwait(false);
        }

        return false;
    }

    public async Task<bool> TryConnectAsync(CancellationToken cancellationToken = default)
    {
        await gate.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            HostState current = Volatile.Read(ref state);
            if (current is { Phase: HostPhase.Connected, Client.IsConnected: true })
            {
                return true;
            }

            if (current.Client is not null)
            {
                await current.Client.DisposeAsync().ConfigureAwait(false);
            }

            var client = new BrokerControlClient(pipeName);
            Volatile.Write(ref state, new HostState(HostPhase.Connecting, client, current.Process));
            try
            {
                await client.ConnectAsync(cancellationToken).ConfigureAwait(false);
                Volatile.Write(ref state, new HostState(HostPhase.Connected, client, current.Process));
                return true;
            }
            catch (Exception exception) when (exception is IOException or TimeoutException or InvalidDataException or UnauthorizedAccessException)
            {
                await client.DisposeAsync().ConfigureAwait(false);
                Volatile.Write(ref state, new HostState(HostPhase.Disconnected, null, current.Process));
                return false;
            }
        }
        finally
        {
            gate.Release();
        }
    }

    public async Task StopAsync(CancellationToken cancellationToken = default)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(TimeSpan.FromSeconds(5));
        HostState current = Volatile.Read(ref state);
        Volatile.Write(ref state, current with { Phase = HostPhase.Stopping });
        BrokerControlClient connected = current.Client is { IsConnected: true } client
            ? client
            : throw new InvalidOperationException("The broker is not running.");
        await connected.ShutdownBrokerAsync(timeout.Token).ConfigureAwait(false);
        await connected.DisposeAsync().ConfigureAwait(false);
        if (current.Process is { HasExited: false } launchedProcess)
        {
            await launchedProcess.WaitForExitAsync(timeout.Token).ConfigureAwait(false);
        }
        current.Process?.Dispose();
        Volatile.Write(ref state, new HostState(HostPhase.Disconnected, null, null));
    }

    public BrokerControlClient RequireClient() => Volatile.Read(ref state) is { Phase: HostPhase.Connected, Client.IsConnected: true } current
        ? current.Client
        : throw new InvalidOperationException("The broker is not running.");

    public async ValueTask DisposeAsync()
    {
        HostState current = Interlocked.Exchange(ref state, new HostState(HostPhase.Disposed, null, null));
        if (current.Client is not null)
        {
            await current.Client.DisposeAsync().ConfigureAwait(false);
        }

        current.Process?.Dispose();
        gate.Dispose();
    }

    private static string? FindBrokerPath()
    {
        string? configured = Environment.GetEnvironmentVariable("LOGICONTROL_BROKER_PATH");
        if (!string.IsNullOrWhiteSpace(configured) && File.Exists(configured))
        {
            return Path.GetFullPath(configured);
        }

        string adjacent = Path.Combine(AppContext.BaseDirectory, "LogiControl.Broker.exe");
        if (File.Exists(adjacent))
        {
            return adjacent;
        }

        string configuration = AppContext.BaseDirectory.Contains(
            $"{Path.DirectorySeparatorChar}Debug{Path.DirectorySeparatorChar}",
            StringComparison.OrdinalIgnoreCase) ? "Debug" : "Release";
        string development = Path.GetFullPath(Path.Combine(
            AppContext.BaseDirectory,
            "..", "..", "..", "..",
            "LogiControl.Broker", "bin", configuration, "net10.0-windows", "LogiControl.Broker.exe"));
        return File.Exists(development) ? development : null;
    }

    private enum HostPhase
    {
        Disconnected,
        Connecting,
        StartingBroker,
        Connected,
        Stopping,
        Disposed,
    }

    private sealed record HostState(HostPhase Phase, BrokerControlClient? Client, Process? Process);
}
