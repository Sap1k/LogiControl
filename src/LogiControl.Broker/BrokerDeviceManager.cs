// SPDX-License-Identifier: GPL-3.0-or-later

using System.ComponentModel;
using LogiControl.Hid;
using LogiControl.Protocol;

namespace LogiControl.Broker;

public enum BrokerDeviceLifecycleState
{
    Absent,
    Observed,
    Identified,
    Calibrating,
    Switching,
    AwaitingNativeMode,
    NativeModeReady,
    Attached,
    Faulted,
    WaitingForPower,
}

public sealed record BrokerDeviceManagerOptions(
    TimeSpan RescanDebounce,
    TimeSpan NativeModeTimeout,
    TimeSpan CalibrationTimeout,
    TimeSpan NativeModeSettleDelay,
    TimeSpan OutputReadyTimeout)
{
    public TimeSpan PowerRetryDelay { get; init; } = TimeSpan.FromSeconds(1);

    public static BrokerDeviceManagerOptions Default { get; } = new(
        TimeSpan.FromMilliseconds(200),
        TimeSpan.FromSeconds(10),
        TimeSpan.FromSeconds(15),
        TimeSpan.FromMilliseconds(250),
        TimeSpan.FromSeconds(1));
}

public sealed class BrokerDeviceManager
{
    private readonly IHidDeviceEnumerator enumerator;
    private readonly IHidNotificationSource notifications;
    private readonly IHidTransportFactory transportFactory;
    private readonly IHidCalibrationMonitor calibrationMonitor;
    private readonly BrokerSessionCoordinator coordinator;
    private readonly EffectRuntime runtime;
    private readonly SwitchableForceFeedbackOutputSink output;
    private readonly BrokerDeviceManagerOptions options;
    private readonly bool profileEvents;
    private readonly Func<Guid, WheelModel, string, RuntimeSettings>? defaultSettingsProvider;
    private readonly Func<WheelModel, ushort, string, IReadOnlyList<string>, WheelConfigurationResolution>?
        wheelConfigurationResolver;
    private readonly DiagnosticBuffer? diagnostics;
    private readonly SemaphoreSlim scanGate = new(1, 1);
    private readonly object candidateGate = new();
    private readonly Dictionary<WheelDeviceId, ConnectionAttemptState> connectionAttempts = [];
    private readonly Dictionary<WheelDeviceId, PhysicalWheelRecord> physicalWheels = [];
    private readonly Dictionary<WheelDeviceId, RuntimeSettings> settingsByIdentity = [];
    private DiscoveredCandidate[] candidates = [];
    private ulong nextDeviceId = 1;
    private long selectionRevision;
    private CancellationTokenSource? activeTransition;
    private WheelDeviceId pinnedDeviceId;
    private WheelDeviceId selectedDeviceId;
    private DeviceLifecycle lifecycle = new(BrokerDeviceLifecycleState.Absent, "initial");
    private DeviceAttachment? attachment;

    public BrokerDeviceManager(
        IHidDeviceEnumerator enumerator,
        IHidNotificationSource notifications,
        IHidTransportFactory transportFactory,
        IHidCalibrationMonitor calibrationMonitor,
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        SwitchableForceFeedbackOutputSink output,
        BrokerDeviceManagerOptions? options = null,
        bool profileEvents = false,
        Func<Guid, WheelModel, string, RuntimeSettings>? defaultSettingsProvider = null,
        Func<WheelModel, ushort, string, IReadOnlyList<string>, WheelConfigurationResolution>?
            wheelConfigurationResolver = null,
        DiagnosticBuffer? diagnostics = null)
    {
        this.enumerator = enumerator ?? throw new ArgumentNullException(nameof(enumerator));
        this.notifications = notifications ?? throw new ArgumentNullException(nameof(notifications));
        this.transportFactory = transportFactory ?? throw new ArgumentNullException(nameof(transportFactory));
        this.calibrationMonitor = calibrationMonitor ?? throw new ArgumentNullException(nameof(calibrationMonitor));
        this.coordinator = coordinator ?? throw new ArgumentNullException(nameof(coordinator));
        this.runtime = runtime ?? throw new ArgumentNullException(nameof(runtime));
        this.output = output ?? throw new ArgumentNullException(nameof(output));
        this.options = options ?? BrokerDeviceManagerOptions.Default;
        this.profileEvents = profileEvents;
        this.defaultSettingsProvider = defaultSettingsProvider;
        this.wheelConfigurationResolver = wheelConfigurationResolver;
        this.diagnostics = diagnostics;
    }

    public BrokerDeviceLifecycleState State => Volatile.Read(ref lifecycle).Phase;

    public string LastTransitionReason => Volatile.Read(ref lifecycle).Reason;

    public bool IsDeviceReady => Volatile.Read(ref attachment) is { Ready: true } && output.IsAttached;

    public bool IsAutomaticSelection
    {
        get
        {
            lock (candidateGate)
            {
                return pinnedDeviceId == WheelDeviceId.Automatic;
            }
        }
    }

    public IReadOnlyList<BrokerWheelCandidate> GetCandidates()
    {
        lock (candidateGate)
        {
            return candidates.Select(candidate => new BrokerWheelCandidate(
                candidate.Id,
                physicalWheels[candidate.Id].ConfigurationId,
                candidate.Identity.Definition.Model,
                candidate.Identity.Definition.DisplayName,
                candidate.Device.VersionNumber,
                candidate.Device.ProductId,
                candidate.Device.DevicePath,
                candidate.Id == selectedDeviceId ? State : BrokerDeviceLifecycleState.Observed,
                candidate.Id == selectedDeviceId,
                candidate.Id == selectedDeviceId && IsDeviceReady,
                candidate.Device.DriverService,
                candidate.Device.DriverProvider,
                candidate.Device.DriverInfPath,
                candidate.Device.InputReportByteLength,
                candidate.Device.OutputReportByteLength,
                candidate.Device.FeatureReportByteLength,
                candidate.IsAmbiguous)).ToArray();
        }
    }

