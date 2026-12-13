//! The row model against the corpus: the byte oracle first, then `set` and
//! the insert layout.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::super::pages::{Pages, FLAG_TARGET};
use super::super::tdef_raw::{self, RawTdef};
use super::super::WriteSession;
use super::*;
use crate::encoding::TextEncoding;
use crate::file::PageReader;
use crate::format::{JetVersion, ObjectType};
use crate::table::{read_table_def, ColumnDef, TableDef};

pub(in crate::write) fn corpus_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let path = e.path();
        if path.is_dir() {
            corpus_files(&path, out);
        } else if matches!(
            path.extension().and_then(|x| x.to_str()),
            Some("mdb" | "accdb")
        ) {
            out.push(path);
        }
    }
}

/// The corpus files `WriteSession::from_bytes` accepts, by path, with their
/// version. Computed once: the session runs the whole checker.
fn eligible() -> &'static [(PathBuf, JetVersion)] {
    static FILES: OnceLock<Vec<(PathBuf, JetVersion)>> = OnceLock::new();
    FILES.get_or_init(|| {
        let mut files = Vec::new();
        corpus_files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
            &mut files,
        );
        files
            .into_iter()
            .filter_map(|path| {
                let bytes = std::fs::read(&path).unwrap();
                WriteSession::from_bytes(bytes.clone()).ok()?;
                let version = PageReader::open_reader(Cursor::new(bytes))
                    .unwrap()
                    .header()
                    .version;
                Some((path, version))
            })
            .collect()
    })
}

/// A table of a corpus file with its live rows: slots flagged 0 and 0x8000.
pub(in crate::write) struct Tbl {
    pub file: String,
    pub path: PathBuf,
    pub def: TableDef,
    pub raw: RawTdef,
    pub rows: Vec<Vec<u8>>,
}

impl Tbl {
    fn has_var(&self) -> bool {
        self.def.columns.iter().any(|c| !c.is_fixed)
    }
}

/// Calls `f` for every table of every save-eligible file, MSysObjects
/// included, with the version of its file.
pub(in crate::write) fn for_each_table(mut f: impl FnMut(JetVersion, &Tbl)) {
    for (path, version) in eligible() {
        let bytes = std::fs::read(path).unwrap();
        let mut reader = PageReader::open_reader(Cursor::new(bytes)).unwrap();
        let mut tables = vec![("MSysObjects".to_string(), crate::format::CATALOG_PAGE)];
        for e in crate::catalog::read_catalog(&mut reader).unwrap() {
            if e.object_type == ObjectType::Table {
                tables.push((e.name, e.table_page));
            }
        }
        for (name, page) in tables {
            let Ok(def) = read_table_def(&mut reader, &name, page) else {
                continue;
            };
            let mut pc = Pages::new(&mut reader);
            let Ok(raw) = tdef_raw::parse(&mut pc, page) else {
                continue;
            };
            let mut rows = Vec::new();
            for &p in &def.data_pages {
                let Ok(pg) = pc.get(p) else { continue };
                let Some(dp) = &pg.data else { continue };
                for slot in dp.slots.iter().filter(|s| s.ok) {
                    if slot.flags == 0 || slot.flags == FLAG_TARGET {
                        rows.push(pg.bytes[slot.start..slot.end].to_vec());
                    }
                }
            }
            f(
                *version,
                &Tbl {
                    path: path.clone(),
                    file: path.file_name().unwrap().to_string_lossy().into_owned(),
                    def,
                    raw,
                    rows,
                },
            );
        }
    }
}

fn cohort_line(label: &str, counts: &BTreeMap<String, usize>) {
    println!("{label}: {counts:?}");
}

#[test]
fn raw_row_roundtrip_is_byte_identical() {
    let mut per_cohort: BTreeMap<String, usize> = BTreeMap::new();
    let mut tables = 0;
    let mut failures = Vec::new();
    for_each_table(|version, t| {
        tables += 1;
        for r in &t.rows {
            *per_cohort.entry(format!("{version:?}")).or_default() += 1;
            let back = raw_row(r, t.has_var()).map(|rr| rr.to_bytes());
            if !matches!(&back, Ok(b) if b == r) && failures.len() < 10 {
                failures.push(format!(
                    "{} {}: {} bytes, {:?}",
                    t.file,
                    t.def.name,
                    r.len(),
                    back.map(|b| b.len()).map_err(|d| d.detail)
                ));
            }
        }
    });
    cohort_line("rows round-tripped per cohort", &per_cohort);
    println!("{tables} tables");
    assert!(failures.is_empty(), "{failures:#?}");
    for v in ["Jet4", "Ace12", "Ace14"] {
        assert!(per_cohort.get(v).copied().unwrap_or(0) > 1000, "{v}");
    }
}

