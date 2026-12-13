//! Teeth for insert, delete, `rows` and the refusal guards: each test ends
//! in a save that passes fsck and the gate, and a failed call is checked to
//! leave the session byte-identical.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::Path;

use super::super::edit::{walk, AutoAssign, Op, RowId, Table};
use super::super::keys::{self, Collation};
use super::super::pages::{parse_data_page, DataPage, Pages, FLAG_DELETED, FLAG_STUB, FLAG_TARGET};
use super::super::rows::{raw_row, Encoded, RawRow};
use super::super::tdef_raw::{self, RawTdef};
use super::super::{umap, FindingKind, WriteError};
use super::tests::corpus;
use super::tests_alloc::{check, check_gate, fault_everywhere, state};
use super::tests_fixtures::{fixture, unproven_text, FIXTURES};
use super::WriteSession;
use crate::catalog::{find_table, read_catalog};
use crate::data::{read_table_rows, Value};
use crate::file::PageReader;
use crate::format::{column_flags, ColumnType};
use crate::prop::{PropMapType, Property, PropertyMap};
use crate::relationship::read_relationships_in;
use crate::table::{read_table_def, ColumnDef};

/// The R2-F2 premise behind the "enforced relationship" refusal row: every
/// column on either side of an enforced relationship is in a real index of
/// its table, so a table with no index is in no enforced relationship, and a
/// non-key update cannot touch one.
///
/// A relationship flagged NO_REFERENTIAL_INTEGRITY imposes no RI and no
/// cascades, so the premise does not cover it. One corpus case has a side
/// without an index: `V2007/linkerTestV2007.accdb` Table1Table2 (flags 0x2,
/// Table1.Field1 unindexed).
#[test]
fn relationship_columns_are_real_indexed() {
    let mut files = Vec::new();
    corpus(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    let (mut rels, mut cols, mut missing_table, mut skipped) = (0, 0, 0, 0);
    for path in files {
        let bytes = std::fs::read(&path).unwrap();
        let Ok(mut reader) = PageReader::open_reader(Cursor::new(bytes)) else {
            continue;
        };
        if reader.header().version.is_jet3() || !reader.is_plain() {
            continue;
        }
        let Ok(catalog) = read_catalog(&mut reader) else {
            continue;
        };
        let Ok(relationships) = read_relationships_in(&mut reader, &catalog) else {
            continue;
        };
        for rel in relationships {
            if !rel.has_referential_integrity() {
                skipped += 1;
                continue;
            }
            rels += 1;
            let from: Vec<&String> = rel.columns.iter().map(|c| &c.from_column).collect();
            let to: Vec<&String> = rel.columns.iter().map(|c| &c.to_column).collect();
            for (table, columns) in [(&rel.from_table, from), (&rel.to_table, to)] {
                let Ok(entry) = find_table(&catalog, table) else {
                    missing_table += 1;
                    continue;
                };
                let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
                let raw = tdef_raw::parse(&mut Pages::new(&mut reader), entry.table_page).unwrap();
                for column in columns {
                    let col = def
                        .columns
                        .iter()
                        .find(|c| &c.name == column)
                        .unwrap_or_else(|| {
                            panic!("{}: {table} has no column {column}", path.display())
                        });
                    cols += 1;
                    assert!(
                        raw.real_idxs
                            .iter()
                            .any(|i| i.cols.iter().any(|&(n, _)| n == col.col_num)),
                        "{}: {table}.{column} of relationship {} (flags {:#x}) is in no real index",
                        path.display(),
                        rel.name,
                        rel.flags
                    );
                }
            }
        }
    }
    println!(
        "{rels} enforced relationships, {cols} columns checked, {missing_table} sides not local, \
         {skipped} non-enforced skipped"
    );
    assert!(
        rels > 0 && cols > 0,
        "no enforced relationship in the corpus"
    );
}

// -- helpers -----------------------------------------------------------------

fn corpus_session(name: &str) -> Option<WriteSession> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(name);
    match std::fs::read(&path) {
        Ok(b) => Some(WriteSession::from_bytes(b).unwrap_or_else(|e| panic!("{name}: {e}"))),
        Err(_) => {
            eprintln!("skipping: {} not found", path.display());
            None
        }
    }
}

/// Every P2 fixture that is present, as a session.
fn fixture_sessions() -> Vec<(&'static str, WriteSession)> {
    FIXTURES
        .iter()
        .filter_map(|&(name, _)| {
            let bytes = fixture(name)?;
            Some((name, WriteSession::from_bytes(bytes).unwrap()))
        })
        .collect()
}

