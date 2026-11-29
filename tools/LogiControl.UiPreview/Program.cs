// SPDX-License-Identifier: GPL-3.0-or-later

using System.IO;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Windows.Threading;
using LogiControl.Protocol;
using LogiControl.UI;

namespace LogiControl.UiPreview;

internal static class Program
{
    [STAThread]
    private static int Main(string[] args)
    {
        if (args.Length < 1) throw new ArgumentException("Specify an output directory. Add --tray-check to verify native icon registration.");
        string output = Path.GetFullPath(args[0]);
        Directory.CreateDirectory(output);
        var app = new App { SuppressStartupForPreview = true };
        app.InitializeComponent();
        SynchronizationContext.SetSynchronizationContext(new DispatcherSynchronizationContext(Dispatcher.CurrentDispatcher));
        foreach (bool dark in new[] { true, false })
        {
#pragma warning disable WPF0001 // Preview only: explicitly render both built-in themes without changing Windows.
            app.ThemeMode = dark ? ThemeMode.Dark : ThemeMode.Light;
#pragma warning restore WPF0001
            ThemeService.Apply(app.Resources, dark);
            foreach (AppPage page in Enum.GetValues<AppPage>())
            {
                var window = new MainWindow { DataContext = CreateFixture(page), ShowInTaskbar = false };
                window.Show();
                Pump();
                FrameworkElement root = (FrameworkElement)window.Content;
                if (page == AppPage.Overview)
                {
                    if (window.Icon is not DrawingImage)
                        throw new InvalidOperationException("The window icon must remain vector-based.");
                    foreach (double scale in new[] { 1d, 1.5d, 2d })
                        SaveIsolatedVisual((FrameworkElement)window.FindName("AppBrand"),
                            Path.Combine(output, $"{(dark ? "dark" : "light")}-branding-{scale * 100}.png"), scale);
                }
                if (page == AppPage.Wheel)
                {
                    Slider[] sliders = Descendants(root).OfType<Slider>().Where(item => item.IsVisible).ToArray();
                    if (sliders.Length != 4 || sliders[0].Value != 900 || sliders[1].Value != 75 || sliders[0].ActualWidth < 500)
                        throw new InvalidOperationException("Tuning controls have incorrect bindings or layout.");
                }
                if (page == AppPage.Diagnostics)
                {
                    var fixture = (PreviewModel)window.DataContext;
                    fixture.DiagnosticEvents = Enumerable.Range(0, 32).Select(index => new DiagnosticEntry(DateTimeOffset.UtcNow.AddSeconds(-index),
                        "information", "profiles", $"Event {index + 1}: Saved the selected wheel configuration and refreshed its game profiles.")).ToArray();
                    window.DataContext = null;
                    window.DataContext = fixture;
                    Pump();
                    var events = (ScrollViewer)window.FindName("RecentEventsScroll");
                    if (events.ActualHeight > 280 || events.ScrollableHeight <= 0 || events.ScrollableWidth > 0)
                        throw new InvalidOperationException("Recent events must scroll vertically inside their bounded card.");
                    SaveIsolatedVisual((FrameworkElement)window.FindName("RecentEventsCard"), Path.Combine(output, $"{(dark ? "dark" : "light")}-recent-events.png"));
                }
                Save(root, Path.Combine(output, $"{(dark ? "dark" : "light")}-{page}.png"));
                if (page == AppPage.Profiles)
                {
                    RenderProfileColumns(window, output, dark);
                    foreach (bool running in new[] { true, false })
                    {
                        var empty = (PreviewModel)CreateFixture(page);
                        empty.IsBrokerRunning = running;
                        empty.HasSelectedWheel = false;
                        empty.SelectedWheel = null;
                        empty.Wheels = [];
                        empty.StatusText = running ? "No supported wheel found" : "Broker stopped";
                        empty.StatusDetail = running ? "Connect a supported classic Logitech wheel." : "Start the broker to manage the wheel.";
                        window.DataContext = empty;
                        Pump();
                        if (((FrameworkElement)window.FindName("WheelProfilesContent")).IsVisible ||
                            !((FrameworkElement)window.FindName("ProfileRequirements")).IsVisible)
                            throw new InvalidOperationException("The missing-wheel prerequisite is not visible.");
                        Save(root, Path.Combine(output, $"{(dark ? "dark" : "light")}-Profiles-{(running ? "no-wheel" : "broker-stopped")}.png"));
                    }
                    window.DataContext = CreateFixture(page);
                }
                if (page == AppPage.Wheel)
                {
                    ComboBox selector = Descendants(root).OfType<ComboBox>().First(item => item.IsVisible);
                    selector.IsDropDownOpen = true;
                    Pump();
                    if (selector.Template.FindName("PART_Popup", selector) is not Popup { Child: FrameworkElement popup })
                        throw new InvalidOperationException("Wheel chooser popup did not open.");
                    Save(popup, Path.Combine(output, $"{(dark ? "dark" : "light")}-chooser.png"));
                    selector.IsDropDownOpen = false;
                }
                if (dark && page == AppPage.Overview && args.Contains("--tray-check"))
                {
                    using var tray = new TrayIconService(window, Guid.NewGuid());
                    Pump();
                    if (!tray.IsRegistered || !tray.TryGetBounds(out Int32Rect bounds))
                        throw new InvalidOperationException("Windows did not confirm the tray icon registration.");
                    Console.WriteLine($"Native tray icon registered: {bounds.Width}x{bounds.Height}");
                    tray.SetStatus("Preview: ready");
                }
                if (page == AppPage.Settings)
                {
                    var dialog = DialogService.Create("Save your changes before continuing?", "Unsaved changes", MessageBoxButton.YesNoCancel, "Save", "Discard");
                    dialog.Show();
                    Pump();
                    Save((FrameworkElement)dialog.Content, Path.Combine(output, $"{(dark ? "dark" : "light")}-dialog.png"));
                    dialog.Close();
                    var menu = new ContextMenu { PlacementTarget = window, Placement = PlacementMode.Center };
                    foreach (string title in new[] { "Open LogiControl", "Wheel ready", "Wheel default", "Stop broker", "Emergency stop", "Exit" })
                        menu.Items.Add(new MenuItem { Header = title });
                    menu.IsOpen = true;
                    Pump();
                    Save(menu, Path.Combine(output, $"{(dark ? "dark" : "light")}-tray-menu.png"));
                    menu.IsOpen = false;
                }
                window.Hide();
            }
        }
        Task motionCheck = MotionSmoke.RunAsync();
        while (!motionCheck.IsCompleted) Pump();
        motionCheck.GetAwaiter().GetResult();
        if (args.Contains("--broker-check"))
        {
            Task check = FakeBrokerSmoke.RunAsync(output);
            while (!check.IsCompleted) Pump();
            check.GetAwaiter().GetResult();
            Task profilesCheck = ProfilePrerequisiteSmoke.RunAsync(output);
            while (!profilesCheck.IsCompleted) Pump();
            profilesCheck.GetAwaiter().GetResult();
        }
        Console.WriteLine($"Rendered six WPF pages, chooser, and tray menu in both themes to {output}");
        return 0;
    }