// --- synthetic tables -----------------------------------------------------

fn col(
    name: &str,
    col_type: ColumnType,
    col_num: u16,
    var_col_num: u16,
    fixed_offset: u16,
    col_size: u16,
    is_fixed: bool,
) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        col_type,
        col_num,
        var_col_num,
        fixed_offset,
        col_size,
        flags: 0,
        is_fixed,
        scale: 0,
        precision: 0,
        is_calculated: false,
        display_index: col_num,
        complex_id: None,
    }
}

fn def(columns: Vec<ColumnDef>) -> TableDef {
    TableDef {
        name: "T".into(),
        num_rows: 0,
        num_cols: columns.len() as u16,
        num_var_cols: columns.iter().filter(|c| !c.is_fixed).count() as u16,
        columns,
        indexes: Vec::new(),
        data_pages: Vec::new(),
        text_encoding: TextEncoding::Unicode,
    }
}

fn long(n: u16, off: u16) -> ColumnDef {
    col("l", ColumnType::Long, n, 0, off, 4, true)
}

fn byte(n: u16, off: u16) -> ColumnDef {
    col("by", ColumnType::Byte, n, 0, off, 1, true)
}

fn boolean(n: u16, off: u16) -> ColumnDef {
    col("b", ColumnType::Boolean, n, 0, off, 0, true)
}

fn text(n: u16, var: u16) -> ColumnDef {
    col("t", ColumnType::Text, n, var, 0, 50, false)
}

/// Long at 0, Boolean sharing offset 0, Byte at 4, two Text columns: five
/// columns, two variable.
fn mixed() -> (TableDef, [ColumnDef; 5]) {
    let cols = [
        long(0, 0),
        boolean(1, 0),
        text(2, 0),
        text(3, 1),
        byte(4, 4),
    ];
    (def(cols.to_vec()), cols)
}

fn bit(rr: &RawRow, n: usize) -> bool {
    rr.mask[n / 8] & (1 << (n % 8)) != 0
}

fn is_unsupported<T>(r: Result<T, WriteError>, words: &[&str]) -> bool {
    match r {
        Err(WriteError::Unsupported(m)) => words.iter().all(|w| m.contains(w)),
        _ => false,
    }
}

// --- set ------------------------------------------------------------------

#[test]
fn set_places_by_is_fixed() {
    let (d, [a, b, t, u, c]) = mixed();
    let mut rr = RawRow::empty(&d, 5, 2).unwrap();
    assert_eq!(rr.head.len(), 5);
    rr.set("T", &a, Encoded::Fixed(vec![1, 2, 3, 4])).unwrap();
    rr.set("T", &c, Encoded::Fixed(vec![9])).unwrap();
    rr.set("T", &b, Encoded::Bool(true)).unwrap();
    // The second variable column has column number 3 and variable number 1.
    rr.set("T", &u, Encoded::Var(b"uu".to_vec())).unwrap();
    assert_eq!(rr.head, [1, 2, 3, 4, 9], "the Boolean shares offset 0");
    assert_eq!(rr.vars, [b"".to_vec(), b"uu".to_vec()]);
    assert!([0, 1, 3, 4].iter().all(|&n| bit(&rr, n)) && !bit(&rr, 2));
    rr.set("T", &t, Encoded::Var(b"t".to_vec())).unwrap();
    assert_eq!(rr.vars, [b"t".to_vec(), b"uu".to_vec()]);
    // NULL zeroes a fixed column and empties a variable one, clearing the bits.
    rr.set("T", &a, Encoded::Null).unwrap();
    rr.set("T", &u, Encoded::Null).unwrap();
    rr.set("T", &b, Encoded::Bool(false)).unwrap();
    assert_eq!(rr.head, [0, 0, 0, 0, 9]);
    assert_eq!(rr.vars, [b"t".to_vec(), Vec::new()]);
    assert!(!bit(&rr, 0) && !bit(&rr, 1) && !bit(&rr, 3) && bit(&rr, 2) && bit(&rr, 4));
    // The bytes are those of a row the readers crack the same way.
    let bytes = rr.to_bytes();
    assert_eq!(raw_row(&bytes, true).ok().unwrap(), rr);
}

