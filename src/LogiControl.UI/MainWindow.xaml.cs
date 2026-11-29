// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows;
using System.ComponentModel;
using System.Diagnostics;
using System.Windows.Navigation;
using System.Windows.Input;
using System.Runtime.InteropServices;
using System.Windows.Controls;
using LogiControl.Protocol;
using Button = System.Windows.Controls.Button;
using KeyEventArgs = System.Windows.Input.KeyEventArgs;
using MouseEventArgs = System.Windows.Input.MouseEventArgs;

namespace LogiControl.UI;

public partial class MainWindow : Window
{
    private void OpenActionsMenu(object sender, RoutedEventArgs e)
    {
        if (sender is System.Windows.Controls.Button { ContextMenu: { } menu } button)
        {
            menu.PlacementTarget = button;
            menu.Placement = System.Windows.Controls.Primitives.PlacementMode.Bottom;
            menu.IsOpen = true;
        }
    }

    public static RoutedUICommand CopyPathCommand { get; } = new("Copy executable path", nameof(CopyPathCommand), typeof(MainWindow));

    private void CanCopyExecutablePath(object sender, CanExecuteRoutedEventArgs e)
    {
        e.CanExecute = e.Parameter is string path && !string.IsNullOrWhiteSpace(path);
        e.Handled = true;
    }

    private void CopyExecutablePath(object sender, ExecutedRoutedEventArgs e)
    {
        if (e.Parameter is not string path || string.IsNullOrWhiteSpace(path)) return;
        try { System.Windows.Clipboard.SetText(path); }
        catch (ExternalException)
        {
            DialogService.Show("The clipboard is busy. Please try copying the path again.", "Copy path");
        }
        e.Handled = true;
    }

    public MainWindow()
    {
        InitializeComponent();
        Closing += OnClosing;
        Deactivated += async (_, _) =>
        {
            if (DataContext is MainViewModel viewModel) await viewModel.EndForceTestAsync();
        };
        IsVisibleChanged += async (_, _) =>
        {
            if (DataContext is MainViewModel viewModel)
            {
                await viewModel.SetWindowVisibleAsync(IsVisible);
            }
        };
    }

    private async void OnClosing(object? sender, CancelEventArgs e)
    {
        e.Cancel = true;
        if (DataContext is MainViewModel viewModel && await viewModel.CanHideAsync())
        {
            if (System.Windows.Application.Current is App { IsTrayAvailable: true }) Hide();
            else WindowState = WindowState.Minimized;
        }
    }

    private async void ExitApplication(object sender, RoutedEventArgs e)
    {
        if (System.Windows.Application.Current is App app) await app.ExitAsync();
    }

    private void OpenLink(object sender, RequestNavigateEventArgs e)
    {
        Process.Start(new ProcessStartInfo(e.Uri.AbsoluteUri) { UseShellExecute = true });
        e.Handled = true;
    }

    private async void BeginForceTest(object sender, MouseButtonEventArgs e)
    {
        if (e.ChangedButton != MouseButton.Left || sender is not Button button ||
            !TryDirection(button, out ForceTestDirection direction) || DataContext is not MainViewModel viewModel)
        {
            return;
        }

        _ = Mouse.Capture(button);
        e.Handled = true;
        await viewModel.BeginForceTestAsync(direction);
    }

    private async void EndForceTest(object sender, MouseEventArgs e)
    {
        if (sender is Button button && Mouse.Captured == button) Mouse.Capture(null);
        if (DataContext is MainViewModel viewModel) await viewModel.EndForceTestAsync();
        e.Handled = true;
    }

    private async void BeginForceTestWithKey(object sender, KeyEventArgs e)
    {
        if (e.Key != Key.Space || e.IsRepeat || sender is not Button button ||
            !TryDirection(button, out ForceTestDirection direction) || DataContext is not MainViewModel viewModel)
        {
            return;
        }

        e.Handled = true;
        await viewModel.BeginForceTestAsync(direction);
    }

    private async void EndForceTestWithKey(object sender, KeyEventArgs e)
    {
        if (e.Key != Key.Space) return;
        if (DataContext is MainViewModel viewModel) await viewModel.EndForceTestAsync();
        e.Handled = true;
    }

    private async void EndForceTestOnKeyboardFocusLost(object sender, KeyboardFocusChangedEventArgs e)
    {
        if (DataContext is MainViewModel viewModel) await viewModel.EndForceTestAsync();
    }

    private async void BeginForceTestWithTouch(object sender, TouchEventArgs e)
    {
        if (sender is not Button button || !TryDirection(button, out ForceTestDirection direction) ||
            DataContext is not MainViewModel viewModel)
        {
            return;
        }

        _ = button.CaptureTouch(e.TouchDevice);
        e.Handled = true;
        await viewModel.BeginForceTestAsync(direction);
    }

    private async void EndForceTestWithTouch(object sender, TouchEventArgs e)
    {
        if (sender is Button button) button.ReleaseTouchCapture(e.TouchDevice);
        if (DataContext is MainViewModel viewModel) await viewModel.EndForceTestAsync();
        e.Handled = true;
    }

    private static bool TryDirection(Button button, out ForceTestDirection direction) =>
        Enum.TryParse(button.Tag?.ToString(), out direction) && direction != ForceTestDirection.Stop;
}
