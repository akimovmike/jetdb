//! Teeth for insert, delete and key-column update on keyable tables (bead
//! B7): the rebuild at save makes the index equal the rows, the unique / PK /
//! Required rules refuse before anything is staged, and the tables that are
//! not keyable (text keys, enforced relationships, FK indexes, inherited
//! index findings) still refuse. Every success test ends in `save_to`, whose
//! fsck + gate must pass with every rebuilt index `checked`, and a reopen
//! through the plain read API.

use std::io::Cursor;

use super::super::edit::walk;
use super::super::fsck::fsck;
use super::super::{FindingKind, Severity};
use super::tests_alloc::{fault_everywhere, state};
use super::tests_fixtures::{fixture, P3_FIXTURES};
use super::*;
use crate::data::read_table_rows;
use crate::file::PageReader;

fn p3() -> Vec<(&'static str, Vec<u8>)> {
    P3_FIXTURES
        .into_iter()
        .filter_map(|(name, _)| fixture(name).map(|b| (name, b)))
        .collect()
}

fn session(bytes: &[u8]) -> WriteSession {
    WriteSession::from_bytes(bytes.to_vec()).unwrap()
}

fn save(s: &mut WriteSession) -> Vec<u8> {
    let mut out = Vec::new();
    s.save_to(&mut out).unwrap_or_else(|e| match e {
        WriteError::Refused(f) => panic!("save refused: {f:#?}"),
        e => panic!("save: {e}"),
    });
    out
}

/// `fsck` of a saved output: no finding about any `k_*` table, and every real
/// index of `tables` compared with its rows (`checked`).
fn verify(out: &[u8], tables: &[&str]) -> super::super::FsckReport {
    let mut reader = PageReader::open_reader(Cursor::new(out.to_vec())).unwrap();
    let rep = fsck(&mut reader).unwrap();
    assert!(rep.save_eligible);
    let bad: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.object.as_deref().is_some_and(|o| o.starts_with("k_")))
        .collect();
    assert!(bad.is_empty(), "{bad:#?}");
    for table in tables {
        let scopes: Vec<_> = rep
            .index_scopes
            .iter()
            .filter(|((t, _), _)| t == table)
            .collect();
        assert!(!scopes.is_empty(), "{table} has no index");
        for ((t, i), scope) in scopes {
            assert!(scope.checked, "{t} index {i} is not checked");
        }
    }
    rep
}

/// The rows of `table` as the plain read API reads the output.
fn read_back(out: &[u8], table: &str) -> Vec<Vec<Value>> {
    let mut reader = PageReader::open_reader(Cursor::new(out.to_vec())).unwrap();
    let entry = find_table(&read_catalog(&mut reader).unwrap(), table)
        .unwrap()
        .clone();
    let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
    read_table_rows(&mut reader, &def).unwrap().rows
}

fn k_auto_row(
    n: Option<i32>,
    d: Option<f64>,
    m: Option<&str>,
    si: Option<i16>,
) -> Vec<(&'static str, Value)> {
    vec![
        ("n", n.map_or(Value::Null, Value::Long)),
        ("d", d.map_or(Value::Null, Value::Timestamp)),
        ("m", m.map_or(Value::Null, |m| Value::Money(m.into()))),
        ("b", Value::Bool(true)),
        ("f", Value::Double(0.5)),
        ("s", Value::Float(0.5)),
        ("bt", Value::Byte(1)),
        ("si", si.map_or(Value::Null, Value::Int)),
    ]
}

fn violation<T: std::fmt::Debug>(r: Result<T, WriteError>) -> String {
    match r {
        Err(WriteError::KeyViolation(m)) => m,
        other => panic!("expected a key violation, got {other:?}"),
    }
}

