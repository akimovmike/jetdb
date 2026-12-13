//! Teeth for the index rebuild at save and for the save scope (bead B5):
//! which indexes are rebuilt, that the session is the same after every save,
//! how the trees grow and shrink, and the guards of `free_page`.
//!
//! The API still refuses inserts and deletes on indexed tables, so the edits
//! here are raw: they drive `pages::add_row` / `set_flags` and the row count
//! of the tdef directly, the way the P2 tests do.

use std::collections::BTreeMap;

use super::super::encode::encode;
use super::super::keys::Collation;
use super::super::pages::{add_row, empty_data_page, set_flags, FLAG_DELETED};
use super::super::rows::{Encoded, RawRow};
use super::super::tests::{load, reader};
use super::super::{Finding, FindingKind, Severity};
use super::tests_alloc::state;
use super::tests_fixtures::{fixture, unproven_text, FIXTURES, P3_FIXTURES};
use super::*;

type Key = (String, u16);

fn open(name: &str) -> Option<WriteSession> {
    fixture(name).map(|b| WriteSession::from_bytes(b).unwrap_or_else(|e| panic!("{name}: {e}")))
}

fn p3() -> Vec<(&'static str, WriteSession)> {
    P3_FIXTURES
        .into_iter()
        .filter_map(|(name, _)| open(name).map(|s| (name, s)))
        .collect()
}

fn save_bytes(s: &mut WriteSession) -> Result<Vec<u8>, WriteError> {
    let mut out = Vec::new();
    s.save_to(&mut out)?;
    Ok(out)
}

pub(super) fn info(s: &mut WriteSession, table: &str) -> (u32, RawTdef, TableDef) {
    let tdef = find_table(&read_catalog(&mut s.reader).unwrap(), table)
        .unwrap()
        .table_page;
    let raw = tdef_raw::parse(&mut Pages::new(&mut s.reader), tdef).unwrap();
    let def = read_table_def(&mut s.reader, table, tdef).unwrap();
    (tdef, raw, def)
}

/// A value for every column the key types cover (and short text), derived
/// from `seed`, so that distinct seeds give distinct keys in every index.
fn seeded(def: &TableDef, seed: i64) -> Vec<(String, Value)> {
    def.columns
        .iter()
        .filter_map(|c| {
            let v = match c.col_type {
                crate::format::ColumnType::Long => Value::Long(seed as i32),
                crate::format::ColumnType::Int => Value::Int((seed % 30_000) as i16),
                crate::format::ColumnType::Byte => Value::Byte((seed % 200) as u8),
                crate::format::ColumnType::Double => Value::Double(seed as f64 * 1.5 + 0.25),
                crate::format::ColumnType::Float => Value::Float(seed as f32 + 0.5),
                crate::format::ColumnType::Money => Value::Money(format!("{seed}.2500")),
                crate::format::ColumnType::Timestamp => Value::Timestamp(40_000.0 + seed as f64),
                crate::format::ColumnType::Boolean => Value::Bool(seed % 2 == 0),
                crate::format::ColumnType::Text if c.col_size >= 40 => {
                    Value::Text(format!("raw{seed}"))
                }
                _ => return None,
            };
            Some((c.name.clone(), v))
        })
        .collect()
}

pub(super) fn bump_count(s: &mut WriteSession, tdef: u32, delta: i64) {
    let mut page = s.reader.read_page_copy(tdef).unwrap();
    let n = i64::from(u32::from_le_bytes(page[16..20].try_into().unwrap())) + delta;
    page[16..20].copy_from_slice(&(n as u32).to_le_bytes());
    s.reader.write_page(tdef, page).unwrap();
}

/// Add the rows of `seeds` to `table` as bytes: placed like `insert` places
/// them, the row count bumped, no index touched.
fn raw_add(s: &mut WriteSession, table: &str, seeds: impl IntoIterator<Item = i64>) {
    let (tdef, raw, def) = info(s, table);
    s.staged(|s| {
        for seed in seeds {
            let mut row = RawRow::empty(&def, raw.max_cols, raw.var_cols)?;
            for (name, v) in seeded(&def, seed) {
                let col = def.columns.iter().find(|c| c.name == name).unwrap();
                row.set(table, col, encode(col, &v)?)?;
            }
            let bytes = row.to_bytes();
            let page_no = s.place_row(
                raw.owned_map,
                raw.free_map,
                tdef,
                bytes.len(),
                empty_data_page(4096, tdef),
            )?;
            let mut page = s.reader.read_page_copy(page_no)?;
            add_row(&mut page, &bytes, 0)?;
            s.reader.write_page(page_no, page)?;
            bump_count(s, tdef, 1);
        }
        Ok(())
    })
    .unwrap();
}

/// Add one row of `values` to `table` as bytes (like `raw_add`, but the
/// columns are given, so a value the API would refuse or not key can go in).
pub(super) fn raw_add_row(s: &mut WriteSession, table: &str, values: &[(&str, Value)]) {
    let (_, _, def) = info(s, table);
    let encoded: Vec<(&str, Encoded)> = values
        .iter()
        .map(|(name, v)| {
            let col = def.columns.iter().find(|c| c.name == *name).unwrap();
            (*name, encode(col, v).unwrap())
        })
        .collect();
    raw_add_encoded(s, table, &encoded);
}

