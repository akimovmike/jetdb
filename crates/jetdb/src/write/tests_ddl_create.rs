//! Teeth for `create_table`, the DDL state and `verify_output`
//! (docs/write-plan-p4.md, D4b). A child of the preflight tests, so it uses
//! their helpers.

use std::collections::BTreeSet;
use std::io::Cursor;

use super::*;
use crate::catalog::{find_table, read_catalog};
use crate::format::ObjectType;
use crate::write::fsck::{fsck, FsckReport};
use crate::write::pages::PAGE_SIZE;
use crate::write::tdef_new::Segments;
use crate::write::tdef_raw::{COUNT_BLOCKS, IDX_SLOTS};

/// Every byte of every page of the overlay, and what is dirty: the state a
/// failed call must leave as it was.
fn snapshot(s: &mut WriteSession) -> (u32, BTreeSet<u32>, Vec<Vec<u8>>) {
    let count = s.reader.page_count();
    let pages = (0..count)
        .map(|p| s.reader.read_page_copy(p).unwrap())
        .collect();
    (count, s.reader.dirty_pages(), pages)
}

fn output(s: &mut WriteSession) -> Vec<u8> {
    let mut v = Vec::new();
    s.save_to(&mut v)
        .unwrap_or_else(|e| panic!("the save refuses: {e}"));
    v
}

fn report_of(bytes: &[u8]) -> FsckReport {
    let mut r = PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap();
    fsck(&mut r).unwrap()
}

fn primary(name: &str, c: &str) -> IndexSpec {
    let mut i = index(name, &[(c, Order::Asc)]);
    i.primary = true;
    i
}

fn unique(name: &str, cols: &[(&str, Order)]) -> IndexSpec {
    let mut i = index(name, cols);
    i.unique = true;
    i
}

/// The table of `create_then_insert_rows_same_session`.
fn rows_spec(name: &str) -> TableSpec {
    TableSpec {
        name: name.to_string(),
        columns: vec![
            col("id", NewType::AutoLong),
            col("code", NewType::Text(30)),
            col("n", NewType::Long),
            col("note", NewType::Memo),
        ],
        indexes: vec![
            primary("pk_id", "id"),
            unique("ux_code", &[("code", Order::Asc)]),
            index("ix_n", &[("n", Order::Desc)]),
        ],
        created: 46012.5,
    }
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

/// The values of `rows`, in order.
fn values(rows: Vec<(crate::write::RowId, Vec<Value>)>) -> Vec<Vec<Value>> {
    rows.into_iter().map(|(_, v)| v).collect()
}

// ---------------------------------------------------------------------------
// create_then_insert_rows_same_session
// ---------------------------------------------------------------------------

#[test]
fn create_then_insert_rows_same_session() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    let source_findings = s.source_report.findings.clone();
    let spec = rows_spec("n_rows");
    s.create_table(&spec).unwrap();
    assert!(s.ddl.contains_key("n_rows"));

    let mut ids = Vec::new();
    for i in 0..50 {
        ids.push(
            s.insert(
                "n_rows",
                &[
                    ("code", text(&format!("code{i:03}"))),
                    ("n", Value::Long((i * 7) % 11)),
                    ("note", text(&format!("note {i}"))),
                ],
            )
            .unwrap(),
        );
    }
    let gone: Vec<_> = [3, 10, 21, 33, 47].iter().map(|&i| ids[i]).collect();
    assert_eq!(s.delete("n_rows", &gone).unwrap(), 5);
    // A key update: a column of the unique index and of a plain one.
    assert_eq!(
        s.update("n_rows", &[ids[1]], &[("code", text("zz-one"))])
            .unwrap(),
        1
    );
    assert_eq!(
        s.update("n_rows", &[ids[2], ids[5]], &[("n", Value::Long(99))])
            .unwrap(),
        2
    );
    let want = values(s.rows("n_rows").unwrap());
    assert_eq!(want.len(), 45);

    let bytes = output(&mut s);
    let report = report_of(&bytes);
    assert_eq!(report.findings, source_findings, "fsck findings");
    for i in 0..3u16 {
        let scope = report
            .index_scopes
            .get(&("n_rows".to_string(), i))
            .unwrap_or_else(|| panic!("no scope for index {i}"));
        assert!(scope.checked, "index {i} is not checked");
        assert!(scope.digest.is_some(), "index {i}");
    }

    // Reopen: through a session and through the plain reader.
    let mut again = WriteSession::from_bytes(bytes.clone()).unwrap();
    assert_eq!(values(again.rows("n_rows").unwrap()), want);
    let mut reader = PageReader::open_reader(Cursor::new(bytes)).unwrap();
    let page = find_table(&read_catalog(&mut reader).unwrap(), "n_rows")
        .unwrap()
        .table_page;
    let def = read_table_def(&mut reader, "n_rows", page).unwrap();
    let plain = data::read_table_rows(&mut reader, &def).unwrap();
    assert_eq!(plain.skipped_rows, 0);
    assert_eq!(plain.rows, want);
    // The AutoNumber counter went on from the rows made before.
    let id_at = 0;
    assert!(want.iter().any(|r| r[id_at] == Value::Long(50)));
    println!("n_rows: {} rows, 3 indexes checked", want.len());
}

