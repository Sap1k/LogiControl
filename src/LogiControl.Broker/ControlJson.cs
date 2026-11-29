// SPDX-License-Identifier: GPL-3.0-or-later

using System.Text.Json;

namespace LogiControl.Broker;

internal static class ControlJson
{
    internal static JsonSerializerOptions Options { get; } = new(JsonSerializerDefaults.Web);
}
