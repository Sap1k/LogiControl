// SPDX-License-Identifier: GPL-3.0-or-later

using System.IO;
using System.Windows;
using System.Windows.Automation.Peers;
using System.Windows.Automation.Provider;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Threading;
using LogiControl.Broker;
using LogiControl.Protocol;
using LogiControl.UI;

namespace LogiControl.UiPreview;

internal static class ProfilePrerequisiteSmoke
{
    public static async Task RunAsync(string output)
    {
        string pipeName = $"LogiControl.ProfilePreview.{Guid.NewGuid():N}";
        string storePath = Path.Combine(output, "fake-state", Guid.NewGuid().ToString("N"), "profiles.v1.json");
        using var cancellation = new CancellationTokenSource(TimeSpan.FromSeconds(20));
        var clock = new QpcMonotonicClock();
        var coordinator = new BrokerSessionCoordinator(clock);
        using var runtime = new EffectRuntime(coordinator, clock, new NullForceFeedbackOutputSink());
        runtime.Start();
        var store = new BrokerProfileStore(storePath);
        // No device manager and no synthetic wheel: start with no known wheel configuration.
        var service = new BrokerControlService(coordinator, runtime, null, store, new DiagnosticBuffer(), cancellation.Cancel);
        var server = new SemanticPipeServer(coordinator, runtime, false, service, pipeName);
        Task serverTask = server.RunAsync(cancellation.Token);
        await using var vm = new MainViewModel(new BrokerHostService(true, pipeName));
        var window = new MainWindow { DataContext = vm, ShowInTaskbar = false };
        try
        {
            window.Show();
            await vm.StartAsync();
            vm.NavigateCommand.Execute("Profiles");
            await WaitAsync(() => vm.CurrentPage == AppPage.Profiles, cancellation.Token);
            window.UpdateLayout();
            var requirements = (FrameworkElement)window.FindName("ProfileRequirements");
            var content = (FrameworkElement)window.FindName("WheelProfilesContent");
            Check(requirements.IsVisible && !content.IsVisible && !vm.NewProfileCommand.CanExecute(null),
                "No-wheel state should explain the prerequisite and hide inactive editing controls.");

            Guid wheelId = Guid.NewGuid();
            store.SetDefault(wheelId, WheelModel.G27, "G27 Racing Wheel", WheelTuningSettings.Default);
            vm.RefreshCommand.Execute(null);
            await WaitAsync(() => vm.SelectedWheel?.ConfigurationId == wheelId && vm.RangeMinimum == 40, cancellation.Token);
            window.UpdateLayout();
            Button newProfile = Descendants(window).OfType<Button>().Single(button => Equals(button.Content, "New profile"));
            Check(content.IsVisible && !requirements.IsVisible && newProfile.IsEnabled,
                "Discovering a wheel configuration did not update the actual Profiles button.");
            Check(vm.ProfileWheelDetail.Contains("disconnected", StringComparison.OrdinalIgnoreCase), "Disconnected context is missing.");

            vm.ProfileName = "Saved wheel profile";
            vm.ExecutablePath = @"C:\LogiControl-Fixtures\Game.exe";
            vm.RangeDegrees = 540;
            Button save = Descendants(content).OfType<Button>().Single(button => Equals(button.Content, "Save"));
            Invoke(save);
            await WaitAsync(() => vm.SelectedProfile is not null && !vm.IsDirty, cancellation.Token);
            Check(service.QueryProfiles(wheelId).Profiles.Count == 1, "Saving for a known disconnected wheel failed.");
            Check(coordinator.RuntimeSettings.RangeDegrees == 900, "Editing a disconnected wheel must not apply settings to the active runtime.");
            Invoke(newProfile);
            await WaitAsync(() => vm.SelectedProfile is null && vm.ProfileName == "New game profile", cancellation.Token);

            vm.NavigateCommand.Execute("Wheel");
            await WaitAsync(() => vm.CurrentPage == AppPage.Wheel && vm.RangeDegrees == 900, cancellation.Token);
            window.UpdateLayout();
            Button remove = Descendants(window).OfType<Button>().Single(button => Equals(button.Content, "Remove saved wheel"));
            Check(vm.CanRemoveWheel && remove.IsEnabled, "Disconnected wheels must be removable.");
            vm.MasterPercent = 80;
            ChooseRemovalAnswer(remove, "Keep wheel");
            await WaitAsync(() => vm.RemoveWheelCommand.CanExecute(null), cancellation.Token);
            Check(vm.IsDirty && store.GetWheelConfigurations().Count == 1, "Canceling wheel removal lost the configuration or draft.");
            ChooseRemovalAnswer(remove, "Remove wheel");
            await WaitAsync(() => vm.Wheels.Count == 0 && !vm.IsDirty && vm.SelectedProfile is null, cancellation.Token);
            Check(new BrokerProfileStore(storePath).GetWheelConfigurations().Count == 0, "Removed wheel survived a store restart.");
            vm.RefreshCommand.Execute(null);
            await Task.Delay(150, cancellation.Token);
            Check(vm.SelectedWheel is null && vm.Profiles.Count == 0, "The UI cache resurrected a removed wheel.");
            vm.NavigateCommand.Execute("Profiles");
            await WaitAsync(() => vm.CurrentPage == AppPage.Profiles, cancellation.Token);

            await vm.StopForExitAsync();
            window.UpdateLayout();
            Check(requirements.IsVisible && !newProfile.IsEnabled && vm.ProfileRequirementTitle.Contains("Start the broker", StringComparison.Ordinal),
                "Broker-off mode must explain why editing is unavailable.");
            Console.WriteLine("Profile prerequisite smoke passed: no wheel, disconnected save, cancel/confirm wheel removal, persistence, cache cleanup, broker stopped.");
        }
        finally
        {
            window.Hide();
            await cancellation.CancelAsync();
            try { await serverTask; } catch (OperationCanceledException) { }
        }
    }

    private static void Invoke(Button button)
    {
        Check(button.IsVisible && button.IsEnabled, $"Button {button.Content} should be interactive.");
        ((IInvokeProvider)new ButtonAutomationPeer(button).GetPattern(PatternInterface.Invoke)).Invoke();
    }

    private static void ChooseRemovalAnswer(Button remove, string answer)
    {
        var timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(50) };
        int attempts = 0;
        timer.Tick += (_, _) =>
        {
            Window? dialog = Application.Current.Windows.OfType<Window>().FirstOrDefault(value => value.Title == "Remove saved wheel");
            if (dialog is null)
            {
                if (++attempts > 40) { timer.Stop(); throw new InvalidOperationException("Removal confirmation did not open."); }
                return;
            }
            timer.Stop();
            Check(Descendants(dialog).OfType<TextBlock>().Any(text => text.Text.Contains("all game profiles", StringComparison.Ordinal)),
                "Removal confirmation must explain that profiles are removed, too.");
            Invoke(Descendants(dialog).OfType<Button>().Single(button => Equals(button.Content, answer)));
        };
        timer.Start();
        Invoke(remove);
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

    private static async Task WaitAsync(Func<bool> condition, CancellationToken cancellationToken)
    {
        while (!condition()) await Task.Delay(25, cancellationToken);
        await Task.Delay(100, cancellationToken);
    }

    private static void Check(bool value, string message)
    {
        if (!value) throw new InvalidOperationException(message);
    }
}
