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
            assert!(matches!(kind, "seek" | "touch"), "{name}: {line:?}");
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
