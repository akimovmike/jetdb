//! Teeth for the DDL preflight and the internal system-table insert
//! (docs/write-plan-p4.md, D4a).

use std::collections::BTreeMap;
use std::path::Path;

use super::super::rows::tests_rows::corpus_files;
use super::super::tdef_new::{ColumnSpec, IndexSpec, NewType, Order};
use super::*;

fn testdata(rel: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(rel)
}

fn fixture_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/write-fixtures")
        .join(name)
}

/// A session over `path`, or `None` (the test skips) when the file is absent.
fn open(path: &Path) -> Option<WriteSession> {
    match std::fs::read(path) {
        Ok(b) => {
            Some(WriteSession::from_bytes(b).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        }
        Err(_) => {
            eprintln!("skipping: {} not found", path.display());
            None
        }
    }
}

fn fixture(name: &str) -> Option<WriteSession> {
    open(&fixture_path(name))
}

fn corpus(rel: &str) -> Option<WriteSession> {
    open(&testdata(rel))
}

fn col(name: &str, ty: NewType) -> ColumnSpec {
    ColumnSpec {
        name: name.to_string(),
        ty,
    }
}

fn index(name: &str, cols: &[(&str, Order)]) -> IndexSpec {
    IndexSpec {
        name: name.to_string(),
        cols: cols.iter().map(|(c, o)| (c.to_string(), *o)).collect(),
        primary: false,
        unique: false,
        ignore_nulls: false,
        required: false,
    }
}

/// A 3-column table with an AutoNumber primary key.
fn spec(name: &str) -> TableSpec {
    let mut pk = index("pk_id", &[("id", Order::Asc)]);
    pk.primary = true;
    TableSpec {
        name: name.to_string(),
        columns: vec![
            col("id", NewType::AutoLong),
            col("label", NewType::Text(50)),
            col("made", NewType::DateTime),
        ],
        indexes: vec![pk],
        created: 46000.25,
    }
}

/// The refusal text, or a panic with the `Ok`.
fn refusal(r: Result<Preflight, WriteError>) -> String {
    match r {
        Err(WriteError::Unsupported(m)) => m,
        Err(e) => panic!("expected Unsupported, got {e:?}"),
        Ok(_) => panic!("expected a refusal, the preflight accepted"),
    }
}

/// The bases D7 builds on: every one must pass the preflight.
const BASES: [(&str, bool); 8] = [
    ("p3-jet4.mdb", true),
    ("p3-ace12.accdb", true),
    ("p3-ace14.accdb", true),
    ("p2-jet4.mdb", true),
    ("p2-ace14.accdb", true),
    ("V2007/testV2007.accdb", false),
    ("V2010/testV2010.accdb", false),
    ("V2010/calcFieldTestV2010.accdb", false),
];

fn base(name: &str, fixture_dir: bool) -> Option<WriteSession> {
    if fixture_dir {
        fixture(name)
    } else {
        corpus(name)
    }
}

#[test]
fn ddl_preflight_accepts_bases() {
    for (name, in_fixtures) in BASES {
        let Some(mut s) = base(name, in_fixtures) else {
            continue;
        };
        let pre = preflight(&mut s, &spec("NewTable"))
            .unwrap_or_else(|e| panic!("{name}: the preflight refuses: {e}"));
        assert_eq!(pre.next_page, s.reader.page_count(), "{name}");
        assert!(!pre.owner.is_empty(), "{name}");
        assert_eq!(pre.collation, Collation::of(pre.sort).unwrap(), "{name}");
        // F11: two ACE rows in Jet4, three in ACE12/14.
        let cohort = caps::cohort(s.reader.header().version).unwrap();
        let want = if cohort == Cohort::Jet4 { 2 } else { 3 };
        assert_eq!(pre.aces.len(), want, "{name}");
        println!(
            "{name}: {:?} sort {} T {} container {} aces {:?}",
            cohort,
            sort_text(pre.sort),
            pre.next_page,
            pre.tables_container_id,
            pre.aces.iter().map(|(_, a)| *a).collect::<Vec<_>>()
        );
    }
}

/// The refusal of `spec` on `s`.
fn refused(s: &mut WriteSession, spec: &TableSpec) -> String {
    refusal(preflight(s, spec))
}

/// One staged page write, as a tamper of the overlay.
fn write_page(s: &mut WriteSession, n: u32, page: Vec<u8>) {
    s.staged(|s| Ok(s.reader.write_page(n, page)?)).unwrap();
}

/// Replaces the text `from` by `to` (same length) inside the data page of a
/// row, in either the compressed or the UTF-16 form a row keeps it in.
fn patch_text(s: &mut WriteSession, page_no: u32, from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    let mut page = s.reader.read_page_copy(page_no).unwrap();
    let wide = |t: &str| -> Vec<u8> { t.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    for (a, b) in [
        (from.as_bytes().to_vec(), to.as_bytes().to_vec()),
        (wide(from), wide(to)),
    ] {
        if let Some(at) = page.windows(a.len()).position(|w| w == a) {
            page[at..at + b.len()].copy_from_slice(&b);
            write_page(s, page_no, page);
            return;
        }
    }
    panic!("{from:?} is not on page {page_no}");
}

/// The (Id, row id, values) of the MSysObjects rows named `name`.
fn objects_named(s: &mut WriteSession, name: &str) -> Vec<(super::super::RowId, Vec<Value>)> {
    let def = s.table_def("MSysObjects").unwrap();
    let at = def.columns.iter().position(|c| c.name == "Name").unwrap();
    s.rows("MSysObjects")
        .unwrap()
        .into_iter()
        .filter(|(_, v)| v[at] == Value::Text(name.to_string()))
        .collect()
}

/// The `Id` of the MSysObjects row named `name`.
fn id_of(s: &mut WriteSession, name: &str) -> Value {
    let def = s.table_def("MSysObjects").unwrap();
    let id = def.columns.iter().position(|c| c.name == "Id").unwrap();
    let (_, v) = objects_named(s, name).remove(0);
    v[id].clone()
}

/// A MSysObjects row for the tests that tamper with the catalog.
fn object_row(
    id: i32,
    parent: i32,
    name: &str,
    ty: i16,
    owner: &[u8],
) -> Vec<(&'static str, Value)> {
    vec![
        ("Id", Value::Long(id)),
        ("ParentId", Value::Long(parent)),
        ("Name", Value::Text(name.to_string())),
        ("Type", Value::Int(ty)),
        ("Flags", Value::Long(0)),
        ("Owner", Value::Binary(owner.to_vec())),
    ]
}

fn insert_object(s: &mut WriteSession, row: &[(&str, Value)]) {
    insert_internal(s, DdlToken(()), SysTable::Objects, row).unwrap();
}

#[test]
fn ddl_refuses_1041_catalog() {
    let Some(mut s) = corpus("V2000/controlPropertyTestV2000.mdb") else {
        return;
    };
    let m = refused(&mut s, &spec("NewTable"));
    assert!(
        m.contains("this database's catalog sorts names as 1041/0/0; DDL needs General or General legacy (P3b)"),
        "{m}"
    );
    assert!(m.starts_with("create table NewTable: "), "{m}");
}

#[test]
fn ddl_refuses_dirty_msysaces() {
    // F15: testV2000's MSysACEs counts fewer rows than it has, so an insert
    // into it could never pass the gate.
    let Some(mut s) = corpus("V2000/testV2000.mdb") else {
        return;
    };
    let m = refused(&mut s, &spec("NewTable"));
    assert!(
        m.contains("MSysACEs") && m.contains("findings about it that no save passes"),
        "{m}"
    );
    assert!(m.contains("RowCountMismatch"), "{m}");
}

#[test]
fn ddl_refuses_bad_names() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    let long = "n".repeat(65);
    let cases: Vec<(String, &str)> = vec![
        ("ab\u{1}c".into(), "the character '\\u{1}'"),
        ("ab\u{7f}c".into(), "the character '\\u{7f}'"),
        ("msysX".into(), "starts like a system object"),
        ("MSYS_x".into(), "starts like a system object"),
        ("USys1".into(), "starts like a system object"),
        ("usys1".into(), "starts like a system object"),
        ("~x".into(), "starts like a system object"),
        ("a.b".into(), "the character '.'"),
        ("a!b".into(), "the character '!'"),
        ("a[b".into(), "the character '['"),
        ("a]b".into(), "the character ']'"),
        ("a`b".into(), "the character '`'"),
        ("a\\b".into(), "the character '\\\\'"),
        (" ab".into(), "starts or ends with a space"),
        ("ab ".into(), "starts or ends with a space"),
        ("".into(), "0 UTF-16 units"),
        (long, "65 UTF-16 units"),
        // 33 supplementary characters are 66 UTF-16 units.
        ("\u{10400}".repeat(33), "66 UTF-16 units"),
        // U+3005 is a unit neither collation's proven set covers.
        (
            "ab\u{3005}".into(),
            "has no sort key in the catalog collation",
        ),
    ];
    for (name, want) in &cases {
        println!("name {name:?}");
        let m = refused(&mut s, &spec(name));
        assert!(m.contains(want), "name {name:?}: {m}");
        assert!(m.starts_with("create table "), "{m}");
    }
    // The longest name and a name with a non-ASCII unit in the proven set
    // pass.
    for ok in ["n".repeat(64), "caf\u{e9}".to_string(), "a b".to_string()] {
        preflight(&mut s, &spec(&ok)).unwrap_or_else(|e| panic!("{ok:?}: {e}"));
    }
}

#[test]
fn ddl_refuses_duplicate_name_case_and_trailing_space() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    // An existing table in another case.
    let existing = s
        .catalog()
        .unwrap()
        .into_iter()
        .find(|e| {
            e.object_type == crate::format::ObjectType::Table
                && !e.name.to_ascii_lowercase().starts_with("msys")
        })
        .unwrap()
        .name;
    assert!(
        existing.chars().any(|c| c.is_ascii_alphabetic()),
        "{existing}"
    );
    for name in [
        existing.clone(),
        existing.to_ascii_uppercase(),
        existing.to_ascii_lowercase(),
    ] {
        let m = refused(&mut s, &spec(&name));
        assert!(
            m.contains("collides with the existing object"),
            "{name}: {m}"
        );
        assert!(m.contains(&format!("{existing:?}")), "{name}: {m}");
    }

    // An object under the Tables container whose name ends in a space (Access
    // would not make one; the preflight has to compare by key, and `Zed `
    // and `Zed` have one key in the catalog collation or they do not).
    let pre = preflight(&mut s, &spec("Zed")).unwrap();
    insert_object(
        &mut s,
        &object_row(
            0x8000_7001u32 as i32,
            pre.tables_container_id,
            "Zed ",
            5,
            &pre.owner,
        ),
    );
    let key = |n: &str| text_key(pre.collation, pre.enc, n).unwrap();
    assert_eq!(key("Zed"), key("Zed "), "the key keeps a trailing space");
    let m = refused(&mut s, &spec("Zed"));
    assert!(
        m.contains("collides with the existing object \"Zed \""),
        "{m}"
    );
    let m = refused(&mut s, &spec("zED"));
    assert!(
        m.contains("collides with the existing object \"Zed \""),
        "{m}"
    );
    // The same name under another parent does not collide.
    assert!(preflight(&mut s, &spec("Zed2")).is_ok());
}