    public BrokerResult RemoveDisconnectedWheelConfiguration(Guid configurationId, Func<Guid, bool> removeConfiguration)
    {
        ArgumentNullException.ThrowIfNull(removeConfiguration);
        // Do not race discovery, a presentation switch, or detach. Never wait on the effect thread.
        if (!scanGate.Wait(0)) return BrokerResult.InvalidArgument;
        try
        {
            lock (candidateGate)
            {
                WheelDeviceId[] ids = physicalWheels.Values
                    .Where(wheel => wheel.ConfigurationId == configurationId).Select(wheel => wheel.Id).ToArray();
                if (candidates.Any(candidate => ids.Contains(candidate.Id)) ||
                    Volatile.Read(ref attachment) is { } current && ids.Contains(current.DeviceId))
                    return BrokerResult.InvalidArgument;
                if (!removeConfiguration(configurationId)) return BrokerResult.InvalidArgument;
                foreach (WheelDeviceId id in ids)
                {
                    physicalWheels.Remove(id);
                    settingsByIdentity.Remove(id);
                    connectionAttempts.Remove(id);
                    if (pinnedDeviceId == id) pinnedDeviceId = WheelDeviceId.Automatic;
                    if (selectedDeviceId == id) selectedDeviceId = WheelDeviceId.Automatic;
                }
                return BrokerResult.Ok;
            }
        }
        finally
        {
            scanGate.Release();
        }
    }

    public bool TryGetSelectedWheel(out BrokerWheelCandidate? candidate, out WheelDefinition? definition)
    {
        lock (candidateGate)
        {
            DiscoveredCandidate? selected = candidates.FirstOrDefault(value => value.Id == selectedDeviceId);
            if (selected is null)
            {
                candidate = null;
                definition = null;
                return false;
            }

            candidate = new BrokerWheelCandidate(
                selected.Id,
                physicalWheels[selected.Id].ConfigurationId,
                selected.Identity.Definition.Model,
                selected.Identity.Definition.DisplayName,
                selected.Device.VersionNumber,
                selected.Device.ProductId,
                selected.Device.DevicePath,
                State,
                true,
                IsDeviceReady,
                selected.Device.DriverService,
                selected.Device.DriverProvider,
                selected.Device.DriverInfPath,
                selected.Device.InputReportByteLength,
                selected.Device.OutputReportByteLength,
                selected.Device.FeatureReportByteLength,
                selected.IsAmbiguous);
            definition = selected.Identity.Definition;
            return true;
        }
    }

    public bool TryGetSelectedDevice(out HidDeviceSnapshot? device)
    {
        lock (candidateGate)
        {
            device = candidates.FirstOrDefault(value => value.Id == selectedDeviceId)?.Device;
            return device is not null;
        }
    }

    public bool CanBindPath(string devicePath)
    {
        if (string.IsNullOrWhiteSpace(devicePath) || !IsDeviceReady)
        {
            return false;
        }

        lock (candidateGate)
        {
            return selectedDeviceId != WheelDeviceId.Automatic &&
                string.Equals(Volatile.Read(ref attachment)?.DevicePath, devicePath, StringComparison.OrdinalIgnoreCase);
        }
    }

    public async Task<bool> SelectAsync(
        WheelDeviceId deviceId,
        CancellationToken cancellationToken = default)
    {
        bool changesSelection;
        CancellationTokenSource? superseded = null;
        lock (candidateGate)
        {
            if (deviceId != WheelDeviceId.Automatic && candidates.All(candidate => candidate.Id != deviceId))
            {
                return false;
            }

            changesSelection = pinnedDeviceId != deviceId ||
                deviceId != WheelDeviceId.Automatic && selectedDeviceId != deviceId;
            pinnedDeviceId = deviceId;
            if (changesSelection)
            {
                selectionRevision++;
                MarkAttachmentNotReady();
                superseded = activeTransition;
            }
        }

        superseded?.Cancel();
        await scanGate.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            if (changesSelection)
            {
                await DetachCurrentAsync("selection-changed").ConfigureAwait(false);
            }

            await RunScanTransitionAsync(cancellationToken).ConfigureAwait(false);
        }
        finally
        {
            scanGate.Release();
        }