/// `raw_add_row` with the column bytes given too: a Text value stored
/// compressed (`FF FE` + one byte per char), as Access does, goes in as
/// `Encoded::Var`.
pub(super) fn raw_add_encoded(s: &mut WriteSession, table: &str, values: &[(&str, Encoded)]) {
    let (tdef, raw, def) = info(s, table);
    s.staged(|s| {
        let mut row = RawRow::empty(&def, raw.max_cols, raw.var_cols)?;
        for (name, e) in values {
            let col = def.columns.iter().find(|c| c.name == *name).unwrap();
            row.set(table, col, e.clone())?;
        }
        let bytes = row.to_bytes();
        let page_no = s.place_row(
            raw.owned_map,
            raw.free_map,
            tdef,
            bytes.len(),
            empty_data_page(4096, tdef),
        )?;
        let mut page = s.reader.read_page_copy(page_no)?;
        add_row(&mut page, &bytes, 0)?;
        s.reader.write_page(page_no, page)?;
        bump_count(s, tdef, 1);
        Ok(())
    })
    .unwrap();
}

/// Flag the rows `ids` of `table` deleted (plain rows only), count them off.
pub(super) fn raw_delete(s: &mut WriteSession, table: &str, ids: &[RowId]) {
    let (tdef, _, _) = info(s, table);
    let mut by_page: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    for id in ids {
        by_page.entry(id.page).or_default().push(id.row);
    }
    s.staged(|s| {
        for (page_no, rows) in by_page {
            let mut page = s.reader.read_page_copy(page_no)?;
            for row in rows {
                set_flags(&mut page, usize::from(row), FLAG_DELETED)?;
            }
            s.reader.write_page(page_no, page)?;
        }
        bump_count(s, tdef, -(ids.len() as i64));
        Ok(())
    })
    .unwrap();
}

/// What `rebuild_indexes` would rebuild now, run in a scope of its own and
/// undone.
fn rebuilt_now(s: &mut WriteSession) -> Result<BTreeSet<Key>, WriteError> {
    s.reader.begin();
    let r = s.rebuild_indexes();
    s.reader.rollback();
    r
}

fn keys(table: &str, n: u16) -> BTreeSet<Key> {
    (0..n).map(|i| (table.to_string(), i)).collect()
}

fn tree_of(s: &mut WriteSession, root: u32) -> btree::Tree {
    btree::walk(&mut Pages::new(&mut s.reader), &mut BTreeSet::new(), root)
}

/// The pages the global map marks free, within the file (the map marks the
/// pages past its end free as well).
fn global_free(s: &mut WriteSession) -> BTreeSet<u32> {
    let count = s.reader.page_count();
    let (_, page, start, end) = s.map_row(1 << 8).unwrap();
    let mut pages = umap::inline_pages(&page[start..end]).unwrap();
    pages.retain(|&p| p < count);
    pages
}

fn index_map(s: &mut WriteSession, pg_row: u32) -> umap::UsageMap {
    umap::decode(&mut Pages::new(&mut s.reader), pg_row).unwrap()
}

/// The output verifies the rebuilt indexes fully, and holds no finding the
/// source did not hold.
fn assert_clean(src: &FsckReport, out: &[u8], rebuilt: &BTreeSet<Key>, what: &str) -> FsckReport {
    let rep = fsck(&mut reader(out.to_vec())).unwrap();
    for k in rebuilt {
        let scope = rep
            .index_scopes
            .get(k)
            .unwrap_or_else(|| panic!("{what}: no scope for {k:?}"));
        assert!(scope.checked, "{what}: {k:?} is not checked");
        let about: Vec<&Finding> = rep
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some(&k.0) && f.index == Some(k.1))
            .collect();
        assert!(about.is_empty(), "{what}: {k:?}: {about:?}");
    }
    for f in &rep.findings {
        assert!(src.findings.contains(f), "{what}: new finding {f:?}");
    }
    assert!(
        !rep.findings.iter().any(|f| f.severity == Severity::Error),
        "{what}"
    );
    rep
}

fn text_of(e: WriteError) -> String {
    match e {
        WriteError::Unsupported(m) => m,
        e => panic!("expected Unsupported, got {e}"),
    }
}

// -- which indexes are rebuilt ------------------------------------------------

