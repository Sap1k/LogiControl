// SPDX-License-Identifier: GPL-3.0-or-later

using System.Diagnostics;
using System.Security;
using Microsoft.Win32;
using LogiControl.Protocol;

namespace LogiControl.Broker;

public sealed class BrokerControlService
{
    private readonly BrokerSessionCoordinator coordinator;
    private readonly EffectRuntime runtime;
    private readonly BrokerDeviceManager? deviceManager;
    private readonly BrokerProfileStore profiles;
    private readonly DiagnosticBuffer diagnostics;
    private readonly BrokerInputMonitor inputMonitor;
    private readonly Action requestShutdown;
    private readonly bool fakeHid;
    private readonly object controlResourceGate = new();
    private ControlResourceState controlResources;
    private static readonly Guid FakeWheelId = new("4322029f-bbeb-48df-9757-9cb1d9bfd0ad");

    public BrokerControlService(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        BrokerDeviceManager? deviceManager,
        BrokerProfileStore profiles,
        DiagnosticBuffer diagnostics,
        Action requestShutdown,
        BrokerInputMonitor? inputMonitor = null,
        bool fakeHid = false)
    {
        this.coordinator = coordinator ?? throw new ArgumentNullException(nameof(coordinator));
        this.runtime = runtime ?? throw new ArgumentNullException(nameof(runtime));
        this.deviceManager = deviceManager;
        this.profiles = profiles ?? throw new ArgumentNullException(nameof(profiles));
        this.diagnostics = diagnostics ?? throw new ArgumentNullException(nameof(diagnostics));
        this.requestShutdown = requestShutdown ?? throw new ArgumentNullException(nameof(requestShutdown));
        this.fakeHid = fakeHid;
        this.inputMonitor = inputMonitor ?? new BrokerInputMonitor(() =>
            deviceManager?.TryGetSelectedDevice(out var device) == true ? device : null);
    }

    public void ObserveProvider(string? executablePath)
    {
        if (string.IsNullOrWhiteSpace(executablePath))
        {
            return;
        }

        try
        {
            FileVersionInfo version = FileVersionInfo.GetVersionInfo(executablePath);
            profiles.RecordApplication(
                executablePath,
                version.ProductName ?? Path.GetFileNameWithoutExtension(executablePath),
                version.CompanyName ?? string.Empty);
        }
        catch (Exception exception) when (exception is IOException or UnauthorizedAccessException or ArgumentException)
        {
            diagnostics.Add("warning", "profiles", $"Could not record provider application: {exception.Message}");
        }
    }

    public RuntimeSettings? ResolveRuntimeSettings(string? executablePath)
    {
        if (!TryGetSelected(out BrokerWheelCandidate? wheel, out _))
        {
            return null;
        }

        if (string.IsNullOrWhiteSpace(executablePath))
        {
            return profiles.GetDefaultRuntimeSettings(
                wheel!.ConfigurationId, wheel.Model, wheel.DisplayName);
        }

        GameProfileInfo? profile = profiles.Resolve(wheel!.ConfigurationId, executablePath, markUsed: false);
        if (profile is not null)
        {
            _ = ThreadPool.QueueUserWorkItem(_ =>
            {
                try
                {
                    profiles.MarkUsed(wheel.ConfigurationId, profile.Id);
                }
                catch (Exception exception) when (exception is IOException or UnauthorizedAccessException)
                {
                    diagnostics.Add("warning", "profiles", $"Could not update profile usage: {exception.Message}");
                }
            });
        }
        return profile?.Settings.ToRuntimeSettings() ?? profiles.GetDefaultRuntimeSettings(
            wheel.ConfigurationId, wheel.Model, wheel.DisplayName);
    }

