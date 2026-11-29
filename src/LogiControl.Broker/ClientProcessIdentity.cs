// SPDX-License-Identifier: GPL-3.0-or-later

using System.ComponentModel;
using System.Diagnostics;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace LogiControl.Broker;

internal static partial class ClientProcessIdentity
{
    private const uint QueryLimitedInformation = 0x1000;

    public static string? TryGetExecutablePath(NamedPipeServerStream pipe)
    {
        try
        {
            if (!GetNamedPipeClientProcessId(pipe.SafePipeHandle, out uint processId) || processId == 0)
            {
                return null;
            }

            using SafeProcessHandle process = OpenProcess(QueryLimitedInformation, false, processId);
            if (process.IsInvalid)
            {
                return null;
            }

            uint capacity = 1024;
            var path = new StringBuilder((int)capacity);
            return QueryFullProcessImageName(process, 0, path, ref capacity)
                ? BrokerProfileStore.NormalizeExecutablePath(path.ToString())
                : null;
        }
        catch (Exception exception) when (exception is Win32Exception or ArgumentException or IOException)
        {
            return null;
        }
    }

    [LibraryImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool GetNamedPipeClientProcessId(SafePipeHandle pipe, out uint clientProcessId);

    [LibraryImport("kernel32.dll", SetLastError = true)]
    private static partial SafeProcessHandle OpenProcess(uint desiredAccess, [MarshalAs(UnmanagedType.Bool)] bool inherit, uint processId);

    [DllImport("kernel32.dll", EntryPoint = "QueryFullProcessImageNameW", SetLastError = true,
        CharSet = CharSet.Unicode)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool QueryFullProcessImageName(
        SafeProcessHandle process,
        uint flags,
        StringBuilder executableName,
        ref uint size);
}
