// SPDX-License-Identifier: GPL-3.0-or-later

//! Reads a PE file's COFF header to check a provider DLL's machine type
//! without loading it.

use std::fmt;
use std::io::Read;
use std::path::Path;

/// CPU architecture from the COFF `Machine` field.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Machine {
    /// `IMAGE_FILE_MACHINE_I386` (0x014C).
    X86,
    /// `IMAGE_FILE_MACHINE_AMD64` (0x8664).
    X64,
    /// Any other machine code (ARM64, ARM64EC, ...).
    Other(u16),
}

impl fmt::Display for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X86 => f.write_str("x86"),
            Self::X64 => f.write_str("x64"),
            Self::Other(code) => write!(f, "machine 0x{code:04X}"),
        }
    }
}

/// What the headers say about an image.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PeInfo {
    /// Target CPU.
    pub machine: Machine,
    /// `IMAGE_FILE_DLL` is set in the COFF characteristics.
    pub is_dll: bool,
}

/// Why a file is not a readable PE image.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum PeError {
    /// No `MZ` signature.
    NotMz,
    /// The file ends before the headers do.
    Truncated,
    /// `e_lfanew` points outside the bytes the tool reads.
    HeaderOutOfRange(u32),
    /// No `PE\0\0` signature at `e_lfanew`.
    NotPe,
}

impl fmt::Display for PeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMz => f.write_str("not a Windows executable (no MZ header)"),
            Self::Truncated => f.write_str("the file is truncated before the end of its headers"),
            Self::HeaderOutOfRange(offset) => write!(
                f,
                "the PE header offset 0x{offset:X} is beyond the first {HEADER_READ_LIMIT} bytes"
            ),
            Self::NotPe => f.write_str("not a PE image (no PE signature)"),
        }
    }
}

/// Bytes read from the start of a file; real images keep their headers in
/// the first few hundred bytes.
pub const HEADER_READ_LIMIT: usize = 64 * 1024;

const IMAGE_FILE_DLL: u16 = 0x2000;

/// Parses the DOS and COFF headers from the start of a file.
pub fn parse(bytes: &[u8]) -> Result<PeInfo, PeError> {
    let read_u16 = |offset: usize| -> Result<u16, PeError> {
        bytes
            .get(offset..offset + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or(PeError::Truncated)
    };
    if bytes.len() < 2 {
        return Err(PeError::Truncated);
    }
    if &bytes[..2] != b"MZ" {
        return Err(PeError::NotMz);
    }
    let lfanew = bytes
        .get(0x3C..0x40)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(PeError::Truncated)?;
    let pe = usize::try_from(lfanew)
        .ok()
        .filter(|offset| *offset < HEADER_READ_LIMIT)
        .ok_or(PeError::HeaderOutOfRange(lfanew))?;
    // Signature (4) + COFF header (20).
    let signature = bytes.get(pe..pe + 4).ok_or(PeError::Truncated)?;
    if signature != b"PE\0\0" {
        return Err(PeError::NotPe);
    }
    let machine = match read_u16(pe + 4)? {
        0x014C => Machine::X86,
        0x8664 => Machine::X64,
        other => Machine::Other(other),
    };
    let characteristics = read_u16(pe + 4 + 18)?;
    Ok(PeInfo {
        machine,
        is_dll: characteristics & IMAGE_FILE_DLL != 0,
    })
}

/// A file that cannot be checked.
#[derive(Debug)]
pub enum InspectError {
    /// The file could not be read.
    Io(std::io::Error),
    /// The file is not a PE image.
    Pe(PeError),
}

impl fmt::Display for InspectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot read the file: {error}"),
            Self::Pe(error) => error.fmt(f),
        }
    }
}

/// Reads at most [`HEADER_READ_LIMIT`] bytes of `path` and parses them.
/// The file is only read, never loaded.
pub fn inspect(path: &Path) -> Result<PeInfo, InspectError> {
    let file = std::fs::File::open(path).map_err(InspectError::Io)?;
    let mut bytes = Vec::new();
    file.take(HEADER_READ_LIMIT as u64)
        .read_to_end(&mut bytes)
        .map_err(InspectError::Io)?;
    parse(&bytes).map_err(InspectError::Pe)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal header: MZ, e_lfanew = 0x40, PE signature, machine, DLL flag.
    pub(crate) fn synthetic(machine: u16, dll: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x40 + 24];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        bytes[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
        let characteristics: u16 = if dll { 0x2022 } else { 0x0022 };
        bytes[0x40 + 22..0x40 + 24].copy_from_slice(&characteristics.to_le_bytes());
        bytes
    }

    #[test]
    fn detects_machine_types() {
        assert_eq!(
            parse(&synthetic(0x8664, true)),
            Ok(PeInfo {
                machine: Machine::X64,
                is_dll: true
            })
        );
        assert_eq!(
            parse(&synthetic(0x014C, true)),
            Ok(PeInfo {
                machine: Machine::X86,
                is_dll: true
            })
        );
        assert_eq!(
            parse(&synthetic(0xAA64, false)),
            Ok(PeInfo {
                machine: Machine::Other(0xAA64),
                is_dll: false
            })
        );
    }

    #[test]
    fn rejects_non_pe_and_truncated() {
        assert_eq!(parse(b"hello world, not a dll"), Err(PeError::NotMz));
        assert_eq!(parse(b"M"), Err(PeError::Truncated));
        let full = synthetic(0x8664, true);
        assert_eq!(parse(&full[..0x30]), Err(PeError::Truncated));
        assert_eq!(parse(&full[..0x46]), Err(PeError::Truncated));
        let mut bad_signature = full.clone();
        bad_signature[0x40] = b'X';
        assert_eq!(parse(&bad_signature), Err(PeError::NotPe));
        let mut far = full;
        far[0x3C..0x40].copy_from_slice(&0x0100_0000u32.to_le_bytes());
        assert_eq!(parse(&far), Err(PeError::HeaderOutOfRange(0x0100_0000)));
    }

    #[test]
    fn inspects_files_without_loading_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.dll");
        std::fs::write(&path, synthetic(0x8664, true)).unwrap();
        assert_eq!(inspect(&path).unwrap().machine, Machine::X64);
        assert!(matches!(
            inspect(&dir.path().join("missing.dll")),
            Err(InspectError::Io(_))
        ));
    }
}