#[test]
fn refuses_type_fixed_mismatch() {
    let (d, _) = mixed();
    let fixed_text = col("ft", ColumnType::Text, 2, 0, 5, 8, true);
    let var_long = col("vl", ColumnType::Long, 3, 1, 0, 4, false);
    let mut before = RawRow::empty(&d, 5, 2).unwrap();
    // Long enough for the fixed Text, so only its type refuses it.
    before.head.resize(13, 0);
    for (c, v) in [
        (&fixed_text, Encoded::Var(b"x".to_vec())),
        (&fixed_text, Encoded::Fixed(vec![0; 8])),
        (&fixed_text, Encoded::Null),
        // A fixed-size type stored as variable takes fixed bytes, never
        // variable ones, as the readers' `stored_value` decodes them.
        (&var_long, Encoded::Var(vec![0; 4])),
        (&var_long, Encoded::Fixed(vec![0; 3])),
    ] {
        let mut rr = before.clone();
        assert!(
            is_unsupported(rr.set("T", c, v.clone()), &["T", c.name.as_str()]),
            "{} {v:?}",
            c.name
        );
        assert_eq!(rr, before, "a refused set changes nothing");
    }
    // The fixed bytes of a Long stored as variable go in its variable slot,
    // and NULL empties it.
    let mut rr = before.clone();
    rr.set("T", &var_long, Encoded::Fixed(vec![1, 2, 3, 4]))
        .unwrap();
    assert_eq!(rr.vars[1], [1, 2, 3, 4]);
    assert_eq!(rr.head, before.head);
    assert!(bit(&rr, 3));
    rr.set("T", &var_long, Encoded::Null).unwrap();
    assert_eq!(rr, before);
    // A value of the wrong kind or length for an honest column.
    let (_, [a, b, t, ..]) = mixed();
    for (c, v) in [
        (&a, Encoded::Var(vec![0; 4])),
        (&a, Encoded::Fixed(vec![0; 3])),
        (&a, Encoded::Bool(true)),
        (&t, Encoded::Fixed(vec![0])),
        (&b, Encoded::Fixed(vec![0])),
        (&b, Encoded::Var(vec![0])),
    ] {
        let mut rr = before.clone();
        assert!(rr.set("T", c, v.clone()).is_err(), "{} {v:?}", c.name);
        assert_eq!(rr, before);
    }
}

#[test]
fn set_refuses_short_row_columns() {
    let (d, [a, b, t, u, c]) = mixed();
    let mut rr = RawRow::empty(&d, 5, 2).unwrap();
    // A row written when the table had three columns, one variable, and a
    // fixed area of four bytes.
    rr.col_count = 3;
    rr.mask = vec![0];
    rr.vars.truncate(1);
    rr.head.truncate(4);
    let before = rr.clone();
    let beyond_head = col("e", ColumnType::Long, 1, 0, 2, 4, true);
    for (c, v) in [
        (&u, Encoded::Var(b"x".to_vec())),
        (&u, Encoded::Null),
        (&c, Encoded::Fixed(vec![1])),
        (&boolean(3, 0), Encoded::Bool(true)),
        (&beyond_head, Encoded::Fixed(vec![0; 4])),
    ] {
        assert!(
            is_unsupported(rr.set("T", c, v.clone()), &["T", c.name.as_str()]),
            "{} {v:?}",
            c.name
        );
        assert_eq!(rr, before);
    }
    // What the row does have still works.
    rr.set("T", &a, Encoded::Fixed(vec![1; 4])).unwrap();
    rr.set("T", &t, Encoded::Var(b"x".to_vec())).unwrap();
    rr.set("T", &b, Encoded::Bool(true)).unwrap();

    // The rows of the corpus that predate a column.
    let (mut short_rows, mut refused) = (0, 0);
    for_each_table(|_, t| {
        for r in &t.rows {
            let Ok(rr) = raw_row(r, t.has_var()) else {
                continue;
            };
            let missing: Vec<&ColumnDef> = t
                .def
                .columns
                .iter()
                .filter(|c| {
                    let n = usize::from(c.col_num);
                    let k = usize::from(c.var_col_num);
                    let end = usize::from(c.fixed_offset) + fixed_len(c);
                    n >= usize::from(rr.col_count)
                        || (!c.is_fixed && k >= rr.vars.len())
                        || (c.is_fixed && c.col_type != ColumnType::Boolean && end > rr.head.len())
                })
                .collect();
            if missing.is_empty() {
                continue;
            }
            short_rows += 1;
            for c in missing {
                let mut x = rr.clone();
                assert!(x.set(&t.def.name, c, Encoded::Null).is_err(), "{}", t.file);
                assert_eq!(x, rr);
                refused += 1;
            }
        }
    });
    println!("corpus: {short_rows} short rows, {refused} refused sets");
}

