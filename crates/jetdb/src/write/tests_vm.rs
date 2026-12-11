//! Output files for the Access VM checks, each the product of `save`: those
//! of `scripts/vm/verify.ps1` (`append_empty_data_page`, `target/vm-p1/`) and
//! those of `scripts/vm/verify-p2.ps1` (`insert`, `update`, `delete`,
//! `target/vm-p2/`, with a `.values.tsv` of what Access must find in each).
//! Run with `--ignored`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::super::pages::{parse_data_page, FLAG_STUB};
use super::super::{parse_value, value_text, RowId};
use super::WriteSession;
use crate::catalog::{find_table, read_catalog};
use crate::data::{read_table_rows, Value};
use crate::file::PageReader;
use crate::format::ColumnType;
use crate::table::{read_table_def, ColumnDef};

/// `(output, source fixture, table, pages the append must add at least)`.
const CASES: [(&str, &str, &str, u32); 4] = [
    (
        "jet4-append.mdb",
        "V2000/testPromotionV2000.mdb",
        "jobDB1",
        1,
    ),
    (
        "ace-append.accdb",
        "V2010/compIndexTestV2010.accdb",
        "Table1",
        1,
    ),
    (
        "jet4-promote.mdb",
        "V2000/controlPropertyTestV2000.mdb",
        "tblGenExport",
        2,
    ),
    (
        "ace-promote.accdb",
        "V2010/macroGeneratedTestV2010.accdb",
        "tblAudit",
        2,
    ),
];

fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut s, b| {
            write!(s, "{b:02x}").unwrap();
            s
        })
}

#[test]
#[ignore = "writes target/vm-p1/ for the VM check"]
fn emit_p1_vm_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("../../target/vm-p1");
    // Outputs of an earlier run would make `save` without overwrite fail.
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();

    let mut sums = String::new();
    for (name, fixture, table, min_growth) in CASES {
        let src = root.join("../../testdata").join(fixture);
        let dest = out.join(name);
        let mut s = WriteSession::open(&src).unwrap_or_else(|e| panic!("{fixture}: {e}"));
        let n = s.reader.page_count();
        assert_eq!(s.append_empty_data_page(table).unwrap(), n, "{name}");
        let after = s.reader.page_count();
        assert!(after >= n + min_growth, "{name}: {n} -> {after} pages");
        if min_growth > 1 {
            // The owned map was promoted: its bitmap page follows the new page.
            assert_eq!(s.reader.read_page_copy(n + 1).unwrap()[0], 0x05, "{name}");
        }
        s.save(&dest, false)
            .unwrap_or_else(|e| panic!("{name}: {e}"));

        let reopened = WriteSession::open(&dest).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(reopened.reader.page_count(), after, "{name}");
        println!("{name}: {table}, pages {n} -> {after}");

        std::fs::write(out.join(format!("{name}.table.txt")), table).unwrap();
        writeln!(sums, "{}  {name}", sha256_hex(&dest)).unwrap();
        let fixture_name = Path::new(fixture).file_name().unwrap().to_string_lossy();
        writeln!(sums, "{}  {fixture_name}", sha256_hex(&src)).unwrap();
    }
    std::fs::write(out.join("sha256.txt"), sums).unwrap();
}

// -- P2 ----------------------------------------------------------------------

const TSV_HEADER: &str = "kind\ttable\tkeycol\tkey\tcolumn\ttype\texpected";

/// The name of `ty` in the `type` field of a values line.
fn type_name(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Boolean => "Bool",
        ColumnType::Byte => "Byte",
        ColumnType::Int => "Int",
        ColumnType::Long => "Long",
        ColumnType::Money => "Currency",
        ColumnType::Float => "Single",
        ColumnType::Double => "Double",
        ColumnType::Timestamp => "Date",
        ColumnType::Guid => "Guid",
        ColumnType::Numeric => "Decimal",
        ColumnType::Text => "Text",
        ColumnType::Memo => "Memo",
        ColumnType::Binary => "Binary",
        ColumnType::Ole => "Ole",
        other => panic!("no type name for {other:?}"),
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// A fixed-point string without its trailing fraction zeros.
fn trim_zeros(s: &str) -> String {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s.to_string()
    }
}