#[test]
fn save_rebuilds_only_key_dirty_indexes() {
    // A non-key update of a keyed table: nothing is rebuilt, and the output is
    // what P2 serialized.
    for (name, _) in FIXTURES {
        let Some(mut s) = open(name) else { continue };
        let ids: Vec<RowId> = s.rows("p2_keyed").unwrap().iter().map(|r| r.0).collect();
        assert_eq!(
            s.update(
                "p2_keyed",
                &ids[3..5],
                &[("amt", Value::Money("99.5000".into()))]
            )
            .unwrap(),
            2
        );
        assert_eq!(rebuilt_now(&mut s).unwrap(), BTreeSet::new(), "{name}");
        let out = save_bytes(&mut s).unwrap();
        assert!(out == serialize(&mut s.reader, 0).unwrap(), "{name}");
    }
    // A raw row add to k_auto: every index of k_auto, and no other table's.
    for (name, mut s) in p3() {
        let src = s.source_report.clone();
        raw_add(&mut s, "k_auto", [1000]);
        let want = keys("k_auto", 7);
        assert_eq!(rebuilt_now(&mut s).unwrap(), want, "{name}");
        let out = save_bytes(&mut s).unwrap();
        assert!(out != load_fixture(name), "{name}");
        assert_clean(&src, &out, &want, name);
        let mut reopened = WriteSession::from_bytes(out).unwrap();
        assert_eq!(reopened.rows("k_auto").unwrap().len(), 51, "{name}");
        assert_eq!(reopened.rows("k_wide").unwrap().len(), 3000, "{name}");
    }
}

fn load_fixture(name: &str) -> Vec<u8> {
    fixture(name).unwrap()
}

#[test]
fn p2_non_key_update_adds_no_refusal() {
    // The P2 fixtures: a non-key update of a keyed and of a text-keyed table
    // saves, and nothing is key-dirty.
    for (name, _) in FIXTURES {
        let Some(mut s) = open(name) else { continue };
        for (table, col) in [("p2_keyed", "amt"), ("p2_textkey", "name")] {
            let ids: Vec<RowId> = s.rows(table).unwrap().iter().map(|r| r.0).collect();
            let v = if col == "amt" {
                Value::Money("12.0000".into())
            } else {
                Value::Text("renamed".into())
            };
            s.update(table, &ids[1..3], &[(col, v)]).unwrap();
            assert_eq!(
                rebuilt_now(&mut s).unwrap(),
                BTreeSet::new(),
                "{name} {table}"
            );
            save_bytes(&mut s).unwrap_or_else(|e| panic!("{name} {table}: {e}"));
        }
    }
    // The corpus: every page written again with its own bytes digests every
    // index of every table as it was, so no table, keyable or not, is
    // key-dirty.
    let mut files = Vec::new();
    super::tests::corpus(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    let mut checked = 0;
    for path in files.iter().step_by(4) {
        let Ok(mut s) = WriteSession::from_bytes(std::fs::read(path).unwrap()) else {
            continue;
        };
        for p in 1..s.reader.page_count() {
            let bytes = s.reader.read_page_copy(p).unwrap();
            s.reader.raw_overlay_insert(p, bytes);
        }
        let rebuilt = rebuilt_now(&mut s).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert!(rebuilt.is_empty(), "{}: {rebuilt:?}", path.display());
        checked += 1;
    }
    assert!(checked >= 15, "only {checked} corpus files");
}

// -- the save scope -----------------------------------------------------------

#[test]
fn save_leaves_session_unchanged() {
    for (name, mut s) in p3() {
        raw_add(&mut s, "k_auto", [1000, 1001]);
        raw_add(&mut s, "k_wide", 10_000..10_400);
        let before = state(&mut s);
        // A save that passes.
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(!s.reader.in_scope(), "{name}");
        assert!(
            state(&mut s) == before,
            "{name}: a passing save changed the session"
        );
        assert!(out != before.0, "{name}: the output is the stale overlay");
        // The same again: same bytes.
        assert!(save_bytes(&mut s).unwrap() == out, "{name}");

        // A save refused by the gate after the rebuild wrote: the row count
        // of k_auto is off by one.
        let tdef = info(&mut s, "k_auto").0;
        s.staged(|s| {
            bump_count(s, tdef, 1);
            Ok(())
        })
        .unwrap();
        let before = state(&mut s);
        match save_bytes(&mut s) {
            Err(WriteError::Refused(f)) => {
                assert!(
                    f.iter().any(|f| f.kind == FindingKind::RowCountMismatch),
                    "{f:?}"
                )
            }
            Err(e) => panic!("{name}: {e}"),
            Ok(_) => panic!("{name}: a wrong row count saved"),
        }
        assert!(!s.reader.in_scope(), "{name}");
        assert!(
            state(&mut s) == before,
            "{name}: a refused save changed the session"
        );
    }
    // A save refused by the rebuild itself: a raw-added row whose code is
    // outside the proven set cannot be keyed.
    for (name, _) in FIXTURES {
        let Some(mut s) = open(name) else { continue };
        let coll = Collation::of(info(&mut s, "p2_textkey").1.columns[0].sort).unwrap();
        raw_add_row(
            &mut s,
            "p2_textkey",
            &[("code", Value::Text(unproven_text(coll, "Q")))],
        );
        let before = state(&mut s);
        assert!(save_bytes(&mut s).is_err(), "{name}");
        assert!(state(&mut s) == before, "{name}");
    }
}

#[test]
fn serialize_still_refuses_foreign_scope() {
    let Some(mut s) = open("p3-jet4.mdb") else {
        return;
    };
    s.reader.begin();
    assert!(matches!(
        serialize(&mut s.reader, 0),
        Err(WriteError::Unsupported(_))
    ));
    // A save refuses too, and leaves the scope of the other as it was.
    let mut out = Vec::new();
    assert!(matches!(
        s.save_to(&mut out),
        Err(WriteError::Unsupported(_))
    ));
    assert!(out.is_empty());
    assert!(s.reader.in_scope());
    s.reader.rollback();
    assert!(!s.reader.in_scope());
    assert!(save_bytes(&mut s).is_ok());
}

// A target that aborts on panic (wasm32-wasip1) cannot catch one, and has no
// session left to inspect afterwards.
#[cfg(panic = "unwind")]
#[test]
fn save_rolls_back_on_rebuild_panic() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let Some(mut s) = open("p3-jet4.mdb") else {
        return;
    };
    raw_add(&mut s, "k_auto", [1000]);
    let before = state(&mut s);
    REBUILD_PANIC.with(|p| p.set(true));
    let r = catch_unwind(AssertUnwindSafe(|| save_bytes(&mut s)));
    REBUILD_PANIC.with(|p| p.set(false));
    assert!(r.is_err(), "the hook did not panic");
    assert!(!s.reader.in_scope(), "the save scope was left open");
    assert!(state(&mut s) == before);
    // The session is usable: the same save now passes.
    assert!(save_bytes(&mut s).is_ok());
}

