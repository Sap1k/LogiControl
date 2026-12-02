// SPDX-License-Identifier: GPL-3.0-or-later

//! Keyed list models: a `slint::VecModel` updated in place by key.
//!
//! [`KeyedVecModel::sync`] makes the model equal to a target row list with
//! the fewest `insert` / `remove` / `set_row_data` calls, matching rows by a
//! stable key, so a refresh never rebuilds a list and the views keep their
//! selection and scroll position. Unchanged rows are not touched at all.
//!
//! The diff runs against the small [`RowStore`] trait, implemented for
//! `VecModel`, so tests can count the operations (Slint offers no public way
//! to observe a model's change notifications from Rust).

use std::collections::HashSet;
use std::rc::Rc;

use slint::{Model, ModelRc, SharedString, VecModel};

/// A row with a stable identity.
pub trait Keyed {
    fn key(&self) -> SharedString;
}

macro_rules! keyed_by_field {
    ($($t:ty),*) => {$(
        impl Keyed for $t {
            fn key(&self) -> SharedString {
                self.key.clone()
            }
        }
    )*};
}

keyed_by_field!(
    crate::ui::WheelRow,
    crate::ui::ProfileRow,
    crate::ui::RecentAppRow,
    crate::ui::ImportEntryRow,
    crate::ui::AxisRow,
    crate::ui::EventRow,
    crate::ui::InfoMessage,
    crate::ui::ProviderLine,
    crate::ui::ChangeGroupRow,
    crate::ui::ChangeItemRow
);

impl Keyed for crate::ui::ButtonTile {
    fn key(&self) -> SharedString {
        SharedString::from(self.number.to_string())
    }
}

impl Keyed for crate::ui::DetailRow {
    fn key(&self) -> SharedString {
        self.label.clone()
    }
}

impl Keyed for SharedString {
    fn key(&self) -> SharedString {
        self.clone()
    }
}

/// The mutations [`sync_rows`] needs.
pub trait RowStore<T> {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn get(&self, index: usize) -> Option<T>;
    fn set(&self, index: usize, row: T);
    fn insert(&self, index: usize, row: T);
    fn remove(&self, index: usize);
}

impl<T: Clone + 'static> RowStore<T> for VecModel<T> {
    fn len(&self) -> usize {
        self.row_count()
    }
    fn get(&self, index: usize) -> Option<T> {
        self.row_data(index)
    }
    fn set(&self, index: usize, row: T) {
        self.set_row_data(index, row);
    }
    fn insert(&self, index: usize, row: T) {
        VecModel::insert(self, index, row);
    }
    fn remove(&self, index: usize) {
        VecModel::remove(self, index);
    }
}

/// Makes `store` equal to `target`, matching rows by key. Keys in `target`
/// must be unique.
pub fn sync_rows<T, S>(store: &S, target: &[T])
where
    T: Keyed + Clone + PartialEq,
    S: RowStore<T> + ?Sized,
{
    let wanted: HashSet<SharedString> = target.iter().map(Keyed::key).collect();
    let mut i = 0;
    while i < target.len() {
        let row = &target[i];
        let key = row.key();
        match store.get(i) {
            Some(current) if current.key() == key => {
                if current != *row {
                    store.set(i, row.clone());
                }
                i += 1;
            }
            Some(current) if !wanted.contains(&current.key()) => {
                // A row that no longer exists: drop it and look again.
                store.remove(i);
            }
            _ => {
                // The row exists further down (reorder) or is new.
                let found =
                    (i + 1..store.len()).find(|&j| store.get(j).is_some_and(|r| r.key() == key));
                if let Some(j) = found {
                    store.remove(j);
                }
                store.insert(i, row.clone());
                i += 1;
            }
        }
    }
    while store.len() > target.len() {
        store.remove(store.len() - 1);
    }
}

/// A `VecModel` that is only ever changed through [`KeyedVecModel::sync`].
pub struct KeyedVecModel<T: 'static> {
    model: Rc<VecModel<T>>,
}

impl<T: Keyed + Clone + PartialEq + 'static> KeyedVecModel<T> {
    pub fn new() -> Self {
        Self {
            model: Rc::new(VecModel::default()),
        }
    }

    /// The model to hand to a Slint property; it stays the same `Rc` forever.
    pub fn model_rc(&self) -> ModelRc<T> {
        ModelRc::from(self.model.clone())
    }

    pub fn vec_model(&self) -> Rc<VecModel<T>> {
        self.model.clone()
    }

    pub fn sync(&self, target: &[T]) {
        sync_rows(&*self.model, target);
    }
}

impl<T: Keyed + Clone + PartialEq + 'static> Default for KeyedVecModel<T> {
    fn default() -> Self {
        Self::new()
    }
}
