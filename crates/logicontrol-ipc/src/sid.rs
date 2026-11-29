// SPDX-License-Identifier: GPL-3.0-or-later

//! Owned security identifiers and the current user's SID.

use crate::win::{LocalMemory, RawHandleExt, io_error, own, wide};
use std::fmt;
use std::io;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows::Win32::Security::{
    CopySid, EqualSid, GetLengthSid, GetTokenInformation, IsValidSid, PSID, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

/// Upper bound on a SID's size in bytes (`SECURITY_MAX_SID_SIZE`).
const MAX_SID_BYTES: usize = 68;

/// An owned, valid binary SID.
///
/// Stored in `u32` words so the buffer has the 4-byte alignment `SID` requires.
#[derive(Clone)]
pub struct UserSid {
    words: Vec<u32>,
    len: usize,
}

impl UserSid {
    /// The user SID of the current process token (not of a thread impersonation token).
    pub fn current() -> io::Result<Self> {
        let mut token = HANDLE::default();
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing;
        // `token` receives a new handle that the OwnedHandle below closes.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|e| io_error(&e))?;
        // SAFETY: OpenProcessToken returned a new token handle that we own.
        let token = unsafe { own(token) }
            .ok_or_else(|| io::Error::other("OpenProcessToken returned an invalid handle"))?;

        let mut needed = 0u32;
        // SAFETY: a size query with no buffer; only `needed` is written.
        let probe = unsafe { GetTokenInformation(token.raw(), TokenUser, None, 0, &mut needed) };
        if let Err(error) = probe
            && crate::win::win32_code(&error) != ERROR_INSUFFICIENT_BUFFER.0
        {
            return Err(io_error(&error));
        }
        let needed_bytes = needed as usize;
        if needed_bytes < std::mem::size_of::<TOKEN_USER>() || needed_bytes > 4096 {
            return Err(io::Error::other("unexpected TOKEN_USER size"));
        }
        // usize words give pointer alignment for the TOKEN_USER header.
        let mut buffer = vec![0usize; needed_bytes.div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: `buffer` is at least `needed` bytes, writable and pointer-aligned.
        unsafe {
            GetTokenInformation(
                token.raw(),
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .map_err(|e| io_error(&e))?;
        // SAFETY: GetTokenInformation filled the buffer with a TOKEN_USER whose
        // SID pointer points into the same buffer, which outlives this read.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `sid` is valid while `buffer` lives; `from_psid` copies it.
        unsafe { Self::from_psid(sid) }
    }

    /// Copies a SID from a raw pointer.
    ///
    /// # Safety
    /// `sid` must be null or point to readable memory holding a SID (it is
    /// validated with `IsValidSid` before its length is trusted).
    pub(crate) unsafe fn from_psid(sid: PSID) -> io::Result<Self> {
        if sid.is_invalid() {
            return Err(io::Error::other("null SID"));
        }
        // SAFETY: the caller guarantees `sid` points to SID memory.
        if !unsafe { IsValidSid(sid) }.as_bool() {
            return Err(io::Error::other("invalid SID"));
        }
        // SAFETY: the SID was validated above.
        let len = unsafe { GetLengthSid(sid) } as usize;
        if len == 0 || len > MAX_SID_BYTES {
            return Err(io::Error::other("SID length out of range"));
        }
        let mut words = vec![0u32; len.div_ceil(4)];
        // SAFETY: the destination holds at least `len` bytes; the source is valid.
        unsafe { CopySid(len as u32, PSID(words.as_mut_ptr().cast()), sid) }
            .map_err(|e| io_error(&e))?;
        Ok(Self { words, len })
    }

    /// Parses a string SID such as `S-1-1-0`.
    pub fn parse(text: &str) -> io::Result<Self> {
        let text = wide(text);
        let mut sid = PSID::default();
        // SAFETY: `text` is NUL-terminated; on success `sid` is a LocalAlloc
        // allocation that the LocalMemory frees.
        unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut sid) }
            .map_err(|e| io_error(&e))?;
        // SAFETY: `sid.0` was allocated by ConvertStringSidToSidW with LocalAlloc.
        let owner = unsafe { LocalMemory::from_raw(sid.0) };
        // SAFETY: `sid` points to the SID owned by `owner`, alive for this call.
        let copy = unsafe { Self::from_psid(PSID(owner.as_ptr())) };
        drop(owner);
        copy
    }

    /// A pointer for Win32 calls; valid while `self` lives and is not mutated.
    pub(crate) fn as_psid(&self) -> PSID {
        PSID(self.words.as_ptr().cast_mut().cast())
    }

    /// The binary SID.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `words` holds at least `len` initialised bytes; u8 has no
        // alignment requirement.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.len) }
    }

    /// The string form (`S-1-5-21-...`).
    pub fn to_string_sid(&self) -> io::Result<String> {
        let mut text = PWSTR::null();
        // SAFETY: `self` holds a valid SID; on success `text` is a LocalAlloc
        // string freed by the LocalMemory.
        unsafe { ConvertSidToStringSidW(self.as_psid(), &mut text) }.map_err(|e| io_error(&e))?;
        // SAFETY: allocated by ConvertSidToStringSidW with LocalAlloc.
        let owner = unsafe { LocalMemory::from_raw(text.0.cast()) };
        // SAFETY: `text` is a NUL-terminated UTF-16 string owned by `owner`.
        let result = unsafe { text.to_string() }
            .map_err(|_| io::Error::other("SID string is not valid UTF-16"));
        drop(owner);
        result
    }

    /// Whether two SIDs are equal (`EqualSid`).
    pub fn same_as(&self, other: &UserSid) -> bool {
        // SAFETY: both pointers refer to valid SIDs owned by `self` and `other`.
        unsafe { EqualSid(self.as_psid(), other.as_psid()) }.is_ok()
    }
}

impl PartialEq for UserSid {
    fn eq(&self, other: &Self) -> bool {
        self.same_as(other)
    }
}

impl Eq for UserSid {}

impl fmt::Debug for UserSid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.to_string_sid() {
            Ok(text) => write!(f, "UserSid({text})"),
            Err(_) => write!(f, "UserSid({:02x?})", self.as_bytes()),
        }
    }
}

/// The check the client applies to a pipe's owner: it must equal the caller's
/// own token user SID. Returns `true` when the owner is acceptable.
pub fn owner_is_current_user(owner: &UserSid, current_user: &UserSid) -> bool {
    owner.same_as(current_user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_user_round_trips_through_its_string_form() {
        let user = UserSid::current().unwrap();
        let text = user.to_string_sid().unwrap();
        assert!(text.starts_with("S-1-"), "{text}");
        let parsed = UserSid::parse(&text).unwrap();
        assert_eq!(parsed, user);
        assert_eq!(parsed.as_bytes(), user.as_bytes());
    }

    #[test]
    fn a_different_sid_is_rejected_as_owner() {
        let user = UserSid::current().unwrap();
        let everyone = UserSid::parse("S-1-1-0").unwrap();
        assert!(owner_is_current_user(&user, &user));
        assert!(!owner_is_current_user(&everyone, &user));
        let system = UserSid::parse("S-1-5-18").unwrap();
        assert!(!owner_is_current_user(&system, &user));
        assert_ne!(everyone, user);
    }

    #[test]
    fn malformed_string_sids_are_errors() {
        assert!(UserSid::parse("not a sid").is_err());
        assert!(UserSid::parse("").is_err());
    }
}
