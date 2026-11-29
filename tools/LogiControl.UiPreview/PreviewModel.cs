// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows.Input;
using LogiControl.Protocol;
using LogiControl.UI;

namespace LogiControl.UiPreview;

// Typed bindings exercise the same WPF numeric conversion as the real view model.
public sealed class PreviewModel
{
    public ICommand NavigateCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand RefreshCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand StartBrokerCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand StopBrokerCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand EmergencyStopCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand ResetEmergencyStopCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand SelectWheelCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand AutomaticSelectionCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand RemoveWheelCommand { get; set; } = new RelayCommand(_ => { }, _ => false);
    public string RemoveWheelHint => "Disconnect this wheel before removing its saved settings.";
    public ICommand SaveCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand BrowseApplicationCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand NewProfileCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand AddRecentApplicationCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand DuplicateProfileCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand DeleteProfileCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand ImportProfilesCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand ExportProfilesCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand ExportDiagnosticsCommand { get; set; } = new RelayCommand(_ => { });
    public ICommand ResetInputObservationsCommand { get; set; } = new RelayCommand(_ => { });
    public AppPage CurrentPage { get; set; }
    public bool IsBrokerRunning { get; set; }
    public bool IsBusy { get; set; }
    public bool IsStoppingBroker { get; set; }
    public bool IsDirty { get; set; }
    public bool ShowAdvanced { get; set; }
    public bool IncludePrivateDetails { get; set; }
    public string StatusText { get; set; } = string.Empty;
    public string StatusDetail { get; set; } = string.Empty;
    public string ActiveApplication { get; set; } = string.Empty;
    public string ActiveProfile { get; set; } = string.Empty;
    public string InputHint { get; set; } = string.Empty;
    public string ObservedRange { get; set; } = string.Empty;
    public double SteeringAngle { get; set; }
    public bool HasDiscreteRanges { get; set; }
    public bool HasContinuousRange { get; set; }
    public bool HasActiveEffects { get; set; }
    public bool IsEmergencyStopLatched { get; set; }
    public string SaveLabel { get; set; } = string.Empty;
    public string BrokerVersion { get; set; } = string.Empty;
    public string WindowsVersion { get; set; } = string.Empty;
    public string MemoryIntegrity { get; set; } = string.Empty;
    public BrokerTelemetryStatus Telemetry { get; set; }
    public int ActiveRangeDegrees { get; set; }
    public int ActiveStrengthPercent { get; set; }
    public WheelControlInfo? SelectedWheel { get; set; }
    public bool HasSelectedWheel { get; set; }
    public bool CanEditProfiles => IsBrokerRunning && HasSelectedWheel;
    public string ProfileRequirementTitle => IsBrokerRunning ? "Connect a wheel to set up profiles" : "Start the broker to manage profiles";
    public string ProfileRequirementDetail => IsBrokerRunning
        ? "Connect a supported Logitech wheel. Once it is recognized, you can create or import profiles for that wheel."
        : "The broker loads and saves your wheel profiles. Start it to continue.";
    public string ProfileWheelDetail => "Each profile applies to a game on this wheel. Other wheels keep their own profiles.";
    public GameProfileInfo? SelectedProfile { get; set; }
    public RecentApplicationInfo? SelectedRecentApplication { get; set; }
    public string ProfileName { get; set; } = string.Empty;
    public string ExecutablePath { get; set; } = string.Empty;
    public string ProductName { get; set; } = string.Empty;
    public string Publisher { get; set; } = string.Empty;
    public string ApplicationSearchText { get; set; } = string.Empty;
    public int RangeDegrees { get; set; }
    public int RangeMinimum { get; set; }
    public int RangeMaximum { get; set; }
    public int MasterPercent { get; set; }
    public int PeriodicPercent { get; set; }
    public int SpringPercent { get; set; }
    public int DamperPercent { get; set; }
    public int FrictionPercent { get; set; }
    public int IdleAutocenterPercent { get; set; }
    public bool SoftStopEnabled { get; set; }
    public int SoftStopPercent { get; set; }
    public bool StartupEnabled { get; set; }
    public IReadOnlyList<WheelControlInfo> Wheels { get; set; } = [];
    public IReadOnlyList<GameProfileInfo> Profiles { get; set; } = [];
    public IReadOnlyList<RecentApplicationInfo> RecentApplicationsView { get; set; } = [];
    public IReadOnlyList<InputControlValue> Axes { get; set; } = [];
    public IReadOnlyList<DiagnosticEntry> DiagnosticEvents { get; set; } = [];
    public IReadOnlyList<int> DiscreteRanges { get; set; } = [];
    public object? Buttons { get; set; }
}