#[test]
fn pad_keeps_eod_before_gap() {
    let (d, [a, _, t, u, _]) = mixed();
    let mut rr = RawRow::empty(&d, 5, 2).unwrap();
    rr.set("T", &a, Encoded::Fixed(vec![7; 4])).unwrap();
    rr.set(
        "T",
        &t,
        Encoded::Var("hé".encode_utf16().flat_map(u16::to_le_bytes).collect()),
    )
    .unwrap();
    rr.set("T", &u, Encoded::Var(b"zz".to_vec())).unwrap();
    let plain = rr.to_bytes();
    let mut padded = rr.clone();
    padded.pad_to(plain.len() + 7);
    let bytes = padded.to_bytes();
    assert_eq!(bytes.len(), plain.len() + 7);
    let c = crack(&bytes, true).ok().unwrap();
    let eod = 2 + rr.head.len() + rr.vars.iter().map(Vec::len).sum::<usize>();
    assert_eq!(c.var_offsets.last(), Some(&eod), "eod stays before the gap");
    assert_eq!(c.fixed_end - eod, 7);
    let back = raw_row(&bytes, true).ok().unwrap();
    assert_eq!(back.vars, rr.vars);
    assert_eq!(back.gap, [0; 7]);
    // Already long enough: unchanged.
    padded.pad_to(3);
    assert_eq!(padded.to_bytes(), bytes);

    // Without variable columns the padding goes to the end of the fixed area.
    let nv = def(vec![long(0, 0), boolean(1, 0)]);
    let mut rr = RawRow::empty(&nv, 2, 0).unwrap();
    let before = rr.to_bytes();
    rr.pad_to(before.len() + 3);
    let bytes = rr.to_bytes();
    assert_eq!(bytes.len(), before.len() + 3);
    assert_eq!(&bytes[..6], &before[..6]);
    assert_eq!(bytes.last(), before.last(), "the mask stays last");
}

// --- raw_row on hostile rows ------------------------------------------------

/// A row with one variable column holding `data`, no fixed area.
fn one_var_row(data: &[u8]) -> Vec<u8> {
    let rr = RawRow {
        col_count: 1,
        head: Vec::new(),
        vars: vec![data.to_vec()],
        gap: Vec::new(),
        mask: vec![1],
        has_var: true,
    };
    rr.to_bytes()
}

#[test]
fn raw_row_rejects_first_offset_below_2() {
    let mut row = one_var_row(b"abcd");
    // [cc cc][a b c d][eod][off0][count][mask]
    let off0 = row.len() - 1 - 2 - 2;
    for bad_first in [0u16, 1] {
        row[off0..off0 + 2].copy_from_slice(&bad_first.to_le_bytes());
        let err = raw_row(&row, true).expect_err("must refuse");
        assert_eq!(err.kind, FindingKind::RowDecode);
        assert!(err.detail.contains("starts at"), "{}", err.detail);
    }
    row[off0..off0 + 2].copy_from_slice(&2u16.to_le_bytes());
    assert!(raw_row(&row, true).is_ok());
}

