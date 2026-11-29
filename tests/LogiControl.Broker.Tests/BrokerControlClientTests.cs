// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Protocol;
using LogiControl.Client;

namespace LogiControl.Broker.Tests;

public sealed class BrokerControlClientTests
{
    [Fact]
    public async Task ControlClientRoundTripsStatusSettingsTelemetryAndEmergencyStop()
    {
        using var cancellation = CancellationTokenSource.CreateLinkedTokenSource(
            TestContext.Current.CancellationToken);
        var clock = new QpcMonotonicClock();
        var coordinator = new BrokerSessionCoordinator(clock);
        using var runtime = new EffectRuntime(coordinator, clock, new NullForceFeedbackOutputSink());
        runtime.Start();
        string pipeName = $"LogiControl.Test.{Guid.NewGuid():N}";
        string profilePath = Path.Combine(Path.GetTempPath(), $"logicontrol-{Guid.NewGuid():N}", "profiles.v1.json");
        var service = new BrokerControlService(
            coordinator, runtime, null, new BrokerProfileStore(profilePath), new DiagnosticBuffer(), () => { });
        var server = new SemanticPipeServer(
            coordinator, runtime, deviceReady: true, controlService: service, pipeName: pipeName);
        Task serverTask = server.RunAsync(cancellation.Token);
        try
        {
            await using var client = new BrokerControlClient(pipeName);
            await client.ConnectAsync(TestContext.Current.CancellationToken);
            BrokerControlStatus status = await client.QueryStatusAsync(TestContext.Current.CancellationToken);
            Assert.True(status.DeviceReady);
            Assert.False(status.HasActiveEffects);
            Assert.Equal(0, status.SessionCount);

            RuntimeSettings settings = await client.QueryRuntimeSettingsAsync(TestContext.Current.CancellationToken);
            RuntimeSettings updated = settings with { RangeDegrees = 540, IdleAutocenter = 1_000 };
            await client.SetRuntimeSettingsAsync(updated, TestContext.Current.CancellationToken);
            Assert.Equal(updated, await client.QueryRuntimeSettingsAsync(TestContext.Current.CancellationToken));

            BrokerTelemetryStatus telemetry = await client.QueryTelemetryAsync(TestContext.Current.CancellationToken);
            Assert.True(telemetry.Commands > 0);
            await client.EmergencyStopAsync(TestContext.Current.CancellationToken);
            status = await client.QueryStatusAsync(TestContext.Current.CancellationToken);
            Assert.True(status.EmergencyStopLatched);
            Assert.False(status.DeviceReady);
            await client.ResetEmergencyStopAsync(TestContext.Current.CancellationToken);
            status = await client.QueryStatusAsync(TestContext.Current.CancellationToken);
            Assert.False(status.EmergencyStopLatched);
            Assert.True(status.DeviceReady);
        }
        finally
        {
            cancellation.Cancel();
            try
            {
                await serverTask;
            }
            catch (OperationCanceledException)
            {
            }
            string? profileDirectory = Path.GetDirectoryName(profilePath);
            if (profileDirectory is not null && Directory.Exists(profileDirectory))
            {
                Directory.Delete(profileDirectory, recursive: true);
            }
        }
    }
}