/// A file that has a query, and the query's name.
fn query_names(s: &mut WriteSession) -> Vec<String> {
    s.catalog()
        .unwrap()
        .into_iter()
        .filter(|e| e.object_type == crate::format::ObjectType::Query)
        .map(|e| e.name)
        .collect()
}

#[test]
fn ddl_refuses_duplicate_query_name() {
    let mut checked = 0;
    for rel in [
        "V2000/queryTestV2000.mdb",
        "V2003/queryTestV2003.mdb",
        "V2007/queryTestV2007.accdb",
        "V2010/queryTestV2010.accdb",
    ] {
        let Some(mut s) = corpus(rel) else { continue };
        let queries = query_names(&mut s);
        assert!(!queries.is_empty(), "{rel}: no query");
        // The file may refuse earlier (F15); the census names it.
        if let Err(e) = preflight(&mut s, &spec("NewTable")) {
            println!("{rel}: refused before the name check: {e}");
            continue;
        }
        let (coll, enc) = (
            check_collation(&mut s, "t").unwrap().2,
            s.reader.text_encoding(),
        );
        for q in queries
            .iter()
            .filter(|q| check_table_name("t", q).is_ok() && text_key(coll, enc, q).is_ok())
        {
            let m = refused(&mut s, &spec(q));
            assert!(
                m.contains("collides with the existing object") && m.contains("(Type 5)"),
                "{rel} {q}: {m}"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "no file with a clean preflight and a query");
}

#[test]
fn ddl_refuses_schema_constraints() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    fn long_name(n: usize) -> String {
        format!("c{n:0>60}")
    }
    // One row per Semantics-2 rule: how the spec is bent, and the reason.
    type Bend = Box<dyn Fn(&mut TableSpec)>;
    let cases: Vec<(&str, Bend, &str)> = vec![
        (
            "no column",
            Box::new(|t| t.columns.clear()),
            "0 columns, a table has 1..=255",
        ),
        (
            "256 columns",
            Box::new(|t| {
                t.indexes.clear();
                t.columns = (0..256)
                    .map(|i| col(&format!("c{i}"), NewType::Byte))
                    .collect();
            }),
            "256 columns, a table has 1..=255",
        ),
        (
            "duplicate column, other case",
            Box::new(|t| t.columns.push(col("LABEL", NewType::Long))),
            "column name \"LABEL\" is used twice",
        ),
        (
            "bad column name",
            Box::new(|t| t.columns.push(col("a.b", NewType::Long))),
            "column name \"a.b\" has the character '.'",
        ),
        (
            "non-ASCII column name",
            Box::new(|t| t.columns.push(col("caf\u{e9}", NewType::Long))),
            "has the character 'é'",
        ),
        (
            "Text of 0 characters",
            Box::new(|t| t.columns.push(col("z", NewType::Text(0)))),
            "Text of 0 characters",
        ),
        (
            "second AutoNumber",
            Box::new(|t| t.columns.push(col("id2", NewType::AutoLong))),
            "more than one AutoNumber column",
        ),
        (
            "duplicate index name",
            Box::new(|t| t.indexes.push(index("PK_ID", &[("label", Order::Asc)]))),
            "index name \"PK_ID\" is used twice",
        ),
        (
            "bad index name",
            Box::new(|t| t.indexes.push(index("a]b", &[("label", Order::Asc)]))),
            "index name \"a]b\" has the character ']'",
        ),
        (
            "second primary key",
            Box::new(|t| {
                let mut p = index("pk2", &[("label", Order::Asc)]);
                p.primary = true;
                t.indexes.push(p);
            }),
            "more than one primary key",
        ),
        (
            "33 indexes",
            Box::new(|t| {
                t.indexes = (0..33)
                    .map(|i| index(&format!("i{i}"), &[("label", Order::Asc)]))
                    .collect();
            }),
            "33 indexes, a table has at most 32",
        ),
        (
            "index without a column",
            Box::new(|t| t.indexes.push(index("empty", &[]))),
            "index \"empty\" has 0 columns, an index has 1..=10",
        ),
        (
            "11 columns in an index",
            Box::new(|t| {
                t.columns = (0..11)
                    .map(|i| col(&format!("c{i}"), NewType::Long))
                    .collect();
                let cols: Vec<(String, Order)> =
                    (0..11).map(|i| (format!("c{i}"), Order::Asc)).collect();
                t.indexes = vec![IndexSpec {
                    cols,
                    ..index("wide", &[])
                }];
            }),
            "index \"wide\" has 11 columns, an index has 1..=10",
        ),
        (
            "repeated column in an index",
            Box::new(|t| {
                t.indexes.push(index(
                    "rep",
                    &[("label", Order::Asc), ("LABEL", Order::Desc)],
                ));
            }),
            "index \"rep\": column \"LABEL\" is listed twice",
        ),
        (
            "unknown index column",
            Box::new(|t| t.indexes.push(index("ghost", &[("nope", Order::Asc)]))),
            "index \"ghost\": no column \"nope\"",
        ),
        (
            "Memo index column",
            Box::new(|t| {
                t.columns.push(col("notes", NewType::Memo));
                t.indexes.push(index("memo_ix", &[("notes", Order::Asc)]));
            }),
            "index \"memo_ix\": column \"notes\" is a Memo or OLE column",
        ),
        (
            "OLE index column",
            Box::new(|t| {
                t.columns.push(col("pic", NewType::Ole));
                t.indexes.push(index("ole_ix", &[("pic", Order::Desc)]));
            }),
            "index \"ole_ix\": column \"pic\" is a Memo or OLE column",
        ),
        (
            "G5: the same columns and directions",
            Box::new(|t| t.indexes.push(index("again", &[("id", Order::Asc)]))),
            "index \"again\" has the same columns and directions as index \"pk_id\"",
        ),
        (
            "G8: unique + required + ignore nulls",
            Box::new(|t| {
                let mut i = index("odd", &[("label", Order::Asc)]);
                (i.unique, i.required, i.ignore_nulls) = (true, true, true);
                t.indexes.push(i);
            }),
            "the flag combination 0x8b",
        ),
        (
            "G8: primary + ignore nulls",
            Box::new(|t| t.indexes[0].ignore_nulls = true),
            "the flag combination 0x8b",
        ),
        (
            "Y6: the tdef does not fit one page",
            Box::new(|t| {
                t.indexes.clear();
                t.columns = (0..40).map(|i| col(&long_name(i), NewType::Long)).collect();
            }),
            "does not fit one page",
        ),
        (
            "map page rows",
            Box::new(|t| {
                t.indexes.clear();
                t.columns = (0..28)
                    .map(|i| col(&format!("m{i}"), NewType::Memo))
                    .collect();
            }),
            "the map page would need 58 rows",
        ),
        (
            "G6: NaN",
            Box::new(|t| t.created = f64::NAN),
            "the creation time is not a finite number",
        ),
        (
            "G6: infinity",
            Box::new(|t| t.created = f64::INFINITY),
            "the creation time is not a finite number",
        ),
    ];
    for (what, bend, want) in &cases {
        let mut t = spec("NewTable");
        bend(&mut t);
        let m = refused(&mut s, &t);
        assert!(m.starts_with("create table NewTable: "), "{what}: {m}");
        assert!(m.contains(want), "{what}: {m}");
    }
    // 32 indexes and 26 Memo columns are the limits that pass.
    let mut t = spec("NewTable");
    t.columns = (0..6)
        .map(|i| col(&format!("c{i}"), NewType::Long))
        .collect();
    let mut lists: Vec<Vec<(String, Order)>> = Vec::new();
    for dir in [Order::Asc, Order::Desc] {
        lists.extend((0..6).map(|i| vec![(format!("c{i}"), dir)]));
    }
    for i in 0..6 {
        for j in (0..6).filter(|&j| j != i) {
            lists.push(vec![
                (format!("c{i}"), Order::Asc),
                (format!("c{j}"), Order::Asc),
            ]);
        }
    }
    t.indexes = lists
        .into_iter()
        .take(32)
        .enumerate()
        .map(|(i, cols)| IndexSpec {
            cols,
            ..index(&format!("i{i}"), &[])
        })
        .collect();
    assert_eq!(t.indexes.len(), 32);
    preflight(&mut s, &t).unwrap();
    // 26 Memo columns and one index fill the 55 rows of the map page.
    let mut t = spec("NewTable");
    t.columns = (0..26)
        .map(|i| col(&format!("m{i}"), NewType::Memo))
        .collect();
    t.columns.push(col("id", NewType::Long));
    preflight(&mut s, &t).unwrap();
    t.columns.push(col("m26", NewType::Memo));
    assert!(refused(&mut s, &t).contains("the map page would need 57 rows"));
}

#[test]
fn ddl_refuses_missing_or_ambiguous_markers() {
    use super::super::RowId;
    let Some(mut base) = fixture("p3-ace14.accdb") else {
        return;
    };
    let pre = preflight(&mut base, &spec("NewTable")).unwrap();
    let (container, owner) = (pre.tables_container_id, pre.owner.clone());
    let want = |m: String, text: &str| assert!(m.contains(text), "{text}: {m}");
    let fresh = || fixture("p3-ace14.accdb").unwrap();
    let ace_cols = |s: &mut WriteSession| {
        let def = s.table_def("MSysACEs").unwrap();
        let at = |n: &str| def.columns.iter().position(|c| c.name == n).unwrap();
        (at("ACM"), at("FInheritable"), at("SID"), at("ObjectId"))
    };

    // Zero `Tables` containers: the Type of the container changes.
    let mut s = fresh();
    let (id, _) = objects_named(&mut s, "Tables").remove(0);
    s.update("MSysObjects", &[id], &[("Type", Value::Int(99))])
        .unwrap();
    want(
        refused(&mut s, &spec("NewTable")),
        "the catalog has 0 Tables containers",
    );

    // Two: a second row that reads as one (its name is patched to `Tables`
    // behind the unique index, which the public API would not allow).
    let mut s = fresh();
    insert_object(
        &mut s,
        &object_row(0x8000_0010u32 as i32, 0x0F00_0000, "Tablez", 3, &owner),
    );
    let (id, _) = objects_named(&mut s, "Tablez").remove(0);
    patch_text(&mut s, id.page, "Tablez", "Tables");
    want(
        refused(&mut s, &spec("NewTable")),
        "the catalog has 2 Tables containers",
    );

    // Zero and two MSysDb rows.
    let mut s = fresh();
    let (id, _) = objects_named(&mut s, "MSysDb").remove(0);
    s.update("MSysObjects", &[id], &[("Type", Value::Int(99))])
        .unwrap();
    want(
        refused(&mut s, &spec("NewTable")),
        "the catalog has 0 MSysDb rows",
    );
    let mut s = fresh();
    insert_object(
        &mut s,
        &object_row(0x8000_0011u32 as i32, 7, "MSysDb", 2, &owner),
    );
    want(
        refused(&mut s, &spec("NewTable")),
        "the catalog has 2 MSysDb rows",
    );

    // MSysDb without an Owner.
    let mut s = fresh();
    let (id, _) = objects_named(&mut s, "MSysDb").remove(0);
    s.update("MSysObjects", &[id], &[("Owner", Value::Null)])
        .unwrap();
    want(
        refused(&mut s, &spec("NewTable")),
        "the MSysDb row has no Owner",
    );

    // Two placeholders: a second inheritable SID the database does not carry.
    let mut s = fresh();
    insert_internal(
        &mut s,
        DdlToken(()),
        SysTable::Aces,
        &[
            ("ACM", Value::Long(1)),
            ("FInheritable", Value::Bool(true)),
            ("SID", Value::Binary(vec![0xAB, 0xCD])),
            ("ObjectId", Value::Long(container)),
        ],
    )
    .unwrap();
    want(
        refused(&mut s, &spec("NewTable")),
        "2 placeholder SIDs among the inheritable ACEs",
    );

    // Zero placeholders: the container's placeholder ACEs stop inheriting.
    let mut s = fresh();
    let (_, inh, sid, object) = ace_cols(&mut s);
    let rows = s.rows("MSysACEs").unwrap();
    let db_id = id_of(&mut s, "MSysDb");
    let db_sids: Vec<Value> = rows
        .iter()
        .filter(|(_, v)| v[object] == db_id)
        .map(|(_, v)| v[sid].clone())
        .collect();
    let hits: Vec<RowId> = rows
        .iter()
        .filter(|(_, v)| {
            v[object] == Value::Long(container)
                && v[inh] == Value::Bool(true)
                && !db_sids.contains(&v[sid])
        })
        .map(|(id, _)| *id)
        .collect();
    assert!(!hits.is_empty());
    s.update("MSysACEs", &hits, &[("FInheritable", Value::Bool(false))])
        .unwrap();
    want(
        refused(&mut s, &spec("NewTable")),
        "0 placeholder SIDs among the inheritable ACEs",
    );

    // Y3: one existing table's ACE row changes, so derived != stored.
    let mut s = fresh();
    let (acm, _, _, object) = ace_cols(&mut s);
    let table_id = id_of(&mut s, "k_auto");
    let (row, vals) = s
        .rows("MSysACEs")
        .unwrap()
        .into_iter()
        .find(|(_, v)| v[object] == table_id)
        .unwrap();
    let Value::Long(old) = vals[acm] else {
        panic!()
    };
    s.update("MSysACEs", &[row], &[("ACM", Value::Long(old ^ 1))])
        .unwrap();
    want(
        refused(&mut s, &spec("NewTable")),
        "this file's tables do not follow the inherited-ACE rule",
    );

    // Y4: the header sort differs from the sort of the catalog's Name column.
    let mut s = fresh();
    let mut page0 = s.reader.read_page_copy(0).unwrap();
    assert_eq!(page0[0x6E..0x72], [0x09, 0x04, 0x00, 0x01]);
    page0[0x6E..0x72].copy_from_slice(&[0x09, 0x04, 0x00, 0x00]);
    write_page(&mut s, 0, page0);
    want(
        refused(&mut s, &spec("NewTable")),
        "the header sort order 1033/0/0 differs from the sort order of the catalog Name column 1033/0/1",
    );

    // G7: the new pages (T, H and one root here) must not straddle page 512:
    // 509..=511 passes, 510..=512 and 511..=513 refuse, 512..=514 passes.
    let size = base.reader.format().page_size;
    let mut s = fresh();
    let append = |s: &mut WriteSession| {
        s.staged(|s| Ok(s.reader.append_page(vec![0; size])?))
            .unwrap();
    };
    while s.reader.page_count() < 509 {
        append(&mut s);
    }
    assert_eq!(s.reader.page_count(), 509);
    assert!(preflight(&mut s, &spec("NewTable")).is_ok());
    for count in [510, 511] {
        append(&mut s);
        assert_eq!(s.reader.page_count(), count);
        want(
            refused(&mut s, &spec("NewTable")),
            &format!(
                "the table would take pages {count}..={}, on both sides of page 512",
                count + 2
            ),
        );
    }
    append(&mut s);
    assert_eq!(s.reader.page_count(), 512);
    assert!(
        preflight(&mut s, &spec("NewTable")).is_ok(),
        "all pages from 512 on: the measured rule applies"
    );
    // A big base of the fixtures is accepted now (G7 lifted).
    if let Some(mut big) = fixture("p3b-ace14.accdb") {
        assert!(preflight(&mut big, &spec("NewTable")).is_ok());
    }
}

#[test]
fn ddl_refuses_unlisted_caps_row() {
    // ACE12 is listed for small files only (caps::ddl). Pad past page 512
    // with blank pages: below it the preflight accepts, from it on the
    // matrix refuses, for create_table and for create_index.
    let Some(mut s) = fixture("p3-ace12.accdb") else {
        return;
    };
    let size = s.reader.format().page_size;
    let pad = |s: &mut WriteSession, count: u32| {
        while s.reader.page_count() < count {
            s.staged(|s| Ok(s.reader.append_page(vec![0; size])?))
                .unwrap();
        }
    };
    assert!(s.reader.page_count() < 500);
    assert!(preflight(&mut s, &spec("NewTable")).is_ok());
    pad(&mut s, 512);
    let m = refused(&mut s, &spec("NewTable"));
    assert!(
        m.starts_with("create table NewTable: no DDL row for Ace12, sort order 1033/0/0"),
        "{m}"
    );
    assert!(m.contains("from-512"), "{m}");

    let mut s = fixture("p3-ace12.accdb").unwrap();
    let ix = index("ix_caps", &[("c1", Order::Asc)]);
    s.table_def("k_wide")
        .expect("p3-ace12.accdb has the table k_wide");
    pad(&mut s, 512);
    match s.create_index("k_wide", &ix) {
        Err(WriteError::Unsupported(m)) => {
            assert!(m.starts_with("create index ix_caps: "), "{m}");
            assert!(m.contains("no DDL row for Ace12"), "{m}");
        }
        other => panic!("expected the matrix refusal, got {other:?}"),
    }
}

#[test]
fn ddl_refuses_two_containers_by_count() {
    let objs = |n: usize| -> Vec<Obj> {
        (0..n)
            .map(|i| Obj {
                id: i as i64,
                parent: CONTAINERS,
                name: "Tables".into(),
                ty: TYPE_CONTAINER,
                flags: 0,
                owner: vec![],
            })
            .collect()
    };
    assert_eq!(
        only(&objs(0), "Tables", TYPE_CONTAINER, Some(CONTAINERS)).unwrap_err(),
        0
    );
    assert!(only(&objs(1), "Tables", TYPE_CONTAINER, Some(CONTAINERS)).is_ok());
    assert_eq!(
        only(&objs(2), "Tables", TYPE_CONTAINER, Some(CONTAINERS)).unwrap_err(),
        2
    );
    assert_eq!(
        only(&objs(1), "Tables", TYPE_CONTAINER, Some(7)).unwrap_err(),
        0
    );
}

#[test]
fn ddl_public_insert_into_msysobjects_still_refused() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    let pre = preflight(&mut s, &spec("NewTable")).unwrap();
    let row = catalog_row(&pre, &spec("NewTable"), pre.next_page);
    let aces = ace_rows(&pre, pre.next_page);
    let before = s.reader.dirty_pages();
    for (table, values) in [("MSysObjects", &row), ("MSysACEs", &aces[0])] {
        match s.insert(table, values) {
            Err(WriteError::Unsupported(m)) => assert!(
                m.contains("it is a system table, which is not written until DDL support"),
                "{table}: {m}"
            ),
            other => panic!("{table}: expected the system-table refusal, got {other:?}"),
        }
    }
    assert_eq!(s.reader.dirty_pages(), before, "a refused insert wrote");
}

