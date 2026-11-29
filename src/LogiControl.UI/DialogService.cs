// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows;
using System.Windows.Controls;
using Button = System.Windows.Controls.Button;
using Orientation = System.Windows.Controls.Orientation;

namespace LogiControl.UI;

public static class DialogService
{
    public static MessageBoxResult Show(string message, string title,
        MessageBoxButton buttons = MessageBoxButton.OK, MessageBoxImage image = MessageBoxImage.None,
        string? acceptLabel = null, string? declineLabel = null) =>
        Show(System.Windows.Application.Current?.MainWindow, message, title, buttons, image, acceptLabel, declineLabel);

    public static MessageBoxResult Show(Window? owner, string message, string title,
        MessageBoxButton buttons = MessageBoxButton.OK, MessageBoxImage image = MessageBoxImage.None,
        string? acceptLabel = null, string? declineLabel = null)
    {
        var dialog = Create(message, title, buttons, acceptLabel, declineLabel);
        if (owner?.IsVisible == true)
        {
            dialog.Owner = owner;
            dialog.WindowStartupLocation = WindowStartupLocation.CenterOwner;
        }
        else dialog.ShowInTaskbar = true;
        dialog.ShowDialog();
        return dialog.Result;
    }

    internal static AppDialog Create(string message, string title, MessageBoxButton buttons,
        string? acceptLabel = null, string? declineLabel = null) => new(message, title, buttons, acceptLabel, declineLabel);
}

internal sealed class AppDialog : Window
{
    public MessageBoxResult Result { get; private set; } = MessageBoxResult.Cancel;

    public AppDialog(string message, string title, MessageBoxButton buttons, string? acceptLabel, string? declineLabel)
    {
        Title = title;
        Width = 480;
        SizeToContent = SizeToContent.Height;
        MaxHeight = Math.Max(300, SystemParameters.WorkArea.Height - 80);
        ResizeMode = ResizeMode.NoResize;
        ShowInTaskbar = false;
        WindowStartupLocation = WindowStartupLocation.CenterScreen;
        Style = System.Windows.Application.Current?.TryFindResource(typeof(Window)) as Style;

        var content = new StackPanel { Margin = new Thickness(24) };
        content.Children.Add(new TextBlock
        {
            Text = title, FontSize = 20, FontWeight = FontWeights.SemiBold, TextWrapping = TextWrapping.Wrap,
            Margin = new Thickness(0, 0, 0, 14),
        });
        content.Children.Add(new ScrollViewer
        {
            MaxHeight = Math.Max(120, MaxHeight - 200), VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
            Content = new TextBlock { Text = message, TextWrapping = TextWrapping.Wrap },
        });
        var actions = new WrapPanel
        {
            Orientation = Orientation.Horizontal, HorizontalAlignment = System.Windows.HorizontalAlignment.Right,
            Margin = new Thickness(0, 24, 0, 0),
        };
        if (buttons is MessageBoxButton.YesNo or MessageBoxButton.YesNoCancel)
        {
            Add(acceptLabel ?? "Yes", MessageBoxResult.Yes);
            Add(declineLabel ?? "No", MessageBoxResult.No, cancel: buttons == MessageBoxButton.YesNo);
        }
        else Add(acceptLabel ?? "OK", MessageBoxResult.OK, cancel: buttons == MessageBoxButton.OK);
        if (buttons is MessageBoxButton.OKCancel or MessageBoxButton.YesNoCancel)
            Add("Cancel", MessageBoxResult.Cancel, cancel: true);
        content.Children.Add(actions);
        var surface = new Border { Child = content };
        surface.SetResourceReference(BackgroundProperty, "SurfaceBrush");
        Content = surface;

        void Add(string label, MessageBoxResult result, bool cancel = false)
        {
            var button = new Button { Content = label, MinWidth = 84, IsCancel = cancel };
            if (result is MessageBoxResult.Yes or MessageBoxResult.OK)
                button.SetResourceReference(StyleProperty, "PrimaryButton");
            button.Click += (_, _) => { Result = result; Close(); };
            actions.Children.Add(button);
        }
    }
}