#[test]
fn rebuild_fault_at_every_write_step_restores_state() {
    type Scenario = fn(&mut WriteSession);
    // Growth takes the allocation path (a page, its global bit, its map bit),
    // shrinking the free path; k_wide is cut so that its rebuild frees pages.
    let scenarios: [(&str, Scenario); 4] = [
        ("add to k_auto", |s| raw_add(s, "k_auto", [1000])),
        ("grow k_auto", |s| raw_add(s, "k_auto", 1000..1800)),
        ("empty k_auto", |s| {
            let ids: Vec<RowId> = s.rows("k_auto").unwrap().iter().map(|r| r.0).collect();
            raw_delete(s, "k_auto", &ids);
        }),
        ("shrink k_wide", |s| {
            let ids: Vec<RowId> = s.rows("k_wide").unwrap().iter().map(|r| r.0).collect();
            raw_delete(s, "k_wide", &ids[..ids.len() * 9 / 10]);
        }),
    ];
    for (file, _) in &P3_FIXTURES[..1] {
        for (what, scenario) in scenarios {
            let mut s = open(file).unwrap();
            scenario(&mut s);
            let before = state(&mut s);
            let mut steps = None;
            for k in 0..100_000 {
                s.reader.fail_writes_after(Some(k));
                let r = save_bytes(&mut s);
                s.reader.fail_writes_after(None);
                match r {
                    Ok(_) => {
                        steps = Some(k);
                        break;
                    }
                    Err(WriteError::File(FileError::Io(e))) => {
                        assert!(e.to_string().contains("injected"), "{e}");
                        assert!(!s.reader.in_scope(), "{what} step {k}: scope left open");
                        assert!(state(&mut s) == before, "{what} step {k}: state changed");
                    }
                    Err(e) => panic!("{what} step {k}: {e}"),
                }
            }
            let steps = steps.unwrap_or_else(|| panic!("{what}: the save never succeeded"));
            println!("{what}: {steps} write steps");
            assert!(steps >= 7, "{what}: only {steps} writes");
            assert!(state(&mut s) == before, "{what}");
        }
    }
}

// -- the rebuilt trees --------------------------------------------------------

#[test]
fn rebuild_keeps_root_and_ascending_leaves() {
    for (name, mut s) in p3() {
        raw_add(&mut s, "k_auto", [1000]);
        raw_add(&mut s, "k_wide", 10_000..12_500);
        let mut olds = Vec::new();
        for table in ["k_auto", "k_wide"] {
            let (tdef, raw, _) = info(&mut s, table);
            for (i, idx) in raw.real_idxs.iter().enumerate() {
                let old = tree_of(&mut s, idx.root);
                assert!(old.defects.is_empty(), "{name} {table} {i}");
                olds.push((table, i, tdef, idx.clone(), old));
            }
        }
        s.reader.begin();
        let rebuilt = s.rebuild_indexes().unwrap();
        assert_eq!(rebuilt.len(), olds.len(), "{name}");
        let mut grew = false;
        for (table, i, tdef, idx, old) in &olds {
            // The tdef was written by the raw edit, not by the rebuild.
            assert!(
                !s.reader.dirty_pages().is_empty() && {
                    let (_, raw, _) = info(&mut s, table);
                    raw.real_idxs[*i].root == idx.root
                        && raw.real_idxs[*i].usage_map == idx.usage_map
                },
                "{name} {table} {i}: the real-index section changed"
            );
            let new = tree_of(&mut s, idx.root);
            assert!(
                new.defects.is_empty() && new.more.is_empty(),
                "{name} {table} {i}"
            );
            assert!(new.pages.contains(&idx.root));
            // Leaves in key order take ascending page numbers.
            assert!(
                new.leaves.windows(2).all(|w| w[0] < w[1]),
                "{name} {table} {i}: leaves {:?}",
                new.leaves
            );
            // Pages are the root, the old pages ascending, then new ones: the
            // old tree's pages are all kept while the tree grows or holds,
            // and the leaves are the lowest of the non-root pages.
            let non_root: Vec<u32> = new
                .pages
                .iter()
                .copied()
                .filter(|&p| p != idx.root)
                .collect();
            if new.pages.len() >= old.pages.len() {
                assert!(old.pages.is_subset(&new.pages), "{name} {table} {i}");
            }
            if !new.leaves.contains(&idx.root) {
                assert_eq!(
                    new.leaves[..],
                    non_root[..new.leaves.len()],
                    "{name} {table} {i}"
                );
            }
            grew |= new.pages.len() > old.pages.len();
            let _ = tdef;
        }
        assert!(grew, "{name}: no tree grew");
        s.reader.rollback();
    }
}