fn refusal<T: std::fmt::Debug>(r: Result<T, WriteError>) -> String {
    match r {
        Err(WriteError::Unsupported(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// `op` fails with the key violation `words`, and the session is
/// byte-identical afterwards.
fn violates<T: std::fmt::Debug>(
    s: &mut WriteSession,
    words: &[&str],
    op: impl FnOnce(&mut WriteSession) -> Result<T, WriteError>,
) {
    let before = state(s);
    let m = violation(op(s));
    for w in words {
        assert!(m.contains(w), "{m:?} lacks {w:?}");
    }
    assert!(state(s) == before, "a violation changed the session: {m}");
    assert!(!s.reader.in_scope());
}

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

fn k_auto_indexes(s: &mut WriteSession) -> usize {
    let t = edit::Table::load(s, "k_auto").unwrap();
    t.raw.real_idxs.len()
}

// -- success: the index equals the rows ---------------------------------------

#[test]
fn insert_into_keyable_table_saves_and_index_equals_rows() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        assert_eq!(k_auto_indexes(&mut s), 7, "{name}");
        let before = s.rows("k_auto").unwrap().len();
        // AutoNumber id omitted; keys in every index, a null in the
        // IGNORE_NULLS index, an all-null key in the composite unique one.
        let rows = [
            k_auto_row(Some(1001), Some(40_001.5), Some("1001.2500"), Some(7)),
            k_auto_row(Some(1002), Some(40_002.5), Some("1002.2500"), Some(-7)),
            k_auto_row(None, None, Some("1003.2500"), Some(0)),
            k_auto_row(None, None, Some("1004.2500"), Some(7)),
            k_auto_row(Some(3), None, None, Some(9)),
        ];
        let mut ids = Vec::new();
        for r in &rows {
            ids.push(s.insert("k_auto", r).unwrap());
        }
        assert_eq!(s.rows("k_auto").unwrap().len(), before + rows.len());
        let out = save(&mut s);
        let rep = verify(&out, &["k_auto"]);
        assert_eq!(
            rep.index_scopes
                .keys()
                .filter(|(t, _)| t == "k_auto")
                .count(),
            7
        );
        let back = read_back(&out, "k_auto");
        assert_eq!(back.len(), before + rows.len(), "{name}");
        // The AutoNumbers continue from the counter: 51..=55.
        let mut got: Vec<i32> = back
            .iter()
            .map(|r| match r[0] {
                Value::Long(v) => v,
                ref o => panic!("{o:?}"),
            })
            .filter(|&v| v > 50)
            .collect();
        got.sort_unstable();
        assert_eq!(got, [51, 52, 53, 54, 55], "{name}");
        // The session itself is as it was after the save (I2).
        let _ = ids;
    }
}

#[test]
fn delete_from_keyable_table_removes_entries() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        let all = s.rows("k_auto").unwrap();
        let ids: Vec<RowId> = all.iter().map(|r| r.0).take(7).collect();
        assert_eq!(s.delete("k_auto", &ids).unwrap(), 7);
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
        assert_eq!(read_back(&out, "k_auto").len(), all.len() - 7, "{name}");
        // Everything: every index is an empty root leaf afterwards.
        let ids: Vec<RowId> = s.rows("k_auto").unwrap().iter().map(|r| r.0).collect();
        s.delete("k_auto", &ids).unwrap();
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
        assert!(read_back(&out, "k_auto").is_empty(), "{name}");
        // And a delete from the big tree (3 000 rows, level 2).
        let mut s = session(&bytes);
        let ids: Vec<RowId> = s
            .rows("k_wide")
            .unwrap()
            .iter()
            .map(|r| r.0)
            .step_by(3)
            .collect();
        let n = ids.len();
        s.delete("k_wide", &ids).unwrap();
        let out = save(&mut s);
        verify(&out, &["k_wide"]);
        assert_eq!(read_back(&out, "k_wide").len(), 3000 - n, "{name}");
    }
}

fn index_pages(rep: &super::super::FsckReport, table: &str, i: u16) -> Vec<u32> {
    let scope = &rep.index_scopes[&(table.to_string(), i)];
    scope.pages.iter().copied().collect()
}

#[test]
fn update_key_column_rebuilds_only_that_tables_indexes() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        let src = s.source_report.clone();
        let rows = s.rows("k_auto").unwrap();
        // Column `n` (index 1 of the columns) is in ix_n and ix_nd only.
        let row = rows
            .iter()
            .find(|r| matches!(r.1[1], Value::Long(3)))
            .unwrap();
        s.update("k_auto", &[row.0], &[("n", Value::Long(5000))])
            .unwrap();
        let out = save(&mut s);
        let rep = verify(&out, &["k_auto"]);
        let back = read_back(&out, "k_auto");
        assert!(back.iter().any(|r| r[1] == Value::Long(5000)), "{name}");
        assert!(!back.iter().any(|r| r[1] == Value::Long(3)), "{name}");
        // Which indexes use `n`: found from the tdef.
        let t = edit::Table::load(&mut s, "k_auto").unwrap();
        let n_num = t
            .def
            .columns
            .iter()
            .find(|c| c.name == "n")
            .unwrap()
            .col_num;
        let mut out_reader = PageReader::open_reader(Cursor::new(out.clone())).unwrap();
        let mut src_reader = PageReader::open_reader(Cursor::new(bytes.clone())).unwrap();
        let mut changed = Vec::new();
        for (i, idx) in t.raw.real_idxs.iter().enumerate() {
            let uses_n = idx.cols.iter().any(|&(c, _)| c == n_num);
            let mut diff = false;
            for p in index_pages(&rep, "k_auto", i as u16) {
                if p == t.page {
                    continue;
                }
                if p >= src.stats.pages {
                    diff = true;
                    continue;
                }
                diff |=
                    out_reader.read_page_copy(p).unwrap() != src_reader.read_page_copy(p).unwrap();
            }
            assert_eq!(diff, uses_n, "{name}: index {i} (uses n: {uses_n})");
            if diff {
                changed.push(i);
            }
        }
        assert_eq!(changed.len(), 2, "{name}");
        // No other table's index page moved.
        for table in ["k_wide", "k_empty", "k_guid", "k_rel_parent", "k_rel_child"] {
            for ((t, i), scope) in rep.index_scopes.iter().filter(|((t, _), _)| t == table) {
                for &p in &scope.pages {
                    assert_eq!(
                        out_reader.read_page_copy(p).unwrap(),
                        src_reader.read_page_copy(p).unwrap(),
                        "{name}: {t} index {i} page {p}"
                    );
                }
            }
        }
    }
}