fn put_u32(bytes: &mut [u8], at: usize, v: u32) {
    bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// The first page of the table definition of `table` in the database `bytes`.
fn tdef_page_of(bytes: &[u8], table: &str) -> u32 {
    let mut reader = PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap();
    find_table(&read_catalog(&mut reader).unwrap(), table)
        .unwrap()
        .table_page
}

/// The output of `save_to`, which has passed fsck and the gate.
fn save(s: &mut WriteSession) -> Vec<u8> {
    let mut out = Vec::new();
    s.save_to(&mut out).unwrap_or_else(|e| match e {
        WriteError::Refused(f) => panic!("save refused: {f:#?}"),
        e => panic!("save: {e}"),
    });
    out
}

/// The rows of `table` as the plain reader reads `bytes`.
fn plain_rows(bytes: Vec<u8>, table: &str) -> Vec<Vec<Value>> {
    let mut reader = PageReader::open_reader(Cursor::new(bytes)).unwrap();
    let entry = find_table(&read_catalog(&mut reader).unwrap(), table)
        .unwrap()
        .clone();
    let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
    read_table_rows(&mut reader, &def).unwrap().rows
}

fn raw_of(s: &mut WriteSession, table: &str) -> RawTdef {
    let tdef = Table::load(s, table).unwrap().page;
    tdef_raw::parse(&mut Pages::new(&mut s.reader), tdef).unwrap()
}

fn owned(s: &mut WriteSession, table: &str) -> BTreeSet<u32> {
    let raw = raw_of(s, table);
    umap::decode(&mut Pages::new(&mut s.reader), raw.owned_map)
        .unwrap()
        .pages
}

fn free_pages(s: &mut WriteSession, table: &str) -> BTreeSet<u32> {
    let raw = raw_of(s, table);
    umap::decode(&mut Pages::new(&mut s.reader), raw.free_map)
        .unwrap()
        .pages
}

/// The row count of the table definition.
fn tdef_count(s: &mut WriteSession, table: &str) -> u32 {
    raw_of(s, table).num_rows
}

fn int_str(n: i32, text: &str) -> [(&'static str, Value); 2] {
    [("n", Value::Long(n)), ("s", Value::Text(text.into()))]
}

/// `insert` of a row of p2_empty.
fn put(s: &mut WriteSession, n: i32, text: &str) -> RowId {
    s.insert("p2_empty", &int_str(n, text)).unwrap()
}

/// The error text of a refusal, which must be `Unsupported`.
fn refusal<T: std::fmt::Debug>(r: Result<T, WriteError>) -> String {
    match r {
        Err(WriteError::Unsupported(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// `op` must refuse with a message holding every word of `words`, and leave the
/// session byte-identical.
fn refused_with<T: std::fmt::Debug>(
    s: &mut WriteSession,
    words: &[&str],
    op: impl FnOnce(&mut WriteSession) -> Result<T, WriteError>,
) {
    let before = state(s);
    let m = refusal(op(s));
    for w in words {
        assert!(m.contains(w), "{m:?} lacks {w:?}");
    }
    assert!(state(s) == before, "a refusal changed the session: {m}");
    assert!(!s.reader.in_scope());
}

fn data_page(s: &mut WriteSession, n: u32) -> (Vec<u8>, DataPage) {
    let page = s.reader.read_page_copy(n).unwrap();
    let parsed = parse_data_page(&page);
    assert!(parsed.defects.is_empty(), "page {n}: {:?}", parsed.defects);
    (page, parsed)
}

fn row_bytes(page: &[u8], parsed: &DataPage, row: u8) -> Vec<u8> {
    let slot = parsed.slots[usize::from(row)];
    page[slot.start..slot.end].to_vec()
}

// -- insert ------------------------------------------------------------------

#[test]
fn insert_into_empty_table_appends_first_page() {
    let sessions = fixture_sessions();
    for (name, mut s) in sessions {
        assert!(owned(&mut s, "p2_empty").is_empty(), "{name}");
        assert!(s.rows("p2_empty").unwrap().is_empty());
        let count = s.reader.page_count();
        let before = state(&mut s);

        let id = put(&mut s, 7, "first");

        assert_eq!(
            id,
            RowId {
                page: count,
                row: 0
            },
            "{name}"
        );
        assert_eq!(s.reader.page_count(), count + 1);
        assert_eq!(owned(&mut s, "p2_empty"), BTreeSet::from([count]), "{name}");
        assert_eq!(free_pages(&mut s, "p2_empty"), BTreeSet::from([count]));
        assert_eq!(tdef_count(&mut s, "p2_empty"), 1);
        let rows = s.rows("p2_empty").unwrap();
        assert_eq!(
            rows,
            vec![(id, vec![Value::Long(7), Value::Text("first".into())])]
        );
        assert!(state(&mut s) != before);
        check_gate(&mut s);
        let out = save(&mut s);
        assert_eq!(
            plain_rows(out, "p2_empty"),
            vec![vec![Value::Long(7), Value::Text("first".into())]],
            "{name}"
        );
    }
}

#[test]
fn insert_after_delete_appends_new_slot() {
    // p2_empty on each fixture, and the corpus table of delTest, whose first
    // page has room.
    let mut sessions: Vec<(String, WriteSession, String)> = fixture_sessions()
        .into_iter()
        .map(|(n, s)| (n.to_string(), s, "p2_empty".to_string()))
        .collect();
    for file in ["V2003/delTestV2003.mdb", "V2007/delTestV2007.accdb"] {
        if let Some(s) = corpus_session(file) {
            sessions.push((file.to_string(), s, "Table".to_string()));
        }
    }
    for (name, mut s, table) in sessions {
        let values = |n: i32| -> Vec<(&str, Value)> {
            if table == "p2_empty" {
                int_str(n, "x").to_vec()
            } else {
                vec![
                    ("a", Value::Text(format!("a{n}"))),
                    ("b", Value::Text("b".into())),
                ]
            }
        };
        let first = s.insert(&table, &values(1)).unwrap();
        let second = s.insert(&table, &values(2)).unwrap();
        let rows_before = s.rows(&table).unwrap().len();
        let (page_before, parsed_before) = data_page(&mut s, second.page);
        let slots = parsed_before.slots.len();
        assert_eq!(second.page, first.page, "{name}: one page");

        s.delete(&table, &[first]).unwrap();
        let (page_deleted, parsed) = data_page(&mut s, first.page);
        let deleted = parsed.slots[usize::from(first.row)];
        assert_eq!(deleted.flags, FLAG_DELETED, "{name}");
        assert_eq!(
            row_bytes(&page_deleted, &parsed, first.row),
            row_bytes(&page_before, &parsed_before, first.row)
        );

        let new = s.insert(&table, &values(3)).unwrap();

        assert_eq!(new.page, first.page, "{name}: the same page");
        assert_eq!(
            usize::from(new.row),
            slots,
            "{name}: a new slot, not the deleted one"
        );
        let (page_after, after) = data_page(&mut s, new.page);
        assert_eq!(after.slots[usize::from(first.row)].flags, FLAG_DELETED);
        assert_eq!(after.slots[usize::from(first.row)].start, deleted.start);
        assert_eq!(
            row_bytes(&page_after, &after, first.row),
            row_bytes(&page_before, &parsed_before, first.row),
            "{name}: the deleted row's bytes"
        );
        assert_eq!(s.rows(&table).unwrap().len(), rows_before);
        // The id of the deleted row is no row any more.
        refused_with(&mut s, &["row id", "deleted"], |s| {
            s.delete(&table, &[first])
        });
        check_gate(&mut s);
        save(&mut s);
    }
}

// -- row ids -----------------------------------------------------------------

/// p2_empty holding two rows, then the first made a stub for the second: the
/// shape an update that moves a row leaves. Gives (stub id, target id).
fn with_moved_row(s: &mut WriteSession) -> (RowId, RowId) {
    let a = put(s, 1, "stays");
    let b = put(s, 2, "moved");
    assert_eq!(a.page, b.page);
    let tdef = Table::load(s, "p2_empty").unwrap().page;
    s.staged(|s| {
        let mut page = s.reader.read_page_copy(a.page)?;
        let parsed = parse_data_page(&page);
        let (start, end) = (parsed.slots[0].start, parsed.slots[0].end);
        // The stub keeps the length of the row it replaces.
        page[start..start + 4].copy_from_slice(&b.pg_row().to_le_bytes());
        page[start + 4..end].fill(0);
        page[14..16].copy_from_slice(&(start as u16 | FLAG_STUB).to_le_bytes());
        let at = 14 + 2;
        let start1 = parsed.slots[1].start as u16;
        page[at..at + 2].copy_from_slice(&(start1 | FLAG_TARGET).to_le_bytes());
        s.reader.write_page(a.page, page)?;
        // One live row now: the stub's target.
        let mut t = s.reader.read_page_copy(tdef)?;
        t[16..20].copy_from_slice(&1u32.to_le_bytes());
        s.reader.write_page(tdef, t)?;
        Ok(())
    })
    .unwrap();
    (a, b)
}

#[test]
fn refuses_target_slot_rowid() {
    for (name, mut s) in fixture_sessions() {
        let (stub, target) = with_moved_row(&mut s);
        check_gate(&mut s);
        refused_with(&mut s, &["row id", "target"], |s| {
            s.delete("p2_empty", &[target])
        });
        // The stub is the id of the row, and deleting it takes the target too.
        assert_eq!(s.rows("p2_empty").unwrap().len(), 1, "{name}");
        assert_eq!(s.rows("p2_empty").unwrap()[0].0, stub);
        assert_eq!(s.delete("p2_empty", &[stub]).unwrap(), 1);
        let (page, parsed) = data_page(&mut s, stub.page);
        assert_eq!(parsed.slots[usize::from(stub.row)].flags, FLAG_DELETED);
        assert_eq!(parsed.slots[usize::from(target.row)].flags, FLAG_DELETED);
        assert_eq!(
            &page[parsed.slots[0].start..parsed.slots[0].start + 4],
            &target.pg_row().to_le_bytes()
        );
        assert!(s.rows("p2_empty").unwrap().is_empty());
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn refuses_deleted_rowid() {
    for (name, mut s) in fixture_sessions() {
        let a = put(&mut s, 1, "a");
        let b = put(&mut s, 2, "b");
        s.delete("p2_empty", &[a]).unwrap();
        refused_with(&mut s, &["row id", "deleted"], |s| {
            s.delete("p2_empty", &[a])
        });
        // All or nothing: a live id next to a deleted one changes nothing.
        refused_with(&mut s, &["deleted"], |s| s.delete("p2_empty", &[b, a]));
        assert_eq!(s.rows("p2_empty").unwrap().len(), 1, "{name}");
        assert_eq!(tdef_count(&mut s, "p2_empty"), 1);
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn refuses_foreign_page_rowid() {
    for (name, mut s) in fixture_sessions() {
        let own = put(&mut s, 1, "a");
        let other = s.rows("p2_types").unwrap()[0].0;
        let non_data = RowId { page: 0, row: 0 };
        let past_end = RowId {
            page: s.reader.page_count() + 5,
            row: 0,
        };
        for id in [other, non_data, past_end] {
            refused_with(&mut s, &["row id"], |s| s.delete("p2_empty", &[id]));
            refused_with(&mut s, &["row id"], |s| s.delete("p2_empty", &[own, id]));
        }
        // A slot past the end of an owned page is not a row either.
        refused_with(&mut s, &["row id"], |s| {
            s.delete(
                "p2_empty",
                &[RowId {
                    page: own.page,
                    row: 200,
                }],
            )
        });
        assert_eq!(s.rows("p2_empty").unwrap().len(), 1, "{name}");
        check_gate(&mut s);
        save(&mut s);
    }
    // Each test of the page has to hold alone: a data page with the table as
    // owner that its owned map does not have, and an owned page whose owner
    // field names another object. Neither state is fit to save.
    for (name, mut s) in fixture_sessions() {
        let tdef = Table::load(&mut s, "p2_empty").unwrap().page;
        let size = s.reader.format().page_size;
        let orphan = s
            .staged(|s| {
                let mut page = super::super::pages::empty_data_page(size, tdef);
                super::super::pages::add_row(&mut page, &[1, 0, 0, 0], 0)?;
                Ok(s.reader.append_page(page)?)
            })
            .unwrap();
        refused_with(&mut s, &["row id", "not a data page of the table"], |s| {
            s.delete(
                "p2_empty",
                &[RowId {
                    page: orphan,
                    row: 0,
                }],
            )
        });
        let own = put(&mut s, 1, "a");
        s.staged(|s| {
            let mut page = s.reader.read_page_copy(own.page)?;
            page[4..8].copy_from_slice(&(tdef + 1).to_le_bytes());
            Ok(s.reader.write_page(own.page, page)?)
        })
        .unwrap();
        refused_with(&mut s, &["row id", "another object"], |s| {
            s.delete("p2_empty", &[own])
        });
        let _ = name;
    }
}

#[test]
fn stale_or_duplicate_rowid_refused() {
    for (_, mut s) in fixture_sessions() {
        let a = put(&mut s, 1, "a");
        let b = put(&mut s, 2, "b");
        refused_with(&mut s, &["twice"], |s| s.delete("p2_empty", &[a, b, a]));
        refused_with(&mut s, &["no row ids"], |s| s.delete("p2_empty", &[]));
        // An id held across a delete is stale.
        s.delete("p2_empty", &[b]).unwrap();
        refused_with(&mut s, &["row id", "deleted"], |s| {
            s.delete("p2_empty", &[a, b])
        });
        assert_eq!(s.rows("p2_empty").unwrap().len(), 1);
        // Unknown table.
        refused_with(&mut s, &["no_such"], |s| s.delete("no_such", &[a]));
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn refuses_unknown_or_duplicate_column_and_empty_set() {
    for (_, mut s) in fixture_sessions() {
        refused_with(&mut s, &["no_such"], |s| {
            s.insert("no_such", &int_str(1, "a"))
        });
        refused_with(&mut s, &["no column zz"], |s| {
            s.insert("p2_empty", &[("n", Value::Long(1)), ("zz", Value::Long(2))])
        });
        refused_with(&mut s, &["n", "twice"], |s| {
            s.insert("p2_empty", &[("n", Value::Long(1)), ("n", Value::Long(2))])
        });
        refused_with(&mut s, &["no values"], |s| s.insert("p2_empty", &[]));
        // Column names are exact.
        refused_with(&mut s, &["no column N"], |s| {
            s.insert("p2_empty", &[("N", Value::Long(1))])
        });
        refused_with(&mut s, &["no_such"], |s| s.rows("no_such"));
        refused_with(&mut s, &["no_such"], |s| s.table_def("no_such"));
        assert!(s.rows("p2_empty").unwrap().is_empty());
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn rows_errors_on_undecodable_live_row() {
    for (name, mut s) in fixture_sessions() {
        let a = put(&mut s, 1, "a");
        let b = put(&mut s, 2, "b");
        assert_eq!(s.rows("p2_empty").unwrap().len(), 2);
        // Row b gets a column count that its bytes cannot hold.
        let before = state(&mut s);
        s.staged(|s| {
            let mut page = s.reader.read_page_copy(b.page)?;
            let parsed = parse_data_page(&page);
            let slot = parsed.slots[usize::from(b.row)];
            page[slot.start..slot.end].fill(0xFF);
            s.reader.write_page(b.page, page)?;
            Ok(())
        })
        .unwrap();
        assert!(state(&mut s) != before);
        let m = refusal(s.rows("p2_empty"));
        assert!(
            m.contains("does not decode") && m.contains(&b.to_string()),
            "{name}: {m}"
        );
        assert_ne!(a, b);
    }
}

// -- values ------------------------------------------------------------------

/// The GUID of the first seed row of p2_types.
const GUID: &str = "{6F9619FF-8B86-D011-B42D-00C04FC964FF}";

/// The columns of p2_types in order, each with a value of its type, but cBin:
/// Access stored that Binary as a fixed column, which the readers do not
/// decode, so it is never set.
fn typed_row(memo: String, ole: Vec<u8>) -> Vec<(&'static str, Value)> {
    vec![
        ("cBool", Value::Bool(true)),
        ("cByte", Value::Byte(200)),
        ("cInt", Value::Int(-32768)),
        ("cLong", Value::Long(i32::MIN)),
        ("cSingle", Value::Float(3.25)),
        ("cDouble", Value::Double(-1.5e10)),
        ("cCur", Value::Money("-12345.6789".into())),
        ("cDate", Value::Timestamp(36526.5)),
        ("cGuid", Value::Guid(GUID.into())),
        ("cDec", Value::Numeric("-12345678901234.5678".into())),
        ("cText", Value::Text("héllo ✓ wörld".into())),
        ("cMemo", Value::Text(memo)),
        ("cOle", Value::Binary(ole)),
        ("tag", Value::Text("typed".into())),
    ]
}

#[test]
fn insert_every_allowlisted_type_roundtrips() {
    for (name, mut s) in fixture_sessions() {
        let seeds = s.rows("p2_types").unwrap();
        assert_eq!(seeds.len(), 3);
        // Inline (up to 64 bytes), one long-value row (up to 4076), and a
        // chain of rows (3 x 4072 and a part).
        let sizes = [(30, 64), (1500, 4076), (5000, 9000)];
        let mut written = Vec::new();
        for (memo_chars, ole_len) in sizes {
            let memo: String = (0..memo_chars)
                .map(|i| char::from(b'a' + (i % 26) as u8))
                .collect();
            let ole: Vec<u8> = (0..ole_len).map(|i| (i * 7 % 251) as u8).collect();
            let values = typed_row(memo, ole);
            let id = s.insert("p2_types", &values).unwrap();
            let mut want: Vec<Value> = values.into_iter().map(|(_, v)| v).collect();
            // cBin, omitted, is NULL: the seventh column from the end.
            want.insert(12, Value::Null);
            written.push((id, want));
        }
        assert_eq!(tdef_count(&mut s, "p2_types"), 6, "{name}");
        let rows = s.rows("p2_types").unwrap();
        assert_eq!(rows.len(), 6, "{name}");
        for (id, want) in &written {
            let got = rows.iter().find(|(i, _)| i == id).unwrap();
            assert_eq!(&got.1, want, "{name}: {id}");
        }
        // The seed rows are as they were.
        assert_eq!(&rows[..3], &seeds[..]);
        check_gate(&mut s);
        let out = save(&mut s);
        let plain = plain_rows(out.clone(), "p2_types");
        assert_eq!(plain.len(), 6, "{name}");
        for (_, want) in &written {
            assert!(plain.contains(want), "{name}: the plain reader lacks a row");
        }
        // And the output opens for writing again, with the same rows.
        let mut again = WriteSession::from_bytes(out).unwrap();
        assert_eq!(again.rows("p2_types").unwrap(), rows, "{name}");
    }
}

/// The variable slot `k` of the data row of `id`.
fn var_slot(s: &mut WriteSession, table: &str, id: RowId, k: usize) -> Vec<u8> {
    let t = Table::load(s, table).unwrap();
    let e = walk(s, &t)
        .unwrap()
        .into_iter()
        .find(|e| e.id == id)
        .unwrap();
    raw_row(&e.bytes, true).ok().unwrap().vars[k].clone()
}

#[test]
fn insert_sets_variable_stored_guid() {
    for (name, mut s) in fixture_sessions() {
        // cGuid is a GUID that Access stored as a variable column; the reader
        // takes it from the variable data, so the 16 bytes go there.
        let seed = s.rows("p2_types").unwrap()[0].0;
        let seed_bytes = var_slot(&mut s, "p2_types", seed, 0);
        assert_eq!(seed_bytes.len(), 16, "{name}");
        let values = [
            ("cGuid", Value::Guid(GUID.into())),
            ("tag", Value::Text("guid".into())),
        ];
        let id = s.insert("p2_types", &values).unwrap();
        assert_eq!(var_slot(&mut s, "p2_types", id, 0), seed_bytes, "{name}");
        let rows = s.rows("p2_types").unwrap();
        let row = &rows.iter().find(|r| r.0 == id).unwrap().1;
        assert_eq!(row[8], Value::Guid(GUID.into()), "{name}");
        assert_eq!(row[14], Value::Text("guid".into()));
        assert_eq!(row[..8].iter().filter(|v| **v != Value::Null).count(), 1);
        // The seed row holds the same GUID.
        assert_eq!(rows[0].1[8], Value::Guid(GUID.into()));
        check_gate(&mut s);
        let out = save(&mut s);
        assert!(plain_rows(out.clone(), "p2_types")
            .iter()
            .any(|r| r[8] == Value::Guid(GUID.into()) && r[14] == Value::Text("guid".into())));
        let mut again = WriteSession::from_bytes(out).unwrap();
        assert_eq!(again.rows("p2_types").unwrap(), rows, "{name}");
        // NULL empties the slot and clears the bit.
        let id = s.insert("p2_types", &[("cGuid", Value::Null)]).unwrap();
        assert_eq!(var_slot(&mut s, "p2_types", id, 0), Vec::<u8>::new());
    }
}

#[test]
fn refuses_setting_fixed_stored_binary() {
    // cBin is a 16-byte Binary that Access stored as a fixed column.
    for (name, mut s) in fixture_sessions() {
        for v in [Value::Binary(vec![7; 16]), Value::Null] {
            refused_with(
                &mut s,
                &["p2_types", "column cBin", "stored as fixed"],
                |s| {
                    s.insert(
                        "p2_types",
                        &[("tag", Value::Text("t".into())), ("cBin", v.clone())],
                    )
                },
            );
        }
        // Left out, it is NULL: zeros and a clear mask bit.
        let id = s
            .insert("p2_types", &[("tag", Value::Text("t".into()))])
            .unwrap();
        let rows = s.rows("p2_types").unwrap();
        assert_eq!(rows.iter().find(|r| r.0 == id).unwrap().1[12], Value::Null);
        check_gate(&mut s);
        save(&mut s);
        let _ = name;
    }
    // The other variable types stored fixed.
    for (ty, size, v) in [
        (ColumnType::Binary, 8, Value::Binary(vec![1])),
        (ColumnType::Memo, 0, Value::Text("m".into())),
        (ColumnType::Ole, 0, Value::Binary(vec![1])),
    ] {
        let mut t = clean_table();
        t.def.columns.push(col("fx", ty, 2, true, 4, size));
        t.raw.max_cols = 3;
        t.raw.lval = vec![tdef_raw::RawLval {
            col_num: 2,
            owned: 0x100,
            free: 0,
        }];
        t.refuse_table(Op::Insert).unwrap();
        let m = refusal(t.plan_insert(&[("fx", v)]));
        assert!(
            m.contains("column fx") && m.contains("stored as fixed"),
            "{ty:?}: {m}"
        );
        let plan = t.plan_insert(&int_str(1, "a")).unwrap();
        assert_eq!(plan.row.mask[0] & 0b100, 0, "{ty:?}: left out is NULL");
    }
}

#[test]
fn insert_300_small_rows_spills_past_255_limit() {
    for (name, mut s) in fixture_sessions() {
        // A row of 13 bytes (s is NULL), so 255 rows of 15 bytes with their
        // slots fit in a page and the 255-row limit, not the free space, ends it.
        let ids: Vec<RowId> = (0..300)
            .map(|i| s.insert("p2_empty", &[("n", Value::Long(i))]).unwrap())
            .collect();
        let pages: BTreeSet<u32> = ids.iter().map(|i| i.page).collect();
        assert_eq!(pages.len(), 2, "{name}");
        let first = *pages.first().unwrap();
        let count = |p: u32| ids.iter().filter(|i| i.page == p).count();
        assert_eq!(count(first), 255, "{name}");
        assert_eq!(count(*pages.last().unwrap()), 45);
        // Slots run 0..n on each page, in order.
        for p in &pages {
            let rows: Vec<u8> = ids.iter().filter(|i| i.page == *p).map(|i| i.row).collect();
            assert_eq!(rows, (0..rows.len() as u8).collect::<Vec<_>>());
        }
        // The full page left the free-space map, the other is in it.
        assert_eq!(
            free_pages(&mut s, "p2_empty"),
            BTreeSet::from([*pages.last().unwrap()])
        );
        assert_eq!(owned(&mut s, "p2_empty"), pages);
        assert_eq!(tdef_count(&mut s, "p2_empty"), 300);
        let rows = s.rows("p2_empty").unwrap();
        assert_eq!(rows.len(), 300);
        assert_eq!(rows[299].1[0], Value::Long(299));
        check_gate(&mut s);
        let out = save(&mut s);
        assert_eq!(plain_rows(out, "p2_empty").len(), 300, "{name}");
    }
}

#[test]
fn insert_fills_page_then_appends() {
    for (name, mut s) in fixture_sessions() {
        let text = "x".repeat(50);
        let first = put(&mut s, 0, &text);
        let (page, parsed) = data_page(&mut s, first.page);
        let row_len = parsed.slots[0].end - parsed.slots[0].start;
        assert!(parsed.free as usize > 3 * row_len);
        let mut ids = vec![first];
        while ids.last().unwrap().page == first.page {
            let n = ids.len() as i32;
            ids.push(put(&mut s, n, &text));
        }
        let last = ids.pop().unwrap();
        assert_eq!(last.page, s.reader.page_count() - 1, "{name}: a new page");
        assert_eq!(last.row, 0);
        let (_, full) = data_page(&mut s, first.page);
        assert_eq!(full.slots.len(), ids.len());
        assert!(
            (full.free as usize) < row_len + 2,
            "{name}: the page was not full"
        );
        assert_eq!(page.len(), 4096);
        // The full page left the free-space map and the new one joined it.
        assert_eq!(free_pages(&mut s, "p2_empty"), BTreeSet::from([last.page]));
        assert_eq!(
            owned(&mut s, "p2_empty"),
            BTreeSet::from([first.page, last.page])
        );
        check_gate(&mut s);
        let out = save(&mut s);
        assert_eq!(plain_rows(out, "p2_empty").len(), ids.len() + 1, "{name}");
    }
}

#[test]
fn delete_flags_slot_keeps_bytes_and_free() {
    for (name, mut s) in fixture_sessions() {
        let ids: Vec<RowId> = (0..5).map(|i| put(&mut s, i, "row")).collect();
        let (before, parsed) = data_page(&mut s, ids[0].page);
        let tdef = Table::load(&mut s, "p2_empty").unwrap().page;
        let tdef_before = s.reader.read_page_copy(tdef).unwrap();

        assert_eq!(s.delete("p2_empty", &[ids[1], ids[3]]).unwrap(), 2);

        let (after, now) = data_page(&mut s, ids[0].page);
        assert_eq!(now.free, parsed.free, "{name}: free space is unchanged");
        assert_eq!(now.slots.len(), parsed.slots.len());
        for (i, (a, b)) in parsed.slots.iter().zip(&now.slots).enumerate() {
            let gone = i == 1 || i == 3;
            assert_eq!(
                b.flags,
                if gone { FLAG_DELETED } else { 0 },
                "{name} slot {i}"
            );
            assert_eq!((a.start, a.end), (b.start, b.end), "{name} slot {i}");
        }
        // Only the flag bits (the high bytes) of the offset entries of rows 1
        // and 3 differ: the row bytes, the header, the free field and the row
        // count are the same.
        let differing: Vec<usize> = (0..4096).filter(|&i| before[i] != after[i]).collect();
        assert_eq!(differing, vec![14 + 2 + 1, 14 + 6 + 1], "{name}");
        // Only the row count of the table definition changed.
        let tdef_after = s.reader.read_page_copy(tdef).unwrap();
        let diff: Vec<usize> = (0..4096)
            .filter(|&i| tdef_before[i] != tdef_after[i])
            .collect();
        assert_eq!(diff, vec![16], "{name}");
        assert_eq!(tdef_count(&mut s, "p2_empty"), 3);
        let left: Vec<RowId> = s
            .rows("p2_empty")
            .unwrap()
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(left, vec![ids[0], ids[2], ids[4]]);
        check_gate(&mut s);
        let out = save(&mut s);
        assert_eq!(plain_rows(out, "p2_empty").len(), 3, "{name}");
    }
}

#[test]
fn tdef_row_count_tracks_inserts_and_deletes() {
    for (name, mut s) in fixture_sessions() {
        assert_eq!(tdef_count(&mut s, "p2_empty"), 0);
        let ids: Vec<RowId> = (0..4).map(|i| put(&mut s, i, "c")).collect();
        assert_eq!(tdef_count(&mut s, "p2_empty"), 4, "{name}");
        s.delete("p2_empty", &ids[..3]).unwrap();
        assert_eq!(tdef_count(&mut s, "p2_empty"), 1, "{name}");
        put(&mut s, 9, "c");
        assert_eq!(tdef_count(&mut s, "p2_empty"), 2, "{name}");
        assert_eq!(s.rows("p2_empty").unwrap().len(), 2);
        // fsck counts the live rows and agrees with the definition.
        let rep = super::tests_alloc::check(&mut s);
        assert!(
            rep.findings
                .iter()
                .all(|f| f.object.as_deref() != Some("p2_empty")),
            "{name}: {:?}",
            rep.findings
        );
        save(&mut s);
    }
}

// -- update ------------------------------------------------------------------

use super::super::edit::Entry;

fn entry(s: &mut WriteSession, table: &str, id: RowId) -> Entry {
    let t = Table::load(s, table).unwrap();
    walk(s, &t)
        .unwrap()
        .into_iter()
        .find(|e| e.id == id)
        .unwrap()
}

fn flags(s: &mut WriteSession, id: RowId) -> u16 {
    data_page(s, id.page).1.slots[usize::from(id.row)].flags
}

fn long_text(c: char, n: usize) -> Value {
    Value::Text(std::iter::repeat_n(c, n).collect())
}

/// The ids of the rows on the fullest data page of `table`.
fn ids_on_fullest_page(s: &mut WriteSession, table: &str) -> Vec<RowId> {
    let ids: Vec<RowId> = s.rows(table).unwrap().into_iter().map(|r| r.0).collect();
    let pages: BTreeSet<u32> = ids.iter().map(|i| i.page).collect();
    let fullest = pages
        .into_iter()
        .min_by_key(|&p| data_page(s, p).1.free)
        .unwrap();
    ids.into_iter().filter(|i| i.page == fullest).collect()
}

fn values_of(rows: &[(RowId, Vec<Value>)], id: RowId) -> Vec<Value> {
    rows.iter().find(|r| r.0 == id).unwrap().1.clone()
}

/// The index digests of `table` in the output are those of the source, and
/// present: the proof that no key byte changed. Gives how many indexes.
fn assert_digest_kept(s: &mut WriteSession, table: &str) -> usize {
    let out = check(s);
    let src: Vec<_> = s
        .source_report
        .index_scopes
        .iter()
        .filter(|((t, _), _)| t == table)
        .map(|(k, v)| (k.clone(), v.digest))
        .collect();
    assert!(!src.is_empty(), "{table} has no index scope");
    for (key, digest) in &src {
        assert!(digest.is_some(), "{key:?}: no digest in the source");
        assert_eq!(out.index_scopes[key].digest, *digest, "{key:?}");
    }
    src.len()
}

/// `set` on `ids` of `table` changes only `col`, and the ids stay.
fn update_one(
    s: &mut WriteSession,
    table: &str,
    ids: &[RowId],
    col: &str,
    v: Value,
) -> Vec<(RowId, Vec<Value>)> {
    let before = s.rows(table).unwrap();
    let at = s
        .table_def(table)
        .unwrap()
        .columns
        .iter()
        .position(|c| c.name == col)
        .unwrap();
    assert_eq!(
        s.update(table, ids, &[(col, v.clone())]).unwrap(),
        ids.len()
    );
    let after = s.rows(table).unwrap();
    assert_eq!(
        before.iter().map(|r| r.0).collect::<Vec<_>>(),
        after.iter().map(|r| r.0).collect::<Vec<_>>(),
        "the ids are the same, in the same order"
    );
    for ((id, old), (_, new)) in before.iter().zip(&after) {
        let mut want = old.clone();
        if ids.contains(id) {
            want[at] = v.clone();
        }
        assert_eq!(new, &want, "row {id}");
    }
    after
}

#[test]
fn update_non_key_keeps_rowid_and_index_digest() {
    for (name, mut s) in fixture_sessions() {
        // In place (a fixed column) and moved (a longer name), on a table
        // with a key of integers and one whose text key the checker does not
        // check (its findings pass the gate only through the digest).
        for (table, col, v) in [
            ("p2_keyed", "amt", Value::Money("99.5000".into())),
            ("p2_textkey", "name", long_text('n', 255)),
            ("p2_textkey", "note", long_text('m', 5000)),
        ] {
            let ids: Vec<RowId> = s.rows(table).unwrap().iter().map(|r| r.0).collect();
            update_one(&mut s, table, &ids[3..5], col, v);
            let n = assert_digest_kept(&mut s, table);
            assert_eq!(n, 1, "{name} {table}");
            check_gate(&mut s);
        }
        let ids: Vec<RowId> = s.rows("p2_textkey").unwrap().iter().map(|r| r.0).collect();
        assert_eq!(tdef_count(&mut s, "p2_textkey"), 40, "{name}");
        assert_eq!(ids.len(), 40);
        let out = save(&mut s);
        let mut again = WriteSession::from_bytes(out).unwrap();
        assert_eq!(
            again.rows("p2_textkey").unwrap(),
            s.rows("p2_textkey").unwrap()
        );
    }
    // The text keys of Table1 are not checked either; C to I are fixed
    // columns and the row stays where it is.
    let Some(mut s) = corpus_session("V2010/testV2010.accdb") else {
        return;
    };
    let rows = s.rows("Table1").unwrap();
    let id = rows[0].0;
    let set = [
        ("C", Value::Byte(9)),
        ("D", Value::Int(-5)),
        ("E", Value::Long(77)),
        ("F", Value::Double(1.25)),
        ("G", Value::Timestamp(40000.5)),
        ("H", Value::Money("12.3400".into())),
        ("I", Value::Bool(true)),
    ];
    let before = entry(&mut s, "Table1", id).bytes;
    assert_eq!(s.update("Table1", &[id], &set).unwrap(), 1);
    let after = s.rows("Table1").unwrap();
    assert_eq!(
        after.iter().map(|r| r.0).collect::<Vec<_>>(),
        [rows[0].0, rows[1].0]
    );
    let mut want = rows[0].1.clone();
    for (i, (_, v)) in set.iter().enumerate() {
        want[2 + i] = v.clone();
    }
    assert_eq!(after[0].1, want);
    assert_eq!(after[1], rows[1]);
    // The row did not move and kept its length, and the text keys A and B
    // are the bytes they were.
    let now = entry(&mut s, "Table1", id);
    assert!(now.target.is_none());
    assert_eq!(now.bytes.len(), before.len());
    let (old, new) = (
        raw_row(&before, true).ok().unwrap(),
        raw_row(&now.bytes, true).ok().unwrap(),
    );
    assert_eq!(old.vars, new.vars);
    assert_eq!(assert_digest_kept(&mut s, "Table1"), 2);
    check_gate(&mut s);
    save(&mut s);
}

#[test]
fn update_grow_moves_row_behind_stub() {
    for (name, mut s) in fixture_sessions() {
        let tdef = Table::load(&mut s, "p2_keyed").unwrap().page;
        let id = ids_on_fullest_page(&mut s, "p2_keyed")[0];
        let old = entry(&mut s, "p2_keyed", id);
        assert!(old.target.is_none());
        let (page_before, parsed_before) = data_page(&mut s, id.page);
        let span = parsed_before.slots[usize::from(id.row)];
        let tdef_before = s.reader.read_page_copy(tdef).unwrap();

        // The name goes in as uncompressed UTF-16, 510 bytes, and the fullest
        // page has under 200 free.
        let after = update_one(&mut s, "p2_keyed", &[id], "name", long_text('x', 255));
        assert_eq!(after.len(), 60);

        let now = entry(&mut s, "p2_keyed", id);
        let target = now.target.expect("a stub");
        assert_ne!(target, id);
        // The header slot is a stub of the same span: the pointer, then zeros.
        let (page, parsed) = data_page(&mut s, id.page);
        let slot = parsed.slots[usize::from(id.row)];
        assert_eq!(slot.flags, FLAG_STUB, "{name}");
        assert_eq!((slot.start, slot.end), (span.start, span.end));
        let stub = row_bytes(&page, &parsed, id.row);
        assert_eq!(stub.len(), old.bytes.len());
        assert_eq!(stub[..4], target.pg_row().to_le_bytes());
        assert!(stub[4..].iter().all(|&b| b == 0));
        assert_eq!(flags(&mut s, target), FLAG_TARGET);
        // The other rows of the page, and its offset table, are untouched.
        for (i, sl) in parsed.slots.iter().enumerate() {
            if i != usize::from(id.row) && target.page != id.page {
                assert_eq!(
                    page[sl.start..sl.end],
                    page_before[sl.start..sl.end],
                    "{name} slot {i}"
                );
            }
        }
        // The moved row is the old one with the name replaced: every other
        // byte of the row is kept.
        let (o, n) = (
            raw_row(&old.bytes, true).ok().unwrap(),
            raw_row(&now.bytes, true).ok().unwrap(),
        );
        assert_eq!((&n.head, &n.mask, &n.gap), (&o.head, &o.mask, &o.gap));
        assert_eq!(n.vars[1], o.vars[1]);
        assert_eq!(n.vars[0].len(), 510);
        assert_eq!(tdef_count(&mut s, "p2_keyed"), 60);
        assert_eq!(s.reader.read_page_copy(tdef).unwrap(), tdef_before);
        assert_digest_kept(&mut s, "p2_keyed");
        check_gate(&mut s);
        let out = save(&mut s);
        let plain = plain_rows(out, "p2_keyed");
        assert_eq!(
            plain.len(),
            60,
            "{name}: the plain reader sees each row once"
        );
        assert_eq!(
            plain.iter().filter(|r| r[1] == long_text('x', 255)).count(),
            1
        );
    }
}

#[test]
fn update_grow_target_may_land_on_the_header_page() {
    for (name, mut s) in fixture_sessions() {
        let ids: Vec<RowId> = s.rows("p2_keyed").unwrap().iter().map(|r| r.0).collect();
        let id = *ids.last().unwrap();
        update_one(&mut s, "p2_keyed", &[id], "name", long_text('x', 255));
        let target = entry(&mut s, "p2_keyed", id).target.unwrap();
        assert_eq!(target.page, id.page, "{name}");
        assert_eq!(
            (flags(&mut s, id), flags(&mut s, target)),
            (FLAG_STUB, FLAG_TARGET)
        );
        assert_digest_kept(&mut s, "p2_keyed");
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn update_moved_row_again_deletes_old_target() {
    for (name, mut s) in fixture_sessions() {
        let id = ids_on_fullest_page(&mut s, "p2_keyed")[0];
        update_one(&mut s, "p2_keyed", &[id], "name", long_text('x', 255));
        let first = entry(&mut s, "p2_keyed", id).target.unwrap();
        let first_bytes = entry(&mut s, "p2_keyed", id).bytes;
        let (page, parsed) = data_page(&mut s, first.page);
        let first_span = parsed.slots[usize::from(first.row)];

        // A long memo grows the moved row, which has no room in its target.
        let set = [
            ("name", long_text('y', 255)),
            ("note", long_text('m', 5000)),
        ];
        assert_eq!(s.update("p2_keyed", &[id], &set).unwrap(), 1);
        let now = entry(&mut s, "p2_keyed", id);
        let second = now.target.unwrap();
        assert!(second != first && second != id, "{name}");
        // The stub points at the new target, the old one is deleted with its
        // bytes where they were, and the header slot is the same.
        let (page2, parsed2) = data_page(&mut s, id.page);
        assert_eq!(parsed2.slots[usize::from(id.row)].flags, FLAG_STUB);
        assert_eq!(
            row_bytes(&page2, &parsed2, id.row)[..4],
            second.pg_row().to_le_bytes()
        );
        assert_eq!(flags(&mut s, first), FLAG_DELETED, "{name}");
        assert_eq!(flags(&mut s, second), FLAG_TARGET);
        let (page3, parsed3) = data_page(&mut s, first.page);
        let kept = parsed3.slots[usize::from(first.row)];
        assert_eq!((kept.start, kept.end), (first_span.start, first_span.end));
        assert_eq!(&page3[kept.start..kept.end], &first_bytes[..]);
        let _ = page;
        let rows = s.rows("p2_keyed").unwrap();
        let row = values_of(&rows, id);
        assert_eq!(row[1], long_text('y', 255));
        assert_eq!(row[2], long_text('m', 5000));
        assert_eq!(rows.len(), 60);
        assert_eq!(tdef_count(&mut s, "p2_keyed"), 60);
        assert_digest_kept(&mut s, "p2_keyed");
        check_gate(&mut s);
        let out = save(&mut s);
        let plain = plain_rows(out, "p2_keyed");
        assert_eq!(plain.len(), 60, "{name}");
    }
}

#[test]
fn update_shrink_pads_in_place() {
    for (name, mut s) in fixture_sessions() {
        let id = ids_on_fullest_page(&mut s, "p2_keyed")[0];
        let old = entry(&mut s, "p2_keyed", id);
        let (page_before, parsed_before) = data_page(&mut s, id.page);
        let span = parsed_before.slots[usize::from(id.row)];

        let after = update_one(
            &mut s,
            "p2_keyed",
            &[id],
            "name",
            Value::Text("short".into()),
        );
        // The decoded value is exactly what was given.
        assert_eq!(values_of(&after, id)[1], Value::Text("short".into()));

        let now = entry(&mut s, "p2_keyed", id);
        assert!(now.target.is_none(), "{name}: no stub");
        let (page, parsed) = data_page(&mut s, id.page);
        let slot = parsed.slots[usize::from(id.row)];
        assert_eq!(
            (slot.flags, slot.start, slot.end),
            (0, span.start, span.end)
        );
        assert_eq!(parsed.free, parsed_before.free);
        assert_eq!(now.bytes.len(), old.bytes.len(), "the span is unchanged");
        // Only the bytes of the row differ.
        let differing: Vec<usize> = (0..4096).filter(|&i| page[i] != page_before[i]).collect();
        assert!(differing
            .iter()
            .all(|&i| (span.start..span.end).contains(&i)));
        // The row is padded behind the end of its variable data, which the
        // readers take as it is.
        let (o, n) = (
            raw_row(&old.bytes, true).ok().unwrap(),
            raw_row(&now.bytes, true).ok().unwrap(),
        );
        assert_eq!(n.vars[0].len(), 10, "five UTF-16 units, not padded");
        assert!(n.gap.len() > o.gap.len(), "{name}: the pad is in the gap");
        assert_eq!(n.vars[1], o.vars[1]);
        assert_digest_kept(&mut s, "p2_keyed");
        check_gate(&mut s);
        let out = save(&mut s);
        assert!(plain_rows(out, "p2_keyed")
            .iter()
            .any(|r| r[1] == Value::Text("short".into())));
    }
}

#[test]
fn delete_moved_row_flags_stub_and_target() {
    // A table with no index, the only kind a row is deleted from.
    for (name, mut s) in fixture_sessions() {
        let keep = put(&mut s, 1, "stays");
        let id = put(&mut s, 2, "grows");
        // 50 characters as UTF-16 are longer than the row: it moves.
        let after = update_one(&mut s, "p2_empty", &[id], "s", long_text('x', 50));
        assert_eq!(after.len(), 2);
        let target = entry(&mut s, "p2_empty", id).target.unwrap();
        let (_, parsed) = data_page(&mut s, target.page);
        let span = parsed.slots[usize::from(target.row)];

        assert_eq!(s.delete("p2_empty", &[id]).unwrap(), 1);
        assert_eq!(flags(&mut s, id), FLAG_DELETED, "{name}");
        assert_eq!(flags(&mut s, target), FLAG_DELETED);
        let (_, after) = data_page(&mut s, target.page);
        let kept = after.slots[usize::from(target.row)];
        assert_eq!((kept.start, kept.end), (span.start, span.end));
        assert_eq!(tdef_count(&mut s, "p2_empty"), 1);
        let rows = s.rows("p2_empty").unwrap();
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [keep]);
        // Neither the stub nor its target is an id any more.
        for dead in [id, target] {
            refused_with(&mut s, &["row id"], |s| {
                s.update("p2_empty", &[dead], &[("n", Value::Null)])
            });
        }
        check_gate(&mut s);
        let out = save(&mut s);
        assert_eq!(plain_rows(out, "p2_empty").len(), 1, "{name}");
    }
}

#[test]
fn rows_lists_moved_row_under_header_id() {
    for (name, mut s) in fixture_sessions() {
        let before = s.rows("p2_keyed").unwrap();
        let id = ids_on_fullest_page(&mut s, "p2_keyed")[0];
        update_one(&mut s, "p2_keyed", &[id], "name", long_text('x', 255));
        let target = entry(&mut s, "p2_keyed", id).target.unwrap();
        let rows = s.rows("p2_keyed").unwrap();
        // One entry per row, in header order; the moved one is under its stub.
        assert_eq!(rows.len(), 60, "{name}");
        assert_eq!(rows.iter().filter(|r| r.0 == id).count(), 1);
        assert!(rows.iter().all(|r| r.0 != target));
        let mut want = values_of(&before, id);
        want[1] = long_text('x', 255);
        assert_eq!(values_of(&rows, id), want);
        // The same through the plain reader, which finds the row at its target.
        check_gate(&mut s);
        let out = save(&mut s);
        let plain = plain_rows(out, "p2_keyed");
        assert!(plain.contains(&want), "{name}");
    }
}

#[test]
fn update_two_ids_on_one_page_in_one_scope() {
    for (name, mut s) in fixture_sessions() {
        let ids = ids_on_fullest_page(&mut s, "p2_keyed");
        let (a, b) = (ids[0], ids[1]);
        assert_eq!(a.page, b.page);
        let before = s.rows("p2_keyed").unwrap();
        let set = [("name", long_text('z', 255)), ("amt", Value::Null)];
        assert_eq!(s.update("p2_keyed", &[a, b], &set).unwrap(), 2);
        let after = s.rows("p2_keyed").unwrap();
        for id in [a, b] {
            let mut want = values_of(&before, id);
            want[1] = long_text('z', 255);
            want[3] = Value::Null;
            assert_eq!(values_of(&after, id), want, "{name}");
            assert!(entry(&mut s, "p2_keyed", id).target.is_some());
        }
        let (ta, tb) = (
            entry(&mut s, "p2_keyed", a).target.unwrap(),
            entry(&mut s, "p2_keyed", b).target.unwrap(),
        );
        assert_ne!(ta, tb);
        assert_eq!(after.len(), 60);
        assert_digest_kept(&mut s, "p2_keyed");
        check_gate(&mut s);
        save(&mut s);

        // All or nothing: the second id is no row, so neither changes.
        let bad = RowId {
            page: a.page,
            row: 250,
        };
        refused_with(&mut s, &["row id"], |s| {
            s.update("p2_keyed", &[ids[2], bad], &set)
        });
        refused_with(&mut s, &["twice"], |s| {
            s.update("p2_keyed", &[ids[2], ids[2]], &set)
        });
        refused_with(&mut s, &["no row ids"], |s| s.update("p2_keyed", &[], &set));
    }
}

/// The host pages of the usage maps of `t`: owned, free, long-value and index.
fn map_hosts(t: &Table) -> BTreeSet<u32> {
    [t.raw.owned_map, t.raw.free_map]
        .into_iter()
        .chain(t.raw.lval.iter().flat_map(|l| [l.owned, l.free]))
        .chain(t.raw.real_idxs.iter().map(|i| i.usage_map))
        .filter(|&m| m != 0)
        .map(|m| m >> 8)
        .collect()
}

/// An update on a table whose usage maps share their host page with those of
/// tables that carry index findings: the host page is rewritten, and no
/// finding takes it as part of its scope.
#[test]
fn update_growth_on_cohosted_indexed_table_passes_gate() {
    let Some(mut s) = corpus_session("V2003/bigIndexTestV2003.mdb") else {
        return;
    };
    let t = Table::load(&mut s, "MSysObjects").unwrap();
    let hosts = map_hosts(&t);
    // The selection: three other tables keep maps on the same page, one of
    // them with findings about its indexes (MSysRelationships' Text indexes
    // hold no entry, so they are checked), and none with a finding about
    // anything else (such a finding would refuse the save, see below).
    let mut with_index_findings = Vec::new();
    for other in ["MSysACEs", "MSysQueries", "MSysRelationships"] {
        let o = Table::load(&mut s, other).unwrap();
        assert!(
            !hosts.is_disjoint(&map_hosts(&o)),
            "{other} is not co-hosted"
        );
        let of: Vec<_> = s
            .source_report
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some(other))
            .collect();
        assert!(of.iter().all(|f| f.index.is_some()), "{other}: {of:?}");
        if !of.is_empty() {
            with_index_findings.push(other);
        }
    }
    assert_eq!(with_index_findings, ["MSysQueries"]);
    // An OLE column of a row that no index holds: the value is stored in
    // long-value pages, which are allocated, so the maps are rewritten.
    let def = s.table_def("MSysObjects").unwrap();
    let col = def
        .columns
        .iter()
        .find(|c| c.name == "RmtInfoLong")
        .unwrap();
    assert_eq!(col.col_type, ColumnType::Ole);
    let lval = t
        .raw
        .lval
        .iter()
        .find(|l| l.col_num == col.col_num)
        .unwrap();
    assert!(lval.owned != 0);
    let id = s.rows("MSysObjects").unwrap()[0].0;
    let count = s.reader.page_count();
    update_one(
        &mut s,
        "MSysObjects",
        &[id],
        "RmtInfoLong",
        Value::Binary(vec![5; 9000]),
    );
    assert!(s.reader.page_count() > count, "pages were allocated");
    let dirty = s.reader.dirty_pages();
    assert!(
        hosts.iter().any(|h| dirty.contains(h)),
        "the shared host page was rewritten"
    );
    assert!(assert_digest_kept(&mut s, "MSysObjects") >= 1);
    check_gate(&mut s);
    save(&mut s);

    // A finding that is not about an index, on a table of the same host page,
    // is no business of this update, but the host page is rewritten, so the
    // save refuses (testV2003: MSysACEs counts 78 rows and has 81).
    let Some(mut s) = corpus_session("V2003/testV2003.mdb") else {
        return;
    };
    let id = s.rows("MSysObjects").unwrap()[0].0;
    s.update(
        "MSysObjects",
        &[id],
        &[("RmtInfoLong", Value::Binary(vec![5; 9000]))],
    )
    .unwrap();
    match s.save_to(&mut Vec::new()) {
        Err(WriteError::Refused(f)) => assert!(
            f.iter().any(|f| f.kind == FindingKind::RowCountMismatch
                && f.object.as_deref() == Some("MSysACEs")),
            "{f:?}"
        ),
        other => panic!("expected the gate to refuse, got {other:?}"),
    }
}

/// The Lv column of MSysAccessStorage, which P7a will write: a long OLE value
/// in a table with indexes whose keys the checker does not check.
#[test]
fn update_msys_access_storage_lv_passes_gate() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        let Some(mut s) = corpus_session("V2010/testV2010.accdb") else {
            return;
        };
        let t = Table::load(&mut s, "MSysAccessStorage").unwrap();
        // The selection: three real indexes, one with an inherited finding, a
        // column Lv that is OLE with a long-value map and in no index.
        assert_eq!(t.raw.real_idxs.len(), 3);
        assert!(t.inherited.is_empty());
        assert!(s
            .source_report
            .findings
            .iter()
            .any(|f| f.object.as_deref() == Some("MSysAccessStorage") && f.index.is_some()));
        let def = s.table_def("MSysAccessStorage").unwrap();
        let lv = def.columns.iter().find(|c| c.name == "Lv").unwrap();
        assert_eq!(lv.col_type, ColumnType::Ole);
        assert!(t
            .raw
            .real_idxs
            .iter()
            .all(|i| i.cols.iter().all(|&(n, _)| n != lv.col_num)));
        assert!(t
            .raw
            .lval
            .iter()
            .any(|l| l.col_num == lv.col_num && l.owned != 0));
        let at = def.columns.iter().position(|c| c.name == "Lv").unwrap();
        let rows = s.rows("MSysAccessStorage").unwrap();
        let is_set =
            |r: &(RowId, Vec<Value>)| matches!(&r.1[at], Value::Binary(b) if !b.is_empty());
        let with_lv: Vec<RowId> = rows.iter().filter(|r| is_set(r)).map(|r| r.0).collect();
        let without: Vec<RowId> = rows.iter().filter(|r| !is_set(r)).map(|r| r.0).collect();
        assert!(
            !with_lv.is_empty() && !without.is_empty(),
            "both kinds of row"
        );

        let count = s.reader.page_count();
        // 9000 bytes: a chain of long-value rows. A row that holds a value
        // already has the 12 bytes of its descriptor, so it stays where it is.
        let big = Value::Binary((0..9000).map(|i| (i % 251) as u8).collect());
        update_one(
            &mut s,
            "MSysAccessStorage",
            &[with_lv[0]],
            "Lv",
            big.clone(),
        );
        assert!(s.reader.page_count() > count);
        assert!(entry(&mut s, "MSysAccessStorage", with_lv[0])
            .target
            .is_none());
        // One without a value takes the descriptor and moves behind a stub.
        update_one(&mut s, "MSysAccessStorage", &[without[0]], "Lv", big);
        assert!(entry(&mut s, "MSysAccessStorage", without[0])
            .target
            .is_some());
        assert_eq!(assert_digest_kept(&mut s, "MSysAccessStorage"), 3);
        check_gate(&mut s);
        let out = save(&mut s);
        let mut again = WriteSession::from_bytes(out).unwrap();
        assert_eq!(
            again.rows("MSysAccessStorage").unwrap(),
            s.rows("MSysAccessStorage").unwrap()
        );
    });
}

// -- faults ------------------------------------------------------------------

#[test]
fn ops_fault_at_every_write_step_restore_state() {
    for (name, mut s) in fixture_sessions() {
        // An insert that appends a page, writes a long value in a chain of
        // rows, places the row and bumps the count: several writes, each
        // failed in turn.
        let big = typed_row("m".repeat(5000), vec![9; 9000]);
        let (id, steps) = fault_everywhere(&mut s, |s| s.insert("p2_types", &big));
        assert!(steps > 8, "{name}: {steps} steps");
        // The first row on an empty table appends its page.
        let (first, steps) = fault_everywhere(&mut s, |s| s.insert("p2_empty", &int_str(1, "one")));
        assert!(steps >= 5, "{name}: {steps} steps");
        // A second op on pages the session has already changed.
        let (second, steps) =
            fault_everywhere(&mut s, |s| s.insert("p2_empty", &int_str(2, "two")));
        // The data page and the row count of the table definition.
        assert_eq!(steps, 2, "{name}");
        assert_eq!(second.page, first.page);
        let (n, steps) = fault_everywhere(&mut s, |s| s.delete("p2_empty", &[first]));
        assert_eq!((n, steps >= 2), (1, true), "{name}");
        let (n, _) = fault_everywhere(&mut s, |s| s.delete("p2_types", &[id]));
        assert_eq!(n, 1);
        assert_eq!(tdef_count(&mut s, "p2_empty"), 1);
        assert_eq!(tdef_count(&mut s, "p2_types"), 3);
        // Updates. In place: the one data page is written.
        let ids = ids_on_fullest_page(&mut s, "p2_keyed");
        let money = [("amt", Value::Money("1.0000".into()))];
        let (n, steps) = fault_everywhere(&mut s, |s| s.update("p2_keyed", &ids[..1], &money));
        assert_eq!((n, steps), (1, 1), "{name}");
        // A move: the new row's page, and the stub.
        let grow = [("name", long_text('x', 255))];
        let (n, steps) = fault_everywhere(&mut s, |s| s.update("p2_keyed", &ids[..1], &grow));
        assert_eq!(n, 1);
        assert!(steps >= 2, "{name}: {steps} steps");
        // A second op on pages the session has already changed: the moved row
        // grows again, with a chain of long-value rows, which deletes its old
        // target.
        let memo = [("note", long_text('m', 5000))];
        let (n, steps) = fault_everywhere(&mut s, |s| s.update("p2_keyed", &ids[..1], &memo));
        assert_eq!(n, 1);
        assert!(steps > 4, "{name}: {steps} steps");
        // Two ids at once on one page: all or nothing at every step.
        let both = [("name", long_text('y', 255)), ("note", long_text('n', 70))];
        let (n, steps) = fault_everywhere(&mut s, |s| s.update("p2_keyed", &ids[1..3], &both));
        assert_eq!(n, 2);
        assert!(steps > 4, "{name}: {steps} steps");
        assert_eq!(tdef_count(&mut s, "p2_keyed"), 60);
        assert_digest_kept(&mut s, "p2_keyed");
        check_gate(&mut s);
        // Keyed (B7): p2_keyed is keyable now, so its insert, key update and
        // delete are all-or-nothing at every step too.
        let (id, steps) = fault_everywhere(&mut s, |s| {
            s.insert("p2_keyed", &[("id", Value::Long(1000))])
        });
        assert!(steps >= 2, "{name}: {steps} steps");
        let (n, steps) = fault_everywhere(&mut s, |s| {
            s.update("p2_keyed", &[id], &[("id", Value::Long(1001))])
        });
        assert_eq!((n, steps >= 1), (1, true), "{name}");
        let (n, steps) = fault_everywhere(&mut s, |s| s.delete("p2_keyed", &[id]));
        assert_eq!((n, steps >= 2), (1, true), "{name}");
        assert_eq!(tdef_count(&mut s, "p2_keyed"), 60);
        // Text-keyed (T6): p2_textkey is keyable too, and its insert, key
        // update and delete (which encode every key before staging) are
        // all-or-nothing at every step.
        let held = tdef_count(&mut s, "p2_textkey");
        let (id, steps) = fault_everywhere(&mut s, |s| {
            s.insert("p2_textkey", &[("code", Value::Text("T1".into()))])
        });
        assert!(steps >= 2, "{name}: {steps} steps");
        let (n, steps) = fault_everywhere(&mut s, |s| {
            s.update("p2_textkey", &[id], &[("code", Value::Text("T2".into()))])
        });
        assert_eq!((n, steps >= 1), (1, true), "{name}");
        let (n, steps) = fault_everywhere(&mut s, |s| s.delete("p2_textkey", &[id]));
        assert_eq!((n, steps >= 2), (1, true), "{name}");
        assert_eq!(tdef_count(&mut s, "p2_textkey"), held);
        let (id, _) = fault_everywhere(&mut s, |s| {
            s.insert("p2_textkey", &[("code", Value::Text("T3".into()))])
        });
        let out = save(&mut s);
        let back = plain_rows(out, "p2_textkey");
        assert!(
            back.iter().any(|r| r[0] == Value::Text("T3".into())),
            "{name}"
        );
        let _ = id;
    }
}

// -- refusals ----------------------------------------------------------------

/// A column of a synthetic table.
fn col(name: &str, ty: ColumnType, num: u16, fixed: bool, at: u16, size: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        col_type: ty,
        col_num: num,
        var_col_num: if fixed { 0 } else { at },
        fixed_offset: if fixed { at } else { 0 },
        col_size: size,
        flags: column_flags::NULLABLE | if fixed { column_flags::FIXED } else { 0 },
        is_fixed: fixed,
        scale: 0,
        precision: 0,
        is_calculated: false,
        display_index: num,
        complex_id: None,
    }
}

/// p2_empty (`n` Long fixed, `s` Text(50) variable), a clean table with no
/// property, to change one thing at a time.
fn clean_table() -> Table {
    let mut s = WriteSession::from_bytes(
        fixture("p2-jet4.mdb")
            .or_else(|| fixture("p2-ace14.accdb"))
            .expect("a P2 fixture"),
    )
    .unwrap();
    let t = Table::load(&mut s, "p2_empty").unwrap();
    assert!(t.refuse_table(Op::Insert).is_ok() && t.refuse_table(Op::Delete).is_ok());
    assert!(t.props.as_ref().unwrap().is_empty());
    t
}

fn prop_map(ty: PropMapType, name: &str, props: &[(&str, Value)]) -> PropertyMap {
    PropertyMap {
        map_type: ty,
        name: name.into(),
        properties: props
            .iter()
            .map(|(n, v)| Property {
                name: (*n).into(),
                value: v.clone(),
                ddl: false,
            })
            .collect(),
    }
}

/// `t` with the column property `name` = `value` on the column `column`.
fn with_col_prop(mut t: Table, column: &str, name: &str, value: Value) -> Table {
    t.props = Ok(vec![prop_map(
        PropMapType::Column,
        column,
        &[(name, value)],
    )]);
    t
}

fn t_insert(t: &Table, values: &[(&str, Value)]) -> Result<(), WriteError> {
    t.refuse_table(Op::Insert)?;
    t.plan_insert(values).map(|_| ())
}

fn both_ops_refuse(t: &Table, words: &[&str]) {
    for op in [Op::Insert, Op::Delete] {
        let m = refusal(t.refuse_table(op));
        for w in words {
            assert!(m.contains(w), "{op:?}: {m:?} lacks {w:?}");
        }
        assert!(m.contains(&t.name), "{op:?}: {m:?} lacks the table name");
    }
}

fn only_insert_refuses(t: &Table, words: &[&str]) {
    let m = refusal(t.refuse_table(Op::Insert));
    for w in words {
        assert!(m.contains(w), "{m:?} lacks {w:?}");
    }
    t.refuse_table(Op::Delete).unwrap();
}

/// The refusal of `op` on `t` as a whole.
fn all_ops_refuse(t: &Table, words: &[&str]) {
    for op in [Op::Insert, Op::Update, Op::Delete] {
        let m = refusal(t.refuse_table(op));
        for w in words {
            assert!(m.contains(w), "{op:?}: {m:?} lacks {w:?}");
        }
        assert!(m.contains(&t.name), "{op:?}: {m:?} lacks the table name");
    }
}

/// The checks of an update of `t` that need no session.
fn t_update(t: &Table, set: &[(&str, Value)]) -> Result<(), WriteError> {
    t.refuse_table(Op::Update)?;
    t.plan_update(set).map(|_| ())
}

/// `set` refuses, naming the table and the words.
fn update_refuses(t: &Table, set: &[(&str, Value)], words: &[&str]) {
    let m = refusal(t_update(t, set));
    for w in words {
        assert!(m.contains(w), "{m:?} lacks {w:?}");
    }
    assert!(m.contains(&t.name), "{m:?} lacks the table name");
}

/// P3a B7: the blanket index refusal is gone. An insert and a delete on the
/// numeric-keyed `p2_keyed` are allowed (the save rebuilds its index). P3b T6:
/// so are they on its text-keyed twin `p2_textkey`, whose keys are built now;
/// the twin that still refuses is a code outside the proven set, at the call,
/// naming the table and the index. (Was `refuses_index`, which asserted the
/// refusal on both.)
#[test]
fn index_refusal_follows_keyable() {
    for (name, mut s) in fixture_sessions() {
        let ids: Vec<RowId> = s
            .rows("p2_keyed")
            .unwrap()
            .into_iter()
            .map(|r| r.0)
            .collect();
        s.insert("p2_keyed", &[("id", Value::Long(1000))]).unwrap();
        assert_eq!(s.delete("p2_keyed", &ids[..1]).unwrap(), 1);
        assert_eq!(s.rows("p2_keyed").unwrap().len(), 60, "{name}");
        let out = save(&mut s);
        assert_eq!(plain_rows(out, "p2_keyed").len(), 60, "{name}");

        let ids: Vec<RowId> = s.rows("p2_textkey").unwrap().iter().map(|r| r.0).collect();
        let rows = s.rows("p2_textkey").unwrap().len();
        let coll = text_coll(&mut s, "p2_textkey");
        // The twin that still refuses: nothing is staged.
        let bad = unproven_text(coll, "Q");
        refused_with(&mut s, &["p2_textkey", "index", "proven"], |s| {
            s.insert("p2_textkey", &[("code", Value::Text(bad.clone()))])
        });
        // The allowed calls.
        s.insert("p2_textkey", &[("code", Value::Text("Q".into()))])
            .unwrap();
        assert_eq!(s.delete("p2_textkey", &ids[..1]).unwrap(), 1);
        assert_eq!(s.rows("p2_textkey").unwrap().len(), rows, "{name}");
        let out = save(&mut s);
        let back = plain_rows(out, "p2_textkey");
        assert_eq!(back.len(), rows, "{name}");
        assert!(
            back.iter().any(|r| r[0] == Value::Text("Q".into())),
            "{name}"
        );
    }
}

/// The collation of the first Text column of `table`.
fn text_coll(s: &mut WriteSession, table: &str) -> Collation {
    let t = Table::load(s, table).unwrap();
    let n = t
        .def
        .columns
        .iter()
        .find(|c| c.col_type == ColumnType::Text)
        .unwrap()
        .col_num;
    Collation::of(keys::raw_column(&t.raw, n).unwrap().sort).unwrap()
}

#[test]
fn refuses_enforced_relationship_table_in_corpus() {
    let mut files = Vec::new();
    corpus(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    let mut checked = 0;
    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(mut s) = WriteSession::from_bytes(bytes) else {
            continue;
        };
        let catalog = read_catalog(&mut s.reader).unwrap();
        let Ok(rels) = read_relationships_in(&mut s.reader, &catalog) else {
            continue;
        };
        for rel in rels.iter().filter(|r| r.has_referential_integrity()) {
            for table in [&rel.from_table, &rel.to_table] {
                let t = Table::load(&mut s, table).unwrap();
                // Insert, delete and a key update all go through `keyable`.
                let m = refusal(t.require_keyable(&mut s));
                // A system table in a relationship (MSysNavPaneGroups) is
                // refused first, by the X6 guard.
                if t.is_system {
                    assert!(
                        m.contains("system table"),
                        "{}: {table}: {m}",
                        path.display()
                    );
                } else {
                    assert!(
                        m.contains("index") || m.contains("relationship"),
                        "{}: {table}: {m}",
                        path.display()
                    );
                }
                checked += 1;
            }
        }
    }
    println!("{checked} tables of enforced relationships refused");
    assert!(checked > 0);
}

#[test]
fn refuses_inherited_non_index_finding() {
    for (name, _) in FIXTURES {
        let Some(mut bytes) = fixture(name) else {
            continue;
        };
        // The table definition says 5 rows, there are none: a finding the
        // source carries and no save gets past (RowCountMismatch).
        let page = tdef_page_of(&bytes, "p2_empty") as usize * 4096;
        put_u32(&mut bytes, page + 16, 5);
        let mut s = WriteSession::from_bytes(bytes).unwrap();
        refused_with(&mut s, &["p2_empty", "RowCountMismatch"], |s| {
            s.insert("p2_empty", &int_str(1, "a"))
        });
        refused_with(&mut s, &["p2_empty", "RowCountMismatch"], |s| {
            s.delete("p2_empty", &[RowId { page: 3, row: 0 }])
        });
        refused_with(&mut s, &["p2_empty", "RowCountMismatch"], |s| {
            s.update(
                "p2_empty",
                &[RowId { page: 3, row: 0 }],
                &[("n", Value::Long(1))],
            )
        });
        // Another table of the same file is not held back by it.
        s.insert("p2_types", &typed_row("m".into(), vec![1]))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        save(&mut s);
    }
    let mut t = clean_table();
    t.inherited.push("PageLeak: page 9".into());
    all_ops_refuse(&t, &["PageLeak"]);
}

#[test]
fn refuses_linked_table() {
    let Some(mut s) = corpus_session("V2007/linkerTestV2007.accdb") else {
        return;
    };
    // Table2 is a table linked from another database file.
    refused_with(&mut s, &["Table2", "linked"], |s| {
        s.insert("Table2", &[("Field1", Value::Text("a".into()))])
    });
    refused_with(&mut s, &["Table2", "linked"], |s| {
        s.delete("Table2", &[RowId { page: 3, row: 0 }])
    });
    refused_with(&mut s, &["Table2", "linked"], |s| {
        s.update(
            "Table2",
            &[RowId { page: 3, row: 0 }],
            &[("Field1", Value::Text("a".into()))],
        )
    });
    refused_with(&mut s, &["Table2", "linked"], |s| s.rows("Table2"));
    refused_with(&mut s, &["Table2", "linked"], |s| s.table_def("Table2"));
    // A name that is no object at all is a different refusal.
    refused_with(&mut s, &["unknown table"], |s| s.rows("NoSuchTable"));
    save(&mut s);
}

#[test]
fn refuses_data_macros() {
    let mut t = clean_table();
    t.has_data_macros = true;
    all_ops_refuse(&t, &["data macros"]);
    // A corpus table that carries LvExtra is refused, for that or its index.
    let Some(mut s) = corpus_session("V2010/macroTestV2010.accdb") else {
        return;
    };
    let catalog = read_catalog(&mut s.reader).unwrap();
    let entry = find_table(&catalog, "tblItems").unwrap();
    assert!(entry.lv_extra.is_some());
    let t = Table::load(&mut s, "tblItems").unwrap();
    assert!(t.has_data_macros);
    for op in [Op::Insert, Op::Update, Op::Delete] {
        // Insert and delete refuse the index first.
        let m = refusal(t.refuse_table(op));
        assert!(op != Op::Update || m.contains("data macros"), "{op:?}: {m}");
    }
    save(&mut s);
}

#[test]
fn refuses_table_validation_rule() {
    let mut t = clean_table();
    t.props = Ok(vec![prop_map(
        PropMapType::Default,
        "",
        &[("ValidationRule", Value::Text("[n] > 0".into()))],
    )]);
    all_ops_refuse(&t, &["ValidationRule"]);
    // An empty rule is none.
    t.props = Ok(vec![prop_map(
        PropMapType::Default,
        "",
        &[("ValidationRule", Value::Text(String::new()))],
    )]);
    t.refuse_table(Op::Insert).unwrap();
}

#[test]
fn refuses_column_validation_rule() {
    let t = with_col_prop(
        clean_table(),
        "s",
        "ValidationRule",
        Value::Text("Like 'a*'".into()),
    );
    // A column nobody sets still refuses the insert; a delete has no value to check.
    only_insert_refuses(&t, &["column s", "ValidationRule"]);
    let m = refusal(t_insert(&t, &[("n", Value::Long(1))]));
    assert!(m.contains("ValidationRule"));
}

#[test]
fn refuses_unparseable_lvprop() {
    let mut t = clean_table();
    t.props = Err("LvProp header: unknown magic bytes".into());
    all_ops_refuse(&t, &["LvProp", "cannot be read"]);
    // The corpus has no such table, so the error comes from the real parser too.
    let bad = crate::prop::parse_lvprop(b"XXXX", crate::encoding::TextEncoding::Unicode);
    assert!(bad.is_err());
}

#[test]
fn refuses_replication_columns() {
    for name in ["s_GUID", "s_Lineage", "s_Generation"] {
        let mut t = clean_table();
        let mut c = col(name, ColumnType::Long, 2, true, 4, 4);
        c.flags |= column_flags::HIDDEN;
        t.def.columns.push(c);
        all_ops_refuse(&t, &[name, "replicat"]);
    }
}

#[test]
fn refuses_autonumber() {
    // B6: a Long AutoNumber with no DefaultValue no longer refuses the table
    // (the insert numbers it); a value given for it still refuses, and so does
    // an insert whose AutoNumber was not assigned.
    // A real table: MSysNameMap carries an AutoNumber Id.
    if let Some(mut s) = corpus_session("V2000/indexTestV2000.mdb") {
        let t = Table::load(&mut s, "MSysNameMap").unwrap();
        t.refuse_table(Op::Insert).unwrap();
        let m = refusal(t.plan_insert(&[("Id", Value::Long(1))]));
        assert!(m.contains("MSysNameMap") && m.contains("column Id") && m.contains("AutoNumber"));
        save(&mut s);
    }
    let mut t = clean_table();
    let mut c = col("id", ColumnType::Long, 2, true, 4, 4);
    c.flags |= column_flags::AUTO_LONG;
    t.def.columns.push(c);
    t.raw.max_cols = 3;
    t.refuse_table(Op::Insert).unwrap();
    // A given value refuses.
    let m = refusal(t_insert(
        &t,
        &[("id", Value::Long(1)), ("n", Value::Long(1))],
    ));
    assert!(m.contains("column id") && m.contains("AutoNumber"), "{m}");
    // No assigned value (`assign_auto` not run): refuses rather than a NULL id.
    let m = refusal(t_insert(&t, &int_str(1, "a")));
    assert!(m.contains("column id") && m.contains("AutoNumber"), "{m}");
    // Assigned: the row has the id.
    t.auto = Some(AutoAssign {
        col_num: 2,
        value: 7,
    });
    t_insert(&t, &int_str(1, "a")).unwrap();
}

#[test]
fn refuses_complex_column() {
    let mut t = clean_table();
    let mut c = col("files", ColumnType::ComplexType, 2, true, 4, 4);
    c.complex_id = Some(7);
    t.def.columns.push(c);
    // The delete refuses as well: the rows of the hidden table would orphan.
    both_ops_refuse(&t, &["column files", "complex"]);
    let mut t = clean_table();
    t.def.columns[0].complex_id = Some(1);
    both_ops_refuse(&t, &["complex"]);
}

#[test]
fn refuses_calculated_column() {
    let mut t = clean_table();
    let mut c = col("calc", ColumnType::Double, 2, true, 4, 8);
    c.is_calculated = true;
    t.def.columns.push(c);
    only_insert_refuses(&t, &["column calc", "calculated"]);
}

#[test]
fn refuses_append_only_column() {
    let t = with_col_prop(clean_table(), "s", "AppendOnly", Value::Bool(true));
    only_insert_refuses(&t, &["column s", "AppendOnly"]);
    // Not set to Yes: no refusal.
    let t = with_col_prop(clean_table(), "s", "AppendOnly", Value::Bool(false));
    t_insert(&t, &int_str(1, "a")).unwrap();
}

#[test]
fn refuses_hyperlink_column() {
    let mut t = clean_table();
    t.def.columns[1].flags |= column_flags::HYPERLINK;
    // Setting it refuses, even to NULL; leaving it out writes NULL.
    let m = refusal(t_insert(&t, &int_str(1, "http://a.example")));
    assert!(m.contains("column s") && m.contains("hyperlink"), "{m}");
    refusal(t_insert(&t, &[("n", Value::Long(1)), ("s", Value::Null)]));
    t_insert(&t, &[("n", Value::Long(1))]).unwrap();
    t.refuse_table(Op::Delete).unwrap();
}

#[test]
fn refuses_type_fixed_mismatch() {
    // Access wrote the 16-byte Binary cBin of p2_types as a fixed column,
    // which the readers decode as NULL: setting it refuses, leaving it out
    // does not refuse the table.
    for (name, mut s) in fixture_sessions() {
        refused_with(&mut s, &["p2_types", "cBin", "stored as fixed"], |s| {
            s.insert("p2_types", &[("cBin", Value::Binary(vec![1; 16]))])
        });
        let id = s.insert("p2_types", &[("tag", Value::Text("t".into()))]);
        assert!(id.is_ok(), "{name}: {id:?}");
        // A delete does not look at the layout of the columns.
        let id = s.rows("p2_types").unwrap()[2].0;
        assert_eq!(s.delete("p2_types", &[id]).unwrap(), 1, "{name}");
        check_gate(&mut s);
        save(&mut s);
    }
    // A Text stored fixed refuses to be set, even to NULL, and may be left out.
    let mut t = clean_table();
    t.def
        .columns
        .push(col("fx", ColumnType::Text, 2, true, 4, 10));
    t.raw.max_cols = 3;
    t.refuse_table(Op::Insert).unwrap();
    for v in [Value::Text("x".into()), Value::Null] {
        let m = refusal(t.plan_insert(&[("fx", v)]));
        assert!(
            m.contains("column fx") && m.contains("stored as fixed"),
            "{m}"
        );
    }
    t.plan_insert(&int_str(1, "a")).unwrap();
    // A Long stored as variable takes its four bytes in the variable slot.
    let mut t = clean_table();
    t.def
        .columns
        .push(col("vn", ColumnType::Long, 2, false, 1, 4));
    t.raw.max_cols = 3;
    t.raw.var_cols = 2;
    t.refuse_table(Op::Insert).unwrap();
    let plan = t.plan_insert(&[("vn", Value::Long(0x0102_0304))]).unwrap();
    assert_eq!(plan.row.vars[1], [4, 3, 2, 1]);
    assert_eq!(plan.row.mask[0] & 0b100, 0b100);
}

#[test]
fn refuses_var_table_rule_mismatch() {
    let mut t = clean_table();
    t.raw.var_cols = 0;
    let m = refusal(t.plan_insert(&int_str(1, "a")));
    assert!(m.contains("definition has 0 variable columns"), "{m}");
    // And the other way: the definition counts a variable column, none exists.
    let mut t = clean_table();
    t.def.columns.remove(1);
    t.raw.max_cols = 1;
    let m = refusal(t.plan_insert(&[("n", Value::Long(1))]));
    assert!(m.contains("definition has 1 variable columns"), "{m}");
    let mut t = clean_table();
    t.raw.max_cols = 1;
    let m = refusal(t.plan_insert(&int_str(1, "a")));
    assert!(m.contains("column s") && m.contains("room for 1"), "{m}");
    // Fixed columns that overlap.
    let mut t = clean_table();
    t.def
        .columns
        .push(col("ov", ColumnType::Long, 2, true, 2, 4));
    t.raw.max_cols = 3;
    let m = refusal(t.plan_insert(&int_str(1, "a")));
    assert!(m.contains("overlap"), "{m}");
    // Delete does not build a row.
    t.refuse_table(Op::Delete).unwrap();
}

#[test]
fn refuses_leading_bom() {
    let t = clean_table();
    let m = refusal(t.plan_insert(&int_str(1, "\u{FEFF}x")));
    assert!(m.contains("U+FEFF") && m.contains("column s"), "{m}");
    // Inside the text it is a character like another.
    t.plan_insert(&int_str(1, "x\u{FEFF}")).unwrap();
    for (_, mut s) in fixture_sessions() {
        refused_with(&mut s, &["U+FEFF"], |s| {
            s.insert("p2_empty", &int_str(1, "\u{FEFF}"))
        });
        save(&mut s);
    }
    // A Memo too (the typed fixture has one).
    for (_, mut s) in fixture_sessions() {
        let values = typed_row("\u{FEFF}memo".into(), vec![1]);
        refused_with(&mut s, &["U+FEFF", "cMemo"], |s| {
            s.insert("p2_types", &values)
        });
    }
}

#[test]
fn refuses_type_outside_allowlist() {
    for (ty, size) in [
        (ColumnType::BigInt, 8),
        (ColumnType::DateTimeExtended, 42),
        (ColumnType::Unknown(17), 4),
    ] {
        let mut t = clean_table();
        t.def
            .columns
            .push(col("odd", ty, 2, ty.fixed_size().is_some(), 4, size));
        t.raw.max_cols = 3;
        // Setting it refuses; leaving it NULL does not refuse the table.
        let m = refusal(t.plan_insert(&[("odd", Value::Long(1))]));
        assert!(m.contains("column odd"), "{ty:?}: {m}");
        refusal(t.plan_insert(&[("odd", Value::Null)]));
        t.refuse_table(Op::Insert).unwrap();
        t.plan_insert(&int_str(1, "a")).unwrap();
    }
}

#[test]
fn refuses_required_without_value() {
    let t = with_col_prop(clean_table(), "n", "Required", Value::Bool(true));
    let m = refusal(t_insert(&t, &[("s", Value::Text("a".into()))]));
    assert!(m.contains("column n") && m.contains("Required"), "{m}");
    refusal(t_insert(
        &t,
        &[("n", Value::Null), ("s", Value::Text("a".into()))],
    ));
    t_insert(&t, &int_str(1, "a")).unwrap();
    t.refuse_table(Op::Delete).unwrap();
}

#[test]
fn refuses_default_value_without_value() {
    let t = with_col_prop(
        clean_table(),
        "s",
        "DefaultValue",
        Value::Text("\"abc\"".into()),
    );
    let m = refusal(t_insert(&t, &[("n", Value::Long(1))]));
    assert!(m.contains("column s") && m.contains("\\\"abc\\\""), "{m}");
    // Given, even as NULL, the value is the caller's.
    t_insert(&t, &int_str(1, "a")).unwrap();
    t_insert(&t, &[("n", Value::Long(1)), ("s", Value::Null)]).unwrap();
    t.refuse_table(Op::Delete).unwrap();
}

#[test]
fn refuses_zero_length_string_unless_allowed() {
    // DAO wrote no AllowZeroLength property: not explicitly true.
    for (_, mut s) in fixture_sessions() {
        refused_with(&mut s, &["column s", "zero-length"], |s| {
            s.insert("p2_empty", &int_str(1, ""))
        });
        save(&mut s);
    }
    let t = clean_table();
    refusal(t.plan_insert(&int_str(1, "")));
    let no = with_col_prop(clean_table(), "s", "AllowZeroLength", Value::Bool(false));
    refusal(no.plan_insert(&int_str(1, "")));
    let yes = with_col_prop(clean_table(), "s", "AllowZeroLength", Value::Bool(true));
    let plan = yes.plan_insert(&int_str(1, "")).unwrap();
    // A zero-length string is not NULL: the mask bit is set.
    assert_eq!(plan.row.mask[0] & 0b10, 0b10);
    // NULL is not a zero-length string.
    t.plan_insert(&[("n", Value::Long(1)), ("s", Value::Null)])
        .unwrap();
}

#[test]
fn refuses_bool_only_table() {
    let mut t = clean_table();
    t.def.columns = vec![col("flag", ColumnType::Boolean, 0, true, 0, 1)];
    t.raw.max_cols = 1;
    t.raw.var_cols = 0;
    let m = refusal(t.plan_insert(&[("flag", Value::Bool(true))]));
    assert!(m.contains("Booleans"), "{m}");
    t.refuse_table(Op::Delete).unwrap();
}

#[test]
fn refuses_row_over_4060_bytes() {
    // Ten Text(255) columns hold 5100 bytes in all.
    let mut t = clean_table();
    t.def.columns = (0..10)
        .map(|i| col(&format!("t{i}"), ColumnType::Text, i, false, i, 510))
        .collect();
    t.raw.max_cols = 10;
    t.raw.var_cols = 10;
    let text = "x".repeat(255);
    let given = |n: usize| -> Vec<(String, Value)> {
        (0..n)
            .map(|i| (format!("t{i}"), Value::Text(text.clone())))
            .collect()
    };
    let plan = |n: usize| {
        let owned = given(n);
        let values: Vec<(&str, Value)> =
            owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        t.plan_insert(&values)
    };
    // 7 x 510 + the row's own bytes fits, 8 x 510 does not.
    assert!(plan(7).unwrap().row.len() <= 4060);
    let m = refusal(plan(8));
    assert!(m.contains("4060"), "{m}");
    // A long value counts for its descriptor, or its data when inline.
    let mut t = clean_table();
    t.raw.lval = vec![tdef_raw::RawLval {
        col_num: 1,
        owned: 0x100,
        free: 0,
    }];
    t.def.columns[1] = col("s", ColumnType::Memo, 1, false, 0, 0);
    let plan = t
        .plan_insert(&[("s", Value::Text("m".repeat(5000)))])
        .unwrap();
    assert_eq!(plan.longs.len(), 1);
    assert_eq!(plan.row.vars[0].len(), 12);
    // No map for the column: refused before anything is written.
    t.raw.lval.clear();
    let m = refusal(t.plan_insert(&[("s", Value::Text("m".repeat(5000)))]));
    assert!(m.contains("long-value pages map"), "{m}");
    t.plan_insert(&[("s", Value::Text("m".repeat(30)))])
        .unwrap();
    let _ = Encoded::Null;
}

// -- update refusals ---------------------------------------------------------

/// P3a B7: setting a key column of a keyable table is allowed (the save
/// rebuilds), and a collision is a `KeyViolation`; a text-keyed table still
/// refuses, naming the column. (Was `refuses_setting_indexed_column`.)
#[test]
fn setting_indexed_column_follows_keyable() {
    for (name, mut s) in fixture_sessions() {
        let rows = s.rows("p2_keyed").unwrap();
        let first = rows[0].0;
        let id_of = |r: &Vec<Value>| match r[0] {
            Value::Long(v) => v,
            ref o => panic!("{o:?}"),
        };
        let held = id_of(&rows[1].1);
        // Another row holds the key: a violation, nothing changed.
        let before = state(&mut s);
        match s.update("p2_keyed", &[first], &[("id", Value::Long(held))]) {
            Err(WriteError::KeyViolation(m)) => {
                assert!(m.contains("p2_keyed") && m.contains("already held"), "{m}")
            }
            other => panic!("{name}: {other:?}"),
        }
        assert!(state(&mut s) == before, "{name}");
        // The key of another column of the same call is no excuse.
        assert!(matches!(
            s.update(
                "p2_keyed",
                &[first],
                &[("amt", Value::Null), ("id", Value::Long(held))],
            ),
            Err(WriteError::KeyViolation(_))
        ));
        assert!(state(&mut s) == before, "{name}");
        // A free key goes through, and the save holds it.
        s.update("p2_keyed", &[first], &[("id", Value::Long(1000))])
            .unwrap();
        let out = save(&mut s);
        let ids: Vec<i32> = plain_rows(out, "p2_keyed").iter().map(id_of).collect();
        assert!(ids.contains(&1000) && ids.len() == 60, "{name}");
        // A column of a text key: its keys are built now (P3b T6), so a free
        // code goes through; the twin that refuses is a code outside the
        // proven set, at the call.
        let ids: Vec<RowId> = s.rows("p2_textkey").unwrap().iter().map(|r| r.0).collect();
        let coll = text_coll(&mut s, "p2_textkey");
        let bad = unproven_text(coll, "Z");
        refused_with(&mut s, &["p2_textkey", "index", "proven"], |s| {
            s.update(
                "p2_textkey",
                &ids[..1],
                &[("code", Value::Text(bad.clone()))],
            )
        });
        s.update(
            "p2_textkey",
            &ids[..1],
            &[("code", Value::Text("Z".into()))],
        )
        .unwrap();
        let out = save(&mut s);
        let codes = plain_rows(out, "p2_textkey");
        assert!(
            codes.iter().any(|r| r[0] == Value::Text("Z".into())),
            "{name}"
        );
        assert_eq!(s.rows("p2_keyed").unwrap().len(), 60, "{name}");
        save(&mut s);
    }
    // A table with a real index no logical index names (as a foreign key
    // leaves): the columns of the real index are the ones refused.
    let mut t = clean_table();
    t.raw.real_idxs.push(tdef_raw::RawRealIdx {
        cols: vec![(1, 0)],
        usage_map: 0,
        root: 0,
        flags: 0,
    });
    // `plan_update` records that a key column is set, which is what makes the
    // call need a keyable table and the key checks.
    let key = |t: &Table, set: &[(&str, Value)]| t.plan_update(set).unwrap().key_cols;
    assert!(key(&t, &[("s", Value::Text("a".into()))]));
    assert!(!key(&t, &[("n", Value::Long(1))]));
    t_update(&t, &[("n", Value::Long(1))]).unwrap();
    // `TableDef.indexes` is not what counts.
    let mut t = clean_table();
    t.raw.logical.push(tdef_raw::RawLogicalIdx {
        name_index: 0,
        real: 0,
        index_type: 1,
    });
    assert!(!key(&t, &[("s", Value::Text("a".into()))]));
    t_update(&t, &[("s", Value::Text("a".into()))]).unwrap();
}

#[test]
fn refuses_update_on_calculated_table() {
    let mut t = clean_table();
    let mut c = col("calc", ColumnType::Double, 2, true, 4, 8);
    c.is_calculated = true;
    t.def.columns.push(c);
    t.raw.max_cols = 3;
    // Whichever column is set: the cached result would go stale.
    update_refuses(&t, &[("n", Value::Long(1))], &["column calc", "calculated"]);
    update_refuses(&t, &[("calc", Value::Double(1.0))], &["calculated"]);
    // The corpus: the one table with a calculated column also has a finding
    // that refuses it first; without that, the column is the reason.
    if let Some(mut s) = corpus_session("V2010/calcFieldTestV2010.accdb") {
        let mut t = Table::load(&mut s, "Table1").unwrap();
        assert!(t.def.columns.iter().any(|c| c.is_calculated));
        assert!(refusal(t.refuse_table(Op::Update)).contains("RowCountMismatch"));
        t.inherited.clear();
        let m = refusal(t.refuse_table(Op::Update));
        assert!(m.contains("Table1") && m.contains("calculated"), "{m}");
        let id = RowId { page: 0, row: 0 };
        refused_with(&mut s, &["Table1"], |s| {
            s.update("Table1", &[id], &[("Field1", Value::Null)])
        });
    }
}

#[test]
fn refuses_update_setting_autonumber() {
    let mut t = clean_table();
    let mut c = col("id", ColumnType::Long, 2, true, 4, 4);
    c.flags |= column_flags::AUTO_LONG;
    t.def.columns.push(c);
    t.raw.max_cols = 3;
    update_refuses(&t, &[("id", Value::Long(1))], &["column id", "AutoNumber"]);
    // A table that has one can still be updated elsewhere.
    t_update(&t, &int_str(1, "a")).unwrap();
}

#[test]
fn refuses_update_setting_complex_column() {
    let mut t = clean_table();
    let mut c = col("files", ColumnType::ComplexType, 2, true, 4, 4);
    c.complex_id = Some(7);
    t.def.columns.push(c);
    t.raw.max_cols = 3;
    update_refuses(
        &t,
        &[("files", Value::Long(1))],
        &["column files", "complex"],
    );
    // The ComplexID of the row is kept when another column changes.
    t_update(&t, &int_str(1, "a")).unwrap();
    // Insert and delete refuse the table.
    both_ops_refuse(&t, &["complex"]);
}

#[test]
fn refuses_update_setting_append_only_column() {
    let t = with_col_prop(clean_table(), "s", "AppendOnly", Value::Bool(true));
    update_refuses(
        &t,
        &[("s", Value::Text("a".into()))],
        &["column s", "AppendOnly"],
    );
    t_update(&t, &[("n", Value::Long(1))]).unwrap();
    let t = with_col_prop(clean_table(), "s", "AppendOnly", Value::Bool(false));
    t_update(&t, &int_str(1, "a")).unwrap();
}

#[test]
fn refuses_update_setting_column_with_validation_rule() {
    let t = with_col_prop(
        clean_table(),
        "s",
        "ValidationRule",
        Value::Text("Like 'a*'".into()),
    );
    update_refuses(
        &t,
        &[("s", Value::Text("a".into()))],
        &["column s", "ValidationRule"],
    );
    // Another column is no concern of the rule.
    t_update(&t, &[("n", Value::Long(1))]).unwrap();
}

#[test]
fn refuses_update_setting_hyperlink() {
    let mut t = clean_table();
    t.def.columns[1].flags |= column_flags::HYPERLINK;
    update_refuses(
        &t,
        &[("s", Value::Text("http://a.example".into()))],
        &["column s", "hyperlink"],
    );
    update_refuses(&t, &[("s", Value::Null)], &["column s", "hyperlink"]);
    t_update(&t, &[("n", Value::Long(1))]).unwrap();
}

#[test]
fn refuses_update_type_fixed_mismatch() {
    for (name, mut s) in fixture_sessions() {
        let id = s.rows("p2_types").unwrap()[0].0;
        // The Binary Access stored as a fixed column is not set, even to NULL.
        for v in [Value::Binary(vec![1; 16]), Value::Null] {
            refused_with(
                &mut s,
                &["p2_types", "column cBin", "stored as fixed"],
                |s| s.update("p2_types", &[id], &[("cBin", v.clone())]),
            );
        }
        // The GUID it stored as a variable column is.
        s.update("p2_types", &[id], &[("cGuid", Value::Guid(GUID.into()))])
            .unwrap();
        check_gate(&mut s);
        save(&mut s);
        let _ = name;
    }
    let mut t = clean_table();
    t.def
        .columns
        .push(col("fx", ColumnType::Text, 2, true, 4, 10));
    t.raw.max_cols = 3;
    // A refusal of the row, with a row to set it in.
    let plan = t.plan_update(&[("fx", Value::Text("x".into()))]).unwrap();
    let mut row = RawRow::empty(&t.def, 3, 1).unwrap();
    let m = refusal(plan.apply(&t.name, &mut row));
    assert!(
        m.contains("column fx") && m.contains("stored as fixed"),
        "{m}"
    );
    t_update(&t, &int_str(1, "a")).unwrap();
}

#[test]
fn refuses_update_var_table_rule_mismatch() {
    let mut t = clean_table();
    t.raw.var_cols = 0;
    update_refuses(
        &t,
        &[("n", Value::Long(1))],
        &["definition has 0 variable columns"],
    );
    let mut t = clean_table();
    t.raw.max_cols = 1;
    update_refuses(&t, &[("n", Value::Long(1))], &["column s", "room for 1"]);
    // Unlike an insert, an update has no use for the overlap rule, and a
    // table of Booleans is updated through the row it has.
    let mut t = clean_table();
    t.def.columns = vec![col("flag", ColumnType::Boolean, 0, true, 0, 1)];
    t.raw.max_cols = 1;
    t.raw.var_cols = 0;
    t_update(&t, &[("flag", Value::Bool(true))]).unwrap();
}

#[test]
fn refuses_update_leading_bom() {
    let t = clean_table();
    update_refuses(
        &t,
        &[("s", Value::Text("\u{FEFF}x".into()))],
        &["U+FEFF", "column s"],
    );
    t_update(&t, &[("s", Value::Text("x\u{FEFF}".into()))]).unwrap();
}

#[test]
fn refuses_update_type_outside_allowlist() {
    for (ty, size) in [
        (ColumnType::BigInt, 8),
        (ColumnType::DateTimeExtended, 42),
        (ColumnType::Unknown(17), 4),
    ] {
        let mut t = clean_table();
        t.def
            .columns
            .push(col("odd", ty, 2, ty.fixed_size().is_some(), 4, size));
        t.raw.max_cols = 3;
        update_refuses(&t, &[("odd", Value::Long(1))], &["column odd"]);
        update_refuses(&t, &[("odd", Value::Null)], &["column odd"]);
        t_update(&t, &int_str(1, "a")).unwrap();
    }
}

#[test]
fn refuses_update_required_null_and_zero_length() {
    let t = with_col_prop(clean_table(), "n", "Required", Value::Bool(true));
    update_refuses(&t, &[("n", Value::Null)], &["column n", "Required"]);
    t_update(&t, &[("n", Value::Long(1))]).unwrap();
    // Required columns left alone are no concern.
    t_update(&t, &[("s", Value::Null)]).unwrap();
    // DAO wrote no AllowZeroLength: not explicitly true.
    let t = clean_table();
    update_refuses(
        &t,
        &[("s", Value::Text(String::new()))],
        &["column s", "zero-length"],
    );
    t_update(&t, &[("s", Value::Null)]).unwrap();
    let yes = with_col_prop(clean_table(), "s", "AllowZeroLength", Value::Bool(true));
    t_update(&yes, &[("s", Value::Text(String::new()))]).unwrap();
    for (_, mut s) in fixture_sessions() {
        let id = put(&mut s, 1, "a");
        refused_with(&mut s, &["column s", "zero-length"], |s| {
            s.update("p2_empty", &[id], &[("s", Value::Text(String::new()))])
        });
    }
}

#[test]
fn refuses_update_bad_arguments() {
    for (_, mut s) in fixture_sessions() {
        let id = put(&mut s, 1, "a");
        refused_with(&mut s, &["no_such"], |s| {
            s.update("no_such", &[id], &[("n", Value::Long(1))])
        });
        refused_with(&mut s, &["no column zz"], |s| {
            s.update("p2_empty", &[id], &[("zz", Value::Long(2))])
        });
        refused_with(&mut s, &["no column N"], |s| {
            s.update("p2_empty", &[id], &[("N", Value::Long(2))])
        });
        refused_with(&mut s, &["column n", "twice"], |s| {
            s.update(
                "p2_empty",
                &[id],
                &[("n", Value::Long(1)), ("n", Value::Long(2))],
            )
        });
        refused_with(&mut s, &["no columns"], |s| {
            s.update("p2_empty", &[id], &[])
        });
        refused_with(&mut s, &["no row ids"], |s| {
            s.update("p2_empty", &[], &[("n", Value::Long(1))])
        });
        refused_with(&mut s, &["twice"], |s| {
            s.update("p2_empty", &[id, id], &[("n", Value::Long(1))])
        });
        // A value of the wrong kind for the column.
        refused_with(&mut s, &["column n"], |s| {
            s.update("p2_empty", &[id], &[("n", Value::Text("x".into()))])
        });
        save(&mut s);
    }
}

#[test]
fn refuses_update_invalid_rowids() {
    for (name, mut s) in fixture_sessions() {
        let set = [("n", Value::Long(5))];
        // A target slot is no id; its stub is.
        let (stub, target) = with_moved_row(&mut s);
        refused_with(&mut s, &["row id", "target"], |s| {
            s.update("p2_empty", &[target], &set)
        });
        assert_eq!(s.update("p2_empty", &[stub], &set).unwrap(), 1, "{name}");
        assert_eq!(s.rows("p2_empty").unwrap()[0].1[0], Value::Long(5));
        // A deleted row, a row of another table, a page that is no data page,
        // a page past the end, a slot past the rows.
        let a = put(&mut s, 1, "a");
        let b = put(&mut s, 2, "b");
        s.delete("p2_empty", &[a]).unwrap();
        refused_with(&mut s, &["row id", "deleted"], |s| {
            s.update("p2_empty", &[b, a], &set)
        });
        let other = s.rows("p2_types").unwrap()[0].0;
        let past = RowId {
            page: s.reader.page_count() + 5,
            row: 0,
        };
        for id in [
            other,
            RowId { page: 0, row: 0 },
            past,
            RowId {
                page: b.page,
                row: 200,
            },
        ] {
            refused_with(&mut s, &["row id"], |s| {
                s.update("p2_empty", &[b, id], &set)
            });
        }
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn refuses_update_short_row_and_row_over_4060() {
    // A row written before the columns were added has fewer than the table
    // defines: a set column past it refuses, one inside it does not.
    let t = clean_table();
    let plan = t.plan_update(&int_str(1, "a")).unwrap();
    let mut row = RawRow::empty(&t.def, 2, 1).unwrap();
    row.col_count = 1;
    let m = refusal(plan.apply(&t.name, &mut row));
    assert!(m.contains("column s") && m.contains("1 columns"), "{m}");
    let plan = t.plan_update(&[("n", Value::Long(1))]).unwrap();
    plan.apply(&t.name, &mut row).unwrap();
    let mut row = RawRow::empty(&t.def, 2, 1).unwrap();
    row.vars.clear();
    let plan = t.plan_update(&[("s", Value::Text("a".into()))]).unwrap();
    let m = refusal(plan.apply(&t.name, &mut row));
    assert!(m.contains("variable columns"), "{m}");
    row.head.truncate(2);
    let plan = t.plan_update(&[("n", Value::Long(1))]).unwrap();
    let m = refusal(plan.apply(&t.name, &mut row));
    assert!(m.contains("fixed data"), "{m}");
    // A row that would pass 4060 bytes.
    let mut t = clean_table();
    t.def.columns = (0..10)
        .map(|i| col(&format!("t{i}"), ColumnType::Text, i, false, i, 510))
        .collect();
    t.raw.max_cols = 10;
    t.raw.var_cols = 10;
    let text = "x".repeat(255);
    let mut row = RawRow::empty(&t.def, 10, 10).unwrap();
    for i in 0..7 {
        let name = format!("t{i}");
        let plan = t
            .plan_update(&[(name.as_str(), Value::Text(text.clone()))])
            .unwrap();
        plan.apply(&t.name, &mut row).unwrap();
    }
    let plan = t.plan_update(&[("t7", Value::Text(text))]).unwrap();
    let m = refusal(plan.apply(&t.name, &mut row));
    assert!(m.contains("4060"), "{m}");
    // The same through a session: the seed row of p2_types is cut to the
    // columns of an older table definition, in the span it has.
    for (_, mut s) in fixture_sessions() {
        let id = s.rows("p2_types").unwrap()[0].0;
        let e = entry(&mut s, "p2_types", id);
        let mut raw = raw_row(&e.bytes, true).ok().unwrap();
        raw.col_count = 10;
        raw.mask.truncate(2);
        raw.vars.truncate(1);
        raw.pad_to(e.bytes.len());
        assert_eq!(raw.len(), e.bytes.len());
        s.staged(|s| {
            let mut page = s.reader.read_page_copy(id.page)?;
            let slot = parse_data_page(&page).slots[usize::from(id.row)];
            page[slot.start..slot.end].copy_from_slice(&raw.to_bytes());
            Ok(s.reader.write_page(id.page, page)?)
        })
        .unwrap();
        refused_with(&mut s, &["column tag", "10 columns"], |s| {
            s.update("p2_types", &[id], &[("tag", Value::Text("t".into()))])
        });
    }
}

/// Binary stored as a variable column. The P2 fixtures have none (Access
/// stored cBin fixed), so the corpus supplies them: every such column an
/// update accepts reads back what was set, grown to its size, shrunk to one
/// byte and set to NULL, after a save and a fresh open.
#[test]
fn update_variable_binary_roundtrips() {
    use super::super::rows::tests_rows::for_each_table;
    // Two files per version keep it quick: each update saves and reopens.
    let mut files: Vec<(_, std::path::PathBuf)> = Vec::new();
    let mut columns = Vec::new();
    for_each_table(|version, t| {
        if !files.iter().any(|(_, p)| p == &t.path) {
            if files.iter().filter(|(v, _)| *v == version).count() == 2 {
                return;
            }
            files.push((version, t.path.clone()));
        }
        for c in &t.def.columns {
            let key = (
                t.path.clone(),
                t.def.name.clone(),
                c.name.clone(),
                c.col_size,
            );
            if c.col_type == ColumnType::Binary
                && !c.is_fixed
                && !t.rows.is_empty()
                && !columns.contains(&key)
            {
                columns.push(key);
            }
        }
    });
    let mut written = Vec::new();
    let mut refused = Vec::new();
    'column: for (path, table, column, size) in &columns {
        let mut s = WriteSession::from_bytes(std::fs::read(path).unwrap()).unwrap();
        let at = s
            .table_def(table)
            .unwrap()
            .columns
            .iter()
            .position(|c| &c.name == column)
            .unwrap();
        let id = s.rows(table).unwrap()[0].0;
        let full = Value::Binary((0..*size).map(|i| (i % 251) as u8 + 1).collect());
        for v in [full, Value::Binary(vec![9]), Value::Null] {
            match s.update(table, &[id], &[(column.as_str(), v.clone())]) {
                Ok(_) => {}
                Err(WriteError::Unsupported(_)) => continue 'column,
                Err(e) => panic!("{}: {table}.{column}: {e}", path.display()),
            }
            let mut out = Vec::new();
            match s.save_to(&mut out) {
                Ok(()) => {}
                // A page this write touched hosts the usage map of another
                // table with an inherited finding: fail-closed at save.
                Err(WriteError::Refused(f)) => {
                    refused.push(format!("{}: {table}.{column}: {:?}", path.display(), f));
                    continue 'column;
                }
                Err(e) => panic!("{}: {table}.{column}: {e}", path.display()),
            }
            let mut again = WriteSession::from_bytes(out).unwrap();
            let row = again
                .rows(table)
                .unwrap()
                .into_iter()
                .find(|r| r.0 == id)
                .unwrap();
            assert_eq!(row.1[at], v, "{}: {table}.{column}", path.display());
        }
        written.push(format!("{}: {table}.{column}", path.display()));
    }
    eprintln!(
        "{} of {} variable Binary columns written: {written:#?}\nrefused at save: {refused:#?}",
        written.len(),
        columns.len()
    );
    assert!(
        !written.is_empty(),
        "no variable Binary column the session can update"
    );
}

// -- AutoNumber (B6) ---------------------------------------------------------

const P3_FILES: [&str; 3] = ["p3-jet4.mdb", "p3-ace12.accdb", "p3-ace14.accdb"];

/// Every P3 fixture that is present, as a session.
fn p3_sessions() -> Vec<(&'static str, WriteSession)> {
    P3_FILES
        .iter()
        .filter_map(|&name| Some((name, WriteSession::from_bytes(fixture(name)?).unwrap())))
        .collect()
}

/// The AutoNumber counter of the table definition (+20 of its first page).
fn counter_of(bytes_of_tdef: &[u8]) -> u32 {
    u32::from_le_bytes(bytes_of_tdef[20..24].try_into().unwrap())
}

fn counter(s: &mut WriteSession, table: &str) -> u32 {
    let tdef = Table::load(s, table).unwrap().page;
    counter_of(&s.reader.read_page_copy(tdef).unwrap())
}

/// A raw edit of the counter, as a synthetic file would carry.
fn set_counter(s: &mut WriteSession, table: &str, v: u32) {
    let tdef = Table::load(s, table).unwrap().page;
    let mut page = s.reader.read_page_copy(tdef).unwrap();
    put_u32(&mut page, 20, v);
    s.reader.raw_overlay_insert(tdef, page);
}

/// The ids of the AutoNumber column `id` of `table`, in row order.
fn ids_of(s: &mut WriteSession, table: &str) -> Vec<i32> {
    s.rows(table)
        .unwrap()
        .into_iter()
        .map(|(_, v)| match v[0] {
            Value::Long(n) => n,
            ref other => panic!("id is {other:?}"),
        })
        .collect()
}

fn ins(s: &mut WriteSession, text: &str) -> Result<RowId, WriteError> {
    s.insert("k_auto_noidx", &[("t", Value::Text(text.into()))])
}

#[test]
fn autonumber_assigns_counter_plus_one_and_writes_tdef() {
    for (name, mut s) in p3_sessions() {
        let before = ids_of(&mut s, "k_auto_noidx");
        let max = *before.iter().max().unwrap();
        assert_eq!(before.len(), 10, "{name}");
        assert_eq!(counter(&mut s, "k_auto_noidx"), max as u32, "{name}: E8");
        let a = ins(&mut s, "first").unwrap();
        assert_eq!(counter(&mut s, "k_auto_noidx"), max as u32 + 1, "{name}");
        let b = ins(&mut s, "second").unwrap();
        assert_eq!(counter(&mut s, "k_auto_noidx"), max as u32 + 2, "{name}");
        assert_eq!(tdef_count(&mut s, "k_auto_noidx"), 12, "{name}");
        let rows = s.rows("k_auto_noidx").unwrap();
        for (id, text, n) in [(a, "first", max + 1), (b, "second", max + 2)] {
            let (_, v) = rows.iter().find(|(r, _)| *r == id).unwrap();
            assert_eq!(v, &vec![Value::Long(n), Value::Text(text.into())], "{name}");
        }
        check_gate(&mut s);
        // `save_to` runs fsck and the gate; the output reads back through the
        // plain reader, counter included.
        let out = save(&mut s);
        let tdef = tdef_page_of(&out, "k_auto_noidx") as usize;
        let size = s.reader.format().page_size;
        assert_eq!(
            counter_of(&out[tdef * size..]),
            max as u32 + 2,
            "{name}: saved counter"
        );
        let plain = plain_rows(out, "k_auto_noidx");
        assert_eq!(plain.len(), 12, "{name}");
        assert_eq!(
            plain[10..].to_vec(),
            vec![
                vec![Value::Long(max + 1), Value::Text("first".into())],
                vec![Value::Long(max + 2), Value::Text("second".into())],
            ],
            "{name}"
        );
        assert_eq!(plain[..10].len(), before.len());
    }
}

#[test]
fn autonumber_not_moved_by_delete() {
    for (name, mut s) in p3_sessions() {
        let rows = s.rows("k_auto_noidx").unwrap();
        let last: Vec<RowId> = rows[7..].iter().map(|(id, _)| *id).collect();
        assert_eq!(s.delete("k_auto_noidx", &last).unwrap(), 3);
        // E8b: the counter stays above the column maximum.
        assert_eq!(counter(&mut s, "k_auto_noidx"), 10, "{name}");
        assert_eq!(*ids_of(&mut s, "k_auto_noidx").iter().max().unwrap(), 7);
        ins(&mut s, "after delete").unwrap();
        assert_eq!(counter(&mut s, "k_auto_noidx"), 11, "{name}");
        let ids = ids_of(&mut s, "k_auto_noidx");
        assert_eq!(
            ids.last(),
            Some(&11),
            "{name}: an id of a deleted row is not reused"
        );
        // Delete everything, including the new row: the counter still holds.
        let all: Vec<RowId> = s
            .rows("k_auto_noidx")
            .unwrap()
            .iter()
            .map(|(id, _)| *id)
            .collect();
        s.delete("k_auto_noidx", &all).unwrap();
        assert_eq!(counter(&mut s, "k_auto_noidx"), 11, "{name}");
        ins(&mut s, "from empty").unwrap();
        assert_eq!(ids_of(&mut s, "k_auto_noidx"), vec![12], "{name}");
        save(&mut s);
    }
}

#[test]
fn autonumber_refuses_overflow() {
    for (name, mut s) in p3_sessions() {
        for bad in [i32::MAX as u32, i32::MAX as u32 + 1, u32::MAX] {
            set_counter(&mut s, "k_auto_noidx", bad);
            refused_with(
                &mut s,
                &["k_auto_noidx", "column id", "counter", "range"],
                |s| ins(s, "x"),
            );
        }
        // The last counter that can still be assigned is i32::MAX - 1: the
        // row gets i32::MAX, and the next insert refuses.
        set_counter(&mut s, "k_auto_noidx", i32::MAX as u32 - 1);
        ins(&mut s, "last").unwrap();
        assert_eq!(counter(&mut s, "k_auto_noidx"), i32::MAX as u32, "{name}");
        assert_eq!(ids_of(&mut s, "k_auto_noidx").last(), Some(&i32::MAX));
        refused_with(&mut s, &["range"], |s| ins(s, "x"));
    }
}

#[test]
fn autonumber_refuses_counter_below_column_max() {
    for (name, mut s) in p3_sessions() {
        set_counter(&mut s, "k_auto_noidx", 9);
        refused_with(&mut s, &["k_auto_noidx", "column id", "below", "10"], |s| {
            ins(s, "x")
        });
        // Equal to the maximum is the normal case; above it is E8b.
        set_counter(&mut s, "k_auto_noidx", 10);
        ins(&mut s, "equal").unwrap();
        set_counter(&mut s, "k_auto_noidx", 50);
        ins(&mut s, "above").unwrap();
        assert_eq!(
            ids_of(&mut s, "k_auto_noidx")[10..].to_vec(),
            vec![11, 51],
            "{name}"
        );
        assert_eq!(counter(&mut s, "k_auto_noidx"), 51, "{name}");
    }
}

#[test]
fn autonumber_refuses_explicit_value() {
    for (name, mut s) in p3_sessions() {
        for v in [Value::Long(99), Value::Null] {
            refused_with(&mut s, &["k_auto_noidx", "column id", "AutoNumber"], |s| {
                s.insert(
                    "k_auto_noidx",
                    &[("id", v.clone()), ("t", Value::Text("x".into()))],
                )
            });
        }
        // Setting it by update refuses as before.
        let id = s.rows("k_auto_noidx").unwrap()[0].0;
        refused_with(&mut s, &["column id", "AutoNumber"], |s| {
            s.update("k_auto_noidx", &[id], &[("id", Value::Long(50))])
        });
        assert_eq!(counter(&mut s, "k_auto_noidx"), 10, "{name}");
    }
}

/// The id of the row `n` of `k_auto_noidx` raised to `v` by a raw page edit.
fn raise_id(s: &mut WriteSession, n: usize, v: i32) {
    let def = Table::load(s, "k_auto_noidx").unwrap().def;
    let at = def.columns.iter().find(|c| c.name == "id").unwrap();
    assert!(at.is_fixed);
    let (rid, _) = s.rows("k_auto_noidx").unwrap()[n].clone();
    let (mut page, parsed) = data_page(s, rid.page);
    let slot = parsed.slots[usize::from(rid.row)];
    let off = slot.start + 2 + usize::from(at.fixed_offset);
    page[off..off + 4].copy_from_slice(&v.to_le_bytes());
    s.reader.raw_overlay_insert(rid.page, page);
}

#[test]
fn autonumber_refuses_guid_and_random_like() {
    for (name, mut s) in p3_sessions() {
        // A GUID AutoNumber refuses at the table level, whatever the index.
        let t = Table::load(&mut s, "k_guidauto").unwrap();
        let m = refusal(t.refuse_unassignable_auto());
        assert!(
            m.contains("k_guidauto") && m.contains("column id") && m.contains("GUID"),
            "{name}: {m}"
        );
        refused_with(&mut s, &["k_guidauto"], |s| {
            s.insert("k_guidauto", &[("v", Value::Long(1))])
        });

        // A Random-like table: a column maximum above the counter.
        raise_id(&mut s, 3, 2_000_000_000);
        assert_eq!(counter(&mut s, "k_auto_noidx"), 10, "{name}");
        refused_with(&mut s, &["k_auto_noidx", "below", "2000000000"], |s| {
            ins(s, "x")
        });

        // k_random stores nothing that marks it, and Access numbered it like an
        // incremental AutoNumber, so it inserts.
        s.insert("k_random", &[("v", Value::Long(60))]).unwrap();
        assert_eq!(counter(&mut s, "k_random"), 6, "{name}");
        let rows = s.rows("k_random").unwrap();
        assert_eq!(rows.last().unwrap().1[0], Value::Long(6), "{name}");
        save(&mut s);
    }
}

#[test]
fn autonumber_refuses_unassignable_shapes() {
    let auto = |name: &str, ty: ColumnType, num: u16, flag: u8| {
        let mut c = col(name, ty, num, true, 4, 4);
        c.flags |= flag;
        c
    };
    // A DefaultValue on the Long AutoNumber.
    let mut t = clean_table();
    t.def
        .columns
        .push(auto("id", ColumnType::Long, 2, column_flags::AUTO_LONG));
    t.refuse_table(Op::Insert).unwrap();
    let with = with_col_prop(t, "id", "DefaultValue", Value::Text("GenUniqueID()".into()));
    let m = refusal(with.refuse_table(Op::Insert));
    assert!(with.refuse_table(Op::Delete).is_ok());
    assert!(m.contains("column id") && m.contains("DefaultValue"), "{m}");
    // A second AutoNumber.
    let mut t = clean_table();
    t.def
        .columns
        .push(auto("a", ColumnType::Long, 2, column_flags::AUTO_LONG));
    t.def
        .columns
        .push(auto("b", ColumnType::Long, 3, column_flags::AUTO_LONG));
    let m = refusal(t.refuse_table(Op::Insert));
    assert!(m.contains("2 AutoNumber") && m.contains("a, b"), "{m}");
    // A GUID AutoNumber, by flag.
    let mut t = clean_table();
    t.def
        .columns
        .push(auto("g", ColumnType::Guid, 2, column_flags::AUTO_UUID));
    let m = refusal(t.refuse_table(Op::Insert));
    assert!(m.contains("column g") && m.contains("GUID"), "{m}");
    // A GUID column whose default is GenGUID(), with no flag.
    let mut t = clean_table();
    t.def.columns.push(auto("g", ColumnType::Guid, 2, 0));
    let t = with_col_prop(t, "g", "DefaultValue", Value::Text("GenGUID()".into()));
    let m = refusal(t.refuse_table(Op::Insert));
    assert!(m.contains("column g") && m.contains("GenGUID"), "{m}");
    // A complex AutoNumber (the ID of a hidden table).
    let mut t = clean_table();
    let mut c = auto("files", ColumnType::ComplexType, 2, column_flags::AUTO_LONG);
    c.complex_id = Some(7);
    t.def.columns.push(c);
    let m = refusal(t.refuse_table(Op::Insert));
    assert!(m.contains("column files"), "{m}");
    // The clean Long AutoNumber is allowed.
    let mut t = clean_table();
    t.def
        .columns
        .push(auto("id", ColumnType::Long, 2, column_flags::AUTO_LONG));
    t.refuse_table(Op::Insert).unwrap();
}

#[test]
fn autonumber_fault_restores_counter() {
    for (name, mut s) in p3_sessions() {
        let (first, steps) = fault_everywhere(&mut s, |s| ins(s, "one"));
        // The data page, and the table definition with count and counter.
        assert!(steps >= 2, "{name}: {steps} steps");
        assert_eq!(counter(&mut s, "k_auto_noidx"), 11, "{name}");
        let (second, steps) = fault_everywhere(&mut s, |s| ins(s, "two"));
        assert_eq!((steps, second.page), (2, first.page), "{name}");
        assert_eq!(counter(&mut s, "k_auto_noidx"), 12, "{name}");
        assert_eq!(ids_of(&mut s, "k_auto_noidx")[10..].to_vec(), vec![11, 12]);
        // A delete does not move it, at any step.
        let (n, _) = fault_everywhere(&mut s, |s| s.delete("k_auto_noidx", &[first]));
        assert_eq!(n, 1);
        assert_eq!(counter(&mut s, "k_auto_noidx"), 12, "{name}");
        check_gate(&mut s);
        save(&mut s);
    }
}

#[test]
fn tdef_autonumber_matches_corpus() {
    use crate::catalog::read_catalog;
    use crate::format::{JetVersion, ObjectType};
    fn collect(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                collect(&p, out);
            } else if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("mdb" | "accdb")
            ) {
                out.push(p);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata");
    let mut files = Vec::new();
    if root.is_dir() {
        collect(&root, &mut files);
    }
    let (mut checked, mut equal, mut above) = (0, 0, 0);
    for path in files {
        let Ok(mut reader) = PageReader::open(&path) else {
            continue;
        };
        if reader.header().version == JetVersion::Jet3 {
            continue;
        }
        let Ok(catalog) = read_catalog(&mut reader) else {
            continue;
        };
        for e in catalog
            .iter()
            .filter(|e| e.object_type == ObjectType::Table)
        {
            let Ok(def) = read_table_def(&mut reader, &e.name, e.table_page) else {
                continue;
            };
            let Some(k) = def
                .columns
                .iter()
                .position(|c| c.is_auto_number() && c.col_type == ColumnType::Long)
            else {
                continue;
            };
            let Ok(res) = read_table_rows(&mut reader, &def) else {
                continue;
            };
            if res.skipped_rows != 0 {
                continue;
            }
            let max = res
                .rows
                .iter()
                .filter_map(|r| match r[k] {
                    Value::Long(n) => Some(i64::from(n)),
                    _ => None,
                })
                .max();
            let Some(max) = max else { continue };
            let page = reader.read_page_copy(e.table_page).unwrap();
            let counter = i64::from(counter_of(&page));
            // E8: the counter is the last number assigned. E8c (below the
            // maximum) is in no corpus file.
            assert!(
                counter >= max,
                "{}: {}: counter {counter} below the maximum {max}",
                path.display(),
                e.name
            );
            checked += 1;
            if counter == max {
                equal += 1;
            } else {
                above += 1;
            }
        }
    }
    if checked == 0 {
        eprintln!("skipping: no corpus table with rows and a Long AutoNumber");
        return;
    }
    eprintln!("tdef_autonumber_matches_corpus: {checked} tables, {equal} equal, {above} above");
    assert!(equal > 0, "E8: no table with the counter at the maximum");
}

// -- system tables (X6, E5) --------------------------------------------------

/// Every corpus file that opens as a session.
fn corpus_sessions() -> Vec<(String, WriteSession)> {
    let mut files = Vec::new();
    corpus(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    if files.is_empty() {
        eprintln!("skipping: no corpus files");
    }
    files
        .into_iter()
        .filter_map(|p| {
            let bytes = std::fs::read(&p).ok()?;
            let s = WriteSession::from_bytes(bytes).ok()?;
            Some((p.display().to_string(), s))
        })
        .collect()
}

/// The marker of E5 stands on its own: every catalog table with the SYSTEM
/// flag or an `MSys` name is marked, and no other is.
#[test]
fn system_table_marker_census() {
    let (mut flag_only, mut name_only, mut both, mut user, mut unloadable) = (0, 0, 0, 0, 0);
    for (path, mut s) in corpus_sessions() {
        let catalog = read_catalog(&mut s.reader).unwrap();
        for e in catalog
            .iter()
            .filter(|e| e.object_type == crate::format::ObjectType::Table)
        {
            let by_flag = e.is_system();
            let by_name = e.name.to_ascii_lowercase().starts_with("msys");
            let Ok(t) = Table::load(&mut s, &e.name) else {
                unloadable += 1;
                continue;
            };
            assert_eq!(t.is_system, by_flag || by_name, "{path}: {}", e.name);
            match (by_flag, by_name) {
                (true, true) => both += 1,
                (true, false) => flag_only += 1,
                (false, true) => name_only += 1,
                (false, false) => user += 1,
            }
        }
    }
    println!(
        "system_table_marker_census: flag-only {flag_only}, name-only {name_only}, \
         both {both}, user (not marked) {user}, unloadable {unloadable}"
    );
    if flag_only + name_only + both + user > 0 {
        assert!(user > 0, "no user table in the corpus to test the negative");
        assert!(name_only > 0, "F13: no MSys table without the flag");
    }
}

/// The system tables X6 names, by case-insensitive name; the first of
/// `PER_NAME` corpus files that hold each one is used.
const SYSTEM_TABLES: [&str; 8] = [
    "MSysACEs",
    "MSysComplexColumns",
    "MSysNavPaneGroups",
    "MSysNavPaneGroupCategories",
    "MSysNameMap",
    "MSysObjects",
    "MSysAccessStorage",
    "MSysRelationships",
];
const PER_NAME: usize = 3;

/// P3b T6: the system tables with Text keys (MSysObjects, MSysAccessStorage)
/// are keyable now (their keys encode), so only the system-table guard still
/// refuses an insert, a delete and a key update on them. Counts the tables
/// whose `keyable` passes: for them the guard is the only refusal.
#[test]
fn system_tables_stay_refused_with_text_keys() {
    let mut sessions: Vec<(String, WriteSession)> = fixture_sessions()
        .into_iter()
        .map(|(n, s)| (n.to_string(), s))
        .collect();
    for name in ["p3b-jet4.mdb", "p3b-ace12.accdb", "p3b-ace14.accdb"] {
        if let Some(b) = fixture(name) {
            sessions.push((name.to_string(), WriteSession::from_bytes(b).unwrap()));
        }
    }
    sessions.extend(corpus_sessions());
    let (mut keyable_text, mut tables) = (0, 0);
    for (path, mut s) in sessions {
        for name in ["MSysObjects", "MSysAccessStorage"] {
            let Ok(t) = Table::load(&mut s, name) else {
                continue;
            };
            assert!(t.is_system, "{path}: {name}");
            let has_text = t.raw.real_idxs.iter().any(|i| {
                i.cols.iter().any(|&(n, _)| {
                    t.def
                        .columns
                        .iter()
                        .any(|c| c.col_num == n && c.col_type == ColumnType::Text)
                })
            });
            // A table another rule refuses first proves nothing about the guard.
            if !has_text
                || t.refuse_table(Op::Insert).is_err()
                || t.refuse_table(Op::Delete).is_err()
            {
                continue;
            }
            tables += 1;
            // Whether the Text keys alone would have let the table through.
            if s.keyable(&t.name, &t.def, &t.raw).is_ok() {
                keyable_text += 1;
            }
            let words = ["system table", "DDL"];
            refused_with(&mut s, &words, |s| s.insert(name, &[]));
            let rows = s.rows(name).unwrap();
            let Some(first) = rows.first() else { continue };
            let id = first.0;
            refused_with(&mut s, &words, |s| s.delete(name, &[id]));
            // Every Text column of an index, set to its own value.
            for idx in &t.raw.real_idxs {
                for &(n, _) in &idx.cols {
                    let Some(at) = t.def.columns.iter().position(|c| c.col_num == n) else {
                        continue;
                    };
                    if t.def.columns[at].col_type != ColumnType::Text {
                        continue;
                    }
                    let col = t.def.columns[at].name.clone();
                    let v = first.1[at].clone();
                    refused_with(&mut s, &words, |s| {
                        s.update(name, &[id], &[(col.as_str(), v)])
                    });
                }
            }
        }
    }
    println!("{tables} system tables with a Text index, {keyable_text} keyable but for the guard");
    if tables > 0 {
        assert!(
            keyable_text > 0,
            "no system table with Text keys is keyable"
        );
    }
}

/// P3b T6: a Text index of a sort order other than 1033/0/v0|v1 (1041, an
/// unknown variant or version) and an index on a Memo column still refuse.
/// Real tables of the corpus with a Memo index (testIndexCodes* Table11) are
/// refused for insert and delete. No writable file has a Text index of
/// another sort order on a user table (the 1041 indexes of vbaJapanese* are on
/// system tables, which the guard refuses anyway; the p2/p3/p3b fixtures are
/// 1033), so the sort-order twin alters the raw descriptor of p2_textkey and
/// calls `keyable`.
#[test]
fn refuses_memo_and_unknown_sort_order_keys() {
    // (1) The altered descriptor: every key column refuses, naming the index.
    for (name, mut s) in fixture_sessions() {
        let t = Table::load(&mut s, "p2_textkey").unwrap();
        s.keyable("p2_textkey", &t.def, &t.raw).unwrap();
        for (sort, why) in [
            ([0x11, 0x04, 0, 0], "sort order 1041/0/v0"),
            ([0x09, 0x04, 1, 0], "sort order 1033/1/v0"),
            ([0x09, 0x04, 0, 2], "sort order 1033/0/v2"),
            ([0, 0, 0, 0], "sort order 0/0/v0"),
        ] {
            let mut raw = t.raw.clone();
            let n = t.raw.real_idxs[0].cols[0].0;
            raw.columns
                .iter_mut()
                .find(|c| c.col_num == n)
                .unwrap()
                .sort = sort;
            let m = s.keyable("p2_textkey", &t.def, &raw).unwrap_err();
            assert!(
                m.contains("index") && m.contains(why) && m.contains("code"),
                "{name}: {m}"
            );
        }
        // A Memo column in the index.
        let mut def = t.def.clone();
        let n = t.raw.real_idxs[0].cols[0].0;
        def.columns
            .iter_mut()
            .find(|c| c.col_num == n)
            .unwrap()
            .col_type = ColumnType::Memo;
        let m = s.keyable("p2_textkey", &def, &t.raw).unwrap_err();
        assert!(m.contains("index") && m.contains("Memo"), "{name}: {m}");
    }
    // (2) Real tables of the corpus.
    let mut seen = Vec::new();
    for (path, mut s) in corpus_sessions() {
        let catalog = read_catalog(&mut s.reader).unwrap();
        for e in catalog
            .iter()
            .filter(|e| e.object_type == crate::format::ObjectType::Table)
        {
            let Ok(t) = Table::load(&mut s, &e.name) else {
                continue;
            };
            if t.is_system || t.refuse_table(Op::Insert).is_err() {
                continue;
            }
            let unkeyed = t.raw.real_idxs.iter().find_map(|idx| {
                idx.cols.iter().find_map(|&(n, order)| {
                    let col = t.def.columns.iter().find(|c| c.col_num == n).unwrap();
                    keys::raw_column(&t.raw, n)
                        .and_then(|r| keys::key_column(col, r, t.def.text_encoding, order))
                        .err()
                })
            });
            let Some(why) = unkeyed else {
                continue;
            };
            seen.push(format!("{path}: {}: {why}", e.name));
            let name = e.name.clone();
            let words = [name.as_str(), "index"];
            refused_with(&mut s, &words, |s| s.insert(&name, &[]));
            let rows = s.rows(&name).unwrap();
            if let Some(first) = rows.first() {
                let id = first.0;
                refused_with(&mut s, &words, |s| s.delete(&name, &[id]));
            }
        }
    }
    println!("tables with an unkeyable index: {seen:#?}");
    if !seen.is_empty() {
        assert!(
            seen.iter().any(|m| m.ends_with("Memo column")),
            "no table with a Memo index: {seen:#?}"
        );
    }
}

#[test]
fn refuses_system_table_insert_delete_key_update() {
    let mut used = vec![0usize; SYSTEM_TABLES.len()];
    let mut hits = vec![0usize; SYSTEM_TABLES.len()];
    let mut key_updates = 0;
    for (path, mut s) in corpus_sessions() {
        let catalog = read_catalog(&mut s.reader).unwrap();
        for (i, want) in SYSTEM_TABLES.iter().enumerate() {
            let Some(e) = catalog.iter().find(|e| {
                e.name.eq_ignore_ascii_case(want)
                    && e.object_type == crate::format::ObjectType::Table
            }) else {
                continue;
            };
            if used[i] >= PER_NAME {
                continue;
            }
            let name = e.name.clone();
            let Ok(t) = Table::load(&mut s, &name) else {
                continue;
            };
            assert!(t.is_system, "{path}: {name}");
            // The table must be open to the other refusals, or the call
            // would never reach the guard (and prove nothing about it).
            if t.refuse_table(Op::Insert).is_err() || t.refuse_table(Op::Delete).is_err() {
                eprintln!("{path}: {name}: refused before the guard, not used");
                continue;
            }
            used[i] += 1;
            let words = ["system table", "DDL"];
            refused_with(&mut s, &words, |s| s.insert(&name, &[]));
            let id = s
                .rows(&name)
                .unwrap()
                .first()
                .map_or(RowId { page: 0, row: 0 }, |r| r.0);
            refused_with(&mut s, &words, |s| s.delete(&name, &[id]));
            // A key update: some indexed column the update planning accepts.
            let rows = s.rows(&name).unwrap();
            let mut hit = false;
            for idx in &t.raw.real_idxs {
                for &(n, _) in &idx.cols {
                    let Some(at) = t.def.columns.iter().position(|c| c.col_num == n) else {
                        continue;
                    };
                    let v = rows.first().map_or(Value::Null, |r| r.1[at].clone());
                    let col = t.def.columns[at].name.clone();
                    let before = state(&mut s);
                    let r = s.update(&name, &[id], &[(col.as_str(), v)]);
                    assert!(state(&mut s) == before, "{path}: {name}.{col} changed");
                    let m = refusal(r);
                    hit |= m.contains("system table");
                    // A refusal by an earlier rule is a refusal too, but it
                    // proves nothing about the guard: only AutoNumber is one.
                    assert!(
                        m.contains("system table") || m.contains("AutoNumber"),
                        "{path}: {name}.{col}: {m}"
                    );
                }
            }
            if t.raw.real_idxs.is_empty() {
                eprintln!("{path}: {name}: no index, no key update");
            } else {
                if hit {
                    key_updates += 1;
                    hits[i] += 1;
                } else {
                    eprintln!("{path}: {name}: every index column is an AutoNumber");
                }
            }
        }
    }
    println!(
        "system tables used per name: {:?}",
        SYSTEM_TABLES.iter().zip(&used).collect::<Vec<_>>()
    );
    println!("{key_updates} tables with a key update refused");
    println!("key updates that reached the guard, per name: {hits:?}");
    if used.iter().sum::<usize>() > 0 {
        for name in ["MSysObjects", "MSysACEs", "MSysRelationships"] {
            let i = SYSTEM_TABLES.iter().position(|n| *n == name).unwrap();
            assert!(
                used[i] > 0 && hits[i] > 0,
                "{name}: {} used, {} hits",
                used[i],
                hits[i]
            );
        }
    }
}

#[test]
fn system_table_non_key_update_still_allowed() {
    let Some(mut s) = corpus_session("V2010/testV2010.accdb") else {
        return;
    };
    let t = Table::load(&mut s, "MSysAccessStorage").unwrap();
    assert!(t.is_system);
    let lv = t.def.columns.iter().find(|c| c.name == "Lv").unwrap();
    assert!(t
        .raw
        .real_idxs
        .iter()
        .all(|i| i.cols.iter().all(|&(n, _)| n != lv.col_num)));
    let id = s.rows("MSysAccessStorage").unwrap()[0].0;
    update_one(
        &mut s,
        "MSysAccessStorage",
        &[id],
        "Lv",
        Value::Binary(vec![7; 8]),
    );
    check_gate(&mut s);
    let out = save(&mut s);
    let mut again = WriteSession::from_bytes(out).unwrap();
    assert_eq!(
        again.rows("MSysAccessStorage").unwrap(),
        s.rows("MSysAccessStorage").unwrap()
    );
}
