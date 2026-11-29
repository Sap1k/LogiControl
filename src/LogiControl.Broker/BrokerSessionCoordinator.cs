// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Protocol;

namespace LogiControl.Broker;

public readonly record struct ProviderDeviceState(
    bool Paused,
    bool ActuatorsEnabled,
    bool HasActiveEffects,
    int DownloadedEffectCount);

public readonly record struct GlobalBrokerStatus(
    ulong OwnerSessionId,
    int SessionCount,
    int DownloadedEffectCount,
    bool HasActiveEffects,
    bool EmergencyStopLatched);

public sealed class BrokerSessionCoordinator : IRuntimeMixer
{
    public const int MaximumSessions = 32;
    public const long HeartbeatIntervalMicroseconds = 100_000;
    public const long OwnerLeaseMicroseconds = 350_000;
    public const long ForceTestLeaseMicroseconds = 350_000;
    public const long ForceTestRampMicroseconds = 150_000;
    public const int ForceTestMagnitude = 3_000;

    private readonly IMonotonicClock clock;
    private readonly Session?[] sessions = new Session[MaximumSessions];
    private readonly Drain[] drains = new Drain[MaximumSessions];
    private int drainRead;
    private int drainWrite;
    private int ownerIndex = -1;
    private ulong nextSessionId = 1;
    private RuntimeSettings runtimeSettings = RuntimeSettings.Default;
    private int rangeLockState;
    private bool stopAllBarrierPending;
    private bool emergencyStopLatched;
    private ForceTestState forceTest;

    public BrokerSessionCoordinator(IMonotonicClock clock)
    {
        this.clock = clock ?? throw new ArgumentNullException(nameof(clock));
    }

    public ulong OwnerSessionId => ownerIndex < 0 ? 0 : sessions[ownerIndex]!.Id;

    public string? OwnerExecutablePath => ownerIndex < 0 ? null : sessions[ownerIndex]!.ExecutablePath;

    public Func<string?, RuntimeSettings?>? RuntimeSettingsResolver { get; set; }

    public Func<RuntimeSettings, BrokerResult>? RuntimeSettingsApplier { get; set; }

    public RuntimeSettings RuntimeSettings => runtimeSettings;

    public bool HasActiveEffects => forceTest.IsActive || ownerIndex >= 0 && sessions[ownerIndex]!.Engine.HasActiveEffects;

    public bool IsEmergencyStopLatched => emergencyStopLatched;

    public bool IsOutputInhibited => emergencyStopLatched;

    public BrokerResult OpenSession(out ulong sessionId)
        => OpenSession(null, out sessionId);

    public BrokerResult OpenSession(string? executablePath, out ulong sessionId)
    {
        sessionId = 0;
        if (emergencyStopLatched)
        {
            return BrokerResult.DeviceNotReady;
        }

        ClearForceTest();
        int index = FindFreeSession();
        if (index < 0)
        {
            return BrokerResult.DeviceFull;
        }

        ulong id = AllocateSessionId();
        var engine = new EffectEngine(clock);
        _ = engine.SetRuntimeSettings(runtimeSettings);
        sessions[index] = new Session(id, engine, clock.GetMicroseconds(), executablePath);
        sessionId = id;
        return BrokerResult.Ok;
    }

    public BrokerResult Heartbeat(ulong sessionId)
    {
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        sessions[index]!.LastHeartbeatMicroseconds = clock.GetMicroseconds();
        return BrokerResult.Ok;
    }

    public BrokerResult CloseSession(ulong sessionId)
    {
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        Session session = sessions[index]!;
        session.Engine.Reset();
        if (index == ownerIndex)
        {
            stopAllBarrierPending = true;
            ReleaseOwner(index, clearSessionAfterDrain: true);
        }
        else
        {
            sessions[index] = null;
        }

        return BrokerResult.Ok;
    }