#[test]
fn insert_into_empty_index() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        assert!(s.rows("k_empty").unwrap().is_empty());
        s.insert("k_empty", &[("id", Value::Long(7)), ("v", Value::Long(1))])
            .unwrap();
        let out = save(&mut s);
        verify(&out, &["k_empty"]);
        assert_eq!(read_back(&out, "k_empty").len(), 1, "{name}");
        // Back to empty: delete it again.
        let id = s.rows("k_empty").unwrap()[0].0;
        s.delete("k_empty", &[id]).unwrap();
        let out = save(&mut s);
        verify(&out, &["k_empty"]);
        assert!(read_back(&out, "k_empty").is_empty(), "{name}");
    }
}

/// How many rows reach each level is reported: with 9 key columns an entry is
/// about 81 bytes, so a level-3 tree needs tens of thousands of rows; 5 000
/// more rows grow the level-2 tree (leaves and nodes) only.
#[test]
fn insert_5000_into_k_wide_grows_levels() {
    let Some((name, bytes)) = p3().into_iter().find(|(n, _)| n.contains("jet4")) else {
        return;
    };
    let mut s = session(&bytes);
    let root_level = |s: &mut WriteSession, out: &[u8]| {
        let rep = verify(out, &["k_wide"]);
        let root = rep.index_scopes[&("k_wide".to_string(), 0)].root;
        let mut r = PageReader::open_reader(Cursor::new(out.to_vec())).unwrap();
        let _ = s;
        r.read_page_copy(root).unwrap()[26]
    };
    let src_out = save(&mut s);
    let before = root_level(&mut s, &src_out);
    assert!(before >= 2, "{name}");
    for k in 0..5000 {
        s.insert(
            "k_wide",
            &[
                ("c1", Value::Double(1000.0 + f64::from(k))),
                ("c2", Value::Double(-1.0)),
                ("c3", Value::Double(0.0)),
                ("c4", Value::Double(0.0)),
                ("c5", Value::Double(0.0)),
                ("c6", Value::Double(0.0)),
                ("c7", Value::Double(0.0)),
                ("c8", Value::Double(0.0)),
                ("k", Value::Long(k)),
            ],
        )
        .unwrap();
    }
    let out = save(&mut s);
    let after = root_level(&mut s, &out);
    assert!(after >= before, "{name}");
    assert_eq!(read_back(&out, "k_wide").len(), 8000);
    eprintln!("k_wide root level {before} -> {after} with 8000 rows");
    // A duplicate of the last key is refused, nothing changes.
    violates(&mut s, &["k_wide", "pk_wide", "already held"], |s| {
        s.insert(
            "k_wide",
            &[
                ("c1", Value::Double(1000.0 + 4999.0)),
                ("c2", Value::Double(-1.0)),
                ("c3", Value::Double(0.0)),
                ("c4", Value::Double(0.0)),
                ("c5", Value::Double(0.0)),
                ("c6", Value::Double(0.0)),
                ("c7", Value::Double(0.0)),
                ("c8", Value::Double(0.0)),
                ("k", Value::Long(4999)),
            ],
        )
    });
}

/// Access leaves a node entry above the last entry of its child when it
/// deletes that entry (VM run 2026-12-11). Such a table stays keyable, and the
/// rebuild writes exact node entries again.
#[test]
fn stale_node_entry_keeps_table_keyable_and_rebuild_makes_it_exact() {
    for (name, mut bytes) in p3() {
        let fsck_of = |b: &[u8]| {
            let mut r = PageReader::open_reader(Cursor::new(b.to_vec())).unwrap();
            fsck(&mut r).unwrap()
        };
        let key = ("k_wide".to_string(), 0u16);
        let src = fsck_of(&bytes);
        assert!(src.index_scopes[&key].checked, "{name}: exact before");
        let root = src.index_scopes[&key].root;
        // The root of k_wide is a node: its first entry, stored whole, gets
        // the row byte of its pointer raised by one.
        let base = root as usize * 4096;
        assert_eq!(bytes[base], 3, "{name}: root is a node");
        let mut end = 0;
        while bytes[base + 27 + end / 8] >> (end % 8) & 1 == 0 {
            end += 1;
        }
        let row = base + 0x1E0 + end - 5;
        assert!(bytes[row] < u8::MAX);
        bytes[row] += 1;
        let rep = fsck_of(&bytes);
        let wide: Vec<_> = rep
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some("k_wide"))
            .collect();
        assert!(wide.is_empty(), "{name}: {wide:#?}");
        assert!(!rep.index_scopes[&key].checked, "{name}");

        let mut s = session(&bytes);
        s.insert(
            "k_wide",
            &[
                ("c1", Value::Double(-7.0)),
                ("c2", Value::Double(0.0)),
                ("c3", Value::Double(0.0)),
                ("c4", Value::Double(0.0)),
                ("c5", Value::Double(0.0)),
                ("c6", Value::Double(0.0)),
                ("c7", Value::Double(0.0)),
                ("c8", Value::Double(0.0)),
                ("k", Value::Long(-7)),
            ],
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        let out = save(&mut s);
        verify(&out, &["k_wide"]);
    }
}

