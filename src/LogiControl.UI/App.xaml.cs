// SPDX-License-Identifier: GPL-3.0-or-later

using System.ComponentModel;
using System.Security.Principal;
using System.Windows;
using Microsoft.Win32;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using ContextMenu = System.Windows.Controls.ContextMenu;
using MenuItem = System.Windows.Controls.MenuItem;

namespace LogiControl.UI;

public partial class App : System.Windows.Application
{
    internal bool SuppressStartupForPreview { get; init; }
    private Mutex? instanceMutex;
    private EventWaitHandle? activateEvent;
    private CancellationTokenSource? activationCancellation;
    private TrayIconService? trayIcon;
    public bool IsTrayAvailable => trayIcon?.IsRegistered == true;
    private MainViewModel? viewModel;
    private MainWindow? window;
    private bool exiting;
    private bool wasRunning;

    protected override async void OnStartup(StartupEventArgs e)
    {
        if (SuppressStartupForPreview) return;
        base.OnStartup(e);
        string user = WindowsIdentity.GetCurrent().User?.Value ?? Environment.UserName;
        string mutexName = $"Local\\LogiControl.UI.{user}";
        string activationName = $"Local\\LogiControl.UI.Activate.{user}";
        instanceMutex = new Mutex(initiallyOwned: true, mutexName, out bool created);
        if (!created)
        {
            try
            {
                using EventWaitHandle existing = EventWaitHandle.OpenExisting(activationName);
                existing.Set();
            }
            catch (WaitHandleCannotBeOpenedException)
            {
            }

            Shutdown();
            return;
        }

        activateEvent = new EventWaitHandle(false, EventResetMode.AutoReset, activationName);
        activationCancellation = new CancellationTokenSource();
        _ = Task.Run(() => WatchActivation(activationCancellation.Token));
        ThemeService.Apply(Resources);
        SystemEvents.UserPreferenceChanged += OnUserPreferenceChanged;
        var host = new BrokerHostService(e.Args.Contains("--fake-hid", StringComparer.OrdinalIgnoreCase));
        viewModel = new MainViewModel(host);
        window = new MainWindow { DataContext = viewModel };
        MainWindow = window;
        viewModel.PropertyChanged += OnViewModelPropertyChanged;
        CreateTrayIcon();
        if (!e.Args.Contains("--tray", StringComparer.OrdinalIgnoreCase))
        {
            ShowWindow();
        }

        await viewModel.StartAsync();
    }

    public void ShowWindow()
    {
        if (window is null)
        {
            return;
        }

        window.Show();
        if (window.WindowState == WindowState.Minimized)
        {
            window.WindowState = WindowState.Normal;
        }

        window.Activate();
    }

    public async Task ExitAsync()
    {
        if (exiting || viewModel is null || !await viewModel.CanHideAsync())
        {
            return;
        }

        exiting = true;
        try
        {
            if (!await viewModel.StopForExitAsync())
            {
                exiting = false;
                return;
            }

            await viewModel.DisposeAsync();
        }
        catch (Exception exception)
        {
            DialogService.Show(exception.Message, "LogiControl shutdown", MessageBoxButton.OK, MessageBoxImage.Warning);
            exiting = false;
            return;
        }

        trayIcon?.Dispose();
        trayIcon = null;
        Shutdown();
    }

    private void CreateTrayIcon()
    {
        if (window is null) return;
        try
        {
            trayIcon = new TrayIconService(window);
            trayIcon.OpenRequested += (_, _) => ShowWindow();
            trayIcon.MenuRequested += (_, _) => OpenTrayMenu();
            trayIcon.RegistrationFailed += (_, _) => ShowWindow();
        }
        catch (Win32Exception exception)
        {
            ShowWindow();
            DialogService.Show(window, exception.Message, "LogiControl tray icon",
                MessageBoxButton.OK, MessageBoxImage.Warning);
        }
    }

    private void OpenTrayMenu()
    {
        if (viewModel is null || window is null) return;
        var menu = new ContextMenu { Placement = PlacementMode.MousePoint, PlacementTarget = window };
        var open = new MenuItem { Header = "Open LogiControl", FontWeight = FontWeights.SemiBold };
        open.Click += (_, _) => ShowWindow();
        menu.Items.Add(open);
        menu.Items.Add(new MenuItem { Header = viewModel.StatusText, IsEnabled = false });
        menu.Items.Add(new MenuItem { Header = viewModel.ActiveProfile, IsEnabled = false });
        menu.Items.Add(new Separator());
        menu.Items.Add(viewModel.IsBrokerRunning
            ? new MenuItem { Header = "Stop broker", Command = viewModel.StopBrokerCommand }
            : new MenuItem { Header = viewModel.StatusText == "Broker connection lost" ? "Restart broker" : "Start broker", Command = viewModel.StartBrokerCommand });
        menu.Items.Add(viewModel.IsEmergencyStopLatched
            ? new MenuItem { Header = "Reset Emergency Stop", Command = viewModel.ResetEmergencyStopCommand }
            : new MenuItem { Header = "Emergency stop", Command = viewModel.EmergencyStopCommand });
        menu.Items.Add(new Separator());
        var exit = new MenuItem { Header = "Exit" };
        exit.Click += async (_, _) => await ExitAsync();
        menu.Items.Add(exit);
        menu.IsOpen = true;
    }
    private void OnViewModelPropertyChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (trayIcon is null || viewModel is null)
        {
            return;
        }

        if (e.PropertyName == nameof(MainViewModel.StatusText))
        {
            trayIcon.SetStatus(viewModel.StatusText);
        }

        if (e.PropertyName == nameof(MainViewModel.IsBrokerRunning))
        {
            if (wasRunning && !viewModel.IsBrokerRunning && !exiting && !viewModel.IsStoppingBroker)
            {
                trayIcon.ShowProblem(viewModel.StatusDetail);
            }

            wasRunning = viewModel.IsBrokerRunning;
        }
    }

    private void WatchActivation(CancellationToken cancellationToken)
    {
        if (activateEvent is null)
        {
            return;
        }

        WaitHandle[] waits = [activateEvent, cancellationToken.WaitHandle];
        while (WaitHandle.WaitAny(waits) == 0)
        {
            Dispatcher.BeginInvoke(ShowWindow);
        }
    }

    private void OnUserPreferenceChanged(object sender, UserPreferenceChangedEventArgs e) =>
        Dispatcher.BeginInvoke(() => ThemeService.Apply(Resources));

    protected override void OnExit(ExitEventArgs e)
    {
        SystemEvents.UserPreferenceChanged -= OnUserPreferenceChanged;
        activationCancellation?.Cancel();
        trayIcon?.Dispose();
        activateEvent?.Dispose();
        activationCancellation?.Dispose();
        if (instanceMutex is not null)
        {
            try { instanceMutex.ReleaseMutex(); } catch (ApplicationException) { }
            instanceMutex.Dispose();
        }

        base.OnExit(e);
    }
}
