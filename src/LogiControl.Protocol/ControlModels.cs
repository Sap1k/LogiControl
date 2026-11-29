// SPDX-License-Identifier: GPL-3.0-or-later

namespace LogiControl.Protocol;

public readonly record struct WheelTuningSettings(
    int RangeDegrees,
    int MasterPercent,
    int PeriodicPercent,
    int SpringPercent,
    int DamperPercent,
    int FrictionPercent,
    int IdleAutocenterPercent,
    bool SoftStopEnabled,
    int SoftStopPercent)
{
    public static WheelTuningSettings Default => new(900, 100, 100, 100, 100, 100, 0, true, 30);

    public RuntimeSettings ToRuntimeSettings() => new(
        RangeDegrees,
        ToProtocolGain(MasterPercent),
        ToProtocolGain(PeriodicPercent),
        ToProtocolGain(SpringPercent),
        ToProtocolGain(DamperPercent),
        ToProtocolGain(FrictionPercent),
        SoftStopEnabled ? ToProtocolGain(SoftStopPercent) : 0,
        ToProtocolGain(IdleAutocenterPercent));

    public static WheelTuningSettings FromRuntimeSettings(RuntimeSettings settings, int rememberedSoftStopPercent = 30) => new(
        settings.RangeDegrees,
        ToPercent(settings.MasterGain),
        ToPercent(settings.PeriodicGain),
        ToPercent(settings.SpringGain),
        ToPercent(settings.DamperGain),
        ToPercent(settings.FrictionGain),
        ToPercent(settings.IdleAutocenter),
        settings.BoundaryForce > 0,
        settings.BoundaryForce > 0 ? ToPercent(settings.BoundaryForce) : Math.Clamp(rememberedSoftStopPercent, 0, 100));

    public bool TryValidate(WheelDefinition definition, out string error)
    {
        ArgumentNullException.ThrowIfNull(definition);
        if (!definition.SteeringRange.Supports(RangeDegrees))
        {
            error = $"{definition.DisplayName} does not support a {RangeDegrees}-degree range.";
            return false;
        }

        if (!AllPercentagesValid())
        {
            error = "Force-feedback percentages must be between 0 and 100.";
            return false;
        }

        error = string.Empty;
        return true;
    }

    private bool AllPercentagesValid() =>
        InPercentRange(MasterPercent) && InPercentRange(PeriodicPercent) &&
        InPercentRange(SpringPercent) && InPercentRange(DamperPercent) &&
        InPercentRange(FrictionPercent) && InPercentRange(IdleAutocenterPercent) &&
        InPercentRange(SoftStopPercent);

    private static bool InPercentRange(int value) => value is >= 0 and <= 100;

    private static int ToProtocolGain(int value) => checked(value * 100);

    private static int ToPercent(int value) => Math.Clamp((int)Math.Round(value / 100d), 0, 100);
}

public sealed record WheelControlInfo(
    Guid ConfigurationId,
    ulong DeviceId,
    WheelModel Model,
    string DisplayName,
    ushort VersionNumber,
    ushort PresentedProductId,
    string DevicePath,
    byte LifecycleState,
    string LifecycleReason,
    bool IsSelected,
    bool IsReady,
    int MinimumRangeDegrees,
    int MaximumRangeDegrees,
    IReadOnlyList<int> DiscreteRanges,
    string? DriverService = null,
    string? DriverProvider = null,
    string? DriverInfPath = null,
    ushort InputReportByteLength = 0,
    ushort OutputReportByteLength = 0,
    ushort FeatureReportByteLength = 0,
    WheelIdentityStatus IdentityStatus = WheelIdentityStatus.Confirmed)
{
    public string ConnectionStatus
    {
        get
        {
            string instance = DeviceId == 0
                ? ConfigurationId.ToString("N")[..8]
                : $"wheel {DeviceId}";
            if (IdentityStatus == WheelIdentityStatus.Conflicting)
            {
                return $"Identity conflict, read-only, {instance}";
            }

            return DeviceId == 0
                ? $"Saved, disconnected, {instance}"
                : $"Connected, {(IsReady ? "ready" : "preparing")}, {instance}";
        }
    }
}

public enum WheelIdentityStatus : byte
{
    Confirmed,
    Conflicting,
}

public enum ForceTestDirection : sbyte
{
    Left = -1,
    Stop = 0,
    Right = 1,
}

public sealed record ForceTestRequest(Guid WheelConfigurationId, ForceTestDirection Direction);

public sealed record BrokerControlSnapshot(
    bool DeviceReady,
    bool HasActiveEffects,
    int ProviderSessionCount,
    int DownloadedEffectCount,
    bool IsAutomaticSelection,
    string? ActiveExecutablePath,
    string? ActiveApplicationName,
    string? ActiveProfileName,
    WheelTuningSettings ActiveSettings,
    IReadOnlyList<WheelControlInfo> Wheels,
    bool EmergencyStopLatched = false);

public sealed record GameProfileInfo(
    Guid Id,
    Guid WheelConfigurationId,
    string Name,
    string ExecutablePath,
    string ProductName,
    string Publisher,
    WheelTuningSettings Settings,
    DateTimeOffset CreatedAt,
    DateTimeOffset UpdatedAt,
    DateTimeOffset? LastUsedAt);

public sealed record WheelProfileSet(
    Guid WheelConfigurationId,
    WheelModel Model,
    string WheelDisplayName,
    WheelTuningSettings DefaultSettings,
    IReadOnlyList<GameProfileInfo> Profiles);

public sealed record UpsertProfileRequest(
    Guid WheelConfigurationId,
    Guid Id,
    string Name,
    string ExecutablePath,
    string ProductName,
    string Publisher,
    WheelTuningSettings Settings);

public sealed record DeleteProfileRequest(Guid WheelConfigurationId, Guid ProfileId);

public sealed record SetWheelDefaultRequest(Guid WheelConfigurationId, WheelTuningSettings Settings);

public sealed record RecentApplicationInfo(
    string ExecutablePath,
    string ProductName,
    string Publisher,
    DateTimeOffset LastSeenAt)
{
    public string ExecutableName => Path.GetFileName(ExecutablePath);
}

public sealed record InputControlValue(
    ushort UsagePage,
    ushort Usage,
    string Name,
    int RawValue,
    int LogicalMinimum,
    int LogicalMaximum,
    double NormalizedValue);

public sealed record InputSnapshot(
    bool IsMonitoring,
    long Sequence,
    DateTimeOffset SampledAt,
    IReadOnlyList<InputControlValue> Axes,
    IReadOnlyList<int> PressedButtons,
    string? Error);

public sealed record DiagnosticEntry(
    DateTimeOffset Timestamp,
    string Severity,
    string Area,
    string Message);

public sealed record DiagnosticPageRequest(int Offset, int Count = 32);

public sealed record DiagnosticEventPage(int Offset, int TotalCount, IReadOnlyList<DiagnosticEntry> Entries);

public sealed record DiagnosticSnapshot(
    string BrokerVersion,
    string OperatingSystem,
    bool? MemoryIntegrityEnabled,
    BrokerControlSnapshot State,
    BrokerTelemetryStatus Telemetry,
    IReadOnlyList<DiagnosticEntry> RecentEvents);

public readonly record struct BrokerTelemetryStatus(
    long Ticks,
    long MissedDeadlines,
    long Overruns,
    long Commands,
    long MixerAllocatedBytes,
    long TicksWithAllocations,
    long DesiredPublications,
    long BarrierPublications,
    long CoalescedReports,
    long HidSubmissions,
    long HidCompletions,
    long WriteFailures,
    long MaximumQueueDepth);