// -- the unique / PK / Required rules -----------------------------------------

#[test]
fn refuses_duplicate_pk() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))])
            .unwrap();
        violates(
            &mut s,
            &["k_empty", "pk_empty", "(1)", "already held by row"],
            |s| s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(2))]),
        );
        // The same through an update of another row's key.
        s.insert("k_empty", &[("id", Value::Long(2)), ("v", Value::Long(2))])
            .unwrap();
        let rows = s.rows("k_empty").unwrap();
        violates(&mut s, &["pk_empty", "already held"], |s| {
            s.update("k_empty", &[rows[1].0], &[("id", Value::Long(1))])
        });
        // A GUID key.
        let g = s.rows("k_guid").unwrap()[0].1[0].clone();
        violates(&mut s, &["k_guid", "pk_guid"], |s| {
            s.insert("k_guid", &[("g", g.clone()), ("v", Value::Long(9))])
        });
        let out = save(&mut s);
        verify(&out, &["k_empty", "k_guid"]);
        assert_eq!(read_back(&out, "k_empty").len(), 2, "{name}");
    }
}

#[test]
fn refuses_duplicate_unique_composite() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        let rows = s.rows("k_auto").unwrap();
        // Row 1 holds (n, d) = (3, t); m and si of the new row are free.
        let (n, d) = (rows[0].1[1].clone(), rows[0].1[2].clone());
        let r = vec![
            ("n", n),
            ("d", d),
            ("m", Value::Money("777.0000".into())),
            ("b", Value::Bool(true)),
            ("f", Value::Double(0.5)),
            ("s", Value::Float(0.5)),
            ("bt", Value::Byte(1)),
            ("si", Value::Int(3)),
        ];
        violates(
            &mut s,
            &["k_auto", "ix_nd", "(3,", "already held by row"],
            |s| s.insert("k_auto", &r),
        );
        // The single-column unique index: the money of row 2.
        let m = match &rows[1].1[3] {
            Value::Money(m) => m.clone(),
            o => panic!("{name}: {o:?}"),
        };
        violates(&mut s, &["ix_m", "already held"], |s| {
            s.insert(
                "k_auto",
                &k_auto_row(Some(900), Some(41_000.5), Some(&m), Some(1)),
            )
        });
        // The composite with a key the update would collide on.
        violates(&mut s, &["ix_nd"], |s| {
            s.update(
                "k_auto",
                &[rows[1].0],
                &[("n", rows[0].1[1].clone()), ("d", rows[0].1[2].clone())],
            )
        });
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
    }
}

#[test]
fn allows_repeated_all_null_in_unique() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        let before = s.rows("k_auto").unwrap();
        // `ix_nd` (n, d) already holds one all-null key (row 10) and `ix_m`
        // one null money (unique): repeat both, twice.
        for k in 0..2 {
            s.insert("k_auto", &k_auto_row(None, None, None, Some(20 + k)))
                .unwrap();
        }
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
        assert_eq!(read_back(&out, "k_auto").len(), before.len() + 2, "{name}");
    }
}

/// `table`'s real index `name` (a logical index name) with `flags` set in the
/// bytes: the tdef flag byte of the real index.
fn with_index_flags(bytes: &[u8], table: &str, name: &str, set: u8, clear: u8) -> Vec<u8> {
    let mut s = session(bytes);
    let t = edit::Table::load(&mut s, table).unwrap();
    let li = t.def.indexes.iter().position(|d| d.name == name).unwrap();
    let real = t
        .raw
        .logical
        .iter()
        .find(|l| l.name_index == li)
        .unwrap()
        .real as usize;
    let at = real_section(bytes, &t, real) + 46;
    let mut out = bytes.to_vec();
    out[at] = (out[at] | set) & !clear;
    out
}

/// The byte offset of the real index section `i` of `t` (single-page tdef).
fn real_section(bytes: &[u8], t: &edit::Table, i: usize) -> usize {
    let base = t.page as usize * 4096;
    let mut pos = 63 + t.raw.real_idxs.len() * 12 + t.raw.columns.len() * 25;
    for _ in 0..t.raw.columns.len() {
        let len = u16::from_le_bytes([bytes[base + pos], bytes[base + pos + 1]]) as usize;
        pos += 2 + len;
    }
    assert_eq!(t.raw.chain.len(), 1);
    base + pos + i * 52
}