    public BrokerControlSnapshot QuerySnapshot()
    {
        GlobalBrokerStatus status = runtime.Invoke(coordinator.QueryGlobalStatus, TimeSpan.FromMilliseconds(250));
        RuntimeSettings current = runtime.Invoke(() => coordinator.RuntimeSettings, TimeSpan.FromMilliseconds(250));
        string? ownerPath = runtime.Invoke(() => coordinator.OwnerExecutablePath, TimeSpan.FromMilliseconds(250));
        IReadOnlyList<WheelControlInfo> wheels = GetWheels();
        WheelControlInfo? selected = wheels.FirstOrDefault(static value => value.IsSelected);
        GameProfileInfo? active = selected is null
            ? null
            : profiles.Resolve(selected.ConfigurationId, ownerPath, markUsed: false);
        string? applicationName = ownerPath is null
            ? null
            : profiles.GetRecentApplications().FirstOrDefault(value =>
                string.Equals(value.ExecutablePath, ownerPath, StringComparison.OrdinalIgnoreCase))?.ProductName;

        return new BrokerControlSnapshot(
            (deviceManager?.IsDeviceReady ?? true) && !status.EmergencyStopLatched,
            status.HasActiveEffects,
            status.SessionCount,
            status.DownloadedEffectCount,
            deviceManager?.IsAutomaticSelection ?? true,
            ownerPath,
            string.IsNullOrWhiteSpace(applicationName) ? Path.GetFileNameWithoutExtension(ownerPath) : applicationName,
            active?.Name,
            WheelTuningSettings.FromRuntimeSettings(current),
            wheels,
            status.EmergencyStopLatched);
    }

    public WheelProfileSet QueryProfiles(Guid configurationId)
    {
        (BrokerWheelCandidate wheel, _) = RequireWheel(configurationId);
        return profiles.GetProfiles(configurationId, wheel.Model, wheel.DisplayName);
    }

    public GameProfileInfo UpsertProfile(UpsertProfileRequest request)
    {
        (BrokerWheelCandidate wheel, _) = RequireWheel(request.WheelConfigurationId);
        RequireUnambiguousIdentity(wheel);
        GameProfileInfo profile = profiles.Upsert(request, wheel.Model, wheel.DisplayName);
        string? ownerPath = runtime.Invoke(() => coordinator.OwnerExecutablePath, TimeSpan.FromMilliseconds(250));
        if (wheel.IsSelected && string.Equals(ownerPath, profile.ExecutablePath, StringComparison.OrdinalIgnoreCase))
        {
            Apply(profile.Settings.ToRuntimeSettings());
        }

        diagnostics.Add("information", "profiles", $"Saved profile {profile.Name}.");
        return profile;
    }

    public bool DeleteProfile(DeleteProfileRequest request)
    {
        (BrokerWheelCandidate wheel, _) = RequireWheel(request.WheelConfigurationId);
        RequireUnambiguousIdentity(wheel);
        GameProfileInfo? active = profiles.Resolve(
            request.WheelConfigurationId,
            runtime.Invoke(() => coordinator.OwnerExecutablePath, TimeSpan.FromMilliseconds(250)),
            markUsed: false);
        if (!profiles.Delete(request.WheelConfigurationId, request.ProfileId))
        {
            return false;
        }

        if (wheel.IsSelected && active?.Id == request.ProfileId)
        {
            Apply(profiles.GetDefaultRuntimeSettings(wheel.ConfigurationId, wheel.Model, wheel.DisplayName));
        }

        diagnostics.Add("information", "profiles", "Deleted a game profile.");
        return true;
    }

    public WheelProfileSet SetWheelDefault(SetWheelDefaultRequest request)
    {
        (BrokerWheelCandidate wheel, _) = RequireWheel(request.WheelConfigurationId);
        RequireUnambiguousIdentity(wheel);
        WheelProfileSet result = profiles.SetDefault(
            request.WheelConfigurationId, wheel.Model, wheel.DisplayName, request.Settings);
        if (wheel.IsSelected && runtime.Invoke(() => coordinator.OwnerSessionId, TimeSpan.FromMilliseconds(250)) == 0)
        {
            Apply(request.Settings.ToRuntimeSettings());
        }

        diagnostics.Add("information", "profiles", $"Updated the {wheel.DisplayName} default profile.");
        return result;
    }

    public IReadOnlyList<RecentApplicationInfo> QueryRecentApplications() => profiles.GetRecentApplications();