#[test]
fn raw_row_rejects_first_offset_past_table() {
    let mut row = one_var_row(b"abcd");
    let off0 = row.len() - 1 - 2 - 2;
    let table_start = off0 - 2;
    for past in [table_start + 1, 0x7FFF, 0xFFFF] {
        row[off0..off0 + 2].copy_from_slice(&(past as u16).to_le_bytes());
        let err = raw_row(&row, true).expect_err("must refuse");
        assert_eq!(err.kind, FindingKind::RowDecode);
    }
    // And with no variable data at all.
    let mut empty = one_var_row(b"");
    let off0 = empty.len() - 1 - 2 - 2;
    empty[off0..off0 + 2].copy_from_slice(&0x400u16.to_le_bytes());
    assert!(raw_row(&empty, true).is_err());
}

#[test]
fn raw_row_never_panics_and_inverts_whatever_it_accepts() {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut accepted = 0;
    for _ in 0..200_000 {
        let len = (next() % 24) as usize;
        let row: Vec<u8> = (0..len)
            .map(|_| match next() % 4 {
                0 => 0,
                1 => (next() % 4) as u8,
                2 => (next() % 24) as u8,
                _ => next() as u8,
            })
            .collect();
        for has_var in [false, true] {
            if let Ok(rr) = raw_row(&row, has_var) {
                accepted += 1;
                assert_eq!(rr.to_bytes(), row, "{row:?} {has_var}");
                assert_eq!(rr.len(), row.len());
            }
        }
    }
    assert!(accepted > 1000, "{accepted}");
}

// --- empty ------------------------------------------------------------------

#[test]
fn empty_refuses_var_rule_mismatch_and_overlap() {
    let (d, _) = mixed();
    assert!(RawRow::empty(&d, 5, 2).is_ok());
    // The tdef counts variable columns the columns do not have, or the reverse.
    assert!(is_unsupported(RawRow::empty(&d, 5, 0), &["T", "variable"]));
    let nv = def(vec![long(0, 0), byte(1, 4)]);
    assert!(RawRow::empty(&nv, 2, 0).is_ok());
    assert!(is_unsupported(RawRow::empty(&nv, 2, 1), &["T", "variable"]));
    // A column number past the column slots of the tdef.
    assert!(is_unsupported(RawRow::empty(&d, 4, 2), &["T", "column"]));
    // Non-Boolean fixed ranges that overlap, in any order.
    for (x, y) in [
        (long(0, 0), byte(1, 3)),
        (byte(0, 3), long(1, 0)),
        (long(0, 0), long(1, 0)),
    ] {
        let o = def(vec![x, y]);
        assert!(is_unsupported(RawRow::empty(&o, 2, 0), &["T", "overlap"]));
    }
    // Touching ranges, and Booleans on top of a column, are normal.
    let ok = def(vec![
        long(0, 0),
        byte(1, 4),
        boolean(2, 0),
        boolean(3, 4),
        boolean(4, 4),
    ]);
    let rr = RawRow::empty(&ok, 5, 0).unwrap();
    assert_eq!(rr.head, [0; 5]);
    // A Boolean past the end of the other columns adds no byte.
    let high = def(vec![long(0, 0), boolean(1, 9)]);
    assert_eq!(RawRow::empty(&high, 2, 0).unwrap().head.len(), 4);
    // The shape of a fresh row.
    let (d, _) = mixed();
    let rr = RawRow::empty(&d, 5, 2).unwrap();
    assert_eq!(
        (rr.col_count, rr.vars.len(), rr.gap.len(), rr.mask.len()),
        (5, 2, 0, 1)
    );
    assert_eq!(rr.to_bytes().len(), 2 + 5 + 6 + 2 + 1);
    let wide = def(vec![long(0, 0), text(8, 0)]);
    assert_eq!(RawRow::empty(&wide, 9, 1).unwrap().mask, [0, 0]);
}

#[test]
fn bool_only_table_insert_refused() {
    let only = def(vec![boolean(0, 0), boolean(1, 0)]);
    assert!(is_unsupported(
        RawRow::empty(&only, 2, 0),
        &["T", "Boolean"]
    ));
    assert!(is_unsupported(
        RawRow::empty(&def(Vec::new()), 0, 0),
        &["T"]
    ));
    // A Boolean with a variable column is an ordinary table.
    let ok = def(vec![boolean(0, 0), text(1, 0)]);
    let rr = RawRow::empty(&ok, 2, 1).unwrap();
    assert!(rr.head.is_empty());
}