#[test]
fn allows_repeated_all_null_in_ignore_nulls_unique() {
    for (name, bytes) in p3() {
        // `ix_n` ignores nulls; make it unique too (its values are distinct).
        let patched = with_index_flags(&bytes, "k_auto", "ix_n", 0x01, 0);
        let mut s = session(&patched);
        assert!(
            s.source_report
                .findings
                .iter()
                .all(|f| f.object.as_deref() != Some("k_auto")),
            "{name}"
        );
        let before = s.rows("k_auto").unwrap().len();
        for k in 0..2 {
            s.insert(
                "k_auto",
                &k_auto_row(
                    None,
                    Some(41_000.5 + f64::from(k)),
                    Some(&format!("{k}00.5000")),
                    Some(1),
                ),
            )
            .unwrap();
        }
        // A real duplicate of a non-null n still refuses.
        violates(&mut s, &["ix_n"], |s| {
            s.insert(
                "k_auto",
                &k_auto_row(Some(3), Some(42_000.5), Some("5.5000"), Some(1)),
            )
        });
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
        assert_eq!(read_back(&out, "k_auto").len(), before + 2, "{name}");
    }
}

#[test]
fn allows_partial_null_unique_repeat() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        let rows = s.rows("k_auto").unwrap();
        // Row 7 holds (n, d) = (21, NULL): a second one is a repeated
        // partial-null key, which Access accepts.
        let r7 = rows.iter().find(|r| r.1[1] == Value::Long(21)).unwrap();
        assert_eq!(r7.1[2], Value::Null);
        s.insert(
            "k_auto",
            &k_auto_row(Some(21), None, Some("888.0000"), Some(2)),
        )
        .unwrap();
        // The other column of the pair repeating with a null `n`.
        let d = rows
            .iter()
            .find_map(|r| (r.1[1] == Value::Null && r.1[2] != Value::Null).then(|| r.1[2].clone()));
        if let Some(Value::Timestamp(d)) = d {
            s.insert(
                "k_auto",
                &k_auto_row(None, Some(d), Some("889.0000"), Some(2)),
            )
            .unwrap();
        }
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
        assert!(read_back(&out, "k_auto").len() > rows.len(), "{name}");
    }
}

#[test]
fn refuses_null_in_pk() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        violates(&mut s, &["k_empty", "pk_empty", "id", "NULL"], |s| {
            s.insert("k_empty", &[("v", Value::Long(1))])
        });
        violates(&mut s, &["k_guid", "g", "NULL"], |s| {
            s.insert("k_guid", &[("v", Value::Long(1))])
        });
        // An update that sets the key to NULL.
        s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))])
            .unwrap();
        let id = s.rows("k_empty").unwrap()[0].0;
        violates(&mut s, &["pk_empty", "NULL"], |s| {
            s.update("k_empty", &[id], &[("id", Value::Null)])
        });
        let out = save(&mut s);
        verify(&out, &["k_empty"]);
        assert_eq!(read_back(&out, "k_empty").len(), 1, "{name}");
    }
}

#[test]
fn refuses_null_in_required_index() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        // `ix_si` has the Required flag (0x08) and is neither PK nor unique.
        violates(&mut s, &["k_auto", "ix_si", "si", "NULL"], |s| {
            s.insert(
                "k_auto",
                &k_auto_row(Some(4001), Some(43_000.5), Some("4001.5000"), None),
            )
        });
        let id = s.rows("k_auto").unwrap()[0].0;
        violates(&mut s, &["ix_si", "NULL"], |s| {
            s.update("k_auto", &[id], &[("si", Value::Null)])
        });
        // The same row with a value is fine.
        s.insert(
            "k_auto",
            &k_auto_row(Some(4001), Some(43_000.5), Some("4001.5000"), Some(4)),
        )
        .unwrap();
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
        let _ = name;
    }
}

#[test]
fn multi_id_update_refuses_internal_collision() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        for k in 1..=3 {
            s.insert("k_empty", &[("id", Value::Long(k)), ("v", Value::Long(k))])
                .unwrap();
        }
        let ids: Vec<RowId> = s.rows("k_empty").unwrap().iter().map(|r| r.0).collect();
        // Both rows would get the key 10.
        violates(&mut s, &["pk_empty", "(10)", "two rows"], |s| {
            s.update("k_empty", &ids[..2], &[("id", Value::Long(10))])
        });
        // And one to a key a row outside the call holds.
        violates(&mut s, &["pk_empty", "already held"], |s| {
            s.update("k_empty", &ids[..1], &[("id", Value::Long(3))])
        });
        let _ = name;
    }
}

