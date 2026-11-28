//! A model test for one parent table `p` and one child table `c`, whose `pid` references `p.id`.
//! Random inserts, deletes, key changes and child updates run as statements in one transaction, for
//! every pair of ON DELETE and ON UPDATE actions. The model applies the same statement only when
//! the database should accept it, so a refused statement must leave both tables as they were. After
//! every statement the rows of both tables, read with SELECT, must equal the model.
//!
//! The model uses statement-end semantics: a referenced key that a statement removes or re-keys is
//! judged by the state the statement leaves. NO ACTION refuses only when the old key is absent at the
//! end and a child still references it. CASCADE, SET NULL and SET DEFAULT act on each child of each
//! changed row, and the children are found before any of the statement's changes.
//!
//! `c.pid` has a random DEFAULT, or none. SET DEFAULT gives the children that default (NULL when
//! there is none), and the statement fails when the default is a key absent at its end. An INSERT
//! that names only `c.id` gives `pid` the default, which must reference a parent too.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use roomdb_sim::SimVfs;
use roomdb_sql::{ExecError, Output, Value, execute, parse};
use roomdb_storage::{BTree, TxnId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Refuse,
    Cascade,
    SetNull,
    SetDefault,
}

impl Action {
    fn sql(self) -> &'static str {
        match self {
            Self::Refuse => "NO ACTION",
            Self::Cascade => "CASCADE",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    InsertParent(i64),
    InsertChild(i64, Option<i64>),
    /// INSERT INTO c (id) VALUES (cid): `pid` takes its default.
    InsertChildDefault(i64),
    DeleteParent(i64),
    DeleteParentsBelow(i64),
    UpdateParent(i64, i64),
    /// UPDATE p SET id = id + delta WHERE id < bound.
    ShiftParents(i64, i64),
    UpdateChild(i64, Option<i64>),
    DeleteChild(i64),
}

impl Step {
    fn sql(&self) -> String {
        match self {
            Self::InsertParent(k) => format!("INSERT INTO p VALUES ({k})"),
            Self::InsertChild(cid, pid) => {
                format!("INSERT INTO c VALUES ({cid}, {})", literal(*pid))
            }
            Self::InsertChildDefault(cid) => format!("INSERT INTO c (id) VALUES ({cid})"),
            Self::DeleteParent(k) => format!("DELETE FROM p WHERE id = {k}"),
            Self::DeleteParentsBelow(bound) => format!("DELETE FROM p WHERE id < {bound}"),
            Self::UpdateParent(old, new) => format!("UPDATE p SET id = {new} WHERE id = {old}"),
            Self::ShiftParents(bound, delta) => {
                format!("UPDATE p SET id = id + {delta} WHERE id < {bound}")
            }
            Self::UpdateChild(cid, pid) => {
                format!("UPDATE c SET pid = {} WHERE id = {cid}", literal(*pid))
            }
            Self::DeleteChild(cid) => format!("DELETE FROM c WHERE id = {cid}"),
        }
    }
}

fn literal(value: Option<i64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "NULL".to_owned(),
    }
}

/// The tables as the statements should leave them.
#[derive(Debug, Clone, Default)]
struct Model {
    parents: BTreeSet<i64>,
    children: BTreeMap<i64, Option<i64>>,
    /// The DEFAULT of `c.pid`. `None` means it has none, so the default is NULL.
    default: Option<i64>,
}

impl Model {
    /// The children that reference `key`, in id order.
    fn referencing(&self, key: i64) -> Vec<i64> {
        self.children
            .iter()
            .filter(|(_, pid)| **pid == Some(key))
            .map(|(cid, _)| *cid)
            .collect()
    }

    /// Applies `step` if the database should accept it, and reports whether it did. A refused step
    /// changes nothing.
    fn accept(&mut self, step: &Step, on_delete: Action, on_update: Action) -> bool {
        let mut next = self.clone();
        if next.apply(step, on_delete, on_update) {
            *self = next;
            true
        } else {
            false
        }
    }