#[test]
fn ddl_insert_internal_writes_rows() {
    let Some(mut s) = fixture("p3-ace14.accdb") else {
        return;
    };
    let t = spec("NewTable");
    let pre = preflight(&mut s, &t).unwrap();
    // One past the end: no page of that number exists yet.
    let tdef = s.reader.page_count();
    assert_eq!(tdef, pre.next_page);
    let objects_before = s.rows("MSysObjects").unwrap().len();
    let aces_before = s.rows("MSysACEs").unwrap().len();
    let counts = |s: &mut WriteSession| {
        (
            Table::load(s, "MSysObjects").unwrap().raw.num_rows,
            Table::load(s, "MSysACEs").unwrap().raw.num_rows,
        )
    };
    let (objects_count, aces_count) = counts(&mut s);

    insert_catalog_rows(&mut s, &pre, &t, tdef).unwrap();

    // Every F9 field of the row, and NULL elsewhere.
    let def = s.table_def("MSysObjects").unwrap();
    let rows = s.rows("MSysObjects").unwrap();
    assert_eq!(rows.len(), objects_before + 1);
    let id_at = def.columns.iter().position(|c| c.name == "Id").unwrap();
    let (_, new) = rows
        .iter()
        .find(|(_, v)| v[id_at] == Value::Long(tdef as i32))
        .unwrap();
    let get = |n: &str| &new[def.columns.iter().position(|c| c.name == n).unwrap()];
    assert_eq!(get("Id"), &Value::Long(tdef as i32));
    assert_eq!(get("ParentId"), &Value::Long(pre.tables_container_id));
    assert_eq!(get("Name"), &Value::Text("NewTable".into()));
    assert_eq!(get("Type"), &Value::Int(1));
    assert_eq!(get("Flags"), &Value::Long(0));
    assert_eq!(get("Owner"), &Value::Binary(pre.owner.clone()));
    assert_eq!(get("DateCreate"), &Value::Timestamp(46000.25));
    assert_eq!(get("DateUpdate"), &Value::Timestamp(46000.25));
    let named = [
        "Id",
        "ParentId",
        "Name",
        "Type",
        "Flags",
        "Owner",
        "DateCreate",
        "DateUpdate",
    ];
    let mut nulls = 0;
    for c in &def.columns {
        if !named.contains(&c.name.as_str()) {
            assert_eq!(get(&c.name), &Value::Null, "column {}", c.name);
            nulls += 1;
        }
    }
    assert!(nulls >= 5, "MSysObjects has {nulls} other columns");

    // The derived ACEs, as the container lists them with the owner for the
    // placeholder, and the counts grew with the rows.
    let adef = s.table_def("MSysACEs").unwrap();
    let at = |n: &str| adef.columns.iter().position(|c| c.name == n).unwrap();
    let arows = s.rows("MSysACEs").unwrap();
    assert_eq!(arows.len(), aces_before + pre.aces.len());
    let mut got: Vec<(Vec<u8>, i32)> = arows
        .iter()
        .filter(|(_, v)| v[at("ObjectId")] == Value::Long(tdef as i32))
        .map(|(_, v)| {
            assert_eq!(v[at("FInheritable")], Value::Bool(false));
            let (Value::Binary(sid), Value::Long(acm)) = (&v[at("SID")], &v[at("ACM")]) else {
                panic!("{v:?}")
            };
            (sid.clone(), *acm)
        })
        .collect();
    let mut want = pre.aces.clone();
    got.sort();
    want.sort();
    assert_eq!(got, want);
    assert!(pre.aces.iter().any(|(sid, _)| *sid == pre.owner));
    assert_eq!(
        counts(&mut s),
        (objects_count + 1, aces_count + pre.aces.len() as u32)
    );

    // `Id` is unique: the same row again is refused, and nothing changes.
    let dirty = s.reader.dirty_pages();
    match insert_internal(
        &mut s,
        DdlToken(()),
        SysTable::Objects,
        &catalog_row(&pre, &t, tdef),
    ) {
        Err(WriteError::KeyViolation(_)) => {}
        other => panic!("a second row with the same Id: {other:?}"),
    }
    assert_eq!(s.reader.dirty_pages(), dirty);
    assert_eq!(s.rows("MSysObjects").unwrap().len(), objects_before + 1);
}