// ---------------------------------------------------------------------------
// create_table_matches_dao_shape
// ---------------------------------------------------------------------------

/// `k_empty` of the p3 fixtures, under another name.
fn k_empty(name: &str) -> TableSpec {
    TableSpec {
        name: name.to_string(),
        columns: vec![col("id", NewType::Long), col("v", NewType::Long)],
        indexes: vec![primary("pk_empty", "id")],
        created: 46012.5,
    }
}

/// The bytes of a DAO-written tdef that are state or junk (the D3 mask, see
/// `tests_tdef_new::masked`): the row count and AutoNumber counter, the
/// bytes 28..39 of the header, the statistics of each count block, the order
/// byte of each unused slot of a real section and its bytes +42..45.
fn junk_mask(oracle: &[u8]) -> Vec<usize> {
    let seg = Segments::split(oracle).unwrap();
    let mut m: Vec<usize> = (16..24).chain(28..40).collect();
    let mut at = COUNT_BLOCKS;
    for _ in &seg.count_blocks {
        m.extend(at + 4..at + 8);
        at += 12;
    }
    at += 25 * seg.columns.len() + seg.col_names.iter().map(Vec::len).sum::<usize>();
    for sec in &seg.real {
        let used = (0..IDX_SLOTS)
            .take_while(|&k| u16::from_le_bytes([sec[4 + 3 * k], sec[5 + 3 * k]]) != 0xFFFF)
            .count();
        for k in used..IDX_SLOTS {
            m.push(at + 4 + 3 * k + 2);
        }
        m.extend(at + 42..at + 46);
        at += 52;
    }
    m
}

