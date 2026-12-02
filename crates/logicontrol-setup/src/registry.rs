// SPDX-License-Identifier: GPL-3.0-or-later

//! The registry operations the tool needs, as a trait, plus an in-memory
//! implementation used by every test.

use crate::value::{KeyLocation, RegValue};
use std::collections::BTreeMap;
use std::fmt;

/// A failed registry operation: `<operation> failed for <key>[ value <name>]: <message>`.
#[derive(Clone, Eq, PartialEq, Debug, thiserror::Error)]
#[error("{operation} failed for {key}{}: {message}", value_suffix(.value.as_deref()))]
pub struct RegistryError {
    /// What was being done (`create key`, `write value`, ...).
    pub operation: &'static str,
    /// The key it was done to.
    pub key: KeyLocation,
    /// The value name, when the operation was on a value.
    pub value: Option<String>,
    /// The cause as text: the system's message for a Win32 error, the
    /// in-memory registry's description, or a test's injected failure.
    pub message: String,
}

fn value_suffix(value: Option<&str>) -> String {
    value
        .map(|name| format!(" value {}", display_value_name(name)))
        .unwrap_or_default()
}

/// `(default)` for the unnamed value, otherwise the name.
pub fn display_value_name(name: &str) -> &str {
    if name.is_empty() { "(default)" } else { name }
}

/// Registry access by location. Implementations open the key in the view the
/// location names (`KEY_WOW64_64KEY` / `KEY_WOW64_32KEY`).
///
/// Read operations report a missing key as "absent" rather than an error.
pub trait Registry {
    /// Whether the key exists.
    fn key_exists(&self, key: &KeyLocation) -> Result<bool, RegistryError>;
    /// The value `name` (`""` = default value); `None` if the key or value is absent.
    fn read_value(&self, key: &KeyLocation, name: &str) -> Result<Option<RegValue>, RegistryError>;
    /// Every value of the key, in registry order; empty if the key is absent.
    fn values(&self, key: &KeyLocation) -> Result<Vec<(String, RegValue)>, RegistryError>;
    /// Names of the key's direct subkeys; empty if the key is absent.
    fn subkeys(&self, key: &KeyLocation) -> Result<Vec<String>, RegistryError>;
    /// Creates the key (and any missing parents). Succeeds if it exists.
    fn create_key(&mut self, key: &KeyLocation) -> Result<(), RegistryError>;
    /// Writes a value, creating or replacing it. The key must exist.
    fn set_value(
        &mut self,
        key: &KeyLocation,
        name: &str,
        value: &RegValue,
    ) -> Result<(), RegistryError>;
    /// Deletes a value. Succeeds if it is already absent.
    fn delete_value(&mut self, key: &KeyLocation, name: &str) -> Result<(), RegistryError>;
    /// Deletes an empty key (never recursive). Succeeds if it is already
    /// absent; fails if it still has values or subkeys.
    fn delete_key(&mut self, key: &KeyLocation) -> Result<(), RegistryError>;
}

/// A key's full contents, used for snapshots of subtrees.
#[derive(Clone, Eq, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct KeyTree {
    /// Values in registry order.
    pub values: Vec<NamedValue>,
    /// Subkeys by name.
    pub subkeys: BTreeMap<String, KeyTree>,
}

/// A value and its name, for [`KeyTree`].
#[derive(Clone, Eq, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct NamedValue {
    /// Value name; `""` is the default value.
    pub name: String,
    /// Type and data.
    #[serde(flatten)]
    pub value: RegValue,
}

/// Most levels a snapshot descends; deeper trees are refused rather than
/// truncated, so a restore is never partial.
pub const MAX_TREE_DEPTH: usize = 16;
/// Most keys one snapshot may hold.
pub const MAX_TREE_KEYS: usize = 4096;

/// Reads the whole subtree at `key`; `None` if the key is absent.
pub fn snapshot_tree(
    registry: &dyn Registry,
    key: &KeyLocation,
) -> Result<Option<KeyTree>, RegistryError> {
    if !registry.key_exists(key)? {
        return Ok(None);
    }
    let mut budget = MAX_TREE_KEYS;
    read_tree(registry, key, 0, &mut budget).map(Some)
}

fn read_tree(
    registry: &dyn Registry,
    key: &KeyLocation,
    depth: usize,
    budget: &mut usize,
) -> Result<KeyTree, RegistryError> {
    if depth > MAX_TREE_DEPTH || *budget == 0 {
        return Err(RegistryError {
            operation: "snapshot key",
            key: key.clone(),
            value: None,
            message: format!(
                "subtree is deeper than {MAX_TREE_DEPTH} levels or larger than {MAX_TREE_KEYS} keys"
            ),
        });
    }
    *budget -= 1;
    let values = registry
        .values(key)?
        .into_iter()
        .map(|(name, value)| NamedValue { name, value })
        .collect();
    let mut subkeys = BTreeMap::new();
    for name in registry.subkeys(key)? {
        let child = read_tree(registry, &key.child(&name), depth + 1, budget)?;
        subkeys.insert(name, child);
    }
    Ok(KeyTree { values, subkeys })
}

