//! Teeth for insert, delete, `rows` and the refusal guards: each test ends
//! in a save that passes fsck and the gate, and a failed call is checked to
//! leave the session byte-identical.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::Path;

use super::super::edit::{Op, RowId, Table};
use super::super::pages::{parse_data_page, DataPage, Pages, FLAG_DELETED, FLAG_STUB, FLAG_TARGET};
use super::super::rows::Encoded;
use super::super::tdef_raw::{self, RawTdef};
use super::super::{umap, WriteError};
use super::tests::corpus;
use super::tests_alloc::{check_gate, fault_everywhere, state};
use super::tests_fixtures::{fixture, FIXTURES};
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

/// The fixture with the types of its columns `cGuid` and `cBin` swapped to the
/// ones that fit their flags. Access wrote the GUID as a variable-length
/// column and the 16-byte Binary as a fixed one, so the insert guard on
/// "type and `is_fixed` disagree" refuses the table as it is. As patched,
/// `cGuid` is a variable Binary and `cBin` a fixed GUID, and every row still
/// decodes: the seed bytes are the same.
fn typed_fixture(name: &str) -> Option<WriteSession> {
    let mut bytes = fixture(name)?;
    let page = tdef_page_of(&bytes, "p2_types") as usize * 4096;
    let (mut guid, mut bin) = (false, false);
    for i in 0..15 {
        let at = page + 63 + 25 * i;
        let col_num = u16::from_le_bytes([bytes[at + 5], bytes[at + 6]]);
        match (col_num, bytes[at]) {
            (8, 0x0F) => (bytes[at], guid) = (0x09, true),
            (12, 0x09) => (bytes[at], bin) = (0x0F, true),
            _ => {}
        }
    }
    assert!(guid && bin, "{name}: the columns are not as expected");
    Some(WriteSession::from_bytes(bytes).unwrap())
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

/// The columns of p2_types in order, each with a value of its type.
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
        ("cGuid", Value::Binary((1..=16).collect())),
        ("cDec", Value::Numeric("-12345678901234.5678".into())),
        ("cText", Value::Text("héllo ✓ wörld".into())),
        ("cMemo", Value::Text(memo)),
        (
            "cBin",
            Value::Guid("{6F9619FF-8B86-D011-B42D-00C04FC964FF}".into()),
        ),
        ("cOle", Value::Binary(ole)),
        ("tag", Value::Text("typed".into())),
    ]
}

