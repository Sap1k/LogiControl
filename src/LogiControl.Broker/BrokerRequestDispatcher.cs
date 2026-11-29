// SPDX-License-Identifier: GPL-3.0-or-later

using System.Buffers.Binary;
using System.Text;
using System.Text.Json;
using LogiControl.Protocol;

namespace LogiControl.Broker;

public sealed class BrokerRequestDispatcher
{
    private const uint StartSolo = 1;
    private const uint StartRestart = 2;
    private readonly BrokerSessionCoordinator coordinator;
    private readonly EffectRuntime runtime;
    private readonly Func<bool> deviceReady;
    private readonly Func<string, bool> bindDevice;
    private readonly Func<IReadOnlyList<WheelCandidateInfo>> wheelCandidates;
    private readonly Func<ulong, bool> selectWheel;
    private readonly Func<RuntimeSettings, BrokerResult> setRuntimeSettings;
    private readonly BrokerControlService? controlService;
    private readonly string? clientExecutablePath;
    private ulong sessionId;
    private string? boundDevicePath;
    private IpcClientRole clientRole;

    public BrokerRequestDispatcher(BrokerSessionCoordinator coordinator, EffectRuntime runtime, bool deviceReady)
        : this(coordinator, runtime, _ => deviceReady, () => deviceReady, static () => [], static _ => false)
    {
    }

    public BrokerRequestDispatcher(BrokerSessionCoordinator coordinator, EffectRuntime runtime, Func<bool> deviceReady)
        : this(coordinator, runtime, _ => deviceReady(), deviceReady, static () => [], static _ => false)
    {
    }

    public BrokerRequestDispatcher(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        Func<string, bool> bindDevice,
        Func<IReadOnlyList<WheelCandidateInfo>> wheelCandidates,
        Func<ulong, bool> selectWheel)
        : this(coordinator, runtime, bindDevice,
            () => wheelCandidates().Any(static candidate => candidate.IsReady), wheelCandidates, selectWheel)
    {
    }

    public BrokerRequestDispatcher(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        Func<string, bool> bindDevice,
        Func<bool> deviceReady,
        Func<IReadOnlyList<WheelCandidateInfo>> wheelCandidates,
        Func<ulong, bool> selectWheel,
        Func<RuntimeSettings, BrokerResult>? setRuntimeSettings = null,
        BrokerControlService? controlService = null,
        string? clientExecutablePath = null)
    {
        this.coordinator = coordinator ?? throw new ArgumentNullException(nameof(coordinator));
        this.runtime = runtime ?? throw new ArgumentNullException(nameof(runtime));
        this.deviceReady = deviceReady ?? throw new ArgumentNullException(nameof(deviceReady));
        this.bindDevice = bindDevice ?? throw new ArgumentNullException(nameof(bindDevice));
        this.wheelCandidates = wheelCandidates ?? throw new ArgumentNullException(nameof(wheelCandidates));
        this.selectWheel = selectWheel ?? throw new ArgumentNullException(nameof(selectWheel));
        this.setRuntimeSettings = setRuntimeSettings ?? coordinator.SetRuntimeSettings;
        this.controlService = controlService;
        this.clientExecutablePath = clientExecutablePath;
    }

    public ulong SessionId => sessionId;

