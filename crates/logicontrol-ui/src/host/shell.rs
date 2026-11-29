// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows shell pieces: single instance, clipboard, links, high contrast,
//! icons (application icon at the right DPI, executable icons off the UI
//! thread) and the parts of the notification-area icon that Slint's
//! `SystemTrayIcon` does not cover (registration check, balloon message).

use std::ffi::c_void;
use std::path::Path;
use std::sync::mpsc;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::{BOOL, HSTRING, PCWSTR};

use crate::icons::{ICON_SIZE, IconPixels};

// ============================================================================
// Single instance
// ============================================================================

/// The kernel object names of one UI instance: per user (SID) and per IPC
/// instance, in the session namespace.
pub fn instance_names(user_sid: &str, instance: Option<&str>) -> (String, String) {
    let suffix = instance.map(|i| format!(".{i}")).unwrap_or_default();
    (
        format!(r"Local\LogiControl.UI.{user_sid}{suffix}"),
        format!(r"Local\LogiControl.UI.{user_sid}{suffix}.Activate"),
    )
}

/// Ownership of the per-user single-instance mutex and the activation event
/// a second launch signals.
pub struct SingleInstance {
    mutex: HANDLE,
    event: HANDLE,
}

// SAFETY: kernel handles may be used and closed from any thread.
unsafe impl Send for SingleInstance {}

/// Result of [`SingleInstance::acquire`].
pub enum Acquire {
    First(SingleInstance),
    /// Another instance owns the mutex; it was asked to show its window.
    Signalled,
}

impl SingleInstance {
    /// Becomes the instance, or signals the running one to activate.
    pub fn acquire(mutex_name: &str, event_name: &str) -> std::io::Result<Acquire> {
        use windows::Win32::System::Threading::{
            CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent,
        };
        use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
        let mutex_name = HSTRING::from(mutex_name);
        let event_name = HSTRING::from(event_name);
        // SAFETY: valid names; handles are closed by Drop or right here.
        unsafe {
            let mutex = CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr()))
                .map_err(|e| std::io::Error::other(e.message()))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(mutex);
                // The launch the user just made may give the foreground away.
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                if let Ok(event) =
                    OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr()))
                {
                    let _ = SetEvent(event);
                    let _ = CloseHandle(event);
                }
                return Ok(Acquire::Signalled);
            }
            let event = match CreateEventW(None, false, false, PCWSTR(event_name.as_ptr())) {
                Ok(event) => event,
                Err(error) => {
                    let _ = CloseHandle(mutex);
                    return Err(std::io::Error::other(error.message()));
                }
            };
            Ok(Acquire::First(Self { mutex, event }))
        }
    }

    /// Calls `activate` (on a background thread) whenever a second launch
    /// signals. The thread lives as long as the process.
    pub fn watch(&self, activate: impl Fn() + Send + 'static) -> std::io::Result<()> {
        use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{GetCurrentProcess, INFINITE, WaitForSingleObject};
        let mut event = HANDLE::default();
        // SAFETY: duplicates our own event handle for the watcher thread,
        // which owns (and never closes before exit) the duplicate.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.event,
                GetCurrentProcess(),
                &mut event,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
            .map_err(|e| std::io::Error::other(e.message()))?;
        }
        let event = event.0 as isize;
        std::thread::Builder::new()
            .name("logicontrol-ui-activate".into())
            .spawn(move || {
                let event = HANDLE(event as *mut c_void);
                // SAFETY: `event` is the duplicate owned by this thread.
                while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
                    activate();
                }
            })?;
        Ok(())
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: both handles were created by `acquire` and are closed once.
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.mutex);
        }
    }
}

// ============================================================================
// Clipboard, links, high contrast
// ============================================================================

/// Puts `text` on the clipboard.
pub fn copy_text(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(text.to_owned()))
        .map_err(|e| e.to_string())
}

/// URLs the app itself defines; nothing else is ever opened.
pub fn allowed_url(url: &str) -> bool {
    const ALLOWED: [&str; 3] = [
        crate::strings::PROJECT_URL,
        crate::strings::ISSUES_URL,
        crate::strings::GPL_URL,
    ];
    (url.starts_with("https://") || url.starts_with("http://")) && ALLOWED.contains(&url)
}

/// Opens an allowed URL in the default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    if !allowed_url(url) {
        return Err(format!("not an address LogiControl opens: {url}"));
    }
    let target = HSTRING::from(url);
    // SAFETY: valid NUL-terminated strings; the result is only compared.
    let result = unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("open"),
            PCWSTR(target.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecute returned {}", result.0 as isize))
    }
}

