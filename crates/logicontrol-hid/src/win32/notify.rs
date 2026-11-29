// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::{HidDeviceChange, HidError, HidNotificationSource};
use crate::error::hid_error_from_win32;
use crate::guard::check_hardware_access;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::Sender;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_MapCrToWin32Err, CM_NOTIFY_ACTION, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_0_0, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification,
    CM_Unregister_Notification, CR_SUCCESS, HCMNOTIFICATION,
};
use windows::Win32::Devices::HumanInterfaceDevice::HidD_GetHidGuid;

/// `ERROR_NOT_SUPPORTED`, the fallback when a CONFIGRET has no Win32 equivalent.
const ERROR_NOT_SUPPORTED: u32 = 50;

/// Reports HID interface arrivals and removals through
/// `CM_Register_Notification` (port of `WindowsHidNotificationSource`).
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32HidNotificationSource;

impl Win32HidNotificationSource {
    /// Creates the source. Nothing is registered until [`HidNotificationSource::subscribe`].
    pub fn new() -> Self {
        Self
    }
}

/// Heap state the callback reads through its context pointer.
struct CallbackContext {
    sender: Sender<HidDeviceChange>,
}

/// Runs on a system thread-pool thread. It only queues `RescanRequired` on an
/// unbounded channel (never blocks) and never lets a panic cross the FFI boundary.
unsafe extern "system" fn on_device_change(
    _notification: HCMNOTIFICATION,
    context: *const c_void,
    _action: CM_NOTIFY_ACTION,
    _event_data: *const CM_NOTIFY_EVENT_DATA,
    _event_data_size: u32,
) -> u32 {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if context.is_null() {
            return;
        }
        // SAFETY: `context` is the `CallbackContext` registered in `subscribe`;
        // it is freed only after CM_Unregister_Notification has returned,
        // which waits for running callbacks to finish.
        let context = unsafe { &*context.cast::<CallbackContext>() };
        let _ = context.sender.send(HidDeviceChange::RescanRequired);
    }));
    0 // ERROR_SUCCESS
}

/// Unregisters the notification and frees the callback context on drop.
struct Registration {
    handle: HCMNOTIFICATION,
    context: *mut CallbackContext,
}

// SAFETY: the registration handle may be unregistered from any thread, and the
// context pointer is owned exclusively by this guard.
unsafe impl Send for Registration {}

/// Unregistration is checked by hand rather than through the `windows`
/// crate's `Owned<HCMNOTIFICATION>`, whose `Free` discards the result: the
/// result decides whether freeing the callback context is safe.
impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: `handle` came from a successful CM_Register_Notification and
        // is unregistered exactly once. This guard is never dropped on the
        // callback thread (the callback only sends on a channel), so the call
        // cannot deadlock: CM_Unregister_Notification waits for callbacks
        // that are already running to return.
        let result = unsafe { CM_Unregister_Notification(self.handle) };
        if result != CR_SUCCESS {
            // Still registered (or unknown): a callback may still read the
            // context, so it is leaked deliberately instead of freed.
            return;
        }
        // SAFETY: `context` came from Box::into_raw in `subscribe`; no callback
        // can run after a successful unregistration, so this is the last reference.
        drop(unsafe { Box::from_raw(self.context) });
    }
}

impl HidNotificationSource for Win32HidNotificationSource {
    fn subscribe(&self, sender: Sender<HidDeviceChange>) -> Result<Box<dyn Send>, HidError> {
        check_hardware_access()?;
        let context = Box::into_raw(Box::new(CallbackContext { sender }));

        // SAFETY: HidD_GetHidGuid has no preconditions.
        let hid_guid = unsafe { HidD_GetHidGuid() };
        // Start from an all-zero filter (including the whole 400-byte union),
        // then write only the device-interface member.
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: std::mem::size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            ..CM_NOTIFY_FILTER::default()
        };
        filter.u.DeviceInterface = CM_NOTIFY_FILTER_0_0 {
            ClassGuid: hid_guid,
        };

        let mut handle = HCMNOTIFICATION(std::ptr::null_mut());
        // SAFETY: `filter` is fully initialised with its real size; `context`
        // stays valid until the returned guard unregisters; the callback is a
        // plain `extern "system"` function with the documented signature.
        let result = unsafe {
            CM_Register_Notification(
                &filter,
                Some(context.cast_const().cast()),
                Some(on_device_change),
                &mut handle,
            )
        };
        if result != CR_SUCCESS {
            // SAFETY: registration failed, so no callback holds `context`.
            drop(unsafe { Box::from_raw(context) });
            // SAFETY: CM_MapCrToWin32Err is a pure mapping function.
            let code = unsafe { CM_MapCrToWin32Err(result, ERROR_NOT_SUPPORTED) };
            return Err(hid_error_from_win32(code));
        }
        Ok(Box::new(Registration { handle, context }))
    }
}