    public BrokerResult RemoveWheelConfiguration(Guid configurationId)
    {
        if (configurationId == Guid.Empty) return BrokerResult.InvalidArgument;
        if (fakeHid && configurationId == FakeWheelId) return BrokerResult.InvalidArgument;
        BrokerResult result = deviceManager is not null
            ? deviceManager.RemoveDisconnectedWheelConfiguration(configurationId, profiles.RemoveWheelConfiguration)
            : profiles.RemoveWheelConfiguration(configurationId) ? BrokerResult.Ok : BrokerResult.InvalidArgument;
        if (result == BrokerResult.Ok)
            diagnostics.Add("information", "profiles", "Removed a saved wheel and its profiles.");
        return result;
    }

    public async ValueTask StartInputMonitorAsync(ulong controlSessionId, CancellationToken cancellationToken)
    {
        if (controlSessionId == 0)
        {
            throw new ArgumentOutOfRangeException(nameof(controlSessionId));
        }

        lock (controlResourceGate)
        {
            if (controlResources.InputMonitorOwner is not (0) &&
                controlResources.InputMonitorOwner != controlSessionId)
            {
                throw new InvalidOperationException("Input monitoring is already owned by another control client.");
            }

            controlResources = controlResources with { InputMonitorOwner = controlSessionId };
        }

        try
        {
            await inputMonitor.StartAsync(cancellationToken).ConfigureAwait(false);
        }
        catch
        {
            lock (controlResourceGate)
            {
                if (controlResources.InputMonitorOwner == controlSessionId)
                {
                    controlResources = controlResources with { InputMonitorOwner = 0 };
                }
            }
            throw;
        }
    }

    public InputSnapshot QueryInputSnapshot() => inputMonitor.Snapshot;

    public async ValueTask StopInputMonitorAsync(ulong controlSessionId)
    {
        bool stop;
        lock (controlResourceGate)
        {
            stop = controlResources.InputMonitorOwner == controlSessionId;
            if (stop)
            {
                controlResources = controlResources with { InputMonitorOwner = 0 };
            }
        }

        if (stop)
        {
            await inputMonitor.StopAsync().ConfigureAwait(false);
        }
    }

    public BrokerResult SetForceTest(ulong controlSessionId, ForceTestRequest request)
    {
        ArgumentNullException.ThrowIfNull(request);
        if (controlSessionId == 0 || request.Direction is < ForceTestDirection.Left or > ForceTestDirection.Right)
        {
            return BrokerResult.InvalidArgument;
        }

        if (request.Direction != ForceTestDirection.Stop)
        {
            if (!TryGetSelected(out BrokerWheelCandidate? selected, out _) ||
                selected is null || !selected.IsReady || selected.HasIdentityConflict ||
                selected.ConfigurationId != request.WheelConfigurationId)
            {
                return BrokerResult.DeviceNotReady;
            }

            lock (controlResourceGate)
            {
                if (controlResources.ForceTestOwner is not (0) &&
                    controlResources.ForceTestOwner != controlSessionId)
                {
                    return BrokerResult.OtherApplicationHasPriority;
                }

                controlResources = controlResources with { ForceTestOwner = controlSessionId };
            }
        }

        BrokerResult result = runtime.Invoke(
            () => coordinator.SetForceTest(controlSessionId, request.Direction),
            TimeSpan.FromMilliseconds(250));
        if (request.Direction == ForceTestDirection.Stop || result != BrokerResult.Ok)
        {
            lock (controlResourceGate)
            {
                if (controlResources.ForceTestOwner == controlSessionId)
                {
                    controlResources = controlResources with { ForceTestOwner = 0 };
                }
            }
        }

        return result;
    }

    public BrokerResult ResetEmergencyStop()
    {
        BrokerResult result = runtime.Invoke(
            coordinator.ResetEmergencyStop,
            TimeSpan.FromMilliseconds(250));
        if (result == BrokerResult.Ok)
        {
            diagnostics.Add("warning", "safety", "Emergency Stop was manually reset by a control client.");
        }
        return result;
    }