/// Whether Windows high contrast is on (`SPI_GETHIGHCONTRAST`).
pub fn high_contrast() -> bool {
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut info = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a properly sized HIGHCONTRASTW.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some(&mut info as *mut _ as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && info.dwFlags.contains(HCF_HIGHCONTRASTON)
}

// ============================================================================
// Icons
// ============================================================================

/// The small-icon edge length for the system DPI (16 px at 100 %).
pub fn small_icon_size() -> u32 {
    use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
    use windows::Win32::UI::WindowsAndMessaging::SM_CXSMICON;
    // SAFETY: plain queries without pointers.
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) };
    u32::try_from(size).ok().filter(|s| *s > 0).unwrap_or(16)
}

/// The application icon (resource 1 of this executable) at `size` pixels,
/// scaled down from the best image in the icon file. `None` in test
/// executables, which carry no resources.
pub fn app_icon(size: u32) -> Option<IconPixels> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::LoadIconWithScaleDown;
    let edge = i32::try_from(size).ok()?;
    // SAFETY: resource ID 1 given as MAKEINTRESOURCE; the icon is destroyed
    // after conversion.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let icon = LoadIconWithScaleDown(
            Some(module.into()),
            PCWSTR(std::ptr::without_provenance(1)),
            edge,
            edge,
        )
        .ok()?;
        let pixels = hicon_to_pixels(icon);
        let _ = DestroyIcon(icon);
        pixels
    }
}

/// The icon Explorer shows for `path`, 32 px. Network paths are skipped
/// (never wait on a server for a list icon). Call off the UI thread.
pub fn executable_icon(path: &str) -> Option<IconPixels> {
    use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, GetDriveTypeW};
    use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
    const DRIVE_REMOTE: u32 = 4;
    if path.starts_with(r"\\") || path.starts_with("//") {
        return None;
    }
    let root: String = path.chars().take(3).collect();
    if root.len() == 3 && root.ends_with(":\\") {
        let root = HSTRING::from(root);
        // SAFETY: valid NUL-terminated root path.
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_REMOTE {
            return None;
        }
    }
    if !Path::new(path).is_file() {
        return None;
    }
    let wide = HSTRING::from(path);
    let mut info = SHFILEINFOW::default();
    // SAFETY: valid path and a properly sized SHFILEINFOW; the returned icon
    // is destroyed after conversion.
    unsafe {
        let ok = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        if ok == 0 || info.hIcon.is_invalid() {
            return None;
        }
        let pixels = hicon_to_pixels(info.hIcon);
        let _ = DestroyIcon(info.hIcon);
        pixels
    }
}

/// Reads a bitmap as top-down 32-bit BGRA.
///
/// # Safety
/// `bitmap` must be a valid bitmap handle.
unsafe fn bitmap_bgra(bitmap: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    let mut info = BITMAP::default();
    // SAFETY: caller guarantees `bitmap`; `info` is a BITMAP.
    unsafe {
        if GetObjectW(
            bitmap.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut info as *mut _ as *mut c_void),
        ) == 0
        {
            return None;
        }
    }
    let (width, height) = (info.bmWidth, info.bmHeight);
    if width <= 0 || height <= 0 || width > 1024 || height > 2048 {
        return None;
    }
    let mut header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    // SAFETY: the buffer holds width * height 32-bit pixels as requested.
    let lines = unsafe {
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut header,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        lines
    };
    (lines == height).then_some((width as u32, height as u32, pixels))
}

/// Converts an icon to straight RGBA (colour icons only).
///
/// # Safety
/// `icon` must be a valid icon handle.
unsafe fn hicon_to_pixels(icon: HICON) -> Option<IconPixels> {
    let mut info = ICONINFO::default();
    // SAFETY: caller guarantees `icon`; the bitmaps GetIconInfo creates are
    // deleted before returning.
    unsafe {
        GetIconInfo(icon, &mut info).ok()?;
        let color = (!info.hbmColor.is_invalid())
            .then(|| bitmap_bgra(info.hbmColor))
            .flatten();
        let mask = (!info.hbmMask.is_invalid())
            .then(|| bitmap_bgra(info.hbmMask))
            .flatten();
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }
        let (width, height, mut bgra) = color?;
        let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.swap(0, 2);
            if !has_alpha {
                // No alpha channel: the AND mask says what is transparent.
                let transparent = mask
                    .as_ref()
                    .filter(|(w, h, _)| *w == width && *h >= height)
                    .is_some_and(|(_, _, m)| m[i * 4] != 0);
                px[3] = if transparent { 0 } else { 255 };
            }
        }
        Some(IconPixels {
            width,
            height,
            rgba: bgra,
        })
    }
}

/// Extracts executable icons on one background thread, in request order.
pub struct IconWorker {
    sender: mpsc::Sender<String>,
}

impl IconWorker {
    pub fn spawn() -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::channel::<String>();
        std::thread::Builder::new()
            .name("logicontrol-ui-icons".into())
            .spawn(move || {
                use windows::Win32::System::Com::{
                    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
                };
                // SAFETY: COM for this thread only (SHGetFileInfo needs it).
                let _ = unsafe {
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                };
                while let Ok(path) = receiver.recv() {
                    let pixels = executable_icon(&path)
                        .filter(|p| p.width <= ICON_SIZE * 4 && p.height <= ICON_SIZE * 4);
                    crate::app::deliver_icon(path, pixels);
                }
            })?;
        Ok(Self { sender })
    }
}