fn put32(page: &mut [u8], at: usize, v: u32) {
    page[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

#[test]
fn create_table_matches_dao_shape() {
    let mut compared = 0;
    for file in ["p3-jet4.mdb", "p3-ace12.accdb", "p3-ace14.accdb"] {
        let Some(mut s) = fixture(file) else { continue };
        // The oracle: `k_empty` as Access wrote it, at T, T+1, T+2.
        let (t_old, oracle) = {
            let mut r =
                PageReader::open_reader(Cursor::new(std::fs::read(fixture_path(file)).unwrap()))
                    .unwrap();
            let t = find_table(&read_catalog(&mut r).unwrap(), "k_empty")
                .unwrap()
                .table_page;
            let pages: Vec<Vec<u8>> = (t..t + 3).map(|p| r.read_page_copy(p).unwrap()).collect();
            (t, pages)
        };
        let t = s.reader.page_count();
        s.create_table(&k_empty("k_new")).unwrap();
        assert_eq!(s.reader.page_count(), t + 3, "{file}: T, H and one root");
        let ours: Vec<Vec<u8>> = (t..t + 3)
            .map(|p| s.reader.read_page_copy(p).unwrap())
            .collect();

        // T: the oracle with its page numbers mapped T -> T'.
        let mut want = oracle[0].clone();
        let seg = Segments::split(&want).unwrap();
        let real_at = COUNT_BLOCKS
            + 12
            + 25 * seg.columns.len()
            + seg.col_names.iter().map(Vec::len).sum::<usize>();
        let pg = |p: u32, row: u32| (p << 8) | row;
        let pointers = [
            (55, pg(t_old + 1, 0), pg(t + 1, 0)),
            (59, pg(t_old + 1, 1), pg(t + 1, 1)),
            (real_at + 34, pg(t_old + 1, 2), pg(t + 1, 2)),
            (real_at + 38, t_old + 2, t + 2),
        ];
        for (at, old, new) in pointers {
            assert_eq!(
                u32::from_le_bytes(want[at..at + 4].try_into().unwrap()),
                old,
                "{file}: the oracle's pointer at {at}"
            );
            put32(&mut want, at, new);
        }
        let mask = junk_mask(&oracle[0]);
        for &i in &mask {
            assert_eq!(ours[0][i], 0, "{file}: our junk byte {i} is not 0");
        }
        let diff = (0..PAGE_SIZE).find(|i| ours[0][*i] != want[*i] && !mask.contains(i));
        assert!(
            diff.is_none(),
            "{file} T: offset {diff:?}: ours {:#04x}, oracle {:#04x}",
            ours[0][diff.unwrap_or(0)],
            want[diff.unwrap_or(0)]
        );

        // H: three 69-byte map rows; the oracle with its root's bit moved.
        let mut want = oracle[1].clone();
        let row2 = PAGE_SIZE - 69 * 3;
        let bit = |p: u32| (row2 + 5 + (p / 8) as usize, 1u8 << (p % 8));
        let (b, m) = bit(t_old + 2);
        assert_ne!(want[b] & m, 0, "{file}: the oracle has its root's bit");
        want[b] &= !m;
        let (b, m) = bit(t + 2);
        want[b] |= m;
        assert!(
            ours[1] == want,
            "{file} H: first difference at {:?}",
            (0..PAGE_SIZE).find(|&i| ours[1][i] != want[i])
        );

        // The root: an empty leaf owned by T.
        let mut want = oracle[2].clone();
        put32(&mut want, 4, t);
        assert!(
            ours[2] == want,
            "{file} root: first difference at {:?}",
            (0..PAGE_SIZE).find(|&i| ours[2][i] != want[i])
        );
        compared += 1;
        println!(
            "{file}: T {t}, H {}, root {} equal to k_empty",
            t + 1,
            t + 2
        );
    }
    println!("{compared} cohorts compared");
}

// ---------------------------------------------------------------------------
// create_table_catalog_row_and_aces
// ---------------------------------------------------------------------------

#[test]
fn create_table_catalog_row_and_aces() {
    let mut checked = 0;
    for file in ["p3-jet4.mdb", "p3-ace12.accdb", "p3-ace14.accdb"] {
        let Some(mut s) = fixture(file) else { continue };
        let spec = rows_spec("n_cat");
        let pre = preflight(&mut s, &spec).unwrap();
        s.create_table(&spec).unwrap();
        let bytes = output(&mut s);

        let mut r = PageReader::open_reader(Cursor::new(bytes)).unwrap();
        let catalog = read_catalog(&mut r).unwrap();
        let cat = find_table(&catalog, "n_cat").unwrap();
        assert_eq!(cat.table_page, pre.next_page, "{file}: Id is the tdef page");
        let def = read_table_def(&mut r, "MSysObjects", CATALOG_PAGE).unwrap();
        let rows = data::read_table_rows(&mut r, &def).unwrap().rows;
        let at = |n: &str| def.columns.iter().position(|c| c.name == n).unwrap();
        let mine: Vec<_> = rows
            .iter()
            .filter(|r| r[at("Name")] == text("n_cat"))
            .collect();
        assert_eq!(mine.len(), 1, "{file}");
        let row = mine[0];
        // F9, every column.
        let expect = |n: &str| -> Value {
            match n {
                "Id" => Value::Long(pre.next_page as i32),
                "ParentId" => Value::Long(pre.tables_container_id),
                "Name" => text("n_cat"),
                "Type" => Value::Int(1),
                "Flags" => Value::Long(0),
                "Owner" => Value::Binary(pre.owner.clone()),
                "DateCreate" | "DateUpdate" => Value::Timestamp(46012.5),
                _ => Value::Null,
            }
        };
        for (c, v) in def.columns.iter().zip(row) {
            assert_eq!(*v, expect(&c.name), "{file}: MSysObjects.{}", c.name);
        }
        // The Tables container and MSysDb of the same file.
        let container = rows
            .iter()
            .find(|r| r[at("Name")] == text("Tables") && r[at("Type")] == Value::Int(3))
            .unwrap();
        assert_eq!(container[at("Id")], Value::Long(pre.tables_container_id));
        let msysdb = rows
            .iter()
            .find(|r| r[at("Name")] == text("MSysDb"))
            .unwrap();
        assert_eq!(msysdb[at("Owner")], row[at("Owner")], "{file}: Owner");

        // ACEs: the inheritable ACEs of the container, the placeholder
        // replaced by the owner, nothing else for this table.
        let adef = {
            let page = find_table(&read_catalog(&mut r).unwrap(), "MSysACEs")
                .unwrap()
                .table_page;
            read_table_def(&mut r, "MSysACEs", page).unwrap()
        };
        let arows = data::read_table_rows(&mut r, &adef).unwrap().rows;
        let aat = |n: &str| adef.columns.iter().position(|c| c.name == n).unwrap();
        let mut got: Vec<(Vec<u8>, i32)> = arows
            .iter()
            .filter(|r| r[aat("ObjectId")] == Value::Long(pre.next_page as i32))
            .map(|r| {
                assert_eq!(r[aat("FInheritable")], Value::Bool(false), "{file}");
                let (Value::Binary(sid), Value::Long(acm)) = (&r[aat("SID")], &r[aat("ACM")])
                else {
                    panic!("{r:?}")
                };
                (sid.clone(), *acm)
            })
            .collect();
        got.sort();
        let mut want = pre.aces.clone();
        want.sort();
        assert_eq!(got, want, "{file}");
        let cohort = caps::cohort(s.reader.header().version).unwrap();
        assert_eq!(got.len(), if cohort == Cohort::Jet4 { 2 } else { 3 });
        checked += 1;
        println!("{file}: catalog row and {} ACE rows as derived", got.len());
    }
    println!("{checked} cohorts checked");
}

// ---------------------------------------------------------------------------
// create_table_saves_through_gate
// ---------------------------------------------------------------------------

/// The local tables of `s` by name with the result of reading each: its
/// definition and its rows, or `None` when the session refuses it.
fn read_all(s: &mut WriteSession) -> Vec<(String, Option<Vec<Vec<Value>>>)> {
    let names: Vec<String> = s
        .catalog()
        .unwrap()
        .into_iter()
        .filter(|e| e.object_type == ObjectType::Table)
        .map(|e| e.name)
        .collect();
    names
        .into_iter()
        .map(|n| {
            let read = s
                .table_def(&n)
                .ok()
                .and_then(|_| s.rows(&n).ok())
                .map(values);
            (n, read)
        })
        .collect()
}

#[test]
fn create_table_saves_through_gate() {
    const FILES: [(&str, bool); 8] = [
        ("p2-jet4.mdb", true),
        ("p2-ace14.accdb", true),
        ("p3-jet4.mdb", true),
        ("p3-ace12.accdb", true),
        ("p3-ace14.accdb", true),
        ("V2007/testV2007.accdb", false),
        ("V2010/testV2010.accdb", false),
        ("V2010/calcFieldTestV2010.accdb", false),
    ];
    let mut done = 0;
    for (name, in_fixtures) in FILES {
        let Some(mut s) = base(name, in_fixtures) else {
            continue;
        };
        let source_findings = s.source_report.findings.clone();
        let before = read_all(&mut s);
        let spec = spec("n_gate");
        s.create_table(&spec).unwrap();
        let bytes = output(&mut s);
        assert_eq!(report_of(&bytes).findings, source_findings, "{name}");

        let mut again = WriteSession::from_bytes(bytes).unwrap();
        let listed = again
            .catalog()
            .unwrap()
            .iter()
            .filter(|e| e.name == "n_gate" && e.object_type == ObjectType::Table)
            .count();
        assert_eq!(listed, 1, "{name}: the catalog lists the table once");
        let def = again.table_def("n_gate").unwrap();
        assert_eq!(
            def.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["id", "label", "made"],
            "{name}"
        );
        assert_eq!(def.indexes.len(), 1, "{name}");
        assert_eq!(def.indexes[0].name, "pk_id", "{name}");
        assert!(again.rows("n_gate").unwrap().is_empty(), "{name}");

        // Every table that was there still resolves by name, with its rows.
        let after = read_all(&mut again);
        for (n, rows) in &before {
            let (_, now) = after
                .iter()
                .find(|(m, _)| m == n)
                .unwrap_or_else(|| panic!("{name}: table {n} is gone"));
            assert_eq!(rows.is_some(), now.is_some(), "{name}: {n} resolves");
            let (Some(old), Some(new)) = (rows, now) else {
                continue;
            };
            match n.as_str() {
                // The two tables DDL adds rows to.
                "MSysObjects" => assert_eq!(new.len(), old.len() + 1, "{name}: {n}"),
                "MSysACEs" => assert!(new.len() > old.len(), "{name}: {n}"),
                _ => assert_eq!(old, new, "{name}: rows of {n}"),
            }
        }
        done += 1;
        println!("{name}: n_gate saved, {} tables still read", before.len());
    }
    println!("{done} files");
}

// ---------------------------------------------------------------------------
// create_table_rolls_back_each_step
// ---------------------------------------------------------------------------

/// Resets the fault counter when a test ends, a panic included.
struct FaultGuard;

impl Drop for FaultGuard {
    fn drop(&mut self) {
        FAULT_AT.with(|c| c.set(None));
    }
}

#[test]
fn create_table_rolls_back_each_step() {
    let _guard = FaultGuard;
    for file in ["p3-jet4.mdb", "p3-ace14.accdb"] {
        let Some(mut s) = fixture(file) else { continue };
        let spec = rows_spec("n_fault");
        let source_findings = s.source_report.findings.clone();
        let aces = preflight(&mut s, &spec).unwrap().aces.len();
        // T, H, 3 roots, the tdef, the catalog row, the ACE rows.
        let steps = 1 + 1 + 3 + 1 + 1 + aces;
        let before = snapshot(&mut s);
        let mut failed = 0;
        for k in 0.. {
            FAULT_AT.with(|c| c.set(Some(k)));
            STEPS.with(|c| c.set(0));
            match s.create_table(&spec) {
                Ok(()) => {
                    assert!(k >= steps, "{file}: step {k} did not fail");
                    break;
                }
                Err(WriteError::Unsupported(m)) => {
                    assert!(m.contains("injected fault"), "{file}: step {k}: {m}");
                    failed += 1;
                    assert!(s.ddl.is_empty(), "{file}: step {k} left the DDL state");
                    assert!(
                        snapshot(&mut s) == before,
                        "{file}: step {k} left the overlay changed"
                    );
                }
                Err(e) => panic!("{file}: step {k}: {e}"),
            }
            assert!(k < 100, "the create never succeeds");
        }
        FAULT_AT.with(|c| c.set(None));
        assert_eq!(failed, steps, "{file}: steps that failed");
        assert!(s.ddl.contains_key("n_fault"), "{file}");
        // A valid create after the faults, and a save.
        s.create_table(&rows_spec("n_after")).unwrap();
        let bytes = output(&mut s);
        assert_eq!(report_of(&bytes).findings, source_findings, "{file}");
        println!("{file}: {failed} faults rolled back, then create + save passed");
    }
}

// ---------------------------------------------------------------------------
// create_table_rebuilds_ddl_indexes_when_untouched (C1, C2)
// ---------------------------------------------------------------------------

/// What `rebuild_indexes` reports inside a scope that is rolled back.
fn rebuilt_in_scope(s: &mut WriteSession) -> BTreeSet<(String, u16)> {
    s.reader.begin();
    let r = s.rebuild_indexes();
    s.reader.rollback();
    r.unwrap()
}

#[test]
fn create_table_rebuilds_ddl_indexes_when_untouched() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    // A table of the file that nothing touched, claimed by the DDL state:
    // its owned pages are not dirty and nothing at all is dirty (C1: the
    // `dirty.is_empty()` early return and the `is_disjoint` skip are
    // bypassed for a DDL table only).
    assert!(s.reader.dirty_pages().is_empty());
    assert!(rebuilt_in_scope(&mut s).is_empty(), "no DDL, nothing dirty");
    s.ddl.insert(
        "k_empty".to_string(),
        DdlEntry {
            base: DdlBase::Spec(k_empty("k_empty")),
            added: Vec::new(),
        },
    );
    let want: BTreeSet<_> = [("k_empty".to_string(), 0u16)].into();
    assert_eq!(rebuilt_in_scope(&mut s), want);
    s.ddl.clear();

    // A table made in the session: every one of its indexes is rebuilt
    // although none of its pages has a row (the catalog tables' indexes are
    // key-dirty and rebuilt too).
    s.create_table(&rows_spec("n_c1")).unwrap();
    let want: BTreeSet<_> = (0..3u16).map(|i| ("n_c1".to_string(), i)).collect();
    let all = rebuilt_in_scope(&mut s);
    let mine: BTreeSet<_> = all.iter().filter(|(t, _)| t == "n_c1").cloned().collect();
    assert_eq!(mine, want);
    assert!(all
        .iter()
        .all(|(t, _)| ["n_c1", "MSysObjects", "MSysACEs"].contains(&t.as_str())));
    // `keyable` counts its indexes as scoped (C2) although the source report
    // has no scope for them.
    let t = Table::load(&mut s, "n_c1").unwrap();
    assert!(s.keyable(&t.name, &t.def, &t.raw).is_ok());
    assert!(s
        .source_report
        .index_scopes
        .keys()
        .all(|(table, _)| table != "n_c1"));
}

// ---------------------------------------------------------------------------
// create_table_refuses_after_preflight
// ---------------------------------------------------------------------------

#[test]
fn create_table_refuses_after_preflight() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    s.create_table(&spec("Dup")).unwrap();
    let before = snapshot(&mut s);
    let ddl_before: Vec<String> = s.ddl.keys().cloned().collect();
    for name in ["Dup", "dup", "DUP"] {
        match s.create_table(&spec(name)) {
            Err(WriteError::Unsupported(m)) => assert!(
                m.starts_with(&format!("create table {name}: "))
                    && m.contains("collides with the existing object"),
                "{m}"
            ),
            other => panic!("{name}: {other:?}"),
        }
        assert!(snapshot(&mut s) == before, "{name}: the overlay changed");
        assert_eq!(s.ddl.keys().cloned().collect::<Vec<_>>(), ddl_before);
    }
    // A spec problem and a time that is no number refuse the same way.
    let mut bad = spec("Bad");
    bad.created = f64::NAN;
    assert!(s.create_table(&bad).is_err());
    let mut bad = spec("Bad2");
    bad.indexes.push(primary("pk_two", "label"));
    assert!(s.create_table(&bad).is_err());
    assert!(snapshot(&mut s) == before);
}

