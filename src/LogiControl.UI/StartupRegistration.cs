// SPDX-License-Identifier: GPL-3.0-or-later

using Microsoft.Win32;

namespace LogiControl.UI;

public static class StartupRegistration
{
    private const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string ValueName = "LogiControl";

    public static bool IsEnabled
    {
        get
        {
            using RegistryKey? key = Registry.CurrentUser.OpenSubKey(RunKey);
            return key?.GetValue(ValueName) is string value &&
                string.Equals(value, StartupCommand(), StringComparison.OrdinalIgnoreCase);
        }
    }

    public static void SetEnabled(bool enabled)
    {
        using RegistryKey key = Registry.CurrentUser.CreateSubKey(RunKey, writable: true);
        if (enabled)
        {
            key.SetValue(ValueName, StartupCommand(), RegistryValueKind.String);
        }
        else if (key.GetValue(ValueName) is string value &&
            string.Equals(value, StartupCommand(), StringComparison.OrdinalIgnoreCase))
        {
            key.DeleteValue(ValueName, throwOnMissingValue: false);
        }
    }

    private static string StartupCommand()
    {
        string executable = Environment.ProcessPath ??
            throw new InvalidOperationException("The LogiControl UI executable path is unavailable.");
        return $"\"{executable}\" --tray";
    }
}