#[test]
fn rebuild_grows_tree_appends_pages_into_index_map() {
    for (name, mut s) in p3() {
        let src = s.source_report.clone();
        let (_, raw, _) = info(&mut s, "k_wide");
        let idx = raw.real_idxs[0].clone();
        let old_map = index_map(&mut s, idx.usage_map);
        let old_tree = tree_of(&mut s, idx.root);
        let pages_before = s.reader.page_count();
        raw_add(&mut s, "k_wide", 10_000..12_000);
        let appended_by_rows = s.reader.page_count() - pages_before;
        let rows_pages = s.reader.page_count();
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
        let rep = assert_clean(&src, &out, &keys("k_wide", 1), name);
        assert_eq!(rep.stats.pages, out.len() as u32 / 4096);
        assert!(
            out.len() as u32 / 4096 > rows_pages,
            "{name}: no index page was appended ({appended_by_rows} for the rows)"
        );

        let mut o = WriteSession::from_bytes(out).unwrap();
        let map = index_map(&mut o, idx.usage_map);
        let tree = tree_of(&mut o, idx.root);
        assert!(tree.defects.is_empty(), "{name}");
        assert_eq!(map.pages, tree.pages, "{name}: the map is the tree");
        assert!(old_tree.pages.is_subset(&tree.pages), "{name}");
        let new_pages: Vec<u32> = tree.pages.difference(&old_tree.pages).copied().collect();
        assert!(
            new_pages.len() >= 10,
            "{name}: {} new pages",
            new_pages.len()
        );
        assert!(new_pages
            .iter()
            .all(|&p| p >= rows_pages || p >= pages_before));
        // Allocated: marked used in the global map.
        let global = global_free(&mut o);
        assert!(new_pages.iter().all(|p| !global.contains(p)), "{name}");
        println!(
            "{name}: {} -> {} tree pages, map {} -> {} (reference: {})",
            old_tree.pages.len(),
            tree.pages.len(),
            old_map.pages.len(),
            map.pages.len(),
            !map.map_pages.is_empty()
        );
    }
}

#[test]
fn rebuild_shrinks_tree_frees_surplus_pages() {
    for (name, mut s) in p3() {
        let src = s.source_report.clone();
        let leaks = |r: &FsckReport| {
            r.findings
                .iter()
                .filter(|f| f.kind == FindingKind::PageLeak)
                .count()
        };
        let (_, raw, _) = info(&mut s, "k_wide");
        let idx = raw.real_idxs[0].clone();
        let old_tree = tree_of(&mut s, idx.root);
        let ids: Vec<RowId> = s.rows("k_wide").unwrap().iter().map(|r| r.0).collect();
        let doomed: Vec<RowId> = ids
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 10 != 0)
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(doomed.len(), 2700);
        raw_delete(&mut s, "k_wide", &doomed);
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
        let rep = assert_clean(&src, &out, &keys("k_wide", 1), name);
        assert_eq!(leaks(&rep), leaks(&src), "{name}: new PageLeak");

        let mut o = WriteSession::from_bytes(out).unwrap();
        let tree = tree_of(&mut o, idx.root);
        let map = index_map(&mut o, idx.usage_map);
        let global = global_free(&mut o);
        assert_eq!(map.pages, tree.pages, "{name}");
        let freed: Vec<u32> = old_tree.pages.difference(&tree.pages).copied().collect();
        assert!(
            freed.len() >= 30,
            "{name}: only {} pages freed",
            freed.len()
        );
        assert!(tree.pages.is_subset(&old_tree.pages), "{name}");
        for p in &freed {
            assert!(global.contains(p), "{name}: page {p} is not free");
            assert!(
                !map.pages.contains(p),
                "{name}: page {p} is still in the map"
            );
        }
        // Nothing else became free: the free pages grew by exactly these.
        let before = global_free(&mut s);
        let gained: Vec<u32> = global.difference(&before).copied().collect();
        assert_eq!(gained, freed, "{name}");
        assert_eq!(o.reader.page_count(), s.reader.page_count(), "{name}");
    }
}

