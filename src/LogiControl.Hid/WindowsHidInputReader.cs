// SPDX-License-Identifier: GPL-3.0-or-later

using System.ComponentModel;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

namespace LogiControl.Hid;

public sealed class WindowsHidInputReader : IHidInputReader
{
    private const int HidpInput = 0;
    private const int HidpStatusSuccess = 0x00110000;
    private const int MaximumValues = 32;
    private const int MaximumButtons = 128;

    public async IAsyncEnumerable<HidInputReport> ReadAsync(
        HidDeviceSnapshot device,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(device);
        if (device.InputReportByteLength == 0)
        {
            throw new InvalidDataException("The selected HID collection has no input report.");
        }

        using SafeFileHandle handle = NativeMethods.CreateFile(
            device.DevicePath,
            NativeMethods.GenericRead,
            NativeMethods.FileShareRead | NativeMethods.FileShareWrite,
            IntPtr.Zero,
            NativeMethods.OpenExisting,
            NativeMethods.FileFlagOverlapped,
            IntPtr.Zero);
        if (handle.IsInvalid)
        {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to open selected wheel input.");
        }

        if (!NativeMethods.HidD_GetPreparsedData(handle, out IntPtr preparsedData))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "HidD_GetPreparsedData failed for input monitoring.");
        }

        try
        {
            Descriptor descriptor = ReadDescriptor(preparsedData);
            await using var stream = new FileStream(handle, FileAccess.Read, device.InputReportByteLength, isAsync: true);
            var report = new byte[device.InputReportByteLength];
            long sequence = 0;
            while (!cancellationToken.IsCancellationRequested)
            {
                int read = await stream.ReadAsync(report, cancellationToken).ConfigureAwait(false);
                if (read != report.Length)
                {
                    throw new InvalidDataException($"Input report length {read} did not match {report.Length}.");
                }

                yield return Parse(++sequence, DateTimeOffset.UtcNow, report, preparsedData, descriptor);
            }
        }
        finally
        {
            NativeMethods.HidD_FreePreparsedData(preparsedData);
        }
    }

    private static Descriptor ReadDescriptor(IntPtr preparsedData)
    {
        int status = NativeMethods.HidP_GetCaps(preparsedData, out NativeMethods.HidpCaps caps);
        if (status != HidpStatusSuccess)
        {
            throw new InvalidDataException($"HidP_GetCaps failed with HID status 0x{status:X8}.");
        }

        ushort valueCount = caps.NumberInputValueCaps;
        var values = new NativeMethods.HidpValueCaps[valueCount];
        if (valueCount > 0 &&
            NativeMethods.HidP_GetValueCaps(HidpInput, values, ref valueCount, preparsedData) != HidpStatusSuccess)
        {
            throw new InvalidDataException("HidP_GetValueCaps failed for input monitoring.");
        }

        ushort buttonCount = caps.NumberInputButtonCaps;
        var buttons = new NativeMethods.HidpButtonCaps[buttonCount];
        if (buttonCount > 0 &&
            NativeMethods.HidP_GetButtonCaps(HidpInput, buttons, ref buttonCount, preparsedData) != HidpStatusSuccess)
        {
            throw new InvalidDataException("HidP_GetButtonCaps failed for input monitoring.");
        }

        return new Descriptor(values.Take(valueCount).ToArray(), buttons.Take(buttonCount).ToArray());
    }

    private static HidInputReport Parse(
        long sequence,
        DateTimeOffset sampledAt,
        byte[] report,
        IntPtr preparsedData,
        Descriptor descriptor)
    {
        var values = new List<HidInputValue>(Math.Min(MaximumValues, descriptor.Values.Length));
        foreach (NativeMethods.HidpValueCaps capability in descriptor.Values)
        {
            ushort first = capability.IsRange != 0 ? capability.UsageMinimum : capability.Usage;
            ushort last = capability.IsRange != 0 ? capability.UsageMaximum : capability.Usage;
            for (uint usage = first; usage <= last && values.Count < MaximumValues; usage++)
            {
                int status = NativeMethods.HidP_GetUsageValue(
                    HidpInput,
                    capability.UsagePage,
                    capability.LinkCollection,
                    (ushort)usage,
                    out uint raw,
                    preparsedData,
                    report,
                    (uint)report.Length);
                if (status == HidpStatusSuccess)
                {
                    values.Add(new HidInputValue(
                        capability.UsagePage,
                        (ushort)usage,
                        DecodeValue(raw, capability),
                        capability.LogicalMinimum,
                        capability.LogicalMaximum));
                }

                if (usage == ushort.MaxValue)
                {
                    break;
                }
            }
        }

        var pressed = new HashSet<int>();
        foreach (NativeMethods.HidpButtonCaps capability in descriptor.Buttons)
        {
            ushort first = capability.IsRange != 0 ? capability.UsageMinimum : capability.Usage;
            ushort last = capability.IsRange != 0 ? capability.UsageMaximum : capability.Usage;
            uint count = Math.Min((uint)(last - first + 1), MaximumButtons);
            var usages = new ushort[count];
            int status = NativeMethods.HidP_GetUsages(
                HidpInput,
                capability.UsagePage,
                capability.LinkCollection,
                usages,
                ref count,
                preparsedData,
                report,
                (uint)report.Length);
            if (status != HidpStatusSuccess)
            {
                continue;
            }

            for (int index = 0; index < count; index++)
            {
                if (pressed.Count < MaximumButtons)
                {
                    pressed.Add(usages[index]);
                }
            }
        }

        return new HidInputReport(sequence, sampledAt, values, pressed.Order().ToArray());
    }

    private static int DecodeValue(uint raw, NativeMethods.HidpValueCaps capability)
    {
        if (capability.LogicalMinimum >= 0 || capability.BitSize == 0 || capability.BitSize >= 32)
        {
            return unchecked((int)raw);
        }

        int shift = 32 - capability.BitSize;
        return unchecked((int)(raw << shift)) >> shift;
    }

    private sealed record Descriptor(
        NativeMethods.HidpValueCaps[] Values,
        NativeMethods.HidpButtonCaps[] Buttons);
}