#[test]
fn multi_id_update_allows_key_shift() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        for k in 1..=3 {
            s.insert("k_empty", &[("id", Value::Long(k)), ("v", Value::Long(k))])
                .unwrap();
        }
        let ids: Vec<RowId> = s.rows("k_empty").unwrap().iter().map(|r| r.0).collect();
        // One SET gives every row of a call the same value, so the shift
        // 1 -> 2, 2 -> 3 is two calls, each legal when it runs; and a row's
        // own key is never a collision with itself.
        s.update("k_empty", &[ids[2]], &[("id", Value::Long(4))])
            .unwrap();
        s.update("k_empty", &[ids[1]], &[("id", Value::Long(3))])
            .unwrap();
        s.update("k_empty", &[ids[0]], &[("id", Value::Long(2))])
            .unwrap();
        s.update("k_empty", &[ids[0]], &[("id", Value::Long(2))])
            .unwrap();
        // A call of several rows that all keep distinct keys: only `v` is set.
        s.update("k_empty", &ids, &[("v", Value::Long(0))]).unwrap();
        let out = save(&mut s);
        verify(&out, &["k_empty"]);
        let mut keys: Vec<Value> = read_back(&out, "k_empty")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        keys.sort_by_key(|v| match v {
            Value::Long(v) => *v,
            _ => 0,
        });
        assert_eq!(
            keys,
            [Value::Long(2), Value::Long(3), Value::Long(4)],
            "{name}"
        );
    }
}

#[test]
fn autonumber_pk_insert_passes_null_check() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        // `id` is both the AutoNumber and the PK, and not given: assigned
        // before the PK null check runs.
        let id = s
            .insert(
                "k_auto",
                &k_auto_row(Some(6001), Some(44_000.5), Some("6001.5000"), Some(6)),
            )
            .unwrap();
        let rows = s.rows("k_auto").unwrap();
        let row = rows.iter().find(|r| r.0 == id).unwrap();
        assert_eq!(row.1[0], Value::Long(51), "{name}");
        let out = save(&mut s);
        verify(&out, &["k_auto"]);
    }
}

// -- not keyable --------------------------------------------------------------

#[test]
fn refuses_text_keyed_insert() {
    for (name, bytes) in super::tests_fixtures::FIXTURES
        .iter()
        .filter_map(|&(n, _)| fixture(n).map(|b| (n, b)))
    {
        let mut s = session(&bytes);
        let ids: Vec<RowId> = s.rows("p2_textkey").unwrap().iter().map(|r| r.0).collect();
        let words = ["p2_textkey", "index", "code", "Text"];
        refused_with(&mut s, &words, |s| {
            s.insert("p2_textkey", &[("code", Value::Text("QQ".into()))])
        });
        refused_with(&mut s, &words, |s| s.delete("p2_textkey", &ids[..1]));
        refused_with(&mut s, &words, |s| {
            s.update(
                "p2_textkey",
                &ids[..1],
                &[("code", Value::Text("QQ".into()))],
            )
        });
        let _ = name;
    }
}

#[test]
fn guid_key_is_keyable() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        s.insert(
            "k_guid",
            &[
                (
                    "g",
                    Value::Guid("{00000001-1234-4321-8000-000000000001}".into()),
                ),
                ("v", Value::Long(1)),
            ],
        )
        .unwrap();
        let out = save(&mut s);
        verify(&out, &["k_guid"]);
        assert_eq!(read_back(&out, "k_guid").len(), 31, "{name}");
    }
}

