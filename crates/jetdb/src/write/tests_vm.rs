//! Output files for the Access VM checks, each the product of `save`: those
//! of `scripts/vm/verify.ps1` (`append_empty_data_page`, `target/vm-p1/`) and
//! those of `scripts/vm/verify-p2.ps1` (`insert`, `update`, `delete`,
//! `target/vm-p2/`, with a `.values.tsv` of what Access must find in each).
//! Run with `--ignored`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
    let mut by_key: BTreeMap<(String, usize), HashMap<String, Vec<usize>>> = BTreeMap::new();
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
                matches!(
                    kind,
                    "seek" | "touch" | "order" | "autonext" | "textorder" | "mutins"
                ),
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
        let by_key = by_key.entry((table.to_string(), ki)).or_insert_with(|| {
            let mut m: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, r) in rows.iter().enumerate() {
                m.entry(render(&r[ki])).or_default().push(i);
            }
            m
        });
        let hits: Vec<&Vec<Value>> = by_key
            .get(f[3])
            .map_or(Vec::new(), |v| v.iter().map(|&i| &rows[i]).collect());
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
// P3b (`emit_p3b_vm_outputs`, below) adds Text key parts to `seek`, and the
// kinds `textorder` (instead of `order` for an index with a Text column) and
// `mutins`; their format is described there.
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
    /// `(table, identity column)` of the tables that get lines.
    tables: Vec<(&'static str, &'static str)>,
    /// Every changed row gets `value` lines (else a table of 1 000 rows or
    /// more gets `VALUE_CAP`).
    uncapped: bool,
    /// `(table, column, value)` of the `mutins` lines.
    mutins: Vec<(String, String, String)>,
}

impl P3Out {
    fn open(fixture: &str, name: &str) -> Self {
        let s = WriteSession::open(fixture_path(fixture)).unwrap_or_else(|e| panic!("{name}: {e}"));
        Self::over(s, name, K_TABLES.to_vec())
    }

    /// An output made from `s`, with lines for `tables`.
    fn over(s: WriteSession, name: &str, tables: Vec<(&'static str, &'static str)>) -> Self {
        Self {
            name: name.into(),
            s,
            changed: BTreeMap::new(),
            absent: BTreeMap::new(),
            last_auto: BTreeMap::new(),
            tables,
            uncapped: false,
            mutins: Vec::new(),
        }
    }