#[test]
fn rebuild_to_and_from_empty() {
    for (name, mut s) in p3() {
        let src = s.source_report.clone();
        // Every row of k_auto deleted: all seven indexes are one empty leaf.
        let ids: Vec<RowId> = s.rows("k_auto").unwrap().iter().map(|r| r.0).collect();
        raw_delete(&mut s, "k_auto", &ids);
        // The first row of an empty table.
        raw_add(&mut s, "k_empty", [7]);
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut want = keys("k_auto", 7);
        want.extend(keys("k_empty", 1));
        assert_clean(&src, &out, &want, name);
        let mut reopened = WriteSession::from_bytes(out).unwrap();
        assert!(reopened.rows("k_auto").unwrap().is_empty());
        assert_eq!(reopened.rows("k_empty").unwrap().len(), 1);
    }
}

/// P3b T6: a key-dirty Text index is rebuilt now (its keys are in the proven
/// set), and the save passes with the index `checked`. A value outside the
/// proven set, or an unproven table, still refuses the save and writes
/// nothing. (Was: the rebuild refused every Text index.)
#[test]
fn rebuild_refuses_key_dirty_text_index() {
    for (name, version) in FIXTURES {
        let Some(mut s) = open(name) else { continue };
        let coll = Collation::of(info(&mut s, "p2_textkey").1.columns[0].sort).unwrap();
        let _ = version;
        let index = s.table_def("p2_textkey").unwrap().indexes[0].name.clone();
        let src = s.source_report.clone();
        let rows_before = s.rows("p2_textkey").unwrap().len();

        // The twin that still refuses: nothing proven (the old behaviour).
        raw_add_row(&mut s, "p2_textkey", &[("code", Value::Text("ZZ9".into()))]);
        let before = state(&mut s);
        crate::write::collate::proven::nothing_proven(|| {
            let m = text_of(save_bytes(&mut s).unwrap_err());
            assert!(
                m.contains("p2_textkey") && m.contains(&index),
                "{name}: {m}"
            );
        });
        assert!(state(&mut s) == before, "{name}: something was written");
        assert!(!s.reader.in_scope());

        // The proven set: the save rebuilds the index, and it is checked.
        let want = keys("p2_textkey", 1);
        assert_eq!(rebuilt_now(&mut s).unwrap(), want, "{name}");
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_clean(&src, &out, &want, name);
        assert!(
            state(&mut s) == before,
            "{name}: the save changed the session"
        );
        let mut reopened = WriteSession::from_bytes(out).unwrap();
        assert_eq!(
            reopened.rows("p2_textkey").unwrap().len(),
            rows_before + 1,
            "{name}"
        );

        // The twin that still refuses: a code outside the proven set. The row
        // cannot be keyed, so the rebuild refuses and nothing is written.
        raw_add_row(
            &mut s,
            "p2_textkey",
            &[("code", Value::Text(unproven_text(coll, "Q")))],
        );
        let before = state(&mut s);
        let m = text_of(save_bytes(&mut s).unwrap_err());
        assert!(
            m.contains("p2_textkey") && m.contains(&index),
            "{name}: {m}"
        );
        assert!(state(&mut s) == before, "{name}: something was written");
        assert!(!s.reader.in_scope());
    }
}

/// An old row outside the proven set is an unkeyed row of the source: the
/// fsck of the file says `IndexKeyUnchecked`, and `keyable` refuses the table
/// for insert, delete and key update (census B15). Another table of the same
/// file is not held back, and a non-key update is the P2 path.
#[test]
fn old_row_outside_proven_set_refuses_table() {
    for (name, _) in FIXTURES {
        let Some(mut s) = open(name) else { continue };
        let coll = Collation::of(info(&mut s, "p2_textkey").1.columns[0].sort).unwrap();
        // A file that holds the row and an index entry for it, as one written
        // by an engine that knows the key (all_proven stands for it): jetdb
        // with the production table cannot key that row.
        let bytes = crate::write::collate::proven::all_proven(|| {
            raw_add_row(
                &mut s,
                "p2_textkey",
                &[("code", Value::Text(unproven_text(coll, "Q")))],
            );
            save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"))
        });
        let mut s = match WriteSession::from_bytes(bytes) {
            Ok(s) => s,
            Err(WriteError::Refused(f)) => panic!("{name}: {f:#?}"),
            Err(e) => panic!("{name}: {e}"),
        };
        let about: Vec<_> = s
            .source_report
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some("p2_textkey"))
            .collect();
        assert!(!about.is_empty(), "{name}: no finding about the old row");
        assert!(
            about
                .iter()
                .all(|f| f.kind == FindingKind::IndexKeyUnchecked && f.index == Some(0)),
            "{name}: {about:?}"
        );
        let ids: Vec<RowId> = s.rows("p2_textkey").unwrap().iter().map(|r| r.0).collect();
        let words = ["p2_textkey", "IndexKeyUnchecked", "could not be keyed"];
        let before = state(&mut s);
        for m in [
            text_of(
                s.insert("p2_textkey", &[("code", Value::Text("A1".into()))])
                    .unwrap_err(),
            ),
            text_of(s.delete("p2_textkey", &ids[..1]).unwrap_err()),
            text_of(
                s.update(
                    "p2_textkey",
                    &ids[..1],
                    &[("code", Value::Text("A2".into()))],
                )
                .unwrap_err(),
            ),
        ] {
            for w in words {
                assert!(m.contains(w), "{name}: {m:?} lacks {w:?}");
            }
        }
        assert!(state(&mut s) == before, "{name}: a refusal wrote");
        // A non-key update is the P2 path, and another table is untouched.
        s.update(
            "p2_textkey",
            &ids[..1],
            &[("name", Value::Text("renamed".into()))],
        )
        .unwrap();
        s.insert("p2_keyed", &[("id", Value::Long(1000))]).unwrap();
        save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

/// A finding about index `i` of `table`, shaped like the ones p2_textkey
/// carries in the source.
fn index_finding(table: &str, i: u16) -> Finding {
    let mut s = open(FIXTURES[0].0).unwrap();
    let mut f = s
        .source_report
        .findings
        .iter()
        .find(|f| f.object.as_deref() == Some("p2_textkey") && f.index.is_some())
        .unwrap()
        .clone();
    f.object = Some(table.to_string());
    f.index = Some(i);
    let _ = &mut s;
    f
}

#[test]
fn rebuild_refuses_key_dirty_index_with_source_finding() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        // Every column of k_auto has a key encoding, but the source holds a
        // finding about one of its indexes: the checker does not understand it,
        // so it is not rebuilt ("healed") either.
        for (name, mut s) in p3() {
            s.source_report.findings.push(index_finding("k_auto", 2));
            raw_add(&mut s, "k_auto", [1000]);
            let before = state(&mut s);
            let m = text_of(save_bytes(&mut s).unwrap_err());
            assert!(m.contains("k_auto") && m.contains("index"), "{name}: {m}");
            assert!(state(&mut s) == before, "{name}");
        }
    });
}