    public BrokerResult UpsertEffect(
        ulong sessionId,
        uint handle,
        EffectUpdateMask updateMask,
        EffectDefinition definition,
        bool validateOnly,
        out uint assignedHandle)
    {
        assignedHandle = 0;
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        EffectEngine engine = sessions[index]!.Engine;
        EffectDefinition effective = definition;
        if (handle == 0)
        {
            if (updateMask != EffectUpdateMask.All)
            {
                return BrokerResult.InvalidArgument;
            }
        }
        else
        {
            if (!engine.TryGetDefinition(handle, out EffectDefinition? existing) || existing is null)
            {
                return BrokerResult.NotFound;
            }

            if (!TryMerge(existing, definition, updateMask, out effective))
            {
                return BrokerResult.InvalidArgument;
            }
        }

        return Map(engine.Upsert(handle, effective, validateOnly, out assignedHandle));
    }

    public BrokerResult StartEffect(ulong sessionId, uint handle, uint iterations, bool solo, bool restart)
    {
        if (emergencyStopLatched)
        {
            return BrokerResult.DeviceNotReady;
        }

        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        if (ownerIndex >= 0 && ownerIndex != index)
        {
            return BrokerResult.OtherApplicationHasPriority;
        }

        bool claimed = ownerIndex < 0;
        if (claimed)
        {
            RuntimeSettings? resolved = RuntimeSettingsResolver?.Invoke(sessions[index]!.ExecutablePath);
            if (resolved is RuntimeSettings settings && ApplyRuntimeSettings(settings) != BrokerResult.Ok)
            {
                return BrokerResult.InvalidArgument;
            }

            ownerIndex = index;
        }

        EngineResult result = sessions[index]!.Engine.Start(handle, iterations, solo, restart);
        if (result != EngineResult.Ok && claimed)
        {
            ownerIndex = -1;
        }

        return Map(result);
    }

    public BrokerResult StopEffect(ulong sessionId, uint handle)
    {
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        BrokerResult result = Map(sessions[index]!.Engine.Stop(handle));
        ReleaseIfIdle(index);
        return result;
    }

    public BrokerResult DestroyEffect(ulong sessionId, uint handle)
    {
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        BrokerResult result = Map(sessions[index]!.Engine.Destroy(handle));
        ReleaseIfIdle(index);
        return result;
    }

    public BrokerResult QueryEffect(ulong sessionId, uint handle, out EffectDefinition? definition, out EffectPlaybackState state)
    {
        definition = null;
        state = default;
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        EffectEngine engine = sessions[index]!.Engine;
        return engine.TryGetDefinition(handle, out definition) && engine.TryGetState(handle, out state)
            ? BrokerResult.Ok
            : BrokerResult.NotFound;
    }

    public BrokerResult SetGain(ulong sessionId, int gain)
    {
        int index = FindSession(sessionId);
        return index < 0 ? BrokerResult.InputLost : Map(sessions[index]!.Engine.SetGameGain(gain));
    }

    public BrokerResult QueryDeviceState(ulong sessionId, out ProviderDeviceState state)
    {
        state = default;
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        EffectEngine engine = sessions[index]!.Engine;
        state = new ProviderDeviceState(
            engine.IsPaused,
            engine.ActuatorsEnabled,
            engine.HasActiveEffects,
            engine.DownloadedEffectCount);
        return BrokerResult.Ok;
    }

    public BrokerResult DeviceCommand(ulong sessionId, DeviceForceCommand command)
    {
        int index = FindSession(sessionId);
        if (index < 0)
        {
            return BrokerResult.InputLost;
        }

        EffectEngine engine = sessions[index]!.Engine;
        if (emergencyStopLatched && command is DeviceForceCommand.Continue or DeviceForceCommand.ActuatorsOn)
        {
            return BrokerResult.DeviceNotReady;
        }
        switch (command)
        {
            case DeviceForceCommand.Pause:
                engine.Pause();
                break;
            case DeviceForceCommand.Continue:
                engine.Continue();
                break;
            case DeviceForceCommand.ActuatorsOn:
                engine.SetActuatorsEnabled(true);
                break;
            case DeviceForceCommand.ActuatorsOff:
                engine.SetActuatorsEnabled(false);
                break;
            case DeviceForceCommand.StopAll:
                engine.StopAll();
                stopAllBarrierPending = true;
                ReleaseIfIdle(index);
                break;
            case DeviceForceCommand.EmergencyStop:
                return EmergencyStop();
            case DeviceForceCommand.Reset:
                engine.Reset();
                stopAllBarrierPending = true;
                ReleaseIfIdle(index);
                break;
            default:
                return BrokerResult.InvalidArgument;
        }

        return BrokerResult.Ok;
    }