    fn id_col(&self, table: &str) -> &'static str {
        self.tables.iter().find(|t| t.0 == table).unwrap().1
    }

    fn id_pos(&mut self, table: &str) -> usize {
        let def = self.s.table_def(table).unwrap();
        let id = self.id_col(table);
        def.columns.iter().position(|c| c.name == id).unwrap()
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
        self.update_row(table, id, set);
    }

    /// Update the row `id` (which the caller found in one pass over the rows).
    fn update_row(&mut self, table: &str, id: RowId, set: &[(&str, Value)]) {
        let n = self
            .s
            .update(table, &[id], set)
            .unwrap_or_else(|e| panic!("{}: update {table} {id:?}: {e}", self.name));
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

    /// The `seek` lines of `idx`, if it is unique: one per row without a NULL
    /// key part (`seek_stride`).
    fn push_seeks(
        &self,
        tail: &mut Vec<String>,
        def: &crate::table::TableDef,
        idx: &crate::table::IndexDef,
        rows: &[(RowId, Vec<Value>)],
        idp: usize,
    ) {
        let unique = idx.flags & crate::format::index_flags::UNIQUE != 0
            || idx.index_type == crate::format::index_type::PRIMARY;
        if !unique {
            return;
        }
        let cols = index_cols(def, idx);
        let idty = type_name(def.columns[idp].col_type);
        let (table, id_name) = (&def.name, &def.columns[idp].name);
        let stride = seek_stride(def, &cols, rows.len());
        let sought = rows
            .iter()
            .map(|(_, r)| r)
            .filter(|r| !cols.iter().any(|&(c, _)| matches!(r[c], Value::Null)))
            .enumerate()
            .filter(|(i, _)| i % stride == 0);
        for (_, r) in sought {
            let key: Vec<String> = cols
                .iter()
                .map(|&(c, _)| {
                    let part = format!("{}:{}", type_name(def.columns[c].col_type), render(&r[c]));
                    // The script splits the parts at `|`.
                    assert!(
                        def.columns[c].col_type != ColumnType::Text || !part.contains('|'),
                        "{}: '|' in a seek key {part:?}",
                        self.name
                    );
                    part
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

    /// The lines of the values file, from the rows as they are now.
    fn lines(&mut self) -> Vec<String> {
        let mut out = vec![TSV_HEADER.to_string()];
        let mut tail = Vec::new();
        for (table, id_name) in self.tables.clone() {
            let def = self.s.table_def(table).unwrap();
            let rows = self.s.rows(table).unwrap();
            let idp = self.id_pos(table);
            let idty = type_name(def.columns[idp].col_type);
            let by_ptr: BTreeMap<RowId, &Vec<Value>> = rows.iter().map(|(i, r)| (*i, r)).collect();
            let mut live: Vec<RowId> = self.changed.get(table).cloned().unwrap_or_default();
            live.sort();
            live.dedup();
            live.retain(|i| by_ptr.contains_key(i));
            if rows.len() >= 1000 && !self.uncapped {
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
                if cols
                    .iter()
                    .any(|&(c, _)| def.columns[c].col_type == ColumnType::Text)
                {
                    // Our own order of a Text index would be circular (the
                    // script asks Access's ORDER BY), so no `order` line.
                    let ignore_nulls = idx.flags & crate::format::index_flags::IGNORE_NULLS != 0;
                    for (_, r) in &rows {
                        let null = cols.iter().any(|&(c, _)| matches!(r[c], Value::Null));
                        assert!(
                            ignore_nulls || !null,
                            "{}: NULL in the key of {table} {}",
                            self.name,
                            idx.name
                        );
                    }
                    let list: Vec<String> = cols
                        .iter()
                        .map(|&(c, asc)| {
                            let n = &def.columns[c].name;
                            if asc {
                                n.clone()
                            } else {
                                format!("{n} DESC")
                            }
                        })
                        .collect();
                    tail.push(format!(
                        "textorder\t{table}\t{id_name}\t-\t{}\t-\t{}",
                        idx.name,
                        list.join(",")
                    ));
                    self.push_seeks(&mut tail, &def, idx, &rows, idp);
                    continue;
                }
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
                self.push_seeks(&mut tail, &def, idx, &rows, idp);
            }
            if let Some(last) = self.last_auto.get(table) {
                tail.push(format!(
                    "autonext\t{table}\t{id_name}\t-\t-\t-\t{}",
                    last + 1
                ));
            }
        }
        for (table, col, value) in &self.mutins {
            tail.push(format!(
                "mutins\t{table}\t{col}\t-\t-\t-\t{}",
                escape(value)
            ));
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

/// Every row without a NULL key part is sought, except in a unique index with
/// no Text part on a table of more than 10 000 rows (the 72 000-row sweep
/// tables' Long key), where every 8th such row is: a Seek there costs the VM as
/// much as one of the Text keys and proves less.
fn seek_stride(def: &crate::table::TableDef, cols: &[(usize, bool)], nrows: usize) -> usize {
    let text = cols
        .iter()
        .any(|&(c, _)| def.columns[c].col_type == ColumnType::Text);
    if nrows > 10_000 && !text {
        8
    } else {
        1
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
    // The definition and rows of each table, read once, and the rows by id.
    type ById = HashMap<String, Vec<usize>>;
    type Cached = (
        crate::table::TableDef,
        Vec<Vec<Value>>,
        BTreeMap<usize, ById>,
    );
    let mut cache: BTreeMap<String, Cached> = BTreeMap::new();
    let mut orders = 0;
    for line in tsv.lines().skip(1) {
        let f: Vec<&str> = line.split('\t').collect();
        if !matches!(f[0], "order" | "seek" | "autonext" | "textorder" | "mutins") {
            continue;
        }
        let table = f[1];
        let (def, rows, by_id) = cache.entry(table.to_string()).or_insert_with(|| {
            let entry = find_table(&catalog, table).unwrap();
            let def = read_table_def(&mut reader, table, entry.table_page).unwrap();
            let rows = read_table_rows(&mut reader, &def).unwrap().rows;
            (def, rows, BTreeMap::new())
        });
        let def = &*def;
        if f[0] == "mutins" {
            let col = def.columns.iter().find(|c| c.name == f[2]).unwrap();
            assert_eq!(col.col_type, ColumnType::Text, "{name}: {line}");
            continue;
        }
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
        let cols = index_cols(def, idx);
        if f[0] == "textorder" {
            orders += 1;
            let want: Vec<String> = cols
                .iter()
                .map(|&(c, asc)| {
                    let n = &def.columns[c].name;
                    if asc {
                        n.clone()
                    } else {
                        format!("{n} DESC")
                    }
                })
                .collect();
            assert_eq!(f[6], want.join(","), "{name}: {line}");
            assert!(
                cols.iter()
                    .any(|&(c, _)| def.columns[c].col_type == ColumnType::Text),
                "{name}: {line}"
            );
            continue;
        }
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
        let ids = by_id.entry(idp).or_insert_with(|| {
            let mut m: ById = HashMap::new();
            for (i, r) in rows.iter().enumerate() {
                m.entry(render(&r[idp])).or_default().push(i);
            }
            m
        });
        let hits: Vec<&Vec<Value>> = ids
            .get(f[3])
            .map_or(Vec::new(), |v| v.iter().map(|&i| &rows[i]).collect());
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
        let (def, rows, _) = &cache[table];
        let idx = def.indexes.iter().find(|i| &i.name == index).unwrap();
        let cols = index_cols(def, idx);
        let n = rows
            .iter()
            .filter(|r| cols.iter().all(|&(c, _)| !matches!(r[c], Value::Null)))
            .count();
        let stride = seek_stride(def, &cols, rows.len());
        assert_eq!(
            ids.len(),
            n.div_ceil(stride),
            "{name}: seeks of {table} {index}"
        );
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

// -- P3b ---------------------------------------------------------------------
//
// `emit_p3b_vm_outputs` writes `target/vm-p3b/` for `scripts/vm/verify-p3b.ps1`
// from the Access-built fixtures `p3b-{jet4.mdb,ace12.accdb,ace14.accdb}`
// (local only, gitignored). The `.values.tsv` format is that of P3 (above)
// with these changes for Text:
//
//   value / count / absent   as before; a Text value is `escape`d (backslash,
//       tab, LF, CR), so a value with a trailing space ends in a space.
//   seek   <table> <id col> <id> <index> <id type> <Type:value|...>
//       now also for a unique index with a Text part, `Text:<escaped value>`.
//       A Text key value never contains `|` (asserted). A row with a NULL
//       key part has no line. Every other row has one, except in a unique
//       index with no Text part on a table of more than 10 000 rows (`pk_sweep`):
//       there every 8th row (`seek_stride`).
//   textorder <table> <id col> - <index> - <cols>
//       replaces `order` for an index with a Text column (our own order of
//       such an index would be circular). `cols` are the index columns in
//       order, `name` or `name DESC`, separated by `,`. The script checks
//       that the `.Index` scan of the index lists the rows in the order
//       Access's ORDER BY of the same columns lists them: ties as sets, where
//       "equal" is decided by Access (a GROUP BY of the same expressions).
//       Rows with a NULL key part are in the index only if it is not
//       IGNORE_NULLS (the script reads that from DAO); no line is written for
//       an index in whose columns a row has NULL, unless it is IGNORE_NULLS.
//   mutins <table> <col> - - - <escaped value>
//       a row Access inserts in the MUTATE phase, in file order. Ids are
//       `max(id column) + 1 + position among this table's mutins lines`, and
//       the other columns follow `mutins_row` (the script does the same):
//         t_text   s    s = su = t = tc = value
//                  tc   s = su = "mut<id>", t NULL, tc = value
//                  su   s = tc = "mut<id>", t NULL, su = value
//                  t    s = su = tc = "mut<id>", t = value
//                  (n = position mod 40 in every row)
//         t_sweep  s    fam = "mut", s = value
//       Case twins and trailing-space variants of existing values come only in
//       columns of non-unique indexes (tc, su, t of t_text; s of t_sweep).
//
// Outputs (all through `save` except the CLI one):
//   jet4-text.mdb, ace12-text.accdb (t_text only: no sweep tables),
//   ace14-text.accdb          inserts, deletes, key updates on t_text and
//                             t_sweep (see `p3b_edits`)
//   ace14-shrink.accdb        90% of t_sweep deleted
//   ace14-cli-text.accdb      the `jetdb edit` binary (not available to this
//                             test): the orchestrator runs, from the repo root,
//
//   cargo test -p jetdb --features write --lib -- --ignored emit_p3b_vm_outputs
//   cargo build -p jetdb-cli --features write
//   cd target/vm-p3b
//   jetdb edit ../../crates/jetdb/tests/write-fixtures/p3b-ace14.accdb -o 1.accdb \
//       insert -t t_text --set id=9001 --set s="cli café 日本 9001" --set n=7 \
//       --set su="CLI CAFÉ 日本 9001" --set t="t cli 9001" --set tc="CASE TWIN 17"
//   jetdb edit 1.accdb -o 2.accdb update -t t_text --where id=5 --set tc="case twin 18"
//   jetdb edit 2.accdb -o 3.accdb update -t t_text --where id=3 --set s="cli üpdate 3"
//   jetdb edit 3.accdb -o ace14-cli-text.accdb delete -t t_text --where id=8
//   rm 1.accdb 2.accdb 3.accdb
//   shasum -a 256 ace14-cli-text.accdb >> sha256.txt
//
// The test writes that file's `.values.tsv` from a session that makes the same
// four edits (its own output is a scratch copy, not listed in sha256.txt).
// Every output holds only values our encoder keys (production proven set).

use super::super::collate::{handler_for, proven, Handler, Param};
use super::super::edit::{walk, Table};
use super::super::keys::{self, Collation, KeyColumn, KeyType, Raw};
use super::super::WriteError;
use super::tests_rebuild::raw_delete;
use crate::encoding::TextEncoding;
use std::io::Cursor;

/// Tracked tables of the P3b outputs: `(table, identity column)`.
const P3B_TABLES: [(&str, &str); 2] = [("t_text", "id"), ("t_sweep", "seq")];

/// A small deterministic generator (the outputs must be byte-identical from
/// run to run).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            let j = self.below(i + 1);
            v.swap(i, j);
        }
    }
}

/// Whether our encoder keys `v` as a Text key of `coll`, ascending and
/// descending, in the production proven set.
fn key_ok(coll: Collation, v: &str) -> bool {
    let units: Vec<u8> = v.encode_utf16().flat_map(u16::to_le_bytes).collect();
    [true, false].into_iter().all(|ascending| {
        let col = KeyColumn {
            ty: KeyType::Text {
                coll,
                enc: TextEncoding::Unicode,
            },
            ascending,
        };
        keys::encode(&[col], &[Raw::Bytes(&units)]).is_ok()
    })
}

fn units_len(v: &str) -> usize {
    v.encode_utf16().count()
}

/// The characters the proven set admits for one collation, by handler class.
struct Pools {
    coll: Collation,
    /// `(class letter, characters)`, non-empty classes only.
    classes: Vec<(&'static str, Vec<char>)>,
    /// CJK ideographs (U+4E00..U+9FFF), which are `FD` sort elements in General.
    cjk: Vec<char>,
    /// Whether the proven set admits a surrogate pair (both units) in `coll`.
    /// In General it does not: the set stops at U+D7FF and resumes at U+DC00,
    /// so no high surrogate is proven and no pair can be emitted.
    pairs: bool,
}

impl Pools {
    fn new(coll: Collation) -> Self {
        let tags = ["S", "I", "U", "P", "Z"];
        let mut classes: Vec<(&'static str, Vec<char>)> =
            tags.iter().map(|&t| (t, Vec::new())).collect();
        let mut cjk = Vec::new();
        for u in 1u32..=0xFFFF {
            // Surrogates are no `char`. Tab, LF and CR are escaped in a
            // values line, which is more than a test value needs; `|` is the
            // separator of a seek key; U+FEFF is read as a marker; the
            // non-characters are left out of what Access is to store.
            let Some(c) = char::from_u32(u) else { continue };
            if matches!(u, 0x09 | 0x0A | 0x0D | 0x7C | 0xFEFF | 0xFFFE | 0xFFFF)
                || (0xFDD0..=0xFDEF).contains(&u)
            {
                continue;
            }
            if proven::admit(coll, Param::Unit, u).is_err() || !key_ok(coll, &c.to_string()) {
                continue;
            }
            let tag = match handler_for(coll, u as u16).unwrap().handler() {
                Handler::Simple => "S",
                Handler::Intl => "I",
                Handler::Unprint => "U",
                Handler::UnprintExt => "P",
                Handler::IntlExt => "Z",
                Handler::Ignored => continue,
            };
            classes
                .iter_mut()
                .find(|(t, _)| *t == tag)
                .unwrap()
                .1
                .push(c);
            if (0x4E00..=0x9FFF).contains(&u) {
                cjk.push(c);
            }
        }
        classes.retain(|(_, v)| !v.is_empty());
        let pairs = key_ok(coll, "\u{1F600}") || key_ok(coll, "\u{20000}");
        Self {
            coll,
            classes,
            cjk,
            pairs,
        }
    }

    fn general(&self) -> bool {
        self.coll == Collation::General
    }
}

/// `swap_case` of the characters that have a one-character other case.
fn swap_case(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut other = if c.is_lowercase() {
                c.to_uppercase().collect::<Vec<_>>()
            } else if c.is_uppercase() {
                c.to_lowercase().collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            if other.len() == 1 {
                other.remove(0)
            } else {
                c
            }
        })
        .collect()
}

/// Test values: every handler class, mixed in the shapes a key encoder can
/// get wrong (a code at the start, after a run of letters, a run of one
/// unit, accents, a surrogate pair).
struct Gen {
    pools: Pools,
    rng: Lcg,
    /// Candidates our encoder refused.
    rejected: usize,
}

impl Gen {
    fn new(coll: Collation, seed: u64) -> Self {
        Self {
            pools: Pools::new(coll),
            rng: Lcg(seed),
            rejected: 0,
        }
    }

    fn pick(&mut self, class: usize) -> char {
        let pool = &self.pools.classes[class].1;
        // Half of the picks come from the first 48 characters (ASCII and
        // Latin-1: the hyphen, the apostrophe, the accents).
        let n = if self.rng.below(2) == 0 {
            pool.len().min(48)
        } else {
            pool.len()
        };
        pool[self.rng.below(n)]
    }

    /// A value ending in the digits of `k` (so values with different `k` are
    /// different keys), keyable in `coll`.
    fn value(&mut self, k: usize) -> String {
        for _ in 0..2000 {
            let v = self.candidate(k);
            if key_ok(self.pools.coll, &v) {
                return v;
            }
            self.rejected += 1;
        }
        panic!("no keyable candidate for k = {k}");
    }

    fn candidate(&mut self, k: usize) -> String {
        let nc = self.pools.classes.len();
        let (c1, c2) = (k % nc, (k / nc + k % nc + 1) % nc);
        let mut s = String::new();
        match (k / nc) % 7 {
            0 => {
                for _ in 0..3 + self.rng.below(6) {
                    s.push(self.pick(c1));
                }
            }
            1 => {
                s += "ab";
                s.push(self.pick(c1));
                s += "cd";
                s.push(self.pick(c2));
                s += "ef";
            }
            2 => {
                s.push(self.pick(c1));
                s.push(self.pick(c2));
                s += "tail ";
            }
            3 => {
                for i in 0..12 + self.rng.below(28) {
                    s.push(char::from(b'a' + ((i + k) % 26) as u8));
                }
                s.push(self.pick(c1));
                s.push('x');
            }
            4 => {
                let c = self.pick(c1);
                for _ in 0..2 + self.rng.below(10) {
                    s.push(c);
                }
            }
            5 => {
                s += "caf\u{e9} ";
                s.push(self.pick(c1));
                s += " na\u{ef}ve";
            }
            _ => {
                if self.pools.general() && self.pools.pairs && k.is_multiple_of(2) {
                    s += "sp ";
                    s.push(char::from_u32(0x1_0000 + self.rng.below(0x10_0000) as u32).unwrap());
                    s += " end";
                } else {
                    s.push(self.pick(c1));
                    s.push(self.pick(c1));
                    s.push(self.pick(c2));
                }
            }
        }
        write!(s, "{k:05}").unwrap();
        s
    }

    /// A value of `len` ideographs for a key over 510 bytes (cut), General
    /// only. `shape`: 0 all random, 1 an apostrophe after 20, 2 letters first,
    /// 3 one ideograph repeated.
    fn long_value(&mut self, len: usize, shape: usize) -> String {
        let cjk = &self.pools.cjk;
        let mut s = String::new();
        if shape == 2 {
            s += "abcde";
        }
        let one = cjk[self.rng.below(cjk.len())];
        while units_len(&s) < len {
            if shape == 1 && units_len(&s) == 20 {
                s.push('\'');
            } else if shape == 3 {
                s.push(one);
            } else {
                s.push(cjk[self.rng.below(cjk.len())]);
            }
        }
        s
    }

    /// A case twin or trailing-space variant of `v` (kind from `k`), or `v`
    /// itself when the variant is not keyable or too long for `max` units.
    fn twin(&self, v: &str, k: usize, max: usize) -> String {
        let t = match k % 4 {
            0 => swap_case(v),
            1 => format!("{v} "),
            2 => format!("{v}   "),
            _ => v.to_uppercase(),
        };
        if units_len(&t) <= max && key_ok(self.pools.coll, &t) {
            t
        } else {
            v.to_string()
        }
    }
}

fn text_of(v: &Value) -> Option<&str> {
    match v {
        Value::Text(t) => Some(t),
        _ => None,
    }
}

/// The collation of the Text key columns of `t_text` in `s`.
fn p3b_collation(s: &mut WriteSession) -> Collation {
    let t = Table::load(s, "t_text").unwrap();
    let n = t.raw.real_idxs[0].cols[0].0;
    Collation::of(keys::raw_column(&t.raw, n).unwrap().sort).unwrap()
}

/// `fsck` of `bytes`: no finding about any of `tables`, every real index of
/// each compared with its rows.
fn assert_text_checked(bytes: &[u8], tables: &[&str], what: &str) {
    let mut reader = PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap();
    let rep = super::super::fsck(&mut reader).unwrap();
    assert!(rep.save_eligible, "{what}");
    let bad: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.object.as_deref().is_some_and(|o| tables.contains(&o)))
        .collect();
    assert!(bad.is_empty(), "{what}: {bad:#?}");
    for table in tables {
        let scopes: Vec<_> = rep
            .index_scopes
            .iter()
            .filter(|((t, _), _)| t == table)
            .collect();
        assert!(!scopes.is_empty(), "{what}: {table} has no index");
        for ((t, i), scope) in scopes {
            assert!(scope.checked, "{what}: {t} index {i} is not checked");
        }
    }
}

/// The session of `fixture` with the rows of `tables` that our encoder cannot
/// key deleted (Access built the sweep tables with every character, and a
/// table with an unkeyable row refuses edits), saved and reopened so that its
/// indexes are rebuilt. Returns the bytes and `(table, rows removed)`.
fn scrubbed(fixture: &str, tables: &[&str]) -> (Vec<u8>, Vec<(String, usize)>) {
    let mut s = WriteSession::open(fixture_path(fixture)).unwrap();
    let mut removed = Vec::new();
    for &table in tables {
        if s.table_def(table).is_err() {
            continue;
        }
        let mut t = Table::load(&mut s, table).unwrap();
        // Every index as a plain one: the pass asks only whether a row keys.
        for idx in &mut t.raw.real_idxs {
            idx.flags &=
                !(crate::format::index_flags::UNIQUE | crate::format::index_flags::REQUIRED);
        }
        t.raw.logical.clear();
        let mut bad = Vec::new();
        for e in walk(&mut s, &t).unwrap() {
            assert!(e.target.is_none(), "{fixture}: a moved row in {table}");
            match t.check_keys(&mut s, &[&e.bytes], &BTreeSet::new()) {
                Ok(()) => {}
                Err(WriteError::Unsupported(_)) => bad.push(e.id),
                Err(e) => panic!("{fixture}: {table}: {e}"),
            }
        }
        let findings = s
            .source_report
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some(table))
            .count();
        assert!(
            findings == 0 || !bad.is_empty(),
            "{fixture}: {table} has {findings} findings and no unkeyable row"
        );
        if !bad.is_empty() {
            raw_delete(&mut s, table, &bad);
            s.source_report
                .findings
                .retain(|f| f.object.as_deref() != Some(table));
        }
        removed.push((table.to_string(), bad.len()));
    }
    let mut bytes = Vec::new();
    s.save_to(&mut bytes).unwrap();
    let present: Vec<&str> = removed.iter().map(|(t, _)| t.as_str()).collect();
    assert_text_checked(&bytes, &present, fixture);
    (bytes, removed)
}

/// The row `mutins` makes in the script (see the format comment).
fn mutins_row(table: &str, col: &str, v: &str, id: i32, pos: usize) -> Vec<(&'static str, Value)> {
    let own = format!("mut{id}");
    match table {
        "t_text" => {
            let s = if col == "s" { v } else { &own };
            let su = if col == "su" { v } else { s };
            let t = match col {
                "s" | "t" => text(v),
                _ => Value::Null,
            };
            let tc = if col == "tc" { v } else { s };
            vec![
                ("id", Value::Long(id)),
                ("s", text(s)),
                ("n", Value::Long((pos % 40) as i32)),
                ("su", text(su)),
                ("t", t),
                ("tc", text(tc)),
            ]
        }
        "t_sweep" => vec![
            ("seq", Value::Long(id)),
            ("fam", text("mut")),
            ("s", text(v)),
        ],
        other => panic!("no mutins row for {other}"),
    }
}

impl P3Out {
    fn table_rows(&mut self, table: &str) -> Vec<(RowId, Vec<Value>)> {
        self.s.rows(table).unwrap()
    }

    fn col_pos(&mut self, table: &str, col: &str) -> usize {
        let def = self.s.table_def(table).unwrap();
        def.columns.iter().position(|c| c.name == col).unwrap()
    }

    /// Delete the rows `ids`.
    fn delete_ids(&mut self, table: &str, ids: &[RowId]) {
        let pos = self.id_pos(table);
        let rows = self.s.rows(table).unwrap();
        let keys: Vec<String> = ids
            .iter()
            .map(|id| render(&rows.iter().find(|r| r.0 == *id).unwrap().1[pos]))
            .collect();
        assert_eq!(self.s.delete(table, ids).unwrap(), ids.len());
        if let Some(ch) = self.changed.get_mut(table) {
            ch.retain(|c| !ids.contains(c));
        }
        self.absent.entry(table.into()).or_default().extend(keys);
    }

    /// The first id above every live row's.
    fn next_id(&mut self, table: &str) -> i32 {
        let pos = self.id_pos(table);
        self.s
            .rows(table)
            .unwrap()
            .iter()
            .map(|r| match r.1[pos] {
                Value::Long(n) => n,
                ref v => panic!("{table}: id {v:?}"),
            })
            .max()
            .unwrap()
            + 1
    }

    /// Add `n` `mutins` lines of `col` of `table`, values from `vals`.
    fn add_mutins(&mut self, table: &str, col: &str, vals: Vec<String>) {
        for v in vals {
            self.mutins.push((table.into(), col.into(), v));
        }
    }

    /// Insert the `mutins` rows into a copy, as Access will, and check that
    /// the copy saves with every Text index key-compared (so each value is
    /// keyable in every index it lands in, and no unique key repeats).
    fn simulate_mutins(&mut self) {
        let mut bytes = Vec::new();
        self.s.save_to(&mut bytes).unwrap();
        let mut sim = WriteSession::from_bytes(bytes).unwrap();
        let mut bases: BTreeMap<String, (i32, usize)> = BTreeMap::new();
        let mut touched: BTreeSet<String> = BTreeSet::new();
        for (table, col, v) in self.mutins.clone() {
            let idc = self.id_col(&table);
            let entry = bases.entry(table.clone()).or_insert_with(|| {
                let def = sim.table_def(&table).unwrap();
                let pos = def.columns.iter().position(|c| c.name == idc).unwrap();
                let max = sim
                    .rows(&table)
                    .unwrap()
                    .iter()
                    .map(|r| match r.1[pos] {
                        Value::Long(n) => n,
                        _ => panic!("id"),
                    })
                    .max()
                    .unwrap();
                (max + 1, 0)
            });
            let (id, pos) = (entry.0 + entry.1 as i32, entry.1);
            entry.1 += 1;
            sim.insert(&table, &mutins_row(&table, &col, &v, id, pos))
                .unwrap_or_else(|e| panic!("{}: mutins {table}.{col} {v:?}: {e}", self.name));
            touched.insert(table);
        }
        let mut out = Vec::new();
        sim.save_to(&mut out).unwrap();
        let names: Vec<&str> = touched.iter().map(String::as_str).collect();
        assert_text_checked(&out, &names, &format!("{} with the mutins rows", self.name));
    }
}

/// `n` fresh values for `mutins` and twins of `n_twin` existing values of
/// column `col`, as `(fresh, twins)`.
#[allow(clippy::too_many_arguments)]
fn mutins_values(
    g: &mut Gen,
    o: &mut P3Out,
    table: &str,
    col: &str,
    base: usize,
    n_fresh: usize,
    n_twin: usize,
    max: usize,
) -> (Vec<String>, Vec<String>) {
    let fresh: Vec<String> = (0..n_fresh).map(|i| g.value(base + i)).collect();
    let pos = o.col_pos(table, col);
    let rows = o.table_rows(table);
    let existing: Vec<&str> = rows.iter().filter_map(|r| text_of(&r.1[pos])).collect();
    let twins = (0..n_twin)
        .map(|i| {
            let from = existing[g.rng.below(existing.len())];
            g.twin(from, i, max)
        })
        .collect();
    (fresh, twins)
}

/// The `mutins` lines of an output: t_text (`s` fresh values, `tc`, `su` and
/// `t` twins of existing values) and, when it has the table, t_sweep.
fn add_all_mutins(o: &mut P3Out, g: &mut Gen, text_s: usize, sweep_s: usize) {
    let (f, _) = mutins_values(g, o, "t_text", "s", 40_000, text_s, 0, 255);
    o.add_mutins("t_text", "s", f);
    for (col, n, max, base) in [
        ("tc", 20, 100, 50_000),
        ("su", 10, 255, 60_000),
        ("t", 10, 100, 70_000),
    ] {
        let (_, twins) = mutins_values(g, o, "t_text", col, base, 0, n, max);
        o.add_mutins("t_text", col, twins);
    }
    if sweep_s > 0 {
        let (f, twins) = mutins_values(g, o, "t_sweep", "s", 80_000, sweep_s, 20, 255);
        o.add_mutins("t_sweep", "s", f);
        o.add_mutins("t_sweep", "s", twins);
    }
}

/// A fixture row of `t_text`: its id, as the keys decide.
struct PickRows {
    rows: Vec<(RowId, Vec<Value>)>,
    taken: BTreeSet<usize>,
}

impl PickRows {
    fn new(rows: Vec<(RowId, Vec<Value>)>, rng: &mut Lcg) -> (Self, Vec<usize>) {
        let mut order: Vec<usize> = (0..rows.len()).collect();
        rng.shuffle(&mut order);
        (
            Self {
                rows,
                taken: BTreeSet::new(),
            },
            order,
        )
    }

    /// The next not yet taken row (in `order`) for which `pred` holds.
    fn take(&mut self, order: &[usize], pred: impl Fn(&[Value]) -> bool) -> (RowId, Vec<Value>) {
        let i = *order
            .iter()
            .find(|i| !self.taken.contains(i) && pred(&self.rows[**i].1))
            .expect("no row to pick");
        self.taken.insert(i);
        self.rows[i].clone()
    }
}

/// The edits of an `*-text` output: `ins` inserts, 50 deletes (35 rows the
/// fixture had, the rest inserted here) and 50 key updates in `t_text` (10
/// each of s, n, su, t, tc) and, when the file has it, in `t_sweep` (50 of s).
fn p3b_edits(o: &mut P3Out, g: &mut Gen, ins: usize, sweep: bool) {
    let general = g.pools.general();
    // -- t_text
    let rows0 = o.table_rows("t_text");
    let tcs: Vec<String> = rows0
        .iter()
        .filter_map(|r| text_of(&r.1[5]).map(str::to_string))
        .collect();
    let first_id = o.next_id("t_text");
    let mut longs = 0;
    let mut tc_base = String::new();
    let mut own_ids = Vec::new();
    for k in 0..ins {
        let id = first_id + k as i32;
        // General: six values over 510 bytes cut (the unique key, so the
        // script's Seek proves the cut), as the first rows.
        let long = general && k < 6;
        let s = if long {
            longs += 1;
            let len = [255, 255, 240, 200, 255, 160][k];
            g.long_value(len, k % 4)
        } else {
            g.value(k)
        };
        let su = if k % 4 == 0 || long {
            s.clone()
        } else {
            g.twin(&s, k, 255)
        };
        let t = if k % 5 == 0 || long || units_len(&s) > 100 {
            Value::Null
        } else {
            text(&g.twin(&s, k + 1, 100))
        };
        // tc: a family of twins of a new base, or a twin of an existing value.
        if k % 3 == 1 {
            tc_base = g.value(10_000 + k);
        }
        let tc = match k % 3 {
            0 => g.twin(&tcs[k % tcs.len()], k, 100),
            _ => g.twin(&tc_base, k, 100),
        };
        o.insert(
            "t_text",
            &[
                ("id", Value::Long(id)),
                ("s", text(&s)),
                ("n", Value::Long((k % 40) as i32)),
                ("su", text(&su)),
                ("t", t),
                ("tc", text(&tc)),
            ],
        );
        own_ids.push(id);
    }
    if general {
        assert_eq!(longs, 6);
    }
    // Updates and deletes of the rows the fixture had.
    let fixture_rows: Vec<(RowId, Vec<Value>)> = rows0;
    let (mut pick, order) = PickRows::new(fixture_rows, &mut g.rng);
    for i in 0..10 {
        let (rid, _) = pick.take(&order, |_| true);
        let v = g.value(30_000 + i);
        o.update_row("t_text", rid, &[("s", text(&v))]);
    }
    for i in 0..10 {
        let (rid, row) = pick.take(&order, |_| true);
        let Value::Long(n) = row[2] else { panic!() };
        o.update_row("t_text", rid, &[("n", Value::Long((n + 1 + i) % 40))]);
    }
    for i in 0..10 {
        let (rid, row) = pick.take(&order, |r| text_of(&r[3]).is_some());
        let old = text_of(&row[3]).unwrap();
        let v = if i % 2 == 0 {
            g.twin(old, i as usize, 255)
        } else {
            g.value(31_000 + i as usize)
        };
        o.update_row("t_text", rid, &[("su", text(&v))]);
    }
    for i in 0..10 {
        // Five rows leave the IGNORE_NULLS index, five enter it.
        let (rid, row) = pick.take(&order, |r| (i < 5) == !matches!(r[4], Value::Null));
        let v = if i < 5 {
            Value::Null
        } else {
            text(&g.value(32_000 + i as usize))
        };
        let _ = row;
        o.update_row("t_text", rid, &[("t", v)]);
    }
    for i in 0..10 {
        let (rid, _) = pick.take(&order, |_| true);
        let other = &tcs[g.rng.below(tcs.len())];
        let v = g.twin(other, i as usize, 100);
        o.update_row("t_text", rid, &[("tc", text(&v))]);
    }
    let mut dels: Vec<RowId> = (0..35).map(|_| pick.take(&order, |_| true).0).collect();
    let own: BTreeMap<i32, RowId> = {
        let pos = o.id_pos("t_text");
        o.table_rows("t_text")
            .into_iter()
            .filter_map(|(rid, r)| match r[pos] {
                Value::Long(n) if own_ids.contains(&n) => Some((n, rid)),
                _ => None,
            })
            .collect()
    };
    // Own rows: not the long ones (their keys stay for the Seek), a spread of the rest.
    dels.extend(own_ids.iter().skip(8).step_by(7).take(15).map(|n| own[n]));
    assert_eq!(dels.len(), 50);
    o.delete_ids("t_text", &dels);

    if !sweep {
        return;
    }
    // -- t_sweep: inserts (a third twins of existing values), 50 deletes, 50 s updates.
    let rows0 = o.table_rows("t_sweep");
    let existing: Vec<String> = rows0
        .iter()
        .filter_map(|r| text_of(&r.1[2]).map(str::to_string))
        .collect();
    let first = o.next_id("t_sweep");
    let mut own_ids = Vec::new();
    for k in 0..ins {
        let id = first + k as i32;
        let s = if general && k < 6 {
            let len = [255, 255, 240, 200, 255, 160][k];
            g.long_value(len, (k + 1) % 4)
        } else if k % 3 == 0 {
            let from = &existing[g.rng.below(existing.len())];
            g.twin(from, k, 255)
        } else {
            g.value(20_000 + k)
        };
        o.insert(
            "t_sweep",
            &[
                ("seq", Value::Long(id)),
                ("fam", text("p3b")),
                ("s", text(&s)),
            ],
        );
        own_ids.push(id);
    }
    let (mut pick, order) = PickRows::new(rows0, &mut g.rng);
    for i in 0..50 {
        let (rid, _) = pick.take(&order, |_| true);
        let v = if i % 2 == 0 {
            g.value(33_000 + i)
        } else {
            let from = &existing[g.rng.below(existing.len())];
            g.twin(from, i, 255)
        };
        o.update_row("t_sweep", rid, &[("s", text(&v))]);
    }
    let mut dels: Vec<RowId> = (0..35).map(|_| pick.take(&order, |_| true).0).collect();
    let own: BTreeMap<i32, RowId> = {
        let pos = o.id_pos("t_sweep");
        o.table_rows("t_sweep")
            .into_iter()
            .filter_map(|(rid, r)| match r[pos] {
                Value::Long(n) if own_ids.contains(&n) => Some((n, rid)),
                _ => None,
            })
            .collect()
    };
    dels.extend(own_ids.iter().skip(8).step_by(7).take(15).map(|n| own[n]));
    assert_eq!(dels.len(), 50);
    o.delete_ids("t_sweep", &dels);
}

/// The edits `jetdb edit` makes for `ace14-cli-text.accdb` (see the comment).
fn p3b_cli_cases(o: &mut P3Out) {
    let parsed = |o: &mut P3Out, c: &str, t: &str| {
        let def = o.s.table_def("t_text").unwrap();
        let col = def.columns.iter().find(|d| d.name == c).unwrap();
        parse_value(col, t).unwrap()
    };
    let mut vals: Vec<(&str, Value)> = Vec::new();
    for (c, t) in [
        ("id", "9001"),
        ("s", "cli caf\u{e9} \u{65e5}\u{672c} 9001"),
        ("n", "7"),
        ("su", "CLI CAF\u{c9} \u{65e5}\u{672c} 9001"),
        ("t", "t cli 9001"),
        ("tc", "CASE TWIN 17"),
    ] {
        let v = parsed(o, c, t);
        vals.push((c, v));
    }
    o.insert("t_text", &vals);
    let tc = parsed(o, "tc", "case twin 18");
    o.update("t_text", "5", &[("tc", tc)]);
    let s = parsed(o, "s", "cli \u{fc}pdate 3");
    o.update("t_text", "3", &[("s", s)]);
    o.delete_keys("t_text", &["8"]);
}

fn p3b_session(bytes: &[u8], name: &str, sweep: bool) -> P3Out {
    let s = WriteSession::from_bytes(bytes.to_vec()).unwrap();
    let tables: Vec<_> = P3B_TABLES
        .iter()
        .copied()
        .filter(|(t, _)| sweep || *t == "t_text")
        .collect();
    let mut o = P3Out::over(s, name, tables);
    o.uncapped = true;
    o
}

#[test]
#[ignore = "writes target/vm-p3b/ for the VM check"]
fn emit_p3b_vm_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("../../target/vm-p3b");
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();
    let mut files = Vec::new();

    for (fixture, name, seed) in [
        ("p3b-jet4.mdb", "jet4-text.mdb", 11),
        ("p3b-ace12.accdb", "ace12-text.accdb", 12),
        ("p3b-ace14.accdb", "ace14-text.accdb", 14),
    ] {
        if !fixture_path(fixture).exists() {
            println!("skipping {name}: {fixture} not found");
            continue;
        }
        let (bytes, removed) = scrubbed(fixture, &["t_text", "t_sweep"]);
        let sweep = removed.iter().any(|(t, _)| t == "t_sweep");
        let mut o = p3b_session(&bytes, name, sweep);
        let coll = p3b_collation(&mut o.s);
        let mut g = Gen::new(coll, seed);
        let classes: Vec<String> = g
            .pools
            .classes
            .iter()
            .map(|(t, v)| format!("{t} {}", v.len()))
            .collect();
        println!(
            "{name}: {coll:?}, scrubbed (unkeyable rows removed) {removed:?}, units by class: \
             {classes:?}, ideographs {}, surrogate pairs keyable: {}",
            g.pools.cjk.len(),
            g.pools.pairs
        );
        // ace12 has no sweep table: all the inserts go to t_text.
        p3b_edits(&mut o, &mut g, if sweep { 150 } else { 220 }, sweep);
        add_all_mutins(
            &mut o,
            &mut g,
            if sweep { 140 } else { 240 },
            if sweep { 100 } else { 0 },
        );
        o.simulate_mutins();
        let dest = o.finish(&out, false).unwrap();
        println!("{name}: {} candidates refused by the encoder", g.rejected);
        files.push(dest);
    }

    if fixture_path("p3b-ace14.accdb").exists() {
        let name = "ace14-shrink.accdb";
        let (bytes, _) = scrubbed("p3b-ace14.accdb", &["t_text", "t_sweep"]);
        let mut o = p3b_session(&bytes, name, true);
        let coll = p3b_collation(&mut o.s);
        let mut g = Gen::new(coll, 99);
        let n = o.delete_where("t_sweep", |i, _| i % 10 != 0);
        let left = o.table_rows("t_sweep").len();
        println!(
            "{name}: {n} of {} t_sweep rows deleted, {left} left",
            n + left
        );
        assert!(left * 10 >= (n + left) - 10 && left * 10 <= (n + left) + 10);
        o.watch("t_sweep", 20);
        add_all_mutins(&mut o, &mut g, 60, 100);
        o.simulate_mutins();
        files.push(o.finish(&out, false).unwrap());

        let name = "ace14-cli-text.accdb";
        let s = WriteSession::open(fixture_path("p3b-ace14.accdb")).unwrap();
        let mut o = P3Out::over(s, name, vec![("t_text", "id")]);
        o.uncapped = true;
        let mut g = Gen::new(Collation::General, 7);
        p3b_cli_cases(&mut o);
        let (f, _) = mutins_values(&mut g, &mut o, "t_text", "s", 40_000, 80, 0, 255);
        o.add_mutins("t_text", "s", f);
        let (_, twins) = mutins_values(&mut g, &mut o, "t_text", "tc", 50_000, 0, 20, 100);
        o.add_mutins("t_text", "tc", twins);
        o.simulate_mutins();
        assert!(o.finish(&out, true).is_none());
    }

    let mut sums = String::new();
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy();
        writeln!(sums, "{}  {name}", sha256_hex(f)).unwrap();
    }
    std::fs::write(out.join("sha256.txt"), sums).unwrap();
}

#[test]
#[ignore = "reads target/vm-p3b/ back from the VM"]
fn check_p3b_vm_returns() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/vm-p3b");
    let mut files = Vec::new();
    for sub in ["mutated", "compacted"] {
        let Ok(rd) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("mdb" | "accdb")
            ) {
                files.push((sub, p));
            }
        }
    }
    files.sort();
    if files.is_empty() {
        println!(
            "skipped: no files under {}/mutated or {}/compacted (run scripts/vm/verify-p3b.ps1 first)",
            dir.display(),
            dir.display()
        );
        return;
    }
    let (mut errors, mut text_idx, mut checked, mut stale) = (0, 0, 0, 0);
    for (sub, path) in &files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let label = format!("{sub}/{name}");
        let mut reader = PageReader::open(path).unwrap();
        let rep = super::super::fsck(&mut reader).unwrap();
        let errs: Vec<_> = rep
            .findings
            .iter()
            .filter(|f| f.severity == super::super::Severity::Error)
            .collect();
        assert!(errs.is_empty(), "{label}: {errs:#?}");
        // The tables the output's values file has text orders for.
        let tsv =
            std::fs::read_to_string(dir.join(format!("{name}.values.tsv"))).unwrap_or_default();
        let mut tables: BTreeSet<String> = tsv
            .lines()
            .filter(|l| l.starts_with("textorder\t"))
            .map(|l| l.split('\t').nth(1).unwrap().to_string())
            .collect();
        if tables.is_empty() {
            tables.insert("t_text".into());
        }
        let catalog = read_catalog(&mut reader).unwrap();
        let (mut mine, mut mine_checked, mut mine_stale) = (0, 0, 0);
        let mut others = 0;
        for entry in catalog
            .iter()
            .filter(|e| e.object_type == crate::format::ObjectType::Table)
        {
            let def = read_table_def(&mut reader, &entry.name, entry.table_page).unwrap();
            let Ok(raw) = super::super::tdef_raw::parse(
                &mut super::super::pages::Pages::new(&mut reader),
                entry.table_page,
            ) else {
                continue;
            };
            for (i, idx) in raw.real_idxs.iter().enumerate() {
                let mut has_text = false;
                let mut all_known = true;
                for &(n, _) in &idx.cols {
                    let is_text = def
                        .columns
                        .iter()
                        .any(|c| c.col_num == n && c.col_type == ColumnType::Text);
                    if is_text {
                        has_text = true;
                        all_known &= keys::raw_column(&raw, n)
                            .is_ok_and(|r| Collation::of(r.sort).is_some());
                    }
                }
                if !has_text || !all_known {
                    continue;
                }
                let unchecked = rep.findings.iter().any(|f| {
                    f.kind == super::super::FindingKind::IndexKeyUnchecked
                        && f.object.as_deref() == Some(entry.name.as_str())
                        && f.index == Some(i as u16)
                });
                if !tables.contains(&entry.name) {
                    others += usize::from(unchecked);
                    continue;
                }
                assert!(
                    !unchecked,
                    "{label}: {} index {} (a Text index with a collation) is IndexKeyUnchecked",
                    entry.name,
                    super::index_label(&def, &raw, i)
                );
                mine += 1;
                if rep
                    .index_scopes
                    .get(&(entry.name.clone(), i as u16))
                    .is_some_and(|s| s.checked)
                {
                    mine_checked += 1;
                } else {
                    mine_stale += 1;
                }
            }
        }
        println!(
            "{label}: errors 0, save_eligible {}, text indexes of {tables:?}: {mine} key-checked \
             ({mine_checked} checked, {mine_stale} with a stale node entry), unchecked text \
             indexes of other tables: {others}",
            rep.save_eligible
        );
        errors += errs.len();
        text_idx += mine;
        checked += mine_checked;
        stale += mine_stale;
    }
    println!(
        "{} files, {errors} Error findings, {text_idx} text indexes key-checked ({checked} checked, \
         {stale} stale)",
        files.len()
    );
}

