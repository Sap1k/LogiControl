// SPDX-License-Identifier: GPL-3.0-or-later

using System.Text.RegularExpressions;

namespace LogiControl.UI;

public static partial class PrivacyRedactor
{
    public static string Text(string? value)
    {
        if (string.IsNullOrEmpty(value))
        {
            return value ?? string.Empty;
        }

        string result = value;
        if (!string.IsNullOrWhiteSpace(Environment.UserName))
        {
            result = Regex.Replace(result, Regex.Escape(Environment.UserName), "[user]", RegexOptions.IgnoreCase);
        }

        result = WindowsPath().Replace(result, "[redacted path]");
        return GuidLike().Replace(result, "[redacted identifier]");
    }

    [GeneratedRegex(@"(?i)(?:[a-z]:\\|\\\\)[^\r\n\""<>|]*")]
    private static partial Regex WindowsPath();

    [GeneratedRegex(@"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")]
    private static partial Regex GuidLike();
}
