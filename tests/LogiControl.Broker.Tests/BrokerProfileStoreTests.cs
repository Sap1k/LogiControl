// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Hid;
using LogiControl.Protocol;
using System.Buffers.Binary;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace LogiControl.Broker.Tests;

public sealed class BrokerProfileStoreTests
{
    [Fact]
    public void RemovingWheelPersistsAndForgetsOnlyItsProfilesDefaultsAndAliases()
    {
        using var temporary = new TemporaryDirectory();
        string path = Path.Combine(temporary.Path, "profiles.v1.json");
        var store = new BrokerProfileStore(path);
        Guid wheel = store.ResolveWheelConfiguration(WheelModel.G27, 0x1234, "G27", ["container:old-wheel"]).ConfigurationId;
        Guid kept = Guid.NewGuid();
        store.SetDefault(wheel, WheelModel.G27, "G27", WheelTuningSettings.Default with { RangeDegrees = 540 });
        string executable = Path.Combine(temporary.Path, "Game.exe");
        store.Upsert(new(wheel, Guid.Empty, "Game", executable, "Game", "Publisher", WheelTuningSettings.Default), WheelModel.G27, "G27");
        store.SetDefault(kept, WheelModel.DrivingForceGT, "DFGT", WheelTuningSettings.Default);
        store.RecordApplication(executable, "Game", "Publisher");

        Assert.True(store.RemoveWheelConfiguration(wheel));
        var restarted = new BrokerProfileStore(path);
        Assert.Equal(kept, Assert.Single(restarted.GetWheelConfigurations()).ConfigurationId);
        Assert.Null(restarted.Resolve(wheel, executable));
        Assert.Single(restarted.GetRecentApplications());
        Guid reconnected = restarted.ResolveWheelConfiguration(WheelModel.G27, 0x1234, "G27", ["container:old-wheel"]).ConfigurationId;
        Assert.NotEqual(wheel, reconnected);
        WheelProfileSet fresh = restarted.GetProfiles(reconnected, WheelModel.G27, "G27");
        Assert.Empty(fresh.Profiles);
        Assert.Equal(WheelTuningSettings.Default, fresh.DefaultSettings);
    }

    [Fact]
    public void FailedWheelRemovalKeepsMemoryAndDiskConfiguration()
    {
        using var temporary = new TemporaryDirectory();
        string path = Path.Combine(temporary.Path, "profiles.v1.json");
        var store = new BrokerProfileStore(path);
        Guid wheel = Guid.NewGuid();
        store.SetDefault(wheel, WheelModel.G27, "G27", WheelTuningSettings.Default);
        using var lockedTemporary = new FileStream(path + ".tmp", FileMode.Create, FileAccess.Write, FileShare.None);
        Assert.Throws<IOException>(() => store.RemoveWheelConfiguration(wheel));
        Assert.Equal(wheel, Assert.Single(store.GetWheelConfigurations()).ConfigurationId);
        Assert.Equal(wheel, Assert.Single(new BrokerProfileStore(path).GetWheelConfigurations()).ConfigurationId);
    }

