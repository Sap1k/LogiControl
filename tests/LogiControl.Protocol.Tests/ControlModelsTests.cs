// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Protocol;

namespace LogiControl.Protocol.Tests;

public sealed class ControlModelsTests
{
    [Fact]
    public void PercentageSettingsRoundTripProtocolValuesAndKeepDisabledSoftStopStrength()
    {
        var settings = new WheelTuningSettings(540, 75, 60, 50, 40, 30, 20, false, 35);

        RuntimeSettings runtime = settings.ToRuntimeSettings();
        WheelTuningSettings roundTrip = WheelTuningSettings.FromRuntimeSettings(runtime, settings.SoftStopPercent);

        Assert.Equal(7_500, runtime.MasterGain);
        Assert.Equal(0, runtime.BoundaryForce);
        Assert.False(roundTrip.SoftStopEnabled);
        Assert.Equal(35, roundTrip.SoftStopPercent);
        Assert.True(roundTrip.TryValidate(
            ClassicWheelCatalog.GetDefinition(WheelModel.DrivingForceGT), out _));
    }

    [Fact]
    public void DiscreteDrivingForceProRangeRejectsIntermediateValue()
    {
        WheelTuningSettings settings = WheelTuningSettings.Default with { RangeDegrees = 540 };

        Assert.False(settings.TryValidate(
            ClassicWheelCatalog.GetDefinition(WheelModel.DrivingForcePro), out string error));
        Assert.Contains("does not support", error);
    }
}