#[test]
fn insert_every_allowlisted_type_roundtrips() {
    for (name, _) in FIXTURES {
        let Some(mut s) = typed_fixture(name) else {
            continue;
        };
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
            let want: Vec<Value> = values.into_iter().map(|(_, v)| v).collect();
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

// -- faults ------------------------------------------------------------------

#[test]
fn ops_fault_at_every_write_step_restore_state() {
    for (name, _) in FIXTURES {
        let Some(mut s) = typed_fixture(name) else {
            continue;
        };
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
        check_gate(&mut s);
        save(&mut s);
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

#[test]
fn refuses_index() {
    for (name, mut s) in fixture_sessions() {
        let rows = s.rows("p2_keyed").unwrap().len();
        let ids: Vec<RowId> = s
            .rows("p2_keyed")
            .unwrap()
            .into_iter()
            .map(|r| r.0)
            .collect();
        refused_with(&mut s, &["p2_keyed", "index"], |s| {
            s.insert("p2_keyed", &[("id", Value::Long(1000))])
        });
        refused_with(&mut s, &["p2_keyed", "index"], |s| {
            s.delete("p2_keyed", &ids[..1])
        });
        assert_eq!(s.rows("p2_keyed").unwrap().len(), rows, "{name}");
        save(&mut s);
    }
    // Each section alone refuses: a logical index with no real one, and a real
    // index (such as the one of a foreign key) with no logical one.
    let mut t = clean_table();
    t.raw.logical.push(tdef_raw::RawLogicalIdx {
        name_index: 0,
        real: 0,
        index_type: 1,
    });
    both_ops_refuse(&t, &["index"]);
    let mut t = clean_table();
    t.raw.real_idxs.push(tdef_raw::RawRealIdx {
        cols: vec![(0, 0)],
        usage_map: 0,
        root: 0,
        flags: 0,
    });
    both_ops_refuse(&t, &["index"]);
    let mut t = clean_table();
    t.raw.num_real_idxs = 1;
    both_ops_refuse(&t, &["index"]);
}

#[test]
fn refuses_enforced_relationship_table() {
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
                for op in [Op::Insert, Op::Delete] {
                    let m = refusal(t.refuse_table(op));
                    assert!(m.contains("index"), "{}: {table}: {m}", path.display());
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
        // Another table of the same file is not held back by it.
        s.insert("p2_types", &typed_row("m".into(), vec![1]))
            .unwrap_or_else(|e| {
                assert!(e.to_string().contains("cGuid"), "{name}: {e}");
                RowId { page: 0, row: 0 }
            });
        save(&mut s);
    }
    let mut t = clean_table();
    t.inherited.push("PageLeak: page 9".into());
    both_ops_refuse(&t, &["PageLeak"]);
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
    both_ops_refuse(&t, &["data macros"]);
    // A corpus table that carries LvExtra is refused, for that or its index.
    let Some(mut s) = corpus_session("V2010/macroTestV2010.accdb") else {
        return;
    };
    let catalog = read_catalog(&mut s.reader).unwrap();
    let entry = find_table(&catalog, "tblItems").unwrap();
    assert!(entry.lv_extra.is_some());
    let t = Table::load(&mut s, "tblItems").unwrap();
    assert!(t.has_data_macros);
    for op in [Op::Insert, Op::Delete] {
        refusal(t.refuse_table(op));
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
    both_ops_refuse(&t, &["ValidationRule"]);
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
    both_ops_refuse(&t, &["LvProp", "cannot be read"]);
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
        both_ops_refuse(&t, &[name, "replicat"]);
    }
}

#[test]
fn refuses_autonumber() {
    // A real table: MSysNameMap carries an AutoNumber Id.
    if let Some(mut s) = corpus_session("V2000/indexTestV2000.mdb") {
        let t = Table::load(&mut s, "MSysNameMap").unwrap();
        only_insert_refuses(&t, &["MSysNameMap", "column Id", "AutoNumber"]);
        save(&mut s);
    }
    let mut t = clean_table();
    let mut c = col("id", ColumnType::Long, 2, true, 4, 4);
    c.flags |= column_flags::AUTO_LONG;
    t.def.columns.push(c);
    only_insert_refuses(&t, &["column id", "AutoNumber"]);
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
    // Access wrote the GUID of p2_types as a variable column and the 16-byte
    // Binary as a fixed one.
    for (name, mut s) in fixture_sessions() {
        refused_with(&mut s, &["p2_types", "cGuid", "stored as variable"], |s| {
            s.insert("p2_types", &typed_row("m".into(), vec![1]))
        });
        // A delete does not look at the layout of the columns.
        let id = s.rows("p2_types").unwrap()[2].0;
        assert_eq!(s.delete("p2_types", &[id]).unwrap(), 1, "{name}");
        check_gate(&mut s);
        save(&mut s);
    }
    let mut t = clean_table();
    t.def
        .columns
        .push(col("fx", ColumnType::Text, 2, true, 4, 10));
    only_insert_refuses(&t, &["column fx", "fixed"]);
    let mut t = clean_table();
    t.def
        .columns
        .push(col("vn", ColumnType::Long, 2, false, 1, 4));
    only_insert_refuses(&t, &["column vn", "variable"]);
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
    if let Some(mut s) = typed_fixture("p2-jet4.mdb") {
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