// -- P4 ----------------------------------------------------------------------
//
// `emit_p4_vm_outputs` writes `target/vm-p4/` for `scripts/vm/verify-p4.ps1`
// (D7): per base file one copy written through `WriteSession` (tables made by
// `create_table`, rows by `insert`, indexes by `create_table` and
// `create_index`), `<out>.expect.tsv` and `sha256.txt`.
//
//   cargo test -p jetdb --features write --lib --release -- --ignored emit_p4_vm_outputs --nocapture
//
// Bases (a missing file is skipped): p3-jet4.mdb, p3-ace12.accdb, p3-ace14.accdb
// (output `*-p3.*`, they hold `k_auto`), p4-probe/jet4x-0.mdb (`jet4x-fresh.mdb`:
// Jet4 2002-03, no user table), calcFieldTestV2010.accdb (`ace14-calc.accdb`:
// header sort 1033/0/0 General legacy), p3b-jet4.mdb / p3b-ace14.accdb /
// Sports.accdb (`*-big.*`, `ace14-sports.accdb`: 512 pages or more, so the
// new tdef sits above page 512, G7).
//
// Every output gets `n_all` (every NewType; PrimaryKey on the AutoNumber `id`,
// `ux_t50` unique Text, `ix_desc` (c_double DESC), `ix_comp` (c_long, c_t50
// DESC), `ix_ign` IgnoreNulls (c_int), `ix_req` Required (c_byte); 300 rows),
// `n_empty` (id AutoNumber PK, label Text(30); no rows) and `n_lval` (id Long
// PK, memo Memo, blob Ole; 50 rows of 4 KB to 40 KB). A base with `k_auto` gets
// `create_index` on it: unique `ux_smoke (id DESC, n)` and plain `ix_smoke
// (f DESC, d)`; every other base gets on `n_all`, after the inserts, unique
// `ux_t255 (c_t255)` and plain `ix_late (c_date DESC, c_long)`.
//
// `<out>.expect.tsv`: UTF-8, one line per fact, tab-separated, the first
// field the kind, text fields `escape`d (backslash, tab, LF, CR). Booleans
// of an index line are 1 / 0.
//   meta   <key> <value>
//       base (source file name), file (output name), created (the Access
//       date of the new tables' DateCreate), owner_ref (a pre-existing user
//       table whose `Containers("Tables").Documents(t).Owner` the new tables
//       must share, `-` when the base has none)
//   pre_table <name> <user|system|linked>     every table the base has
//       (catalog type Table 1, linked 4 / 6), the baseline census
//   pre_query <name>                          every query (catalog type 5)
//   table  <name> <new|old> <rows>            a table the checks name, the
//       row count after our edits (`old`: k_auto, which only gets indexes)
//   column <table> <pos> <name> <type> <DAO Type> <DAO Size> <DAO Attributes>
//       a new table's fields in order. `type` is the name of the value
//       rendering: Bool Byte Int Long Single Double Currency Date Guid Text
//       MemoH OleH. Attributes: 1 fixed + 16 auto-increment for AutoLong, 1
//       for the other fixed types, 2 for Text / Memo / Ole (the script masks
//       with 19: dbUpdatableField and the like say nothing about the file).
//   index  <table> <name> <primary> <unique> <ignorenulls> <required> <cols>
//       `cols`: `name` or `name DESC`, joined by `,`
//   value  <table> <keycol> <key> <col> <type> <expected>
//       the cell of the row whose `keycol` is `key`. NULL is `\N`; Single and
//       Double `~<number>` (relative tolerance 1e-6); Currency without
//       trailing zeros; Date `yyyy-MM-dd[ HH:mm:ss]`; Guid `{..}` upper case.
//       MemoH / OleH (Memo and Ole): `L<n>:<sha256 hex>`, n the UTF-16 units
//       of the Memo text (SHA-256 of its UTF-8 bytes) or the bytes of the Ole
//       value (SHA-256 of them).
//   seek   <table> <keycol> <key> <index> <keytype> <Type:value|Type:value..>
//       Seek on the index finds the row whose `keycol` is `key` (the index
//       is unique; the row has no NULL key part).
//   seekk  <table> <keycol> <key> <index> <keytype> <Type:value|...>
//       the same for a plain index: Seek finds a row whose key columns equal
//       the parts (not necessarily row `key`).
//   order  <table> <idcol> - <index> - <cols>
//       the `.Index` scan of the index lists the rows in the order Access's
//       own ORDER BY of `cols` lists them (as `textorder` of P3b).
// Every output also asserts: it reopens, our fsck has no finding the input
// lacked and every real index of the new tables (and of `k_auto`) is checked.