    [Fact]
    public void WheelRemovalRejectsProvidersMalformedRequestsAndConnectedWheels()
    {
        using var temporary = new TemporaryDirectory();
        var clock = new QpcMonotonicClock();
        var coordinator = new BrokerSessionCoordinator(clock);
        using var runtime = new EffectRuntime(coordinator, clock, new NullForceFeedbackOutputSink());
        runtime.Start();
        var store = new BrokerProfileStore(Path.Combine(temporary.Path, "profiles.v1.json"));
        Guid wheel = Guid.NewGuid();
        store.SetDefault(wheel, WheelModel.G27, "G27", WheelTuningSettings.Default);
        var service = new BrokerControlService(coordinator, runtime, null, store, new DiagnosticBuffer(), () => { }, fakeHid: true);
        foreach (ushort minor in new ushort[] { 0, 1, 2 })
        {
            var provider = Dispatcher();
            IpcFrame hello = provider.Dispatch(Request(IpcMessageType.Hello, 0, [], minor));
            Assert.Equal(BrokerResult.Unsupported, Result(provider.Dispatch(
                Request(IpcMessageType.RemoveWheelConfiguration, hello.Header.SessionId, JsonSerializer.SerializeToUtf8Bytes(wheel), minor))));
            provider.CloseAfterTransportLoss();
        }
        var control = Dispatcher();
        IpcFrame connected = control.Dispatch(Request(IpcMessageType.Hello, 0, [(byte)IpcClientRole.Control], 2));
        ulong session = connected.Header.SessionId;
        foreach (byte[] payload in new[] { "[]"u8.ToArray(), "null"u8.ToArray(), JsonSerializer.SerializeToUtf8Bytes(Guid.Empty) })
            Assert.Equal(BrokerResult.InvalidArgument, Result(control.Dispatch(Request(IpcMessageType.RemoveWheelConfiguration, session, payload, 2))));
        Guid attached = service.QuerySnapshot().Wheels.Single(value => value.DeviceId != 0).ConfigurationId;
        Assert.Equal(BrokerResult.InvalidArgument, service.RemoveWheelConfiguration(attached));
        Assert.Single(store.GetWheelConfigurations());
        Assert.Equal(BrokerResult.Ok, Result(control.Dispatch(Request(IpcMessageType.RemoveWheelConfiguration, session, JsonSerializer.SerializeToUtf8Bytes(wheel), 2))));
        Assert.Empty(store.GetWheelConfigurations());
        control.CloseAfterTransportLoss();

        BrokerRequestDispatcher Dispatcher() => new(coordinator, runtime, _ => false, () => false, () => [], _ => false, controlService: service);
        static IpcFrame Request(IpcMessageType type, ulong session, byte[] payload, ushort minor) =>
            new(new(1, minor, type, IpcFrameFlags.None, (uint)payload.Length, session == 0 ? 1UL : 2UL, session), payload);
        static BrokerResult Result(IpcFrame frame) => (BrokerResult)BinaryPrimitives.ReadInt32LittleEndian(frame.Payload);
    }

    [Fact]
    public void ProfilesAreAtomicFixedSnapshotsAndMatchNormalizedExecutablePath()
    {
        using var temporary = new TemporaryDirectory();
        string storePath = Path.Combine(temporary.Path, "profiles.v1.json");
        var store = new BrokerProfileStore(storePath);
        Guid wheelId = Guid.NewGuid();
        WheelTuningSettings first = WheelTuningSettings.Default with { RangeDegrees = 540, MasterPercent = 75 };
        GameProfileInfo saved = store.Upsert(new UpsertProfileRequest(
            wheelId,
            Guid.Empty,
            "Truck profile",
            Path.Combine(temporary.Path, "Game.EXE"),
            "Truck Game",
            "Publisher",
            first), WheelModel.DrivingForceGT, "Driving Force GT");

        store.SetDefault(
            wheelId,
            WheelModel.DrivingForceGT,
            "Driving Force GT",
            WheelTuningSettings.Default with { MasterPercent = 40 });

        var reloaded = new BrokerProfileStore(storePath);
        GameProfileInfo? resolved = reloaded.Resolve(
            wheelId,
            Path.Combine(temporary.Path, "game.exe"),
            markUsed: false);
        Assert.NotNull(resolved);
        Assert.Equal(saved.Id, resolved.Id);
        Assert.Equal(first, resolved.Settings);
        Assert.True(File.Exists(storePath));
        Assert.True(File.Exists(storePath + ".bak"));
    }

