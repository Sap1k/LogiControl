// SPDX-License-Identifier: GPL-3.0-or-later

//! Pipe names: `\\.\pipe\LogiControl.v2.{UserSID}[.{instance}].{role}`.

use crate::sid::UserSid;
use crate::win::wide;
use logicontrol_protocol::ipc::Role;
use logicontrol_protocol::ipc::limits::MAX_INSTANCE_NAME_BYTES;
use std::fmt;
use std::str::FromStr;

/// Environment variable that selects a test instance. Production never sets it.
pub const INSTANCE_ENV_VAR: &str = "LOGICONTROL_IPC_INSTANCE";

/// Common pipe-name prefix for protocol v2 (renamed on every major bump).
const PIPE_BASE_NAME: &str = "LogiControl.v2";

const PIPE_NAMESPACE: &str = r"\\.\pipe\";

/// Why a pipe name could not be built.
#[derive(Clone, Eq, PartialEq, Debug, thiserror::Error)]
pub enum NameError {
    /// The instance name does not match `[a-z0-9-]{1,32}`.
    #[error(
        "IPC instance name {value:?} does not match [a-z0-9-]{{1,{max}}}",
        max = MAX_INSTANCE_NAME_BYTES
    )]
    InvalidInstance {
        /// The rejected value (as received, possibly lossily decoded).
        value: String,
    },
    /// The current user's SID could not be read from the process token.
    #[error("the current user's SID is unavailable{}", error_suffix(.os_error))]
    UserSidUnavailable {
        /// Win32 error code, when known.
        os_error: Option<i32>,
    },
}

/// ` (error {code})`, or nothing when the code is unknown.
fn error_suffix(os_error: &Option<i32>) -> String {
    os_error.map_or_else(String::new, |code| format!(" (error {code})"))
}

/// A validated test-instance name: `[a-z0-9-]{1,32}`.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct InstanceName(String);

impl InstanceName {
    /// Validates `value`.
    pub fn new(value: &str) -> Result<Self, NameError> {
        let valid = !value.is_empty()
            && value.len() <= MAX_INSTANCE_NAME_BYTES
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err(NameError::InvalidInstance {
                value: value.to_owned(),
            })
        }
    }

    /// Reads [`INSTANCE_ENV_VAR`]. This is the only place the variable is read.
    ///
    /// Unset or empty means "no instance" (the production name). A value that
    /// is set but invalid (or not Unicode) is an error, never a silent fallback
    /// to the production pipe.
    pub fn from_env() -> Result<Option<Self>, NameError> {
        Self::from_env_value(std::env::var_os(INSTANCE_ENV_VAR))
    }

    fn from_env_value(value: Option<std::ffi::OsString>) -> Result<Option<Self>, NameError> {
        match value {
            None => Ok(None),
            Some(value) if value.is_empty() => Ok(None),
            Some(value) => match value.to_str() {
                Some(text) => Self::new(text).map(Some),
                None => Err(NameError::InvalidInstance {
                    value: value.to_string_lossy().into_owned(),
                }),
            },
        }
    }

    /// The validated name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for InstanceName {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for InstanceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A full pipe path for one role. Only constructible from a real SID and a
/// validated instance, so it always matches the documented pattern.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct PipeName {
    role: Role,
    instance: Option<InstanceName>,
    path: String,
    wide: Vec<u16>,
}

impl PipeName {
    /// The pipe for `role` owned by `user`, optionally in a test instance.
    pub fn new(
        user: &UserSid,
        instance: Option<&InstanceName>,
        role: Role,
    ) -> Result<Self, NameError> {
        let sid = user
            .to_string_sid()
            .map_err(|e| NameError::UserSidUnavailable {
                os_error: e.raw_os_error(),
            })?;
        let path = match instance {
            Some(instance) => format!(
                "{PIPE_NAMESPACE}{PIPE_BASE_NAME}.{sid}.{instance}.{}",
                role.pipe_suffix()
            ),
            None => format!(
                "{PIPE_NAMESPACE}{PIPE_BASE_NAME}.{sid}.{}",
                role.pipe_suffix()
            ),
        };
        let wide = wide(&path);
        Ok(Self {
            role,
            instance: instance.cloned(),
            path,
            wide,
        })
    }