use super::super::ddl::check_collation;
use super::super::{ColumnSpec, IndexSpec, NewType, Order, TableSpec};
use crate::format::ObjectType;

/// The DateCreate of every new table: 2025-12-14 12:00.
const P4_CREATED: f64 = 46005.5;
const P4_ALL_ROWS: usize = 300;
const P4_LVAL_ROWS: usize = 50;

fn p4_col(name: &str, ty: NewType) -> ColumnSpec {
    ColumnSpec {
        name: name.to_string(),
        ty,
    }
}

/// `(name, columns, primary, unique, ignore_nulls, required)`.
fn p4_idx(name: &str, cols: &[(&str, Order)], flags: (bool, bool, bool, bool)) -> IndexSpec {
    IndexSpec {
        name: name.to_string(),
        cols: cols.iter().map(|(c, o)| (c.to_string(), *o)).collect(),
        primary: flags.0,
        unique: flags.1,
        ignore_nulls: flags.2,
        required: flags.3,
    }
}

const P4_PLAIN: (bool, bool, bool, bool) = (false, false, false, false);
const P4_PRIMARY: (bool, bool, bool, bool) = (true, false, false, false);
const P4_UNIQUE: (bool, bool, bool, bool) = (false, true, false, false);

fn p4_all_spec() -> TableSpec {
    use NewType::*;
    TableSpec {
        name: "n_all".into(),
        columns: vec![
            p4_col("id", AutoLong),
            p4_col("c_bool", Bool),
            p4_col("c_byte", Byte),
            p4_col("c_int", Int),
            p4_col("c_long", Long),
            p4_col("c_single", Single),
            p4_col("c_double", Double),
            p4_col("c_cur", Currency),
            p4_col("c_date", DateTime),
            p4_col("c_guid", Guid),
            p4_col("c_t50", Text(50)),
            p4_col("c_t255", Text(255)),
            p4_col("c_memo", Memo),
            p4_col("c_ole", Ole),
        ],
        indexes: vec![
            p4_idx("PrimaryKey", &[("id", Order::Asc)], P4_PRIMARY),
            p4_idx("ux_t50", &[("c_t50", Order::Asc)], P4_UNIQUE),
            p4_idx("ix_desc", &[("c_double", Order::Desc)], P4_PLAIN),
            p4_idx(
                "ix_comp",
                &[("c_long", Order::Asc), ("c_t50", Order::Desc)],
                P4_PLAIN,
            ),
            p4_idx(
                "ix_ign",
                &[("c_int", Order::Asc)],
                (false, false, true, false),
            ),
            p4_idx(
                "ix_req",
                &[("c_byte", Order::Asc)],
                (false, false, false, true),
            ),
        ],
        created: P4_CREATED,
    }
}