    public BrokerResult SetRuntimeSettings(RuntimeSettings settings)
    {
        if (!EffectDefinitionValidator.TryValidate(settings, out _))
        {
            return BrokerResult.InvalidArgument;
        }

        runtimeSettings = settings;
        if (settings.RangeDegrees >= 900)
        {
            rangeLockState = 0;
        }
        foreach (Session? session in sessions)
        {
            if (session is not null)
            {
                _ = session.Engine.SetRuntimeSettings(settings);
            }
        }

        return BrokerResult.Ok;
    }

    public BrokerResult ObserveSteeringPosition(int rawPosition)
    {
        if (rawPosition is < 0 or > 16_383)
        {
            return BrokerResult.InvalidArgument;
        }

        if (runtimeSettings.RangeDegrees >= 900)
        {
            rangeLockState = 0;
        }
        else if (rangeLockState == 0)
        {
            if (rawPosition <= 256) rangeLockState = -1;
            else if (rawPosition >= 16_127) rangeLockState = 1;
        }
        else if (rangeLockState < 0 && rawPosition >= 1_024)
        {
            rangeLockState = 0;
        }
        else if (rangeLockState > 0 && rawPosition <= 15_359)
        {
            rangeLockState = 0;
        }

        return BrokerResult.Ok;
    }

    public BrokerResult SetForceTest(ulong controlSessionId, ForceTestDirection direction)
    {
        if (controlSessionId == 0 || direction is < ForceTestDirection.Left or > ForceTestDirection.Right)
        {
            return BrokerResult.InvalidArgument;
        }

        if (direction == ForceTestDirection.Stop)
        {
            if (forceTest.IsActive && forceTest.OwnerSessionId != controlSessionId)
            {
                return BrokerResult.OtherApplicationHasPriority;
            }

            ClearForceTest();
            return BrokerResult.Ok;
        }

        if (emergencyStopLatched)
        {
            return BrokerResult.DeviceNotReady;
        }

        if (sessions.Any(static session => session is not null))
        {
            return BrokerResult.OtherApplicationHasPriority;
        }

        if (forceTest.IsActive && forceTest.OwnerSessionId != controlSessionId)
        {
            return BrokerResult.OtherApplicationHasPriority;
        }

        long now = clock.GetMicroseconds();
        long started = forceTest.IsActive && forceTest.Direction == direction
            ? forceTest.StartedAtMicroseconds
            : now;
        if (forceTest.IsActive && forceTest.Direction != direction)
        {
            stopAllBarrierPending = true;
        }

        forceTest = new ForceTestState(controlSessionId, direction, started, now);
        return BrokerResult.Ok;
    }

    public MixerSnapshot Render()
    {
        ExpireOwnerLease();
        ExpireForceTestLease();
        if (emergencyStopLatched)
        {
            return new MixerSnapshot(clock.GetMicroseconds(), 0, 0, 0, 0, 0, 0);
        }
        if (forceTest.IsActive)
        {
            long now = clock.GetMicroseconds();
            long elapsed = Math.Max(0, now - forceTest.StartedAtMicroseconds);
            int magnitude = (int)Math.Min(
                ForceTestMagnitude,
                elapsed * ForceTestMagnitude / ForceTestRampMicroseconds);
            int force = forceTest.Direction == ForceTestDirection.Left ? -magnitude : magnitude;
            return new MixerSnapshot(now, force, 1, 0, Math.Abs(force), 0, 0);
        }

        if (ownerIndex < 0)
        {
            return new MixerSnapshot(
                clock.GetMicroseconds(),
                rangeLockState * runtimeSettings.BoundaryForce,
                0,
                0,
                0,
                0,
                0);
        }

        int renderedOwner = ownerIndex;
        MixerSnapshot snapshot = sessions[renderedOwner]!.Engine.Render();
        if (rangeLockState != 0)
        {
            snapshot = snapshot with { SoftwareForce = rangeLockState * runtimeSettings.BoundaryForce };
        }

        ReleaseIfIdle(renderedOwner);
        return snapshot;
    }

