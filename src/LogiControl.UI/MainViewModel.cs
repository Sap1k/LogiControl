// SPDX-License-Identifier: GPL-3.0-or-later

using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Text.Json;
using System.Windows;
using System.Windows.Input;
using System.Windows.Threading;
using System.Windows.Data;
using LogiControl.Client;
using LogiControl.Protocol;

namespace LogiControl.UI;

public enum AppPage
{
    Overview,
    Wheel,
    Profiles,
    InputTest,
    Diagnostics,
    Settings,
}

public sealed class MainViewModel : ViewModelBase, IAsyncDisposable
{
    public const int MaximumVisibleDiagnosticEvents = 32;
    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        WriteIndented = true,
    };

    private readonly BrokerHostService host;
    private readonly DispatcherTimer timer;
    private readonly DispatcherTimer inputTimer;
    private readonly Dictionary<string, AxisObservation> observations = new(StringComparer.Ordinal);
    private InputSessionState inputSession = InputSessionState.Stopped;
    private readonly WheelWorkspaceState workspace = new();
    private ShellState shell = new(false, false, false, true);
    private bool showAdvanced;
    private bool includePrivateDetails;
    private bool startupEnabled;
    private string statusText = "Starting broker…";
    private string statusDetail = "Connecting to the per-user force-feedback broker.";
    private string activeApplication = "No game is using force feedback";
    private string activeProfile = "Wheel default";
    private string inputHint = "Open this page with a ready wheel to begin monitoring.";
    private AppPage currentPage;
    private string profileName = string.Empty;
    private string executablePath = string.Empty;
    private string productName = string.Empty;
    private string publisher = string.Empty;
    private string applicationSearchText = string.Empty;
    private int rangeDegrees = 900;
    private int rangeMinimum = 40;
    private int rangeMaximum = 900;
    private int masterPercent = 100;
    private int periodicPercent = 100;
    private int springPercent = 100;
    private int damperPercent = 100;
    private int frictionPercent = 100;
    private int idleAutocenterPercent;
    private bool softStopEnabled = true;
    private int softStopPercent = 30;
    private double steeringAngle;
    private string observedRange = "No samples yet";
    private DiagnosticSnapshot? diagnosticSnapshot;

    public MainViewModel(BrokerHostService host)
    {
        this.host = host ?? throw new ArgumentNullException(nameof(host));
        timer = new DispatcherTimer(TimeSpan.FromSeconds(1), DispatcherPriority.Background, OnTimer, Dispatcher.CurrentDispatcher);
        inputTimer = new DispatcherTimer(TimeSpan.FromMilliseconds(16), DispatcherPriority.Render, OnInputTimer, Dispatcher.CurrentDispatcher);
        NavigateCommand = new AsyncRelayCommand(NavigateAsync);
        RefreshCommand = new AsyncRelayCommand(_ => RefreshAsync());
        StartBrokerCommand = new AsyncRelayCommand(_ => StartBrokerAsync(), _ => !IsBrokerRunning && !IsBusy);
        StopBrokerCommand = new AsyncRelayCommand(_ => StopBrokerAsync(), _ => IsBrokerRunning);
        EmergencyStopCommand = new AsyncRelayCommand(
            _ => EmergencyStopAsync(), _ => IsBrokerRunning && !IsEmergencyStopLatched);
        ResetEmergencyStopCommand = new AsyncRelayCommand(
            _ => ResetEmergencyStopAsync(), _ => IsBrokerRunning && IsEmergencyStopLatched);
        SelectWheelCommand = new AsyncRelayCommand(_ => SelectWheelAsync(), _ => IsBrokerRunning && SelectedWheel?.DeviceId > 0);
        AutomaticSelectionCommand = new AsyncRelayCommand(_ => AutomaticSelectionAsync(), _ => IsBrokerRunning);
        RemoveWheelCommand = new AsyncRelayCommand(_ => RemoveWheelAsync(), _ => CanRemoveWheel);
        SaveCommand = new AsyncRelayCommand(_ => SaveCurrentAsync(), _ => CanEditProfiles && IsDirty);
        BrowseApplicationCommand = new RelayCommand(_ => BrowseApplication(), _ => CanEditProfiles);
        NewProfileCommand = new AsyncRelayCommand(async _ => { if (await ResolveUnsavedChangesAsync()) NewProfile(); }, _ => CanEditProfiles);
        AddRecentApplicationCommand = new AsyncRelayCommand(async _ => { if (await ResolveUnsavedChangesAsync()) AddRecentApplication(); }, _ => CanEditProfiles && SelectedRecentApplication is not null);
        DuplicateProfileCommand = new RelayCommand(_ => DuplicateProfile(), _ => CanEditProfiles && SelectedProfile is not null);
        DeleteProfileCommand = new AsyncRelayCommand(_ => DeleteProfileAsync(), _ => CanEditProfiles && SelectedProfile is not null);
        ImportProfilesCommand = new AsyncRelayCommand(_ => ImportProfilesAsync(), _ => CanEditProfiles);
        ExportProfilesCommand = new RelayCommand(_ => ExportProfiles(), _ => Profiles.Count > 0);
        ExportDiagnosticsCommand = new AsyncRelayCommand(_ => ExportDiagnosticsAsync(), _ => IsBrokerRunning);
        ResetInputObservationsCommand = new RelayCommand(_ => ResetInputObservations());
        startupEnabled = StartupRegistration.IsEnabled;
        RecentApplicationsView = CollectionViewSource.GetDefaultView(RecentApplications);
        RecentApplicationsView.Filter = value => value is RecentApplicationInfo app && MatchesApplicationSearch(app, ApplicationSearchText);
    }

    public ObservableCollection<WheelControlInfo> Wheels => workspace.Wheels;
    public ObservableCollection<GameProfileInfo> Profiles => workspace.Profiles;
    public ObservableCollection<RecentApplicationInfo> RecentApplications => workspace.RecentApplications;
    public ObservableCollection<InputAxisState> Axes { get; } = [];
    public ObservableCollection<ButtonState> Buttons { get; } = [];
    public ObservableCollection<DiagnosticEntry> DiagnosticEvents { get; } = [];
    public ObservableCollection<int> DiscreteRanges { get; } = [];
    public ICollectionView RecentApplicationsView { get; }

    public ICommand NavigateCommand { get; }
    public ICommand RefreshCommand { get; }
    public ICommand StartBrokerCommand { get; }
    public ICommand StopBrokerCommand { get; }
    public ICommand EmergencyStopCommand { get; }
    public ICommand ResetEmergencyStopCommand { get; }
    public ICommand SelectWheelCommand { get; }
    public ICommand AutomaticSelectionCommand { get; }
    public ICommand RemoveWheelCommand { get; }
    public ICommand SaveCommand { get; }
    public ICommand BrowseApplicationCommand { get; }
    public ICommand NewProfileCommand { get; }
    public ICommand AddRecentApplicationCommand { get; }
    public ICommand DuplicateProfileCommand { get; }
    public ICommand DeleteProfileCommand { get; }
    public ICommand ImportProfilesCommand { get; }
    public ICommand ExportProfilesCommand { get; }
    public ICommand ExportDiagnosticsCommand { get; }
    public ICommand ResetInputObservationsCommand { get; }

    public AppPage CurrentPage { get => currentPage; private set { if (Set(ref currentPage, value)) Raise(nameof(SaveLabel)); } }
    public bool IsBrokerRunning
    {
        get => shell.BrokerRunning;
        private set
        {
            if (shell.BrokerRunning == value) return;
            shell = shell with { BrokerRunning = value };
            Raise();
            if (!value)
            {
                inputTimer.Stop();
                inputSession = inputSession with
                {
                    Phase = InputSessionPhase.Faulted,
                    ForceDirection = ForceTestDirection.Stop,
                    QueryInFlight = false,
                };
                workspace.Revision++;
                workspace.Availability = ProfileAvailability.BrokerUnavailable;
                ClearProfileWorkspace();
            }
            RaiseCommandStates();
        }
    }
    public bool IsBusy
    {
        get => shell.Busy;
        private set
        {
            if (shell.Busy == value) return;
            shell = shell with { Busy = value };
            Raise();
            RaiseCommandStates();
        }
    }
    public bool IsStoppingBroker
    {
        get => shell.Stopping;
        private set
        {
            if (shell.Stopping == value) return;
            shell = shell with { Stopping = value };
            Raise();
        }
    }
    public bool IsDirty
    {
        get => workspace.IsDirty;
        private set
        {
            if (workspace.IsDirty == value) return;
            workspace.IsDirty = value;
            Raise();
            RaiseCommandStates();
        }
    }
    public bool ShowAdvanced { get => showAdvanced; set => Set(ref showAdvanced, value); }
    public bool IncludePrivateDetails { get => includePrivateDetails; set => Set(ref includePrivateDetails, value); }
    public string StatusText { get => statusText; private set => Set(ref statusText, value); }
    public string StatusDetail { get => statusDetail; private set => Set(ref statusDetail, value); }
    public string ActiveApplication { get => activeApplication; private set => Set(ref activeApplication, value); }
    public string ActiveProfile { get => activeProfile; private set => Set(ref activeProfile, value); }
    public string InputHint { get => inputHint; private set => Set(ref inputHint, value); }
    public string ObservedRange { get => observedRange; private set => Set(ref observedRange, value); }
    public double SteeringAngle { get => steeringAngle; private set => Set(ref steeringAngle, value); }
    public bool HasDiscreteRanges => DiscreteRanges.Count > 0;
    public bool HasContinuousRange => !HasDiscreteRanges;
    public bool HasActiveEffects => diagnosticSnapshot?.State.HasActiveEffects == true;
    public bool IsEmergencyStopLatched => diagnosticSnapshot?.State.EmergencyStopLatched == true;
    public bool CanTestForce => inputSession.Phase == InputSessionPhase.Running && IsBrokerRunning &&
        !IsEmergencyStopLatched &&
        SelectedWheel is { IsReady: true, IdentityStatus: WheelIdentityStatus.Confirmed } &&
        diagnosticSnapshot?.State.ProviderSessionCount == 0;
    public string ForceTestTarget => SelectedWheel is null
        ? "No wheel selected"
        : $"{SelectedWheel.DisplayName}, VID 046D, PID {SelectedWheel.PresentedProductId:X4}, revision {SelectedWheel.VersionNumber:X4}";
    public string SaveLabel => CurrentPage == AppPage.Wheel ||
        string.Equals(ExecutablePath, diagnosticSnapshot?.State.ActiveExecutablePath, StringComparison.OrdinalIgnoreCase)
            ? "Save and apply" : "Save";
    public string BrokerVersion => diagnosticSnapshot?.BrokerVersion ?? "Unavailable";
    public string WindowsVersion => diagnosticSnapshot?.OperatingSystem ?? Environment.OSVersion.VersionString;
    public string MemoryIntegrity => diagnosticSnapshot?.MemoryIntegrityEnabled switch
    {
        true => "Enabled",
        false => "Disabled",
        _ => "Unknown",
    };
    public BrokerTelemetryStatus Telemetry => diagnosticSnapshot?.Telemetry ?? default;
    public int ActiveRangeDegrees => diagnosticSnapshot?.State.ActiveSettings.RangeDegrees ?? 900;
    public int ActiveStrengthPercent => diagnosticSnapshot?.State.ActiveSettings.MasterPercent ?? 100;

    public WheelControlInfo? SelectedWheel
    {
        get => workspace.SelectedWheel;
        set
        {
            if (workspace.IsUpdatingCollections)
            {
                return;
            }
            if (!ReferenceEquals(workspace.SelectedWheel, value) && !workspace.IsChangingSelection)
            {
                _ = ChangeWheelSelectionAsync(value);
                return;
            }

            if (workspace.IsChangingSelection && !ReferenceEquals(workspace.SelectedWheel, value))
            {
                workspace.SelectedWheel = value;
                Raise();
                Raise(nameof(HasSelectedWheel));
                RaiseCommandStates();
            }
        }
    }

    public bool HasSelectedWheel => SelectedWheel is not null;
    public bool CanEditProfiles => workspace.Availability == ProfileAvailability.Ready && !HasWheelIdentityConflict;
    public bool CanRemoveWheel => workspace.Availability == ProfileAvailability.Ready &&
        IsBrokerRunning && !IsBusy && SelectedWheel?.DeviceId == 0;
    public string RemoveWheelHint => !IsBrokerRunning ? "Start the broker to remove a saved wheel."
        : SelectedWheel is null ? "Select a saved wheel to remove it."
        : SelectedWheel.DeviceId != 0 ? "Disconnect this wheel before removing its saved settings."
        : "Removes this wheel's saved defaults and game profiles.";
    public string ProfileRequirementTitle => workspace.Availability switch
    {
        ProfileAvailability.BrokerUnavailable => "Start the broker to manage profiles",
        ProfileAvailability.Loading => "Loading wheel profiles…",
        _ => "Connect a wheel to set up profiles",
    };
    public string ProfileRequirementDetail => workspace.Availability switch
    {
        ProfileAvailability.BrokerUnavailable => "The broker loads and saves your wheel profiles. Start it to continue.",
        ProfileAvailability.Loading => "LogiControl is loading the selected wheel and its saved profiles.",
        _ => "Connect a supported Logitech wheel. Once it is recognized, you can create or import profiles for that wheel.",
    };
    public bool HasWheelIdentityConflict => SelectedWheel?.IdentityStatus == WheelIdentityStatus.Conflicting;
    public string WheelIdentityWarning => HasWheelIdentityConflict
        ? "This connection matches more than one saved wheel. Output is disabled; keep both profiles and remove only the stale disconnected entry after identifying it."
        : string.Empty;
    public string ProfileWheelDetail => SelectedWheel?.DeviceId == 0
        ? "This wheel is disconnected. Changes are saved for its next connection."
        : "Each profile applies to a game on this wheel. Other wheels keep their own profiles.";

    public GameProfileInfo? SelectedProfile
    {
        get => workspace.SelectedProfile;
        set
        {
            if (workspace.IsUpdatingCollections)
            {
                return;
            }
            if (ReferenceEquals(workspace.SelectedProfile, value))
            {
                return;
            }

            if (!workspace.IsChangingSelection)
            {
                _ = ChangeProfileSelectionAsync(value);
                return;
            }

            workspace.SelectedProfile = value;
            Raise();
            if (value is not null)
            {
                LoadProfileDraft(value);
            }

            RaiseCommandStates();
        }
    }

    private async Task ChangeWheelSelectionAsync(WheelControlInfo? value)
    {
        if (!await ResolveUnsavedChangesAsync())
        {
            Raise(nameof(SelectedWheel));
            return;
        }

        workspace.IsChangingSelection = true;
        try
        {
            SelectedWheel = value;
        }
        finally
        {
            workspace.IsChangingSelection = false;
        }
        if (value is not null && IsBrokerRunning && CurrentPage is AppPage.Wheel or AppPage.Profiles)
        {
            await LoadProfilesAsync();
        }
    }

    private async Task ChangeProfileSelectionAsync(GameProfileInfo? value)
    {
        Guid targetId = value?.Id ?? Guid.Empty;
        if (!await ResolveUnsavedChangesAsync())
        {
            Raise(nameof(SelectedProfile));
            return;
        }

        workspace.IsChangingSelection = true;
        try
        {
            SelectedProfile = targetId == Guid.Empty
                ? null
                : Profiles.FirstOrDefault(profile => profile.Id == targetId) ?? value;
        }
        finally
        {
            workspace.IsChangingSelection = false;
        }
    }

    public RecentApplicationInfo? SelectedRecentApplication
    {
        get => workspace.SelectedRecentApplication;
        set
        {
            if (!ReferenceEquals(workspace.SelectedRecentApplication, value))
            {
                workspace.SelectedRecentApplication = value;
                Raise();
                RaiseCommandStates();
            }
        }
    }

    public string ProfileName { get => profileName; set => SetDraft(ref profileName, value); }
    public string ExecutablePath { get => executablePath; set => SetDraft(ref executablePath, value); }
    public string ProductName { get => productName; set => SetDraft(ref productName, value); }
    public string Publisher { get => publisher; set => SetDraft(ref publisher, value); }
    public string ApplicationSearchText
    {
        get => applicationSearchText;
        set
        {
            if (Set(ref applicationSearchText, value))
            {
                RecentApplicationsView.Refresh();
            }
        }
    }
    public int RangeDegrees { get => rangeDegrees; set => SetDraft(ref rangeDegrees, value); }
    public int RangeMinimum { get => rangeMinimum; private set => Set(ref rangeMinimum, value); }
    public int RangeMaximum { get => rangeMaximum; private set => Set(ref rangeMaximum, value); }
    public int MasterPercent { get => masterPercent; set => SetDraft(ref masterPercent, value); }
    public int PeriodicPercent { get => periodicPercent; set => SetDraft(ref periodicPercent, value); }
    public int SpringPercent { get => springPercent; set => SetDraft(ref springPercent, value); }
    public int DamperPercent { get => damperPercent; set => SetDraft(ref damperPercent, value); }
    public int FrictionPercent { get => frictionPercent; set => SetDraft(ref frictionPercent, value); }
    public int IdleAutocenterPercent { get => idleAutocenterPercent; set => SetDraft(ref idleAutocenterPercent, value); }
    public bool SoftStopEnabled { get => softStopEnabled; set => SetDraft(ref softStopEnabled, value); }
    public int SoftStopPercent { get => softStopPercent; set => SetDraft(ref softStopPercent, value); }

    public bool StartupEnabled
    {
        get => startupEnabled;
        set
        {
            if (!Set(ref startupEnabled, value))
            {
                return;
            }

            try
            {
                StartupRegistration.SetEnabled(value);
            }
            catch (Exception exception) when (exception is UnauthorizedAccessException or IOException)
            {
                DialogService.Show(exception.Message, "Startup setting", MessageBoxButton.OK, MessageBoxImage.Warning);
                startupEnabled = !value;
                Raise();
            }
        }
    }

    public static bool MatchesApplicationSearch(RecentApplicationInfo application, string? search)
    {
        if (string.IsNullOrWhiteSpace(search))
        {
            return true;
        }

        return application.ProductName.Contains(search, StringComparison.OrdinalIgnoreCase) ||
            application.Publisher.Contains(search, StringComparison.OrdinalIgnoreCase) ||
            application.ExecutableName.Contains(search, StringComparison.OrdinalIgnoreCase);
    }

    public async Task StartAsync()
    {
        await StartBrokerAsync();
        timer.Start();
    }

    public async Task<bool> CanHideAsync()
        => await ResolveUnsavedChangesAsync();

    public async Task SetWindowVisibleAsync(bool visible)
    {
        shell = shell with { WindowVisible = visible };
        if (CurrentPage != AppPage.InputTest || !IsBrokerRunning)
        {
            return;
        }

        if (visible) await StartInputSessionAsync();
        else await StopInputSessionAsync();
    }

    private async Task<bool> ResolveUnsavedChangesAsync()
    {
        if (!IsDirty)
        {
            return true;
        }

        MessageBoxResult result = DialogService.Show(
            "Save your changes before continuing?",
            "Unsaved changes",
            MessageBoxButton.YesNoCancel,
            MessageBoxImage.Question, "Save", "Discard");
        if (result == MessageBoxResult.Cancel)
        {
            return false;
        }

        if (result == MessageBoxResult.Yes)
        {
            await SaveCurrentAsync();
        }
        else
        {
            IsDirty = false;
        }

        return !IsDirty;
    }

    public async Task<bool> StopForExitAsync()
    {
        if (!ConfirmBrokerStop())
        {
            return false;
        }

        if (IsBrokerRunning)
        {
            IsStoppingBroker = true;
            try
            {
                if (CurrentPage == AppPage.InputTest) await StopInputSessionAsync();
                await host.StopAsync(CancellationToken.None);
                IsBrokerRunning = false;
            }
            finally
            {
                IsStoppingBroker = false;
            }
        }

        timer.Stop();
        inputTimer.Stop();
        return true;
    }

    private async Task StartBrokerAsync()
    {
        IsBusy = true;
        try
        {
            IsBrokerRunning = await host.EnsureRunningAsync();
            await RefreshAsync();
        }
        catch (Exception exception)
        {
            IsBrokerRunning = false;
            StatusText = "Broker could not start";
            StatusDetail = exception.Message;
        }
        finally
        {
            IsBusy = false;
        }
    }

    private async Task StopBrokerAsync()
    {
        if (!ConfirmBrokerStop())
        {
            return;
        }

        try
        {
            IsStoppingBroker = true;
            if (CurrentPage == AppPage.InputTest)
            {
                await StopInputSessionAsync();
            }
            await host.StopAsync();
            IsBrokerRunning = false;
            StatusText = "Broker stopped";
            StatusDetail = "Start the broker before editing profiles or testing input.";
        }
        catch (Exception exception)
        {
            StatusDetail = exception.Message;
        }
        finally
        {
            IsStoppingBroker = false;
        }
    }

    private bool ConfirmBrokerStop() => !HasActiveEffects || DialogService.Show(
        "A game is currently using force feedback. Stop the broker and all force now?",
        "Stop broker",
        MessageBoxButton.YesNo,
        MessageBoxImage.Warning, "Stop broker", "Keep running") == MessageBoxResult.Yes;

    private async Task EmergencyStopAsync()
    {
        try
        {
            await host.RequireClient().EmergencyStopAsync();
            StatusDetail = "Emergency Stop is latched. Force output stays disabled until you reset it manually.";
            await RefreshAsync();
        }
        catch (Exception exception)
        {
            StatusDetail = exception.Message;
        }
    }

    private async Task ResetEmergencyStopAsync()
    {
        if (DialogService.Show(
            "Reset Emergency Stop and allow force output again? Check the wheel and clear the area around it first.",
            "Reset Emergency Stop",
            MessageBoxButton.YesNo,
            MessageBoxImage.Warning,
            "Reset Emergency Stop",
            "Keep stopped") != MessageBoxResult.Yes)
        {
            return;
        }

        try
        {
            await host.RequireClient().ResetEmergencyStopAsync();
            await RefreshAsync();
        }
        catch (Exception exception)
        {
            StatusDetail = exception.Message;
        }
    }

    private async Task RefreshAsync()
    {
        if (!host.IsConnected && !await host.TryConnectAsync())
        {
            IsBrokerRunning = false;
            StatusText = "Broker stopped";
            StatusDetail = "Start the broker to manage the wheel.";
            return;
        }

        try
        {
            BrokerControlClient client = host.RequireClient();
            BrokerControlSnapshot snapshot = await client.QueryControlSnapshotAsync();
            diagnosticSnapshot = await client.QueryDiagnosticsAsync();
            Guid? previousWheel = SelectedWheel?.ConfigurationId;
            IsBrokerRunning = true;
            UpdateSnapshot(snapshot);
            if (previousWheel != SelectedWheel?.ConfigurationId && CurrentPage is AppPage.Wheel or AppPage.Profiles && !IsDirty)
                await LoadProfilesAsync();
            if (CurrentPage == AppPage.Diagnostics)
            {
                DiagnosticEntry[] recent = diagnosticSnapshot.RecentEvents.Take(MaximumVisibleDiagnosticEvents).ToArray();
                if (!DiagnosticEvents.SequenceEqual(recent)) Replace(DiagnosticEvents, recent);
                Raise(nameof(BrokerVersion));
                Raise(nameof(WindowsVersion));
                Raise(nameof(MemoryIntegrity));
                Raise(nameof(Telemetry));
            }
        }
        catch (Exception exception) when (exception is IOException or InvalidDataException or InvalidOperationException or UnauthorizedAccessException)
        {
            IsBrokerRunning = false;
            StatusText = "Broker connection lost";
            StatusDetail = exception.Message;
        }
    }

    private void UpdateSnapshot(BrokerControlSnapshot snapshot)
    {
        Guid previous = workspace.SelectedWheel?.ConfigurationId ?? Guid.Empty;
        workspace.IsUpdatingCollections = true;
        try
        {
            Replace(Wheels, snapshot.Wheels);
            workspace.SelectedWheel = Wheels.FirstOrDefault(value => value.ConfigurationId == previous) ??
                Wheels.FirstOrDefault(static value => value.IsSelected) ?? Wheels.FirstOrDefault();
            if (workspace.SelectedWheel is null)
            {
                workspace.Revision++;
                workspace.Availability = ProfileAvailability.NoWheels;
                ClearProfileWorkspace();
            }
            else if (previous != workspace.SelectedWheel.ConfigurationId)
            {
                workspace.Revision++;
                workspace.Availability = ProfileAvailability.Loading;
            }
        }
        finally
        {
            workspace.IsUpdatingCollections = false;
        }
        Raise(nameof(SelectedWheel));
        Raise(nameof(HasSelectedWheel));
        Raise(nameof(ActiveRangeDegrees));
        Raise(nameof(ActiveStrengthPercent));
        WheelControlInfo? activeWheel = Wheels.FirstOrDefault(static value => value.IsSelected);
        if (snapshot.EmergencyStopLatched)
        {
            StatusText = "Emergency Stop active";
            StatusDetail = "Force output is locked. Inspect the wheel, then use Reset Emergency Stop to recover manually.";
        }
        else if (activeWheel is null)
        {
            int connectedCount = Wheels.Count(wheel => wheel.DeviceId != 0);
            StatusText = connectedCount > 1 ? "Choose a wheel" : "No supported wheel found";
            StatusDetail = connectedCount > 1
                ? "Several wheels are available. Select the one LogiControl should own."
                : "Connect a supported classic Logitech wheel.";
        }
        else
        {
            StatusText = activeWheel.IsReady ? $"{activeWheel.DisplayName} is ready" : LifecycleText(activeWheel);
            StatusDetail = activeWheel.IsReady
                ? "The Microsoft HID stack is active and LogiControl can accept force feedback."
                : FriendlyReason(activeWheel.LifecycleReason);
        }

        ActiveApplication = string.IsNullOrWhiteSpace(snapshot.ActiveApplicationName)
            ? "No game is using force feedback"
            : snapshot.ActiveApplicationName;
        ActiveProfile = snapshot.ActiveProfileName ?? "Wheel default";
        Raise(nameof(HasActiveEffects));
        Raise(nameof(IsEmergencyStopLatched));
        Raise(nameof(SaveLabel));
        RaiseCommandStates();
    }

    private async Task LoadProfilesAsync()
    {
        if (!IsBrokerRunning || SelectedWheel is null)
        {
            if (SelectedWheel is null)
            {
                workspace.IsUpdatingCollections = true;
                try { Profiles.Clear(); }
                finally { workspace.IsUpdatingCollections = false; }
                workspace.SelectedProfile = null;
                workspace.EditingProfileId = Guid.Empty;
                workspace.Availability = IsBrokerRunning ? ProfileAvailability.NoWheels : ProfileAvailability.BrokerUnavailable;
                Raise(nameof(SelectedProfile));
                RaiseCommandStates();
            }
            return;
        }

        BrokerControlClient client = host.RequireClient();
        Guid configurationId = SelectedWheel.ConfigurationId;
        long revision = workspace.Revision;
        workspace.Availability = ProfileAvailability.Loading;
        WheelProfileSet set = await client.QueryProfilesAsync(configurationId);
        IReadOnlyList<RecentApplicationInfo> recentApplications = await client.QueryRecentApplicationsAsync();
        if (workspace.Revision != revision || SelectedWheel?.ConfigurationId != configurationId) return;
        workspace.IsUpdatingCollections = true;
        try
        {
            Replace(Profiles, set.Profiles);
            Replace(RecentApplications, recentApplications);
        }
        finally
        {
            workspace.IsUpdatingCollections = false;
            RaiseCommandStates();
        }
        if (workspace.Revision != revision || SelectedWheel?.ConfigurationId != configurationId) return;
        workspace.Availability = ProfileAvailability.Ready;
        ConfigureRange(SelectedWheel);
        if (CurrentPage == AppPage.Wheel)
        {
            LoadDraft(set.DefaultSettings);
        }
        else if (CurrentPage == AppPage.Profiles)
        {
            SelectedProfile = Profiles.FirstOrDefault(profile => profile.Id == workspace.EditingProfileId) ?? Profiles.FirstOrDefault();
            if (SelectedProfile is null)
            {
                NewProfile();
            }
        }
    }

    private async Task NavigateAsync(object? parameter)
    {
        if (!Enum.TryParse(parameter?.ToString(), out AppPage destination) || destination == CurrentPage)
        {
            return;
        }

        if (IsDirty)
        {
            if (!await ResolveUnsavedChangesAsync())
            {
                Raise(nameof(CurrentPage));
                return;
            }
        }

        if (CurrentPage == AppPage.InputTest && IsBrokerRunning)
        {
            await StopInputSessionAsync();
        }

        CurrentPage = destination;
        if (destination is AppPage.Wheel or AppPage.Profiles)
        {
            await LoadProfilesAsync();
        }
        else if (destination == AppPage.InputTest && IsBrokerRunning && shell.WindowVisible)
        {
            await StartInputSessionAsync();
        }

        await RefreshAsync();
    }

    private async Task SelectWheelAsync()
    {
        if (SelectedWheel is null)
        {
            return;
        }

        await host.RequireClient().SelectWheelAsync(SelectedWheel.DeviceId);
        await RefreshAsync();
        await LoadProfilesAsync();
    }

    private async Task AutomaticSelectionAsync()
    {
        await host.RequireClient().SelectWheelAsync(0);
        await RefreshAsync();
    }

    private async Task SaveCurrentAsync()
    {
        if (SelectedWheel is null)
        {
            return;
        }

        WheelTuningSettings settings = DraftSettings();
        WheelDefinition definition = ClassicWheelCatalog.GetDefinition(SelectedWheel.Model);
        if (!settings.TryValidate(definition, out string error))
        {
            DialogService.Show(error, "Invalid settings", MessageBoxButton.OK, MessageBoxImage.Warning);
            return;
        }

        try
        {
            if (CurrentPage == AppPage.Wheel)
            {
                await host.RequireClient().SetWheelDefaultAsync(
                    new SetWheelDefaultRequest(SelectedWheel.ConfigurationId, settings));
            }
            else
            {
                if (string.IsNullOrWhiteSpace(ProfileName) || string.IsNullOrWhiteSpace(ExecutablePath))
                {
                    DialogService.Show(
                        "Choose an application and enter a profile name.",
                        "Profile incomplete",
                        MessageBoxButton.OK,
                        MessageBoxImage.Information);
                    return;
                }

                GameProfileInfo saved = await host.RequireClient().UpsertProfileAsync(new UpsertProfileRequest(
                    SelectedWheel.ConfigurationId,
                    workspace.EditingProfileId,
                    ProfileName,
                    ExecutablePath,
                    ProductName,
                    Publisher,
                    settings));
                workspace.EditingProfileId = saved.Id;
            }

            IsDirty = false;
            await LoadProfilesAsync();
            StatusDetail = "Profile saved and applied where active.";
        }
        catch (Exception exception) when (exception is InvalidOperationException or IOException or ArgumentException)
        {
            DialogService.Show(exception.Message, "Could not save profile", MessageBoxButton.OK, MessageBoxImage.Warning);
        }
    }

    private void NewProfile()
    {
        workspace.EditingProfileId = Guid.Empty;
        workspace.SelectedProfile = null;
        Raise(nameof(SelectedProfile));
        ProfileName = "New game profile";
        ExecutablePath = string.Empty;
        ProductName = string.Empty;
        Publisher = string.Empty;
        LoadDraft(WheelTuningSettings.Default with
        {
            RangeDegrees = SelectedWheel?.MaximumRangeDegrees ?? 900,
        });
        IsDirty = false;
    }

    private void AddRecentApplication()
    {
        if (SelectedRecentApplication is not RecentApplicationInfo app)
        {
            return;
        }

        NewProfile();
        workspace.IsLoadingDraft = true;
        ExecutablePath = app.ExecutablePath;
        ProductName = app.ProductName;
        Publisher = app.Publisher;
        ProfileName = string.IsNullOrWhiteSpace(app.ProductName)
            ? Path.GetFileNameWithoutExtension(app.ExecutablePath)
            : app.ProductName;
        workspace.IsLoadingDraft = false;
        IsDirty = true;
    }

    private void BrowseApplication()
    {
        var dialog = new Microsoft.Win32.OpenFileDialog
        {
            Title = "Choose a game executable",
            Filter = "Applications (*.exe)|*.exe",
            CheckFileExists = true,
            Multiselect = false,
        };
        if (dialog.ShowDialog() != true)
        {
            return;
        }

        FileVersionInfo info = FileVersionInfo.GetVersionInfo(dialog.FileName);
        workspace.IsLoadingDraft = true;
        ExecutablePath = dialog.FileName;
        ProductName = info.ProductName ?? Path.GetFileNameWithoutExtension(dialog.FileName);
        Publisher = info.CompanyName ?? string.Empty;
        ProfileName = ProductName;
        workspace.IsLoadingDraft = false;
        IsDirty = true;
    }

    private void DuplicateProfile()
    {
        if (SelectedProfile is null)
        {
            return;
        }

        workspace.EditingProfileId = Guid.Empty;
        ProfileName = $"{SelectedProfile.Name} copy";
        ExecutablePath = string.Empty;
        IsDirty = true;
    }

    private async Task RemoveWheelAsync()
    {
        WheelControlInfo? wheel = SelectedWheel;
        if (!CanRemoveWheel || wheel is null) return;
        if (DialogService.Show(
            $"Remove {wheel.DisplayName} from your saved wheels?\n\nThis removes its wheel default, all game profiles, and any unsaved edits for this wheel. Reconnecting it will create a new configuration with default settings.",
            "Remove saved wheel", MessageBoxButton.YesNo, MessageBoxImage.Question,
            "Remove wheel", "Keep wheel") != MessageBoxResult.Yes) return;

        try
        {
            await host.RequireClient().RemoveWheelConfigurationAsync(wheel.ConfigurationId);
        }
        catch (InvalidOperationException)
        {
            await RefreshAsync();
            DialogService.Show("The wheel could not be removed. Make sure it is disconnected, let any connection changes finish, then try again.",
                "Remove saved wheel", MessageBoxButton.OK, MessageBoxImage.Information);
            return;
        }
        IsDirty = false;
        await RefreshAsync();
        await LoadProfilesAsync();
    }

    private async Task DeleteProfileAsync()
    {
        if (SelectedProfile is null || SelectedWheel is null || DialogService.Show(
            $"Delete the profile ‘{SelectedProfile.Name}’?",
            "Delete profile",
            MessageBoxButton.YesNo,
            MessageBoxImage.Question, "Delete", "Keep profile") != MessageBoxResult.Yes)
        {
            return;
        }

        await host.RequireClient().DeleteProfileAsync(
            new DeleteProfileRequest(SelectedWheel.ConfigurationId, SelectedProfile.Id));
        IsDirty = false;
        await LoadProfilesAsync();
    }

    private void ExportProfiles()
    {
        var dialog = new Microsoft.Win32.SaveFileDialog
        {
            Title = "Export LogiControl profiles",
            Filter = "LogiControl profile JSON (*.json)|*.json",
            FileName = "logicontrol-profiles.json",
            AddExtension = true,
        };
        if (dialog.ShowDialog() != true)
        {
            return;
        }

        var package = new ProfileExportPackage(
            1,
            SelectedWheel?.Model ?? WheelModel.DrivingForceGT,
            Profiles.Select(profile => new ExportedProfile(
                profile.Name,
                IncludePrivateDetails ? profile.ExecutablePath : string.Empty,
                Path.GetFileName(profile.ExecutablePath),
                profile.ProductName,
                profile.Publisher,
                profile.Settings)).ToArray());
        File.WriteAllBytes(dialog.FileName, JsonSerializer.SerializeToUtf8Bytes(package, JsonOptions));
    }

    private async Task ImportProfilesAsync()
    {
        var open = new Microsoft.Win32.OpenFileDialog
        {
            Title = "Import LogiControl profiles",
            Filter = "LogiControl profile JSON (*.json)|*.json",
            CheckFileExists = true,
        };
        if (open.ShowDialog() != true || SelectedWheel is null)
        {
            return;
        }

        if (new FileInfo(open.FileName).Length > 4 * 1024 * 1024)
        {
            throw new InvalidDataException("The profile import exceeds the 4 MB limit.");
        }

        ProfileExportPackage package = JsonSerializer.Deserialize<ProfileExportPackage>(
            File.ReadAllBytes(open.FileName), JsonOptions) ?? throw new InvalidDataException("The profile file is empty.");
        if (package.SchemaVersion != 1)
        {
            throw new InvalidDataException("This profile export version is not supported.");
        }
        if (package.Profiles is null || package.Profiles.Count > 256)
        {
            throw new InvalidDataException("The profile import is malformed or exceeds the 256-profile limit.");
        }
        if (DialogService.Show(
            $"Import {package.Profiles.Count} profile(s) exported for {package.Model}. " +
            "Each profile will be linked to an existing local executable before it is saved.",
            "Review profile import",
            MessageBoxButton.OKCancel,
            MessageBoxImage.Information) != MessageBoxResult.OK)
        {
            return;
        }

        foreach (ExportedProfile imported in package.Profiles)
        {
            string path = imported.ExecutablePath;
            if (string.IsNullOrWhiteSpace(path) || !File.Exists(path))
            {
                var link = new Microsoft.Win32.OpenFileDialog
                {
                    Title = $"Choose the executable for {imported.Name}",
                    Filter = "Applications (*.exe)|*.exe",
                    CheckFileExists = true,
                };
                if (link.ShowDialog() != true)
                {
                    continue;
                }

                path = link.FileName;
            }

            GameProfileInfo? conflict = Profiles.FirstOrDefault(profile =>
                string.Equals(profile.ExecutablePath, path, StringComparison.OrdinalIgnoreCase));
            if (conflict is not null && DialogService.Show(
                $"Replace the existing profile ‘{conflict.Name}’ for {Path.GetFileName(path)}?",
                "Profile conflict",
                MessageBoxButton.YesNo,
                MessageBoxImage.Question, "Replace", "Skip") != MessageBoxResult.Yes)
            {
                continue;
            }

            await host.RequireClient().UpsertProfileAsync(new UpsertProfileRequest(
                SelectedWheel.ConfigurationId,
                conflict?.Id ?? Guid.Empty,
                imported.Name,
                path,
                imported.ProductName,
                imported.Publisher,
                imported.Settings));
        }

        await LoadProfilesAsync();
    }

    private async Task ExportDiagnosticsAsync()
    {
        DiagnosticSnapshot snapshot = await host.RequireClient().QueryDiagnosticsAsync();
        var events = new List<DiagnosticEntry>();
        for (int offset = 0; offset < 256; offset += 32)
        {
            DiagnosticEventPage page = await host.RequireClient().QueryDiagnosticEventsAsync(new DiagnosticPageRequest(offset));
            events.AddRange(page.Entries);
            if (offset + page.Entries.Count >= page.TotalCount)
            {
                break;
            }
        }

        snapshot = snapshot with { RecentEvents = events };
        if (DialogService.Show(
            $"The ZIP will contain manifest.json, diagnostics.json, telemetry.json, and events.json ({events.Count} recent events). " +
            (IncludePrivateDetails ? "Private paths and identifiers will be included." : "Private paths and identifiers will be redacted."),
            "Review support bundle contents",
            MessageBoxButton.OKCancel,
            MessageBoxImage.Information) != MessageBoxResult.OK)
        {
            return;
        }

        var dialog = new Microsoft.Win32.SaveFileDialog
        {
            Title = "Export LogiControl support bundle",
            Filter = "ZIP archive (*.zip)|*.zip",
            FileName = $"logicontrol-support-{DateTime.Now:yyyyMMdd-HHmmss}.zip",
            AddExtension = true,
        };
        if (dialog.ShowDialog() == true)
        {
            SupportBundleExporter.Export(dialog.FileName, snapshot, IncludePrivateDetails);
            StatusDetail = $"Support bundle saved to {dialog.FileName}.";
        }
    }

    private void LoadProfileDraft(GameProfileInfo profile)
    {
        workspace.IsLoadingDraft = true;
        workspace.EditingProfileId = profile.Id;
        ProfileName = profile.Name;
        ExecutablePath = profile.ExecutablePath;
        ProductName = profile.ProductName;
        Publisher = profile.Publisher;
        LoadDraft(profile.Settings);
        workspace.IsLoadingDraft = false;
        IsDirty = false;
    }

    private void LoadDraft(WheelTuningSettings settings)
    {
        workspace.IsLoadingDraft = true;
        RangeDegrees = settings.RangeDegrees;
        MasterPercent = settings.MasterPercent;
        PeriodicPercent = settings.PeriodicPercent;
        SpringPercent = settings.SpringPercent;
        DamperPercent = settings.DamperPercent;
        FrictionPercent = settings.FrictionPercent;
        IdleAutocenterPercent = settings.IdleAutocenterPercent;
        SoftStopEnabled = settings.SoftStopEnabled;
        SoftStopPercent = settings.SoftStopPercent;
        workspace.IsLoadingDraft = false;
        IsDirty = false;
    }

    private WheelTuningSettings DraftSettings() => new(
        RangeDegrees,
        MasterPercent,
        PeriodicPercent,
        SpringPercent,
        DamperPercent,
        FrictionPercent,
        IdleAutocenterPercent,
        SoftStopEnabled,
        SoftStopPercent);

    private void ConfigureRange(WheelControlInfo wheel)
    {
        RangeMinimum = wheel.MinimumRangeDegrees;
        RangeMaximum = wheel.MaximumRangeDegrees;
        Replace(DiscreteRanges, wheel.DiscreteRanges);
        Raise(nameof(HasDiscreteRanges));
        Raise(nameof(HasContinuousRange));
    }

    private void ClearProfileWorkspace()
    {
        workspace.IsUpdatingCollections = true;
        workspace.IsLoadingDraft = true;
        try
        {
            Profiles.Clear();
            workspace.SelectedProfile = null;
            workspace.SelectedRecentApplication = null;
            workspace.EditingProfileId = Guid.Empty;
            ProfileName = string.Empty;
            ExecutablePath = string.Empty;
            ProductName = string.Empty;
            Publisher = string.Empty;
            workspace.IsDirty = false;
        }
        finally
        {
            workspace.IsLoadingDraft = false;
            workspace.IsUpdatingCollections = false;
        }
        Raise(nameof(SelectedProfile));
        Raise(nameof(SelectedRecentApplication));
        Raise(nameof(IsDirty));
    }

    private async Task StartInputSessionAsync()
    {
        if (inputSession.Phase is InputSessionPhase.Starting or InputSessionPhase.Running ||
            !IsBrokerRunning || CurrentPage != AppPage.InputTest || !shell.WindowVisible)
        {
            return;
        }

        inputSession = inputSession with { Phase = InputSessionPhase.Starting, LastSequence = -1 };
        observations.Clear();
        Axes.Clear();
        Buttons.Clear();
        ObservedRange = "No samples yet";
        try
        {
            await host.RequireClient().StartInputMonitorAsync();
            inputSession = inputSession with { Phase = InputSessionPhase.Running };
            inputTimer.Start();
            InputHint = "Move each control through its full travel. Observations reset when this page closes.";
        }
        catch (Exception exception) when (exception is IOException or InvalidOperationException or UnauthorizedAccessException)
        {
            inputSession = inputSession with { Phase = InputSessionPhase.Faulted };
            InputHint = exception.Message;
        }
        Raise(nameof(CanTestForce));
    }

    private async Task StopInputSessionAsync()
    {
        inputTimer.Stop();
        await EndForceTestAsync();
        InputSessionPhase previous = inputSession.Phase;
        inputSession = inputSession with { Phase = InputSessionPhase.Stopping, QueryInFlight = false };
        if (previous is (InputSessionPhase.Starting or InputSessionPhase.Running or InputSessionPhase.Faulted) && host.IsConnected)
        {
            try { await host.RequireClient().StopInputMonitorAsync(); }
            catch (Exception exception) when (exception is IOException or InvalidOperationException or UnauthorizedAccessException)
            {
                InputHint = exception.Message;
            }
        }
        inputSession = InputSessionState.Stopped;
        Raise(nameof(CanTestForce));
    }

    public async Task BeginForceTestAsync(ForceTestDirection direction)
    {
        if (!CanTestForce || direction == ForceTestDirection.Stop || SelectedWheel is null)
        {
            return;
        }

        try
        {
            await host.RequireClient().SetForceTestAsync(new ForceTestRequest(SelectedWheel.ConfigurationId, direction));
            inputSession = inputSession with
            {
                ForceDirection = direction,
                LastForceRenewalTick = Environment.TickCount64,
            };
        }
        catch (Exception exception) when (exception is IOException or InvalidOperationException or UnauthorizedAccessException)
        {
            InputHint = exception.Message;
        }
    }

    public async Task EndForceTestAsync()
    {
        if (inputSession.ForceDirection == ForceTestDirection.Stop)
        {
            return;
        }

        Guid target = SelectedWheel?.ConfigurationId ?? Guid.Empty;
        inputSession = inputSession with { ForceDirection = ForceTestDirection.Stop };
        if (!host.IsConnected)
        {
            return;
        }

        try
        {
            await host.RequireClient().SetForceTestAsync(new ForceTestRequest(target, ForceTestDirection.Stop));
        }
        catch (Exception exception) when (exception is IOException or InvalidOperationException or UnauthorizedAccessException)
        {
            InputHint = exception.Message;
        }
    }

    private async void OnInputTimer(object? sender, EventArgs eventArgs)
    {
        if (inputSession.Phase != InputSessionPhase.Running || inputSession.QueryInFlight ||
            CurrentPage != AppPage.InputTest || !shell.WindowVisible || !host.IsConnected)
        {
            return;
        }

        inputSession = inputSession with { QueryInFlight = true };
        try
        {
            BrokerControlClient client = host.RequireClient();
            if (inputSession.ForceDirection != ForceTestDirection.Stop &&
                Environment.TickCount64 - inputSession.LastForceRenewalTick >= 100 &&
                SelectedWheel is not null)
            {
                try
                {
                    await client.SetForceTestAsync(new ForceTestRequest(
                        SelectedWheel.ConfigurationId,
                        inputSession.ForceDirection));
                    inputSession = inputSession with { LastForceRenewalTick = Environment.TickCount64 };
                }
                catch (InvalidOperationException exception)
                {
                    // A provider session may have arrived since the last one-second status refresh.
                    // The broker has already stopped the force lease; input monitoring can continue.
                    inputSession = inputSession with { ForceDirection = ForceTestDirection.Stop };
                    InputHint = exception.Message;
                }
            }

            InputSnapshot snapshot = await client.QueryInputSnapshotAsync();
            if (snapshot.Sequence != inputSession.LastSequence)
            {
                inputSession = inputSession with { LastSequence = snapshot.Sequence };
                UpdateInput(snapshot);
            }
        }
        catch (Exception exception) when (exception is IOException or InvalidDataException or InvalidOperationException or UnauthorizedAccessException)
        {
            inputTimer.Stop();
            inputSession = inputSession with
            {
                Phase = InputSessionPhase.Faulted,
                ForceDirection = ForceTestDirection.Stop,
            };
            InputHint = exception.Message;
        }
        finally
        {
            inputSession = inputSession with { QueryInFlight = false };
            Raise(nameof(CanTestForce));
        }
    }

    private void UpdateInput(InputSnapshot input)
    {
        string[] incomingKeys = input.Axes.Select(static axis => $"{axis.UsagePage:X4}:{axis.Usage:X4}").ToArray();
        foreach (InputAxisState stale in Axes.Where(axis => !incomingKeys.Contains(axis.Key, StringComparer.Ordinal)).ToArray())
        {
            Axes.Remove(stale);
        }
        foreach (InputControlValue axis in input.Axes)
        {
            InputAxisState? existing = Axes.FirstOrDefault(value => value.UsagePage == axis.UsagePage && value.Usage == axis.Usage);
            if (existing is null)
            {
                Axes.Add(new InputAxisState(axis));
            }
            else
            {
                existing.Update(axis);
            }
        }

        int requiredButtons = Math.Min(128, Math.Max(16, input.PressedButtons.DefaultIfEmpty().Max()));
        while (Buttons.Count < requiredButtons)
        {
            Buttons.Add(new ButtonState(Buttons.Count + 1));
        }
        foreach (ButtonState button in Buttons)
        {
            button.IsPressed = input.PressedButtons.Contains(button.Number);
        }
        InputControlValue? steering = input.Axes.FirstOrDefault(value => value.UsagePage == 0x01 && value.Usage == 0x30);
        SteeringAngle = steering is null ? 0 : (steering.NormalizedValue - 0.5) * (SelectedWheel?.MaximumRangeDegrees ?? 900);
        foreach (InputControlValue axis in input.Axes)
        {
            string key = $"{axis.UsagePage:X4}:{axis.Usage:X4}";
            if (!observations.TryGetValue(key, out AxisObservation? observation))
            {
                observation = new AxisObservation(axis.RawValue);
                observations.Add(key, observation);
            }

            observation.Add(axis);
        }

        if (steering is not null && observations.TryGetValue("0001:0030", out AxisObservation? range))
        {
            ObservedRange = $"Observed steering: {range.Minimum:N0} to {range.Maximum:N0}. " +
                $"Current center offset: {Math.Abs(steering.NormalizedValue - 0.5):P1}. " +
                $"Center stability: {range.CenterSpread:P1}.";
        }

        string[] stuck = input.Axes.Where(axis => observations[$"{axis.UsagePage:X4}:{axis.Usage:X4}"].IsPossiblyStuck(axis))
            .Select(static axis => axis.Name).ToArray();
        string[] noisy = input.Axes.Where(axis => observations[$"{axis.UsagePage:X4}:{axis.Usage:X4}"].IsPossiblyNoisy(axis))
            .Select(static axis => axis.Name).ToArray();
        InputHint = stuck.Length > 0
            ? $"Possible stuck control: {string.Join(", ", stuck)}. Move it through its full travel to verify."
            : noisy.Length > 0
                ? $"Possible noisy input: {string.Join(", ", noisy)}."
                : "Move each control through its full travel. Observations reset when this page closes.";

        if (!string.IsNullOrWhiteSpace(input.Error))
        {
            InputHint = input.Error;
        }
    }

    private void ResetInputObservations()
    {
        observations.Clear();
        ObservedRange = "No samples yet";
    }

    private bool SetDraft<T>(ref T field, T value, [System.Runtime.CompilerServices.CallerMemberName] string? name = null)
    {
        bool changed = Set(ref field, value, name);
        if (changed && !workspace.IsLoadingDraft)
        {
            IsDirty = true;
        }

        return changed;
    }

    private void RaiseCommandStates()
    {
        Raise(nameof(CanEditProfiles));
        Raise(nameof(ProfileRequirementTitle));
        Raise(nameof(ProfileRequirementDetail));
        Raise(nameof(ProfileWheelDetail));
        Raise(nameof(HasWheelIdentityConflict));
        Raise(nameof(WheelIdentityWarning));
        Raise(nameof(CanTestForce));
        Raise(nameof(ForceTestTarget));
        Raise(nameof(CanRemoveWheel));
        Raise(nameof(RemoveWheelHint));
        foreach (ICommand command in new[]
        {
            StartBrokerCommand,
            StopBrokerCommand,
            EmergencyStopCommand,
            ResetEmergencyStopCommand,
            SelectWheelCommand,
            AutomaticSelectionCommand,
            RemoveWheelCommand,
            SaveCommand,
            BrowseApplicationCommand,
            NewProfileCommand,
            AddRecentApplicationCommand,
            DuplicateProfileCommand,
            DeleteProfileCommand,
            ImportProfilesCommand,
            ExportProfilesCommand,
            ExportDiagnosticsCommand,
        })
        {
            switch (command)
            {
                case RelayCommand relay: relay.RaiseCanExecuteChanged(); break;
                case AsyncRelayCommand asyncRelay: asyncRelay.RaiseCanExecuteChanged(); break;
            }
        }
    }

    private async void OnTimer(object? sender, EventArgs eventArgs)
    {
        try
        {
            await RefreshAsync();
        }
        catch (Exception exception)
        {
            IsBrokerRunning = false;
            StatusText = "Broker connection lost";
            StatusDetail = exception.Message;
        }
    }

    private static void Replace<T>(ObservableCollection<T> target, IEnumerable<T> values)
    {
        target.Clear();
        foreach (T value in values)
        {
            target.Add(value);
        }
    }

    private static string LifecycleText(WheelControlInfo wheel) => wheel.LifecycleState switch
    {
        0 => "Wheel disconnected",
        1 => "Wheel found",
        2 => "Wheel identified",
        3 => "Center the wheel",
        4 => "Switching wheel mode",
        5 => "Waiting for native mode",
        6 => "Preparing wheel",
        7 => "Wheel attached",
        8 => "Wheel needs attention",
        9 => "Waiting for wheel power",
        _ => "Checking wheel",
    };

    private static string FriendlyReason(string reason) => reason switch
    {
        "selection-required" => "Choose which wheel LogiControl should use.",
        "no-supported-wheel" => "Connect a supported classic Logitech wheel.",
        "selected-device-absent" => "The selected wheel is not connected.",
        "compatibility-device-observed" => "Turn the wheel, then return it to center so setup can continue.",
        "ambiguous-physical-correlation" => "The wheel could not be identified unambiguously. Review the Wheel page.",
        "waiting-for-wheel-power" => "Waiting for the wheel's power-on calibration. Check its power supply; LogiControl will retry automatically.",
        _ when reason.Contains("fault", StringComparison.OrdinalIgnoreCase) => "The wheel connection failed. Reconnect it and review Diagnostics.",
        _ => "LogiControl is preparing the selected wheel.",
    };

    public async ValueTask DisposeAsync()
    {
        timer.Stop();
        inputTimer.Stop();
        if (CurrentPage == AppPage.InputTest) await StopInputSessionAsync();

        await host.DisposeAsync();
    }

    private enum ProfileAvailability
    {
        BrokerUnavailable,
        NoWheels,
        Loading,
        Ready,
    }

    private sealed class WheelWorkspaceState
    {
        public ObservableCollection<WheelControlInfo> Wheels { get; } = [];
        public ObservableCollection<GameProfileInfo> Profiles { get; } = [];
        public ObservableCollection<RecentApplicationInfo> RecentApplications { get; } = [];
        public WheelControlInfo? SelectedWheel { get; set; }
        public GameProfileInfo? SelectedProfile { get; set; }
        public RecentApplicationInfo? SelectedRecentApplication { get; set; }
        public Guid EditingProfileId { get; set; }
        public ProfileAvailability Availability { get; set; } = ProfileAvailability.BrokerUnavailable;
        public long Revision { get; set; }
        public bool IsDirty { get; set; }
        public bool IsLoadingDraft { get; set; }
        public bool IsChangingSelection { get; set; }
        public bool IsUpdatingCollections { get; set; }
    }

    private enum InputSessionPhase
    {
        Stopped,
        Starting,
        Running,
        Stopping,
        Faulted,
    }

    private readonly record struct ShellState(
        bool BrokerRunning,
        bool Busy,
        bool Stopping,
        bool WindowVisible);

    private readonly record struct InputSessionState(
        InputSessionPhase Phase,
        long LastSequence,
        bool QueryInFlight,
        ForceTestDirection ForceDirection,
        long LastForceRenewalTick)
    {
        public static InputSessionState Stopped { get; } = new(
            InputSessionPhase.Stopped, -1, false, ForceTestDirection.Stop, 0);
    }

    public sealed class InputAxisState : ViewModelBase
    {
        private int rawValue;
        private int logicalMinimum;
        private int logicalMaximum;
        private double normalizedValue;

        public InputAxisState(InputControlValue value)
        {
            UsagePage = value.UsagePage;
            Usage = value.Usage;
            Name = value.Name;
            Update(value);
        }

        public ushort UsagePage { get; }
        public ushort Usage { get; }
        public string Name { get; }
        public string Key => $"{UsagePage:X4}:{Usage:X4}";
        public int RawValue { get => rawValue; private set => Set(ref rawValue, value); }
        public int LogicalMinimum { get => logicalMinimum; private set => Set(ref logicalMinimum, value); }
        public int LogicalMaximum { get => logicalMaximum; private set => Set(ref logicalMaximum, value); }
        public double NormalizedValue { get => normalizedValue; private set => Set(ref normalizedValue, value); }

        public void Update(InputControlValue value)
        {
            RawValue = value.RawValue;
            LogicalMinimum = value.LogicalMinimum;
            LogicalMaximum = value.LogicalMaximum;
            NormalizedValue = value.NormalizedValue;
        }
    }

    public sealed class ButtonState : ViewModelBase
    {
        private bool isPressed;

        public ButtonState(int number) => Number = number;

        public int Number { get; }
        public bool IsPressed { get => isPressed; set => Set(ref isPressed, value); }
    }
    private sealed record ProfileExportPackage(int SchemaVersion, WheelModel Model, IReadOnlyList<ExportedProfile> Profiles);
    private sealed record ExportedProfile(
        string Name,
        string ExecutablePath,
        string ExecutableName,
        string ProductName,
        string Publisher,
        WheelTuningSettings Settings);

    private sealed class AxisObservation(int initial)
    {
        private int? previous;
        private int previousDirection;
        private int directionChanges;
        private int centerMinimum = int.MaxValue;
        private int centerMaximum = int.MinValue;
        private int centerLogicalSpan = 1;

        public int Minimum { get; private set; } = initial;
        public int Maximum { get; private set; } = initial;
        public int Samples { get; private set; }
        public double CenterSpread => centerMaximum < centerMinimum
            ? 0
            : (centerMaximum - centerMinimum) / (double)centerLogicalSpan;

        public void Add(InputControlValue value)
        {
            Minimum = Math.Min(Minimum, value.RawValue);
            Maximum = Math.Max(Maximum, value.RawValue);
            Samples++;
            if (previous is int last)
            {
                int direction = Math.Sign(value.RawValue - last);
                if (direction != 0 && previousDirection != 0 && direction != previousDirection)
                {
                    directionChanges++;
                }
                if (direction != 0)
                {
                    previousDirection = direction;
                }
            }
            previous = value.RawValue;

            if (value.NormalizedValue is >= 0.45 and <= 0.55)
            {
                centerMinimum = Math.Min(centerMinimum, value.RawValue);
                centerMaximum = Math.Max(centerMaximum, value.RawValue);
                centerLogicalSpan = Math.Max(1, value.LogicalMaximum - value.LogicalMinimum);
            }
        }

        public bool IsPossiblyStuck(InputControlValue value) => Samples >= 8 &&
            Maximum - Minimum <= Math.Max(1, (value.LogicalMaximum - value.LogicalMinimum) / 100);

        public bool IsPossiblyNoisy(InputControlValue value) => Samples >= 8 && directionChanges >= Samples / 2 &&
            Maximum - Minimum >= Math.Max(2, (value.LogicalMaximum - value.LogicalMinimum) / 50);
    }
}