fn p4_empty_spec() -> TableSpec {
    TableSpec {
        name: "n_empty".into(),
        columns: vec![
            p4_col("id", NewType::AutoLong),
            p4_col("label", NewType::Text(30)),
        ],
        indexes: vec![p4_idx("PrimaryKey", &[("id", Order::Asc)], P4_PRIMARY)],
        created: P4_CREATED,
    }
}

fn p4_lval_spec() -> TableSpec {
    TableSpec {
        name: "n_lval".into(),
        columns: vec![
            p4_col("id", NewType::Long),
            p4_col("memo", NewType::Memo),
            p4_col("blob", NewType::Ole),
        ],
        indexes: vec![p4_idx("PrimaryKey", &[("id", Order::Asc)], P4_PRIMARY)],
        created: P4_CREATED,
    }
}

/// `(value rendering, DAO Type, DAO Size, DAO Attributes)` of a new column.
fn p4_dao(ty: NewType) -> (&'static str, u32, u32, u32) {
    match ty {
        NewType::Bool => ("Bool", 1, 1, 1),
        NewType::Byte => ("Byte", 2, 1, 1),
        NewType::Int => ("Int", 3, 2, 1),
        NewType::Long => ("Long", 4, 4, 1),
        NewType::AutoLong => ("Long", 4, 4, 17),
        NewType::Currency => ("Currency", 5, 8, 1),
        NewType::Single => ("Single", 6, 4, 1),
        NewType::Double => ("Double", 7, 8, 1),
        NewType::DateTime => ("Date", 8, 8, 1),
        NewType::Text(n) => ("Text", 10, u32::from(n), 2),
        NewType::Ole => ("OleH", 11, 0, 2),
        NewType::Memo => ("MemoH", 12, 0, 2),
        // DAO-DDL stores GUID as a variable column (format notes, F2).
        NewType::Guid => ("Guid", 15, 16, 2),
    }
}

