// SPDX-License-Identifier: GPL-3.0-or-later

using System.ComponentModel;
using System.Diagnostics;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using ComboBox = System.Windows.Controls.ComboBox;

namespace LogiControl.UI;

public sealed class SmoothScrollViewer : ScrollViewer
{
    private double targetOffset;
    private double startOffset;
    private long startedAt;
    private int lastDirection;
    private bool animating;

    public static readonly DependencyProperty PageKeyProperty = DependencyProperty.Register(
        nameof(PageKey), typeof(object), typeof(SmoothScrollViewer), new PropertyMetadata(null, (sender, _) =>
        {
            var viewer = (SmoothScrollViewer)sender;
            viewer.StopAnimation();
            viewer.ScrollToTop();
        }));

    public object? PageKey { get => GetValue(PageKeyProperty); set => SetValue(PageKeyProperty, value); }

    public SmoothScrollViewer()
    {
        Loaded += (_, _) => SystemParameters.StaticPropertyChanged += OnSystemSettingChanged;
        Unloaded += (_, _) =>
        {
            SystemParameters.StaticPropertyChanged -= OnSystemSettingChanged;
            StopAnimation();
        };
        IsVisibleChanged += (_, _) => { if (!IsVisible) StopAnimation(); };
    }

    protected override void OnPreviewMouseWheel(MouseWheelEventArgs e)
    {
        if (e.Handled || Keyboard.Modifiers != ModifierKeys.None || e.Delta == 0 ||
            NestedViewerCanScroll(e.OriginalSource as DependencyObject, e.Delta))
        {
            base.OnPreviewMouseWheel(e);
            return;
        }

        int lines = SystemParameters.WheelScrollLines;
        double distance = lines < 0 ? ViewportHeight : lines * 16d;
        int direction = Math.Sign(e.Delta);
        double start = animating && direction == lastDirection ? targetOffset : VerticalOffset;
        double destination = Math.Clamp(start - e.Delta / 120d * distance, 0, ScrollableHeight);
        if (lines == 0 || Math.Abs(destination - VerticalOffset) < 0.1 && !animating)
        {
            base.OnPreviewMouseWheel(e);
            return;
        }

        e.Handled = true;
        CloseOpenDropDowns();
        StopAnimation();
        targetOffset = destination;
        lastDirection = direction;
        if (!UiMotion.IsEnabled)
        {
            ScrollToVerticalOffset(destination);
            return;
        }

        animating = true;
        startOffset = VerticalOffset;
        startedAt = Stopwatch.GetTimestamp();
        CompositionTarget.Rendering += OnRendering;
    }

    protected override void OnPreviewMouseDown(MouseButtonEventArgs e)
    {
        StopAnimation();
        base.OnPreviewMouseDown(e);
    }

    protected override void OnPreviewTouchDown(TouchEventArgs e)
    {
        StopAnimation();
        base.OnPreviewTouchDown(e);
    }

    protected override void OnPreviewKeyDown(System.Windows.Input.KeyEventArgs e)
    {
        StopAnimation();
        base.OnPreviewKeyDown(e);
    }

    protected override void OnScrollChanged(ScrollChangedEventArgs e)
    {
        if (e.VerticalChange != 0)
        {
            CloseOpenDropDowns();
        }
        if (ReferenceEquals(e.OriginalSource, this) && (e.ExtentHeightChange != 0 || e.ViewportHeightChange != 0))
            StopAnimation();
        base.OnScrollChanged(e);
    }

    private bool NestedViewerCanScroll(DependencyObject? source, int delta)
    {
        for (DependencyObject? element = source; element is not null && element != this;)
        {
            if (element is ScrollViewer viewer &&
                (delta > 0 ? viewer.VerticalOffset > 0 : viewer.VerticalOffset < viewer.ScrollableHeight))
                return true;
            element = element is Visual or System.Windows.Media.Media3D.Visual3D
                ? VisualTreeHelper.GetParent(element) : LogicalTreeHelper.GetParent(element);
        }
        return false;
    }

    private void StopAnimation()
    {
        if (!animating) return;
        CompositionTarget.Rendering -= OnRendering;
        animating = false;
    }

    private void CloseOpenDropDowns()
    {
        if (Content is not DependencyObject root)
        {
            return;
        }

        var pending = new Stack<DependencyObject>();
        pending.Push(root);
        while (pending.Count > 0)
        {
            DependencyObject current = pending.Pop();
            if (current is ComboBox { IsDropDownOpen: true } comboBox)
            {
                comboBox.IsDropDownOpen = false;
            }

            int count = current is Visual or System.Windows.Media.Media3D.Visual3D
                ? VisualTreeHelper.GetChildrenCount(current)
                : 0;
            for (int index = 0; index < count; index++)
            {
                pending.Push(VisualTreeHelper.GetChild(current, index));
            }
        }
    }

    private void OnRendering(object? sender, EventArgs e)
    {
        double progress = Math.Min(1, Stopwatch.GetElapsedTime(startedAt).TotalMilliseconds / 140);
        double eased = 1 - (1 - progress) * (1 - progress);
        ScrollToVerticalOffset(startOffset + (targetOffset - startOffset) * eased);
        if (progress >= 1) StopAnimation();
    }

    private void OnSystemSettingChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (!Dispatcher.CheckAccess())
        {
            Dispatcher.BeginInvoke(() => OnSystemSettingChanged(sender, e));
            return;
        }
        if (!UiMotion.IsEnabled) StopAnimation();
    }
}
