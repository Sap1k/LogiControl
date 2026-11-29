// SPDX-License-Identifier: GPL-3.0-or-later

using System.Runtime.CompilerServices;
using LogiControl.Hid;

namespace LogiControl.Broker;

internal sealed class SyntheticHidInputReader : IHidInputReader
{
    public async IAsyncEnumerable<HidInputReport> ReadAsync(
        HidDeviceSnapshot device,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        long sequence = 0;
        while (!cancellationToken.IsCancellationRequested)
        {
            double phase = sequence / 60d;
            int steering = (int)Math.Round((Math.Sin(phase) + 1) * 8191.5);
            int accelerator = (int)Math.Round((Math.Sin(phase * 0.7) + 1) * 127.5);
            int brake = (int)Math.Round((Math.Cos(phase * 0.5) + 1) * 127.5);
            yield return new HidInputReport(
                ++sequence,
                DateTimeOffset.UtcNow,
                [
                    new HidInputValue(0x01, 0x30, steering, 0, 16383),
                    new HidInputValue(0x01, 0x31, accelerator, 0, 255),
                    new HidInputValue(0x01, 0x32, brake, 0, 255),
                ],
                sequence % 120 < 20 ? [1] : []);
            await Task.Delay(33, cancellationToken).ConfigureAwait(false);
        }
    }
}
