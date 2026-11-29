// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using LogiControl.UI;

namespace LogiControl.UiPreview;

internal static class MotionSmoke
{
    public static async Task RunAsync()
    {
        var content = new StackPanel();
        var numeric = new NumericSlider { Value = 50, Minimum = 0, Maximum = 100, Step = 1, Suffix = "%" };
        var chooser = new ComboBox { ItemsSource = new[] { "Recently detected game", "Another game" }, SelectedIndex = 0 };
        content.Children.Add(numeric);
        content.Children.Add(chooser);
        var nested = new ScrollViewer { Height = 100, Content = new Border { Height = 1000 } };
        content.Children.Add(nested);
        content.Children.Add(new Border { Height = 2000 });
        var scroll = new SmoothScrollViewer { Content = content, VerticalScrollBarVisibility = ScrollBarVisibility.Auto };
        var window = new Window { Content = scroll, Width = 400, Height = 400, ShowInTaskbar = false };
        UiMotion.SetPageKey(content, "first");
        try
        {
            window.Show();
            await Task.Delay(180);
            Slider numericTrack = Descendants(numeric).OfType<Slider>().Single();
            double beforeNumericScroll = scroll.VerticalOffset;
            Wheel(numericTrack, 120);
            Check(numeric.Value == 51 && scroll.VerticalOffset == beforeNumericScroll,
                "A tuning wheel step did not change the value exclusively.");
            Check(numericTrack.IsMoveToPointEnabled && numericTrack.IsSnapToTickEnabled,
                "The numeric slider does not support track clicks and stepped dragging.");
            TextBox numericText = Descendants(numeric).OfType<TextBox>().Single();
            numericText.Focus();
            numericText.Text = "73";
            numericText.RaiseEvent(new KeyEventArgs(Keyboard.PrimaryDevice, Keyboard.PrimaryDevice.ActiveSource,
                Environment.TickCount, Key.Enter) { RoutedEvent = Keyboard.PreviewKeyDownEvent });
            Check(numeric.Value == 73, "Typing a tuning value and pressing Enter did not commit it.");
            Wheel(nested, -120);
            await Task.Delay(180);
            Check(scroll.VerticalOffset == 0, "The outer viewer intercepted a scrollable child.");
            int lines = SystemParameters.WheelScrollLines;
            double distance = lines < 0 ? scroll.ViewportHeight : lines * 16d;
            chooser.IsDropDownOpen = true;
            Wheel(scroll, -120);
            Check(!chooser.IsDropDownOpen, "Outer scrolling left a descendant game chooser open.");
            if (UiMotion.IsEnabled && distance > 0)
            {
                await Task.Delay(55);
                Check(scroll.VerticalOffset > 0 && scroll.VerticalOffset < distance, "Scrolling did not animate between offsets.");
            }
            Wheel(scroll, -120);
            Wheel(scroll, -120);
            await Task.Delay(200);
            Check(Math.Abs(scroll.VerticalOffset - Math.Min(3 * distance, scroll.ScrollableHeight)) < 1,
                "Repeated wheel input lost distance or overshot.");
            for (int notch = 0; notch < 2; notch++)
            {
                double previous = scroll.VerticalOffset;
                Wheel(scroll, -120);
                for (int frame = 0; frame < 14; frame++)
                {
                    await Task.Delay(16);
                    Check(scroll.VerticalOffset >= previous - 0.1, "Scrolling jumped back between animation frames or at completion.");
                    previous = scroll.VerticalOffset;
                }
            }
            Wheel(scroll, -120);
            scroll.PageKey = "next";
            await Task.Delay(200);
            Check(scroll.VerticalOffset == 0, "Page navigation did not cancel scrolling and return to the top.");

            UiMotion.SetPageKey(content, "second");
            await Task.Delay(30);
            if (UiMotion.IsEnabled) Check(content.Opacity < 0.75 && content.RenderTransform.Value.OffsetY > 1, "Page transition should visibly fade and move into place.");
            double previousOpacity = content.Opacity;
            for (int frame = 0; frame < 16; frame++)
            {
                await Task.Delay(16);
                Check(content.Opacity >= previousOpacity, "Page fade restarted during a single navigation.");
                previousOpacity = content.Opacity;
            }
            Check(content.Opacity == 1, "Page transition did not finish at full opacity.");
            Check(content.RenderTransform.Value.OffsetY == 0, "Page transition did not finish at the original position.");
            UiMotion.SetPageKey(content, "second");
            content.Visibility = Visibility.Hidden;
            content.Visibility = Visibility.Visible;
            await Task.Delay(30);
            Check(content.Opacity == 1 && content.RenderTransform.Value.OffsetY == 0, "A visibility change or unchanged page must not replay the fade.");
            Console.WriteLine($"Motion smoke passed: numeric input, dropdown closure, nested scrolling, accumulated wheel input, navigation cancellation, page fade. Windows animations: {UiMotion.IsEnabled}.");
        }
        finally { window.Close(); }
    }

    private static void Wheel(UIElement target, int delta) => target.RaiseEvent(new MouseWheelEventArgs(Mouse.PrimaryDevice, Environment.TickCount, delta)
    {
        RoutedEvent = Mouse.PreviewMouseWheelEvent,
    });

    private static IEnumerable<DependencyObject> Descendants(DependencyObject parent)
    {
        for (int index = 0; index < System.Windows.Media.VisualTreeHelper.GetChildrenCount(parent); index++)
        {
            DependencyObject child = System.Windows.Media.VisualTreeHelper.GetChild(parent, index);
            yield return child;
            foreach (DependencyObject descendant in Descendants(child)) yield return descendant;
        }
    }

    private static void Check(bool condition, string message)
    {
        if (!condition) throw new InvalidOperationException(message);
    }
}