/// The text form of `v` in a values line, which `verify-p2.ps1` renders DAO
/// values into: NULL is `\N`, Single and Double `~<number>` (compared with a
/// relative tolerance), binary data `sha256:<hex>`.
fn render(v: &Value) -> String {
    match v {
        Value::Null => "\\N".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Byte(n) => n.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Long(n) => n.to_string(),
        Value::Float(f) => format!("~{f}"),
        Value::Double(d) => format!("~{d}"),
        Value::Text(t) => escape(t),
        Value::Money(m) | Value::Numeric(m) => trim_zeros(m),
        Value::Timestamp(_) => value_text(v).unwrap(),
        Value::Guid(g) => g.to_uppercase(),
        Value::Binary(b) => format!("sha256:{}", hex(&Sha256::digest(b))),
        other => panic!("no text form for {other:?}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}

fn letters(n: usize, seed: usize) -> String {
    (0..n)
        .map(|i| char::from(b'a' + ((i + seed) % 26) as u8))
        .collect()
}

fn bytes(n: usize, seed: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 7 + seed) % 256) as u8).collect()
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

/// What a table of an output should hold, as the test intends it.
struct TableModel {
    cols: Vec<ColumnDef>,
    key: usize,
    /// The index over the key column, for the `seek` lines.
    index: Option<&'static str>,
    rows: BTreeMap<String, Vec<Value>>,
    /// Rows inserted or updated, which get `value` lines.
    changed: BTreeSet<String>,
    seek: BTreeSet<String>,
    deleted: BTreeSet<String>,
    edited: bool,
}

impl TableModel {
    fn col(&self, name: &str) -> usize {
        self.cols
            .iter()
            .position(|c| c.name == name)
            .unwrap_or_else(|| panic!("no column {name}"))
    }

    fn key_of(&self, row: &[Value]) -> String {
        render(&row[self.key])
    }
}

/// One output file: a session over its source, the model of what the edits
/// made to it, and the touches Access is to do.
struct P2Out {
    name: String,
    s: WriteSession,
    tables: BTreeMap<String, TableModel>,
    /// `(table, key, column, value)`.
    touches: Vec<(String, String, String, Value)>,
}

impl P2Out {
    /// `tables` is `(table, key column, index name)` of each table to track.
    fn open(src: &Path, name: &str, tables: &[(&str, &'static str, Option<&'static str>)]) -> Self {
        let mut s = WriteSession::open(src).unwrap_or_else(|e| panic!("{}: {e}", src.display()));
        let mut models = BTreeMap::new();
        for &(table, keycol, index) in tables {
            let cols = s.table_def(table).unwrap().columns;
            let key = cols.iter().position(|c| c.name == keycol).unwrap();
            let mut m = TableModel {
                cols,
                key,
                index,
                rows: BTreeMap::new(),
                changed: BTreeSet::new(),
                seek: BTreeSet::new(),
                deleted: BTreeSet::new(),
                edited: false,
            };
            for (_, row) in s.rows(table).unwrap() {
                let k = m.key_of(&row);
                assert!(
                    m.rows.insert(k.clone(), row).is_none(),
                    "{table}: key {k} twice"
                );
            }
            models.insert(table.to_string(), m);
        }
        Self {
            name: name.into(),
            s,
            tables: models,
            touches: Vec::new(),
        }
    }

    /// The value of `column` that `text` is the text of, which must render
    /// back to `text` (so the expected text is the one written here).
    fn val(&self, table: &str, column: &str, text: &str) -> Value {
        let m = &self.tables[table];
        let col = &m.cols[m.col(column)];
        let v = parse_value(col, text).unwrap_or_else(|e| panic!("{column} {text}: {e}"));
        assert_eq!(render(&v), text, "{column}");
        v
    }

    fn insert(&mut self, table: &str, vals: &[(&str, Value)]) {
        self.s
            .insert(table, vals)
            .unwrap_or_else(|e| panic!("{}: insert into {table}: {e}", self.name));
        let m = self.tables.get_mut(table).unwrap();
        let mut row: Vec<Value> = m
            .cols
            .iter()
            .map(|c| match c.col_type {
                ColumnType::Boolean => Value::Bool(false),
                _ => Value::Null,
            })
            .collect();
        for (c, v) in vals {
            row[m.col(c)] = v.clone();
        }
        let key = m.key_of(&row);
        assert!(
            m.rows.insert(key.clone(), row).is_none(),
            "{table}: key {key} twice"
        );
        m.changed.insert(key);
        m.edited = true;
    }

    fn id_of(&mut self, table: &str, key: &str) -> RowId {
        let ki = self.tables[table].key;
        let ids: Vec<RowId> = self
            .s
            .rows(table)
            .unwrap()
            .into_iter()
            .filter(|(_, r)| render(&r[ki]) == key)
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids.len(), 1, "{}: {table} key {key}", self.name);
        ids[0]
    }

    /// Whether the row's slot is a stub of a moved row.
    fn is_moved(&mut self, table: &str, key: &str) -> bool {
        let id = self.id_of(table, key);
        let page = self.s.reader.read_page_copy(id.page).unwrap();
        let slot = parse_data_page(&page).slots[usize::from(id.row)];
        slot.flags == FLAG_STUB
    }

    fn update(&mut self, table: &str, key: &str, set: &[(&str, Value)]) {
        let id = self.id_of(table, key);
        let n = self
            .s
            .update(table, &[id], set)
            .unwrap_or_else(|e| panic!("{}: update {table} {key}: {e}", self.name));
        assert_eq!(n, 1);
        let m = self.tables.get_mut(table).unwrap();
        let idx: Vec<usize> = set.iter().map(|(c, _)| m.col(c)).collect();
        let row = m.rows.get_mut(key).unwrap();
        for (i, (_, v)) in idx.into_iter().zip(set) {
            row[i] = v.clone();
        }
        m.changed.insert(key.to_string());
        if m.index.is_some() {
            m.seek.insert(key.to_string());
        }
        m.edited = true;
    }

    /// An update that must have moved the row behind a stub.
    fn update_moving(&mut self, table: &str, key: &str, set: &[(&str, Value)]) {
        self.update(table, key, set);
        assert!(
            self.is_moved(table, key),
            "{}: {table} {key} not moved",
            self.name
        );
    }

    fn delete(&mut self, table: &str, keys: &[String]) {
        let ki = self.tables[table].key;
        let want: BTreeSet<&String> = keys.iter().collect();
        let ids: Vec<RowId> = self
            .s
            .rows(table)
            .unwrap()
            .into_iter()
            .filter(|(_, r)| want.contains(&render(&r[ki])))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids.len(), keys.len(), "{}: {table} {keys:?}", self.name);
        assert_eq!(self.s.delete(table, &ids).unwrap(), ids.len());
        let m = self.tables.get_mut(table).unwrap();
        for k in keys {
            m.rows.remove(k).unwrap();
            m.changed.remove(k);
            m.seek.remove(k);
            m.deleted.insert(k.clone());
        }
        m.edited = true;
    }

    /// Access sets `column` of the row to `value`, then deletes the row.
    fn touch(&mut self, table: &str, key: &str, column: &str, value: Value) {
        let m = &self.tables[table];
        assert!(m.rows.contains_key(key));
        assert!(m.index.is_some() && m.col(column) != m.key);
        self.touches
            .push((table.into(), key.into(), column.into(), value));
    }

    fn lines(&self) -> Vec<String> {
        let mut out = vec![TSV_HEADER.to_string()];
        let mut tail = Vec::new();
        for (table, m) in &self.tables {
            let keycol = &m.cols[m.key].name;
            for key in &m.changed {
                for (c, v) in m.cols.iter().zip(&m.rows[key]) {
                    out.push(format!(
                        "value\t{table}\t{keycol}\t{key}\t{}\t{}\t{}",
                        c.name,
                        type_name(c.col_type),
                        render(v)
                    ));
                }
            }
            if m.edited {
                out.push(format!("count\t{table}\t-\t-\t-\t-\t{}", m.rows.len()));
            }
            for key in &m.deleted {
                out.push(format!("absent\t{table}\t{keycol}\t{key}\t-\t-\t-"));
            }
            for key in &m.seek {
                let index = m.index.unwrap();
                out.push(format!("seek\t{table}\t{keycol}\t{key}\t{index}\t-\t1"));
            }
        }
        for (table, key, column, value) in &self.touches {
            let m = &self.tables[table];
            let c = &m.cols[m.col(column)];
            tail.push(format!(
                "touch\t{table}\t{}\t{key}\t{column}\t{}\t{}",
                m.cols[m.key].name,
                type_name(c.col_type),
                render(value)
            ));
        }
        out.extend(tail);
        out
    }

    /// Saves through `save`, writes the values file and checks it against
    /// the plain reader. Returns the output path.
    fn finish(mut self, dir: &Path) -> PathBuf {
        let dest = dir.join(&self.name);
        self.s
            .save(&dest, false)
            .unwrap_or_else(|e| panic!("{}: save: {e:?}", self.name));
        let mut tsv = self.lines().join("\n");
        tsv.push('\n');
        let tsv_path = dir.join(format!("{}.values.tsv", self.name));
        std::fs::write(&tsv_path, &tsv).unwrap();
        check_tsv(&dest, &tsv);
        dest
    }
}

/// Every `value`, `count` and `absent` line of `tsv` against what the plain
/// reader finds in `file`, so a mistake in the lines shows here.
fn check_tsv(file: &Path, tsv: &str) {
    let name = file.file_name().unwrap().to_string_lossy().to_string();
    let mut reader = PageReader::open(file).unwrap();
    let catalog = read_catalog(&mut reader).unwrap();
    let mut tables: BTreeMap<String, (TableDefLite, Vec<Vec<Value>>)> = BTreeMap::new();
    let mut lines = tsv.lines();
    assert_eq!(lines.next(), Some(TSV_HEADER), "{name}");
    let (mut values, mut counts, mut absents, mut others) = (0, 0, 0, 0);
    for line in lines {
        let f: Vec<&str> = line.split('\t').collect();
        assert_eq!(f.len(), 7, "{name}: {line:?}");
        let (kind, table) = (f[0], f[1]);
        if !matches!(kind, "value" | "count" | "absent") {
            others += 1;
            assert!(
                matches!(kind, "seek" | "touch" | "order" | "autonext"),
                "{name}: {line:?}"
            );
            continue;
        }
        let (def, rows) = tables.entry(table.to_string()).or_insert_with(|| {
            let entry =
                find_table(&catalog, table).unwrap_or_else(|e| panic!("{name}: {table}: {e}"));
            let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
            let rows = read_table_rows(&mut reader, &def).unwrap();
            assert_eq!(rows.skipped_rows, 0, "{name}: {table}");
            (TableDefLite(def.columns), rows.rows)
        });
        if kind == "count" {
            counts += 1;
            assert_eq!(rows.len().to_string(), f[6], "{name}: {line:?}");
            continue;
        }
        let ki = def.index(f[2]);
        let hits: Vec<&Vec<Value>> = rows.iter().filter(|r| render(&r[ki]) == f[3]).collect();
        if kind == "absent" {
            absents += 1;
            assert!(hits.is_empty(), "{name}: {line:?} is there");
            continue;
        }
        values += 1;
        assert_eq!(hits.len(), 1, "{name}: {line:?}");
        let ci = def.index(f[4]);
        assert_eq!(type_name(def.0[ci].col_type), f[5], "{name}: {line:?}");
        let got = render(&hits[0][ci]);
        assert!(got == f[6], "{name}: {line:?} got {got:?}");
    }
    assert!(values > 0 && counts > 0, "{name}: empty values file");
    println!("{name}: {values} values, {counts} counts, {absents} absent, {others} seek/touch");
}

struct TableDefLite(Vec<ColumnDef>);

impl TableDefLite {
    fn index(&self, column: &str) -> usize {
        self.0.iter().position(|c| c.name == column).unwrap()
    }
}