    public async ValueTask ReleaseControlSessionAsync(ulong controlSessionId)
    {
        await StopInputMonitorAsync(controlSessionId).ConfigureAwait(false);
        bool stopForce;
        lock (controlResourceGate)
        {
            stopForce = controlResources.ForceTestOwner == controlSessionId;
            if (stopForce)
            {
                controlResources = controlResources with { ForceTestOwner = 0 };
            }
        }

        if (stopForce)
        {
            _ = runtime.Invoke(
                () => coordinator.SetForceTest(controlSessionId, ForceTestDirection.Stop),
                TimeSpan.FromMilliseconds(250));
        }
    }

    public DiagnosticSnapshot QueryDiagnostics()
    {
        BrokerControlSnapshot state = QuerySnapshot();
        BrokerTelemetryStatus telemetry = ToStatus(runtime.Telemetry, runtime.OutputTelemetry);
        return new DiagnosticSnapshot(
            typeof(BrokerControlService).Assembly.GetName().Version?.ToString() ?? "unknown",
            Environment.OSVersion.VersionString,
            ReadMemoryIntegrityState(),
            state,
            telemetry,
            diagnostics.Snapshot().Take(32).ToArray());
    }

    public DiagnosticEventPage QueryDiagnosticEvents(DiagnosticPageRequest request)
    {
        if (request.Offset is < 0 or > DiagnosticBuffer.Capacity || request.Count is < 1 or > 32)
        {
            throw new ArgumentOutOfRangeException(nameof(request));
        }

        IReadOnlyList<DiagnosticEntry> entries = diagnostics.Snapshot();
        return new DiagnosticEventPage(
            request.Offset,
            entries.Count,
            entries.Skip(request.Offset).Take(request.Count).ToArray());
    }

    public void PrepareShutdown()
    {
        diagnostics.Add("information", "broker", "Graceful shutdown requested by the control client.");
        ControlResourceState resources;
        lock (controlResourceGate)
        {
            resources = controlResources;
            controlResources = default;
        }
        if (resources.InputMonitorOwner != 0)
        {
            inputMonitor.StopAsync().AsTask().GetAwaiter().GetResult();
        }
        runtime.Invoke(coordinator.StopAll, TimeSpan.FromMilliseconds(250));
    }

    public void CompleteShutdown() => requestShutdown();

    private IReadOnlyList<WheelControlInfo> GetWheels()
    {
        var wheels = GetConnectedWheels().ToList();
        foreach (var saved in profiles.GetWheelConfigurations())
        {
            if (wheels.Any(wheel => wheel.ConfigurationId == saved.ConfigurationId)) continue;
            WheelDefinition definition = ClassicWheelCatalog.GetDefinition(saved.Model);
            wheels.Add(new WheelControlInfo(saved.ConfigurationId, 0, saved.Model, saved.DisplayName,
                0, 0, string.Empty, 0, "selected-device-absent", false, false,
                definition.MinimumRangeDegrees, definition.MaximumRangeDegrees, definition.SteeringRange.DiscreteDegrees,
                IdentityStatus: saved.HasIdentityConflict ? WheelIdentityStatus.Conflicting : WheelIdentityStatus.Confirmed));
        }
        return wheels;
    }

    private IReadOnlyList<WheelControlInfo> GetConnectedWheels()
    {
        if (deviceManager is null)
        {
            return fakeHid
                ? [new WheelControlInfo(
                    FakeWheelId,
                    1,
                    WheelModel.DrivingForceGT,
                    "Driving Force GT (fake HID)",
                    0x1326,
                    0xC29A,
                    "fake-hid",
                    (byte)BrokerDeviceLifecycleState.Attached,
                    "fake-hid",
                    true,
                    true,
                    40,
                    900,
                    [])]
                : [];
        }

        return deviceManager.GetCandidates().Select(candidate =>
        {
            WheelDefinition definition = ClassicWheelCatalog.GetDefinition(candidate.Model);
            return new WheelControlInfo(
                candidate.ConfigurationId,
                candidate.DeviceId.Value,
                candidate.Model,
                candidate.DisplayName,
                candidate.VersionNumber,
                candidate.PresentedProductId,
                candidate.DevicePath,
                (byte)candidate.LifecycleState,
                candidate.IsSelected ? deviceManager.LastTransitionReason : "observed",
                candidate.IsSelected,
                candidate.IsReady,
                definition.MinimumRangeDegrees,
                definition.MaximumRangeDegrees,
                definition.SteeringRange.DiscreteDegrees,
                candidate.DriverService,
                candidate.DriverProvider,
                candidate.DriverInfPath,
                candidate.InputReportByteLength,
                candidate.OutputReportByteLength,
                candidate.FeatureReportByteLength,
                candidate.HasIdentityConflict ? WheelIdentityStatus.Conflicting : WheelIdentityStatus.Confirmed);
        }).ToArray();
    }

