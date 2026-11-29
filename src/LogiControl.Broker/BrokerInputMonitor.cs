// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Hid;
using LogiControl.Protocol;

namespace LogiControl.Broker;

public sealed class BrokerInputMonitor
{
    private readonly object gate = new();
    private readonly Func<HidDeviceSnapshot?> selectedDevice;
    private readonly IHidInputReader reader;
    private MonitorState state = MonitorState.Stopped;

    public BrokerInputMonitor(
        Func<HidDeviceSnapshot?> selectedDevice,
        IHidInputReader? reader = null)
    {
        this.selectedDevice = selectedDevice ?? throw new ArgumentNullException(nameof(selectedDevice));
        this.reader = reader ?? new WindowsHidInputReader();
    }

    public InputSnapshot Snapshot
    {
        get
        {
            lock (gate)
            {
                return state.Snapshot;
            }
        }
    }

    public ValueTask StartAsync(CancellationToken cancellationToken = default)
    {
        lock (gate)
        {
            if (state.Phase == MonitorPhase.Running)
            {
                return ValueTask.CompletedTask;
            }

            HidDeviceSnapshot device = selectedDevice() ??
                throw new InvalidOperationException("A selected wheel is required for input monitoring.");
            var source = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            InputSnapshot snapshot = new(true, 0, DateTimeOffset.UtcNow, [], [], null);
            state = new MonitorState(MonitorPhase.Running, source, null, snapshot);
            Task task = MonitorAsync(device, source.Token);
            state = state with { Task = task };
            return ValueTask.CompletedTask;
        }
    }

    public async ValueTask StopAsync()
    {
        Task? task;
        CancellationTokenSource? source;
        lock (gate)
        {
            task = state.Task;
            source = state.Cancellation;
            state = state with { Phase = MonitorPhase.Stopping };
        }

        source?.Cancel();
        if (task is not null)
        {
            try
            {
                await task.ConfigureAwait(false);
            }
            catch (OperationCanceledException)
            {
            }
        }

        source?.Dispose();
        lock (gate)
        {
            state = new MonitorState(
                MonitorPhase.Stopped,
                null,
                null,
                state.Snapshot with { IsMonitoring = false });
        }
    }

    private async Task MonitorAsync(HidDeviceSnapshot device, CancellationToken cancellationToken)
    {
        try
        {
            await foreach (HidInputReport report in reader.ReadAsync(device, cancellationToken).ConfigureAwait(false))
            {
                InputControlValue[] values = report.Values.Select(value => new InputControlValue(
                    value.UsagePage,
                    value.Usage,
                    UsageName(value.UsagePage, value.Usage),
                    value.RawValue,
                    value.LogicalMinimum,
                    value.LogicalMaximum,
                    Normalize(value.RawValue, value.LogicalMinimum, value.LogicalMaximum))).ToArray();
                lock (gate)
                {
                    state = state with { Snapshot = new InputSnapshot(
                        true,
                        report.Sequence,
                        report.SampledAt,
                        values,
                        report.PressedButtons,
                        null) };
                }
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
        }
        catch (Exception exception) when (exception is IOException or UnauthorizedAccessException or InvalidDataException)
        {
            lock (gate)
            {
                state = state with
                {
                    Phase = MonitorPhase.Faulted,
                    Snapshot = state.Snapshot with { IsMonitoring = false, Error = exception.Message },
                };
            }
        }
    }

    private static double Normalize(int value, int minimum, int maximum) => maximum <= minimum
        ? 0
        : Math.Clamp((value - (double)minimum) / (maximum - minimum), 0, 1);

    private static string UsageName(ushort page, ushort usage) => (page, usage) switch
    {
        (0x01, 0x30) => "Steering",
        (0x01, 0x31) => "Y axis",
        (0x01, 0x32) => "Z axis",
        (0x01, 0x33) => "X rotation",
        (0x01, 0x34) => "Y rotation",
        (0x01, 0x35) => "Z rotation",
        (0x01, 0x36) => "Slider",
        (0x01, 0x37) => "Dial",
        (0x01, 0x38) => "Wheel",
        (0x01, 0x39) => "Hat switch",
        _ => $"Usage {page:X4}:{usage:X4}",
    };

    private enum MonitorPhase
    {
        Stopped,
        Running,
        Stopping,
        Faulted,
    }

    private sealed record MonitorState(
        MonitorPhase Phase,
        CancellationTokenSource? Cancellation,
        Task? Task,
        InputSnapshot Snapshot)
    {
        public static MonitorState Stopped { get; } = new(
            MonitorPhase.Stopped,
            null,
            null,
            new InputSnapshot(false, 0, DateTimeOffset.MinValue, [], [], null));
    }
}
