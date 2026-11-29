// SPDX-License-Identifier: GPL-3.0-or-later

using System.IO.Compression;
using System.IO;
using LogiControl.Protocol;

namespace LogiControl.UI.Tests;

public sealed class UiPresentationTests
{
    [Theory]
    [InlineData(AppPage.Overview)]
    [InlineData(AppPage.Wheel)]
    [InlineData(AppPage.Profiles)]
    [InlineData(AppPage.InputTest)]
    [InlineData(AppPage.Diagnostics)]
    [InlineData(AppPage.Settings)]
    public void SidebarSelectionMatchesTheVisiblePage(AppPage current)
    {
        var selected = new PageSelectedConverter();
        var visible = new PageVisibilityConverter();
        foreach (AppPage candidate in Enum.GetValues<AppPage>())
        {
            Assert.Equal(current == candidate, selected.Convert(current, typeof(bool), candidate.ToString(), System.Globalization.CultureInfo.InvariantCulture));
            Assert.Equal(current == candidate ? System.Windows.Visibility.Visible : System.Windows.Visibility.Collapsed,
                visible.Convert(current, typeof(System.Windows.Visibility), candidate.ToString(), System.Globalization.CultureInfo.InvariantCulture));
        }
    }

    [Fact]
    public void ApplicationSearchMatchesFriendlyMetadataAndExecutableName()
    {
        var application = new RecentApplicationInfo(
            @"C:\Games\TruckSim.exe", "European Truck Simulator", "SCS Software", DateTimeOffset.UtcNow);

        Assert.True(MainViewModel.MatchesApplicationSearch(application, "truck"));
        Assert.True(MainViewModel.MatchesApplicationSearch(application, "SCS"));
        Assert.True(MainViewModel.MatchesApplicationSearch(application, "TruckSim.exe"));
        Assert.False(MainViewModel.MatchesApplicationSearch(application, "rally"));
    }

    [Fact]
    public void SupportBundleRedactsPathsAndStableIdentifiersByDefault()
    {
        string privatePath = @"C:\Users\PrivateName\Games\Truck.exe";
        Guid configurationId = Guid.NewGuid();
        var wheel = new WheelControlInfo(
            configurationId, 1, WheelModel.DrivingForceGT, "DFGT", 0x1326, 0xC29A,
            @"\\?\hid#private-device", 7, "ready", true, true, 40, 900, [],
            "HidUsb", "Microsoft", @"C:\Windows\INF\input.inf", 9, 8, 132);
        var state = new BrokerControlSnapshot(
            true, false, 0, 0, true, privatePath, "Truck", "Default",
            WheelTuningSettings.Default, [wheel]);
        var snapshot = new DiagnosticSnapshot(
            "1.0", "Windows", true, state, default,
            [new DiagnosticEntry(DateTimeOffset.UtcNow, "error", "test", $"Failed at {privatePath} for {configurationId}")]);
        string zipPath = Path.Combine(Path.GetTempPath(), $"logicontrol-ui-{Guid.NewGuid():N}.zip");
        try
        {
            SupportBundleExporter.Export(zipPath, snapshot, includePrivateDetails: false);
            using ZipArchive archive = ZipFile.OpenRead(zipPath);
            Assert.Equal(4, archive.Entries.Count);
            using var reader = new StreamReader(archive.GetEntry("diagnostics.json")!.Open());
            string json = reader.ReadToEnd();
            Assert.DoesNotContain(privatePath, json, StringComparison.OrdinalIgnoreCase);
            Assert.DoesNotContain(configurationId.ToString(), json, StringComparison.OrdinalIgnoreCase);
            Assert.Contains("redacted", json, StringComparison.OrdinalIgnoreCase);
        }
        finally
        {
            File.Delete(zipPath);
        }
    }
}