    [Fact]
    public void CorruptPrimaryRecoversLastKnownGoodBackup()
    {
        using var temporary = new TemporaryDirectory();
        string storePath = Path.Combine(temporary.Path, "profiles.v1.json");
        Guid wheelId = Guid.NewGuid();
        var store = new BrokerProfileStore(storePath);
        store.SetDefault(wheelId, WheelModel.G27, "G27", WheelTuningSettings.Default with { RangeDegrees = 720 });
        store.SetDefault(wheelId, WheelModel.G27, "G27", WheelTuningSettings.Default with { RangeDegrees = 540 });
        File.WriteAllText(storePath, "not json");

        var recovered = new BrokerProfileStore(storePath);

        Assert.Equal(720, recovered.GetProfiles(wheelId, WheelModel.G27, "G27").DefaultSettings.RangeDegrees);
    }

    [Fact]
    public void WheelConfigurationAliasesAreHashedAndSurviveStoreRestart()
    {
        using var temporary = new TemporaryDirectory();
        string storePath = Path.Combine(temporary.Path, "profiles.v1.json");
        string privateLocation = @"PCIROOT(0)#USBROOT(0)#USB(2)";
        var firstStore = new BrokerProfileStore(storePath);
        WheelConfigurationResolution first = firstStore.ResolveWheelConfiguration(
            WheelModel.DrivingForceGT,
            0x1326,
            "Driving Force GT",
            [$"location:{privateLocation}"]);

        var secondStore = new BrokerProfileStore(storePath);
        WheelConfigurationResolution second = secondStore.ResolveWheelConfiguration(
            WheelModel.DrivingForceGT,
            0x1326,
            "Driving Force GT",
            [$"location:{privateLocation}"]);

        Assert.Equal(first.ConfigurationId, second.ConfigurationId);
        Assert.False(second.IsAmbiguous);
        Assert.DoesNotContain(privateLocation, File.ReadAllText(storePath), StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void AliasMatchingMultipleSavedWheelsIsReadOnlyAndReportedAsAConflict()
    {
        using var temporary = new TemporaryDirectory();
        string storePath = Path.Combine(temporary.Path, "profiles.v1.json");
        var store = new BrokerProfileStore(storePath);
        _ = store.ResolveWheelConfiguration(WheelModel.G27, 0x1234, "First G27", ["parent:first"]);
        _ = store.ResolveWheelConfiguration(WheelModel.G27, 0x1234, "Second G27", ["parent:second"]);
        JsonObject root = JsonNode.Parse(File.ReadAllText(storePath))!.AsObject();
        JsonArray wheels = root["wheels"]!.AsArray();
        string sharedHash = wheels[0]!["aliasHashes"]![0]!.GetValue<string>();
        wheels[1]!["aliasHashes"]!.AsArray().Add(sharedHash);
        File.WriteAllText(storePath, root.ToJsonString(new JsonSerializerOptions { WriteIndented = true }));
        var conflicted = new BrokerProfileStore(storePath);
        string beforeResolve = File.ReadAllText(storePath);

        WheelConfigurationResolution resolution = conflicted.ResolveWheelConfiguration(
            WheelModel.G27, 0x1234, "Detected G27", ["parent:first"]);

        Assert.True(resolution.IsAmbiguous);
        Assert.Equal(beforeResolve, File.ReadAllText(storePath));
        Assert.Equal(2, conflicted.GetWheelConfigurations().Count);
        Assert.All(conflicted.GetWheelConfigurations(), static wheel => Assert.True(wheel.HasIdentityConflict));

        var clock = new QpcMonotonicClock();
        var coordinator = new BrokerSessionCoordinator(clock);
        using var runtime = new EffectRuntime(coordinator, clock, new NullForceFeedbackOutputSink());
        runtime.Start();
        var service = new BrokerControlService(
            coordinator, runtime, null, conflicted, new DiagnosticBuffer(), () => { });
        Assert.Throws<InvalidOperationException>(() => service.SetWheelDefault(
            new SetWheelDefaultRequest(resolution.ConfigurationId, WheelTuningSettings.Default)));
    }

    [Fact]
    public void UnsupportedProfileSchemaIsRejectedWithoutOverwritingIt()
    {
        using var temporary = new TemporaryDirectory();
        string storePath = Path.Combine(temporary.Path, "profiles.v1.json");
        File.WriteAllText(storePath, "{\"schemaVersion\":99,\"wheels\":[],\"recentApplications\":[]}");

        Assert.Throws<InvalidDataException>(() => new BrokerProfileStore(storePath));
        Assert.Contains("99", File.ReadAllText(storePath), StringComparison.Ordinal);
    }

    [Fact]
    public void ProfileSettingsApplyBeforeFirstEffectStartsAndDefaultReturnsOnRelease()
    {
        var clock = new FakeClock();
        var coordinator = new BrokerSessionCoordinator(clock);
        RuntimeSettings profile = RuntimeSettings.Default with { RangeDegrees = 540, MasterGain = 5_000 };
        coordinator.RuntimeSettingsResolver = path => path is null ? RuntimeSettings.Default : profile;
        var applied = new List<RuntimeSettings>();
        coordinator.RuntimeSettingsApplier = settings =>
        {
            applied.Add(settings);
            return coordinator.SetRuntimeSettings(settings);
        };
        Assert.Equal(BrokerResult.Ok, coordinator.OpenSession(@"C:\Games\Truck.exe", out ulong session));
        Assert.Equal(BrokerResult.Ok, coordinator.UpsertEffect(
            session,
            0,
            EffectUpdateMask.All,
            new ConstantEffectDefinition(
                new EffectCommon(EffectCommon.InfiniteDuration, 0, 0, 10_000, 10_000, null),
                1_000),
            false,
            out uint handle));

        Assert.Equal(BrokerResult.Ok, coordinator.StartEffect(session, handle, 1, false, true));
        Assert.Equal(profile, applied[0]);
        Assert.Equal(profile, coordinator.RuntimeSettings);
        Assert.Equal(BrokerResult.Ok, coordinator.StopEffect(session, handle));
        Assert.Equal(RuntimeSettings.Default, applied[^1]);
        Assert.Equal(RuntimeSettings.Default, coordinator.RuntimeSettings);
    }

    [Fact]
    public async Task InputMonitorPublishesNormalizedFakeReportsAndStopsCleanly()
    {
        var device = new HidDeviceSnapshot("fake", "fake", 0x046D, 0xC29A, 0x1326, 1, 4, 9, 8, 0);
        var monitor = new BrokerInputMonitor(() => device, new OneReportReader());

        await monitor.StartAsync(TestContext.Current.CancellationToken);
        await Task.Delay(50, TestContext.Current.CancellationToken);
        InputSnapshot snapshot = monitor.Snapshot;
        await monitor.StopAsync();

        Assert.Equal(1, snapshot.Sequence);
        Assert.Equal(0.5, snapshot.Axes.Single().NormalizedValue, precision: 3);
        Assert.Equal([2], snapshot.PressedButtons);
        Assert.False(monitor.Snapshot.IsMonitoring);
    }

    private sealed class FakeClock : IMonotonicClock
    {
        public long GetMicroseconds() => 0;
    }

    private sealed class OneReportReader : IHidInputReader
    {
        public async IAsyncEnumerable<HidInputReport> ReadAsync(
            HidDeviceSnapshot device,
            [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken = default)
        {
            yield return new HidInputReport(
                1,
                DateTimeOffset.UtcNow,
                [new HidInputValue(1, 0x30, 50, 0, 100)],
                [2]);
            await Task.Delay(Timeout.InfiniteTimeSpan, cancellationToken);
        }
    }

    private sealed class TemporaryDirectory : IDisposable
    {
        public TemporaryDirectory()
        {
            Path = System.IO.Path.Combine(System.IO.Path.GetTempPath(), $"logicontrol-{Guid.NewGuid():N}");
            Directory.CreateDirectory(Path);
        }

        public string Path { get; }

        public void Dispose() => Directory.Delete(Path, recursive: true);
    }
}