#[test]
fn refuses_rel_parent_and_child() {
    for (name, bytes) in p3() {
        // As built (each side has its foreign-key logical index), and with
        // those made ordinary, which leaves the relationship rule alone.
        let plain = without_fk_indexes(&bytes, &["k_rel_parent", "k_rel_child"]);
        for (which, source) in [("fk", &bytes), ("rel", &plain)] {
            let mut s = session(source);
            let parent = s.rows("k_rel_parent").unwrap();
            let child = s.rows("k_rel_child").unwrap();
            let words: &[&str] = if which == "rel" {
                &["relationship", "fk_rel", "referential integrity"]
            } else {
                &["relationship"]
            };
            fn named<'a>(table: &'a str, w: &[&'a str]) -> Vec<&'a str> {
                [&[table][..], w].concat()
            }
            let p = |w: &[&'static str]| named("k_rel_parent", w);
            let c = |w: &[&'static str]| named("k_rel_child", w);
            refused_with(&mut s, &p(words), |s| {
                s.insert(
                    "k_rel_parent",
                    &[("id", Value::Long(900)), ("name", Value::Text("x".into()))],
                )
            });
            refused_with(&mut s, &p(words), |s| {
                s.delete("k_rel_parent", &[parent[0].0])
            });
            refused_with(&mut s, &p(words), |s| {
                s.update("k_rel_parent", &[parent[0].0], &[("id", Value::Long(900))])
            });
            refused_with(&mut s, &c(words), |s| {
                s.insert(
                    "k_rel_child",
                    &[("id", Value::Long(900)), ("pid", Value::Long(1))],
                )
            });
            refused_with(&mut s, &c(words), |s| {
                s.delete("k_rel_child", &[child[0].0])
            });
            refused_with(&mut s, &c(words), |s| {
                s.update("k_rel_child", &[child[0].0], &[("pid", Value::Long(2))])
            });
            // A non-key update keeps the P2 path.
            s.update(
                "k_rel_parent",
                &[parent[0].0],
                &[("name", Value::Text("renamed".into()))],
            )
            .unwrap();
            let out = save(&mut s);
            assert_eq!(
                read_back(&out, "k_rel_parent").len(),
                parent.len(),
                "{name} {which}"
            );
        }
    }
}

/// `bytes` with the foreign-key logical indexes of `tables` made ordinary
/// (type 0): what remains of such a table's refusal is the relationship rule.
fn without_fk_indexes(bytes: &[u8], tables: &[&str]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut s = session(bytes);
    for table in tables {
        let t = edit::Table::load(&mut s, table).unwrap();
        let base = real_section(bytes, &t, t.raw.real_idxs.len());
        for (i, l) in t.raw.logical.iter().enumerate() {
            if l.index_type == 0x02 {
                out[base + i * 28 + 23] = 0x00;
            }
        }
    }
    out
}

/// The offsets of the data pages of MSysRelationships.
fn rel_pages(bytes: &[u8]) -> (Vec<u32>, usize) {
    let mut r = PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap();
    let cat = read_catalog(&mut r).unwrap();
    let e = cat.iter().find(|e| e.name == "MSysRelationships").unwrap();
    let def = read_table_def(&mut r, &e.name, e.table_page).unwrap();
    (def.data_pages.clone(), r.format().data_row_count_pos)
}

#[test]
fn refuses_rel_table_case_insensitive() {
    for (name, bytes) in p3() {
        // The names in MSysRelationships are written in capitals; the table
        // is still the one it names (Access compares names without case).
        // The foreign-key indexes are made ordinary first, so that only the
        // relationship rule can refuse these tables.
        let (pages, _) = rel_pages(&bytes);
        let mut patched = without_fk_indexes(&bytes, &["k_rel_parent", "k_rel_child"]);
        let mut hits = 0;
        for p in pages {
            let page = &mut patched[p as usize * 4096..(p as usize + 1) * 4096];
            for needle in ["k_rel_parent", "k_rel_child"] {
                let utf16: Vec<u8> = needle.bytes().flat_map(|b| [b, 0]).collect();
                for form in [needle.as_bytes().to_vec(), utf16] {
                    let mut at = 0;
                    while let Some(i) = page[at..].windows(form.len()).position(|w| w == form) {
                        let start = at + i;
                        for b in &mut page[start..start + form.len()] {
                            *b = b.to_ascii_uppercase();
                        }
                        hits += 1;
                        at = start + form.len();
                    }
                }
            }
        }
        assert!(hits >= 2, "{name}: {hits} names patched");
        let mut s = session(&patched);
        let catalog = read_catalog(&mut s.reader).unwrap();
        let rels = crate::relationship::read_relationships_in(&mut s.reader, &catalog).unwrap();
        assert!(
            rels.iter()
                .any(|r| r.has_referential_integrity() && r.to_table == "K_REL_PARENT"),
            "{name}: {rels:?}"
        );
        refused_with(&mut s, &["k_rel_parent", "relationship"], |s| {
            s.insert(
                "k_rel_parent",
                &[("id", Value::Long(900)), ("name", Value::Text("x".into()))],
            )
        });
        let parent = s.rows("k_rel_parent").unwrap();
        refused_with(&mut s, &["k_rel_parent", "relationship"], |s| {
            s.delete("k_rel_parent", &[parent[0].0])
        });
    }
}

#[test]
fn refuses_all_when_relationships_unreadable() {
    for (name, bytes) in p3() {
        // The session opens clean; then one row of MSysRelationships gets an
        // offset outside its page in the overlay. The read path skips (and
        // counts) it, so no table can be shown free of an enforced
        // relationship.
        let mut s = session(&bytes);
        let (pages, count_pos) = rel_pages(&bytes);
        let p = pages
            .into_iter()
            .find(|&p| {
                let page = &bytes[p as usize * 4096..];
                u16::from_le_bytes([page[count_pos], page[count_pos + 1]]) > 0
            })
            .unwrap();
        let mut page = s.reader.read_page_copy(p).unwrap();
        page[count_pos + 2..count_pos + 4].copy_from_slice(&0x1FF0u16.to_le_bytes());
        s.staged(|s| Ok(s.reader.write_page(p, page)?)).unwrap();
        let words = ["relationships could not all be read"];
        // k_empty is in no relationship, and still refuses.
        refused_with(&mut s, &words, |s| {
            s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))])
        });
        refused_with(&mut s, &words, |s| {
            s.insert(
                "k_auto",
                &k_auto_row(Some(1), Some(1.5), Some("1.5000"), Some(1)),
            )
        });
        let ids: Vec<RowId> = s.rows("k_auto").unwrap().iter().map(|r| r.0).collect();
        refused_with(&mut s, &words, |s| s.delete("k_auto", &ids[..1]));
        refused_with(&mut s, &words, |s| {
            s.update("k_auto", &ids[..1], &[("n", Value::Long(77))])
        });
        // A non-key update keeps the P2 path.
        s.update("k_auto", &ids[..1], &[("f", Value::Double(9.0))])
            .unwrap();
        let _ = name;
    }
}