#[test]
fn row_over_4060_refused() {
    let (d, [_, _, t, u, _]) = mixed();
    let mut rr = RawRow::empty(&d, 5, 2).unwrap();
    let room = MAX_ROW - rr.len();
    rr.set("T", &t, Encoded::Var(vec![1; room])).unwrap();
    assert_eq!(rr.len(), MAX_ROW);
    assert_eq!(rr.to_bytes().len(), MAX_ROW);
    let before = rr.clone();
    assert!(is_unsupported(
        rr.set("T", &u, Encoded::Var(vec![1])),
        &["T", "4060"]
    ));
    assert!(is_unsupported(
        rr.set("T", &t, Encoded::Var(vec![1; room + 1])),
        &["T", "4060"]
    ));
    assert_eq!(rr, before);
    // Shrinking is allowed, and so is a change that does not grow a long row.
    rr.set("T", &t, Encoded::Var(vec![1; room - 1])).unwrap();
    let mut long_row = before.clone();
    long_row.vars[0].push(0);
    long_row
        .set("T", &long(0, 0), Encoded::Fixed(vec![1; 4]))
        .unwrap();
    // A fixed area that alone passes the limit.
    let far = def(vec![long(0, 5000), text(1, 0)]);
    assert!(is_unsupported(RawRow::empty(&far, 2, 1), &["T", "4060"]));
    // Padding never goes past the limit.
    let mut p = RawRow::empty(&d, 5, 2).unwrap();
    p.pad_to(MAX_ROW + 1);
    assert_eq!(p.gap.len(), 0);
}

// --- corpus: set and insert ---------------------------------------------------

/// Types the writer accepts (docs/write-plan-p2.md, value encoders).
fn allowlisted(t: ColumnType) -> bool {
    matches!(
        t,
        ColumnType::Boolean
            | ColumnType::Byte
            | ColumnType::Int
            | ColumnType::Long
            | ColumnType::Float
            | ColumnType::Double
            | ColumnType::Money
            | ColumnType::Numeric
            | ColumnType::Timestamp
            | ColumnType::Guid
            | ColumnType::Text
            | ColumnType::Binary
            | ColumnType::Memo
            | ColumnType::Ole
    )
}

/// The value the row holds for `col`, as `set` would take it back; `None` when
/// the row is too short to hold the column.
fn own_value(rr: &RawRow, col: &ColumnDef) -> Option<Encoded> {
    let n = usize::from(col.col_num);
    if n >= usize::from(rr.col_count) {
        return None;
    }
    let present = bit(rr, n);
    if col.col_type == ColumnType::Boolean {
        return Some(Encoded::Bool(present));
    }
    if col.is_fixed {
        let start = usize::from(col.fixed_offset);
        let bytes = rr.head.get(start..start + fixed_len(col))?;
        return Some(if present {
            Encoded::Fixed(bytes.to_vec())
        } else {
            Encoded::Null
        });
    }
    let slot = rr.vars.get(usize::from(col.var_col_num))?;
    Some(if present {
        Encoded::Var(slot.clone())
    } else {
        Encoded::Null
    })
}

/// What `x` may differ from `old` in after a set of `col`: nothing but the
/// column's own bytes and its mask bit.
fn only_column_changed(old: &RawRow, x: &RawRow, col: &ColumnDef) -> Result<(), String> {
    let n = usize::from(col.col_num);
    let same_but = |a: &Vec<u8>, b: &Vec<u8>, range: Option<std::ops::Range<usize>>| {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .enumerate()
                .all(|(i, (p, q))| p == q || range.as_ref().is_some_and(|r| r.contains(&i)))
    };
    if (old.col_count, old.has_var, &old.gap) != (x.col_count, x.has_var, &x.gap) {
        return Err("col_count, has_var or gap changed".into());
    }
    let fixed = (col.is_fixed && col.col_type != ColumnType::Boolean).then(|| {
        let s = usize::from(col.fixed_offset);
        s..s + fixed_len(col)
    });
    if !same_but(&old.head, &x.head, fixed) {
        return Err("head changed outside the column".into());
    }
    let var = (!col.is_fixed && col.col_type != ColumnType::Boolean)
        .then(|| usize::from(col.var_col_num));
    if old.vars.len() != x.vars.len()
        || old
            .vars
            .iter()
            .zip(&x.vars)
            .enumerate()
            .any(|(i, (p, q))| p != q && Some(i) != var)
    {
        return Err("another variable column changed".into());
    }
    if !same_but(&old.mask, &x.mask, Some(n / 8..n / 8 + 1))
        || old
            .mask
            .iter()
            .zip(&x.mask)
            .enumerate()
            .any(|(i, (p, q))| (p ^ q) & !(if i == n / 8 { 1 << (n % 8) } else { 0 }) != 0)
    {
        return Err("a mask bit other than the column's changed".into());
    }
    // And the bytes parse back into the same parts.
    if raw_row(&x.to_bytes(), x.has_var).ok().as_ref() != Some(x) {
        return Err("the new row does not parse back".into());
    }
    Ok(())
}