/// `corpus_files` of `testdata/` and of the write fixtures, with labels.
fn all_files() -> Vec<(String, std::path::PathBuf)> {
    let mut out = Vec::new();
    for dir in [testdata(""), fixture_path("")] {
        if dir.is_dir() {
            corpus_files(&dir, &mut out);
        }
    }
    out.into_iter()
        .map(|p| {
            let label = match p.to_string_lossy().split_once("testdata/") {
                Some((_, rest)) => rest.to_string(),
                None => format!(
                    "write-fixtures/{}",
                    p.file_name().unwrap().to_string_lossy()
                ),
            };
            (label, p)
        })
        .collect()
}

#[test]
fn ddl_eligible_files() {
    let files = all_files();
    if files.is_empty() {
        eprintln!("SKIP: no testdata and no write fixtures");
        return;
    }
    let mut accepted: Vec<String> = Vec::new();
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
        match preflight(&mut s, &spec("NewTable")) {
            Ok(_) => accepted.push(label.clone()),
            Err(e) => {
                let m = e.to_string().replace("create table NewTable: ", "");
                // The names of the objects in a reason vary per file.
                let m: String = m.chars().take(110).collect();
                refusals.entry(m).or_default().push(label.clone());
            }
        }
    }
    println!("accepted ({}):", accepted.len());
    for a in &accepted {
        println!("  {a}");
    }
    for (why, who) in &refusals {
        println!("refused ({}): {why}", who.len());
        for w in who {
            println!("  {w}");
        }
    }
    let total = accepted.len() + refusals.values().map(Vec::len).sum::<usize>();
    println!(
        "{} accepted, {} refused, of {total} files",
        accepted.len(),
        total - accepted.len()
    );
    for (name, in_fixtures) in BASES {
        let label = if in_fixtures {
            format!("write-fixtures/{name}")
        } else {
            name.to_string()
        };
        let present = files.iter().any(|(l, _)| *l == label);
        if present {
            assert!(accepted.contains(&label), "{label} is not accepted");
        }
    }
}

#[path = "tests_ddl_create.rs"]
mod create;