    fn apply(&mut self, step: &Step, on_delete: Action, on_update: Action) -> bool {
        match *step {
            Step::InsertParent(key) => {
                if self.parents.contains(&key) {
                    return false;
                }
                self.parents.insert(key);
                true
            }
            Step::InsertChild(cid, pid) => {
                if self.children.contains_key(&cid) {
                    return false;
                }
                if pid.is_some_and(|p| !self.parents.contains(&p)) {
                    return false;
                }
                self.children.insert(cid, pid);
                true
            }
            Step::InsertChildDefault(cid) => {
                self.apply(&Step::InsertChild(cid, self.default), on_delete, on_update)
            }
            Step::UpdateChild(cid, pid) => {
                if !self.children.contains_key(&cid) {
                    return true;
                }
                if pid.is_some_and(|p| !self.parents.contains(&p)) {
                    return false;
                }
                self.children.insert(cid, pid);
                true
            }
            Step::DeleteChild(cid) => {
                self.children.remove(&cid);
                true
            }
            Step::DeleteParent(key) => {
                let removed: Vec<i64> =
                    self.parents.iter().copied().filter(|&k| k == key).collect();
                self.delete_parents(&removed, on_delete)
            }
            Step::DeleteParentsBelow(bound) => {
                let removed: Vec<i64> = self
                    .parents
                    .iter()
                    .copied()
                    .filter(|&k| k < bound)
                    .collect();
                self.delete_parents(&removed, on_delete)
            }
            Step::UpdateParent(old, new) => {
                if !self.parents.contains(&old) || old == new {
                    return true;
                }
                self.rekey(&[(old, new)], on_update)
            }
            Step::ShiftParents(bound, delta) => {
                let pairs: Vec<(i64, i64)> = self
                    .parents
                    .iter()
                    .copied()
                    .filter(|&k| k < bound)
                    .map(|k| (k, k + delta))
                    .collect();
                if pairs.is_empty() {
                    return true;
                }
                self.rekey(&pairs, on_update)
            }
        }
    }

    /// Removes the parent rows `removed`. NO ACTION refuses while a child references one of them.
    fn delete_parents(&mut self, removed: &[i64], on_delete: Action) -> bool {
        if removed.is_empty() {
            return true;
        }
        let referencing: Vec<i64> = removed.iter().flat_map(|&k| self.referencing(k)).collect();
        match on_delete {
            Action::Refuse => {
                if !referencing.is_empty() {
                    return false;
                }
            }
            Action::Cascade => {
                for cid in referencing {
                    self.children.remove(&cid);
                }
            }
            Action::SetNull => {
                for cid in referencing {
                    self.children.insert(cid, None);
                }
            }
            Action::SetDefault => {
                if referencing.is_empty() {
                    // No row is written, so the default is never checked.
                } else if self
                    .default
                    .is_some_and(|d| removed.contains(&d) || !self.parents.contains(&d))
                {
                    return false;
                }
                for cid in referencing {
                    self.children.insert(cid, self.default);
                }
            }
        }
        for key in removed {
            self.parents.remove(key);
        }
        true
    }

    /// Re-keys the parent rows in `pairs`, each from its old key to its new key. The statement fails
    /// on a duplicate key at its end. NO ACTION refuses an old key that is absent at the end while a
    /// child still references it. CASCADE and SET NULL act on the children of every re-keyed row.
    fn rekey(&mut self, pairs: &[(i64, i64)], on_update: Action) -> bool {
        let olds: BTreeSet<i64> = pairs.iter().map(|(old, _)| *old).collect();
        let news: BTreeSet<i64> = pairs.iter().map(|(_, new)| *new).collect();
        let remaining: BTreeSet<i64> = self.parents.difference(&olds).copied().collect();
        if news.len() != pairs.len() || !remaining.is_disjoint(&news) {
            return false;
        }
        let final_keys: BTreeSet<i64> = remaining.union(&news).copied().collect();
        match on_update {
            Action::Refuse => {
                let dangling = olds
                    .iter()
                    .filter(|old| !final_keys.contains(old))
                    .any(|&old| !self.referencing(old).is_empty());
                if dangling {
                    return false;
                }
            }
            Action::Cascade => {
                // Every child is found before any child moves, so a child that moves onto a key
                // another row gives up is not moved again.
                let moves: Vec<(i64, Option<i64>)> = pairs
                    .iter()
                    .flat_map(|&(old, new)| {
                        self.referencing(old)
                            .into_iter()
                            .map(move |cid| (cid, Some(new)))
                    })
                    .collect();
                for (cid, pid) in moves {
                    self.children.insert(cid, pid);
                }
            }
            Action::SetNull | Action::SetDefault => {
                let value = if on_update == Action::SetDefault {
                    self.default
                } else {
                    None
                };
                let cleared: Vec<i64> = pairs
                    .iter()
                    .flat_map(|&(old, _)| self.referencing(old))
                    .collect();
                if !cleared.is_empty() && value.is_some_and(|d| !final_keys.contains(&d)) {
                    return false;
                }
                for cid in cleared {
                    self.children.insert(cid, value);
                }
            }
        }
        self.parents = final_keys;
        true
    }
}