        return true;
    }

    public async Task RunAsync(CancellationToken cancellationToken)
    {
        await using IAsyncEnumerator<HidDeviceChange> watcher =
            notifications.WatchAsync(cancellationToken).GetAsyncEnumerator(cancellationToken);
        Task<bool> notification = watcher.MoveNextAsync().AsTask();
        Task<CoalescingHidOutputPump> deviceFault = output.WaitForDeviceFaultAsync(cancellationToken).AsTask();
        try
        {
            await ScanOnceAsync(cancellationToken).ConfigureAwait(false);
            while (!cancellationToken.IsCancellationRequested)
            {
                Task retry = CreatePowerRetryTask(cancellationToken);
                Task completed = await Task.WhenAny(notification, deviceFault, retry)
                    .WaitAsync(cancellationToken).ConfigureAwait(false);
                if (completed == deviceFault)
                {
                    CoalescingHidOutputPump failedPump = await deviceFault.ConfigureAwait(false);
                    await HandleOutputFaultAsync(failedPump).ConfigureAwait(false);
                    deviceFault = output.WaitForDeviceFaultAsync(cancellationToken).AsTask();
                }
                else if (completed == notification)
                {
                    if (!await notification.ConfigureAwait(false))
                    {
                        break;
                    }

                    notification = watcher.MoveNextAsync().AsTask();
                }

                if (completed != retry)
                {
                    await Task.Delay(options.RescanDebounce, cancellationToken).ConfigureAwait(false);
                }
                await ScanOnceAsync(cancellationToken).ConfigureAwait(false);
            }
        }
        finally
        {
            await DetachCurrentAsync("broker-shutdown").ConfigureAwait(false);
        }
    }

    private Task CreatePowerRetryTask(CancellationToken cancellationToken)
    {
        long now = Environment.TickCount64;
        long delay;
        lock (candidateGate)
        {
            long next = connectionAttempts.Values
                .Where(static attempt => attempt.Phase == ConnectionAttemptPhase.WaitingForPower)
                .Select(static attempt => attempt.RetryAfterTick)
                .DefaultIfEmpty(long.MaxValue)
                .Min();
            delay = next == long.MaxValue ? Timeout.Infinite : Math.Max(0, next - now);
        }

        return Task.Delay(delay > int.MaxValue ? Timeout.Infinite : (int)delay, cancellationToken);
    }

    public async Task ScanOnceAsync(CancellationToken cancellationToken = default)
    {
        await scanGate.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            await RunScanTransitionAsync(cancellationToken).ConfigureAwait(false);
        }
        finally
        {
            scanGate.Release();
        }
    }

    public BrokerResult SetRuntimeSettings(RuntimeSettings settings)
    {
        if (!EffectDefinitionValidator.TryValidate(settings, out _))
        {
            return BrokerResult.InvalidArgument;
        }

        lock (candidateGate)
        {
            DiscoveredCandidate? selected = candidates.FirstOrDefault(candidate => candidate.Id == selectedDeviceId);
            if (selected is not null && !selected.Identity.Definition.SteeringRange.Supports(settings.RangeDegrees))
            {
                return BrokerResult.InvalidArgument;
            }

            BrokerResult result = coordinator.SetRuntimeSettings(settings);
            if (result != BrokerResult.Ok)
            {
                return result;
            }

            if (selected is not null)
            {
                settingsByIdentity[selected.Id] = settings;
                DeviceAttachment? current = Volatile.Read(ref attachment);
                if (selected.Id == current?.DeviceId && IsDeviceReady)
                {
                    foreach (byte[] report in current.Protocol.CreateRangeReports(settings.RangeDegrees))
                    {
                        output.PublishBarrier(report);
                    }
                }
            }

            return BrokerResult.Ok;
        }
    }

    private async Task RunScanTransitionAsync(CancellationToken cancellationToken)
    {
        using TransitionLease transition = BeginTransition(cancellationToken);
        try
        {
            await ScanOnceCoreAsync(transition).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (transition.IsSuperseded)
        {
        }
        finally
        {
            lock (candidateGate)
            {
                if (ReferenceEquals(activeTransition, transition.Source))
                {
                    activeTransition = null;
                }
            }
        }
    }

    private TransitionLease BeginTransition(CancellationToken cancellationToken)
    {
        lock (candidateGate)
        {
            var source = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            activeTransition = source;
            return new TransitionLease(this, selectionRevision, source);
        }
    }

    private async Task ScanOnceCoreAsync(TransitionLease transition)
    {
        transition.ThrowIfInvalid();
        IReadOnlyList<HidDeviceSnapshot> all = await enumerator.EnumerateAsync(transition.Token).ConfigureAwait(false);
        transition.ThrowIfInvalid();
        HidDeviceSnapshot[] logitechJoysticks = all
            .Where(static device => device.VendorId == ClassicWheelCatalog.LogitechVendorId && device.IsJoystick)
            .ToArray();
        LogUnknownCompatibilityPresentations(logitechJoysticks);
        DiscoveredCandidate[] discovered = CreatePhysicalCandidates(logitechJoysticks);
        WheelDeviceId pin;
        lock (candidateGate)
        {
            candidates = discovered;
            HashSet<WheelDeviceId> present = discovered.Select(static candidate => candidate.Id).ToHashSet();
            foreach (WheelDeviceId missing in connectionAttempts.Keys.Where(id => !present.Contains(id)).ToArray())
            {
                connectionAttempts.Remove(missing);
            }
            pin = pinnedDeviceId;
        }

        DiscoveredCandidate? selected = pin == WheelDeviceId.Automatic
            ? discovered.Length == 1 ? discovered[0] : null
            : discovered.FirstOrDefault(candidate => candidate.Id == pin);
        if (selected is null)
        {
            lock (candidateGate)
            {
                selectedDeviceId = pin == WheelDeviceId.Automatic ? WheelDeviceId.Automatic : pin;
            }

            await DetachCurrentAsync(discovered.Length > 1 && pin == WheelDeviceId.Automatic
                ? "selection-required"
                : pin != WheelDeviceId.Automatic ? "selected-device-absent" : "device-absent").ConfigureAwait(false);
            if (discovered.Length == 0 || pin != WheelDeviceId.Automatic)
            {
                if (discovered.Length == 0)
                {
                    connectionAttempts.Clear();
                }

                SetState(BrokerDeviceLifecycleState.Absent,
                    pin == WheelDeviceId.Automatic ? "no-supported-wheel" : "selected-device-absent");
            }
            else
            {
                SetState(BrokerDeviceLifecycleState.Observed, "selection-required");
            }

            return;
        }

        if (selected.IsAmbiguous)
        {
            await DetachCurrentAsync("ambiguous-physical-correlation").ConfigureAwait(false);
            SetState(BrokerDeviceLifecycleState.Observed, "ambiguous-physical-correlation");
            return;
        }

        lock (candidateGate)
        {
            selectedDeviceId = selected.Id;
        }

        if (Volatile.Read(ref attachment) is { } attached && attached.DeviceId != selected.Id)
        {
            await DetachCurrentAsync("selection-changed").ConfigureAwait(false);
        }

        HidDeviceSnapshot selectedDevice = selected.Device;
        WheelIdentity selectedIdentity = selected.Identity;
        if (selectedIdentity.IsPreferredMode)
        {
            HidDeviceSnapshot native = selectedDevice;
            if (IsDeviceReady && string.Equals(
                    Volatile.Read(ref attachment)?.DevicePath, native.DevicePath, StringComparison.OrdinalIgnoreCase))
            {
                return;
            }

            await AttachNativeDeviceAsync(
                native, selectedIdentity, selected.Id,
                "already-preferred", false, transition).ConfigureAwait(false);
            return;
        }

        HidDeviceSnapshot source = selectedDevice;
        SetState(BrokerDeviceLifecycleState.Observed, "compatibility-device-observed");
        SetState(BrokerDeviceLifecycleState.Identified, "revision-identified-classic-wheel");
        lock (candidateGate)
        {
            if (connectionAttempts.TryGetValue(selected.Id, out ConnectionAttemptState attempt) &&
                (attempt.Phase is ConnectionAttemptPhase.ModeSwitchCommitted or ConnectionAttemptPhase.Calibrating or ConnectionAttemptPhase.Attached ||
                 attempt.Phase == ConnectionAttemptPhase.WaitingForPower && Environment.TickCount64 < attempt.RetryAfterTick))
            {
                return;
            }

            connectionAttempts[selected.Id] = new(ConnectionAttemptPhase.Calibrating, long.MaxValue);
        }

        await SwitchAndAttachAsync(
            source, selectedIdentity, selected.Id, transition).ConfigureAwait(false);
    }

    private async Task SwitchAndAttachAsync(
        HidDeviceSnapshot source,
        WheelIdentity identity,
        WheelDeviceId deviceId,
        TransitionLease transition)
    {
        transition.ThrowIfInvalid();
        IReadOnlyList<ModeSwitchStep> steps = identity.Definition.PreferredModeSwitch.Steps;
        if (source.OutputReportByteLength != identity.Presentation.ReportLayout.OutputReportByteLength)
        {
            SetState(BrokerDeviceLifecycleState.Faulted, "unexpected-presentation-output-report-length");
            return;
        }

        SetState(BrokerDeviceLifecycleState.Calibrating, "waiting-for-power-on-calibration");
        try
        {
            _ = await calibrationMonitor.WaitForCompletionAsync(
                source, options.CalibrationTimeout, transition.Token).ConfigureAwait(false);
            transition.ThrowIfInvalid();
        }
        catch (TimeoutException)
        {
            lock (candidateGate)
            {
                connectionAttempts[deviceId] = new(
                    ConnectionAttemptPhase.WaitingForPower,
                    Environment.TickCount64 + Math.Max(1, (long)options.PowerRetryDelay.TotalMilliseconds));
            }
            SetState(BrokerDeviceLifecycleState.WaitingForPower, "waiting-for-wheel-power");
            return;
        }
        catch (Exception exception) when (exception is not OperationCanceledException)
        {
            lock (candidateGate)
            {
                connectionAttempts[deviceId] = new(ConnectionAttemptPhase.ModeSwitchCommitted, long.MaxValue);
            }
            SetState(BrokerDeviceLifecycleState.Faulted, $"power-on-calibration-failed:{exception.GetType().Name}");
            return;
        }

        byte[][] reports = steps
            .Select(step => HidOutputReportFormatter.FormatCommand(
                step.Command, step.ReportId, source.OutputReportByteLength))
            .ToArray();
        SetState(BrokerDeviceLifecycleState.Switching, "sending-preferred-mode-sequence");
        lock (candidateGate)
        {
            connectionAttempts[deviceId] = new(ConnectionAttemptPhase.ModeSwitchCommitted, long.MaxValue);
        }
        transition.ThrowIfInvalid();
        await using (IHidTransport transport = transportFactory.OpenForOutput(source))
        {
            for (int index = 0; index < reports.Length; index++)
            {
                transition.ThrowIfInvalid();
                try
                {
                    await transport.SetOutputReportAsync(reports[index], transition.Token).ConfigureAwait(false);
                }
                catch (Win32Exception exception) when (
                    steps[index].DetachExpected && IsExpectedDetachError(exception.NativeErrorCode))
                {
                }
            }
        }

        SetState(BrokerDeviceLifecycleState.AwaitingNativeMode, $"waiting-for-{identity.Definition.PreferredProductId:X4}");
        long started = Environment.TickCount64;
        while (TimeSpan.FromMilliseconds(Environment.TickCount64 - started) < options.NativeModeTimeout)
        {
            await Task.Delay(options.RescanDebounce, transition.Token).ConfigureAwait(false);
            transition.ThrowIfInvalid();
            IReadOnlyList<HidDeviceSnapshot> devices = await enumerator.EnumerateAsync(transition.Token).ConfigureAwait(false);
            transition.ThrowIfInvalid();
            HidDeviceSnapshot[] candidates = devices
                .Where(device => IsPreferredPresentationOf(device, identity.Definition))
                .Where(device => Correlates(source, device))
                .ToArray();
            if (candidates.Length == 1)
            {
                ObservePresentation(deviceId, candidates[0]);
                await AttachNativeDeviceAsync(
                    candidates[0],
                    new WheelIdentity(identity.Definition, identity.Definition.PreferredPresentation,
                        candidates[0].VendorId, candidates[0].VersionNumber),
                    deviceId,
                    CorrelationMethod(source, candidates[0]), true, transition).ConfigureAwait(false);
                return;
            }

            if (candidates.Length > 1)
            {
                SetState(BrokerDeviceLifecycleState.Faulted, "ambiguous-native-mode-correlation");
                return;
            }
        }

        SetState(BrokerDeviceLifecycleState.Faulted, "native-mode-timeout");
    }

    private async Task AttachNativeDeviceAsync(
        HidDeviceSnapshot device,
        WheelIdentity identity,
        WheelDeviceId deviceId,
        string correlation,
        bool settleAfterNativeSwitch,
        TransitionLease transition)
    {
        transition.ThrowIfInvalid();
        MarkAttachmentNotReady();
        SetState(BrokerDeviceLifecycleState.NativeModeReady, correlation);
        var protocol = new ClassicWheelProtocol(identity.Definition);
        if (device.OutputReportByteLength != protocol.ReportLength ||
            device.OutputReportByteLength != identity.Presentation.ReportLayout.OutputReportByteLength)
        {
            SetState(BrokerDeviceLifecycleState.Faulted, "unexpected-native-output-report-length");
            return;
        }

        if (settleAfterNativeSwitch)
        {
            await Task.Delay(options.NativeModeSettleDelay, transition.Token).ConfigureAwait(false);
            transition.ThrowIfInvalid();
        }

        await DetachCurrentAsync("replace-device").ConfigureAwait(false);
        transition.ThrowIfInvalid();
        IHidTransport? transport = null;
        CoalescingHidOutputPump? pump = null;
        bool pumpAttached = false;
        try
        {
            RuntimeSettings remembered;
            lock (candidateGate)
            {
                if (!settingsByIdentity.TryGetValue(deviceId, out remembered))
                {
                    Guid configurationId = physicalWheels[deviceId].ConfigurationId;
                    remembered = defaultSettingsProvider?.Invoke(
                        configurationId,
                        identity.Definition.Model,
                        identity.Definition.DisplayName) ?? RuntimeSettings.Default;
                    settingsByIdentity[deviceId] = remembered;
                }
            }

            if (!protocol.IsRangeSupported(remembered.RangeDegrees))
            {
                SetState(BrokerDeviceLifecycleState.Faulted, "remembered-steering-range-unsupported");
                return;
            }

            transition.ThrowIfInvalid();
            runtime.Invoke(
                () => _ = coordinator.SetRuntimeSettings(remembered),
                options.OutputReadyTimeout);
            transition.ThrowIfInvalid();
            transport = transportFactory.OpenForOutput(device);
            await InitializeNativeOutputAsync(transport, protocol, transition).ConfigureAwait(false);
            transition.ThrowIfInvalid();
            pump = new CoalescingHidOutputPump(transport, profileEvents: profileEvents, protocol: protocol);
            transport = null;
            transition.ThrowIfInvalid();
            runtime.Invoke(() =>
            {
                transition.ThrowIfInvalid();
                output.Attach(pump);
                pumpAttached = true;
                runtime.ResetOutputPolicyForAttach(protocol);
            }, options.OutputReadyTimeout);

            RuntimeSettings settings = coordinator.RuntimeSettings;
            var finalAutocenter = new byte[protocol.ReportLength];
            if (settings.IdleAutocenter > 0 && !coordinator.IsEmergencyStopLatched)
            {
                protocol.WriteEnableAutocenter(finalAutocenter);
            }
            else
            {
                protocol.WriteDisableAutocenter(finalAutocenter);
            }

            using var readyTimeout = new CancellationTokenSource(options.OutputReadyTimeout);
            using var readyLinked = CancellationTokenSource.CreateLinkedTokenSource(
                transition.Token, readyTimeout.Token);
            transition.ThrowIfInvalid();
            await pump.PublishBarrierAndWaitAsync(finalAutocenter, readyLinked.Token).ConfigureAwait(false);
            transition.ThrowIfInvalid();
            lock (candidateGate)
            {
                int index = Array.FindIndex(candidates, candidate => candidate.Id == deviceId);
                if (index >= 0)
                {
                    candidates[index] = new DiscoveredCandidate(deviceId, device, identity, false);
                }
            }

            transition.ThrowIfInvalid();
            Volatile.Write(ref attachment, new DeviceAttachment(deviceId, device.DevicePath, protocol, pump, true));
            SetState(BrokerDeviceLifecycleState.Attached, "managed-broker-output-ready");
            lock (candidateGate)
            {
                connectionAttempts[deviceId] = new(ConnectionAttemptPhase.Attached, long.MaxValue);
            }
        }
        catch (OperationCanceledException) when (transition.IsSuperseded)
        {
            await CleanupPartialAttachAsync(pump, pumpAttached, protocol).ConfigureAwait(false);
            throw;
        }
        catch (Exception exception) when (exception is not OperationCanceledException)
        {
            await CleanupPartialAttachAsync(pump, pumpAttached, protocol).ConfigureAwait(false);
            SetState(BrokerDeviceLifecycleState.Faulted, $"broker-attach-failed:{exception.GetType().Name}");
        }
        catch (OperationCanceledException)
        {
            await CleanupPartialAttachAsync(pump, pumpAttached, protocol).ConfigureAwait(false);
            throw;
        }
        finally
        {
            if (transport is not null)
            {
                var stopAll = new byte[protocol.ReportLength];
                protocol.WriteStopAll(stopAll);
                try
                {
                    using var timeout = new CancellationTokenSource(options.OutputReadyTimeout);
                    await transport.WriteOutputReportAsync(stopAll, timeout.Token).ConfigureAwait(false);
                }
                catch (Exception exception) when (exception is IOException or TimeoutException or OperationCanceledException or ObjectDisposedException)
                {
                }

                await transport.DisposeAsync().ConfigureAwait(false);
            }
        }
    }

    private async Task InitializeNativeOutputAsync(
        IHidTransport transport,
        ClassicWheelProtocol protocol,
        TransitionLease transition)
    {
        RuntimeSettings settings = coordinator.RuntimeSettings;
        var report = new byte[protocol.ReportLength];
        protocol.WriteStopAll(report);
        transition.ThrowIfInvalid();
        await transport.WriteOutputReportAsync(report, transition.Token).ConfigureAwait(false);
        protocol.WriteDisableAutocenter(report);
        transition.ThrowIfInvalid();
        await transport.WriteOutputReportAsync(report, transition.Token).ConfigureAwait(false);
        foreach (byte[] range in protocol.CreateRangeReports(settings.RangeDegrees))
        {
            transition.ThrowIfInvalid();
            await transport.WriteOutputReportAsync(range, transition.Token).ConfigureAwait(false);
        }

        protocol.WriteAutocenterParameters(report, settings.IdleAutocenter);
        transition.ThrowIfInvalid();
        await transport.WriteOutputReportAsync(report, transition.Token).ConfigureAwait(false);
    }

    private async Task CleanupPartialAttachAsync(
        CoalescingHidOutputPump? pump,
        bool pumpAttached,
        ClassicWheelProtocol protocol)
    {
        MarkAttachmentNotReady();
        CoalescingHidOutputPump? owned = pump;
        if (pumpAttached)
        {
            try
            {
                owned = runtime.Invoke(() => output.Detach(), options.OutputReadyTimeout) ?? pump;
            }
            catch (TimeoutException)
            {
                owned = output.Detach() ?? pump;
            }
        }

        if (owned is null)
        {
            return;
        }

        var stopAll = new byte[protocol.ReportLength];
        protocol.WriteStopAll(stopAll);
        try
        {
            using var timeout = new CancellationTokenSource(options.OutputReadyTimeout);
            await owned.PublishBarrierAndWaitAsync(stopAll, timeout.Token).ConfigureAwait(false);
        }
        catch (Exception exception) when (exception is IOException or TimeoutException or OperationCanceledException or ObjectDisposedException)
        {
        }
        finally
        {
            owned.Dispose();
        }
    }

    private async Task HandleOutputFaultAsync(CoalescingHidOutputPump failedPump)
    {
        await scanGate.WaitAsync().ConfigureAwait(false);
        try
        {
            DeviceAttachment? failedAttachment = Volatile.Read(ref attachment);
            if (!ReferenceEquals(failedAttachment?.Pump, failedPump))
            {
                failedPump.Dispose();
                return;
            }

            Volatile.Write(ref attachment, null);
            WheelDeviceId failedDeviceId = failedAttachment.DeviceId;
            try
            {
                runtime.Invoke(() =>
                {
                    if (failedDeviceId != WheelDeviceId.Automatic)
                    {
                        lock (candidateGate)
                        {
                            settingsByIdentity[failedDeviceId] = coordinator.RuntimeSettings;
                        }
                    }

                    coordinator.DeviceRemoved();
                }, options.OutputReadyTimeout);
            }
            catch (TimeoutException)
            {
            }

            failedPump.Dispose();
            SetState(BrokerDeviceLifecycleState.Faulted, "continuous-output-fault");
        }
        finally
        {
            scanGate.Release();
        }
    }

    private async Task DetachCurrentAsync(string reason)
    {
        DeviceAttachment? current = Volatile.Read(ref attachment);
        MarkAttachmentNotReady();
        CoalescingHidOutputPump? logicalPump = current?.Pump;
        if (!output.IsAttached && current is null)
        {
            return;
        }

        try
        {
            runtime.Invoke(() =>
            {
                if (current is not null)
                {
                    lock (candidateGate)
                    {
                        settingsByIdentity[current.DeviceId] = coordinator.RuntimeSettings;
                    }
                }

                coordinator.DeviceRemoved();
            }, options.OutputReadyTimeout);
        }
        catch (TimeoutException)
        {
        }

        CoalescingHidOutputPump? pump;
        try
        {
            pump = runtime.Invoke(() => output.Detach(), options.OutputReadyTimeout) ?? logicalPump;
        }
        catch (TimeoutException)
        {
            pump = output.Detach() ?? logicalPump;
        }

        Volatile.Write(ref attachment, null);

        if (pump is not null)
        {
            try
            {
                if (pump.Failure is null)
                {
                    ClassicWheelProtocol protocol = current?.Protocol ?? ClassicWheelProtocol.Default;
                    var stopAll = new byte[protocol.ReportLength];
                    protocol.WriteStopAll(stopAll);
                    using var timeout = new CancellationTokenSource(options.OutputReadyTimeout);
                    await pump.PublishBarrierAndWaitAsync(stopAll, timeout.Token).ConfigureAwait(false);
                }
            }
            catch (Exception exception) when (exception is IOException or TimeoutException or OperationCanceledException or ObjectDisposedException)
            {
            }
            finally
            {
                pump.Dispose();
            }
        }

        Volatile.Write(ref attachment, null);
        SetState(State, reason);
    }

    private async Task FaultAndDetachAsync(string reason)
    {
        await DetachCurrentAsync(reason).ConfigureAwait(false);
        SetState(BrokerDeviceLifecycleState.Faulted, reason);
    }

    private void SetState(BrokerDeviceLifecycleState state, string reason)
    {
        DeviceLifecycle previousState = Interlocked.Exchange(ref lifecycle, new DeviceLifecycle(state, reason));
        BrokerDeviceLifecycleState previous = previousState.Phase;
        if (previous != state)
        {
            BrokerEventSource.Log.DeviceLifecycle(previous.ToString(), state.ToString(), reason);
            diagnostics?.Add(
                state == BrokerDeviceLifecycleState.Faulted ? "error" : "information",
                "wheel-lifecycle",
                $"{previous} -> {state}: {reason}");
        }
    }

    private void MarkAttachmentNotReady()
    {
        DeviceAttachment? current = Volatile.Read(ref attachment);
        if (current is not null && current.Ready)
        {
            Interlocked.CompareExchange(ref attachment, current with { Ready = false }, current);
        }
    }

    private static bool IsPreferredPresentationOf(HidDeviceSnapshot device, WheelDefinition definition) =>
        device.VendorId == ClassicWheelCatalog.LogitechVendorId &&
        device.ProductId == definition.PreferredProductId &&
        definition.MatchesRevision(device.VersionNumber);

    private static bool Correlates(HidDeviceSnapshot source, HidDeviceSnapshot candidate) =>
        source.ContainerId is not null && candidate.ContainerId == source.ContainerId ||
        source.EffectiveLocationPaths.Intersect(candidate.EffectiveLocationPaths, StringComparer.OrdinalIgnoreCase).Any() ||
        !string.IsNullOrWhiteSpace(source.ParentInstanceId) &&
        string.Equals(source.ParentInstanceId, candidate.ParentInstanceId, StringComparison.OrdinalIgnoreCase);

    private static string CorrelationMethod(HidDeviceSnapshot source, HidDeviceSnapshot candidate) =>
        source.ContainerId is not null && candidate.ContainerId == source.ContainerId ? "container-id" :
        source.EffectiveLocationPaths.Intersect(candidate.EffectiveLocationPaths, StringComparer.OrdinalIgnoreCase).Any()
            ? "location-path" : "parent-instance";

    private void LogUnknownCompatibilityPresentations(IEnumerable<HidDeviceSnapshot> devices)
    {
        foreach (HidDeviceSnapshot device in devices.Where(static device =>
                     device.ProductId == ClassicWheelCatalog.CompatibilityProductId &&
                     !ClassicWheelCatalog.TryIdentify(
                         device.VendorId, device.ProductId, device.VersionNumber, out _)))
        {
            BrokerEventSource.Log.ReadOnlyPresentation(
                device.ProductId.ToString("X4", System.Globalization.CultureInfo.InvariantCulture),
                device.VersionNumber.ToString("X4", System.Globalization.CultureInfo.InvariantCulture),
                "unknown-c294-revision");
        }
    }

    private DiscoveredCandidate[] CreatePhysicalCandidates(IEnumerable<HidDeviceSnapshot> devices)
    {
        var presentations = new List<PresentationCandidate>();
        foreach (HidDeviceSnapshot device in devices
                     .DistinctBy(static device => device.DevicePath, StringComparer.OrdinalIgnoreCase))
        {
            if (ClassicWheelCatalog.TryIdentify(
                    device.VendorId, device.ProductId, device.VersionNumber, out WheelIdentity? identity) &&
                identity is not null)
            {
                presentations.Add(new PresentationCandidate(device, identity));
            }
        }

        var groups = new List<List<PresentationCandidate>>();
        foreach (PresentationCandidate presentation in presentations)
        {
            int[] matches = groups
                .Select((group, index) => (group, index))
                .Where(value => value.group.Any(existing => SamePhysicalEvidence(existing.Device, presentation.Device)))
                .Select(static value => value.index)
                .ToArray();
            if (matches.Length == 0)
            {
                groups.Add([presentation]);
                continue;
            }

            List<PresentationCandidate> target = groups[matches[0]];
            target.Add(presentation);
            for (int index = matches.Length - 1; index > 0; index--)
            {
                target.AddRange(groups[matches[index]]);
                groups.RemoveAt(matches[index]);
            }
        }

        lock (candidateGate)
        {
            var discovered = new List<DiscoveredCandidate>(groups.Count);
            foreach (List<PresentationCandidate> group in groups)
            {
                PresentationCandidate first = group[0];
                PhysicalWheelRecord[] registryMatches = physicalWheels.Values
                    .Where(record => group.Any(presentation => record.Matches(presentation)))
                    .ToArray();
                bool registryAmbiguous = registryMatches.Length > 1;
                bool ambiguous = registryAmbiguous || registryMatches.Any(static value => value.HasConfigurationConflict);
                PhysicalWheelRecord record;
                if (registryMatches.Length == 0)
                {
                    var id = new WheelDeviceId(nextDeviceId++);
                    WheelConfigurationResolution resolution = wheelConfigurationResolver?.Invoke(
                        first.Identity.Definition.Model,
                        first.Device.VersionNumber,
                        first.Identity.Definition.DisplayName,
                        PersistentAliases(group)) ?? new WheelConfigurationResolution(Guid.NewGuid(), false);
                    record = new PhysicalWheelRecord(
                        id,
                        resolution.ConfigurationId,
                        first.Identity.Definition.Model,
                        first.Device.VersionNumber,
                        resolution.IsAmbiguous);
                    physicalWheels.Add(id, record);
                    ambiguous |= resolution.IsAmbiguous;
                }
                else
                {
                    record = registryMatches.OrderBy(static value => value.Id.Value).First();
                }

                if (!registryAmbiguous && (registryMatches.Length == 0 || !ambiguous))
                {
                    foreach (PresentationCandidate presentation in group)
                    {
                        record.Absorb(presentation.Device);
                    }
                }

                (PresentationCandidate representative, bool endpointAmbiguous) =
                    SelectRepresentative(group, Volatile.Read(ref attachment)?.DevicePath);
                discovered.Add(new DiscoveredCandidate(
                    record.Id,
                    representative.Device,
                    representative.Identity,
                    ambiguous || endpointAmbiguous));
            }

            return discovered
                .OrderBy(static candidate => candidate.Id.Value)
                .Take(ClassicWheelCatalog.MaximumCandidates)
                .ToArray();
        }
    }

    private void ObservePresentation(WheelDeviceId id, HidDeviceSnapshot device)
    {
        lock (candidateGate)
        {
            if (physicalWheels.TryGetValue(id, out PhysicalWheelRecord? record))
            {
                record.Absorb(device);
            }
        }
    }

    private static (PresentationCandidate Representative, bool Ambiguous) SelectRepresentative(
        IReadOnlyList<PresentationCandidate> group,
        string? attachedPath)
    {
        int bestRank = group.Max(PresentationRank);
        PresentationCandidate[] best = group.Where(value => PresentationRank(value) == bestRank).ToArray();
        if (best.Length == 1)
        {
            return (best[0], false);
        }

        PresentationCandidate[] attached = best.Where(value => string.Equals(
            value.Device.DevicePath, attachedPath, StringComparison.OrdinalIgnoreCase)).ToArray();
        return attached.Length == 1 ? (attached[0], false) : (best[0], true);
    }

    private static int PresentationRank(PresentationCandidate presentation)
    {
        IReadOnlyList<WheelPresentationDefinition> definitions = presentation.Identity.Definition.Presentations;
        for (int index = 0; index < definitions.Count; index++)
        {
            if (definitions[index].ProductId == presentation.Device.ProductId)
            {
                return index;
            }
        }

        return -1;
    }

    private static bool SamePhysicalEvidence(HidDeviceSnapshot left, HidDeviceSnapshot right)
    {
        if (left.VersionNumber != right.VersionNumber ||
            !ClassicWheelCatalog.TryIdentify(left.VendorId, left.ProductId, left.VersionNumber, out WheelIdentity? leftIdentity) ||
            !ClassicWheelCatalog.TryIdentify(right.VendorId, right.ProductId, right.VersionNumber, out WheelIdentity? rightIdentity) ||
            leftIdentity?.Definition.Model != rightIdentity?.Definition.Model)
        {
            return false;
        }

        if (left.ContainerId is not null && left.ContainerId == right.ContainerId ||
            left.EffectiveLocationPaths.Intersect(right.EffectiveLocationPaths, StringComparer.OrdinalIgnoreCase).Any() ||
            !string.IsNullOrWhiteSpace(left.ParentInstanceId) &&
            string.Equals(left.ParentInstanceId, right.ParentInstanceId, StringComparison.OrdinalIgnoreCase))
        {
            return true;
        }

        bool comparableStrongEvidence = left.ContainerId is not null && right.ContainerId is not null ||
            left.EffectiveLocationPaths.Count > 0 && right.EffectiveLocationPaths.Count > 0;
        if (comparableStrongEvidence)
        {
            return false;
        }

        return !string.IsNullOrWhiteSpace(left.ParentInstanceId) &&
                string.Equals(left.ParentInstanceId, right.ParentInstanceId, StringComparison.OrdinalIgnoreCase) ||
            string.Equals(left.InstanceId, right.InstanceId, StringComparison.OrdinalIgnoreCase);
    }

    private static bool IsExpectedDetachError(int error) => error is 6 or 31 or 995 or 1167;

    private sealed record PresentationCandidate(HidDeviceSnapshot Device, WheelIdentity Identity);

    private sealed record DiscoveredCandidate(
        WheelDeviceId Id,
        HidDeviceSnapshot Device,
        WheelIdentity Identity,
        bool IsAmbiguous);

    private sealed record DeviceLifecycle(BrokerDeviceLifecycleState Phase, string Reason);

    private sealed record DeviceAttachment(
        WheelDeviceId DeviceId,
        string DevicePath,
        ClassicWheelProtocol Protocol,
        CoalescingHidOutputPump Pump,
        bool Ready);

    private static IReadOnlyList<string> PersistentAliases(IEnumerable<PresentationCandidate> presentations)
    {
        PresentationCandidate[] materialized = presentations.ToArray();
        return materialized.SelectMany(static presentation =>
            (presentation.Device.ContainerId is Guid containerId
                ? new[] { $"container:{containerId:D}" }
                : Array.Empty<string>())
            .Concat(presentation.Device.EffectiveLocationPaths.Select(static path => $"location:{path}")))
            .Concat(materialized.Select(static presentation => presentation.Device.ParentInstanceId)
                .Where(static parent => !string.IsNullOrWhiteSpace(parent))
                .Select(static parent => $"parent:{parent}"))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
    }

    private sealed class PhysicalWheelRecord(
        WheelDeviceId id,
        Guid configurationId,
        WheelModel model,
        ushort revision,
        bool hasConfigurationConflict)
    {
        private readonly HashSet<Guid> containerIds = [];
        private readonly HashSet<string> locationPaths = new(StringComparer.OrdinalIgnoreCase);
        private readonly HashSet<string> parentInstanceIds = new(StringComparer.OrdinalIgnoreCase);
        private readonly HashSet<string> instanceIds = new(StringComparer.OrdinalIgnoreCase);

        public WheelDeviceId Id { get; } = id;

        public Guid ConfigurationId { get; } = configurationId;

        public WheelModel Model { get; } = model;

        public ushort Revision { get; } = revision;

        public bool HasConfigurationConflict { get; } = hasConfigurationConflict;

        public bool Matches(PresentationCandidate presentation)
        {
            HidDeviceSnapshot device = presentation.Device;
            if (Model != presentation.Identity.Definition.Model || Revision != device.VersionNumber)
            {
                return false;
            }

            if (device.ContainerId is Guid containerId && containerIds.Contains(containerId) ||
                device.EffectiveLocationPaths.Any(locationPaths.Contains) ||
                !string.IsNullOrWhiteSpace(device.ParentInstanceId) && parentInstanceIds.Contains(device.ParentInstanceId))
            {
                return true;
            }

            bool comparableStrongEvidence = device.ContainerId is not null && containerIds.Count > 0 ||
                device.EffectiveLocationPaths.Count > 0 && locationPaths.Count > 0;
            if (comparableStrongEvidence)
            {
                return false;
            }

            return !string.IsNullOrWhiteSpace(device.ParentInstanceId) && parentInstanceIds.Contains(device.ParentInstanceId) ||
                instanceIds.Contains(device.InstanceId);
        }

        public void Absorb(HidDeviceSnapshot device)
        {
            if (device.ContainerId is Guid containerId)
            {
                containerIds.Add(containerId);
            }

            locationPaths.UnionWith(device.EffectiveLocationPaths);
            if (!string.IsNullOrWhiteSpace(device.ParentInstanceId))
            {
                parentInstanceIds.Add(device.ParentInstanceId);
            }

            instanceIds.Add(device.InstanceId);
        }
    }

    private enum ConnectionAttemptPhase
    {
        Calibrating,
        WaitingForPower,
        ModeSwitchCommitted,
        Attached,
    }

    private readonly record struct ConnectionAttemptState(
        ConnectionAttemptPhase Phase,
        long RetryAfterTick);

    private sealed class TransitionLease(
        BrokerDeviceManager owner,
        long revision,
        CancellationTokenSource source) : IDisposable
    {
        public CancellationTokenSource Source { get; } = source;

        public CancellationToken Token => Source.Token;

        public bool IsSuperseded => Volatile.Read(ref owner.selectionRevision) != revision;

        public void ThrowIfInvalid()
        {
            Token.ThrowIfCancellationRequested();
            if (IsSuperseded)
            {
                throw new OperationCanceledException(Token);
            }
        }

        public void Dispose() => Source.Dispose();
    }
}