// ---------------------------------------------------------------------------
// verify_output_refuses_tampered_row
// ---------------------------------------------------------------------------

/// A session with `n_tamper` created.
fn with_table() -> Option<(WriteSession, TableSpec)> {
    let mut s = fixture("p3-ace14.accdb")?;
    let spec = rows_spec("n_tamper");
    s.create_table(&spec).unwrap();
    Some((s, spec))
}

/// The `Unsupported` text of a refused save.
fn save_refusal(s: &mut WriteSession) -> String {
    let mut v = Vec::new();
    match s.save_to(&mut v) {
        Err(WriteError::Unsupported(m)) => m,
        Err(e) => panic!("expected Unsupported, got {e:?}"),
        Ok(()) => panic!("the save accepted a tampered output"),
    }
}

/// Flip a byte of `bytes` on the data page `page`, inside the row `row`.
fn flip_in_row(s: &mut WriteSession, page: u32, row: usize, find: &[u8]) {
    let mut p = s.reader.read_page_copy(page).unwrap();
    let (start, end) = crate::write::umap::row_span(&p, row).unwrap();
    let at = p[start..end]
        .windows(find.len())
        .position(|w| w == find)
        .unwrap_or_else(|| panic!("{find:02x?} is not in row {row} of page {page}"));
    p[start + at] ^= 0x01;
    write_page(s, page, p);
}