/// Recreates `tree` at `key` (which must be absent or empty), parents first.
pub fn write_tree(
    registry: &mut dyn Registry,
    key: &KeyLocation,
    tree: &KeyTree,
) -> Result<(), RegistryError> {
    registry.create_key(key)?;
    for named in &tree.values {
        registry.set_value(key, &named.name, &named.value)?;
    }
    for (name, child) in &tree.subkeys {
        write_tree(registry, &key.child(name), child)?;
    }
    Ok(())
}

/// Deletes the subtree at `key`, children first, using only non-recursive
/// deletes (so every step is an ordinary [`Registry`] call).
pub fn delete_tree(registry: &mut dyn Registry, key: &KeyLocation) -> Result<(), RegistryError> {
    for name in registry.subkeys(key)? {
        delete_tree(registry, &key.child(&name))?;
    }
    for (name, _) in registry.values(key)? {
        registry.delete_value(key, &name)?;
    }
    registry.delete_key(key)
}

/// The in-memory registry used by tests.
pub mod memory {
    use super::*;
    use crate::value::{Hive, View};

    #[derive(Clone, Eq, PartialEq, Debug, Default)]
    struct Node {
        /// Path with its original case.
        path: String,
        /// Lower-case name → (original name, value), kept in insertion order.
        values: Vec<(String, RegValue)>,
    }

    /// Decides whether the n-th mutating call (0-based) fails.
    pub type FaultHook = Box<dyn FnMut(usize) -> Result<(), String>>;

    /// An in-memory registry with case-insensitive names, separate 32/64-bit
    /// views, and optional fault injection on mutating calls.
    #[derive(Default)]
    pub struct MemoryRegistry {
        keys: BTreeMap<(Hive, View, String), Node>,
        writes: usize,
        hook: Option<FaultHook>,
    }

