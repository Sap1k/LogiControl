// SPDX-License-Identifier: GPL-3.0-or-later

using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;

namespace LogiControl.UI;

/// <summary>Owns a Windows notification-area icon and restores it after Explorer restarts.</summary>
public sealed class TrayIconService : IDisposable
{
    private const uint CallbackMessage = 0x8001;
    private const uint IconFlags = 1 | 2 | 4 | 0x20 | 0x80; // MESSAGE, ICON, TIP, GUID, SHOWTIP
    private static readonly Guid IconId = new("2313a758-d519-47f2-8027-dd0f386d923f");
    private readonly HwndSource source;
    private readonly System.Drawing.Icon icon;
    private readonly uint taskbarCreated;
    private NotifyIconData data;
    private bool disposed;

    public TrayIconService(Window window, Guid? iconId = null)
    {
        nint handle = new WindowInteropHelper(window).EnsureHandle();
        source = HwndSource.FromHwnd(handle) ?? throw new InvalidOperationException("The tray window is unavailable.");
        using Stream stream = System.Windows.Application.GetResourceStream(
            new Uri("pack://application:,,,/LogiControl.UI;component/Assets/LogiControl.ico")).Stream;
        icon = new System.Drawing.Icon(stream, 32, 32);
        taskbarCreated = RegisterWindowMessage("TaskbarCreated");
        data = new NotifyIconData
        {
            Size = (uint)Marshal.SizeOf<NotifyIconData>(), Window = handle, Id = 1,
            Flags = IconFlags, Callback = CallbackMessage, Icon = icon.Handle, Guid = iconId ?? IconId,
            Tip = "LogiControl: starting broker", Info = string.Empty, InfoTitle = string.Empty,
        };
        source.AddHook(WindowProc);
        if (!Register())
        {
            Dispose();
            throw new Win32Exception("Windows could not add the LogiControl tray icon. You can still use the window to stop the broker and exit.");
        }
    }

    public event EventHandler? OpenRequested;
    public event EventHandler? MenuRequested;
    public event EventHandler? RegistrationFailed;
    public bool IsRegistered { get; private set; }

    public void SetStatus(string status)
    {
        string text = $"LogiControl: {status}";
        data.Tip = text[..Math.Min(text.Length, 127)];
        data.Flags = IconFlags;
        if (!disposed && !ShellNotifyIcon(1, ref data))
        {
            if (!Register()) RegistrationFailed?.Invoke(this, EventArgs.Empty);
        }
    }

    public void ShowProblem(string message)
    {
        if (disposed) return;
        data.Flags = IconFlags | 0x10;
        data.InfoTitle = "LogiControl needs attention";
        data.Info = message[..Math.Min(message.Length, 255)];
        data.InfoFlags = 2; // NIIF_WARNING
        ShellNotifyIcon(1, ref data);
        data.Flags = IconFlags;
        data.Info = string.Empty;
    }

    /// <summary>Checks registration without requiring the icon to be pinned outside overflow.</summary>
    public bool TryGetBounds(out Int32Rect bounds)
    {
        var identifier = new NotifyIconIdentifier
        {
            Size = (uint)Marshal.SizeOf<NotifyIconIdentifier>(), Window = data.Window, Id = data.Id, Guid = data.Guid,
        };
        int result = ShellNotifyIconGetRect(ref identifier, out NativeRect rect);
        bounds = result == 0 ? new Int32Rect(rect.Left, rect.Top, Math.Max(0, rect.Right - rect.Left), Math.Max(0, rect.Bottom - rect.Top)) : default;
        return result == 0;
    }

    private bool Register()
    {
        if (disposed) return false;
        data.Flags = IconFlags;
        IsRegistered = ShellNotifyIcon(0, ref data);
        if (IsRegistered)
        {
            data.Version = 4;
            ShellNotifyIcon(4, ref data);
        }
        return IsRegistered;
    }

    private nint WindowProc(nint hwnd, int message, nint wParam, nint lParam, ref bool handled)
    {
        if ((uint)message == taskbarCreated)
        {
            if (!Register()) RegistrationFailed?.Invoke(this, EventArgs.Empty);
        }
        else if ((uint)message == CallbackMessage)
        {
            uint notification = (uint)(lParam.ToInt64() & 0xffff);
            if (notification is 0x400 or 0x401 or 0x405) // NIN_SELECT, KEYSELECT, BALLOONUSERCLICK
                OpenRequested?.Invoke(this, EventArgs.Empty);
            else if (notification == 0x7b) // WM_CONTEXTMENU
            {
                SetForegroundWindow(hwnd);
                MenuRequested?.Invoke(this, EventArgs.Empty);
            }
            handled = true;
        }
        return 0;
    }

    public void Dispose()
    {
        if (disposed) return;
        ShellNotifyIcon(2, ref data);
        source.RemoveHook(WindowProc);
        icon.Dispose();
        IsRegistered = false;
        disposed = true;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct NotifyIconData
    {
        public uint Size;
        public nint Window;
        public uint Id, Flags, Callback;
        public nint Icon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Tip;
        public uint State, StateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string Info;
        public uint Version;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string InfoTitle;
        public uint InfoFlags;
        public Guid Guid;
        public nint BalloonIcon;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct NotifyIconIdentifier { public uint Size; public nint Window; public uint Id; public Guid Guid; }
    [StructLayout(LayoutKind.Sequential)]
    private struct NativeRect { public int Left, Top, Right, Bottom; }

    [DllImport("shell32.dll", EntryPoint = "Shell_NotifyIconW", CharSet = CharSet.Unicode)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool ShellNotifyIcon(uint message, ref NotifyIconData data);
    [DllImport("shell32.dll", EntryPoint = "Shell_NotifyIconGetRect")]
    private static extern int ShellNotifyIconGetRect(ref NotifyIconIdentifier identifier, out NativeRect rect);
    [DllImport("user32.dll", EntryPoint = "RegisterWindowMessageW", CharSet = CharSet.Unicode)]
    private static extern uint RegisterWindowMessage(string message);
    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetForegroundWindow(nint window);
}
