// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows;
using System.Windows.Media;
using System.Windows.Media.Animation;

namespace LogiControl.UI;

public static class UiMotion
{
    public static bool IsEnabled => SystemParameters.ClientAreaAnimation && !SystemParameters.HighContrast;

    public static readonly DependencyProperty PageKeyProperty = DependencyProperty.RegisterAttached(
        "PageKey", typeof(object), typeof(UiMotion), new PropertyMetadata(null, OnPageChanged));

    private static readonly DependencyProperty TransitionProperty = DependencyProperty.RegisterAttached(
        "Transition", typeof(PageTransition), typeof(UiMotion));

    public static object? GetPageKey(DependencyObject element) => element.GetValue(PageKeyProperty);
    public static void SetPageKey(DependencyObject element, object value) => element.SetValue(PageKeyProperty, value);

    private static void OnPageChanged(DependencyObject sender, DependencyPropertyChangedEventArgs e)
    {
        if (sender is not FrameworkElement element) return;
        if (element.GetValue(TransitionProperty) is not PageTransition transition)
        {
            transition = new PageTransition();
            element.SetValue(TransitionProperty, transition);
            var transforms = new TransformGroup();
            transforms.Children.Add(element.RenderTransform);
            transforms.Children.Add(transition.Offset);
            element.SetCurrentValue(UIElement.RenderTransformProperty, transforms);
            element.IsVisibleChanged += (_, _) => { if (!element.IsVisible) Stop(element, transition); };
            element.Unloaded += (_, _) => Stop(element, transition);
        }
        Stop(element, transition);
        if (!element.IsLoaded || !element.IsVisible || !IsEnabled) return;
        // One clock per navigation, started before rendering. No visibility-triggered or queued replay.
        element.BeginAnimation(UIElement.OpacityProperty, Animation(0, 1, 180));
        transition.Offset.BeginAnimation(TranslateTransform.YProperty, Animation(8, 0, 220));
    }

    private static DoubleAnimation Animation(double from, double to, int milliseconds) => new(from, to, TimeSpan.FromMilliseconds(milliseconds))
    {
        EasingFunction = new QuadraticEase { EasingMode = EasingMode.EaseOut },
        FillBehavior = FillBehavior.Stop,
    };

    private static void Stop(FrameworkElement element, PageTransition transition)
    {
        element.BeginAnimation(UIElement.OpacityProperty, null);
        transition.Offset.BeginAnimation(TranslateTransform.YProperty, null);
    }

    private sealed class PageTransition
    {
        public TranslateTransform Offset { get; } = new();
    }
}
