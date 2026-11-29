// SPDX-License-Identifier: GPL-3.0-or-later

//! Executable icons for the profile and recent-application lists.
//!
//! Extraction runs off the UI thread (see [`crate::host::shell::IconWorker`])
//! and delivers [`IconPixels`]; the UI thread turns them into Slint images and
//! keeps them in a [`BoundedCache`] keyed by [`icon_key`]. A path without an
//! icon is cached as `None`, so it is not asked for again, and the row keeps
//! its initials placeholder.

use std::collections::VecDeque;

/// Most icons kept (profiles of one wheel plus recent applications fit).
pub const ICON_CACHE_CAPACITY: usize = 256;
/// Edge length of extracted icons in pixels (the list tiles are 32 px; 32 px
/// icons are sharp up to 100 % scale and acceptable above).
pub const ICON_SIZE: u32 = 32;

/// An icon as straight RGBA8 pixels, `width * height * 4` bytes.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct IconPixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl IconPixels {
    /// Converts to a Slint image (UI thread). `None` when the buffer size does
    /// not match the dimensions.
    pub fn to_image(&self) -> Option<slint::Image> {
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)?;
        if self.width == 0 || self.height == 0 || self.rgba.len() != expected {
            return None;
        }
        let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            &self.rgba,
            self.width,
            self.height,
        );
        Some(slint::Image::from_rgba8(buffer))
    }
}

/// Cache key for an executable path: case-insensitive, `/` and `\` alike.
pub fn icon_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// A small least-recently-used cache with a fixed capacity.
#[derive(Debug)]
pub struct BoundedCache<V> {
    capacity: usize,
    /// Most recently used last.
    entries: VecDeque<(String, V)>,
}

impl<V: Clone> BoundedCache<V> {
    /// A cache holding at most `capacity` entries (at least one).
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The value for `key`, marking it most recently used.
    pub fn get(&mut self, key: &str) -> Option<V> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(index)?;
        let value = entry.1.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    /// Inserts or replaces `key`, evicting the least recently used entry when full.
    pub fn insert(&mut self, key: String, value: V) {
        if let Some(index) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries.remove(index);
        }
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((key, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_bounded_and_evicts_least_recently_used() {
        let mut cache = BoundedCache::new(2);
        cache.insert("a".into(), 1);
        cache.insert("b".into(), 2);
        assert_eq!(cache.get("a"), Some(1)); // a is now newest
        cache.insert("c".into(), 3);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("b"), None, "b was least recently used");
        assert_eq!(cache.get("a"), Some(1));
        assert_eq!(cache.get("c"), Some(3));
        cache.insert("c".into(), 4);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("c"), Some(4));
    }

    #[test]
    fn capacity_never_exceeded() {
        let mut cache = BoundedCache::new(ICON_CACHE_CAPACITY);
        for i in 0..1000 {
            cache.insert(format!("k{i}"), i);
            assert!(cache.len() <= ICON_CACHE_CAPACITY);
        }
        assert_eq!(cache.get("k999"), Some(999));
        assert_eq!(cache.get("k0"), None);
    }

    #[test]
    fn keys_ignore_case_and_separators() {
        assert_eq!(icon_key(r"C:\Games\AC.exe"), icon_key("c:/games/ac.EXE"));
    }

    #[test]
    fn pixels_with_wrong_length_are_rejected() {
        let bad = IconPixels {
            width: 2,
            height: 2,
            rgba: vec![0; 15],
        };
        assert!(bad.to_image().is_none());
        let good = IconPixels {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        };
        assert_eq!(good.to_image().map(|i| i.size().width), Some(2));
    }
}
