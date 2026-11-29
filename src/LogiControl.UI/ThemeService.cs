// SPDX-License-Identifier: GPL-3.0-or-later

using System.Windows;
using System.Windows.Media;
using Microsoft.Win32;

namespace LogiControl.UI;

public static class ThemeService
{
    public static void Apply(ResourceDictionary resources, bool? darkOverride = null)
    {
        if (SystemParameters.HighContrast)
        {
            resources["WindowBrush"] = System.Windows.SystemColors.WindowBrush;
            resources["SurfaceBrush"] = System.Windows.SystemColors.WindowBrush;
            resources["TextBrush"] = System.Windows.SystemColors.WindowTextBrush;
            resources["MutedBrush"] = System.Windows.SystemColors.WindowTextBrush;
            resources["BorderBrush"] = System.Windows.SystemColors.WindowTextBrush;
            resources["AccentBrush"] = System.Windows.SystemColors.HighlightBrush;
            resources["AccentTextBrush"] = System.Windows.SystemColors.HighlightTextBrush;
            resources["DangerBrush"] = System.Windows.SystemColors.HighlightBrush;
            resources["HoverBrush"] = System.Windows.SystemColors.ControlBrush;
            resources["SelectedBrush"] = System.Windows.SystemColors.ControlBrush;
            return;
        }

        bool dark;
        using (RegistryKey? key = Registry.CurrentUser.OpenSubKey(
            @"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"))
        {
            dark = darkOverride ?? (key?.GetValue("AppsUseLightTheme") is int value && value == 0);
        }

        Set(resources, "WindowBrush", dark ? "#202020" : "#F3F3F3");
        Set(resources, "SurfaceBrush", dark ? "#2B2B2B" : "#FFFFFF");
        Set(resources, "TextBrush", dark ? "#F5F5F5" : "#202020");
        Set(resources, "MutedBrush", dark ? "#C1C1C1" : "#5A5A5A");
        Set(resources, "BorderBrush", dark ? "#484848" : "#D8D8D8");
        Set(resources, "AccentBrush", dark ? "#60CDFF" : "#0067C0");
        Set(resources, "AccentTextBrush", dark ? "#202020" : "#FFFFFF");
        Set(resources, "DangerBrush", dark ? "#FF9A91" : "#B42318");
        Set(resources, "HoverBrush", dark ? "#303030" : "#EAEAEA");
        Set(resources, "SelectedBrush", dark ? "#373737" : "#E3E3E3");
    }

    private static void Set(ResourceDictionary resources, string key, string color) =>
        resources[key] = new SolidColorBrush(
            (System.Windows.Media.Color)System.Windows.Media.ColorConverter.ConvertFromString(color));
}