fn arb_action() -> impl Strategy<Value = Action> {
    prop_oneof![
        Just(Action::Refuse),
        Just(Action::Cascade),
        Just(Action::SetNull),
        Just(Action::SetDefault),
    ]
}

fn arb_key() -> impl Strategy<Value = i64> {
    0i64..8
}

fn arb_pid() -> impl Strategy<Value = Option<i64>> {
    prop::option::of(arb_key())
}

fn arb_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        arb_key().prop_map(Step::InsertParent),
        (arb_key(), arb_pid()).prop_map(|(cid, pid)| Step::InsertChild(cid, pid)),
        arb_key().prop_map(Step::InsertChildDefault),
        arb_key().prop_map(Step::DeleteParent),
        (0i64..9).prop_map(Step::DeleteParentsBelow),
        (arb_key(), arb_key()).prop_map(|(old, new)| Step::UpdateParent(old, new)),
        (0i64..9, 1i64..4).prop_map(|(bound, delta)| Step::ShiftParents(bound, delta)),
        (arb_key(), arb_pid()).prop_map(|(cid, pid)| Step::UpdateChild(cid, pid)),
        arb_key().prop_map(Step::DeleteChild),
    ]
}

fn exec(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Result<Output, ExecError> {
    let statement = parse(sql)
        .unwrap_or_else(|e| panic!("`{sql}` should parse: {e}"))
        .remove(0);
    execute(tree, txn, &statement)
}

fn database_parents(tree: &mut BTree<SimVfs>, txn: TxnId) -> BTreeSet<i64> {
    match exec(tree, txn, "SELECT id FROM p").unwrap() {
        Output::Rows(set) => set
            .rows
            .iter()
            .map(|row| match row[0] {
                Value::Integer(key) => key,
                ref other => panic!("unexpected key {other:?}"),
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn database_children(tree: &mut BTree<SimVfs>, txn: TxnId) -> BTreeMap<i64, Option<i64>> {
    match exec(tree, txn, "SELECT id, pid FROM c").unwrap() {
        Output::Rows(set) => set
            .rows
            .iter()
            .map(|row| {
                let cid = match row[0] {
                    Value::Integer(cid) => cid,
                    ref other => panic!("unexpected id {other:?}"),
                };
                let pid = match row[1] {
                    Value::Integer(pid) => Some(pid),
                    Value::Null => None,
                    ref other => panic!("unexpected pid {other:?}"),
                };
                (cid, pid)
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn the_database_matches_the_model_after_every_statement(
        on_delete in arb_action(),
        on_update in arb_action(),
        default in arb_pid(),
        steps in prop::collection::vec(arb_step(), 1..40),
    ) {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
        let txn = tree.begin().unwrap();
        exec(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)").unwrap();
        exec(
            &mut tree,
            txn,
            &format!(
                "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER {} REFERENCES p (id) ON DELETE {} ON UPDATE {})",
                default.map_or(String::new(), |d| format!("DEFAULT {d}")),
                on_delete.sql(),
                on_update.sql()
            ),
        )
        .unwrap();

        let mut model = Model {
            default,
            ..Model::default()
        };
        for step in &steps {
            let predicted = model.accept(step, on_delete, on_update);
            let result = exec(&mut tree, txn, &step.sql());
            prop_assert_eq!(
                result.is_ok(),
                predicted,
                "step {:?} (on delete {:?}, on update {:?}): {:?}",
                step,
                on_delete,
                on_update,
                result.as_ref().err()
            );
            prop_assert_eq!(database_parents(&mut tree, txn), model.parents.clone(), "parents after {:?}", step);
            prop_assert_eq!(database_children(&mut tree, txn), model.children.clone(), "children after {:?}", step);
        }
        tree.commit(txn).unwrap();
    }
}
