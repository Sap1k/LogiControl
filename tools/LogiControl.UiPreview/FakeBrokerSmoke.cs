// SPDX-License-Identifier: GPL-3.0-or-later

using System.IO;
using System.Windows;
using System.Windows.Automation.Peers;
using System.Windows.Automation.Provider;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Threading;
using LogiControl.Broker;
using LogiControl.Hid;
using LogiControl.UI;

namespace LogiControl.UiPreview;

internal static class FakeBrokerSmoke
{
    public static async Task RunAsync(string output)
    {
        string pipeName = $"LogiControl.UiPreview.{Guid.NewGuid():N}";
        string storePath = Path.Combine(output, "fake-state", Guid.NewGuid().ToString("N"), "profiles.v1.json");
        using var cancellation = new CancellationTokenSource(TimeSpan.FromSeconds(30));
        var clock = new QpcMonotonicClock();
        var coordinator = new BrokerSessionCoordinator(clock);
        using var runtime = new EffectRuntime(coordinator, clock, new NullForceFeedbackOutputSink());
        runtime.Start();
        var store = new BrokerProfileStore(storePath);
        var monitor = new BrokerInputMonitor(() => new HidDeviceSnapshot(
            "fake", "fake", 0x046D, 0xC29A, 0x1326, 1, 4, 9, 8, 0), new SyntheticHidInputReader());
        var service = new BrokerControlService(coordinator, runtime, null, store, new DiagnosticBuffer(),
            cancellation.Cancel, monitor, fakeHid: true);
        coordinator.RuntimeSettingsResolver = service.ResolveRuntimeSettings;
        var server = new SemanticPipeServer(coordinator, runtime, true, service, pipeName);
        Task serverTask = server.RunAsync(cancellation.Token);
        await using var vm = new MainViewModel(new BrokerHostService(true, pipeName));
        var window = new MainWindow { DataContext = vm, ShowInTaskbar = false };
        try
        {
            window.Show();
            await vm.StartAsync();
            Check(vm.IsBrokerRunning && vm.SelectedWheel is not null, "The UI did not connect to the fake wheel.");
            Check(!vm.CanRemoveWheel && !vm.RemoveWheelCommand.CanExecute(null), "Connected wheel removal must be disabled.");
            foreach (AppPage page in Enum.GetValues<AppPage>())
            {
                bool switching = vm.CurrentPage != page;
                vm.NavigateCommand.Execute(page.ToString());
                await WaitAsync(() => vm.CurrentPage == page, cancellation.Token);
                await Task.Delay(35, cancellation.Token);
                if (switching && UiMotion.IsEnabled)
                {
                    FrameworkElement shown = (FrameworkElement)window.FindName("PageContent");
                    Check(shown.Opacity < 0.95 && shown.RenderTransform.Value.OffsetY > 0.2,
                        $"Navigating to {page} did not produce a visible entrance animation.");
                }
                await Task.Delay(240, cancellation.Token);
                if (page == AppPage.Wheel)
                {
                    vm.RangeDegrees = 540;
                    vm.MasterPercent = 65;
                    Check(vm.SaveCommand.CanExecute(null), "Save should be enabled for the modified default.");
                    vm.SaveCommand.Execute(null);
                    await WaitAsync(() => !vm.IsDirty, cancellation.Token);
                    Check(service.QuerySnapshot().ActiveSettings.RangeDegrees == 540, "The default was not applied.");
                }
                if (page == AppPage.Profiles)
                {
                    vm.NewProfileCommand.Execute(null);
                    vm.ProfileName = "Preview game";
                    vm.ProductName = "Preview game";
                    vm.ExecutablePath = @"C:\LogiControl-Fixtures\PreviewGame.exe";
                    vm.SaveCommand.Execute(null);
                    await WaitAsync(() => !vm.IsDirty, cancellation.Token);
                    Check(store.GetProfiles(vm.SelectedWheel!.ConfigurationId, vm.SelectedWheel.Model, vm.SelectedWheel.DisplayName).Profiles.Count == 1,
                        "The game profile was not persisted.");
                }
                if (page == AppPage.InputTest)
                {
                    await WaitAsync(() => vm.Axes.Count > 0, cancellation.Token);
                    int inputUpdates = 0;
                    vm.Axes[0].PropertyChanged += (_, eventArgs) =>
                    {
                        if (eventArgs.PropertyName == nameof(MainViewModel.InputAxisState.RawValue)) inputUpdates++;
                    };
                    await Task.Delay(150, cancellation.Token);
                    Check(inputUpdates >= 2, "Visible Input Test did not deliver multiple in-place updates within 150 ms.");
                    Check(vm.CanTestForce, "The ready fake wheel did not enable the broker-controlled force test.");
                    await vm.BeginForceTestAsync(Protocol.ForceTestDirection.Right);
                    await WaitAsync(() => runtime.Invoke(() => coordinator.HasActiveEffects, TimeSpan.FromSeconds(1)), cancellation.Token);
                    await vm.EndForceTestAsync();
                    await WaitAsync(() => !runtime.Invoke(() => coordinator.HasActiveEffects, TimeSpan.FromSeconds(1)), cancellation.Token);
                    await vm.SetWindowVisibleAsync(false);
                    Check(!monitor.Snapshot.IsMonitoring, "Hiding the window did not stop input monitoring.");
                    await vm.SetWindowVisibleAsync(true);
                    Check(monitor.Snapshot.IsMonitoring, "Showing Input Test did not resume monitoring.");
                }
            }
            Check(!monitor.Snapshot.IsMonitoring, "Navigating away left input monitoring running.");
            vm.EmergencyStopCommand.Execute(null);
            await Task.Delay(100, cancellation.Token);
            Check(vm.IsBrokerRunning, "Emergency Stop stopped the broker.");
            Check(service.QuerySnapshot().EmergencyStopLatched,
                "Emergency Stop did not remain latched after the command returned.");
            await WaitAsync(() => vm.IsEmergencyStopLatched, cancellation.Token);
            window.UpdateLayout();
            Button reset = Descendants(window).OfType<Button>().Single(button =>
                Equals(button.Content, "Reset Emergency Stop") && button.IsVisible);
            ConfirmEmergencyReset(reset);
            await WaitAsync(() => !vm.IsEmergencyStopLatched, cancellation.Token);
            Check(!service.QuerySnapshot().EmergencyStopLatched,
                "The confirmed UI action did not reset Emergency Stop.");
            Check(await vm.StopForExitAsync(), "Exit was not acknowledged.");
            Check(!vm.IsBrokerRunning, "Exit left the broker running.");
            Console.WriteLine("Fake broker UI smoke passed: six pages, default/profile save, input visibility, Emergency Stop, graceful exit.");
        }
        finally
        {
            window.Hide();
            await cancellation.CancelAsync();
            await monitor.StopAsync();
            try { await serverTask; } catch (OperationCanceledException) { }
        }
    }