impl crate::app::IconSource for IconWorker {
    fn request(&self, path: String) {
        let _ = self.sender.send(path);
    }
}

// ============================================================================
// Notification-area icon: what Slint's SystemTrayIcon does not offer
// ============================================================================

/// Window class of the hidden window Slint 1.19 creates for its tray icon,
/// and the icon ID it registers (`i-slint-core` `system_tray/windows.rs`).
/// Slint offers no API for a balloon message or for checking that the icon
/// was really added, so those two use this window directly. If a later
/// Slint renames the class, the lookup fails safely: no balloon, and the
/// window minimises instead of hiding.
const SLINT_TRAY_CLASS: &str = "SlintSystemTrayWindow";
const SLINT_TRAY_UID: u32 = 1;

/// The hidden tray window of this (UI) thread, if Slint created one.
pub fn tray_window() -> Option<HWND> {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, GetClassNameW};

    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        let mut name = [0u16; 64];
        // SAFETY: `name` is a writable buffer; `data` points at the
        // Option<HWND> below for the duration of the enumeration.
        unsafe {
            let len = GetClassNameW(hwnd, &mut name);
            let class = String::from_utf16_lossy(&name[..len.max(0) as usize]);
            if class == SLINT_TRAY_CLASS {
                *(data.0 as *mut Option<HWND>) = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut found: Option<HWND> = None;
    // SAFETY: the callback only runs during this call.
    unsafe {
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(visit),
            LPARAM(&mut found as *mut Option<HWND> as isize),
        );
    }
    found
}

/// Whether the notification-area icon is registered with the shell (also
/// when it sits in the overflow area).
pub fn tray_registered() -> bool {
    use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
    let Some(hwnd) = tray_window() else {
        return false;
    };
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: SLINT_TRAY_UID,
        ..Default::default()
    };
    // SAFETY: valid identifier; the rectangle is only written.
    unsafe { Shell_NotifyIconGetRect(&id).is_ok() }
}

/// Shows a balloon message from the notification-area icon.
pub fn notify(title: &str, text: &str) -> bool {
    use windows::Win32::UI::Shell::{
        NIF_INFO, NIIF_WARNING, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    let Some(hwnd) = tray_window() else {
        return false;
    };
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: SLINT_TRAY_UID,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_WARNING,
        ..Default::default()
    };
    copy_wide(&mut data.szInfoTitle, title);
    copy_wide(&mut data.szInfo, text);
    // SAFETY: fully initialised structure for our own icon.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() }
}

fn copy_wide(target: &mut [u16], text: &str) {
    let max = target.len().saturating_sub(1);
    for (slot, unit) in target.iter_mut().zip(text.encode_utf16().take(max)) {
        *slot = unit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apps_own_links_open() {
        assert!(allowed_url(crate::strings::PROJECT_URL));
        assert!(allowed_url(crate::strings::ISSUES_URL));
        assert!(!allowed_url("https://example.com/"));
        assert!(!allowed_url("file:///C:/Windows/System32/cmd.exe"));
        assert!(!allowed_url("calc.exe"));
    }

    #[test]
    fn instance_names_are_per_user_and_instance() {
        let (m, e) = instance_names("S-1-5-21-1", None);
        assert_eq!(m, r"Local\LogiControl.UI.S-1-5-21-1");
        assert_eq!(e, r"Local\LogiControl.UI.S-1-5-21-1.Activate");
        let (m2, _) = instance_names("S-1-5-21-1", Some("t1"));
        assert_ne!(m, m2);
    }

    #[test]
    fn second_acquire_signals_the_first() {
        let unique = format!("test-{}", uuid::Uuid::new_v4());
        let (m, e) = instance_names("S-TEST", Some(&unique));
        let Acquire::First(first) = SingleInstance::acquire(&m, &e).unwrap() else {
            panic!("first acquire must win");
        };
        let (tx, rx) = mpsc::channel();
        first
            .watch(move || {
                let _ = tx.send(());
            })
            .unwrap();
        assert!(matches!(
            SingleInstance::acquire(&m, &e).unwrap(),
            Acquire::Signalled
        ));
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok());
        drop(first);
        assert!(matches!(
            SingleInstance::acquire(&m, &e).unwrap(),
            Acquire::First(_)
        ));
    }

    #[test]
    fn wide_copy_truncates_and_terminates() {
        let mut buffer = [1u16; 4];
        copy_wide(&mut buffer, "abcdef");
        assert_eq!(
            buffer[3], 1,
            "last slot untouched (zeroed by Default in real use)"
        );
        assert_eq!(&buffer[..3], &[97, 98, 99]);
    }
}
