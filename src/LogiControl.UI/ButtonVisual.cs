// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows;

namespace LogiControl.UI;

public static class ButtonVisual
{
    public static readonly DependencyProperty IconProperty = DependencyProperty.RegisterAttached(
        "Icon", typeof(string), typeof(ButtonVisual), new PropertyMetadata(string.Empty));

    public static string GetIcon(DependencyObject element) => (string)element.GetValue(IconProperty);
    public static void SetIcon(DependencyObject element, string value) => element.SetValue(IconProperty, value);
}