    private static IEnumerable<DependencyObject> Descendants(DependencyObject root)
    {
        for (int i = 0; i < VisualTreeHelper.GetChildrenCount(root); i++)
        {
            DependencyObject child = VisualTreeHelper.GetChild(root, i);
            yield return child;
            foreach (DependencyObject descendant in Descendants(child)) yield return descendant;
        }
    }

    private static void RenderProfileColumns(MainWindow window, string output, bool dark)
    {
        foreach (double width in new[] { 1120d, 820d })
        {
            var fixture = (PreviewModel)CreateFixture(AppPage.Profiles);
            GameProfileInfo original = fixture.Profiles[0];
            fixture.Profiles = [original,
                original with { Id = Guid.NewGuid(), Name = "Track driving", ProductName = "Racing Simulator", Publisher = "Studio example" },
                original with { Id = Guid.NewGuid(), Name = "A long game profile name that must fit within the profile list",
                    Publisher = "A game publisher with a particularly long company name" }];
            fixture.SelectedProfile = fixture.Profiles[0];
            window.Width = width;
            window.DataContext = fixture;
            Pump();
            var listCard = (Border)window.FindName("ProfileListCard");
            var editorCard = (Border)window.FindName("ProfileEditorCard");
            var list = (ListBox)window.FindName("GameProfileList");
            ScrollViewer scroll = Descendants(list).OfType<ScrollViewer>().First();
            if (Math.Abs(listCard.ActualHeight - editorCard.ActualHeight) > 1 ||
                scroll.HorizontalScrollBarVisibility != ScrollBarVisibility.Disabled || scroll.ScrollableWidth > 1)
                throw new InvalidOperationException("Profile columns must have equal heights and no horizontal list scrolling.");
            if (listCard.ActualWidth < (width == 1120 ? 275 : 240) ||
                list.ItemContainerGenerator.ContainerFromIndex(0) is not ListViewItem)
                throw new InvalidOperationException("The game profiles pane must use the wider Fluent list layout.");
            var columns = (Grid)window.FindName("ProfileColumns");
            string[] rowText = Descendants((DependencyObject)list.ItemContainerGenerator.ContainerFromIndex(0))
                .OfType<TextBlock>().Select(text => text.Text).ToArray();
            if (!rowText.Contains(original.Name) || !rowText.Contains(original.Publisher) || rowText.Contains(original.ProductName))
                throw new InvalidOperationException("Profile rows must show profile name and publisher.");
            var path = (TextBlock)window.FindName("ProfileExecutablePath");
            if (!path.IsVisible || path.Focusable || path.Text != fixture.ExecutablePath ||
                Descendants(editorCard).OfType<Expander>().Any(expander => Equals(expander.Header, "Application details")))
                throw new InvalidOperationException("The executable path must remain plain text without an expander.");
            var copy = (Button)window.FindName("CopyPathButton");
            var tuning = (FrameworkElement)window.FindName("ProfileTuningEditor");
            double gap = tuning.TranslatePoint(new Point(), editorCard).Y - path.TranslatePoint(new Point(0, path.ActualHeight), editorCard).Y;
            if (!copy.IsEnabled || !Equals(copy.CommandParameter, fixture.ExecutablePath) || gap > 24)
                throw new InvalidOperationException($"The path must have a copy action and compact spacing; actual gap: {gap}.");
            Button save = Descendants(tuning).OfType<Button>().Single(button => Equals(button.Content, "Save"));
            if (!ReferenceEquals(save.Style, window.FindResource("PrimaryButton")))
                throw new InvalidOperationException("Save must use the primary action style.");
            TextBlock label = Descendants(save).OfType<TextBlock>().Single(text => text.Text == "Save");
            TextBlock icon = Descendants(save).OfType<TextBlock>().Single(text => text.Text == "\uE74E");
            if (label.Foreground.ToString() != icon.Foreground.ToString())
                throw new InvalidOperationException("Primary button labels and icons must share the Fluent foreground color.");
            var actions = (Button)window.FindName("ProfileActionsButton");
            actions.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            Pump();
            if (actions.ContextMenu is not { IsOpen: true } menu || menu.DataContext != fixture ||
                !menu.Items.OfType<MenuItem>().Any(item => ReferenceEquals(item.Command, fixture.DeleteProfileCommand)))
                throw new InvalidOperationException("Profile actions must remain bound in their overflow menu.");
            Save(menu, Path.Combine(output, $"{(dark ? "dark" : "light")}-profile-actions-{width}.png"));
            menu.IsOpen = false;
            SaveIsolatedVisual(columns, Path.Combine(output, $"{(dark ? "dark" : "light")}-profile-columns-{width}.png"));
        }
        window.Width = 1120;
        window.DataContext = CreateFixture(AppPage.Profiles);
        Pump();
    }