    private static async Task WaitAsync(Func<bool> condition, CancellationToken cancellationToken)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(TimeSpan.FromSeconds(5));
        while (!condition()) await Task.Delay(25, timeout.Token);
    }

    private static IEnumerable<DependencyObject> Descendants(DependencyObject parent)
    {
        for (int i = 0; i < VisualTreeHelper.GetChildrenCount(parent); i++)
        {
            DependencyObject child = VisualTreeHelper.GetChild(parent, i);
            yield return child;
            foreach (DependencyObject descendant in Descendants(child)) yield return descendant;
        }
    }

    private static void ConfirmEmergencyReset(Button reset)
    {
        var timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(50) };
        int attempts = 0;
        timer.Tick += (_, _) =>
        {
            Window? dialog = Application.Current.Windows.OfType<Window>()
                .FirstOrDefault(value => value.Title == "Reset Emergency Stop");
            if (dialog is null)
            {
                if (++attempts > 40)
                {
                    timer.Stop();
                    throw new InvalidOperationException("Emergency Stop reset confirmation did not open.");
                }
                return;
            }

            timer.Stop();
            Invoke(Descendants(dialog).OfType<Button>().Single(button =>
                Equals(button.Content, "Reset Emergency Stop")));
        };
        timer.Start();
        Invoke(reset);
    }

    private static void Invoke(Button button)
    {
        Check(button.IsVisible && button.IsEnabled, $"Button {button.Content} should be interactive.");
        ((IInvokeProvider)new ButtonAutomationPeer(button).GetPattern(PatternInterface.Invoke)).Invoke();
    }

    private static void Check(bool condition, string message)
    {
        if (!condition) throw new InvalidOperationException(message);
    }
}