fn at_of(s: &mut WriteSession, table: &str, col: &str) -> usize {
    s.table_def(table)
        .unwrap()
        .columns
        .iter()
        .position(|c| c.name == col)
        .unwrap()
}

#[test]
fn verify_output_refuses_tampered_row() {
    let Some((mut control, _)) = with_table() else {
        return;
    };
    // The control: the same session untampered saves.
    output(&mut control);

    // Through the public non-key update of MSysObjects.
    let updates: [(&str, Value); 4] = [
        ("DateUpdate", Value::Timestamp(46013.0)),
        ("DateCreate", Value::Timestamp(46013.0)),
        ("LvProp", Value::Binary(vec![1, 2, 3, 4])),
        ("Flags", Value::Long(2)),
    ];
    for (col, v) in updates {
        let (mut s, _) = with_table().unwrap();
        let name_at = at_of(&mut s, "MSysObjects", "Name");
        let (id, _) = s
            .rows("MSysObjects")
            .unwrap()
            .into_iter()
            .find(|(_, r)| r[name_at] == text("n_tamper"))
            .unwrap();
        s.update("MSysObjects", &[id], &[(col, v)])
            .unwrap_or_else(|e| panic!("update {col}: {e}"));
        let m = save_refusal(&mut s);
        assert!(m.starts_with("DDL post-check: "), "{col}: {m}");
        assert!(m.contains("n_tamper"), "{col}: {m}");
        println!("{col}: {m}");
    }

    // Through a direct edit of the overlay pages.
    // (what, table, column whose bytes are found in the row, finder)
    for what in [
        "Owner",
        "ParentId",
        "ACE",
        "ACE ObjectId set",
        "column name",
        "index order",
    ] {
        let (mut s, _) = with_table().unwrap();
        let pre = preflight(&mut s, &spec("Other")).unwrap();
        // T, H and three roots.
        let t = pre.next_page - 5;
        match what {
            "Owner" | "ParentId" => {
                let name_at = at_of(&mut s, "MSysObjects", "Name");
                let (id, _) = s
                    .rows("MSysObjects")
                    .unwrap()
                    .into_iter()
                    .find(|(_, r)| r[name_at] == text("n_tamper"))
                    .unwrap();
                let find: Vec<u8> = if what == "Owner" {
                    pre.owner.clone()
                } else {
                    pre.tables_container_id.to_le_bytes().to_vec()
                };
                // The first match in the row: the Owner bytes, or ParentId
                // (the fixed part comes first).
                flip_in_row(&mut s, id.page, usize::from(id.row), &find);
            }
            "ACE" => {
                let at = at_of(&mut s, "MSysACEs", "ObjectId");
                let (id, _) = s
                    .rows("MSysACEs")
                    .unwrap()
                    .into_iter()
                    .find(|(_, r)| r[at] == Value::Long(t as i32))
                    .unwrap();
                let sid = pre.aces[0].0.clone();
                flip_in_row(&mut s, id.page, usize::from(id.row), &sid);
            }
            "ACE ObjectId set" => {
                // One ACE row too many for the table: a copy of another's.
                let mut row = ace_rows(&pre, t)[0].clone();
                row[0] = ("ACM", Value::Long(1));
                insert_internal(&mut s, DdlToken(()), SysTable::Aces, &row).unwrap();
            }
            "column name" => {
                // `label` is not a column here; rename `code` to `cade`.
                let mut p = s.reader.read_page_copy(t).unwrap();
                let w: Vec<u8> = "code".encode_utf16().flat_map(u16::to_le_bytes).collect();
                let at = p.windows(w.len()).position(|x| x == w).unwrap();
                p[at + 2] = b'a';
                write_page(&mut s, t, p);
            }
            "index order" => {
                // The order byte of the first slot of the second real index.
                let mut p = s.reader.read_page_copy(t).unwrap();
                let seg = Segments::split(&p).unwrap();
                let at = COUNT_BLOCKS
                    + 12 * 3
                    + 25 * seg.columns.len()
                    + seg.col_names.iter().map(Vec::len).sum::<usize>()
                    + 52
                    + 4
                    + 2;
                assert_eq!(p[at], 1, "ux_code is ascending");
                p[at] = 0;
                write_page(&mut s, t, p);
            }
            _ => unreachable!(),
        }
        let m = save_refusal(&mut s);
        assert!(m.starts_with("DDL post-check: "), "{what}: {m}");
        println!("{what}: {m}");
    }
}