    private static void SaveIsolatedVisual(FrameworkElement element, string path, double scale = 1)
    {
        var visual = new DrawingVisual();
        using (DrawingContext drawing = visual.RenderOpen())
            drawing.DrawRectangle(new VisualBrush(element) { Stretch = Stretch.None }, null,
                new Rect(0, 0, element.ActualWidth, element.ActualHeight));
        var bitmap = new RenderTargetBitmap((int)Math.Ceiling(element.ActualWidth * scale), (int)Math.Ceiling(element.ActualHeight * scale),
            96 * scale, 96 * scale, PixelFormats.Pbgra32);
        bitmap.Render(visual);
        var encoder = new PngBitmapEncoder();
        encoder.Frames.Add(BitmapFrame.Create(bitmap));
        using FileStream file = File.Create(path);
        encoder.Save(file);
    }

    private static void Pump()
    {
        var frame = new DispatcherFrame();
        var settle = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(260) };
        settle.Tick += (_, _) => { settle.Stop(); frame.Continue = false; };
        settle.Start();
        Dispatcher.PushFrame(frame);
    }

    private static void Save(FrameworkElement element, string path)
    {
        element.UpdateLayout();
        var bitmap = new RenderTargetBitmap((int)Math.Ceiling(element.ActualWidth), (int)Math.Ceiling(element.ActualHeight), 96, 96, PixelFormats.Pbgra32);
        bitmap.Render(element);
        var encoder = new PngBitmapEncoder();
        encoder.Frames.Add(BitmapFrame.Create(bitmap));
        using FileStream file = File.Create(path);
        encoder.Save(file);
    }

    private static object CreateFixture(AppPage page)
    {
        var model = new PreviewModel();
        var wheel = new WheelControlInfo(Guid.NewGuid(), 1, WheelModel.DrivingForceGT, "Driving Force GT", 0x1326, 0xc29a,
            "Preview fixture", 7, "Ready", true, true, 40, 900, [], "HidUsb", "Microsoft", "input.inf", 9, 8, 132);
        var profile = new GameProfileInfo(Guid.NewGuid(), wheel.ConfigurationId, "Everyday driving", "", "Truck Simulator", "Example publisher",
            WheelTuningSettings.Default, DateTimeOffset.UtcNow, DateTimeOffset.UtcNow, null);
        model.CurrentPage = page;
        model.IsBrokerRunning = true;
        model.HasSelectedWheel = true;
        model.StatusText = "Wheel ready";
        model.StatusDetail = "Driving Force GT is ready to use.";
        model.ActiveApplication = "No game is using force feedback";
        model.ActiveProfile = "Wheel default";
        model.ActiveRangeDegrees = 900;
        model.ActiveStrengthPercent = 75;
        model.Wheels = new[] { wheel, wheel with { DisplayName = "G27 Racing Wheel", Model = WheelModel.G27 } };
        model.SelectedWheel = wheel;
        model.Profiles = new[] { profile };
        model.SelectedProfile = profile;
        model.ProfileName = profile.Name;
        model.ExecutablePath = @"C:\Games\Truck Simulator\bin\TruckSimulator.exe";
        model.ProductName = profile.ProductName;
        model.Publisher = profile.Publisher;
        model.RecentApplicationsView = new[] { new RecentApplicationInfo("TruckSimulator.exe", "Truck Simulator", "Example publisher", DateTimeOffset.UtcNow) };
        model.SelectedRecentApplication = model.RecentApplicationsView[0];
        model.HasContinuousRange = true;
        model.RangeMinimum = 40;
        model.RangeMaximum = 900;
        model.RangeDegrees = 900;
        model.MasterPercent = 75;
        model.PeriodicPercent = 100;
        model.SpringPercent = 100;
        model.DamperPercent = 100;
        model.FrictionPercent = 100;
        model.SoftStopEnabled = true;
        model.SoftStopPercent = 30;
        model.SaveLabel = page == AppPage.Wheel ? "Save and apply" : "Save";
        model.InputHint = "Turn the wheel and press each control to check its response.";
        model.SteeringAngle = 24.6;
        model.Axes = new[] {
            new InputControlValue(1, 0x30, "Steering", 8317, 0, 16383, 0.51),
            new InputControlValue(1, 0x31, "Accelerator", 94, 0, 255, 0.37),
            new InputControlValue(1, 0x32, "Brake", 0, 0, 255, 0) };
        model.Buttons = Enumerable.Range(1, 16).Select(number => new { Number = number, IsPressed = number == 4 }).ToArray();
        model.ObservedRange = "Observed steering: 0–16,383. Center is stable.";
        model.BrokerVersion = "1.0.0";
        model.WindowsVersion = "Windows 11";
        model.MemoryIntegrity = "Enabled";
        model.DiagnosticEvents = new[] { new DiagnosticEntry(DateTimeOffset.Now, "info", "Wheel", "Driving Force GT is ready.") };
        return model;
    }

}