    public bool TryDequeueConditionChange(out ConditionSlotChange change)
    {
        while (drainRead != drainWrite)
        {
            ref Drain drain = ref drains[drainRead];
            if (drain.Engine!.TryDequeueConditionChange(out change))
            {
                return true;
            }

            if (drain.ClearSessionAfterDrain && sessions[drain.SessionIndex]?.Engine == drain.Engine)
            {
                sessions[drain.SessionIndex] = null;
            }

            drain = default;
            drainRead = (drainRead + 1) % drains.Length;
        }

        if (ownerIndex >= 0 && sessions[ownerIndex]!.Engine.TryDequeueConditionChange(out change))
        {
            return true;
        }

        change = default;
        return false;
    }

    public void StopAll()
    {
        ClearForceTest();
        stopAllBarrierPending = true;
        if (ownerIndex < 0)
        {
            return;
        }

        int index = ownerIndex;
        sessions[index]!.Engine.StopAll();
        ReleaseOwner(index, clearSessionAfterDrain: false);
    }

    public void DeviceRemoved()
    {
        ClearForceTest();
        stopAllBarrierPending = true;
        int previousOwner = ownerIndex;
        for (int i = 0; i < sessions.Length; i++)
        {
            sessions[i]?.Engine.Reset();
        }

        if (previousOwner >= 0)
        {
            ReleaseOwner(previousOwner, clearSessionAfterDrain: false);
        }

        rangeLockState = 0;
    }

    public BrokerResult EmergencyStop()
    {
        emergencyStopLatched = true;
        rangeLockState = 0;
        ClearForceTest();
        stopAllBarrierPending = true;
        if (ownerIndex >= 0)
        {
            int index = ownerIndex;
            sessions[index]!.Engine.StopAll();
            ReleaseOwner(index, clearSessionAfterDrain: false);
        }

        return BrokerResult.Ok;
    }

    public BrokerResult ResetEmergencyStop()
    {
        emergencyStopLatched = false;
        return BrokerResult.Ok;
    }

    public GlobalBrokerStatus QueryGlobalStatus()
    {
        int sessionCount = 0;
        int downloads = 0;
        foreach (Session? session in sessions)
        {
            if (session is null)
            {
                continue;
            }

            sessionCount++;
            downloads += session.Engine.DownloadedEffectCount;
        }

        return new GlobalBrokerStatus(
            OwnerSessionId, sessionCount, downloads, HasActiveEffects, emergencyStopLatched);
    }

    public bool TryConsumeStopAllBarrier()
    {
        bool pending = stopAllBarrierPending;
        stopAllBarrierPending = false;
        return pending;
    }

    private void ExpireOwnerLease()
    {
        if (ownerIndex < 0)
        {
            return;
        }

        Session owner = sessions[ownerIndex]!;
        if (clock.GetMicroseconds() - owner.LastHeartbeatMicroseconds <= OwnerLeaseMicroseconds)
        {
            return;
        }

        int index = ownerIndex;
        owner.Engine.Reset();
        stopAllBarrierPending = true;
        ReleaseOwner(index, clearSessionAfterDrain: true);
    }

    private void ExpireForceTestLease()
    {
        if (forceTest.IsActive &&
            clock.GetMicroseconds() - forceTest.RenewedAtMicroseconds > ForceTestLeaseMicroseconds)
        {
            ClearForceTest();
        }
    }

    private void ClearForceTest()
    {
        if (!forceTest.IsActive)
        {
            return;
        }

        forceTest = default;
        stopAllBarrierPending = true;
    }

    private void ReleaseIfIdle(int index)
    {
        if (ownerIndex == index && !sessions[index]!.Engine.HasActiveEffects)
        {
            ReleaseOwner(index, clearSessionAfterDrain: false);
        }
    }

    private void ReleaseOwner(int index, bool clearSessionAfterDrain)
    {
        EffectEngine engine = sessions[index]!.Engine;
        ownerIndex = -1;
        RuntimeSettings? defaultSettings = RuntimeSettingsResolver?.Invoke(null);
        if (defaultSettings is RuntimeSettings settings)
        {
            _ = ApplyRuntimeSettings(settings);
        }
        int next = (drainWrite + 1) % drains.Length;
        if (next == drainRead)
        {
            throw new InvalidOperationException("Condition drain queue capacity was exceeded.");
        }

        drains[drainWrite] = new Drain(engine, index, clearSessionAfterDrain);
        drainWrite = next;
    }