#[test]
fn rebuild_none_digest_keeps_the_p2_rule_unless_keyable() {
    for (name, mut s) in p3() {
        // The source could not digest an index of k_auto: not keyable, and
        // an untouched-in-effect page write does not make it key-dirty.
        s.source_report
            .index_scopes
            .get_mut(&("k_auto".to_string(), 0))
            .unwrap()
            .digest = None;
        let page = info(&mut s, "k_auto").1.owned_map;
        let data = index_map_pages_of_table(&mut s, page);
        let bytes = s.reader.read_page_copy(data).unwrap();
        s.reader.raw_overlay_insert(data, bytes);
        assert_eq!(rebuilt_now(&mut s).unwrap(), BTreeSet::new(), "{name}");
    }
}

/// The first data page the owned-pages map in `pg_row` has.
fn index_map_pages_of_table(s: &mut WriteSession, pg_row: u32) -> u32 {
    *index_map(s, pg_row).pages.iter().next().unwrap()
}

#[test]
fn rebuild_refuses_unreadable_row_of_keyable_table() {
    // The output digest is None (a row whose key columns cannot be read) on a
    // keyable table: key-dirty, and the rebuild refuses at that row.
    for (name, mut s) in p3() {
        let (tdef, raw, def) = info(&mut s, "k_auto");
        // A whole row, cut short inside its fixed area.
        let mut row = RawRow::empty(&def, raw.max_cols, raw.var_cols).unwrap();
        for (col, v) in seeded(&def, 1000) {
            let c = def.columns.iter().find(|c| c.name == col).unwrap();
            row.set("k_auto", c, encode(c, &v).unwrap()).unwrap();
        }
        let mut bytes = row.to_bytes();
        bytes.drain(10..14);
        s.staged(|s| {
            let page_no = s.place_row(
                raw.owned_map,
                raw.free_map,
                tdef,
                bytes.len(),
                empty_data_page(4096, tdef),
            )?;
            let mut page = s.reader.read_page_copy(page_no)?;
            add_row(&mut page, &bytes, 0)?;
            s.reader.write_page(page_no, page)?;
            bump_count(s, tdef, 1);
            Ok(())
        })
        .unwrap();
        let before = state(&mut s);
        let m = match save_bytes(&mut s) {
            Err(e) => text_of(e),
            Ok(_) => panic!("{name}: a damaged row saved"),
        };
        assert!(m.contains("k_auto") && m.contains("row"), "{name}: {m}");
        assert!(state(&mut s) == before, "{name}");
    }
}

// -- free_page ----------------------------------------------------------------