/// Words with mixed case, `_`, spaces and accented Latin letters; the
/// generator keeps a candidate only if the encoder keys it in the file's
/// collation.
const P4_TOKENS: [&str; 18] = [
    "Alpha",
    "beta",
    "GAMMA",
    "delta_x",
    "Omega 7",
    "caf\u{e9}",
    "NA\u{cf}VE",
    "\u{fc}ber",
    "Se\u{f1}or",
    "\u{c5}ngstr\u{f6}m",
    "r\u{e9}sum\u{e9}",
    "MiXeD_CaSe",
    "with space",
    "under_score",
    "\u{e0}\u{e8}\u{ec}\u{f2}\u{f9}",
    "\u{c7}a va",
    "\u{ff}ellow",
    "x1y2",
];

struct P4Text {
    coll: Collation,
    rng: Lcg,
    /// Candidates the encoder refused.
    rejected: usize,
}

impl P4Text {
    fn new(coll: Collation, seed: u64) -> Self {
        Self {
            coll,
            rng: Lcg(seed),
            rejected: 0,
        }
    }

    fn tokens(&mut self, n: usize) -> String {
        let mut s = String::new();
        for j in 0..n {
            if j > 0 {
                s += ["_", " ", "", " "][self.rng.below(4)];
            }
            let t = P4_TOKENS[self.rng.below(P4_TOKENS.len())];
            if self.rng.below(4) == 0 {
                s += &swap_case(t);
            } else {
                s += t;
            }
        }
        s
    }

    /// A keyable value of at most `max` units that ends in the digits of `k`
    /// (different `k`, different value).
    fn keyed(&mut self, k: usize, max: usize) -> String {
        for _ in 0..500 {
            let n = 1 + self.rng.below(3);
            let mut s = self.tokens(n);
            s += ["", " ", "_"][k % 3];
            write!(s, "{k:04}").unwrap();
            if units_len(&s) <= max && key_ok(self.coll, &s) {
                assert!(!s.contains('|'));
                return s;
            }
            self.rejected += 1;
        }
        panic!("no keyable candidate for k = {k}");
    }

    /// A text of about `units` units (not a key), ending in a digit.
    fn long(&mut self, units: usize, k: usize) -> String {
        let mut s = String::new();
        while units_len(&s) < units {
            s += &self.tokens(2);
            s.push(' ');
        }
        write!(s, "{k}").unwrap();
        s
    }
}

/// The values of `n_all` row `i` (1-based), as `insert` takes them; `id` is
/// the AutoNumber.
fn p4_all_row(t: &mut P4Text, i: usize) -> Vec<(&'static str, Value)> {
    let n = i as i64;
    let nl = |m: usize, v: Value| if i.is_multiple_of(m) { Value::Null } else { v };
    let long = match i {
        1 => i32::MIN,
        2 => i32::MAX,
        _ => ((n * 7919) % 2001 - 1000) as i32,
    };
    let int = match i {
        1 => i16::MIN,
        2 => i16::MAX,
        _ => ((n * 997) % 65536 - 32768) as i16,
    };
    let byte = match i {
        1 => 0,
        2 => 255,
        _ => ((n * 37) % 256) as u8,
    };
    let memo = if i.is_multiple_of(25) {
        // > 4 KB: an LVAL chain.
        t.long(4300 + i * 20, i)
    } else if i.is_multiple_of(5) {
        t.long(600, i)
    } else {
        t.long(30, i)
    };
    let c_t50 = t.keyed(i, 50);
    let c_t255 = t.keyed(10_000 + i, 100);
    vec![
        // A Boolean has no NULL (Jet stores No).
        ("c_bool", Value::Bool(i.is_multiple_of(3))),
        ("c_byte", Value::Byte(byte)),
        ("c_int", nl(9, Value::Int(int))),
        ("c_long", nl(10, Value::Long(long))),
        ("c_single", nl(12, Value::Float(i as f32 * 0.25 - 10.0))),
        ("c_double", nl(7, Value::Double(i as f64 * 1.5 - 100.25))),
        ("c_cur", nl(8, money(i128::from(n) * 12_340 - 5_000_000))),
        (
            "c_date",
            nl(
                14,
                date(
                    2000 + n % 25,
                    1 + n % 12,
                    1 + n % 28,
                    n % 24,
                    (n * 7) % 60,
                    (n * 13) % 60,
                ),
            ),
        ),
        (
            "c_guid",
            nl(
                15,
                guid(
                    0x1000_0000 + i as u32,
                    0x2000 + i as u16,
                    0x3000 + (i % 7) as u16,
                    [1, 2, 3, 4, 5, 6, 7, (i % 256) as u8],
                ),
            ),
        ),
        ("c_t50", text(&c_t50)),
        ("c_t255", text(&c_t255)),
        ("c_memo", nl(16, Value::Text(memo))),
        (
            "c_ole",
            nl(13, Value::Binary(bytes(200 + (i * 13) % 300, i))),
        ),
    ]
}