/// The tables of the P2 fixtures with their key column and index.
const P2_TABLES: [(&str, &str, Option<&str>); 4] = [
    ("p2_types", "tag", None),
    ("p2_empty", "n", None),
    ("p2_keyed", "id", Some("pk_keyed")),
    ("p2_textkey", "code", Some("pk_textkey")),
];

fn p2_tables() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
    P2_TABLES.to_vec()
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/write-fixtures")
        .join(name)
}

/// A `p2_types` row: `tag` and the columns given.
fn types_row(tag: &str, set: &[(&'static str, Value)]) -> Vec<(&'static str, Value)> {
    let mut row = vec![("tag", text(tag))];
    row.extend(set.iter().cloned());
    row
}

fn insert_types(o: &mut P2Out) {
    const T: &str = "p2_types";
    let cur = |o: &P2Out, t: &str| o.val(T, "cCur", t);
    let dec = |o: &P2Out, t: &str| o.val(T, "cDec", t);
    let date = |o: &P2Out, t: &str| o.val(T, "cDate", t);
    let guid = |o: &P2Out, t: &str| o.val(T, "cGuid", t);
    let rows: Vec<Vec<(&'static str, Value)>> = vec![
        types_row(
            "t1",
            &[
                ("cBool", Value::Bool(true)),
                ("cByte", Value::Byte(0)),
                ("cInt", Value::Int(i16::MIN)),
                ("cLong", Value::Long(i32::MIN)),
                ("cSingle", Value::Float(-1.5)),
                ("cDouble", Value::Double(-2.25e10)),
                ("cCur", cur(o, "-1234.5678")),
                ("cDate", date(o, "1899-12-29 18:00:00")),
                ("cGuid", guid(o, "{6F9619FF-8B86-D011-B42D-00C04FC964FF}")),
                ("cDec", dec(o, "-12345678901234.5678")),
                ("cText", text("h\u{e9}llo w\u{f6}rld \u{4e2d}\u{6587}")),
                ("cMemo", text("line1\r\nline2\ttab \\ end")),
                ("cOle", Value::Binary(bytes(40, 1))),
            ],
        ),
        types_row(
            "t2",
            &[
                ("cBool", Value::Bool(false)),
                ("cByte", Value::Byte(255)),
                ("cInt", Value::Int(i16::MAX)),
                ("cLong", Value::Long(i32::MAX)),
                ("cSingle", Value::Float(0.1)),
                ("cDouble", Value::Double(std::f64::consts::PI)),
                ("cCur", cur(o, "100.0001")),
                ("cDate", date(o, "2026-12-10 11:22:33")),
                ("cGuid", guid(o, "{00000000-0000-0000-0000-000000000001}")),
                ("cDec", dec(o, "0.0001")),
                ("cText", text(&letters(255, 3))),
                ("cMemo", text(&letters(1500, 4))),
                ("cOle", Value::Binary(bytes(3000, 2))),
            ],
        ),
        types_row(
            "t3",
            &[
                ("cBool", Value::Bool(true)),
                ("cLong", Value::Long(0)),
                ("cDouble", Value::Double(0.0)),
                ("cCur", cur(o, "5")),
                ("cDec", dec(o, "123.45")),
                ("cText", text(&"\u{e9}".repeat(255))),
                ("cMemo", text(&letters(10000, 5))),
                ("cOle", Value::Binary(bytes(20000, 3))),
            ],
        ),
        types_row("t4", &[]),
        types_row(
            "t5",
            &[
                ("cMemo", text(&letters(33, 6))),
                ("cOle", Value::Binary(bytes(65, 4))),
            ],
        ),
        types_row(
            "t6",
            &[
                ("cMemo", text(&letters(32, 7))),
                ("cOle", Value::Binary(bytes(64, 5))),
                ("cSingle", Value::Float(3.4e38)),
            ],
        ),
        // Inserted to be deleted again, with long values to leave behind.
        types_row(
            "d1",
            &[
                ("cText", text("d1")),
                ("cMemo", text(&letters(10000, 8))),
                ("cOle", Value::Binary(bytes(9000, 6))),
            ],
        ),
        types_row("d2", &[("cLong", Value::Long(2))]),
        types_row("d3", &[("cText", text("d3")), ("cMemo", text("small"))]),
    ];
    for r in rows {
        o.insert(T, &r);
    }
    let small: Vec<String> = ["d1", "d2", "d3", "seed2"].map(String::from).to_vec();
    o.delete(T, &small);
}

fn insert_empty(o: &mut P2Out, n: i32) {
    for i in 1..=n {
        o.insert(
            "p2_empty",
            &[("n", Value::Long(i)), ("s", text(&format!("r{i}")))],
        );
    }
}

fn ids(range: impl Iterator<Item = i32>) -> Vec<String> {
    range.map(|i| i.to_string()).collect()
}

fn update_cases(o: &mut P2Out) {
    // p2_keyed: names of 150..255 characters grow to 255 and move.
    for (i, id) in [3, 11, 19, 27, 35].into_iter().enumerate() {
        let key = id.to_string();
        let old = o.tables["p2_keyed"].rows[&key][1].clone();
        assert!(matches!(&old, Value::Text(t) if t.len() < 255), "id {id}");
        o.update_moving("p2_keyed", &key, &[("name", text(&letters(255, 10 + i)))]);
    }
    // Moved again: the row grows once more, so its old target is released.
    let note = text(&letters(200, 3));
    assert!(matches!(o.tables["p2_keyed"].rows["11"][2], Value::Null));
    o.update_moving("p2_keyed", "11", &[("note", note)]);
    o.update("p2_keyed", "40", &[("name", text("abc"))]);
    for (i, id) in [2, 4, 6, 8, 10].into_iter().enumerate() {
        let amt = o.val(
            "p2_keyed",
            "amt",
            ["-1.25", "0.0001", "99999.9999", "7", "-0.5"][i],
        );
        o.update("p2_keyed", &id.to_string(), &[("amt", amt)]);
    }
    for id in [20, 22] {
        assert!(matches!(
            o.tables["p2_keyed"].rows[&id.to_string()][2],
            Value::Null
        ));
        o.update_moving(
            "p2_keyed",
            &id.to_string(),
            &[("note", text(&letters(1500, id as usize)))],
        );
    }
    // p2_textkey
    for (i, code) in ["K005", "K010", "K015"].into_iter().enumerate() {
        o.update_moving("p2_textkey", code, &[("name", text(&letters(255, 20 + i)))]);
    }
    o.update_moving("p2_textkey", "K001", &[("note", text(&letters(100, 1)))]);
    o.update("p2_textkey", "K002", &[("note", text("short"))]);
    o.touch("p2_keyed", "3", "amt", o.val("p2_keyed", "amt", "777.25"));
    o.touch("p2_textkey", "K005", "note", text("touched\tby access"));
    // p2_empty has no index: a moved row can be deleted here.
    insert_empty(o, 20);
    o.update_moving("p2_empty", "5", &[("s", text(&letters(50, 1)))]);
    o.update_moving("p2_empty", "7", &[("s", text(&letters(50, 2)))]);
    o.delete("p2_empty", &["5".to_string()]);
}

/// `p2_varbin` of the p2v fixtures: `vb` is a Binary column stored
/// variable (the only Binary column in `p2_types` is fixed, which P2 refuses).
fn varbin_cases(o: &mut P2Out) {
    const T: &str = "p2_varbin";
    let vb = &o.tables[T].cols[o.tables[T].col("vb")];
    assert!(
        vb.col_type == ColumnType::Binary && !vb.is_fixed,
        "vb not variable Binary"
    );
    o.insert(
        T,
        &[("tag", text("w1")), ("vb", Value::Binary(bytes(1, 11)))],
    );
    o.insert(
        T,
        &[("tag", text("w2")), ("vb", Value::Binary(bytes(50, 12)))],
    );
    o.insert(T, &[("tag", text("w3"))]);
    o.insert(
        T,
        &[("tag", text("w4")), ("vb", Value::Binary(bytes(7, 13)))],
    );
    o.update_moving(T, "v1", &[("vb", Value::Binary(bytes(50, 14)))]);
    o.update_moving(T, "v2", &[("vb", Value::Binary(bytes(20, 15)))]);
    o.update(T, "v3", &[("vb", Value::Binary(bytes(5, 16)))]);
    o.update(T, "w3", &[("vb", Value::Null)]);
    o.delete(T, &["w4".to_string()]);
}

#[test]
fn varbin_fixture_writes_and_reads_back() {
    let dir = std::env::temp_dir().join(format!("jetdb-varbin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["p2v-jet4.mdb", "p2v-ace14.accdb"] {
        let src = fixture_path(f);
        if !src.exists() {
            println!("skipping {f}: not found");
            continue;
        }
        let mut o = P2Out::open(&src, f, &[("p2_varbin", "tag", None)]);
        varbin_cases(&mut o);
        o.finish(&dir);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The length of row 0 of page 1, the global usage map.
fn global_map_len(s: &mut WriteSession) -> usize {
    let page = s.reader.read_page_copy(1).unwrap();
    assert_eq!(page[0], 0x01);
    let row = parse_data_page(&page).slots[0];
    row.end - row.start
}

#[test]
#[ignore = "writes target/vm-p2/ for the VM check"]
fn emit_p2_vm_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("../../target/vm-p2");
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();
    let mut files = Vec::new();

    for (fixture, name) in [
        ("p2-jet4.mdb", "jet4-insert.mdb"),
        ("p2-ace14.accdb", "ace14-insert.accdb"),
    ] {
        let mut o = P2Out::open(&fixture_path(fixture), name, &p2_tables());
        insert_types(&mut o);
        insert_empty(&mut o, 300);
        let sixth = ids((1..=300).filter(|n| n % 6 == 0));
        assert_eq!(sixth.len(), 50);
        o.delete("p2_empty", &sixth);
        files.push(o.finish(&out));
    }

    let corpus = root.join("../../testdata/V2007/delTestV2007.accdb");
    if corpus.exists() {
        // `Table(a, b)` has no index; `a` is unique among its rows.
        let mut o = P2Out::open(&corpus, "ace12-insert.accdb", &[("Table", "a", None)]);
        for i in 1..=6 {
            o.insert(
                "Table",
                &[
                    ("a", text(&format!("ins{i}"))),
                    ("b", text(&format!("b{i}"))),
                ],
            );
        }
        o.delete("Table", &["ins2".to_string()]);
        o.update_moving("Table", "ins4", &[("b", text(&letters(50, 1)))]);
        files.push(o.finish(&out));
    } else {
        println!(
            "skipping ace12-insert.accdb: {} not found",
            corpus.display()
        );
    }

    for (fixture, name) in [
        ("p2-jet4.mdb", "jet4-update.mdb"),
        ("p2-ace14.accdb", "ace14-update.accdb"),
    ] {
        let mut o = P2Out::open(&fixture_path(fixture), name, &p2_tables());
        update_cases(&mut o);
        files.push(o.finish(&out));
    }

    let table1 = root.join("../../testdata/V2010/testV2010.accdb");
    if table1.exists() {
        // Table1: primary key on Text A, a second index on Text B; every
        // other column is set, none of them in an index.
        let t = "Table1";
        let mut o = P2Out::open(
            &table1,
            "ace14-table1.accdb",
            &[(t, "A", Some("PrimaryKey"))],
        );
        let set = [
            ("C", o.val(t, "C", "255")),
            ("D", o.val(t, "D", "-32768")),
            ("E", o.val(t, "E", "-7")),
            ("F", Value::Double(-0.125)),
            ("G", o.val(t, "G", "2026-12-10 18:30:00")),
            ("H", o.val(t, "H", "-12.3456")),
            ("I", Value::Bool(true)),
        ];
        o.update(t, "a", &set);
        o.update(t, "abcdefg", &[("E", Value::Long(1))]);
        o.touch(t, "abcdefg", "H", o.val(t, "H", "9.75"));
        files.push(o.finish(&out));
    } else {
        println!(
            "skipping ace14-table1.accdb: {} not found",
            table1.display()
        );
    }

    for (fixture, name) in [
        ("p2v-jet4.mdb", "jet4-varbin.mdb"),
        ("p2v-ace14.accdb", "ace14-varbin.accdb"),
    ] {
        let mut o = P2Out::open(&fixture_path(fixture), name, &[("p2_varbin", "tag", None)]);
        varbin_cases(&mut o);
        files.push(o.finish(&out));
    }

    for (fixture, name) in [
        ("p2-jet4.mdb", "jet4-grow.mdb"),
        ("p2-ace14.accdb", "ace14-grow.accdb"),
    ] {
        let mut o = P2Out::open(&fixture_path(fixture), name, &p2_tables());
        let before = global_map_len(&mut o.s);
        let big = types_row(
            "big",
            &[
                ("cLong", Value::Long(25)),
                ("cOle", Value::Binary(bytes(2_500_000, 9))),
            ],
        );
        o.insert("p2_types", &big);
        let after = global_map_len(&mut o.s);
        assert!(after > before, "{name}: global map {before} -> {after}");
        files.push(o.finish(&out));
    }

    let mut sums = String::new();
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy();
        writeln!(sums, "{}  {name}", sha256_hex(f)).unwrap();
        println!("{name}");
    }
    std::fs::write(out.join("sha256.txt"), sums).unwrap();
}

// -- P3 ----------------------------------------------------------------------
//
// `emit_p3_vm_outputs` writes `target/vm-p3/` for `scripts/vm/verify-p3.ps1`.
// Each output has a `.values.tsv` in the P2 format (seven tab-separated
// fields, `TSV_HEADER`) with the P2 kinds `value`, `count`, `absent` and
// these:
//
//   order  <table> <id col> -  <index> <id type> <groups>
//       Scanning the index in order (table-type recordset, `.Index`,
//       MoveFirst to EOF) lists the id column in this order. `groups` are
//       separated by `;`, the ids of one group (rows with equal key values,
//       NULL equal to NULL) by `,`. Before Compact the ties are in the order of
//       the rows' pointers (page, slot); after it (the pointers change) each
//       group is compared as a set. A group is listed in index order only:
//       a row IGNORE_NULLS leaves out of the index is not listed. The order is
//       computed from the rows' VALUES (`cmp_val`), never from `keys::encode`
//       or `index_entries`: Access scans OUR tree, so an expectation built
//       from our own encoding would be circular.
//   seek   <table> <id col> <id> <index> <id type> <Type:value|Type:value...>
//       Seek on the unique index with that key finds a row whose id is <id>.
//       Only keys with no NULL part (a repeated NULL part is no duplicate).
//   autonext <table> id - - - <id>
//       Access `AddNew` on the table gets exactly this AutoNumber; the script
//       deletes the probe row. It is the last AutoNumber we assigned + 1.
//
// `ace14-cli-keys.accdb` is made by the `jetdb edit` binary (not available to
// this test): the orchestrator runs, from the repo root,
//
//   cargo test -p jetdb --features write --lib -- --ignored emit_p3_vm_outputs
//   cd target/vm-p3
//   jetdb edit ../../crates/jetdb/tests/write-fixtures/p3-ace14.accdb -o 1.accdb \
//       insert -t k_auto --set n=9001 --set d="2031-05-06 07:08:09" --set m=9001.5 \
//       --set b=1 --set f=0.25 --set s=0.5 --set bt=9 --set si=4
//   jetdb edit 1.accdb -o 2.accdb update -t k_auto --where id=3 --set n=9002
//   jetdb edit 2.accdb -o ace14-cli-keys.accdb delete -t k_auto --where id=8
//   rm 1.accdb 2.accdb
//   sha256sum ace14-cli-keys.accdb >> sha256.txt     # shasum -a 256 on macOS
//
// The test writes that file's `.values.tsv` from a session that makes the same
// three edits (its own output is a scratch copy, not listed in sha256.txt).

/// `(table, identity column)` of every `k_*` table.
const K_TABLES: [(&str, &str); 9] = [
    ("k_auto_noidx", "id"),
    ("k_auto", "id"),
    ("k_wide", "k"),
    ("k_empty", "id"),
    ("k_guid", "g"),
    ("k_guidauto", "id"),
    ("k_random", "id"),
    ("k_rel_parent", "id"),
    ("k_rel_child", "id"),
];

/// The Long AutoNumber tables that get inserts.
const AUTO_TABLES: [&str; 2] = ["k_auto_noidx", "k_auto"];

/// Value lines of a table with this many rows or more are capped.
const VALUE_CAP: usize = 30;
/// Absent lines per table are capped.
const ABSENT_CAP: usize = 60;

/// A Currency value of `scaled` ten-thousandths.
fn money(scaled: i128) -> Value {
    let a = scaled.unsigned_abs();
    let sign = if scaled < 0 { "-" } else { "" };
    Value::Money(format!("{sign}{}.{:04}", a / 10_000, a % 10_000))
}

fn money_scaled(s: &str) -> i128 {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int, frac) = rest.split_once('.').unwrap_or((rest, ""));
    let frac = format!("{frac:0<4}");
    let v = int.parse::<i128>().unwrap() * 10_000 + frac[..4].parse::<i128>().unwrap();
    if neg {
        -v
    } else {
        v
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A Date/Time value, the double `DateTime.ToOADate` gives for the same
/// instant (milliseconds over 86 400 000), so that PowerShell's `[DateTime]`
/// built from the text of the value seeks the very same key. Before
/// 1899-12-30 only midnight (OLE dates there are negative days, the time of
/// day counts upwards from the day's own number).
fn date(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Value {
    let days = days_from_civil(y, mo, d) + 25_569;
    let secs = h * 3600 + mi * 60 + s;
    assert!(days >= 0 || secs == 0, "{y}-{mo}-{d} has a time of day");
    Value::Timestamp((days * 86_400_000 + secs * 1000) as f64 / 86_400_000.0)
}

fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Value {
    Value::Guid(format!(
        "{{{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]
    ))
}

/// The order of two values of one column as Access orders them in an index:
/// NULL first, then by value (booleans false first, GUIDs by their canonical
/// text, which is the order of the big-endian Data1..Data4 bytes).
fn cmp_val(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering::{Equal, Greater, Less};
    use Value::*;
    let f = |x: f64, y: f64| {
        assert!(!x.is_nan() && !y.is_nan());
        assert!(x != 0.0 || x.is_sign_positive(), "-0.0 in a key");
        x.partial_cmp(&y).unwrap()
    };
    match (a, b) {
        (Null, Null) => Equal,
        (Null, _) => Less,
        (_, Null) => Greater,
        // Access holds Yes as -1, so an ascending Yes/No index lists Yes first (VM run 2026-12-11).
        (Bool(x), Bool(y)) => y.cmp(x),
        (Byte(x), Byte(y)) => x.cmp(y),
        (Int(x), Int(y)) => x.cmp(y),
        (Long(x), Long(y)) => x.cmp(y),
        (Float(x), Float(y)) => f(f64::from(*x), f64::from(*y)),
        (Double(x), Double(y)) | (Timestamp(x), Timestamp(y)) => f(*x, *y),
        (Money(x), Money(y)) => money_scaled(x).cmp(&money_scaled(y)),
        (Guid(x), Guid(y)) => x.to_uppercase().cmp(&y.to_uppercase()),
        (x, y) => panic!("no order of {x:?} and {y:?}"),
    }
}

/// The key columns of `idx`: `(position in the row, ascending)`.
fn index_cols(def: &crate::table::TableDef, idx: &crate::table::IndexDef) -> Vec<(usize, bool)> {
    idx.columns
        .iter()
        .map(|c| {
            let pos = def
                .columns
                .iter()
                .position(|d| d.col_num == c.col_num)
                .unwrap();
            (pos, c.order == crate::table::IndexColumnOrder::Ascending)
        })
        .collect()
}

/// The rows of an index in index order as groups of ids (rows with equal key
/// values), ties in the order of the row pointers.
fn expected_order(
    def: &crate::table::TableDef,
    idx: &crate::table::IndexDef,
    rows: &[(RowId, Vec<Value>)],
    id_col: usize,
) -> Vec<Vec<String>> {
    use std::cmp::Ordering::Equal;
    let cols = index_cols(def, idx);
    let ignore_nulls = idx.flags & crate::format::index_flags::IGNORE_NULLS != 0;
    let mut kept: Vec<&(RowId, Vec<Value>)> = rows
        .iter()
        .filter(|(_, r)| !(ignore_nulls && cols.iter().all(|&(c, _)| matches!(r[c], Value::Null))))
        .collect();
    let by_key = |a: &Vec<Value>, b: &Vec<Value>| {
        for &(c, asc) in &cols {
            let o = cmp_val(&a[c], &b[c]);
            let o = if asc { o } else { o.reverse() };
            if o != Equal {
                return o;
            }
        }
        Equal
    };
    kept.sort_by(|a, b| by_key(&a.1, &b.1).then(a.0.cmp(&b.0)));
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut prev: Option<&Vec<Value>> = None;
    for (_, r) in kept {
        let tie = prev.is_some_and(|p| by_key(p, r) == Equal);
        if !tie {
            groups.push(Vec::new());
        }
        groups.last_mut().unwrap().push(render(&r[id_col]));
        prev = Some(r);
    }
    groups
}

/// The level of the root of the index `table`.`index` in `file`.
fn root_level(file: &Path, table: &str, index: &str) -> u8 {
    let mut reader = PageReader::open(file).unwrap();
    let def = {
        let catalog = read_catalog(&mut reader).unwrap();
        let entry = find_table(&catalog, table).unwrap();
        read_table_def(&mut reader, table, entry.table_page).unwrap()
    };
    let n = def.indexes.iter().position(|i| i.name == index).unwrap();
    let rep = super::super::fsck(&mut reader).unwrap();
    let root = rep.index_scopes[&(table.to_string(), n as u16)].root;
    reader.read_page_copy(root).unwrap()[26]
}

/// One output of P3: a session over a P3 fixture and a record of what the
/// edits did, from which `finish` writes the values file.
struct P3Out {
    name: String,
    s: WriteSession,
    /// Rows inserted or key-updated (get `value` lines).
    changed: BTreeMap<String, Vec<RowId>>,
    /// Ids of deleted rows, as rendered.
    absent: BTreeMap<String, Vec<String>>,
    /// The last AutoNumber assigned to each table by us.
    last_auto: BTreeMap<String, i32>,
}

impl P3Out {
    fn open(fixture: &str, name: &str) -> Self {
        let s = WriteSession::open(fixture_path(fixture)).unwrap_or_else(|e| panic!("{name}: {e}"));
        Self {
            name: name.into(),
            s,
            changed: BTreeMap::new(),
            absent: BTreeMap::new(),
            last_auto: BTreeMap::new(),
        }
    }

    fn id_col(table: &str) -> &'static str {
        K_TABLES.iter().find(|t| t.0 == table).unwrap().1
    }

    fn id_pos(&mut self, table: &str) -> usize {
        let def = self.s.table_def(table).unwrap();
        def.columns
            .iter()
            .position(|c| c.name == Self::id_col(table))
            .unwrap()
    }

    fn insert(&mut self, table: &str, vals: &[(&str, Value)]) -> RowId {
        let id = self
            .s
            .insert(table, vals)
            .unwrap_or_else(|e| panic!("{}: insert into {table}: {e}", self.name));
        self.changed.entry(table.into()).or_default().push(id);
        if AUTO_TABLES.contains(&table) {
            let pos = self.id_pos(table);
            let row = self
                .s
                .rows(table)
                .unwrap()
                .into_iter()
                .find(|r| r.0 == id)
                .unwrap();
            let Value::Long(n) = row.1[pos] else {
                panic!("{table}: AutoNumber {:?}", row.1[pos])
            };
            let last = self.last_auto.entry(table.into()).or_insert(0);
            assert!(
                n > *last,
                "{}: {table} AutoNumber {n} after {last}",
                self.name
            );
            *last = n;
        }
        id
    }

    /// The id of the live row of `table` whose id column renders as `key`.
    fn find(&mut self, table: &str, key: &str) -> RowId {
        let pos = self.id_pos(table);
        let ids: Vec<RowId> = self
            .s
            .rows(table)
            .unwrap()
            .into_iter()
            .filter(|(_, r)| render(&r[pos]) == key)
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids.len(), 1, "{}: {table} id {key}", self.name);
        ids[0]
    }

    fn update(&mut self, table: &str, key: &str, set: &[(&str, Value)]) {
        let id = self.find(table, key);
        let n = self
            .s
            .update(table, &[id], set)
            .unwrap_or_else(|e| panic!("{}: update {table} {key}: {e}", self.name));
        assert_eq!(n, 1);
        self.changed.entry(table.into()).or_default().push(id);
    }

    /// Delete the rows for which `pred(position among the live rows, row)`.
    fn delete_where(&mut self, table: &str, pred: impl Fn(usize, &[Value]) -> bool) -> usize {
        let pos = self.id_pos(table);
        let rows = self.s.rows(table).unwrap();
        let (mut ids, mut keys) = (Vec::new(), Vec::new());
        for (i, (id, r)) in rows.iter().enumerate() {
            if pred(i, r) {
                ids.push(*id);
                keys.push(render(&r[pos]));
            }
        }
        assert!(
            !ids.is_empty(),
            "{}: nothing to delete in {table}",
            self.name
        );
        assert_eq!(self.s.delete(table, &ids).unwrap(), ids.len());
        if let Some(ch) = self.changed.get_mut(table) {
            ch.retain(|c| !ids.contains(c));
        }
        self.absent.entry(table.into()).or_default().extend(keys);
        ids.len()
    }

    fn delete_keys(&mut self, table: &str, keys: &[&str]) {
        let pos = self.id_pos(table);
        let n = self.delete_where(table, |_, r| keys.contains(&render(&r[pos]).as_str()));
        assert_eq!(n, keys.len(), "{}: {table} {keys:?}", self.name);
    }

    /// Value lines for `n` rows spread over the live rows of `table`.
    fn watch(&mut self, table: &str, n: usize) {
        let rows = self.s.rows(table).unwrap();
        let step = (rows.len() / n).max(1);
        let ids: Vec<RowId> = rows.iter().step_by(step).take(n).map(|r| r.0).collect();
        self.changed.entry(table.into()).or_default().extend(ids);
    }

    /// The lines of the values file, from the rows as they are now.
    fn lines(&mut self) -> Vec<String> {
        let mut out = vec![TSV_HEADER.to_string()];
        let mut tail = Vec::new();
        for (table, id_name) in K_TABLES {
            let def = self.s.table_def(table).unwrap();
            let rows = self.s.rows(table).unwrap();
            let idp = self.id_pos(table);
            let idty = type_name(def.columns[idp].col_type);
            let by_ptr: BTreeMap<RowId, &Vec<Value>> = rows.iter().map(|(i, r)| (*i, r)).collect();
            let mut live: Vec<RowId> = self.changed.get(table).cloned().unwrap_or_default();
            live.sort();
            live.dedup();
            live.retain(|i| by_ptr.contains_key(i));
            if rows.len() >= 1000 {
                live.truncate(VALUE_CAP);
            }
            for id in live {
                let row = by_ptr[&id];
                for (c, v) in def.columns.iter().zip(row.iter()) {
                    out.push(format!(
                        "value\t{table}\t{id_name}\t{}\t{}\t{}\t{}",
                        render(&row[idp]),
                        c.name,
                        type_name(c.col_type),
                        render(v)
                    ));
                }
            }
            out.push(format!("count\t{table}\t-\t-\t-\t-\t{}", rows.len()));
            let mut gone = self.absent.get(table).cloned().unwrap_or_default();
            gone.sort();
            for key in gone.iter().take(ABSENT_CAP) {
                out.push(format!("absent\t{table}\t{id_name}\t{key}\t-\t-\t-"));
            }
            for idx in def.indexes.iter().filter(|i| i.index_type != 2) {
                let cols = index_cols(&def, idx);
                let groups = expected_order(&def, idx, &rows, idp);
                let list = if groups.is_empty() {
                    "-".to_string()
                } else {
                    groups
                        .iter()
                        .map(|g| g.join(","))
                        .collect::<Vec<_>>()
                        .join(";")
                };
                tail.push(format!(
                    "order\t{table}\t{id_name}\t-\t{}\t{idty}\t{list}",
                    idx.name
                ));
                let unique = idx.flags & crate::format::index_flags::UNIQUE != 0
                    || idx.index_type == crate::format::index_type::PRIMARY;
                if !unique {
                    continue;
                }
                for (_, r) in &rows {
                    if cols.iter().any(|&(c, _)| matches!(r[c], Value::Null)) {
                        continue;
                    }
                    let key: Vec<String> = cols
                        .iter()
                        .map(|&(c, _)| {
                            format!("{}:{}", type_name(def.columns[c].col_type), render(&r[c]))
                        })
                        .collect();
                    tail.push(format!(
                        "seek\t{table}\t{id_name}\t{}\t{}\t{idty}\t{}",
                        render(&r[idp]),
                        idx.name,
                        key.join("|")
                    ));
                }
            }
            if let Some(last) = self.last_auto.get(table) {
                tail.push(format!(
                    "autonext\t{table}\t{id_name}\t-\t-\t-\t{}",
                    last + 1
                ));
            }
        }
        out.extend(tail);
        out
    }

    /// Saves through `save`, writes the values file next to the output, checks
    /// it against the plain reader and prints what it holds. `dir` gets the
    /// output unless `values_only`, where the output goes to a scratch
    /// directory below it (the file is made by another program).
    fn finish(mut self, dir: &Path, values_only: bool) -> Option<PathBuf> {
        let scratch = dir.join("scratch");
        let target = if values_only {
            std::fs::create_dir_all(&scratch).unwrap();
            scratch.clone()
        } else {
            dir.to_path_buf()
        };
        let dest = target.join(&self.name);
        self.s
            .save(&dest, false)
            .unwrap_or_else(|e| panic!("{}: save: {e:?}", self.name));
        let mut tsv = self.lines().join("\n");
        tsv.push('\n');
        std::fs::write(dir.join(format!("{}.values.tsv", self.name)), &tsv).unwrap();
        check_tsv(&dest, &tsv);
        check_p3_lines(&dest, &tsv);
        let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
        for l in tsv.lines().skip(1) {
            *kinds.entry(l.split('\t').next().unwrap()).or_default() += 1;
        }
        println!(
            "{}: {} bytes, lines {kinds:?}",
            self.name,
            std::fs::metadata(&dest).unwrap().len()
        );
        if values_only {
            std::fs::remove_dir_all(&scratch).unwrap();
            None
        } else {
            Some(dest)
        }
    }
}

/// The `order`, `seek` and `autonext` lines of `tsv` against what the plain
/// reader finds in `file` (which reads the rows, never an index): every
/// order lists exactly the rows its index holds, every seek line names a row
/// with those key values, and a unique index has a seek line for each row
/// without a NULL key part.
fn check_p3_lines(file: &Path, tsv: &str) {
    let name = file.file_name().unwrap().to_string_lossy().to_string();
    let mut reader = PageReader::open(file).unwrap();
    let catalog = read_catalog(&mut reader).unwrap();
    let mut seeks: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut orders = 0;
    for line in tsv.lines().skip(1) {
        let f: Vec<&str> = line.split('\t').collect();
        if !matches!(f[0], "order" | "seek" | "autonext") {
            continue;
        }
        let table = f[1];
        let entry = find_table(&catalog, table).unwrap();
        let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
        let rows = read_table_rows(&mut reader, &def).unwrap().rows;
        let idp = def.columns.iter().position(|c| c.name == f[2]).unwrap();
        if f[0] == "autonext" {
            let want: i32 = f[6].parse().unwrap();
            assert!(
                rows.iter()
                    .all(|r| matches!(r[idp], Value::Long(n) if n < want)),
                "{name}: {line}"
            );
            continue;
        }
        let idx = def.indexes.iter().find(|i| i.name == f[4]).unwrap();
        let cols = index_cols(&def, idx);
        if f[0] == "order" {
            orders += 1;
            let ignore = idx.flags & crate::format::index_flags::IGNORE_NULLS != 0;
            let want: BTreeSet<String> = rows
                .iter()
                .filter(|r| !(ignore && cols.iter().all(|&(c, _)| matches!(r[c], Value::Null))))
                .map(|r| render(&r[idp]))
                .collect();
            let listed: Vec<&str> = if f[6] == "-" {
                Vec::new()
            } else {
                f[6].split([';', ',']).collect()
            };
            let got: BTreeSet<String> = listed.iter().map(|s| s.to_string()).collect();
            assert_eq!(listed.len(), got.len(), "{name}: {table} {} twice", f[4]);
            assert!(got == want, "{name}: {table} {}: rows differ", f[4]);
            continue;
        }
        let hits: Vec<&Vec<Value>> = rows.iter().filter(|r| render(&r[idp]) == f[3]).collect();
        assert_eq!(hits.len(), 1, "{name}: {line}");
        let parts: Vec<&str> = f[6].split('|').collect();
        assert_eq!(parts.len(), cols.len(), "{name}: {line}");
        for (&(c, _), part) in cols.iter().zip(parts) {
            let want = format!(
                "{}:{}",
                type_name(def.columns[c].col_type),
                render(&hits[0][c])
            );
            assert_eq!(part, want, "{name}: {line}");
        }
        seeks
            .entry((table.to_string(), f[4].to_string()))
            .or_default()
            .insert(f[3].to_string());
    }
    // Every row without a NULL key part is sought, in each unique index.
    for ((table, index), ids) in &seeks {
        let entry = find_table(&catalog, table).unwrap();
        let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
        let rows = read_table_rows(&mut reader, &def).unwrap().rows;
        let idx = def.indexes.iter().find(|i| &i.name == index).unwrap();
        let cols = index_cols(&def, idx);
        let n = rows
            .iter()
            .filter(|r| cols.iter().all(|&(c, _)| !matches!(r[c], Value::Null)))
            .count();
        assert_eq!(ids.len(), n, "{name}: seeks of {table} {index}");
    }
    assert!(orders > 0, "{name}: no order line");
}

// The edits of the P3 outputs.

/// One `k_auto` row to insert: `(n, d, m in ten-thousandths, b, f, s, bt, si)`.
type AutoRow = (
    Option<i32>,
    Option<Value>,
    Option<i128>,
    bool,
    f64,
    f32,
    u8,
    i16,
);

fn auto_set(r: &AutoRow) -> Vec<(&'static str, Value)> {
    vec![
        ("n", r.0.map_or(Value::Null, Value::Long)),
        ("d", r.1.clone().unwrap_or(Value::Null)),
        ("m", r.2.map_or(Value::Null, money)),
        ("b", Value::Bool(r.3)),
        ("f", Value::Double(r.4)),
        ("s", Value::Float(r.5)),
        ("bt", Value::Byte(r.6)),
        ("si", Value::Int(r.7)),
    ]
}

/// The `i`th inserted `k_auto` row: the first ones are the shapes a key
/// encoding can get wrong, the rest vary every column.
fn auto_row(i: usize) -> AutoRow {
    let ii = i as i64;
    match i {
        0 => (
            Some(i32::MIN),
            Some(date(1000, 1, 1, 0, 0, 0)),
            Some(i128::from(i64::MIN)),
            false,
            -1.7976931348623157e308,
            -3.4e38,
            0,
            i16::MIN,
        ),
        1 => (
            Some(i32::MAX),
            Some(date(9999, 12, 31, 0, 0, 0)),
            Some(i128::from(i64::MAX)),
            true,
            1.7976931348623157e308,
            3.4e38,
            255,
            i16::MAX,
        ),
        2 => (
            Some(0),
            Some(Value::Timestamp(0.0)),
            Some(0),
            false,
            0.0,
            0.0,
            0,
            0,
        ),
        // The all-null (n, d) key, three times, and IGNORE_NULLS ix_n skips them.
        3 => (None, None, Some(30_000), true, 0.5, 0.5, 1, 1),
        4 => (None, None, Some(-30_000), true, 0.25, 0.25, 2, 2),
        5 => (None, None, Some(50_001), false, 1.5, 1.5, 3, 3),
        // The same partial null key, twice on each side.
        6 => (Some(7000), None, Some(60_000), true, 2.5, 2.5, 4, 4),
        7 => (Some(7000), None, Some(70_000), false, 3.5, 3.5, 5, 5),
        8 => (
            None,
            Some(date(2150, 6, 15, 8, 30, 0)),
            Some(80_000),
            true,
            4.5,
            4.5,
            6,
            6,
        ),
        9 => (
            None,
            Some(date(2150, 6, 15, 8, 30, 0)),
            None,
            false,
            5.5,
            5.5,
            7,
            7,
        ),
        // m = 2001, 2002, 2003: shifted up by one in `k_auto_cases`.
        10..=12 => (
            Some(-5),
            Some(date(1850, 3, 4 + ii, 0, 0, 0)),
            Some(i128::from(2000 + ii - 9) * 10_000),
            true,
            -0.5,
            -0.5,
            8,
            -1,
        ),
        _ => {
            let d = if i.is_multiple_of(13) {
                None
            } else {
                let y = 1700 + (ii * 53) % 600;
                let time = if y < 1900 {
                    (0, 0, 0)
                } else {
                    (ii % 24, ii % 60, ii % 59)
                };
                Some(date(y, 1 + ii % 12, 1 + ii % 28, time.0, time.1, time.2))
            };
            let n = if i.is_multiple_of(13) {
                Some(7000)
            } else if i % 6 == 3 {
                None
            } else {
                Some(((ii * 37) % 11 * 100 - 300) as i32)
            };
            let abs = 1_000_000 + i128::from(ii) * 12_345_678;
            let m = if i.is_multiple_of(9) {
                None
            } else if i % 2 == 1 {
                Some(-abs)
            } else {
                Some(abs)
            };
            let f = [-1.5, 0.0, 2.5e-3, 123_456.789, -9.9e10][i % 5];
            let s = [-0.125f32, 1e-30, 7.5, 0.0, -3.0e10][i % 5];
            (
                n,
                d,
                m,
                !i.is_multiple_of(3),
                f,
                s,
                (ii * 29 % 256) as u8,
                ((ii * 1531) % 65_536 - 32_768) as i16,
            )
        }
    }
}

/// `n` inserts into `k_auto`, 3 into `k_auto_noidx`, then the deletes and
/// key updates. `full`: all of the cases; else the first `n` inserts and 3
/// deletes.
fn k_auto_cases(o: &mut P3Out, n: usize, full: bool) {
    for i in 0..n {
        let id = o.insert("k_auto", &auto_set(&auto_row(i)));
        let want = 51 + i as u32;
        let pos = o.id_pos("k_auto");
        let got =
            o.s.rows("k_auto")
                .unwrap()
                .into_iter()
                .find(|r| r.0 == id)
                .unwrap()
                .1[pos]
                .clone();
        assert_eq!(got, Value::Long(want as i32), "{}: AutoNumber", o.name);
    }
    for i in 1..=3 {
        o.insert("k_auto_noidx", &[("t", text(&format!("noidx {i}")))]);
    }
    if !full {
        o.delete_keys("k_auto", &["7", "13", "52"]);
        return;
    }
    // Ten deletes, five seed rows and five of ours (never the last).
    o.delete_keys(
        "k_auto",
        &["7", "13", "21", "29", "37", "66", "71", "75", "80", "86"],
    );
    o.delete_keys("k_auto_noidx", &["12"]);
    // Key updates. m of the rows with ids 61..=63 is 2001..=2003: shifted up
    // by one, highest first, so that no step meets an equal key.
    o.update("k_auto", "63", &[("m", money(2004 * 10_000))]);
    o.update("k_auto", "62", &[("m", money(2003 * 10_000))]);
    o.update("k_auto", "61", &[("m", money(2002 * 10_000))]);
    // The composite (n, d DESC): one part of a partial null key, the other.
    o.update("k_auto", "57", &[("n", Value::Long(7001))]);
    o.update("k_auto", "58", &[("d", date(2101, 1, 1, 0, 0, 0))]);
    // Seed rows: n (ix_n, ix_nd), d to NULL, m to NULL, si (ix_si), m.
    o.update("k_auto", "5", &[("n", Value::Long(9999))]);
    o.update("k_auto", "6", &[("d", Value::Null)]);
    o.update("k_auto", "9", &[("m", Value::Null)]);
    o.update("k_auto", "11", &[("si", Value::Int(32_000))]);
    o.update("k_auto", "3", &[("m", money(77_777_777))]);
}

/// `n` more rows in `k_wide`, keys scattered between and beyond the seed's.
fn k_wide_insert(o: &mut P3Out, n: i64) {
    for j in 0..n {
        let jj = (j * 7919) % n;
        let (c1, c2, c3) = match j {
            0 => (-1e300, 0.0, 0.0),
            1 => (1e300, -1.5, 1e-200),
            _ => (
                (jj % 97) as f64 + 0.5,
                ((jj / 3) % 89) as f64 * 1.5 - 20.0,
                (jj % 83) as f64 - 40.25,
            ),
        };
        o.insert(
            "k_wide",
            &[
                ("c1", Value::Double(c1)),
                ("c2", Value::Double(c2)),
                ("c3", Value::Double(c3)),
                ("c4", Value::Double((jj % 79) as f64 / 8.0)),
                ("c5", Value::Double((jj % 73) as f64 * -2.0 + 0.5)),
                ("c6", Value::Double((jj % 71) as f64)),
                ("c7", Value::Double((jj % 67) as f64 + 0.125)),
                ("c8", Value::Double((jj % 61) as f64 - 0.5)),
                ("k", Value::Long(10_000 + jj as i32)),
            ],
        );
    }
}

fn k_empty_cases(o: &mut P3Out, n: i32) {
    for j in 0..n {
        let id = (j * 37) % n * 3 - 20;
        o.insert("k_empty", &[("id", Value::Long(id)), ("v", Value::Long(j))]);
    }
}

fn k_guid_cases(o: &mut P3Out) {
    // Differences in each of Data1's bytes (a byte order mistake shows), the
    // sign bit, and in Data2..Data4.
    let new = [
        (0x0000_0001, 0x0000, 0x0000, [0; 8]),
        (0x0100_0000, 0x0000, 0x0000, [0; 8]),
        (0x0001_0000, 0x0000, 0x0000, [0; 8]),
        (0xFFFF_FFFF, 0xFFFF, 0xFFFF, [0xFF; 8]),
        (0x8000_0000, 0x0001, 0x0100, [0x01, 0, 0, 0, 0, 0, 0, 0xFE]),
        (0x7FFF_FFFF, 0x0100, 0x0001, [0x80, 0, 0, 0, 0, 0, 0, 0x01]),
        (
            0x0000_1F00,
            0x1234,
            0x4321,
            [0x80, 0, 0, 0, 0, 0, 0x12, 0x34],
        ),
        (
            0x0000_001F,
            0x1234,
            0x4321,
            [0x80, 0, 0, 0, 0, 0, 0x12, 0x34],
        ),
        (
            0x0000_1F00,
            0x3412,
            0x4321,
            [0x80, 0, 0, 0, 0, 0, 0x12, 0x34],
        ),
        (
            0x1234_5678,
            0x9ABC,
            0xDEF0,
            [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0],
        ),
    ];
    for (i, (d1, d2, d3, d4)) in new.into_iter().enumerate() {
        o.insert(
            "k_guid",
            &[
                ("g", guid(d1, d2, d3, d4)),
                ("v", Value::Long(100 + i as i32)),
            ],
        );
    }
    // Three seed rows and two of ours.
    let ours: Vec<String> = [3, 6].map(|i| render(&guid_at(&new, i))).to_vec();
    let seed_pos = [2usize, 11, 17];
    let pos = o.id_pos("k_guid");
    let seed_keys: Vec<String> =
        o.s.rows("k_guid")
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(i, _)| seed_pos.contains(i))
            .map(|(_, r)| render(&r.1[pos]))
            .collect();
    assert_eq!(seed_keys.len(), 3);
    let keys: Vec<&str> = seed_keys.iter().chain(&ours).map(String::as_str).collect();
    o.delete_keys("k_guid", &keys);
}

fn guid_at(list: &[(u32, u16, u16, [u8; 8])], i: usize) -> Value {
    let (a, b, c, d) = list[i];
    guid(a, b, c, d)
}

/// The edits `jetdb edit` makes for `ace14-cli-keys.accdb`, as the texts of
/// the command lines (see the comment above).
fn cli_cases(o: &mut P3Out) {
    fn parsed(o: &mut P3Out, c: &str, text: &str) -> Value {
        let def = o.s.table_def("k_auto").unwrap();
        let col = def.columns.iter().find(|d| d.name == c).unwrap();
        parse_value(col, text).unwrap()
    }
    let mut vals: Vec<(&str, Value)> = Vec::new();
    for (c, t) in [
        ("n", "9001"),
        ("d", "2031-05-06 07:08:09"),
        ("m", "9001.5"),
        ("b", "1"),
        ("f", "0.25"),
        ("s", "0.5"),
        ("bt", "9"),
        ("si", "4"),
    ] {
        let v = parsed(o, c, t);
        vals.push((c, v));
    }
    o.insert("k_auto", &vals);
    let n = parsed(o, "n", "9002");
    o.update("k_auto", "3", &[("n", n)]);
    o.delete_keys("k_auto", &["8"]);
}

#[test]
#[ignore = "writes target/vm-p3/ for the VM check"]
fn emit_p3_vm_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("../../target/vm-p3");
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();
    let mut files = Vec::new();

    for (fixture, name) in [
        ("p3-jet4.mdb", "jet4-keys.mdb"),
        ("p3-ace14.accdb", "ace14-keys.accdb"),
    ] {
        let level_before = root_level(&fixture_path(fixture), "k_wide", "pk_wide");
        let mut o = P3Out::open(fixture, name);
        k_auto_cases(&mut o, 40, true);
        k_wide_insert(&mut o, 2000);
        k_empty_cases(&mut o, 20);
        k_guid_cases(&mut o);
        let dest = o.finish(&out, false).unwrap();
        let level_after = root_level(&dest, "k_wide", "pk_wide");
        println!("{name}: k_wide root level {level_before} -> {level_after} (5000 rows)");
        files.push(dest);
    }

    for (fixture, name) in [
        ("p3-jet4.mdb", "jet4-shrink.mdb"),
        ("p3-ace14.accdb", "ace14-shrink.accdb"),
    ] {
        let mut o = P3Out::open(fixture, name);
        let n = o.delete_where("k_wide", |i, _| i % 10 != 0);
        assert_eq!(n, 2700);
        o.watch("k_wide", 20);
        let dest = o.finish(&out, false).unwrap();
        println!(
            "{name}: k_wide root level {} (300 rows)",
            root_level(&dest, "k_wide", "pk_wide")
        );
        files.push(dest);
    }

    let mut o = P3Out::open("p3-ace12.accdb", "ace12-keys.accdb");
    k_auto_cases(&mut o, 10, false);
    k_wide_insert(&mut o, 200);
    files.push(o.finish(&out, false).unwrap());

    let mut o = P3Out::open("p3-ace14.accdb", "ace14-cli-keys.accdb");
    cli_cases(&mut o);
    assert!(o.finish(&out, true).is_none());

    let mut sums = String::new();
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy();
        writeln!(sums, "{}  {name}", sha256_hex(f)).unwrap();
    }
    std::fs::write(out.join("sha256.txt"), sums).unwrap();
}