    impl fmt::Debug for MemoryRegistry {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("MemoryRegistry")
                .field("keys", &self.keys)
                .field("writes", &self.writes)
                .finish()
        }
    }

    /// The observable contents of a [`MemoryRegistry`], for exact comparisons.
    #[derive(Clone, Eq, PartialEq, Debug)]
    pub struct MemorySnapshot(BTreeMap<KeyId, (String, Vec<(String, RegValue)>)>);

    type KeyId = (Hive, View, String);

    impl MemorySnapshot {
        /// Number of keys.
        pub fn key_count(&self) -> usize {
            self.0.len()
        }
    }

    impl MemoryRegistry {
        /// An empty registry (only the hive roots exist).
        pub fn new() -> Self {
            Self::default()
        }

        /// Installs a hook consulted before every mutating call with its
        /// 0-based index; an `Err` makes that call fail without effect.
        pub fn set_fault_hook(&mut self, hook: FaultHook) {
            self.hook = Some(hook);
        }

        /// Removes the fault hook.
        pub fn clear_fault_hook(&mut self) {
            self.hook = None;
        }

        /// Mutating calls made so far (including failed ones).
        pub fn write_count(&self) -> usize {
            self.writes
        }

        /// Exact contents, including key and value name case and value order.
        pub fn snapshot(&self) -> MemorySnapshot {
            MemorySnapshot(
                self.keys
                    .iter()
                    .map(|(id, node)| (id.clone(), (node.path.clone(), node.values.clone())))
                    .collect(),
            )
        }

        /// Test helper: creates `key` and sets `name` to `value`.
        pub fn seed(&mut self, key: &KeyLocation, name: &str, value: RegValue) {
            self.insert_lineage(key);
            if let Some(node) = self.keys.get_mut(&id(key)) {
                put(&mut node.values, name, value);
            }
        }

        /// Test helper: creates `key` without values.
        pub fn seed_key(&mut self, key: &KeyLocation) {
            self.insert_lineage(key);
        }

        fn insert_lineage(&mut self, key: &KeyLocation) {
            for ancestor in key.lineage() {
                self.keys.entry(id(&ancestor)).or_insert_with(|| Node {
                    path: ancestor.path.clone(),
                    values: Vec::new(),
                });
            }
        }

        fn mutate(
            &mut self,
            operation: &'static str,
            key: &KeyLocation,
            value: Option<&str>,
        ) -> Result<(), RegistryError> {
            let index = self.writes;
            self.writes += 1;
            match self.hook.as_mut().map(|hook| hook(index)) {
                Some(Err(message)) => Err(RegistryError {
                    operation,
                    key: key.clone(),
                    value: value.map(str::to_owned),
                    message,
                }),
                _ => Ok(()),
            }
        }

        fn exists(&self, key: &KeyLocation) -> bool {
            key.path.is_empty() || self.keys.contains_key(&id(key))
        }

        fn children(&self, key: &KeyLocation) -> Vec<String> {
            let prefix = if key.path.is_empty() {
                String::new()
            } else {
                format!("{}\\", key.path.to_ascii_lowercase())
            };
            self.keys
                .iter()
                .filter(|((hive, view, path), _)| {
                    *hive == key.hive
                        && *view == key.view
                        && path.starts_with(&prefix)
                        && !path[prefix.len()..].contains('\\')
                })
                .map(|(_, node)| node.path[prefix.len()..].to_owned())
                .collect()
        }
    }

    fn id(key: &KeyLocation) -> (Hive, View, String) {
        key.identity()
    }

    fn put(values: &mut Vec<(String, RegValue)>, name: &str, value: RegValue) {
        match values
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            Some(slot) => slot.1 = value,
            None => values.push((name.to_owned(), value)),
        }
    }

    fn not_found(operation: &'static str, key: &KeyLocation, value: Option<&str>) -> RegistryError {
        RegistryError {
            operation,
            key: key.clone(),
            value: value.map(str::to_owned),
            message: "the key does not exist".to_owned(),
        }
    }

    impl Registry for MemoryRegistry {
        fn key_exists(&self, key: &KeyLocation) -> Result<bool, RegistryError> {
            Ok(self.exists(key))
        }

        fn read_value(
            &self,
            key: &KeyLocation,
            name: &str,
        ) -> Result<Option<RegValue>, RegistryError> {
            Ok(self.keys.get(&id(key)).and_then(|node| {
                node.values
                    .iter()
                    .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.clone())
            }))
        }

        fn values(&self, key: &KeyLocation) -> Result<Vec<(String, RegValue)>, RegistryError> {
            Ok(self
                .keys
                .get(&id(key))
                .map(|node| node.values.clone())
                .unwrap_or_default())
        }

        fn subkeys(&self, key: &KeyLocation) -> Result<Vec<String>, RegistryError> {
            Ok(self.children(key))
        }

        fn create_key(&mut self, key: &KeyLocation) -> Result<(), RegistryError> {
            self.mutate("create key", key, None)?;
            self.insert_lineage(key);
            Ok(())
        }

        fn set_value(
            &mut self,
            key: &KeyLocation,
            name: &str,
            value: &RegValue,
        ) -> Result<(), RegistryError> {
            self.mutate("write value", key, Some(name))?;
            let node = self
                .keys
                .get_mut(&id(key))
                .ok_or_else(|| not_found("write value", key, Some(name)))?;
            put(&mut node.values, name, value.clone());
            Ok(())
        }

        fn delete_value(&mut self, key: &KeyLocation, name: &str) -> Result<(), RegistryError> {
            self.mutate("delete value", key, Some(name))?;
            if let Some(node) = self.keys.get_mut(&id(key)) {
                node.values
                    .retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            }
            Ok(())
        }

        fn delete_key(&mut self, key: &KeyLocation) -> Result<(), RegistryError> {
            self.mutate("delete key", key, None)?;
            if key.path.is_empty() || !self.exists(key) {
                return Ok(());
            }
            let has_values = self
                .keys
                .get(&id(key))
                .is_some_and(|node| !node.values.is_empty());
            if has_values || !self.children(key).is_empty() {
                return Err(RegistryError {
                    operation: "delete key",
                    key: key.clone(),
                    value: None,
                    message: "the key is not empty".to_owned(),
                });
            }
            self.keys.remove(&id(key));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::memory::MemoryRegistry;
    use super::*;
    use crate::value::{Hive, View};

    fn key(path: &str) -> KeyLocation {
        KeyLocation::new(Hive::LocalMachine, View::Bits64, path)
    }

    #[test]
    fn fake_is_case_insensitive_and_view_separated() {
        let mut registry = MemoryRegistry::new();
        registry.seed(&key("A\\B"), "Name", RegValue::string("x"));
        assert_eq!(
            registry.read_value(&key("a\\b"), "NAME").unwrap(),
            Some(RegValue::string("x"))
        );
        let other_view = KeyLocation::new(Hive::LocalMachine, View::Bits32, "A\\B");
        assert!(!registry.key_exists(&other_view).unwrap());
        assert_eq!(registry.subkeys(&key("A")).unwrap(), ["B"]);
        assert!(registry.delete_key(&key("A")).is_err());
    }

    #[test]
    fn tree_snapshot_round_trips() {
        let mut registry = MemoryRegistry::new();
        registry.seed(&key("R\\X"), "", RegValue::string("x"));
        registry.seed(&key("R\\X\\Y"), "Bin", RegValue::binary(vec![1, 2]));
        let before = registry.snapshot();
        let tree = snapshot_tree(&registry, &key("R\\X")).unwrap().unwrap();
        delete_tree(&mut registry, &key("R\\X")).unwrap();
        assert!(!registry.key_exists(&key("R\\X")).unwrap());
        write_tree(&mut registry, &key("R\\X"), &tree).unwrap();
        assert_eq!(registry.snapshot(), before);
    }

    #[test]
    fn fault_hook_blocks_the_selected_write() {
        let mut registry = MemoryRegistry::new();
        registry.set_fault_hook(Box::new(|index| {
            if index == 1 {
                Err("injected".into())
            } else {
                Ok(())
            }
        }));
        registry.create_key(&key("A")).unwrap();
        assert!(registry.create_key(&key("B")).is_err());
        assert!(!registry.key_exists(&key("B")).unwrap());
        assert_eq!(registry.write_count(), 2);
    }
}