    public IpcFrame Dispatch(IpcFrame request)
    {
        IpcFrameHeader header = request.Header;
        if (header.MajorVersion != IpcFrameCodec.MajorVersion || header.MinorVersion > IpcFrameCodec.MinorVersion ||
            header.Flags != IpcFrameFlags.None || header.RequestId == 0 || header.PayloadLength != request.Payload.Length)
        {
            return Response(header, BrokerResult.ProtocolError);
        }

        if (header.MessageType == IpcMessageType.Hello)
        {
            bool providerHello = request.Payload.Length == 0;
            bool controlHello = header.MinorVersion >= 2 && request.Payload.Length == 1 &&
                request.Payload[0] == (byte)IpcClientRole.Control;
            if (sessionId != 0 || header.SessionId != 0 || (!providerHello && !controlHello))
            {
                return Response(header, BrokerResult.ProtocolError);
            }

            BrokerResult opened;
            if (controlHello)
            {
                clientRole = IpcClientRole.Control;
                sessionId = AllocateControlSessionId();
                opened = BrokerResult.Ok;
            }
            else
            {
                clientRole = IpcClientRole.Provider;
                opened = runtime.Invoke(
                    () => coordinator.OpenSession(clientExecutablePath, out sessionId),
                    TimeSpan.FromMilliseconds(250));
                if (opened == BrokerResult.Ok)
                {
                    controlService?.ObserveProvider(clientExecutablePath);
                }
            }

            return Response(header, opened, sessionOverride: sessionId);
        }

        if (sessionId == 0 || header.SessionId != sessionId)
        {
            return Response(header, BrokerResult.InputLost);
        }

        try
        {
            return DispatchAuthenticated(header, request.Payload);
        }
        catch (KeyNotFoundException)
        {
            return Response(header, BrokerResult.NotFound);
        }
        catch (Exception exception) when (exception is ArgumentException or JsonException or InvalidOperationException)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }
    }

    public bool ShutdownRequested { get; private set; }

    private IpcFrame DispatchAuthenticated(IpcFrameHeader header, byte[] payload) =>
        header.MessageType switch
        {
            IpcMessageType.BindDevice => ProviderOnly(header, () => BindDevice(header, payload)),
            IpcMessageType.Heartbeat => ProviderOnly(header, () => NoPayload(header, payload,
                () => coordinator.Heartbeat(sessionId))),
            IpcMessageType.CloseSession => Close(header, payload),
            IpcMessageType.ValidateEffect => ProviderOnly(header, () => ValidateEffect(header, payload)),
            IpcMessageType.UpsertEffect => ProviderOnly(header, () => UpsertEffect(header, payload)),
            IpcMessageType.StartEffect => ProviderOnly(header, () => StartEffect(header, payload)),
            IpcMessageType.StopEffect => ProviderOnly(header,
                () => HandleCommand(header, payload, coordinator.StopEffect)),
            IpcMessageType.DestroyEffect => ProviderOnly(header,
                () => HandleCommand(header, payload, coordinator.DestroyEffect)),
            IpcMessageType.QueryEffect => ProviderOnly(header, () => QueryEffect(header, payload)),
            IpcMessageType.SetGain => ProviderOnly(header, () => SetGain(header, payload)),
            IpcMessageType.DeviceCommand => ProviderOnly(header, () => DeviceCommand(header, payload)),
            IpcMessageType.QueryDeviceState => ProviderOnly(header, () => QueryDeviceState(header, payload)),
            IpcMessageType.SetRuntimeSettings => SetRuntimeSettings(header, payload),
            IpcMessageType.QueryRuntimeSettings => QueryRuntimeSettings(header, payload),
            IpcMessageType.QueryStatus => QueryStatus(header, payload),
            IpcMessageType.QueryTelemetry => QueryTelemetry(header, payload),
            IpcMessageType.EmergencyStop => EmergencyStop(header, payload),
            IpcMessageType.QueryWheelCandidates => header.MinorVersion >= 1
                ? QueryWheelCandidates(header, payload)
                : Response(header, BrokerResult.Unsupported),
            IpcMessageType.SelectWheel => header.MinorVersion >= 1
                ? SelectWheel(header, payload)
                : Response(header, BrokerResult.Unsupported),
            IpcMessageType.QueryControlSnapshot => ControlOnly(header, payload, static (service, value) =>
                service.QuerySnapshot()),
            IpcMessageType.QueryProfiles => ControlOnly<Guid, WheelProfileSet>(header, payload,
                static (service, value) => service.QueryProfiles(value)),
            IpcMessageType.RemoveWheelConfiguration => ControlOnly<Guid, BrokerResult>(header, payload,
                static (service, value) => service.RemoveWheelConfiguration(value)),
            IpcMessageType.SetForceTest => header.MinorVersion >= 3
                ? ControlOnly<ForceTestRequest, BrokerResult>(header, payload,
                    (service, value) => service.SetForceTest(sessionId, value))
                : Response(header, BrokerResult.Unsupported),
            IpcMessageType.ResetEmergencyStop => header.MinorVersion >= 3
                ? ControlOnly(header, payload, static (service, value) =>
                {
                    RequireEmpty(value);
                    return service.ResetEmergencyStop();
                })
                : Response(header, BrokerResult.Unsupported),
            IpcMessageType.UpsertProfile => ControlOnly<UpsertProfileRequest, GameProfileInfo>(header, payload,
                static (service, value) => service.UpsertProfile(value)),
            IpcMessageType.DeleteProfile => ControlOnly(header, payload, static (service, value) =>
                service.DeleteProfile(Deserialize<DeleteProfileRequest>(value))
                    ? BrokerResult.Ok
                    : BrokerResult.NotFound),
            IpcMessageType.QueryRecentApplications => ControlOnly(header, payload, static (service, value) =>
                service.QueryRecentApplications()),
            IpcMessageType.StartInputMonitor => ControlOnly(header, payload, (service, value) =>
            {
                RequireEmpty(value);
                service.StartInputMonitorAsync(sessionId, CancellationToken.None).AsTask().GetAwaiter().GetResult();
                return BrokerResult.Ok;
            }),
            IpcMessageType.QueryInputSnapshot => ControlOnly(header, payload, static (service, value) =>
            {
                RequireEmpty(value);
                return service.QueryInputSnapshot();
            }),
            IpcMessageType.StopInputMonitor => ControlOnly(header, payload, (service, value) =>
            {
                RequireEmpty(value);
                service.StopInputMonitorAsync(sessionId).AsTask().GetAwaiter().GetResult();
                return BrokerResult.Ok;
            }),
            IpcMessageType.QueryDiagnostics => ControlOnly(header, payload, static (service, value) =>
            {
                RequireEmpty(value);
                return service.QueryDiagnostics();
            }),
            IpcMessageType.ShutdownBroker => Shutdown(header, payload),
            IpcMessageType.SetWheelDefault => ControlOnly<SetWheelDefaultRequest, WheelProfileSet>(header, payload,
                static (service, value) => service.SetWheelDefault(value)),
            IpcMessageType.QueryDiagnosticEvents => ControlOnly<DiagnosticPageRequest, DiagnosticEventPage>(header, payload,
                static (service, value) => service.QueryDiagnosticEvents(value)),
            _ => Response(header, BrokerResult.Unsupported),
        };

    private IpcFrame ProviderOnly(IpcFrameHeader header, Func<IpcFrame> operation) =>
        clientRole == IpcClientRole.Provider
            ? operation()
            : Response(header, BrokerResult.Unsupported);

    public void CloseAfterTransportLoss()
    {
        if (sessionId == 0)
        {
            return;
        }

        ulong closing = sessionId;
        sessionId = 0;
        boundDevicePath = null;
        try
        {
            if (clientRole == IpcClientRole.Control)
            {
                controlService?.ReleaseControlSessionAsync(closing).AsTask().GetAwaiter().GetResult();
            }
            else
            {
                _ = runtime.Invoke(() => coordinator.CloseSession(closing), TimeSpan.FromMilliseconds(250));
            }
        }
        catch (TimeoutException)
        {
        }
    }

    private IpcFrame BindDevice(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length is < 2 or > 514)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        ushort length = BinaryPrimitives.ReadUInt16LittleEndian(payload);
        if (length == 0 || length != payload.Length - 2)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        string path;
        try
        {
            path = new UTF8Encoding(false, true).GetString(payload, 2, length);
        }
        catch (DecoderFallbackException)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        if (string.IsNullOrWhiteSpace(path) || !bindDevice(path))
        {
            boundDevicePath = null;
            return Response(header, BrokerResult.DeviceNotReady);
        }

        boundDevicePath = path;
        return Response(header, BrokerResult.Ok);
    }

    private IpcFrame ValidateEffect(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length < 8 || BinaryPrimitives.ReadUInt16LittleEndian(payload.AsSpan(6)) != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        uint handle = BinaryPrimitives.ReadUInt32LittleEndian(payload);
        var mask = (EffectUpdateMask)BinaryPrimitives.ReadUInt16LittleEndian(payload.AsSpan(4));
        if (!EffectDefinitionCodec.TryRead(payload.AsSpan(8), out EffectDefinition? definition,
                validate: handle == 0 || mask == EffectUpdateMask.All) || definition is null)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        BrokerResult result = runtime.Invoke(
            () => coordinator.UpsertEffect(sessionId, handle, mask, definition, true, out _),
            TimeSpan.FromMilliseconds(250));
        return Response(header, result);
    }

    private IpcFrame UpsertEffect(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length < 8 || BinaryPrimitives.ReadUInt16LittleEndian(payload.AsSpan(6)) != 0 ||
            !EffectDefinitionCodec.TryRead(payload.AsSpan(8), out EffectDefinition? definition,
                validate: BinaryPrimitives.ReadUInt32LittleEndian(payload) == 0 ||
                    (EffectUpdateMask)BinaryPrimitives.ReadUInt16LittleEndian(payload.AsSpan(4)) == EffectUpdateMask.All) ||
            definition is null)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        if (!BindingIsReady())
        {
            return Response(header, BrokerResult.DeviceNotReady);
        }

        uint handle = BinaryPrimitives.ReadUInt32LittleEndian(payload);
        var mask = (EffectUpdateMask)BinaryPrimitives.ReadUInt16LittleEndian(payload.AsSpan(4));
        uint assigned = 0;
        BrokerResult result = runtime.Invoke(
            () => coordinator.UpsertEffect(sessionId, handle, mask, definition, false, out assigned),
            TimeSpan.FromMilliseconds(250));
        Span<byte> extra = stackalloc byte[4];
        BinaryPrimitives.WriteUInt32LittleEndian(extra, assigned);
        return Response(header, result, extra);
    }

    private IpcFrame StartEffect(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 12)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        if (!BindingIsReady())
        {
            return Response(header, BrokerResult.DeviceNotReady);
        }

        uint handle = BinaryPrimitives.ReadUInt32LittleEndian(payload);
        uint iterations = BinaryPrimitives.ReadUInt32LittleEndian(payload.AsSpan(4));
        uint flags = BinaryPrimitives.ReadUInt32LittleEndian(payload.AsSpan(8));
        if ((flags & ~(StartSolo | StartRestart)) != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        BrokerResult result = runtime.Invoke(
            () => coordinator.StartEffect(sessionId, handle, iterations, (flags & StartSolo) != 0, (flags & StartRestart) != 0),
            TimeSpan.FromMilliseconds(250));
        return Response(header, result);
    }

    private IpcFrame HandleCommand(
        IpcFrameHeader header,
        byte[] payload,
        Func<ulong, uint, BrokerResult> operation)
    {
        if (payload.Length != 4)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        if (!BindingIsReady())
        {
            return Response(header, BrokerResult.DeviceNotReady);
        }

        uint handle = BinaryPrimitives.ReadUInt32LittleEndian(payload);
        return Response(header, runtime.Invoke(() => operation(sessionId, handle), TimeSpan.FromMilliseconds(250)));
    }

    private IpcFrame QueryEffect(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 4)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        EffectDefinition? definition = null;
        EffectPlaybackState state = default;
        BrokerResult result = runtime.Invoke(
            () => coordinator.QueryEffect(sessionId, BinaryPrimitives.ReadUInt32LittleEndian(payload), out definition, out state),
            TimeSpan.FromMilliseconds(250));
        if (result != BrokerResult.Ok || definition is null)
        {
            return Response(header, result);
        }

        int effectLength = EffectDefinitionCodec.GetEncodedLength(definition);
        var extra = new byte[4 + effectLength];
        extra[0] = (byte)state;
        if (!EffectDefinitionCodec.TryWrite(extra.AsSpan(4), definition, out _))
        {
            return Response(header, BrokerResult.InternalError);
        }

        return Response(header, result, extra);
    }

    private IpcFrame SetGain(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 4)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        if (!BindingIsReady())
        {
            return Response(header, BrokerResult.DeviceNotReady);
        }

        int gain = BinaryPrimitives.ReadInt32LittleEndian(payload);
        return Response(header, runtime.Invoke(() => coordinator.SetGain(sessionId, gain), TimeSpan.FromMilliseconds(250)));
    }

    private IpcFrame DeviceCommand(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 4 || payload[1] != 0 || payload[2] != 0 || payload[3] != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        if (!BindingIsReady())
        {
            return Response(header, BrokerResult.DeviceNotReady);
        }

        var command = (DeviceForceCommand)payload[0];
        return Response(header, runtime.Invoke(() => coordinator.DeviceCommand(sessionId, command), TimeSpan.FromMilliseconds(250)));
    }

    private IpcFrame QueryDeviceState(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        ulong owner = 0;
        ProviderDeviceState state = default;
        BrokerResult result = runtime.Invoke(() =>
        {
            owner = coordinator.OwnerSessionId;
            return coordinator.QueryDeviceState(sessionId, out state);
        }, TimeSpan.FromMilliseconds(250));
        if (result != BrokerResult.Ok)
        {
            return Response(header, result);
        }

        Span<byte> extra = stackalloc byte[24];
        BinaryPrimitives.WriteUInt64LittleEndian(extra, owner);
        BinaryPrimitives.WriteUInt64LittleEndian(extra[8..], sessionId);
        uint flags = (state.Paused ? 1u : 0u) |
            (state.ActuatorsEnabled ? 2u : 0u) |
            (state.HasActiveEffects ? 4u : 0u);
        BinaryPrimitives.WriteUInt32LittleEndian(extra[16..], flags);
        BinaryPrimitives.WriteInt32LittleEndian(extra[20..], state.DownloadedEffectCount);
        return Response(header, BrokerResult.Ok, extra);
    }

    private IpcFrame SetRuntimeSettings(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 32)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        var settings = new RuntimeSettings(
            ReadInt(payload, 0), ReadInt(payload, 4), ReadInt(payload, 8), ReadInt(payload, 12),
            ReadInt(payload, 16), ReadInt(payload, 20), ReadInt(payload, 24), ReadInt(payload, 28));
        return Response(header, runtime.Invoke(() => setRuntimeSettings(settings), TimeSpan.FromMilliseconds(250)));
    }

    private IpcFrame QueryRuntimeSettings(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        RuntimeSettings settings = runtime.Invoke(() => coordinator.RuntimeSettings, TimeSpan.FromMilliseconds(250));
        Span<byte> extra = stackalloc byte[32];
        WriteInt(extra, 0, settings.RangeDegrees);
        WriteInt(extra, 4, settings.MasterGain);
        WriteInt(extra, 8, settings.PeriodicGain);
        WriteInt(extra, 12, settings.SpringGain);
        WriteInt(extra, 16, settings.DamperGain);
        WriteInt(extra, 20, settings.FrictionGain);
        WriteInt(extra, 24, settings.BoundaryForce);
        WriteInt(extra, 28, settings.IdleAutocenter);
        return Response(header, BrokerResult.Ok, extra);
    }

    private IpcFrame QueryStatus(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        GlobalBrokerStatus status = runtime.Invoke(coordinator.QueryGlobalStatus, TimeSpan.FromMilliseconds(250));
        Span<byte> extra = stackalloc byte[24];
        extra.Clear();
        BinaryPrimitives.WriteUInt64LittleEndian(extra, status.OwnerSessionId);
        BinaryPrimitives.WriteInt32LittleEndian(extra[8..], status.SessionCount);
        BinaryPrimitives.WriteInt32LittleEndian(extra[12..], status.DownloadedEffectCount);
        uint flags = (deviceReady() && !status.EmergencyStopLatched ? 1u : 0u) |
            (status.HasActiveEffects ? 2u : 0u) |
            (status.EmergencyStopLatched ? 4u : 0u);
        BinaryPrimitives.WriteUInt32LittleEndian(extra[16..], flags);
        return Response(header, BrokerResult.Ok, extra);
    }

    private IpcFrame QueryTelemetry(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        RuntimeTelemetry telemetry = runtime.Telemetry;
        Span<byte> extra = stackalloc byte[104];
        extra.Clear();
        BinaryPrimitives.WriteInt64LittleEndian(extra, telemetry.Ticks);
        BinaryPrimitives.WriteInt64LittleEndian(extra[8..], telemetry.MissedDeadlines);
        BinaryPrimitives.WriteInt64LittleEndian(extra[16..], telemetry.Overruns);
        BinaryPrimitives.WriteInt64LittleEndian(extra[24..], telemetry.CommandCount);
        BinaryPrimitives.WriteInt64LittleEndian(extra[32..], telemetry.MixerAllocatedBytes);
        BinaryPrimitives.WriteInt64LittleEndian(extra[40..], telemetry.TicksWithAllocations);
        OutputTelemetry? output = runtime.OutputTelemetry;
        if (output is not null)
        {
            BinaryPrimitives.WriteInt64LittleEndian(extra[48..], output.DesiredPublications);
            BinaryPrimitives.WriteInt64LittleEndian(extra[56..], output.BarrierPublications);
            BinaryPrimitives.WriteInt64LittleEndian(extra[64..], output.CoalescedReports);
            BinaryPrimitives.WriteInt64LittleEndian(extra[72..], output.HidSubmissions);
            BinaryPrimitives.WriteInt64LittleEndian(extra[80..], output.HidCompletions);
            BinaryPrimitives.WriteInt64LittleEndian(extra[88..], output.WriteFailures);
            BinaryPrimitives.WriteInt64LittleEndian(extra[96..], output.MaximumQueueDepth);
        }

        return Response(header, BrokerResult.Ok, extra);
    }

    private IpcFrame EmergencyStop(IpcFrameHeader header, byte[] payload) =>
        NoPayload(header, payload, coordinator.EmergencyStop);

    private IpcFrame QueryWheelCandidates(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        try
        {
            return Response(header, BrokerResult.Ok, WheelCandidateCodec.Encode(wheelCandidates()));
        }
        catch (ArgumentException)
        {
            return Response(header, BrokerResult.InternalError);
        }
    }

    private IpcFrame SelectWheel(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != sizeof(ulong))
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        ulong id = BinaryPrimitives.ReadUInt64LittleEndian(payload);
        if (!selectWheel(id))
        {
            return Response(header, BrokerResult.NotFound);
        }

        boundDevicePath = null;
        return Response(header, BrokerResult.Ok);
    }

    private IpcFrame Close(IpcFrameHeader header, byte[] payload)
    {
        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        BrokerResult result;
        if (clientRole == IpcClientRole.Control)
        {
            controlService?.ReleaseControlSessionAsync(sessionId).AsTask().GetAwaiter().GetResult();
            result = BrokerResult.Ok;
        }
        else
        {
            result = runtime.Invoke(() => coordinator.CloseSession(sessionId), TimeSpan.FromMilliseconds(250));
        }
        ulong closed = sessionId;
        sessionId = 0;
        boundDevicePath = null;
        return Response(header, result, sessionOverride: closed);
    }

    private IpcFrame NoPayload(IpcFrameHeader header, byte[] payload, Func<BrokerResult> operation) =>
        payload.Length == 0
            ? Response(header, runtime.Invoke(operation, TimeSpan.FromMilliseconds(250)))
            : Response(header, BrokerResult.InvalidArgument);

    private IpcFrame Shutdown(IpcFrameHeader header, byte[] payload)
    {
        if (clientRole != IpcClientRole.Control || controlService is null)
        {
            return Response(header, BrokerResult.Unsupported);
        }

        if (payload.Length != 0)
        {
            return Response(header, BrokerResult.InvalidArgument);
        }

        controlService.PrepareShutdown();
        ShutdownRequested = true;
        return Response(header, BrokerResult.Ok);
    }

    private IpcFrame ControlOnly<TResult>(
        IpcFrameHeader header,
        byte[] payload,
        Func<BrokerControlService, byte[], TResult> operation)
    {
        if (clientRole != IpcClientRole.Control || controlService is null || header.MinorVersion < 2)
        {
            return Response(header, BrokerResult.Unsupported);
        }

        TResult result = operation(controlService, payload);
        if (result is BrokerResult brokerResult)
        {
            return Response(header, brokerResult);
        }

        return JsonResponse(header, result);
    }

    private IpcFrame ControlOnly<TRequest, TResult>(
        IpcFrameHeader header,
        byte[] payload,
        Func<BrokerControlService, TRequest, TResult> operation) =>
        ControlOnly(header, payload, (service, value) => operation(service, Deserialize<TRequest>(value)));

    private IpcFrame JsonResponse<T>(IpcFrameHeader header, T value)
    {
        byte[] json = JsonSerializer.SerializeToUtf8Bytes(value, ControlJson.Options);
        if (json.Length > IpcFrameCodec.MaximumPayloadLength - 4)
        {
            return Response(header, BrokerResult.InternalError);
        }

        return Response(header, BrokerResult.Ok, json);
    }

    private static T Deserialize<T>(byte[] payload) =>
        JsonSerializer.Deserialize<T>(payload, ControlJson.Options) ??
        throw new JsonException($"A {typeof(T).Name} request is required.");

    private static void RequireEmpty(byte[] payload)
    {
        if (payload.Length != 0)
        {
            throw new ArgumentException("This control request does not accept a payload.");
        }
    }

    private static ulong AllocateControlSessionId() =>
        (ulong)Random.Shared.NextInt64(1, long.MaxValue) | (1UL << 63);

    private IpcFrame Response(
        IpcFrameHeader request,
        BrokerResult result,
        ReadOnlySpan<byte> extra = default,
        ulong? sessionOverride = null)
    {
        var payload = new byte[4 + extra.Length];
        BinaryPrimitives.WriteInt32LittleEndian(payload, (int)result);
        extra.CopyTo(payload.AsSpan(4));
        var header = new IpcFrameHeader(
            IpcFrameCodec.MajorVersion,
            Math.Min(request.MinorVersion, IpcFrameCodec.MinorVersion),
            request.MessageType,
            IpcFrameFlags.Response | (result == BrokerResult.Ok ? IpcFrameFlags.None : IpcFrameFlags.Error),
            (uint)payload.Length,
            request.RequestId,
            sessionOverride ?? sessionId);
        return new IpcFrame(header, payload);
    }

    private static int ReadInt(ReadOnlySpan<byte> source, int offset) =>
        BinaryPrimitives.ReadInt32LittleEndian(source[offset..]);

    private static void WriteInt(Span<byte> destination, int offset, int value) =>
        BinaryPrimitives.WriteInt32LittleEndian(destination[offset..], value);

    private bool BindingIsReady() =>
        boundDevicePath is not null && bindDevice(boundDevicePath);
}