#[test]
fn free_page_guards() {
    let Some(mut s) = open("p3-jet4.mdb") else {
        return;
    };
    let (_, raw, _) = info(&mut s, "k_wide");
    let idx = raw.real_idxs[0].clone();
    let tree = tree_of(&mut s, idx.root);
    let leaf = tree.leaves[0];
    let count = s.reader.page_count();
    let before = state(&mut s);

    // A page the map does not have: a data page of the table.
    let data = raw.owned_map;
    let data_page = index_map(&mut s, data).pages.into_iter().next().unwrap();
    assert!(!index_map(&mut s, idx.usage_map).pages.contains(&data_page));
    let m = text_of(s.free_page(data_page, &[idx.usage_map]).unwrap_err());
    assert!(m.contains("does not have"), "{m}");
    // A page past the end of the file.
    let m = text_of(s.free_page(count, &[idx.usage_map]).unwrap_err());
    assert!(m.contains("does not have"), "{m}");
    let m = text_of(s.staged(|s| s.set_global_free(count)).unwrap_err());
    assert!(m.contains(&format!("the file has {count} pages")), "{m}");
    // A page in the first map but not in the second.
    let other = info(&mut s, "k_auto").1;
    let m = text_of(
        s.free_page(leaf, &[idx.usage_map, other.real_idxs[0].usage_map])
            .unwrap_err(),
    );
    assert!(m.contains("does not have"), "{m}");
    assert!(
        state(&mut s) == before,
        "a refused free changed the session"
    );

    // A page that is free already (its bit in the global map is set).
    let m = text_of(
        s.staged(|s| {
            s.set_global_free(count - 1)
                .and_then(|()| s.set_global_free(count - 1))
        })
        .unwrap_err(),
    );
    assert!(m.contains("already"), "{m}");
    assert!(state(&mut s) == before);

    // The map row of the global map is not inline with start 0.
    s.reader.begin();
    let (host, mut page, start, _) = s.map_row(1 << 8).unwrap();
    page[start + 1] = 1;
    s.reader.write_page(host, page).unwrap();
    let m = text_of(s.set_global_free(leaf).unwrap_err());
    assert!(m.contains("inline with start page 0"), "{m}");
    s.reader.rollback();
    assert!(state(&mut s) == before);

    // The good case: out of the map, free in the global map, content kept.
    let content = s.reader.read_page_copy(leaf).unwrap();
    s.reader.begin();
    s.free_page(leaf, &[idx.usage_map]).unwrap();
    assert!(!index_map(&mut s, idx.usage_map).pages.contains(&leaf));
    assert!(global_free(&mut s).contains(&leaf));
    assert!(s.reader.read_page_copy(leaf).unwrap() == content);
    // Twice is refused, whichever guard answers.
    assert!(s.free_page(leaf, &[idx.usage_map]).is_err());
    s.reader.rollback();
    assert!(state(&mut s) == before);
}

#[test]
fn free_page_reference_map() {
    // Freeing a page of a reference map clears its bit in the bitmap page.
    let Some(mut s) = open("p3-jet4.mdb") else {
        return;
    };
    let (_, raw, _) = info(&mut s, "k_wide");
    let idx = raw.real_idxs[0].clone();
    while s.reader.page_count() < 500 {
        s.append_empty_data_page("k_empty").unwrap();
    }
    raw_add(&mut s, "k_wide", 10_000..12_500);
    let before = state(&mut s);
    s.reader.begin();
    s.rebuild_indexes().unwrap();
    let map = index_map(&mut s, idx.usage_map);
    assert!(!map.map_pages.is_empty(), "the map is not a reference map");
    let victim = *map.pages.iter().next_back().unwrap();
    s.free_page(victim, &[idx.usage_map]).unwrap();
    assert!(!index_map(&mut s, idx.usage_map).pages.contains(&victim));
    assert!(global_free(&mut s).contains(&victim));
    // A page the bitmap does not have is refused.
    assert!(s.free_page(victim, &[idx.usage_map]).is_err());
    s.reader.rollback();
    assert!(state(&mut s) == before);
}

#[test]
fn fixtures_have_expected_bytes() {
    // The fixtures are what the tests assume: loaded from disk, not generated.
    for (name, _) in P3_FIXTURES {
        let Some(b) = fixture(name) else { continue };
        assert!(b.len() > 100_000 && b.len() % 4096 == 0, "{name}");
    }
    let _ = load;
}

#[test]
fn rebuild_grows_past_inline_map_promotes_it() {
    // The usage map of the index of k_wide is an inline bitmap of 512 pages;
    // pages appended past it need a reference map.
    for (name, mut s) in p3() {
        let src = s.source_report.clone();
        let (_, raw, _) = info(&mut s, "k_wide");
        let idx = raw.real_idxs[0].clone();
        let old_tree = tree_of(&mut s, idx.root);
        assert!(index_map(&mut s, idx.usage_map).map_pages.is_empty());
        while s.reader.page_count() < 500 {
            s.append_empty_data_page("k_empty").unwrap();
        }
        raw_add(&mut s, "k_wide", 10_000..12_500);
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut want = keys("k_wide", 1);
        want.extend(keys("k_empty", 0));
        assert_clean(&src, &out, &want, name);

        let mut o = WriteSession::from_bytes(out).unwrap();
        let map = index_map(&mut o, idx.usage_map);
        let tree = tree_of(&mut o, idx.root);
        assert!(
            !map.map_pages.is_empty(),
            "{name}: the map was not promoted"
        );
        assert_eq!(map.pages, tree.pages, "{name}");
        assert!(old_tree.pages.is_subset(&tree.pages), "{name}");
        assert!(tree.pages.iter().any(|&p| p >= 512), "{name}");
        let global = global_free(&mut o);
        assert!(tree.pages.iter().all(|p| !global.contains(p)), "{name}");
        // Its rows are all there.
        assert_eq!(o.rows("k_wide").unwrap().len(), 5500, "{name}");
    }
}
