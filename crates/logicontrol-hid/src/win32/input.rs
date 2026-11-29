// SPDX-License-Identifier: GPL-3.0-or-later

use super::handles::{OverlappedReader, PreparsedData, open_device};
use super::hidp::{HidpFieldReader, caps, input_descriptor};
use crate::api::{HidDeviceInfo, HidError, HidInputReader, HidInputReport, HidInputStream};
use crate::guard::check_hardware_access;
use crate::input::{InputDescriptor, parse_input_report};
use std::time::{Duration, SystemTime};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

/// Opens input streams on real devices (port of `WindowsHidInputReader`).
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32HidInputReader;

impl Win32HidInputReader {
    /// Creates the reader. No device is touched until [`HidInputReader::open`].
    pub fn new() -> Self {
        Self
    }

    /// Opens the concrete stream.
    pub fn open_stream(&self, device: &HidDeviceInfo) -> Result<Win32HidInputStream, HidError> {
        check_hardware_access()?;
        if device.input_report_len == 0 {
            return Err(HidError::InvalidData(
                "the selected HID collection has no input report".to_owned(),
            ));
        }
        let file = open_device(&device.path, GENERIC_READ.0, FILE_FLAG_OVERLAPPED)?;
        let preparsed = PreparsedData::from_handle(&file)?;
        let caps = caps(&preparsed)?;
        let descriptor = input_descriptor(&preparsed, &caps)?;
        let reader = OverlappedReader::new(file, usize::from(device.input_report_len))?;
        Ok(Win32HidInputStream {
            reader,
            preparsed,
            descriptor,
            sequence: 0,
        })
    }
}

impl HidInputReader for Win32HidInputReader {
    fn open(&self, device: &HidDeviceInfo) -> Result<Box<dyn HidInputStream>, HidError> {
        Ok(Box::new(self.open_stream(device)?))
    }
}

/// An open input stream. Reports are numbered from 1 and time-stamped with
/// `SystemTime::now()` when they are parsed. Dropping the stream cancels any
/// pending read and closes the handle.
pub struct Win32HidInputStream {
    // Field order matters: the reader (and its pending read) is dropped before
    // the preparsed data.
    reader: OverlappedReader,
    preparsed: PreparsedData,
    descriptor: InputDescriptor,
    sequence: u64,
}

impl HidInputStream for Win32HidInputStream {
    fn next_report(&mut self, timeout: Duration) -> Result<Option<HidInputReport>, HidError> {
        let Some(report) = self.reader.read(timeout)? else {
            return Ok(None);
        };
        self.sequence += 1;
        let mut fields = HidpFieldReader {
            preparsed: self.preparsed.raw(),
            report,
        };
        Ok(Some(parse_input_report(
            self.sequence,
            SystemTime::now(),
            &self.descriptor,
            &mut fields,
        )))
    }
}