#[test]
fn set_changes_only_its_bytes() {
    let mut per_cohort: BTreeMap<String, [usize; 4]> = BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();
    for_each_table(|version, t| {
        let has_var = t.has_var();
        let cols: Vec<&ColumnDef> = t
            .def
            .columns
            .iter()
            .filter(|c| {
                allowlisted(c.col_type)
                    && !c.is_calculated
                    && (c.col_type == ColumnType::Boolean
                        || c.col_type.fixed_size().is_some() == c.is_fixed)
            })
            .collect();
        let counts = per_cohort.entry(format!("{version:?}")).or_default();
        for r in &t.rows {
            let Ok(rr) = raw_row(r, has_var) else {
                continue;
            };
            for &c in &cols {
                let mut note = |what: &str| {
                    if failures.len() < 10 {
                        failures.push(format!("{} {}.{}: {what}", t.file, t.def.name, c.name));
                    }
                };
                let Some(own) = own_value(&rr, c) else {
                    counts[3] += 1;
                    continue;
                };
                // Its own value: identical, unless a NULL column held bytes
                // that NULL zeroes.
                let mut x = rr.clone();
                if let Err(e) = x.set(&t.def.name, c, own.clone()) {
                    note(&format!("own value refused: {e}"));
                    continue;
                }
                if x == rr {
                    counts[0] += 1;
                } else if own == Encoded::Null {
                    counts[1] += 1;
                    if let Err(e) = only_column_changed(&rr, &x, c) {
                        note(&e);
                    }
                } else {
                    note("own value changed the row");
                }
                // A different value.
                let other = match own {
                    Encoded::Bool(b) => Encoded::Bool(!b),
                    Encoded::Fixed(b) => Encoded::Fixed(b.iter().map(|v| !v).collect()),
                    Encoded::Var(mut b) => {
                        b.extend_from_slice(&[0xAB, 0xCD]);
                        Encoded::Var(b)
                    }
                    Encoded::Long(b) => Encoded::Long(b),
                    Encoded::Null if c.col_type == ColumnType::Boolean => Encoded::Bool(true),
                    Encoded::Null if c.is_fixed => Encoded::Fixed(vec![0xA5; fixed_len(c)]),
                    Encoded::Null => Encoded::Var(vec![0xA5, 0x5A]),
                };
                let mut x = rr.clone();
                match x.set(&t.def.name, c, other) {
                    Ok(()) => {
                        counts[2] += 1;
                        if let Err(e) = only_column_changed(&rr, &x, c) {
                            note(&e);
                        }
                        if c.is_fixed {
                            // Byte level: the range and the mask byte only.
                            let (old, new) = (r, x.to_bytes());
                            let s = 2 + usize::from(c.fixed_offset);
                            let e = s + fixed_len(c);
                            let m = old.len() - rr.mask.len() + usize::from(c.col_num) / 8;
                            let stray = old.len() != new.len()
                                || (0..old.len()).any(|i| {
                                    old[i] != new[i]
                                        && i != m
                                        && !(c.col_type != ColumnType::Boolean
                                            && (s..e).contains(&i))
                                });
                            if stray {
                                note("bytes outside the column's range changed");
                            }
                        }
                    }
                    Err(_) if rr.len() + 2 > MAX_ROW => {}
                    Err(e) => note(&format!("different value refused: {e}")),
                }
            }
        }
    });
    for (k, [same, null, diff, short]) in &per_cohort {
        println!(
            "{k}: {same} own values identical, {null} NULLs with stray bytes zeroed, \
             {diff} other values set, {short} columns past a short row"
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn insert_layout_matches_access_rows() {
    // [rows with col_count == max_cols and an empty gap, rebuilt equal,
    //  excluded for a different head, tables empty/set refuse, stray fixed-area
    //  bytes, rebuilt differently for another reason]
    let mut per_cohort: BTreeMap<String, [usize; 6]> = BTreeMap::new();
    let mut differing = Vec::new();
    for_each_table(|version, t| {
        let max = t.raw.max_cols;
        // The fixed length by the rule, written out here on its own.
        let computed = t
            .def
            .columns
            .iter()
            .filter(|c| c.is_fixed && c.col_type != ColumnType::Boolean)
            .map(|c| {
                usize::from(c.fixed_offset)
                    + c.col_type.fixed_size().unwrap_or(usize::from(c.col_size))
            })
            .max()
            .unwrap_or(0);
        let counts = per_cohort.entry(format!("{version:?}")).or_default();
        for r in &t.rows {
            let Ok(rr) = raw_row(r, t.has_var()) else {
                continue;
            };
            if rr.col_count != max || !rr.gap.is_empty() {
                continue;
            }
            counts[0] += 1;
            if rr.head.len() != computed {
                counts[2] += 1;
                continue;
            }
            let built = RawRow::empty(&t.def, max, t.raw.var_cols).and_then(|mut e| {
                for c in &t.def.columns {
                    let own = own_value(&rr, c).unwrap_or(Encoded::Null);
                    e.set(&t.def.name, c, own)?;
                }
                Ok(e)
            });
            match built {
                Ok(e) if e.to_bytes() == *r => counts[1] += 1,
                Ok(e) => {
                    // What an empty row cannot know: bytes Access left in the
                    // fixed area outside every present column, the data and
                    // mask bits of deleted columns.
                    let cols = &t.def.columns;
                    let owned = |i: usize| {
                        cols.iter().any(|c| {
                            let s = usize::from(c.fixed_offset);
                            c.is_fixed
                                && c.col_type != ColumnType::Boolean
                                && bit(&rr, usize::from(c.col_num))
                                && (s..s + fixed_len(c)).contains(&i)
                        })
                    };
                    let live_var = |k: usize| {
                        cols.iter()
                            .any(|c| !c.is_fixed && usize::from(c.var_col_num) == k)
                    };
                    let live_bit = |n: usize| cols.iter().any(|c| usize::from(c.col_num) == n);
                    let explained = e.col_count == rr.col_count
                        && e.head.len() == rr.head.len()
                        && (0..rr.head.len()).all(|i| e.head[i] == rr.head[i] || !owned(i))
                        && e.vars.len() == rr.vars.len()
                        && (0..rr.vars.len()).all(|k| e.vars[k] == rr.vars[k] || !live_var(k))
                        && (0..usize::from(max)).all(|n| bit(&e, n) == bit(&rr, n) || !live_bit(n));
                    if explained {
                        counts[4] += 1;
                    } else {
                        counts[5] += 1;
                        if differing.len() < 10 {
                            differing.push(format!("{} {}", t.file, t.def.name));
                        }
                    }
                }
                Err(_) => counts[3] += 1,
            }
        }
    });
    let (mut base, mut equal, mut refused, mut unexplained) = (0, 0, 0, 0);
    for (k, [b, e, longer, r, stray, d]) in &per_cohort {
        println!(
            "{k}: {b} rows with col_count == max_cols and an empty gap: {e} included, \
             {longer} excluded for a longer or shorter head, {r} in tables empty/set refuse, \
             {stray} differing only in bytes of deleted columns or stray fixed-area bytes, {d} rebuilt differently otherwise"
        );
        base += b;
        equal += e;
        refused += r;
        unexplained += d;
    }
    println!(
        "included {equal} of {base}: {:.3}%; of the rows in tables empty/set accept: {:.3}%",
        100.0 * equal as f64 / base as f64,
        100.0 * equal as f64 / (base - refused) as f64
    );
    // Tables empty/set refuse (an Unknown type stored fixed, a number stored
    // as variable, Boolean-only) cannot be inserted into, so their rows say
    // nothing about the layout of a new row.
    assert_eq!(unexplained, 0, "{differing:#?}");
    // Measured 99.931% on 2026-12-10; the floor sits just below it.
    assert!(equal * 1000 >= (base - refused) * 999, "{equal} of {base}");
    assert!(base > 100_000, "{base}");
}