    private static bool TryMerge(
        EffectDefinition existing,
        EffectDefinition update,
        EffectUpdateMask mask,
        out EffectDefinition merged)
    {
        merged = existing;
        if ((mask & ~EffectUpdateMask.All) != 0 || existing.Kind != update.Kind)
        {
            return false;
        }

        EffectCommon old = existing.Common;
        EffectCommon incoming = update.Common;
        uint axisIdentifier = mask.HasFlag(EffectUpdateMask.Axis) ? incoming.AxisIdentifier : old.AxisIdentifier;
        if (axisIdentifier != old.AxisIdentifier)
        {
            return false;
        }

        var common = new EffectCommon(
            mask.HasFlag(EffectUpdateMask.Duration) ? incoming.DurationMicroseconds : old.DurationMicroseconds,
            mask.HasFlag(EffectUpdateMask.StartDelay) ? incoming.StartDelayMicroseconds : old.StartDelayMicroseconds,
            mask.HasFlag(EffectUpdateMask.SamplePeriod) ? incoming.SamplePeriodMicroseconds : old.SamplePeriodMicroseconds,
            mask.HasFlag(EffectUpdateMask.Gain) ? incoming.Gain : old.Gain,
            mask.HasFlag(EffectUpdateMask.Direction) ? incoming.Direction : old.Direction,
            mask.HasFlag(EffectUpdateMask.Envelope) ? incoming.Envelope : old.Envelope,
            axisIdentifier);
        EffectDefinition source = mask.HasFlag(EffectUpdateMask.TypeSpecific) ? update : existing;
        merged = source switch
        {
            ConstantEffectDefinition value => value with { Common = common },
            RampEffectDefinition value => value with { Common = common },
            PeriodicEffectDefinition value => value with { Common = common },
            ConditionEffectDefinition value => value with { Common = common },
            CustomEffectDefinition value => new CustomEffectDefinition(common, value.Samples.Span),
            _ => existing,
        };
        return EffectDefinitionValidator.TryValidate(merged, out _);
    }

    private int FindSession(ulong id)
    {
        if (id == 0)
        {
            return -1;
        }

        for (int i = 0; i < sessions.Length; i++)
        {
            if (sessions[i]?.Id == id)
            {
                return i;
            }
        }

        return -1;
    }

    private int FindFreeSession()
    {
        for (int i = 0; i < sessions.Length; i++)
        {
            if (sessions[i] is null)
            {
                return i;
            }
        }

        return -1;
    }

    private ulong AllocateSessionId()
    {
        ulong first = nextSessionId;
        do
        {
            ulong candidate = nextSessionId++;
            if (nextSessionId == 0)
            {
                nextSessionId = 1;
            }

            if (candidate != 0 && FindSession(candidate) < 0)
            {
                return candidate;
            }
        }
        while (nextSessionId != first);

        throw new InvalidOperationException("No session identifier is available.");
    }

    private static BrokerResult Map(EngineResult result) => result switch
    {
        EngineResult.Ok => BrokerResult.Ok,
        EngineResult.InvalidArgument => BrokerResult.InvalidArgument,
        EngineResult.DeviceFull => BrokerResult.DeviceFull,
        EngineResult.NotFound or EngineResult.StaleHandle => BrokerResult.NotFound,
        _ => BrokerResult.InternalError,
    };

    private BrokerResult ApplyRuntimeSettings(RuntimeSettings settings) =>
        RuntimeSettingsApplier?.Invoke(settings) ?? SetRuntimeSettings(settings);

    private sealed class Session(
        ulong id,
        EffectEngine engine,
        long lastHeartbeatMicroseconds,
        string? executablePath)
    {
        public ulong Id { get; } = id;

        public EffectEngine Engine { get; } = engine;

        public long LastHeartbeatMicroseconds { get; set; } = lastHeartbeatMicroseconds;

        public string? ExecutablePath { get; } = executablePath;
    }

    private readonly record struct ForceTestState(
        ulong OwnerSessionId,
        ForceTestDirection Direction,
        long StartedAtMicroseconds,
        long RenewedAtMicroseconds)
    {
        public bool IsActive => OwnerSessionId != 0 && Direction != ForceTestDirection.Stop;
    }

    private readonly record struct Drain(EffectEngine? Engine, int SessionIndex, bool ClearSessionAfterDrain);
}
