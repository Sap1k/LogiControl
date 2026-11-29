// SPDX-License-Identifier: GPL-3.0-or-later

namespace LogiControl.Hid;

public readonly record struct HidInputValue(
    ushort UsagePage,
    ushort Usage,
    int RawValue,
    int LogicalMinimum,
    int LogicalMaximum);

public sealed record HidInputReport(
    long Sequence,
    DateTimeOffset SampledAt,
    IReadOnlyList<HidInputValue> Values,
    IReadOnlyList<int> PressedButtons);

public interface IHidInputReader
{
    IAsyncEnumerable<HidInputReport> ReadAsync(
        HidDeviceSnapshot device,
        CancellationToken cancellationToken = default);
}