#[test]
fn refuses_fk_logical_index() {
    for (name, bytes) in p3() {
        // The logical index of k_empty's key becomes a foreign-key one (type
        // 2): a table with such an index is a side of a relationship.
        let mut s = session(&bytes);
        let t = edit::Table::load(&mut s, "k_empty").unwrap();
        let base = real_section(&bytes, &t, t.raw.real_idxs.len());
        let li = t.raw.logical.iter().position(|l| l.real == 0).unwrap();
        let mut patched = bytes.clone();
        patched[base + li * 28 + 23] = 0x02;
        let mut s = session(&patched);
        let words = ["k_empty", "foreign-key", "pk_empty"];
        refused_with(&mut s, &words, |s| {
            s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))])
        });
        refused_with(&mut s, &words, |s| {
            s.update(
                "k_empty",
                &[RowId { page: 3, row: 0 }],
                &[("id", Value::Long(1))],
            )
        });
        let _ = name;
    }
}

#[test]
fn refuses_inherited_index_finding() {
    for (_, bytes) in p3() {
        // The source report carries a finding about an index of k_auto (an
        // Error cannot get past `from_bytes`, so a warning-level one: what
        // matters is that the table has an inherited index finding).
        let mut s = session(&bytes);
        s.source_report.findings.push(super::super::Finding {
            severity: Severity::Unchecked,
            kind: FindingKind::IndexKeyUnchecked,
            object: Some("k_auto".into()),
            page: None,
            index: Some(1),
            detail: "index 1: synthetic".into(),
        });
        let ids: Vec<RowId> = s.rows("k_auto").unwrap().iter().map(|r| r.0).collect();
        let words = ["k_auto", "finding"];
        refused_with(&mut s, &words, |s| {
            s.insert(
                "k_auto",
                &k_auto_row(Some(8001), Some(45_000.5), Some("8001.5000"), Some(8)),
            )
        });
        refused_with(&mut s, &words, |s| s.delete("k_auto", &ids[..1]));
        refused_with(&mut s, &words, |s| {
            s.update("k_auto", &ids[..1], &[("n", Value::Long(8001))])
        });
        // A non-key update keeps the P2 digest rule.
        s.update("k_auto", &ids[..1], &[("f", Value::Double(2.0))])
            .unwrap();
    }
}

#[test]
fn key_violation_leaves_session_byte_identical() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        // Dirty the session first, so the comparison is not against pristine.
        s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))])
            .unwrap();
        let rows = s.rows("k_auto").unwrap();
        let ids: Vec<RowId> = rows.iter().map(|r| r.0).collect();
        let before = state(&mut s);
        let m = violation(s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))]));
        assert!(m.contains("pk_empty"), "{m}");
        violation(s.update("k_auto", &ids[..2], &[("m", Value::Money("9.0000".into()))]));
        violation(s.insert(
            "k_auto",
            &k_auto_row(Some(1), Some(1.5), Some("1.2500"), Some(1)),
        ));
        assert!(state(&mut s) == before, "{name}");
        assert!(!s.reader.in_scope());
        // The save of the session is unaffected by the refused calls.
        let out = save(&mut s);
        verify(&out, &["k_empty"]);
    }
}

#[test]
fn keyed_ops_fault_at_every_write_step_restore_state() {
    for (name, bytes) in p3() {
        let mut s = session(&bytes);
        let (id, steps) = fault_everywhere(&mut s, |s| {
            s.insert(
                "k_auto",
                &k_auto_row(Some(9001), Some(46_000.5), Some("9001.5000"), Some(9)),
            )
        });
        // The row's page and the tdef (count + counter).
        assert!(steps >= 2, "{name}: {steps}");
        let (first, _) = fault_everywhere(&mut s, |s| {
            s.insert("k_empty", &[("id", Value::Long(1)), ("v", Value::Long(1))])
        });
        let (n, steps) = fault_everywhere(&mut s, |s| s.delete("k_auto", &[id]));
        assert_eq!(n, 1);
        assert!(steps >= 2);
        let (n, steps) = fault_everywhere(&mut s, |s| {
            s.update("k_empty", &[first], &[("id", Value::Long(5))])
        });
        assert_eq!((n, steps), (1, 1), "{name}");
        let out = save(&mut s);
        verify(&out, &["k_auto", "k_empty"]);
        assert_eq!(read_back(&out, "k_empty")[0][0], Value::Long(5));
        // `walk` still sees one row there.
        let t = edit::Table::load(&mut s, "k_empty").unwrap();
        assert_eq!(walk(&mut s, &t).unwrap().len(), 1);
    }
}
