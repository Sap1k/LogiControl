// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading and writing `ui.v1.json` in a directory chosen by the caller
//! (production: `%LOCALAPPDATA%\LogiControl`, resolved once through the
//! known-folder API by [`default_dir`]; tests: a temp directory).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::prefs::{FILE_NAME, Preferences};

/// Where preferences live.
#[derive(Clone, Debug)]
pub struct PrefsStore {
    dir: PathBuf,
}

impl PrefsStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    /// The stored preferences; a missing, unreadable or corrupt file gives
    /// the defaults (field by field, see [`Preferences::from_json`]).
    pub fn load(&self) -> Preferences {
        match std::fs::read(self.path()) {
            Ok(bytes) => Preferences::from_json(&String::from_utf8_lossy(&bytes)),
            Err(_) => Preferences::default(),
        }
    }

    /// Writes atomically: a uniquely named temp file in the same directory,
    /// flushed to disk, then renamed over the old file. A crash leaves either
    /// the old or the new document, never a partial one.
    pub fn save(&self, prefs: &Preferences) -> io::Result<()> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        std::fs::create_dir_all(&self.dir)?;
        let temp = self.dir.join(format!(
            "{FILE_NAME}.{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(prefs.to_json().as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, self.path())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

/// `%LOCALAPPDATA%\LogiControl` via `SHGetKnownFolderPath(FOLDERID_LocalAppData)`.
pub fn default_dir() -> io::Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: valid known-folder ID, no token; the returned buffer is freed
    // with CoTaskMemFree after copying it.
    unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)
            .map_err(|e| io::Error::other(e.message()))?;
        let text = raw.to_string();
        CoTaskMemFree(Some(raw.0 as *const _));
        let text = text.map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Path::new(&text).join("LogiControl"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::ThemeMode;

    #[test]
    fn round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrefsStore::new(dir.path().join("LogiControl"));
        assert_eq!(store.load(), Preferences::default(), "missing file");
        let prefs = Preferences {
            theme_mode: ThemeMode::Dark,
            enable_soft_stop: true,
            ..Preferences::default()
        };
        store.save(&prefs).unwrap();
        assert_eq!(store.load(), prefs);
        // Overwrite (rename over an existing file).
        let prefs2 = Preferences {
            nav_collapsed: true,
            ..prefs
        };
        store.save(&prefs2).unwrap();
        assert_eq!(store.load(), prefs2);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("LogiControl"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp files left behind");
    }

    #[test]
    fn corrupt_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrefsStore::new(dir.path());
        std::fs::write(store.path(), b"\xff\xfe{ not json").unwrap();
        assert_eq!(store.load(), Preferences::default());
        // And the next save replaces it.
        store.save(&Preferences::default()).unwrap();
        assert!(
            std::fs::read_to_string(store.path())
                .unwrap()
                .contains("schemaVersion")
        );
    }
}
