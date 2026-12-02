// SPDX-License-Identifier: GPL-3.0-or-later

//! `KeyedVecModel` / `sync_rows`: in-place update, insert, remove, reorder,
//! and no model operation (hence no notification) for unchanged rows.

use std::cell::RefCell;

use logicontrol_ui::keyed_model::{Keyed, KeyedVecModel, RowStore, sync_rows};
use logicontrol_ui::ui::ButtonTile;
use slint::{Model, SharedString};

#[derive(Clone, PartialEq, Debug)]
struct Row {
    key: &'static str,
    value: i32,
}

impl Keyed for Row {
    fn key(&self) -> SharedString {
        self.key.into()
    }
}

fn row(key: &'static str, value: i32) -> Row {
    Row { key, value }
}

#[derive(Debug, PartialEq)]
enum Op {
    Set(usize),
    Insert(usize),
    Remove(usize),
}

/// A row store that records every mutation (each would be one model
/// notification on a `VecModel`).
#[derive(Default)]
struct Recorder {
    rows: RefCell<Vec<Row>>,
    ops: RefCell<Vec<Op>>,
}

impl Recorder {
    fn with(rows: Vec<Row>) -> Self {
        Self {
            rows: RefCell::new(rows),
            ops: RefCell::default(),
        }
    }
    fn take(&self) -> Vec<Op> {
        self.ops.borrow_mut().drain(..).collect()
    }
    fn rows(&self) -> Vec<Row> {
        self.rows.borrow().clone()
    }
}

impl RowStore<Row> for Recorder {
    fn len(&self) -> usize {
        self.rows.borrow().len()
    }
    fn get(&self, index: usize) -> Option<Row> {
        self.rows.borrow().get(index).cloned()
    }
    fn set(&self, index: usize, row: Row) {
        self.ops.borrow_mut().push(Op::Set(index));
        self.rows.borrow_mut()[index] = row;
    }
    fn insert(&self, index: usize, row: Row) {
        self.ops.borrow_mut().push(Op::Insert(index));
        self.rows.borrow_mut().insert(index, row);
    }
    fn remove(&self, index: usize) {
        self.ops.borrow_mut().push(Op::Remove(index));
        self.rows.borrow_mut().remove(index);
    }
}

#[test]
fn unchanged_rows_cause_no_operation() {
    let store = Recorder::with(vec![row("a", 1), row("b", 2), row("c", 3)]);
    let target = store.rows();
    sync_rows(&store, &target);
    assert!(store.take().is_empty());
}

#[test]
fn changed_row_is_updated_in_place() {
    let store = Recorder::with(vec![row("a", 1), row("b", 2), row("c", 3)]);
    let target = vec![row("a", 1), row("b", 20), row("c", 3)];
    sync_rows(&store, &target);
    assert_eq!(store.take(), vec![Op::Set(1)]);
    assert_eq!(store.rows(), target);
}

#[test]
fn new_row_is_inserted() {
    let store = Recorder::with(vec![row("a", 1), row("c", 3)]);
    let target = vec![row("a", 1), row("b", 2), row("c", 3), row("d", 4)];
    sync_rows(&store, &target);
    assert_eq!(store.take(), vec![Op::Insert(1), Op::Insert(3)]);
    assert_eq!(store.rows(), target);
}

#[test]
fn missing_row_is_removed() {
    let store = Recorder::with(vec![row("a", 1), row("b", 2), row("c", 3), row("d", 4)]);
    let target = vec![row("a", 1), row("c", 3)];
    sync_rows(&store, &target);
    assert_eq!(store.take(), vec![Op::Remove(1), Op::Remove(2)]);
    assert_eq!(store.rows(), target);
}

#[test]
fn reorder_moves_rows_without_rebuilding() {
    let store = Recorder::with(vec![row("a", 1), row("b", 2), row("c", 3), row("d", 4)]);
    let target = vec![row("c", 3), row("a", 1), row("b", 2), row("d", 4)];
    sync_rows(&store, &target);
    let ops = store.take();
    assert_eq!(store.rows(), target);
    assert_eq!(ops, vec![Op::Remove(2), Op::Insert(0)], "one move");
}

#[test]
fn mixed_changes_converge() {
    let store = Recorder::with(vec![row("a", 1), row("b", 2), row("c", 3)]);
    let target = vec![row("d", 4), row("c", 30), row("a", 1)];
    sync_rows(&store, &target);
    assert_eq!(store.rows(), target);
    store.take();
    sync_rows(&store, &target);
    assert!(store.take().is_empty(), "a second sync is a no-op");
}

#[test]
fn keyed_vec_model_keeps_its_rc_and_contents() {
    let model = KeyedVecModel::<ButtonTile>::new();
    let shown = model.model_rc();
    let tiles = |pressed: &[i32]| -> Vec<ButtonTile> {
        (1..=4)
            .map(|n| ButtonTile {
                number: n,
                pressed: pressed.contains(&n),
            })
            .collect()
    };
    model.sync(&tiles(&[]));
    assert_eq!(shown.row_count(), 4);
    model.sync(&tiles(&[2]));
    assert!(shown.row_data(1).unwrap().pressed);
    assert!(!shown.row_data(0).unwrap().pressed);
    assert_eq!(model.vec_model().row_count(), 4);
}