/// The cell text of `v` in a `value` line of a column of `ty`.
fn p4_cell(ty: &str, v: &Value) -> String {
    match (ty, v) {
        (_, Value::Null) => "\\N".into(),
        ("MemoH", Value::Text(t)) => {
            format!("L{}:{}", units_len(t), hex(&Sha256::digest(t.as_bytes())))
        }
        ("OleH", Value::Binary(b)) => format!("L{}:{}", b.len(), hex(&Sha256::digest(b))),
        _ => render(v),
    }
}

/// `a,b DESC`, as `order` and `index` lines list columns.
fn p4_cols_text(cols: &[(String, Order)]) -> String {
    cols.iter()
        .map(|(c, o)| match o {
            Order::Asc => c.clone(),
            Order::Desc => format!("{c} DESC"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The expectation file being built.
struct P4Expect {
    tsv: String,
}

impl P4Expect {
    fn line(&mut self, fields: &[&str]) {
        self.tsv += &fields.join("\t");
        self.tsv.push('\n');
    }

    fn table_header(&mut self, spec: &TableSpec, rows: usize) {
        self.line(&["table", &spec.name, "new", &rows.to_string()]);
        for (pos, c) in spec.columns.iter().enumerate() {
            let (ty, dt, size, attr) = p4_dao(c.ty);
            self.line(&[
                "column",
                &spec.name,
                &pos.to_string(),
                &c.name,
                ty,
                &dt.to_string(),
                &size.to_string(),
                &attr.to_string(),
            ]);
        }
        for i in &spec.indexes {
            self.index(&spec.name, i);
        }
    }

    fn index(&mut self, table: &str, i: &IndexSpec) {
        let b = |f: bool| if f { "1" } else { "0" };
        self.line(&[
            "index",
            table,
            &i.name,
            b(i.primary),
            b(i.primary || i.unique),
            b(i.ignore_nulls),
            b(i.primary || i.required),
            &p4_cols_text(&i.cols),
        ]);
    }

    fn order(&mut self, table: &str, idcol: &str, i: &IndexSpec) {
        self.line(&[
            "order",
            table,
            idcol,
            "-",
            &i.name,
            "-",
            &p4_cols_text(&i.cols),
        ]);
    }

    /// `value` lines of every row of `spec`'s table: `rows` are in column
    /// order, `key` is the position of the key column.
    fn values(&mut self, spec: &TableSpec, key: usize, rows: &[Vec<Value>]) {
        let kc = &spec.columns[key].name;
        for r in rows {
            let k = render(&r[key]);
            for (pos, c) in spec.columns.iter().enumerate() {
                if pos == key {
                    continue;
                }
                let (ty, ..) = p4_dao(c.ty);
                self.line(&[
                    "value",
                    &spec.name,
                    kc,
                    &k,
                    &c.name,
                    ty,
                    &p4_cell(ty, &r[pos]),
                ]);
            }
        }
    }
}

/// `Type:value` of a key part, as `seek` lines list it.
fn p4_part(ty: NewType, v: &Value) -> String {
    let name = match ty {
        NewType::Text(_) => "Text",
        NewType::Long | NewType::AutoLong => "Long",
        other => panic!("no seek key of {other:?}"),
    };
    format!("{name}:{}", render(v))
}

/// Seek lines of `index` over `rows` (a row with a NULL key part has none).
fn p4_seeks(
    e: &mut P4Expect,
    spec: &TableSpec,
    key: usize,
    index: &IndexSpec,
    rows: &[Vec<Value>],
    kind: &str,
) {
    let pos = |name: &str| spec.columns.iter().position(|c| c.name == name).unwrap();
    for r in rows {
        let parts: Vec<_> = index
            .cols
            .iter()
            .map(|(c, _)| (spec.columns[pos(c)].ty, &r[pos(c)]))
            .collect();
        if parts.iter().any(|(_, v)| matches!(v, Value::Null)) {
            continue;
        }
        let keytype = p4_dao(spec.columns[key].ty).0;
        let parts: Vec<_> = parts.iter().map(|(t, v)| p4_part(*t, v)).collect();
        e.line(&[
            kind,
            &spec.name,
            &spec.columns[key].name,
            &render(&r[key]),
            &index.name,
            keytype,
            &parts.join("|"),
        ]);
    }
}

/// The rows of `table` as `rows` lists them, values only.
fn p4_rows(s: &mut WriteSession, table: &str) -> Vec<Vec<Value>> {
    s.rows(table).unwrap().into_iter().map(|(_, v)| v).collect()
}

/// The cells `intent` names are what `rows` holds (the AutoNumber `id` is
/// 1, 2, 3, ...), in column order.
fn p4_check_rows(spec: &TableSpec, intent: &[Vec<(&'static str, Value)>], rows: &[Vec<Value>]) {
    assert_eq!(intent.len(), rows.len(), "{}", spec.name);
    for (n, (want, got)) in intent.iter().zip(rows).enumerate() {
        for (pos, c) in spec.columns.iter().enumerate() {
            let w = want.iter().find(|(name, _)| *name == c.name);
            match w {
                Some((_, v)) => assert_eq!(&got[pos], v, "{} row {n} {}", spec.name, c.name),
                None if c.ty == NewType::AutoLong => {
                    assert_eq!(got[pos], Value::Long(n as i32 + 1), "{} row {n}", spec.name);
                }
                None => assert_eq!(got[pos], Value::Null, "{} row {n} {}", spec.name, c.name),
            }
        }
    }
}

/// Every real index of each of `tables` in `bytes` has a checked scope (and
/// there are `n` of them).
fn p4_assert_checked(bytes: &[u8], tables: &[(&str, Option<usize>)], what: &str) {
    let mut reader = PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap();
    let rep = super::super::fsck(&mut reader).unwrap();
    for (table, n) in tables {
        let scopes: Vec<_> = rep
            .index_scopes
            .iter()
            .filter(|((t, _), _)| t == table)
            .collect();
        if let Some(n) = n {
            assert_eq!(scopes.len(), *n, "{what}: {table} real indexes");
        }
        assert!(!scopes.is_empty(), "{what}: {table} has no index");
        for ((t, i), scope) in scopes {
            assert!(scope.checked, "{what}: {t} index {i} is not checked");
            assert!(scope.digest.is_some(), "{what}: {t} index {i}: no digest");
        }
    }
}

fn p4_fsck(bytes: &[u8]) -> Vec<super::super::Finding> {
    let mut reader = PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap();
    super::super::fsck(&mut reader).unwrap().findings
}

/// One output: the file's bytes and its expectation text.
fn p4_make(src: &Path, base: &str, out_name: &str, seed: u64) -> (Vec<u8>, String) {
    let mut s = WriteSession::open(src).unwrap_or_else(|e| panic!("{out_name}: {e}"));
    let source = s.source_report.findings.clone();
    let (_, sort, coll) = check_collation(&mut s, "p4 vm outputs").unwrap();
    let pages = s.reader.page_count();
    let mut e = P4Expect { tsv: String::new() };
    e.line(&["meta", "base", base]);
    e.line(&["meta", "file", out_name]);
    e.line(&["meta", "created", &P4_CREATED.to_string()]);

    // The baseline census.
    let mut pre = s.catalog().unwrap();
    pre.sort_by(|a, b| a.name.cmp(&b.name));
    let mut owner_ref = "-".to_string();
    for c in &pre {
        match c.object_type {
            ObjectType::Table | ObjectType::LinkedTable | ObjectType::LinkedOdbcTable => {
                let linked = c.object_type != ObjectType::Table;
                let system = c.is_system_or_hidden()
                    || ["MSys", "USys", "~"].iter().any(|p| c.name.starts_with(p));
                let kind = if linked {
                    "linked"
                } else if system {
                    "system"
                } else {
                    "user"
                };
                if kind == "user" && owner_ref == "-" {
                    owner_ref = c.name.clone();
                }
                e.line(&["pre_table", &escape(&c.name), kind]);
            }
            ObjectType::Query => e.line(&["pre_query", &escape(&c.name)]),
            _ => {}
        }
    }
    e.line(&["meta", "owner_ref", &escape(&owner_ref)]);

    // create_index on k_auto first, while the file is still short: on ACE12
    // the DDL matrix allows only pages below 512 (caps::ddl), and the n_all
    // rows below push the end of the file past it.
    let k_auto_ux = p4_idx(
        "ux_smoke",
        &[("id", Order::Desc), ("n", Order::Asc)],
        P4_UNIQUE,
    );
    let k_auto_ix = p4_idx(
        "ix_smoke",
        &[("f", Order::Desc), ("d", Order::Asc)],
        P4_PLAIN,
    );
    let has_k_auto = s.table_def("k_auto").is_ok();
    if has_k_auto {
        s.create_index("k_auto", &k_auto_ux)
            .unwrap_or_else(|e| panic!("{out_name}: create index ux_smoke: {e}"));
        s.create_index("k_auto", &k_auto_ix)
            .unwrap_or_else(|e| panic!("{out_name}: create index ix_smoke: {e}"));
    }

    // Tables.
    let all = p4_all_spec();
    let empty = p4_empty_spec();
    let lval = p4_lval_spec();
    for spec in [&all, &empty, &lval] {
        s.create_table(spec)
            .unwrap_or_else(|e| panic!("{out_name}: create {}: {e}", spec.name));
    }
    let tdefs: Vec<String> = [&all, &empty, &lval]
        .iter()
        .map(|spec| {
            let page = s
                .catalog()
                .unwrap()
                .into_iter()
                .find(|c| c.name == spec.name)
                .unwrap()
                .table_page;
            format!(
                "{} tdef page {page} ({} 512)",
                spec.name,
                if page < 512 { "below" } else { "above" }
            )
        })
        .collect();

    let mut gen = P4Text::new(coll, seed);
    let intent: Vec<_> = (1..=P4_ALL_ROWS).map(|i| p4_all_row(&mut gen, i)).collect();
    for row in &intent {
        s.insert("n_all", row)
            .unwrap_or_else(|e| panic!("{out_name}: insert n_all: {e}"));
    }
    let lval_intent: Vec<Vec<(&'static str, Value)>> = (1..=P4_LVAL_ROWS)
        .map(|i| {
            vec![
                ("id", Value::Long(i as i32)),
                ("memo", Value::Text(gen.long(4200 + i * 700, i))),
                (
                    "blob",
                    if i % 10 == 0 {
                        Value::Null
                    } else {
                        Value::Binary(bytes(3000 + i * 500, i))
                    },
                ),
            ]
        })
        .collect();
    for row in &lval_intent {
        s.insert("n_lval", row)
            .unwrap_or_else(|e| panic!("{out_name}: insert n_lval: {e}"));
    }

    // Indexes added later.
    let mut all_indexes = all.indexes.clone();
    let mut checked: Vec<(&str, Option<usize>)> = vec![("n_empty", Some(1)), ("n_lval", Some(1))];
    let mut k_auto_lines: Vec<String> = Vec::new();
    if has_k_auto {
        let (ux, ix) = (k_auto_ux, k_auto_ix);
        let def = s.table_def("k_auto").unwrap();
        let rows = p4_rows(&mut s, "k_auto");
        let pos = |n: &str| def.columns.iter().position(|c| c.name == n).unwrap();
        let (idp, np) = (pos("id"), pos("n"));
        let mut x = P4Expect { tsv: String::new() };
        x.line(&["table", "k_auto", "old", &rows.len().to_string()]);
        x.index("k_auto", &ux);
        x.index("k_auto", &ix);
        let mut seeks = 0;
        for r in &rows {
            if matches!(r[np], Value::Null) {
                continue;
            }
            x.line(&[
                "seek",
                "k_auto",
                "id",
                &render(&r[idp]),
                "ux_smoke",
                "Long",
                &format!("Long:{}|Long:{}", render(&r[idp]), render(&r[np])),
            ]);
            seeks += 1;
        }
        x.order("k_auto", "id", &ux);
        x.order("k_auto", "id", &ix);
        k_auto_lines.push(x.tsv);
        println!(
            "  {out_name}: k_auto {} rows, ux_smoke / ix_smoke, {seeks} seeks",
            rows.len()
        );
        checked.push(("k_auto", None));
    } else {
        let ux = p4_idx("ux_t255", &[("c_t255", Order::Asc)], P4_UNIQUE);
        let ix = p4_idx(
            "ix_late",
            &[("c_date", Order::Desc), ("c_long", Order::Asc)],
            P4_PLAIN,
        );
        s.create_index("n_all", &ux).unwrap();
        s.create_index("n_all", &ix).unwrap();
        all_indexes.push(ux);
        all_indexes.push(ix);
    }
    checked.push(("n_all", Some(all_indexes.len())));

    // Read back, and write the expectation.
    let all_rows = p4_rows(&mut s, "n_all");
    p4_check_rows(&all, &intent, &all_rows);
    let lval_rows = p4_rows(&mut s, "n_lval");
    p4_check_rows(&lval, &lval_intent, &lval_rows);
    assert!(p4_rows(&mut s, "n_empty").is_empty());

    let mut all_spec = all.clone();
    all_spec.indexes = all_indexes.clone();
    e.table_header(&all_spec, all_rows.len());
    e.values(&all, 0, &all_rows);
    for i in &all_indexes {
        e.order("n_all", "id", i);
        let unique = i.primary || i.unique;
        if unique {
            p4_seeks(&mut e, &all, 0, i, &all_rows, "seek");
        } else if i.name == "ix_comp" {
            p4_seeks(&mut e, &all, 0, i, &all_rows, "seekk");
        }
    }
    e.table_header(&empty, 0);
    e.order("n_empty", "id", &empty.indexes[0]);
    e.table_header(&lval, lval_rows.len());
    e.values(&lval, 0, &lval_rows);
    e.order("n_lval", "id", &lval.indexes[0]);
    p4_seeks(&mut e, &lval, 0, &lval.indexes[0], &lval_rows, "seek");
    for l in &k_auto_lines {
        e.tsv += l;
    }

    // The save.
    let mut out = Vec::new();
    s.save_to(&mut out)
        .unwrap_or_else(|er| panic!("{out_name}: the save refuses: {er}"));
    assert_eq!(
        p4_fsck(&out),
        source,
        "{out_name}: findings the input lacked"
    );
    p4_assert_checked(&out, &checked, out_name);
    let mut again = WriteSession::from_bytes(out.clone())
        .unwrap_or_else(|er| panic!("{out_name}: does not reopen: {er}"));
    assert_eq!(p4_rows(&mut again, "n_all"), all_rows, "{out_name}");
    assert_eq!(p4_rows(&mut again, "n_lval"), lval_rows, "{out_name}");
    println!(
        "{out_name}: from {base} ({pages} pages, sort {}/{}/{}, {coll:?}); {}; n_all {} rows, \
         {} indexes; n_lval {} rows; n_empty 0 rows; {} candidates refused by the encoder",
        u16::from_le_bytes([sort[0], sort[1]]),
        sort[2],
        sort[3],
        tdefs.join(", "),
        all_rows.len(),
        all_indexes.len(),
        lval_rows.len(),
        gen.rejected
    );
    (out, e.tsv)
}

/// `(source file, output name, seed)` of every P4 output.
fn p4_bases() -> Vec<(PathBuf, &'static str, u64)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let corpus = |rel: &str| root.join("../../testdata").join(rel);
    vec![
        (fixture_path("p3-jet4.mdb"), "jet4-p3.mdb", 41),
        (fixture_path("p3-ace12.accdb"), "ace12-p3.accdb", 42),
        (fixture_path("p3-ace14.accdb"), "ace14-p3.accdb", 43),
        (fixture_path("p4-probe/jet4x-0.mdb"), "jet4x-fresh.mdb", 44),
        (
            corpus("V2010/calcFieldTestV2010.accdb"),
            "ace14-calc.accdb",
            45,
        ),
        (fixture_path("p3b-jet4.mdb"), "jet4-big.mdb", 46),
        (fixture_path("p3b-ace14.accdb"), "ace14-big.accdb", 47),
        (
            corpus("saveastext/SportsAdmin/Sports.accdb"),
            "ace14-sports.accdb",
            48,
        ),
    ]
}

#[test]
#[ignore = "writes target/vm-p4/ for the VM check"]
fn emit_p4_vm_outputs() {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/vm-p4");
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();
    let mut sums = String::new();
    let mut written = 0;
    for (src, name, seed) in p4_bases() {
        if !src.exists() {
            println!("skipping {name}: {} not found", src.display());
            continue;
        }
        let base = src.file_name().unwrap().to_string_lossy().to_string();
        let (bytes, tsv) = p4_make(&src, &base, name, seed);
        let path = out.join(name);
        std::fs::write(&path, &bytes).unwrap();
        std::fs::write(out.join(format!("{name}.expect.tsv")), tsv).unwrap();
        // The unmodified base, so verify-p4.ps1 can tell a table DAO hides on
        // the base too (complex-type tables) from one the output lost.
        std::fs::copy(&src, out.join(format!("{name}.base"))).unwrap();
        writeln!(sums, "{}  {name}", sha256_hex(&path)).unwrap();
        println!("wrote {}", path.display());
        written += 1;
    }
    std::fs::write(out.join("sha256.txt"), sums).unwrap();
    println!("{written} outputs under {}", out.display());
}

#[test]
#[ignore = "reads target/vm-p4/ back from the VM"]
fn check_p4_vm_returns() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/vm-p4");
    let mut files = Vec::new();
    for sub in ["mutated", "compacted"] {
        let Ok(rd) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("mdb" | "accdb")
            ) {
                files.push((sub, p));
            }
        }
    }
    files.sort();
    if files.is_empty() {
        println!(
            "skipped: no files under {}/mutated or {}/compacted (run scripts/vm/verify-p4.ps1 first)",
            dir.display(),
            dir.display()
        );
        return;
    }
    // Compact renumbers real indexes, pages and rows, so findings are
    // compared as counts per (kind, object): a return may not have more of
    // one than the input had.
    let key = |f: &super::super::Finding| (format!("{:?}", f.kind), f.object.clone());
    let count = |fs: &mut dyn Iterator<Item = &super::super::Finding>| {
        let mut m = std::collections::BTreeMap::new();
        for f in fs {
            *m.entry(key(f)).or_insert(0usize) += 1;
        }
        m
    };
    let mut errors = 0;
    for (sub, path) in &files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let label = format!("{sub}/{name}");
        let mut reader = PageReader::open(path).unwrap();
        let rep = super::super::fsck(&mut reader).unwrap();
        let errs: Vec<_> = rep
            .findings
            .iter()
            .filter(|f| f.severity == super::super::Severity::Error)
            .collect();
        assert!(errs.is_empty(), "{label}: {errs:#?}");
        // Findings the input (our output) did not have.
        let input = dir.join(&name);
        let known = match std::fs::read(&input) {
            Ok(b) => count(&mut p4_fsck(&b).iter()),
            Err(_) => {
                println!("{label}: no input {name} beside the returns, findings not compared");
                count(&mut rep.findings.iter())
            }
        };
        let new: Vec<_> = count(&mut rep.findings.iter())
            .into_iter()
            .filter(|(k, n)| known.get(k).copied().unwrap_or(0) < *n)
            .collect();
        assert!(
            new.is_empty(),
            "{label}: more findings than the input had ((kind, object), count): {new:?}\n{:#?}",
            rep.findings
        );
        println!(
            "{label}: errors 0, {} findings (all in the input), save_eligible {}",
            rep.findings.len(),
            rep.save_eligible
        );
        errors += errs.len();
    }
    println!("{} files, {errors} Error findings", files.len());
}
