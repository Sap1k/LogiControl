// SPDX-License-Identifier: GPL-3.0-or-later

//! The pipe security descriptor (owner = current user, protected DACL granting
//! only that user) and read-back of a pipe's actual security.

use crate::sid::UserSid;
use crate::win::{LocalMemory, io_error, io_from_code, wide};
use std::io;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PRESENT, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
};
use windows::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows::core::PCWSTR;

/// The SDDL string for a pipe owned by `sid` that only `sid` may open:
/// `O:{sid}D:P(A;;GA;;;{sid})`.
pub(crate) fn pipe_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})")
}

/// An owned self-relative security descriptor built from [`pipe_sddl`].
pub(crate) struct PipeSecurity {
    descriptor: LocalMemory,
}

impl PipeSecurity {
    /// The descriptor for pipes owned by and restricted to `user`.
    pub(crate) fn for_user(user: &UserSid) -> io::Result<Self> {
        let sddl = wide(&pipe_sddl(&user.to_string_sid()?));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated; on success `descriptor` receives a
        // LocalAlloc allocation that the LocalMemory below frees.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|e| io_error(&e))?;
        // SAFETY: allocated by the call above with LocalAlloc and owned here only.
        let descriptor = unsafe { LocalMemory::from_raw(descriptor.0) };
        Ok(Self { descriptor })
    }

    /// Non-inheritable attributes pointing at the descriptor. Valid while `self` lives.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.as_ptr(),
            bInheritHandle: false.into(),
        }
    }
}

/// One ACE of a DACL as read back from the kernel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AceReport {
    /// `ACE_HEADER::AceType` (0 = access allowed, 1 = access denied).
    pub ace_type: u8,
    /// `ACE_HEADER::AceFlags`.
    pub flags: u8,
    /// Access mask. The kernel maps generic rights to specific ones when the
    /// descriptor is applied, so `GENERIC_ALL` reads back as `FILE_ALL_ACCESS`.
    pub mask: u32,
    /// Trustee, for access-allowed and access-denied ACEs.
    pub sid: Option<UserSid>,
}

/// The owner and DACL of a kernel object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityReport {
    pub owner: UserSid,
    /// `SE_DACL_PRESENT`; when false every principal has full access.
    pub dacl_present: bool,
    /// `SE_DACL_PROTECTED`: no inherited ACEs.
    pub dacl_protected: bool,
    /// Every ACE in DACL order (empty when there is no DACL).
    pub aces: Vec<AceReport>,
}

/// The owner SID of a kernel object handle (needs `READ_CONTROL`).
pub(crate) fn owner_of(handle: HANDLE) -> io::Result<UserSid> {
    let (descriptor, owner, _) = query(handle, OWNER_SECURITY_INFORMATION)?;
    // SAFETY: `owner` points into `descriptor`, which is alive here.
    let sid = unsafe { UserSid::from_psid(owner) };
    drop(descriptor);
    sid
}

/// Reads back the owner, DACL control bits and ACEs of `handle`.
pub(crate) fn inspect(handle: HANDLE) -> io::Result<SecurityReport> {
    let (descriptor, owner, dacl) = query(
        handle,
        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
    )?;
    // SAFETY: `owner` points into `descriptor`, alive for this function.
    let owner = unsafe { UserSid::from_psid(owner) }?;
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `descriptor` is a valid security descriptor returned by GetSecurityInfo.
    unsafe {
        GetSecurityDescriptorControl(
            PSECURITY_DESCRIPTOR(descriptor.as_ptr()),
            &mut control,
            &mut revision,
        )
    }
    .map_err(|e| io_error(&e))?;
    let mut aces = Vec::new();
    if !dacl.is_null() {
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` points into `descriptor`; `info` is a writable
        // ACL_SIZE_INFORMATION of the size passed.
        unsafe {
            GetAclInformation(
                dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        }
        .map_err(|e| io_error(&e))?;
        for index in 0..info.AceCount.min(1024) {
            let mut ace = std::ptr::null_mut();
            // SAFETY: `index` is below the ACE count of a valid ACL.
            unsafe { GetAce(dacl, index, &mut ace) }.map_err(|e| io_error(&e))?;
            // SAFETY: GetAce returned a pointer to an ACE inside the ACL, which
            // starts with an ACE_HEADER.
            let header = unsafe { std::ptr::read_unaligned(ace.cast::<ACE_HEADER>()) };
            let ace_type = u32::from(header.AceType);
            let (mask, sid) = if ace_type == ACCESS_ALLOWED_ACE_TYPE
                || ace_type == ACCESS_DENIED_ACE_TYPE
            {
                // SAFETY: allowed and denied ACEs share the ACCESS_ALLOWED_ACE layout;
                // the SID starts at `SidStart` and lies within the ACE.
                let body = unsafe { std::ptr::read_unaligned(ace.cast::<ACCESS_ALLOWED_ACE>()) };
                // SAFETY: `SidStart` is inside the ACE, so the offset stays in bounds.
                let sid_ptr = unsafe {
                    ace.cast::<u8>()
                        .add(std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart))
                };
                // SAFETY: `sid_ptr` points at the ACE's SID inside the live descriptor.
                let sid = unsafe { UserSid::from_psid(PSID(sid_ptr.cast())) }.ok();
                (body.Mask, sid)
            } else {
                (0, None)
            };
            aces.push(AceReport {
                ace_type: header.AceType,
                flags: header.AceFlags,
                mask,
                sid,
            });
        }
    }
    drop(descriptor);
    Ok(SecurityReport {
        owner,
        dacl_present: control & SE_DACL_PRESENT.0 != 0,
        dacl_protected: control & SE_DACL_PROTECTED.0 != 0,
        aces,
    })
}

fn query(
    handle: HANDLE,
    what: OBJECT_SECURITY_INFORMATION,
) -> io::Result<(LocalMemory, PSID, *mut ACL)> {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let want_dacl = what.0 & DACL_SECURITY_INFORMATION.0 != 0;
    // SAFETY: all out-pointers are valid locals; on success `descriptor` is a
    // LocalAlloc allocation (freed by the LocalMemory) that `owner` and `dacl` point into.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            what,
            Some(&mut owner),
            None,
            if want_dacl { Some(&mut dacl) } else { None },
            None,
            Some(&mut descriptor),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io_from_code(status.0));
    }
    // SAFETY: allocated by GetSecurityInfo with LocalAlloc.
    let descriptor = unsafe { LocalMemory::from_raw(descriptor.0) };
    Ok((descriptor, owner, dacl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_grants_only_the_owner() {
        assert_eq!(
            pipe_sddl("S-1-5-21-1"),
            "O:S-1-5-21-1D:P(A;;GA;;;S-1-5-21-1)"
        );
        let user = UserSid::current().unwrap();
        let security = PipeSecurity::for_user(&user).unwrap();
        let attributes = security.attributes();
        assert!(!attributes.lpSecurityDescriptor.is_null());
        assert!(!attributes.bInheritHandle.as_bool());
    }
}
