// SPDX-License-Identifier: GPL-3.0-or-later

//! Recently seen applications.

use super::{Commit, ProfileStore};
use crate::StoreError;
use crate::document::MAX_RECENT_APPLICATIONS;
use crate::fields::{ExecutablePath, Text, field};
use logicontrol_protocol::control::RecentApplicationInfo;
impl ProfileStore {
    /// Remembers that a provider ran `executable_path`: the path must be a
    /// fully qualified `.exe` path; product name and publisher are trimmed and
    /// limited to 256 characters; the entry's `lastSeenAt` becomes now; the list is ordered newest
    /// first (stable) and capped at 50.
    pub fn record_application(
        &self,
        executable_path: &str,
        product_name: &str,
        publisher: &str,
    ) -> Result<(), StoreError> {
        let path = ExecutablePath::new(executable_path)?;
        let product_name = Text::trimmed(field::PRODUCT_NAME, product_name)?.into_string();
        let publisher = Text::trimmed(field::PUBLISHER, publisher)?.into_string();
        let now = self.now();
        self.mutate(|document| {
            let recent = &mut document.recent_applications;
            match recent
                .iter_mut()
                .find(|app| path.names(&app.executable_path))
            {
                Some(app) => {
                    app.product_name = product_name;
                    app.publisher = publisher;
                    app.last_seen_at = now;
                }
                None => recent.push(RecentApplicationInfo {
                    executable_path: path.into_string(),
                    product_name,
                    publisher,
                    last_seen_at: now,
                }),
            }
            recent.sort_by_key(|app| std::cmp::Reverse(app.last_seen_at));
            recent.truncate(MAX_RECENT_APPLICATIONS);
            Ok(((), Commit::Save))
        })
    }

    /// Recent applications, newest first.
    pub fn recent_applications(&self) -> Vec<RecentApplicationInfo> {
        let document = self.snapshot();
        let mut apps: Vec<&RecentApplicationInfo> = document.recent_applications.iter().collect();
        apps.sort_by_key(|app| std::cmp::Reverse(app.last_seen_at));
        apps.into_iter()
            .map(|app| RecentApplicationInfo {
                executable_path: app.executable_path.clone(),
                product_name: app.product_name.clone(),
                publisher: app.publisher.clone(),
                last_seen_at: app.last_seen_at,
            })
            .collect()
    }
}