#[test]
fn verify_output_source_base_needs_the_added_index() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    // `k_empty` of the fixture, as a table with a DDL base of raw bytes.
    let page = {
        let catalog = s.catalog().unwrap();
        find_table(&catalog, "k_empty").unwrap().table_page
    };
    let raw = s.reader.read_page_copy(page).unwrap();
    let entry = DdlEntry {
        base: DdlBase::Source(raw),
        added: Vec::new(),
    };
    assert_eq!(entry.index_count(), 1, "the real index of k_empty");
    let mut more = entry.clone();
    more.added.push(index("ix_v", &[("v", Order::Asc)]));
    assert_eq!(more.index_count(), 2);
    // D5: a base of raw bytes with nothing added is the table as it is.
    s.ddl.insert("k_empty".to_string(), entry);
    let mut v = Vec::new();
    s.save_to(&mut v).unwrap();
    // An index that `create_index` never built is refused.
    s.ddl.insert("k_empty".to_string(), more);
    let e = format!("{:?}", s.save_to(&mut Vec::new()).unwrap_err());
    assert!(e.contains("ix_v") || e.contains("index 1"), "{e}");
}

// ---------------------------------------------------------------------------
// ddl_corpus_census
// ---------------------------------------------------------------------------

#[test]
fn ddl_corpus_census() {
    let files = all_files();
    if files.is_empty() {
        eprintln!("SKIP: no testdata and no write fixtures");
        return;
    }
    let mut accepted: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut refusals: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (label, path) in &files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut s = match WriteSession::from_bytes(bytes) {
            Ok(s) => s,
            Err(e) => {
                refusals
                    .entry(format!("does not open for writing: {e}"))
                    .or_default()
                    .push(label.clone());
                continue;
            }
        };
        let source_findings = s.source_report.findings.clone();
        match s.create_table(&spec("NewTable")) {
            Ok(()) => {
                let mut v = Vec::new();
                match s.save_to(&mut v) {
                    Ok(()) => {
                        let after = report_of(&v).findings;
                        if after == source_findings {
                            accepted.push(label.clone());
                        } else {
                            failures.push(format!("{label}: findings changed: {after:?}"));
                        }
                    }
                    Err(e) => failures.push(format!("{label}: the save fails: {e}")),
                }
            }
            Err(e) => {
                let m = e.to_string().replace("create table NewTable: ", "");
                let m: String = m.chars().take(110).collect();
                refusals.entry(m).or_default().push(label.clone());
            }
        }
    }
    println!("create + save passed ({}):", accepted.len());
    for a in &accepted {
        println!("  {a}");
    }
    for (why, who) in &refusals {
        println!("refused ({}): {why}", who.len());
        for w in who {
            println!("  {w}");
        }
    }
    println!(
        "{} accepted, {} refused, {} save failures",
        accepted.len(),
        refusals.values().map(Vec::len).sum::<usize>(),
        failures.len()
    );
    for f in &failures {
        println!("FAILURE {f}");
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---------------------------------------------------------------------------
// emit_p4_smoke
// ---------------------------------------------------------------------------

/// `n_all`: every type the spec allows and every index shape.
fn n_all() -> TableSpec {
    let desc = index("ix_dt_desc", &[("dt", Order::Desc)]);
    let mut ign = index("ix_ign", &[("cur", Order::Asc)]);
    ign.ignore_nulls = true;
    let mut req = index("ix_req", &[("int16", Order::Asc)]);
    req.required = true;
    TableSpec {
        name: "n_all".to_string(),
        columns: vec![
            col("id", NewType::AutoLong),
            col("flag", NewType::Bool),
            col("byt", NewType::Byte),
            col("int16", NewType::Int),
            col("lng", NewType::Long),
            col("sgl", NewType::Single),
            col("dbl", NewType::Double),
            col("cur", NewType::Currency),
            col("dt", NewType::DateTime),
            col("guid", NewType::Guid),
            col("txt", NewType::Text(40)),
            col("memo", NewType::Memo),
            col("ole", NewType::Ole),
        ],
        indexes: vec![
            primary("pk_id", "id"),
            unique("ux_txt", &[("txt", Order::Asc)]),
            desc,
            unique("ix_comp", &[("lng", Order::Asc), ("dt", Order::Desc)]),
            ign,
            req,
        ],
        created: 46012.5,
    }
}

fn n_empty() -> TableSpec {
    TableSpec {
        name: "n_empty".to_string(),
        columns: vec![col("v", NewType::Long)],
        indexes: vec![],
        created: 46012.75,
    }
}

#[test]
#[ignore = "writes the VM smoke outputs to tests/write-fixtures/p4-smoke/"]
fn emit_p4_smoke() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/write-fixtures/p4-smoke");
    std::fs::create_dir_all(&dir).unwrap();
    let bases: [(&str, bool, &str); 4] = [
        ("p3-jet4.mdb", true, "smoke-p3-jet4.mdb"),
        ("p3-ace12.accdb", true, "smoke-p3-ace12.accdb"),
        ("p3-ace14.accdb", true, "smoke-p3-ace14.accdb"),
        (
            "V2010/calcFieldTestV2010.accdb",
            false,
            "smoke-calcFieldTestV2010.accdb",
        ),
    ];
    let mut written = 0;
    for (name, in_fixtures, out) in bases {
        let Some(mut s) = base(name, in_fixtures) else {
            eprintln!("skipping {name}");
            continue;
        };
        s.create_table(&n_all()).unwrap();
        s.create_table(&n_empty()).unwrap();
        for i in 0..20i32 {
            s.insert(
                "n_all",
                &[
                    ("flag", Value::Bool(i % 2 == 0)),
                    ("byt", Value::Byte(i as u8)),
                    ("int16", Value::Int(i as i16 - 5)),
                    ("lng", Value::Long(i * 1000)),
                    ("sgl", Value::Float(i as f32 * 0.5)),
                    ("dbl", Value::Double(f64::from(i) * 1.25)),
                    ("cur", Value::Money(format!("{i}.2500"))),
                    ("dt", Value::Timestamp(46000.0 + f64::from(i))),
                    (
                        "guid",
                        Value::Guid(format!("{{00000000-0000-4000-8000-{i:012x}}}")),
                    ),
                    ("txt", text(&format!("row {i:02}"))),
                    ("memo", text(&format!("memo text {i}"))),
                    ("ole", Value::Binary(vec![i as u8; 8])),
                ],
            )
            .unwrap_or_else(|e| panic!("{name}: row {i}: {e}"));
        }
        let path = dir.join(out);
        let bytes = output(&mut s);
        std::fs::write(&path, bytes).unwrap();
        println!("{}", path.display());
        written += 1;
    }
    println!("{written} files written");
}