    private bool TryGetSelected(out BrokerWheelCandidate? wheel, out WheelDefinition? definition)
    {
        if (fakeHid && deviceManager is null)
        {
            wheel = new BrokerWheelCandidate(
                new WheelDeviceId(1),
                FakeWheelId,
                WheelModel.DrivingForceGT,
                "Driving Force GT (fake HID)",
                0x1326,
                0xC29A,
                "fake-hid",
                BrokerDeviceLifecycleState.Attached,
                true,
                true);
            definition = ClassicWheelCatalog.GetDefinition(WheelModel.DrivingForceGT);
            return true;
        }

        wheel = null;
        definition = null;
        return deviceManager?.TryGetSelectedWheel(out wheel, out definition) == true;
    }

    private (BrokerWheelCandidate Wheel, WheelDefinition Definition) RequireWheel(Guid configurationId)
    {
        BrokerWheelCandidate? wheel = deviceManager?.GetCandidates()
            .FirstOrDefault(value => value.ConfigurationId == configurationId);
        if (wheel is null && fakeHid && configurationId == FakeWheelId)
        {
            TryGetSelected(out wheel, out WheelDefinition? fakeDefinition);
            return (wheel!, fakeDefinition!);
        }
        if (wheel is null)
        {
            var saved = profiles.GetWheelConfigurations().FirstOrDefault(value => value.ConfigurationId == configurationId);
            if (saved.ConfigurationId == Guid.Empty)
                throw new KeyNotFoundException("Connect a wheel once before creating its profiles.");
            wheel = new BrokerWheelCandidate(default, saved.ConfigurationId, saved.Model, saved.DisplayName,
                0, 0, string.Empty, default, false, false,
                HasIdentityConflict: saved.HasIdentityConflict);
        }

        return (wheel, ClassicWheelCatalog.GetDefinition(wheel.Model));
    }

    private static void RequireUnambiguousIdentity(BrokerWheelCandidate wheel)
    {
        if (wheel.HasIdentityConflict)
        {
            throw new InvalidOperationException(
                "This wheel identity matches multiple saved configurations and is read-only until the conflict is resolved.");
        }
    }

    private void Apply(RuntimeSettings settings)
    {
        BrokerResult result = runtime.Invoke(
            () => deviceManager?.SetRuntimeSettings(settings) ?? coordinator.SetRuntimeSettings(settings),
            TimeSpan.FromMilliseconds(250));
        if (result != BrokerResult.Ok)
        {
            throw new InvalidOperationException($"The broker rejected the profile with {result}.");
        }
    }

    private static BrokerTelemetryStatus ToStatus(RuntimeTelemetry telemetry, OutputTelemetry? output) => new(
        telemetry.Ticks,
        telemetry.MissedDeadlines,
        telemetry.Overruns,
        telemetry.CommandCount,
        telemetry.MixerAllocatedBytes,
        telemetry.TicksWithAllocations,
        output?.DesiredPublications ?? 0,
        output?.BarrierPublications ?? 0,
        output?.CoalescedReports ?? 0,
        output?.HidSubmissions ?? 0,
        output?.HidCompletions ?? 0,
        output?.WriteFailures ?? 0,
        output?.MaximumQueueDepth ?? 0);

    private static bool? ReadMemoryIntegrityState()
    {
        try
        {
            using RegistryKey? key = Registry.LocalMachine.OpenSubKey(
                @"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity");
            return key?.GetValue("Enabled") is int value ? value != 0 : null;
        }
        catch (Exception exception) when (exception is SecurityException or UnauthorizedAccessException)
        {
            return null;
        }
    }

    private readonly record struct ControlResourceState(
        ulong InputMonitorOwner,
        ulong ForceTestOwner);
}