    /// The current user's pipe for `role`.
    pub fn for_current_user(
        role: Role,
        instance: Option<&InstanceName>,
    ) -> Result<Self, NameError> {
        let user = UserSid::current().map_err(|e| NameError::UserSidUnavailable {
            os_error: e.raw_os_error(),
        })?;
        Self::new(&user, instance, role)
    }

    /// The current user's pipe for `role`, in the instance named by
    /// [`INSTANCE_ENV_VAR`] if it is set.
    pub fn from_env(role: Role) -> Result<Self, NameError> {
        let instance = InstanceName::from_env()?;
        Self::for_current_user(role, instance.as_ref())
    }

    /// The pipe's role.
    pub fn role(&self) -> Role {
        self.role
    }

    /// The test instance, or None for the production name.
    pub fn instance(&self) -> Option<&InstanceName> {
        self.instance.as_ref()
    }

    /// The full path, `\\.\pipe\LogiControl.v2....`.
    pub fn as_str(&self) -> &str {
        &self.path
    }

    /// NUL-terminated UTF-16 path for Win32 calls.
    pub(crate) fn as_pcwstr(&self) -> windows::core::PCWSTR {
        windows::core::PCWSTR(self.wide.as_ptr())
    }
}

impl fmt::Display for PipeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names_are_validated() {
        for good in ["a", "test-1", "0123456789abcdefghijklmnopqrstuv"] {
            assert!(InstanceName::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "A",
            "with space",
            "under_score",
            "dot.ted",
            "back\\slash",
            "0123456789abcdefghijklmnopqrstuvw",
            "é",
        ] {
            assert!(
                matches!(
                    InstanceName::new(bad),
                    Err(NameError::InvalidInstance { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn environment_values_never_fall_back_silently() {
        use std::ffi::OsString;
        assert_eq!(InstanceName::from_env_value(None), Ok(None));
        assert_eq!(
            InstanceName::from_env_value(Some(OsString::new())),
            Ok(None)
        );
        assert_eq!(
            InstanceName::from_env_value(Some(OsString::from("dev-2"))),
            Ok(Some(InstanceName::new("dev-2").unwrap()))
        );
        assert!(InstanceName::from_env_value(Some(OsString::from("Prod"))).is_err());
    }

    #[test]
    fn name_errors_keep_their_text() {
        assert_eq!(
            InstanceName::new("Bad").unwrap_err().to_string(),
            r#"IPC instance name "Bad" does not match [a-z0-9-]{1,32}"#
        );
        assert_eq!(
            NameError::UserSidUnavailable { os_error: Some(5) }.to_string(),
            "the current user's SID is unavailable (error 5)"
        );
        assert_eq!(
            NameError::UserSidUnavailable { os_error: None }.to_string(),
            "the current user's SID is unavailable"
        );
    }

    #[test]
    fn names_follow_the_documented_pattern() {
        let user = UserSid::current().unwrap();
        let sid = user.to_string_sid().unwrap();
        let control = PipeName::new(&user, None, Role::Control).unwrap();
        assert_eq!(
            control.as_str(),
            format!(r"\\.\pipe\LogiControl.v2.{sid}.control")
        );
        let instance = InstanceName::new("unit-1").unwrap();
        let provider = PipeName::new(&user, Some(&instance), Role::Provider).unwrap();
        assert_eq!(
            provider.as_str(),
            format!(r"\\.\pipe\LogiControl.v2.{sid}.unit-1.provider")
        );
        assert_eq!(provider.role(), Role::Provider);
        assert_eq!(provider.instance(), Some(&instance));
        assert_eq!(
            PipeName::for_current_user(Role::Provider, Some(&instance)).unwrap(),
            provider
        );
        assert_eq!(*provider.wide.last().unwrap(), 0);
    }
}