#[path = "tests_ddl_index.rs"]
mod index_tests;

// ---------------------------------------------------------------------------
// A new table may share its name with an object of another container
// ---------------------------------------------------------------------------

/// Names are unique per container: an object that is not under the Tables
/// container (a relationship, the `AccessLayout` storage rows; a form or
/// macro would do the same) does not clash with a new table. The post-check
/// finds the table's catalog row by Type 1 and the Tables container, not by
/// name alone, so the save succeeds.
#[test]
fn create_table_named_like_an_object_of_another_container() {
    let mut tried = 0;
    for file in ["p3-jet4.mdb", "p3-ace12.accdb", "p3-ace14.accdb"] {
        let Some(mut s) = fixture(file) else { continue };
        let pre = preflight(&mut s, &rows_spec("Probe")).unwrap();
        let objs = read_objects(&mut s).unwrap();
        let names: Vec<String> = objs
            .iter()
            .filter(|o| {
                o.ty != TYPE_TABLE
                    && o.parent != i64::from(pre.tables_container_id)
                    && !o.name.starts_with("MSys")
                    && check_table_name("t", &o.name).is_ok()
                    && text_key(pre.collation, pre.enc, &o.name).is_ok()
            })
            .map(|o| o.name.clone())
            .collect();
        assert!(!names.is_empty(), "{file}: no object of another container");
        for name in names {
            let mut s = fixture(file).unwrap();
            let source = s.source_report.findings.clone();
            s.create_table(&rows_spec(&name))
                .unwrap_or_else(|e| panic!("{file}: create_table({name}): {e}"));
            for i in 0..3 {
                s.insert(
                    &name,
                    &[("code", text(&format!("c{i}"))), ("n", Value::Long(i))],
                )
                .unwrap();
            }
            let want = values(s.rows(&name).unwrap());
            let bytes = output(&mut s);
            assert_eq!(report_of(&bytes).findings, source, "{file} {name}");
            verify_output(&bytes, &s.ddl).unwrap();
            let mut again = WriteSession::from_bytes(bytes).unwrap();
            assert_eq!(values(again.rows(&name).unwrap()), want, "{file} {name}");
            println!("{file}: a table named like the non-table object {name:?} saved");
            tried += 1;
        }
    }
    assert!(tried > 0 || fixture("p3-jet4.mdb").is_none());
}
